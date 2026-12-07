//! 更新状态机：检查 → 有可用更新 → 一键安装 → 待重启。
//!
//! 网络与磁盘动作都在后台线程执行；FFI 线程只做状态跃迁与事件入队，
//! 因此「提醒更新」不会阻塞界面。传输层抽象成 [`UpdateTransport`]，
//! 单元测试注入替身，不需要真实网络。
//!
//! 请求纪律（未认证 GitHub API 是 60 次/小时，`github.com` 的 release
//! 下载地址也会跟着限流）：
//! - 条件请求：带上次的 `ETag` 发 `If-None-Match`，304 直接复用缓存正文；
//! - 结果缓存：`~/.cache/muxterm/updates/manifest-cache.json` 存正文、
//!   ETag、取到时间与上次检查时间；
//! - 限频：自动检查至少间隔 [`AUTO_CHECK_INTERVAL`]（跨进程，靠缓存时间戳），
//!   手动检查也有 [`MANUAL_CHECK_INTERVAL`] 的连点保护；
//! - 限流退避：403/429 读 `Retry-After` / `X-RateLimit-Reset`，退避期内
//!   一个请求都不发，退避时间落盘，重启进程也不会继续打；
//! - 单飞：同一时刻只允许一个检查在飞，后到的请求复用结果。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::install::{self, InstallOutcome, UpdateError};
use super::manifest::{Asset, Manifest};
use super::platform::current_asset_key;
use super::REPOSITORY_URL;

/// 自动检查的最小间隔：1 小时。
///
/// 未认证 GitHub 是 60 次/小时；一小时一次只占 1/60 的配额，用户手动点
/// 刷新也还有余量。
pub const AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// 手动检查的连点保护：30 秒内重复点菜单不再发请求。
pub const MANUAL_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// 启动后延迟多久再自动检查：先让窗口出首帧，别和启动抢带宽。
pub const AUTO_CHECK_DELAY: Duration = Duration::from_secs(5);

/// 限流退避上限：最长 6 小时再试。
pub const MAX_BACKOFF: Duration = Duration::from_secs(6 * 60 * 60);

/// 没拿到 `Retry-After` / `X-RateLimit-Reset` 时的保守退避起点。
const DEFAULT_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// 一次清单请求的原始结果。
///
/// 传输层只负责 HTTP：把状态码与限流响应头原样带回来，缓存与退避的判断
/// 留在 [`UpdateService`] 里（可注入时间与替身，纯逻辑可测）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ManifestFetch {
    /// HTTP 状态码。
    pub status: u16,
    /// 响应正文；304 时为空（正文在缓存里）。
    pub body: String,
    /// 响应里的 `ETag`。
    pub etag: Option<String>,
    /// `X-RateLimit-Remaining`。
    pub rate_remaining: Option<u32>,
    /// `X-RateLimit-Reset`（Unix 秒）。
    pub rate_reset_unix: Option<i64>,
    /// `Retry-After`（秒）。
    pub retry_after_seconds: Option<i64>,
}

impl ManifestFetch {
    /// 是否已经是最新（304）。
    pub fn not_modified(&self) -> bool {
        self.status == 304
    }

    /// 这次响应是不是限流。
    fn rate_limited(&self) -> bool {
        self.status == 429
            || (self.status == 403
                && (self.rate_remaining == Some(0)
                    || self.body.to_ascii_lowercase().contains("rate limit")))
    }
}

/// 磁盘上的清单缓存：正文 + ETag + 时间戳 + 限流退避。
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ManifestCache {
    /// 缓存对应的清单地址，避免换镜像后误用旧数据。
    pub url: String,
    /// 上次 200 响应里的 `ETag`。
    #[serde(default)]
    pub etag: Option<String>,
    /// 上次 200 的正文。
    #[serde(default)]
    pub body: String,
    /// 正文最初取到的 Unix 时间。
    #[serde(default)]
    pub fetched_at: i64,
    /// 最后一次确认（200 或 304）的 Unix 时间，限频用。
    #[serde(default)]
    pub checked_at: i64,
    /// 限流退避截止的 Unix 时间；0 表示没有退避。
    #[serde(default)]
    pub backoff_until: i64,
    /// 最近一次 HTTP 状态码（诊断用）。
    #[serde(default)]
    pub last_status: Option<u16>,
    /// 最近一次的 `X-RateLimit-Remaining`（诊断用）。
    #[serde(default)]
    pub rate_remaining: Option<u32>,
}

impl ManifestCache {
    /// 从磁盘读；损坏或不存在都当成空缓存。
    pub fn load(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// 原子写回（先写临时文件再 rename）。
    pub fn save(&self, path: Option<&Path>) -> Result<(), String> {
        let Some(path) = path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let raw = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, raw).map_err(|error| error.to_string())?;
        // Windows 的 rename 不能覆盖已存在的目标文件。
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(&temporary, path).map_err(|error| error.to_string())
    }

    /// 退避是否还在生效，返回剩余秒数。
    pub fn backoff_remaining(&self, now: i64) -> Option<i64> {
        let remaining = self.backoff_until.saturating_sub(now);
        (remaining > 0).then_some(remaining)
    }

    /// 上次确认之后过了多久（秒）。
    pub fn age_seconds(&self, now: i64) -> i64 {
        now.saturating_sub(self.checked_at).max(0)
    }
}

/// 检查/下载使用的网络出口；生产实现走 HTTP，测试注入替身。
pub trait UpdateTransport: Send + Sync {
    /// 条件请求清单。`etag` 非空时带 `If-None-Match`。
    fn fetch_manifest(&self, url: &str, etag: Option<&str>) -> Result<ManifestFetch, UpdateError>;
    /// 下载资产。`url` 是已按清单地址解析过的绝对地址。
    fn download(&self, asset: &Asset, url: &str, destination: &Path) -> Result<(), UpdateError>;
}

/// 基于 ureq 的生产实现。
pub struct HttpTransport;

impl UpdateTransport for HttpTransport {
    fn fetch_manifest(&self, url: &str, etag: Option<&str>) -> Result<ManifestFetch, UpdateError> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(super::NETWORK_TIMEOUT))
            // 4xx/5xx 自己读状态码与响应头，才能把限流变成退避而不是错误风暴。
            .http_status_as_error(false)
            .user_agent(concat!("muxterm/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        let mut request = agent
            .get(url)
            .header("Accept", "application/vnd.github+json");
        // 请求侧的事实（是否带条件）必须在读响应头之前定下来：
        // 下面 `let etag = header("etag")` 会遮蔽入参。
        let conditional = etag.is_some_and(|etag| !etag.trim().is_empty());
        if let Some(etag) = etag.filter(|etag| !etag.trim().is_empty()) {
            request = request.header("If-None-Match", etag);
        }
        let mut response = request
            .call()
            .map_err(|error| UpdateError::Network(error.to_string()))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let etag = header("etag");
        let rate_remaining =
            header("x-ratelimit-remaining").and_then(|value| value.trim().parse::<u32>().ok());
        let rate_reset_unix =
            header("x-ratelimit-reset").and_then(|value| value.trim().parse::<i64>().ok());
        let retry_after_seconds =
            header("retry-after").and_then(|value| value.trim().parse::<i64>().ok());
        let body = if status == 304 {
            String::new()
        } else {
            response
                .body_mut()
                .read_to_string()
                .map_err(|error| UpdateError::Network(error.to_string()))?
        };
        // 每次检查都留一条：URL、状态码、剩余配额。用户报「被限流」时
        // 这份日志直接给出配额走势，不用猜。
        tracing::info!(
            target = "muxterm::update",
            url,
            status,
            rate_remaining = rate_remaining.map(i64::from).unwrap_or(-1),
            rate_reset_unix = rate_reset_unix.unwrap_or(-1),
            retry_after_seconds = retry_after_seconds.unwrap_or(-1),
            conditional,
            "update check request"
        );
        Ok(ManifestFetch {
            status,
            body,
            etag,
            rate_remaining,
            rate_reset_unix,
            retry_after_seconds,
        })
    }

    fn download(&self, asset: &Asset, url: &str, destination: &Path) -> Result<(), UpdateError> {
        install::download_asset_from(asset, url, destination)
    }
}

/// 更新流程对外可见的阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePhase {
    /// 还没检查过。
    Idle,
    /// 正在检查发布信息。
    Checking,
    /// 已是最新版本。
    UpToDate,
    /// 发现新版本，等待用户点击一键更新。
    Available { version: String },
    /// 正在下载/安装。
    Installing { version: String },
    /// 安装完成，等待重启生效。
    Installed { version: String },
    /// 出错。
    Failed { message: String },
}

impl UpdatePhase {
    /// FFI 状态 JSON 里的稳定阶段名。
    pub fn as_str(&self) -> &'static str {
        match self {
            UpdatePhase::Idle => "idle",
            UpdatePhase::Checking => "checking",
            UpdatePhase::UpToDate => "up_to_date",
            UpdatePhase::Available { .. } => "available",
            UpdatePhase::Installing { .. } => "installing",
            UpdatePhase::Installed { .. } => "installed",
            UpdatePhase::Failed { .. } => "failed",
        }
    }

    /// 是否已经安装完成、需要重启才能生效。
    pub fn restart_required(&self) -> bool {
        matches!(self, UpdatePhase::Installed { .. })
    }
}

/// 后台任务结果。
enum Outcome {
    Checked {
        result: Result<ManifestFetch, UpdateError>,
        /// 是否由用户主动触发；自动检查失败不打扰界面。
        manual: bool,
    },
    Installed(Result<InstallOutcome, UpdateError>),
}

/// 更新服务：一个产品会话一份。
pub struct UpdateService {
    transport: Arc<dyn UpdateTransport>,
    phase: UpdatePhase,
    /// 已发现的新版本清单；安装时直接用，不重新查询。
    manifest: Option<Manifest>,
    /// 当前二进制的版本号。
    current_version: String,
    /// 清单地址（可被配置覆盖）。
    manifest_url: String,
    /// 是否启动后自动检查一次（默认开启，只提醒不自动安装）。
    auto_check: bool,
    /// 本进程是否已经安排过自动检查。
    auto_check_launched: bool,
    /// 服务创建时间：启动后的自动检查要等 [`AUTO_CHECK_DELAY`]。
    started_at: Instant,
    /// 上一次手动检查的时间，用于连点保护。
    manual_checked_at: Option<Instant>,
    /// 缓存的落盘位置；`None` 表示只在内存里（测试）。
    cache_path: Option<PathBuf>,
    /// 磁盘缓存（正文 + ETag + 时间戳 + 退避）。
    cache: ManifestCache,
    pending: Option<Receiver<Outcome>>,
    /// 当前检查是否由用户主动触发（决定失败是否可见）。
    checking_is_manual: bool,
    events: VecDeque<serde_json::Value>,
}

impl UpdateService {
    pub fn new(
        transport: Arc<dyn UpdateTransport>,
        auto_check: bool,
        manifest_url: String,
    ) -> Self {
        Self {
            transport,
            phase: UpdatePhase::Idle,
            manifest: None,
            current_version: super::BUILD_VERSION.to_string(),
            manifest_url: if manifest_url.trim().is_empty() {
                super::DEFAULT_MANIFEST_URL.to_string()
            } else {
                manifest_url
            },
            auto_check,
            auto_check_launched: false,
            started_at: Instant::now(),
            manual_checked_at: None,
            cache_path: None,
            cache: ManifestCache::default(),
            pending: None,
            checking_is_manual: false,
            events: VecDeque::new(),
        }
    }

    /// 生产构造：HTTP 传输 + 构建期版本号 + 默认缓存位置。
    pub fn http(auto_check: bool, manifest_url: String) -> Self {
        let mut service = Self::new(Arc::new(HttpTransport), auto_check, manifest_url);
        service.cache_path = Some(Self::default_cache_path());
        service.cache = ManifestCache::load(service.cache_path.as_deref());
        service
    }

    /// 缓存文件位置：`~/.cache/muxterm/updates/manifest-cache.json`。
    pub fn default_cache_path() -> PathBuf {
        super::staging_dir().join("manifest-cache.json")
    }

    /// 测试用：把缓存指向临时文件（跨进程限频/退避都可以复现）。
    pub fn with_cache_path(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.cache = ManifestCache::load(Some(&path));
        self.cache_path = Some(path);
        self
    }

    /// 测试用：模拟「服务已经启动了一段时间」。
    pub fn with_started_at(mut self, started_at: Instant) -> Self {
        self.started_at = started_at;
        self
    }

    /// 覆盖当前版本号（测试与本地开发用）。
    pub fn with_current_version(mut self, version: impl Into<String>) -> Self {
        self.current_version = version.into();
        self
    }

    /// 本地测试/开发用：用环境变量覆盖当前版本号与清单地址。
    ///
    /// 只影响显式设置了变量的进程，方便在没有正式 release 时用本地 HTTP
    /// 服务验证「提醒 + 一键更新」整条链路。
    pub fn apply_env_overrides(mut self) -> Self {
        if let Ok(version) = std::env::var(VERSION_ENV) {
            let version = version.trim();
            if !version.is_empty() {
                self.current_version = version.to_string();
            }
        }
        if let Ok(url) = std::env::var(MANIFEST_URL_ENV) {
            let url = url.trim();
            if !url.is_empty() {
                self.manifest_url = url.to_string();
                // 换地址必须换缓存：旧正文属于旧仓库。
                let cached = ManifestCache::load(self.cache_path.as_deref());
                self.cache = if cached.url == self.manifest_url {
                    cached
                } else {
                    ManifestCache::default()
                };
            }
        }
        self
    }

    pub fn phase(&self) -> &UpdatePhase {
        &self.phase
    }

    pub fn current_version(&self) -> &str {
        &self.current_version
    }

    pub fn manifest_url(&self) -> &str {
        &self.manifest_url
    }

    /// 是否正在跑后台任务。
    pub fn is_busy(&self) -> bool {
        self.pending.is_some()
    }

    /// 缓存快照（诊断 / 测试用）。
    pub fn cache(&self) -> &ManifestCache {
        &self.cache
    }

    /// 自动检查：启动后延迟一次；之后按 [`AUTO_CHECK_INTERVAL`] 节流。
    ///
    /// 节流时间戳来自磁盘缓存，所以「重启应用」不会重新打一次 GitHub。
    pub fn maybe_auto_check(&mut self) {
        if !self.auto_check || self.pending.is_some() || self.auto_check_launched {
            return;
        }
        if matches!(
            self.phase,
            UpdatePhase::Available { .. }
                | UpdatePhase::Installing { .. }
                | UpdatePhase::Installed { .. }
        ) {
            return;
        }
        // 刚启动：先让窗口出首帧 —— 但**不能**直接 return。
        // 上一版在这里 `return`，等于把「什么时候开始检查」交给前端轮询
        // 节奏：前端 60 秒才 poll 一次，自动检查就永远晚 60 秒才发。
        // 现在延迟由检查线程自己睡够，前端第一次 poll 就能把请求排上。
        let delay = AUTO_CHECK_DELAY.saturating_sub(self.started_at.elapsed());
        let now = super::usage::now_unix();
        let remaining = self.cache.backoff_remaining(now);
        if remaining.is_some() {
            self.auto_check_launched = true;
            return;
        }
        if self.cache.checked_at > 0
            && self.cache.age_seconds(now) < AUTO_CHECK_INTERVAL.as_secs() as i64
        {
            // 一小时内已经检查过（可能是上一个进程）：不重复打网络。
            self.auto_check_launched = true;
            return;
        }
        if self.start_check_with_origin_delayed(false, delay) {
            self.auto_check_launched = true;
        }
    }

    /// 手动检查。已有任务在飞、或 30 秒内刚点过时返回 `false`。
    pub fn start_check(&mut self) -> bool {
        self.start_check_with_origin(true)
    }

    /// 手动检查（强制）：绕过 30 秒连点保护，但**不**绕过限流退避。
    ///
    /// 限流是服务端的硬约束：退避期内再点也只会多一个 403，只会让
    /// `X-RateLimit-Reset` 更远。
    pub fn start_forced_check(&mut self) -> bool {
        let started = self.start_check_inner(true, true, Duration::ZERO);
        if started {
            self.manual_checked_at = Some(Instant::now());
        }
        started
    }

    /// 测试用：清掉进程内的节流状态（模拟「刚启动的进程」）。
    #[doc(hidden)]
    pub fn reset_throttle_for_tests(&mut self) {
        self.auto_check_launched = false;
        self.manual_checked_at = None;
    }

    fn start_check_with_origin(&mut self, manual: bool) -> bool {
        self.start_check_with_origin_delayed(manual, Duration::ZERO)
    }

    fn start_check_with_origin_delayed(&mut self, manual: bool, delay: Duration) -> bool {
        let started = self.start_check_inner(manual, false, delay);
        if started && manual {
            self.manual_checked_at = Some(Instant::now());
        }
        started
    }

    fn start_check_inner(
        &mut self,
        manual: bool,
        skip_manual_throttle: bool,
        delay: Duration,
    ) -> bool {
        if self.pending.is_some() {
            // 单飞：已经在飞了，后到的调用直接复用结果。
            return false;
        }
        // 连点保护：手动检查 30 秒内只发一次。
        if manual
            && !skip_manual_throttle
            && self
                .manual_checked_at
                .is_some_and(|at| at.elapsed() < MANUAL_CHECK_INTERVAL)
        {
            tracing::debug!(
                target = "muxterm::update",
                "手动检查过于频繁，已合并到上一次结果"
            );
            return false;
        }
        let now = super::usage::now_unix();
        if let Some(remaining) = self.cache.backoff_remaining(now) {
            let message = format!(
                "GitHub 限流，{}后再检查",
                super::releases::format_wait(remaining)
            );
            if manual {
                self.set_phase(UpdatePhase::Failed { message });
            } else {
                tracing::debug!(
                    target = "muxterm::update",
                    remaining,
                    "限流退避中，跳过自动检查"
                );
            }
            return false;
        }
        let transport = Arc::clone(&self.transport);
        let url = self.manifest_url.clone();
        let etag = self.cache.etag.clone();
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("muxterm-update-check".into())
            .spawn(move || {
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                let result = transport.fetch_manifest(&url, etag.as_deref());
                let _ = sender.send(Outcome::Checked { result, manual });
            });
        if spawned.is_err() {
            self.set_phase(UpdatePhase::Failed {
                message: "无法启动更新检查线程".into(),
            });
            return false;
        }
        self.pending = Some(receiver);
        self.checking_is_manual = manual;
        self.set_phase(UpdatePhase::Checking);
        true
    }

    /// 一键更新：下载 + 校验 + 安装。需要先有可用更新。
    pub fn start_install(&mut self) -> bool {
        if self.pending.is_some() {
            return false;
        }
        let Some(manifest) = self.manifest.clone() else {
            self.set_phase(UpdatePhase::Failed {
                message: "还没有可安装的新版本，请先检查更新".into(),
            });
            return false;
        };
        let Some(key) = current_asset_key() else {
            self.set_phase(UpdatePhase::Failed {
                message: "当前平台没有可用的更新包".into(),
            });
            return false;
        };
        let asset = match manifest.asset(key) {
            Ok(asset) => asset.clone(),
            Err(error) => {
                self.set_phase(UpdatePhase::Failed {
                    message: error.to_string(),
                });
                return false;
            }
        };
        let version = manifest.version.clone();
        let transport = Arc::clone(&self.transport);
        let staging = super::staging_dir();
        let install_version = version.clone();
        let manifest_url = self.manifest_url.clone();
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("muxterm-update-install".into())
            .spawn(move || {
                let result = install::download_and_install(
                    transport.as_ref(),
                    &asset,
                    &install_version,
                    &manifest_url,
                    &staging,
                );
                let _ = sender.send(Outcome::Installed(result));
            });
        if spawned.is_err() {
            self.set_phase(UpdatePhase::Failed {
                message: "无法启动更新安装线程".into(),
            });
            return false;
        }
        self.pending = Some(receiver);
        self.set_phase(UpdatePhase::Installing { version });
        true
    }

    /// 主线程 poll：采纳后台结果并排出状态事件。
    pub fn poll(&mut self) {
        let Some(receiver) = self.pending.take() else {
            return;
        };
        match receiver.try_recv() {
            Ok(Outcome::Checked {
                result: Ok(fetch),
                manual,
            }) => self.apply_fetch(fetch, manual),
            Ok(Outcome::Checked {
                result: Err(error),
                manual,
            }) => {
                if manual || self.checking_is_manual {
                    self.set_phase(UpdatePhase::Failed {
                        message: error.to_string(),
                    });
                } else {
                    // 自动检查失败（离线、限流、还没有 release）不弹提醒，
                    // 回到 idle 等下一次机会，避免开机就报错。
                    tracing::debug!(
                        target = "muxterm::update",
                        %error,
                        "自动检查更新失败，已静默忽略"
                    );
                    self.set_phase(UpdatePhase::Idle);
                }
            }
            Ok(Outcome::Installed(Ok(outcome))) => {
                self.set_phase(UpdatePhase::Installed {
                    version: outcome.version.clone(),
                });
            }
            Ok(Outcome::Installed(Err(error))) => {
                let version = self
                    .manifest
                    .as_ref()
                    .map(|manifest| manifest.version.clone())
                    .unwrap_or_default();
                self.set_phase(UpdatePhase::Failed {
                    message: if version.is_empty() {
                        error.to_string()
                    } else {
                        format!("{version} 安装失败: {error}")
                    },
                });
            }
            Err(TryRecvError::Empty) => {
                // 还没完成，放回去等下一次 poll。
                self.pending = Some(receiver);
            }
            Err(TryRecvError::Disconnected) => {
                self.set_phase(UpdatePhase::Failed {
                    message: "更新任务意外结束".into(),
                });
            }
        }
    }

    /// 把一次 HTTP 结果落成状态 + 更新缓存/退避。
    fn apply_fetch(&mut self, fetch: ManifestFetch, manual: bool) {
        let now = super::usage::now_unix();
        // 缓存属于这个清单地址；先行写回，限流/失败也要能落盘。
        self.cache.url = self.manifest_url.clone();
        self.cache.last_status = Some(fetch.status);
        if let Some(remaining) = fetch.rate_remaining {
            self.cache.rate_remaining = Some(remaining);
        }

        if fetch.not_modified() {
            // 304：正文没变，直接复用缓存，不再下载一遍。
            self.cache.checked_at = now;
            self.cache.backoff_until = 0;
            if let Some(etag) = fetch.etag {
                self.cache.etag = Some(etag);
            }
            self.persist_cache();
            match Manifest::parse(&self.cache.body) {
                Ok(manifest) => self.settle_manifest(manifest),
                Err(error) => self.set_phase(UpdatePhase::Failed {
                    message: format!("缓存的更新清单已损坏: {error}"),
                }),
            }
            return;
        }

        if fetch.rate_limited() {
            let backoff = self.backoff_for(&fetch, now);
            self.cache.backoff_until = now + backoff;
            self.cache.checked_at = now;
            self.persist_cache();
            let message = format!(
                "GitHub 请求过于频繁（限流），{}后重试",
                super::releases::format_wait(backoff)
            );
            tracing::warn!(
                target = "muxterm::update",
                status = fetch.status,
                backoff_seconds = backoff,
                "update check rate limited；退避期内不再发请求"
            );
            if manual || self.checking_is_manual {
                self.set_phase(UpdatePhase::Failed { message });
            } else {
                self.set_phase(UpdatePhase::Idle);
            }
            return;
        }

        if !(200..300).contains(&fetch.status) {
            self.cache.checked_at = now;
            self.persist_cache();
            let message = format!(
                "更新服务器返回 HTTP {}（{}）",
                fetch.status,
                fetch.body.chars().take(160).collect::<String>()
            );
            if manual || self.checking_is_manual {
                self.set_phase(UpdatePhase::Failed { message });
            } else {
                tracing::debug!(target = "muxterm::update", %message, "自动检查失败，静默");
                self.set_phase(UpdatePhase::Idle);
            }
            return;
        }

        match Manifest::parse(&fetch.body) {
            Ok(manifest) => {
                self.cache.url = self.manifest_url.clone();
                self.cache.etag = fetch.etag;
                self.cache.body = fetch.body;
                self.cache.fetched_at = now;
                self.cache.checked_at = now;
                self.cache.backoff_until = 0;
                self.persist_cache();
                self.settle_manifest(manifest);
            }
            Err(error) => {
                self.cache.checked_at = now;
                self.persist_cache();
                self.set_phase(UpdatePhase::Failed {
                    message: error.to_string(),
                });
            }
        }
    }

    /// 限流退避时长：优先 `Retry-After`，其次 `X-RateLimit-Reset`，
    /// 都没有时按连续失败次数指数退避（5 分钟起，上限 6 小时）。
    fn backoff_for(&self, fetch: &ManifestFetch, now: i64) -> i64 {
        if let Some(seconds) = fetch.retry_after_seconds.filter(|seconds| *seconds > 0) {
            return seconds.min(MAX_BACKOFF.as_secs() as i64);
        }
        if let Some(reset) = fetch.rate_reset_unix.filter(|reset| *reset > now) {
            return (reset - now).min(MAX_BACKOFF.as_secs() as i64);
        }
        // 退避已经过期过一轮的话，翻倍（最多 6 小时）。
        let previous = self
            .cache
            .backoff_until
            .saturating_sub(self.cache.checked_at);
        let next = if previous > 0 {
            previous.saturating_mul(2)
        } else {
            DEFAULT_BACKOFF.as_secs() as i64
        };
        next.min(MAX_BACKOFF.as_secs() as i64)
    }

    fn persist_cache(&self) {
        if self.cache.url.is_empty() {
            return;
        }
        if let Err(error) = self.cache.save(self.cache_path.as_deref()) {
            tracing::warn!(target = "muxterm::update", "更新缓存写入失败: {error}");
        }
    }

    /// 把清单落成 `Available` / `UpToDate`。
    fn settle_manifest(&mut self, manifest: Manifest) {
        if manifest.is_newer_than(&self.current_version) {
            self.set_phase(UpdatePhase::Available {
                version: manifest.version.clone(),
            });
            self.manifest = Some(manifest);
        } else {
            self.manifest = None;
            self.set_phase(UpdatePhase::UpToDate);
        }
    }

    /// 当前状态快照（供前端首帧渲染与事件载荷）。
    pub fn status_json(&self) -> serde_json::Value {
        let now = super::usage::now_unix();
        let mut value = serde_json::json!({
            "phase": self.phase.as_str(),
            "current_version": self.current_version,
            "restart_required": self.phase.restart_required(),
            "release_url": format!("{REPOSITORY_URL}/releases"),
            "manifest_url": self.manifest_url,
            // 诊断：每次检查的请求 URL / 状态码 / 剩余配额与缓存命中情况。
            "cache": {
                "checked_at": self.cache.checked_at,
                "age_seconds": self.cache.age_seconds(now),
                "etag": self.cache.etag,
                "last_status": self.cache.last_status,
                "rate_remaining": self.cache.rate_remaining,
                "backoff_remaining": self.cache.backoff_remaining(now),
                // 304 = 条件请求命中缓存（正文没重传）。
                "hit": self.cache.last_status == Some(304),
            },
        });
        match &self.phase {
            UpdatePhase::Available { version } | UpdatePhase::Installing { version } => {
                value["version"] = serde_json::json!(version);
            }
            UpdatePhase::Installed { version } => {
                value["version"] = serde_json::json!(version);
            }
            UpdatePhase::Failed { message } => {
                value["message"] = serde_json::json!(message);
            }
            _ => {}
        }
        if let Some(manifest) = &self.manifest {
            let tag = manifest
                .tag
                .clone()
                .unwrap_or_else(|| manifest.version.clone());
            value["release_url"] =
                serde_json::json!(format!("{REPOSITORY_URL}/releases/tag/{tag}"));
            if let Some(key) = current_asset_key() {
                if let Some(asset) = manifest.assets.get(key) {
                    // 清单里可以是相对路径，对外统一给可直接下载的绝对地址。
                    value["download_url"] = serde_json::json!(super::manifest::resolve_asset_url(
                        &self.manifest_url,
                        &asset.url
                    ));
                    value["asset_name"] = serde_json::json!(asset.name);
                }
            }
        }
        value
    }

    /// 取走待发送的状态变更事件。返回 `{"events":[...]}`。
    pub fn take_events_json(&mut self) -> serde_json::Value {
        let events: Vec<_> = self.events.drain(..).collect();
        serde_json::json!({ "events": events })
    }

    fn set_phase(&mut self, phase: UpdatePhase) {
        if self.phase == phase {
            return;
        }
        self.phase = phase;
        self.events.push_back(serde_json::json!({
            "type": "status",
            "status": self.status_json(),
        }));
    }
}

/// 覆盖当前版本号（本地把 alpha 包当成「旧版本」来验证更新）。
pub const VERSION_ENV: &str = "MUXTERM_UPDATE_VERSION";
/// 覆盖清单地址（本地指向 `python3 -m http.server` 输出的 latest.json）。
pub const MANIFEST_URL_ENV: &str = "MUXTERM_UPDATE_MANIFEST_URL";

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// 测试替身：按队列返回响应，记录每次请求带的 ETag。
    struct FakeTransport {
        responses: Mutex<Vec<Result<ManifestFetch, UpdateError>>>,
        /// 请求过的 ETag（`None` = 无条件请求）。
        requests: Mutex<Vec<Option<String>>>,
        calls: AtomicUsize,
        downloads: Mutex<Vec<String>>,
        bytes: Vec<u8>,
        corrupt_checksum: bool,
        /// 每次请求前的延迟，用来测「单飞」。
        delay: Duration,
    }

    impl FakeTransport {
        fn new(responses: Vec<Result<ManifestFetch, UpdateError>>) -> Self {
            Self {
                responses: Mutex::new(responses),
                requests: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                downloads: Mutex::new(Vec::new()),
                bytes: Vec::new(),
                corrupt_checksum: false,
                delay: Duration::ZERO,
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn request_etags(&self) -> Vec<Option<String>> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl UpdateTransport for FakeTransport {
        fn fetch_manifest(
            &self,
            _url: &str,
            etag: Option<&str>,
        ) -> Result<ManifestFetch, UpdateError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(etag.map(str::to_string));
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let mut responses = self.responses.lock().unwrap();
            if responses.len() > 1 {
                responses.remove(0)
            } else {
                match responses.first() {
                    Some(Ok(fetch)) => Ok(fetch.clone()),
                    Some(Err(error)) => Err(UpdateError::Network(error.to_string())),
                    None => Err(UpdateError::Network("no response queued".into())),
                }
            }
        }

        fn download(
            &self,
            asset: &Asset,
            _url: &str,
            destination: &Path,
        ) -> Result<(), UpdateError> {
            self.downloads
                .lock()
                .unwrap()
                .push(destination.display().to_string());
            let mut asset = asset.clone();
            if self.corrupt_checksum {
                // 让清单摘要与真实内容不匹配，验证安装前的二次校验会拦住它。
                asset.sha256 = "deadbeef".into();
            }
            if let Some(parent) = destination.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(destination, self.bytes.clone())?;
            Ok(())
        }
    }

    fn manifest_json(version: &str) -> String {
        format!(
            r#"{{"version":"{version}","tag":"{version}","assets":{{"macos-arm64":{{"name":"muxterm-macos-arm64.dmg","url":"https://example.invalid/a.dmg","sha256":"aa","size":1}},"linux-gui-x86_64":{{"name":"muxterm-gtk-linux-x86_64.tar.gz","url":"https://example.invalid/a.tar.gz","sha256":"bb","size":1}}}}}}"#
        )
    }

    fn ok(version: &str) -> Result<ManifestFetch, UpdateError> {
        Ok(ManifestFetch {
            status: 200,
            body: manifest_json(version),
            etag: Some(format!("\"{version}\"")),
            rate_remaining: Some(59),
            rate_reset_unix: None,
            retry_after_seconds: None,
        })
    }

    fn not_modified() -> Result<ManifestFetch, UpdateError> {
        Ok(ManifestFetch {
            status: 304,
            body: String::new(),
            etag: Some("\"v2.0.0\"".into()),
            rate_remaining: Some(58),
            rate_reset_unix: None,
            retry_after_seconds: None,
        })
    }

    fn rate_limited(retry_after: Option<i64>) -> Result<ManifestFetch, UpdateError> {
        Ok(ManifestFetch {
            status: 403,
            body: r#"{"message":"API rate limit exceeded"}"#.into(),
            etag: None,
            rate_remaining: Some(0),
            rate_reset_unix: None,
            retry_after_seconds: retry_after,
        })
    }

    /// 每个测试一份独立缓存文件：跨进程限频/退避真的走磁盘。
    fn cache_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "muxterm-update-service-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("manifest-cache.json")
    }

    fn service_with(
        transport: Arc<FakeTransport>,
        auto_check: bool,
        cache: &Path,
        current: &str,
    ) -> UpdateService {
        UpdateService::new(transport, auto_check, String::new())
            .with_current_version(current)
            .with_cache_path(cache)
            // 跳过启动延迟：自动检查的节流逻辑单独测。
            .with_started_at(Instant::now() - AUTO_CHECK_DELAY - Duration::from_secs(1))
    }

    fn wait_for<F: Fn(&UpdateService) -> bool>(service: &mut UpdateService, predicate: F) -> bool {
        for _ in 0..600 {
            service.poll();
            if predicate(service) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn newer_release_moves_to_available_and_emits_event() {
        let cache = cache_path("available");
        let transport = Arc::new(FakeTransport::new(vec![ok("v2.0.0")]));
        let mut service = service_with(transport, false, &cache, "v1.0.0");
        assert!(service.start_check());
        assert!(wait_for(&mut service, |service| matches!(
            service.phase(),
            UpdatePhase::Available { .. }
        )));
        assert_eq!(service.status_json()["phase"], "available");
        assert_eq!(service.status_json()["version"], "v2.0.0");
        assert_eq!(service.status_json()["restart_required"], false);

        let events = service.take_events_json();
        assert!(
            events["events"].as_array().unwrap().len() >= 2,
            "检查中与已发现各应产生一次状态事件: {events}"
        );
        assert!(service.take_events_json()["events"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn same_or_older_release_reports_up_to_date() {
        let cache = cache_path("up-to-date");
        let transport = Arc::new(FakeTransport::new(vec![ok("v1.0.0")]));
        let mut service = service_with(transport, false, &cache, "v1.0.0");
        service.start_check();
        assert!(wait_for(&mut service, |service| matches!(
            service.phase(),
            UpdatePhase::UpToDate
        )));
        assert_eq!(service.status_json()["phase"], "up_to_date");
        // 已是最新时没有待安装清单，一键更新被拒绝（并记为失败提示）。
        assert!(!service.start_install(), "已是最新时不应允许安装");
    }

    #[test]
    fn check_failure_is_reported_without_crashing() {
        let cache = cache_path("network-error");
        let transport = Arc::new(FakeTransport::new(vec![Err(UpdateError::Network(
            "boom".into(),
        ))]));
        let mut service = service_with(transport, false, &cache, "v1.0.0");
        service.start_check();
        assert!(wait_for(&mut service, |service| matches!(
            service.phase(),
            UpdatePhase::Failed { .. }
        )));
        assert!(service.status_json()["message"]
            .as_str()
            .unwrap()
            .contains("boom"));
    }

    #[test]
    fn auto_check_fires_once_per_session() {
        let cache = cache_path("auto-once");
        let transport = Arc::new(FakeTransport::new(vec![ok("v2.0.0")]));
        let mut service = service_with(Arc::clone(&transport), true, &cache, "v1.0.0");
        service.maybe_auto_check();
        assert!(wait_for(&mut service, |service| matches!(
            service.phase(),
            UpdatePhase::Available { .. }
        )));
        // 已进入 available 后不再重复检查。
        service.maybe_auto_check();
        assert!(matches!(service.phase(), UpdatePhase::Available { .. }));
        assert_eq!(transport.calls(), 1);
    }

    #[test]
    fn auto_check_is_disabled_by_config() {
        let cache = cache_path("auto-off");
        let transport = Arc::new(FakeTransport::new(vec![ok("v2.0.0")]));
        let mut service = service_with(transport, false, &cache, "v1.0.0");
        service.maybe_auto_check();
        assert_eq!(service.status_json()["phase"], "idle");
        assert!(!service.is_busy());
    }

    /// 启动后先等 `AUTO_CHECK_DELAY`：窗口首帧不能被网络抢带宽。
    ///
    /// 延迟由检查线程自己睡够（而不是让 `maybe_auto_check` 返回 false）：
    /// 否则自动检查的时机就绑死在前端的轮询节奏上。
    #[test]
    fn auto_check_defers_the_request_but_always_schedules_it() {
        let cache = cache_path("auto-delay");
        let transport = Arc::new(FakeTransport::new(vec![ok("v2.0.0")]));
        let mut service = UpdateService::new(
            Arc::clone(&transport) as Arc<dyn UpdateTransport>,
            true,
            String::new(),
        )
        .with_current_version("v1.0.0")
        .with_cache_path(&cache)
        // 只差 150ms 就满启动延迟，测试不用真等 5 秒。
        .with_started_at(Instant::now() - AUTO_CHECK_DELAY + Duration::from_millis(150));
        service.maybe_auto_check();
        assert_eq!(transport.calls(), 0, "启动延迟内不能发请求");
        assert!(service.is_busy(), "请求已经排上，只是还在延迟里");

        // 延迟到点后自动跑完，前端不需要再触发一次。
        assert!(wait_for(&mut service, |service| matches!(
            service.phase(),
            UpdatePhase::Available { .. }
        )));
        assert_eq!(transport.calls(), 1);
    }

    /// 条件请求：第二次检查带 `If-None-Match`；304 复用缓存正文。
    #[test]
    fn second_check_is_conditional_and_304_reuses_the_cache() {
        let cache = cache_path("etag");
        let transport = Arc::new(FakeTransport::new(vec![ok("v2.0.0"), not_modified()]));
        let mut service = service_with(Arc::clone(&transport), false, &cache, "v1.0.0");

        assert!(service.start_check());
        assert!(wait_for(&mut service, |service| matches!(
            service.phase(),
            UpdatePhase::Available { .. }
        )));
        assert_eq!(transport.request_etags(), vec![None]);
        // ETag 落盘。
        let disk = ManifestCache::load(Some(&cache));
        assert_eq!(disk.etag.as_deref(), Some("\"v2.0.0\""));
        assert!(disk.body.contains("v2.0.0"));

        // 30 秒连点保护之后再来一次：必须带 ETag，且 304 之后仍然 available。
        service.manual_checked_at =
            Some(Instant::now() - MANUAL_CHECK_INTERVAL - Duration::from_secs(1));
        assert!(service.start_check());
        assert!(wait_for(&mut service, |service| !service.is_busy()));
        assert_eq!(
            transport.request_etags(),
            vec![None, Some("\"v2.0.0\"".to_string())],
            "第二次必须是条件请求"
        );
        assert!(matches!(service.phase(), UpdatePhase::Available { .. }));
        assert_eq!(service.status_json()["cache"]["last_status"], 304);
    }

    /// 没有缓存文件时 304 是异常响应：不能当成「已是最新」。
    #[test]
    fn not_modified_without_a_cache_is_reported() {
        let cache = cache_path("etag-missing");
        let transport = Arc::new(FakeTransport::new(vec![not_modified()]));
        let mut service = service_with(transport, false, &cache, "v1.0.0");
        service.start_check();
        assert!(wait_for(&mut service, |service| !service.is_busy()));
        assert!(
            matches!(service.phase(), UpdatePhase::Failed { .. }),
            "304 且没有缓存时必须报错，实际: {:?}",
            service.phase()
        );
    }

    /// 限流：读 `Retry-After`，退避期内一个请求都不发，并且退避要落盘。
    #[test]
    fn rate_limit_backs_off_without_retry_storm() {
        let cache = cache_path("rate-limit");
        let transport = Arc::new(FakeTransport::new(vec![
            rate_limited(Some(120)),
            ok("v2.0.0"),
        ]));
        let mut service = service_with(Arc::clone(&transport), false, &cache, "v1.0.0");
        assert!(service.start_check());
        assert!(wait_for(&mut service, |service| !service.is_busy()));
        assert_eq!(transport.calls(), 1);
        assert!(matches!(service.phase(), UpdatePhase::Failed { .. }));

        // 退避期内：手动点也不发请求。
        service.manual_checked_at = None;
        assert!(!service.start_check(), "退避期内不能发请求");
        assert_eq!(transport.calls(), 1);

        // 自动检查同样被退避挡住。
        service.auto_check_launched = false;
        service.maybe_auto_check();
        assert_eq!(transport.calls(), 1);
        assert_eq!(
            ManifestCache::load(Some(&cache))
                .backoff_remaining(super::super::usage::now_unix())
                .is_some(),
            true,
            "退避必须落盘，重启进程也不能继续打 GitHub"
        );
    }

    /// 跨进程限频：新服务实例读到 1 小时内的检查时间就不再请求。
    #[test]
    fn auto_check_is_throttled_across_process_restarts() {
        let cache = cache_path("throttle");
        let first = Arc::new(FakeTransport::new(vec![ok("v1.0.0")]));
        let mut service = service_with(Arc::clone(&first), true, &cache, "v1.0.0");
        service.maybe_auto_check();
        assert!(wait_for(&mut service, |service| !service.is_busy()));
        assert_eq!(first.calls(), 1);

        // 模拟重启：同一份缓存文件，新的服务实例。
        let second = Arc::new(FakeTransport::new(vec![ok("v1.0.0")]));
        let mut restarted = service_with(Arc::clone(&second), true, &cache, "v1.0.0");
        restarted.maybe_auto_check();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(second.calls(), 0, "1 小时内不应重复请求");
    }

    /// 单飞：并发触发只有一个请求在飞，后到的直接复用。
    #[test]
    fn concurrent_checks_produce_a_single_request() {
        let cache = cache_path("single-flight");
        let mut transport = FakeTransport::new(vec![ok("v2.0.0")]);
        transport.delay = Duration::from_millis(150);
        let transport = Arc::new(transport);
        let mut service = service_with(Arc::clone(&transport), false, &cache, "v1.0.0");

        assert!(service.start_check());
        assert!(!service.start_check(), "同一时间只允许一个检查任务");
        assert!(wait_for(&mut service, |service| !service.is_busy()));
        assert_eq!(transport.calls(), 1);
    }

    #[test]
    fn installing_an_unsupported_platform_asset_fails_cleanly() {
        let cache = cache_path("unsupported");
        let transport = Arc::new(FakeTransport::new(vec![ok("v2.0.0")]));
        let mut service = service_with(transport, false, &cache, "v1.0.0");
        assert!(!service.start_install(), "未检查前不应允许安装");
        assert!(matches!(service.phase(), UpdatePhase::Failed { .. }));
    }

    #[test]
    fn busy_service_refuses_a_second_check() {
        let cache = cache_path("busy");
        let mut transport = FakeTransport::new(vec![ok("v2.0.0")]);
        transport.delay = Duration::from_millis(100);
        let mut service = service_with(Arc::new(transport), false, &cache, "v1.0.0");
        assert!(service.start_check());
        assert!(!service.start_check(), "同一时间只允许一个检查任务");
        let _ = wait_for(&mut service, |service| !service.is_busy());
    }

    /// 手动检查的连点保护：30 秒内第二次点击不发请求。
    #[test]
    fn manual_checks_are_coalesced() {
        let cache = cache_path("manual-coalesce");
        let transport = Arc::new(FakeTransport::new(vec![ok("v2.0.0"), ok("v2.0.0")]));
        let mut service = service_with(Arc::clone(&transport), false, &cache, "v1.0.0");
        assert!(service.start_check());
        assert!(wait_for(&mut service, |service| !service.is_busy()));
        assert!(!service.start_check(), "30 秒内重复点击必须合并");
        assert_eq!(transport.calls(), 1);

        // 强制刷新绕过保护。
        assert!(service.start_forced_check());
        assert!(wait_for(&mut service, |service| !service.is_busy()));
        assert_eq!(transport.calls(), 2);
    }

    #[test]
    fn status_reports_an_absolute_download_url_for_relative_manifest_entries() {
        // 只有正式发布平台有资产；其余平台（如 Linux ARM 开发容器）
        // 本就不该给出下载链接，直接跳过。
        let Some(key) = crate::update::platform::current_asset_key() else {
            return;
        };
        let (name, url) = match key {
            crate::update::platform::MACOS_ARM64 => {
                ("muxterm-macos-arm64.dmg", "muxterm-macos-arm64.dmg")
            }
            crate::update::platform::MACOS_X86_64 => {
                ("muxterm-macos-x86_64.dmg", "muxterm-macos-x86_64.dmg")
            }
            crate::update::platform::WINDOWS_X86_64 => {
                ("muxterm-windows-x86_64.zip", "muxterm-windows-x86_64.zip")
            }
            crate::update::platform::LINUX_GUI_X86_64 => (
                "muxterm-gtk-linux-x86_64.tar.gz",
                "muxterm-gtk-linux-x86_64.tar.gz",
            ),
            other => panic!("实际 key={other}"),
        };
        let manifest_json = format!(
            r#"{{"version":"v9.9.9","assets":{{"{key}":{{"name":"{name}","url":"{url}","sha256":"aa"}}}}}}"#
        );

        let cache = cache_path("relative-asset");
        let transport = Arc::new(FakeTransport::new(vec![Ok(ManifestFetch {
            status: 200,
            body: manifest_json,
            etag: None,
            rate_remaining: None,
            rate_reset_unix: None,
            retry_after_seconds: None,
        })]));
        let mut service = UpdateService::new(
            transport,
            false,
            "https://example.invalid/releases/download/v9.9.9/latest.json".into(),
        )
        .with_current_version("v1.0.0")
        .with_cache_path(&cache);
        service.start_check();
        assert!(wait_for(&mut service, |service| matches!(
            service.phase(),
            UpdatePhase::Available { .. }
        )));
        let status = service.status_json();
        assert_eq!(status["asset_name"].as_str(), Some(name));
        let url = status["download_url"].as_str().unwrap();
        assert!(
            url.starts_with("https://example.invalid/releases/download/v9.9.9/"),
            "相对路径必须解析成绝对地址: {url}"
        );
        assert!(
            url.ends_with(name),
            "解析出的地址必须指向当前平台的资产，期望以 {name} 结尾: {url}"
        );
    }

    /// 状态 JSON 必须带「这次检查到底发了什么」：请求地址、状态码、剩余配额。
    #[test]
    fn status_exposes_request_diagnostics() {
        let cache = cache_path("status");
        let transport = Arc::new(FakeTransport::new(vec![ok("v2.0.0")]));
        let mut service = service_with(transport, false, &cache, "v1.0.0");
        service.start_check();
        assert!(wait_for(&mut service, |service| !service.is_busy()));
        let status = service.status_json();
        assert_eq!(status["cache"]["last_status"], 200);
        assert_eq!(status["cache"]["rate_remaining"], 59);
        assert_eq!(status["cache"]["hit"], false);
        assert!(status["manifest_url"]
            .as_str()
            .unwrap()
            .starts_with("https://github.com/"));
    }
}
