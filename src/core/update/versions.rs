//! 设置页「版本」区块的状态机：列版本 → 下载 → 校验 → 解压 → 安装 → 重启。
//!
//! 和 [`super::service`] 的「一键更新」共用下载/校验/安装原语；这里多出来的是
//! GitHub releases 列表、任意版本安装、目录级备份回滚与重启命令构造。
//!
//! 网络与磁盘都在后台线程；FFI 主线程只 poll 状态，不阻塞 UI。

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::install::{
    self, installed_version, sha256_file, InstallOutcome, UpdateError, APP_DIR_ENV,
};
use super::releases::{
    cache_label, describe_http_error_at, format_unix_minutes, format_wait, latest_version,
    parse_checksum_file, parse_releases, retry_delay_seconds, same_version, RefreshMode,
    ReleaseCache, ReleaseError, ReleaseFeed, ReleaseInfo, RELEASES_API_URL,
};
use super::service::VERSION_ENV;
use super::usage::{
    new_session_id, now_unix, VersionUsageHistory, VersionUseSession, HEARTBEAT_SECONDS,
};
use super::NETWORK_TIMEOUT;

/// 覆盖 releases API 地址（本地 mock / 企业镜像）。
pub const RELEASES_URL_ENV: &str = "MUXTERM_RELEASES_API_URL";

/// 下载进度与当前工作阶段，后台线程写、主线程读。
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct VersionProgress {
    pub received: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
}

impl VersionProgress {
    fn snapshot(received: u64, total: Option<u64>) -> Self {
        let percent = total
            .filter(|total| *total > 0)
            .map(|total| ((received.saturating_mul(100) / total).min(100)) as u8);
        Self {
            received,
            total,
            percent,
        }
    }
}

/// 对外可见的版本切换阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionPhase {
    Idle,
    Loading,
    Ready,
    Downloading { version: String },
    Verifying { version: String },
    Extracting { version: String },
    Installing { version: String },
    Installed { version: String },
    Restarting { version: String },
    Failed { message: String },
}

impl VersionPhase {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Loading => "loading",
            Self::Ready => "ready",
            Self::Downloading { .. } => "downloading",
            Self::Verifying { .. } => "verifying",
            Self::Extracting { .. } => "extracting",
            Self::Installing { .. } => "installing",
            Self::Installed { .. } => "installed",
            Self::Restarting { .. } => "restarting",
            Self::Failed { .. } => "failed",
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Loading
                | Self::Downloading { .. }
                | Self::Verifying { .. }
                | Self::Extracting { .. }
                | Self::Installing { .. }
                | Self::Restarting { .. }
        )
    }

    pub fn active_version(&self) -> Option<&str> {
        match self {
            Self::Downloading { version }
            | Self::Verifying { version }
            | Self::Extracting { version }
            | Self::Installing { version }
            | Self::Installed { version }
            | Self::Restarting { version } => Some(version),
            Self::Idle | Self::Loading | Self::Ready | Self::Failed { .. } => None,
        }
    }
}

/// 重启命令；前端可以展示它，Core 负责真正 spawn。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

impl RestartCommand {
    pub fn display(&self) -> String {
        let mut parts = vec![self.program.display().to_string()];
        parts.extend(
            self.args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned()),
        );
        parts.join(" ")
    }
}

/// 启动新进程的抽象；测试注入替身，避免真的开两个 app。
pub trait RestartLauncher: Send + Sync {
    fn launch(&self, command: &RestartCommand) -> Result<(), ReleaseError>;
}

/// 生产实现：spawn 新二进制，当前进程由前端退出。
pub struct ProcessLauncher;

impl RestartLauncher for ProcessLauncher {
    fn launch(&self, command: &RestartCommand) -> Result<(), ReleaseError> {
        crate::os::command(&command.program)
            .args(&command.args)
            .spawn()
            .map(|_| ())
            .map_err(|error| ReleaseError::Io(format!("启动新版本失败: {error}")))
    }
}

/// 网络访问抽象；单元测试不碰真实网络。
pub trait VersionTransport: Send + Sync {
    fn fetch_releases(&self, url: &str, mode: RefreshMode) -> Result<ReleaseFeed, ReleaseError>;
    fn fetch_checksum(&self, url: &str) -> Result<String, ReleaseError>;
    /// 下载资产并报告进度；返回下载内容的 SHA-256。
    fn download(
        &self,
        url: &str,
        destination: &Path,
        progress: &Arc<dyn Fn(u64, Option<u64>) + Send + Sync>,
    ) -> Result<String, ReleaseError>;
}

/// 进程内合并并发刷新。
///
/// 每个 URL 一把锁；调用开始时记下 `started`，拿到锁后若已有「开始时间晚于
/// 本次开始」的结果，说明另一个线程已经完成了同一请求，直接复用。顺序调用
/// （第二次在第一次完成后才开始）不会命中，仍按刷新模式访问网络。
fn request_locks() -> &'static Mutex<HashMap<String, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn request_lock(url: &str) -> Arc<Mutex<()>> {
    let mut locks = request_locks()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    locks
        .entry(url.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn completed_feeds() -> &'static Mutex<HashMap<String, (Instant, ReleaseFeed)>> {
    static COMPLETED: OnceLock<Mutex<HashMap<String, (Instant, ReleaseFeed)>>> = OnceLock::new();
    COMPLETED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn completed_feed(url: &str, started: Instant) -> Option<ReleaseFeed> {
    let map = completed_feeds()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (completed_at, feed) = map.get(url)?;
    (*completed_at >= started).then(|| feed.clone())
}

fn remember_feed(url: &str, feed: &ReleaseFeed) {
    if let Ok(mut map) = completed_feeds().lock() {
        map.insert(url.to_string(), (Instant::now(), feed.clone()));
    }
}

fn rate_limit_until() -> &'static Mutex<HashMap<String, Instant>> {
    static UNTIL: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    UNTIL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn backoff_remaining(url: &str) -> Option<i64> {
    let map = rate_limit_until().lock().ok()?;
    let until = map.get(url)?;
    let remaining = until.saturating_duration_since(Instant::now());
    (!remaining.is_zero()).then(|| remaining.as_secs().max(1) as i64)
}

fn set_backoff(url: &str, seconds: i64) {
    if seconds <= 0 {
        return;
    }
    if let Ok(mut map) = rate_limit_until().lock() {
        map.insert(
            url.to_string(),
            Instant::now() + Duration::from_secs(seconds.min(24 * 3_600) as u64),
        );
    }
}

/// 只在 GitHub 官方 API 上发送 token；自定义镜像地址默认不带凭据。
fn auth_for(url: &str, token: Option<String>) -> Option<String> {
    token
        .filter(|_| url.starts_with("https://api.github.com/"))
        .map(|token| format!("Bearer {token}"))
}

fn auth_header(url: &str) -> Option<String> {
    auth_for(url, github_token())
}

/// 读取可选的 GitHub token：`GITHUB_TOKEN` 优先，其次 `GH_TOKEN`。
pub fn github_token() -> Option<String> {
    ["GITHUB_TOKEN", "GH_TOKEN"].iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

/// 基于 ureq 的生产实现。
///
/// `cache_path` 为 `None` 时不做磁盘缓存（测试默认如此），生产用
/// [`HttpVersionTransport::default_cache_path`]。
pub struct HttpVersionTransport {
    cache_path: Option<PathBuf>,
}

impl Default for HttpVersionTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpVersionTransport {
    /// 无磁盘缓存：每次按请求模式访问网络。
    pub fn new() -> Self {
        Self { cache_path: None }
    }

    /// 带磁盘缓存；缓存正文、ETag 与时间戳。
    pub fn with_cache_path(path: impl Into<PathBuf>) -> Self {
        Self {
            cache_path: Some(path.into()),
        }
    }

    /// 生产缓存位置：`~/.cache/muxterm/updates/releases-cache.json`。
    pub fn default_cache_path() -> PathBuf {
        super::staging_dir().join("releases-cache.json")
    }

    fn load_cache(&self, url: &str) -> Option<ReleaseCache> {
        let cache = ReleaseCache::load(self.cache_path.as_deref()?)?;
        (cache.url == url).then_some(cache)
    }

    fn save_cache(&self, cache: &ReleaseCache) {
        let Some(path) = self.cache_path.as_deref() else {
            return;
        };
        if let Err(error) = cache.save(path) {
            tracing::warn!(target = "muxterm::update", "版本列表缓存写入失败: {error}");
        }
    }

    fn cached_fallback(&self, url: &str, notice: String) -> Option<ReleaseFeed> {
        let cache = self.load_cache(url)?;
        cache.feed(true, Some(notice))
    }

    fn get_text(url: &str) -> Result<String, ReleaseError> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(NETWORK_TIMEOUT))
            .http_status_as_error(false)
            .user_agent(concat!("muxterm/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        let mut request = agent
            .get(url)
            .header("Accept", "application/vnd.github+json");
        if let Some(auth) = auth_header(url) {
            request = request.header("Authorization", &auth);
        }
        let mut response = request
            .call()
            .map_err(|error| ReleaseError::Network(error.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|error| ReleaseError::Network(error.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(describe_http_error_at(
                status,
                response
                    .headers()
                    .get("x-ratelimit-remaining")
                    .and_then(|value| value.to_str().ok()),
                response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok()),
                response
                    .headers()
                    .get("x-ratelimit-reset")
                    .and_then(|value| value.to_str().ok()),
                &body,
                super::usage::now_unix(),
            ));
        }
        Ok(body)
    }

    fn fetch_releases_mode(
        &self,
        url: &str,
        mode: RefreshMode,
    ) -> Result<ReleaseFeed, ReleaseError> {
        let started = Instant::now();
        let lock = request_lock(url);
        let _guard = lock.lock().unwrap_or_else(|error| error.into_inner());
        // 并发双击「刷新」只产生一次网络请求；后到的线程复用已完成结果。
        if mode != RefreshMode::Cached {
            if let Some(feed) = completed_feed(url, started) {
                return Ok(feed);
            }
        }
        let result = self.fetch_releases_uncached(url, mode);
        // 缓存模式没有发请求，不能让后续手动刷新复用它。
        if mode != RefreshMode::Cached {
            if let Ok(feed) = &result {
                remember_feed(url, feed);
            }
        }
        result
    }

    fn fetch_releases_uncached(
        &self,
        url: &str,
        mode: RefreshMode,
    ) -> Result<ReleaseFeed, ReleaseError> {
        let now = super::usage::now_unix();
        let cache = self.load_cache(url);

        // 缓存新鲜时直接返回，不发请求；强制刷新跳过这一步。
        if mode == RefreshMode::Cached {
            if let Some(cache) = cache.as_ref().filter(|cache| cache.is_fresh(now)) {
                if let Some(feed) = cache.feed(false, None) {
                    return Ok(feed);
                }
            }
        }

        // 上次限流仍在退避窗口内：不再打 GitHub，直接降级缓存或报错。
        if let Some(remaining) = backoff_remaining(url) {
            if let Some(feed) = self.cached_fallback(
                url,
                format!(
                    "GitHub 限流，已显示{}；{}后自动重试",
                    cache_label(now, cache.as_ref().map(|cache| cache.fetched_at))
                        .unwrap_or_else(|| "上次的缓存".into()),
                    format_wait(remaining)
                ),
            ) {
                return Ok(feed);
            }
            return Err(ReleaseError::RateLimited {
                retry_after: Some(format_wait(remaining)),
            });
        }

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(NETWORK_TIMEOUT))
            .http_status_as_error(false)
            .user_agent(concat!("muxterm/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        let mut request = agent
            .get(url)
            .header("Accept", "application/vnd.github+json");
        if let Some(auth) = auth_header(url) {
            request = request.header("Authorization", &auth);
        }
        if mode != RefreshMode::Force {
            if let Some(etag) = cache.as_ref().and_then(|cache| cache.etag.as_deref()) {
                request = request.header("If-None-Match", etag);
            }
        }
        let mut response = match request.call() {
            Ok(response) => response,
            Err(error) => {
                if let Some(feed) = self.cached_fallback(
                    url,
                    format!(
                        "网络不可用，已显示{}",
                        cache_label(now, cache.as_ref().map(|cache| cache.fetched_at))
                            .unwrap_or_else(|| "上次的缓存".into())
                    ),
                ) {
                    return Ok(feed);
                }
                return Err(ReleaseError::Network(error.to_string()));
            }
        };
        let status = response.status().as_u16();

        if status == 304 {
            let Some(mut cache) = cache else {
                return Err(ReleaseError::Http {
                    status,
                    message: "服务器返回 304，但本地没有缓存".into(),
                });
            };
            cache.checked_at = now;
            self.save_cache(&cache);
            let Some(feed) = cache.feed(false, None) else {
                return Err(ReleaseError::Json("缓存的版本列表已损坏".into()));
            };
            return Ok(feed);
        }

        let remaining = response
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let reset = response
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let etag = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|error| ReleaseError::Network(error.to_string()))?;

        if !(200..300).contains(&status) {
            let limited = status == 429
                || (status == 403
                    && (remaining
                        .as_deref()
                        .is_some_and(|value| value.trim() == "0")
                        || body.to_ascii_lowercase().contains("rate limit")));
            if limited {
                let delay = retry_delay_seconds(retry_after.as_deref(), reset.as_deref(), now)
                    .unwrap_or(60);
                set_backoff(url, delay);
                if let Some(feed) = self.cached_fallback(
                    url,
                    format!(
                        "GitHub 限流，已显示{}；{}后重试",
                        cache_label(now, cache.as_ref().map(|cache| cache.fetched_at))
                            .unwrap_or_else(|| "上次的缓存".into()),
                        format_wait(delay)
                    ),
                ) {
                    return Ok(feed);
                }
                return Err(ReleaseError::RateLimited {
                    retry_after: Some(format_wait(delay)),
                });
            }
            if status >= 500 {
                if let Some(feed) = self.cached_fallback(
                    url,
                    format!(
                        "GitHub 暂时不可用，已显示{}",
                        cache_label(now, cache.as_ref().map(|cache| cache.fetched_at))
                            .unwrap_or_else(|| "上次的缓存".into())
                    ),
                ) {
                    return Ok(feed);
                }
            }
            return Err(describe_http_error_at(
                status,
                remaining.as_deref(),
                retry_after.as_deref(),
                reset.as_deref(),
                &body,
                now,
            ));
        }

        let releases = parse_releases(&body)?;
        let cache = ReleaseCache {
            url: url.to_string(),
            etag,
            body,
            fetched_at: now,
            checked_at: now,
        };
        self.save_cache(&cache);
        Ok(ReleaseFeed::network(releases, now))
    }
}

impl VersionTransport for HttpVersionTransport {
    fn fetch_releases(&self, url: &str, mode: RefreshMode) -> Result<ReleaseFeed, ReleaseError> {
        self.fetch_releases_mode(url, mode)
    }

    fn fetch_checksum(&self, url: &str) -> Result<String, ReleaseError> {
        let text = Self::get_text(url)?;
        parse_checksum_file(&text).ok_or_else(|| ReleaseError::InvalidChecksum {
            version: url.rsplit('/').next().unwrap_or_default().to_string(),
        })
    }

    fn download(
        &self,
        url: &str,
        destination: &Path,
        progress: &Arc<dyn Fn(u64, Option<u64>) + Send + Sync>,
    ) -> Result<String, ReleaseError> {
        let mut report = |received, total| progress(received, total);
        install::download_with_progress(url, destination, &mut report).map_err(map_update_error)
    }
}

fn map_update_error(error: UpdateError) -> ReleaseError {
    match error {
        UpdateError::ChecksumMismatch { expected, actual } => {
            ReleaseError::ChecksumMismatch { expected, actual }
        }
        UpdateError::Network(message) => ReleaseError::Network(message),
        UpdateError::Io(error) => ReleaseError::Io(error.to_string()),
        other => ReleaseError::Io(other.to_string()),
    }
}

/// 后台线程与主线程共享的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerStage {
    Checksum,
    Download,
    Verify,
    Extract,
    Install,
}

#[derive(Debug, Default)]
struct SharedProgress {
    stage: Option<WorkerStage>,
    progress: VersionProgress,
    version: Option<String>,
}

enum Outcome {
    Listed(Result<ReleaseFeed, ReleaseError>),
    Installed(Result<InstallOutcome, ReleaseError>),
}

/// 设置页版本切换的 Core 服务。
pub struct VersionService {
    current_version: String,
    api_url: String,
    install_root: PathBuf,
    transport: Arc<dyn VersionTransport>,
    launcher: Arc<dyn RestartLauncher>,
    releases: Vec<ReleaseInfo>,
    releases_cache_at: Option<i64>,
    releases_stale: bool,
    releases_notice: Option<String>,
    latest: Option<String>,
    phase: VersionPhase,
    progress: VersionProgress,
    shared: Arc<Mutex<SharedProgress>>,
    pending: Option<Receiver<Outcome>>,
    events: VecDeque<serde_json::Value>,
    last_backup: Option<PathBuf>,
    installed: Option<String>,
    usage: VersionUsageHistory,
    usage_path: Option<PathBuf>,
    usage_session_id: Option<String>,
    usage_started_at: Option<i64>,
    usage_last_checkpoint: i64,
}

impl Default for VersionService {
    fn default() -> Self {
        Self::http()
    }
}

impl VersionService {
    /// 生产构造：读环境变量覆盖，使用 GitHub API 与默认安装目录。
    pub fn http() -> Self {
        let current = std::env::var(VERSION_ENV)
            .ok()
            .filter(|version| !version.trim().is_empty())
            .unwrap_or_else(|| super::BUILD_VERSION.to_string());
        let api_url = std::env::var(RELEASES_URL_ENV)
            .ok()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| RELEASES_API_URL.to_string());
        let install_root = install::default_install_root().unwrap_or_else(|_| {
            std::env::temp_dir()
                .join(std::env::var_os(APP_DIR_ENV).unwrap_or_else(|| OsString::from("Muxterm")))
        });
        Self::with_parts(
            Arc::new(HttpVersionTransport::with_cache_path(
                HttpVersionTransport::default_cache_path(),
            )),
            Arc::new(ProcessLauncher),
            current,
            api_url,
            install_root,
        )
    }

    pub fn with_parts(
        transport: Arc<dyn VersionTransport>,
        launcher: Arc<dyn RestartLauncher>,
        current_version: impl Into<String>,
        api_url: impl Into<String>,
        install_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            current_version: current_version.into(),
            api_url: api_url.into(),
            install_root: install_root.into(),
            transport,
            launcher,
            releases: Vec::new(),
            releases_cache_at: None,
            releases_stale: false,
            releases_notice: None,
            latest: None,
            phase: VersionPhase::Idle,
            progress: VersionProgress::default(),
            shared: Arc::new(Mutex::new(SharedProgress::default())),
            pending: None,
            events: VecDeque::new(),
            last_backup: None,
            installed: None,
            usage: VersionUsageHistory::new(),
            usage_path: None,
            usage_session_id: None,
            usage_started_at: None,
            usage_last_checkpoint: 0,
        }
    }

    /// 开始记录当前版本的使用会话。只在内存里记开始时间，不写盘。
    pub fn start_usage_tracking(&mut self) {
        if self.usage_path.is_some() {
            return;
        }
        let Some(path) = VersionUsageHistory::default_path() else {
            return;
        };
        self.track_usage_at(path);
    }

    /// 测试与自定义布局：从指定文件读历史，当前会话只放内存。
    pub fn track_usage_at(&mut self, path: PathBuf) {
        let now = now_unix();
        self.usage = VersionUsageHistory::load(&path);
        self.usage_path = Some(path);
        self.usage_session_id = Some(new_session_id());
        self.usage_started_at = Some(now);
        self.usage_last_checkpoint = now;
    }

    /// 每小时追加一条检查点；主事件泵调用，到时才写。
    pub fn heartbeat_if_due(&mut self) {
        if self.usage_path.is_none() || self.usage_session_id.is_none() {
            return;
        }
        let Some(started_at) = self.usage_started_at else {
            return;
        };
        let now = now_unix();
        if now.saturating_sub(self.usage_last_checkpoint) < HEARTBEAT_SECONDS {
            return;
        }
        let Some(path) = self.usage_path.clone() else {
            return;
        };
        let Some(session_id) = self.usage_session_id.clone() else {
            return;
        };
        self.usage_last_checkpoint = now;
        if let Err(error) = VersionUsageHistory::append_checkpoint(
            &path,
            &session_id,
            &self.current_version,
            started_at,
            now,
        ) {
            tracing::warn!(
                target = "muxterm::update",
                "版本使用检查点写入失败: {error}"
            );
        }
    }

    pub fn current_version(&self) -> &str {
        &self.current_version
    }

    pub fn install_root(&self) -> &Path {
        &self.install_root
    }

    pub fn phase(&self) -> &VersionPhase {
        &self.phase
    }

    pub fn releases(&self) -> &[ReleaseInfo] {
        &self.releases
    }

    pub fn is_busy(&self) -> bool {
        self.pending.is_some() || self.phase.is_busy()
    }

    /// 启动版本列表刷新：手动刷新绕过 TTL，但仍用 ETag 条件请求。
    pub fn start_refresh(&mut self) -> bool {
        self.start_refresh_with_mode(RefreshMode::Manual)
    }

    /// 自动加载：缓存新鲜时直接返回，不发网络请求。
    pub fn start_refresh_cached(&mut self) -> bool {
        self.start_refresh_with_mode(RefreshMode::Cached)
    }

    /// 强制刷新：绕过 TTL 与 ETag，完整拉取（失败时仍回退缓存）。
    pub fn start_refresh_force(&mut self) -> bool {
        self.start_refresh_with_mode(RefreshMode::Force)
    }

    fn start_refresh_with_mode(&mut self, mode: RefreshMode) -> bool {
        if self.is_busy() {
            return false;
        }
        let transport = self.transport.clone();
        let url = self.api_url.clone();
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("muxterm-versions-list".into())
            .spawn(move || {
                let result = transport.fetch_releases(&url, mode);
                let _ = sender.send(Outcome::Listed(result));
            });
        if spawned.is_err() {
            self.set_failed(
                ReleaseError::Io("无法启动版本列表线程".into()).to_string(),
                "io",
            );
            return false;
        }
        self.pending = Some(receiver);
        self.last_backup = None;
        self.set_phase(VersionPhase::Loading, None);
        true
    }

    /// 安装指定版本。`version` 来自列表里的原始 tag。
    pub fn start_install(&mut self, version: &str) -> Result<bool, ReleaseError> {
        if self.is_busy() {
            return Err(ReleaseError::Busy);
        }
        let Some(spec) = super::platform::current_spec() else {
            return Err(ReleaseError::UnsupportedPlatform);
        };
        let release = self
            .releases
            .iter()
            .find(|release| same_version(&release.version, version))
            .cloned()
            .ok_or_else(|| ReleaseError::MissingAsset {
                version: version.to_string(),
                platform: spec.label.to_string(),
            })?;
        let asset = release
            .asset
            .clone()
            .ok_or_else(|| ReleaseError::MissingAsset {
                version: release.version.clone(),
                platform: spec.label.to_string(),
            })?;
        let checksum_url =
            asset
                .checksum_url
                .clone()
                .ok_or_else(|| ReleaseError::MissingChecksum {
                    version: release.version.clone(),
                })?;

        let transport = self.transport.clone();
        let shared = self.shared.clone();
        let install_root = self.install_root.clone();
        let install_version = release.version.clone();
        let asset_name = asset.name.clone();
        let asset_url = asset.url.clone();
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("muxterm-versions-install".into())
            .spawn(move || {
                let result = install_version_now(
                    transport.as_ref(),
                    &shared,
                    &install_version,
                    &asset_name,
                    &asset_url,
                    &checksum_url,
                    &install_root,
                );
                let _ = sender.send(Outcome::Installed(result));
            });
        if spawned.is_err() {
            self.set_failed(
                ReleaseError::Io("无法启动版本安装线程".into()).to_string(),
                "io",
            );
            return Err(ReleaseError::Io("无法启动版本安装线程".into()));
        }
        self.pending = Some(receiver);
        self.last_backup = None;
        self.progress = VersionProgress::default();
        self.set_phase(
            VersionPhase::Downloading {
                version: release.version.clone(),
            },
            None,
        );
        Ok(true)
    }

    /// 主线程 poll：采纳后台结果，更新阶段与进度。
    pub fn poll(&mut self) {
        self.sync_progress();
        let Some(receiver) = self.pending.as_ref() else {
            return;
        };
        let outcome = match receiver.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.set_failed("版本任务线程意外退出".into(), "thread");
                return;
            }
        };
        self.pending = None;
        match outcome {
            Outcome::Listed(Ok(feed)) => {
                self.latest = latest_version(&feed.releases).map(str::to_string);
                self.releases = feed.releases;
                self.releases_cache_at = feed.cache_at;
                self.releases_stale = feed.stale;
                self.releases_notice = feed.notice;
                self.set_phase(VersionPhase::Ready, None);
            }
            Outcome::Listed(Err(error)) => {
                self.set_failed(error.to_string(), error.code());
            }
            Outcome::Installed(Ok(outcome)) => {
                self.installed = Some(outcome.version.clone());
                self.last_backup = outcome.backup.clone();
                self.progress = VersionProgress {
                    received: self.progress.received,
                    total: self.progress.total,
                    percent: Some(100),
                };
                self.set_phase(
                    VersionPhase::Installed {
                        version: outcome.version,
                    },
                    None,
                );
            }
            Outcome::Installed(Err(error)) => {
                self.set_failed(error.to_string(), error.code());
            }
        }
    }

    fn sync_progress(&mut self) {
        let Ok(shared) = self.shared.lock() else {
            return;
        };
        if shared.stage.is_none() {
            return;
        }
        let version = shared.version.clone().unwrap_or_default();
        let progress = shared.progress;
        let next = match shared.stage {
            Some(WorkerStage::Checksum | WorkerStage::Download) => {
                VersionPhase::Downloading { version }
            }
            Some(WorkerStage::Verify) => VersionPhase::Verifying { version },
            Some(WorkerStage::Extract) => VersionPhase::Extracting { version },
            Some(WorkerStage::Install) => VersionPhase::Installing { version },
            None => return,
        };
        drop(shared);
        self.progress = progress;
        if self.phase != next {
            self.set_phase(next, None);
        }
    }

    /// 用户点击重启前调用：确认安装目录里有新二进制并构造命令。
    pub fn restart_command(&self) -> Result<RestartCommand, ReleaseError> {
        let program = if cfg!(target_os = "macos") {
            self.install_root
                .join("Contents")
                .join("MacOS")
                .join("Muxterm")
        } else {
            self.install_root.join(super::platform::executable_name())
        };
        if !program.is_file() {
            return Err(ReleaseError::Io(format!(
                "安装目录里没有可执行文件: {}",
                program.display()
            )));
        }
        let args = std::env::args_os().skip(1).collect();
        Ok(RestartCommand { program, args })
    }

    /// 启动新版本；spawn 失败时用备份回滚，保持可用的旧版本。
    pub fn restart(&mut self) -> Result<RestartCommand, ReleaseError> {
        let command = self.restart_command()?;
        let version = self
            .installed
            .clone()
            .or_else(|| installed_version(&self.install_root))
            .unwrap_or_else(|| self.current_version.clone());
        self.set_phase(
            VersionPhase::Restarting {
                version: version.clone(),
            },
            None,
        );
        if let Err(error) = self.launcher.launch(&command) {
            // 新版本起不来：把备份换回去，用户至少还能继续用旧版本。
            // 备份路径跨进程保存在安装目录的 BACKUP 文件里。
            let backup = self
                .last_backup
                .clone()
                .or_else(|| install::recorded_backup(&self.install_root));
            if let Some(backup) = backup {
                if let Err(rollback) = install::rollback_linux_install(&self.install_root, &backup)
                {
                    self.set_failed(
                        format!("{error}；回滚也失败: {rollback}"),
                        "restart_rollback_failed",
                    );
                    return Err(error);
                }
                self.set_failed(format!("{error}；已回滚到旧版本"), "restart_failed");
            } else {
                self.set_failed(error.to_string(), "restart_failed");
            }
            return Err(error);
        }
        Ok(command)
    }

    /// 状态 JSON。前端只读这个结构，不推断文件名或安装路径。
    pub fn status_json(&self) -> serde_json::Value {
        let supported = super::platform::current_spec().is_some();
        let now = now_unix();
        let releases: Vec<_> = self
            .releases
            .iter()
            .map(|release| {
                serde_json::json!({
                    "version": release.version,
                    "published_at": release.published_at,
                    "prerelease": release.prerelease,
                    "is_current": same_version(&release.version, &self.current_version),
                    "is_latest": self
                        .latest
                        .as_deref()
                        .is_some_and(|latest| same_version(latest, &release.version)),
                    "has_asset": release.has_asset(),
                    "asset_name": release.asset.as_ref().map(|asset| asset.name.clone()),
                    "asset_size": release.asset.as_ref().map(|asset| asset.size),
                })
            })
            .collect();
        let installed = installed_version(&self.install_root).or_else(|| self.installed.clone());
        let restart_command = self.restart_command().ok().map(|command| command.display());
        let usage: Vec<_> = self
            .usage
            .summarize(
                self.usage_started_at
                    .map(|started_at| (self.current_version.as_str(), started_at)),
                now_unix(),
            )
            .into_iter()
            .map(|summary| {
                serde_json::json!({
                    "version": summary.version,
                    "first_used_at": summary.first_used_at,
                    "last_used_at": summary.last_used_at,
                    "total_seconds": summary.total_seconds,
                    "session_count": summary.session_count,
                    "current": summary.current,
                    "first_used_label": format_unix_minutes(summary.first_used_at),
                    "last_used_label": format_unix_minutes(summary.last_used_at),
                    "current_since_label": summary.current_since.and_then(format_unix_minutes),
                })
            })
            .collect();
        serde_json::json!({
            "supported": supported,
            "current_version": self.current_version,
            "installed_version": installed,
            "latest_version": self.latest,
            "phase": self.phase.name(),
            "active_version": self.phase.active_version(),
            "message": match &self.phase {
                VersionPhase::Failed { message } => Some(message.clone()),
                _ => None,
            },
            "progress": self.progress,
            "install_dir": self.install_root.display().to_string(),
            "restart_command": restart_command,
            "releases": releases,
            "releases_cached_at": self.releases_cache_at,
            "releases_stale": self.releases_stale,
            "releases_notice": self.releases_notice,
            "cache_label": self
                .releases_stale
                .then(|| cache_label(now, self.releases_cache_at))
                .flatten(),
            "token_configured": github_token().is_some(),
            "usage": usage,
            "busy": self.is_busy(),
        })
    }

    pub fn take_events_json(&mut self) -> serde_json::Value {
        let events: Vec<_> = self.events.drain(..).collect();
        serde_json::json!({ "events": events })
    }

    fn set_phase(&mut self, phase: VersionPhase, _extra: Option<String>) {
        if self.phase == phase {
            return;
        }
        self.phase = phase;
        self.events.push_back(serde_json::json!({
            "type": "version-status",
            "status": self.status_json(),
        }));
    }

    fn set_failed(&mut self, message: String, _code: &'static str) {
        self.set_phase(VersionPhase::Failed { message }, None);
    }
}

impl Drop for VersionService {
    fn drop(&mut self) {
        let (Some(path), Some(session_id), Some(started_at)) = (
            &self.usage_path,
            &self.usage_session_id,
            self.usage_started_at,
        ) else {
            return;
        };
        let session = VersionUseSession {
            version: self.current_version.clone(),
            started_at,
            ended_at: now_unix().max(started_at),
        };
        if let Err(error) = VersionUsageHistory::append_complete(path, session_id, &session) {
            tracing::warn!(target = "muxterm::update", "版本使用记录追加失败: {error}");
        }
    }
}

fn install_version_now(
    transport: &dyn VersionTransport,
    shared: &Arc<Mutex<SharedProgress>>,
    version: &str,
    asset_name: &str,
    asset_url: &str,
    checksum_url: &str,
    install_root: &Path,
) -> Result<InstallOutcome, ReleaseError> {
    set_stage(shared, WorkerStage::Checksum, version, 0, None);
    let expected = transport.fetch_checksum(checksum_url)?;

    let staging = super::staging_dir()
        .join("versions")
        .join(
            install_root
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("default"),
        )
        .join(version.trim_start_matches('v'));
    std::fs::create_dir_all(&staging).map_err(|error| ReleaseError::Io(error.to_string()))?;
    let archive = staging.join(asset_name);
    let progress: Arc<dyn Fn(u64, Option<u64>) + Send + Sync> = {
        let shared = shared.clone();
        let version = version.to_string();
        Arc::new(move |received, total| {
            set_stage(&shared, WorkerStage::Download, &version, received, total);
        })
    };
    let actual = transport.download(asset_url, &archive, &progress)?;
    if expected != actual {
        let _ = std::fs::remove_file(&archive);
        return Err(ReleaseError::ChecksumMismatch { expected, actual });
    }
    // 传输层可能不返回真实摘要；以落盘文件的摘要为准再核一次。
    set_stage(shared, WorkerStage::Verify, version, 0, None);
    let file_digest = sha256_file(&archive).map_err(map_update_error)?;
    if file_digest != expected {
        let _ = std::fs::remove_file(&archive);
        return Err(ReleaseError::ChecksumMismatch {
            expected,
            actual: file_digest,
        });
    }

    set_stage(shared, WorkerStage::Extract, version, 0, None);
    let kind = install::bundle_kind(asset_name).map_err(map_update_error)?;
    if kind == install::BundleKind::MacOsDmg {
        // DMG 由 hdiutil 挂载后整包替换，不能走目录解压。
        return install::install_macos_version(&archive, install_root, version)
            .map_err(map_update_error);
    }
    // 解压到安装目录的同级临时目录：后续 rename 不跨文件系统。
    let staging_root = install::install_staging_path(install_root).map_err(map_update_error)?;
    if let Err(error) = install::extract_archive(&archive, &staging_root) {
        let _ = std::fs::remove_dir_all(&staging_root);
        return Err(map_update_error(error));
    }
    if install::find_extracted_binary(&staging_root, super::platform::executable_name()).is_none() {
        let _ = std::fs::remove_dir_all(&staging_root);
        return Err(ReleaseError::Io(format!(
            "安装包里没有 {}",
            super::platform::executable_name()
        )));
    }
    set_stage(shared, WorkerStage::Install, version, 0, None);
    let _ = std::fs::remove_dir_all(&staging);
    install::install_extracted_directory(&staging_root, install_root, version)
        .map_err(map_update_error)
}

fn set_stage(
    shared: &Arc<Mutex<SharedProgress>>,
    stage: WorkerStage,
    version: &str,
    received: u64,
    total: Option<u64>,
) {
    let Ok(mut shared) = shared.lock() else {
        return;
    };
    shared.stage = Some(stage);
    shared.version = Some(version.to_string());
    shared.progress = VersionProgress::snapshot(received, total);
}

#[cfg(test)]
mod tests {
    use super::super::releases::{fs_version, versioned_linux_asset};
    use super::*;
    use sha2::Digest;
    use std::time::{Duration, Instant};

    fn sha256(bytes: &[u8]) -> String {
        let mut hasher = sha2::Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    fn archive_bytes(binary: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let encoder = flate2::write::GzEncoder::new(&mut bytes, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(binary.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, "muxterm", binary).unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        bytes
    }

    struct FakeTransport {
        releases: Vec<ReleaseInfo>,
        bytes: Vec<u8>,
        checksum: String,
        release_error: Option<ReleaseError>,
        downloaded: Mutex<Vec<String>>,
    }

    impl FakeTransport {
        fn new(version: &str, binary: &[u8]) -> Self {
            let archive = archive_bytes(binary);
            let checksum = sha256(&archive);
            let bytes = archive.clone();
            let asset_name = versioned_linux_asset(version);
            let release = ReleaseInfo {
                version: version.to_string(),
                published_at: Some("2026-01-02T03:04:05Z".into()),
                prerelease: false,
                asset: Some(super::super::releases::ReleaseAsset {
                    name: asset_name.clone(),
                    url: format!("https://example.invalid/{asset_name}"),
                    size: archive.len() as u64,
                    checksum_name: Some(format!("{asset_name}.sha256")),
                    checksum_url: Some(format!("https://example.invalid/{asset_name}.sha256")),
                    digest: None,
                }),
            };
            Self {
                releases: vec![release],
                bytes,
                checksum,
                release_error: None,
                downloaded: Mutex::new(Vec::new()),
            }
        }
    }

    impl VersionTransport for FakeTransport {
        fn fetch_releases(
            &self,
            _url: &str,
            _mode: RefreshMode,
        ) -> Result<ReleaseFeed, ReleaseError> {
            if let Some(error) = &self.release_error {
                return Err(error.clone());
            }
            Ok(ReleaseFeed::network(self.releases.clone(), 1_700_000_000))
        }

        fn fetch_checksum(&self, _url: &str) -> Result<String, ReleaseError> {
            Ok(self.checksum.clone())
        }

        fn download(
            &self,
            url: &str,
            destination: &Path,
            progress: &Arc<dyn Fn(u64, Option<u64>) + Send + Sync>,
        ) -> Result<String, ReleaseError> {
            self.downloaded.lock().unwrap().push(url.to_string());
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            progress(0, Some(self.bytes.len() as u64));
            std::fs::write(destination, &self.bytes).unwrap();
            progress(self.bytes.len() as u64, Some(self.bytes.len() as u64));
            Ok(self.checksum.clone())
        }
    }

    struct FakeLauncher {
        fail: bool,
        launched: Mutex<Vec<String>>,
    }

    impl RestartLauncher for FakeLauncher {
        fn launch(&self, command: &RestartCommand) -> Result<(), ReleaseError> {
            self.launched.lock().unwrap().push(command.display());
            if self.fail {
                Err(ReleaseError::Io("模拟 spawn 失败".into()))
            } else {
                Ok(())
            }
        }
    }

    fn service(
        transport: Arc<dyn VersionTransport>,
        launcher: Arc<dyn RestartLauncher>,
        install_root: &Path,
    ) -> VersionService {
        VersionService::with_parts(
            transport,
            launcher,
            "v1.0.0",
            "https://example.invalid/releases",
            install_root,
        )
    }

    fn wait_for(service: &mut VersionService, predicate: impl Fn(&VersionService) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            service.poll();
            if predicate(service) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "muxterm-version-service-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn lists_versions_and_marks_latest() {
        let root = temp_root("list");
        let transport = Arc::new(FakeTransport::new("v2.0.0", b"new"));
        let mut service = service(
            transport,
            Arc::new(FakeLauncher {
                fail: false,
                launched: Mutex::new(Vec::new()),
            }),
            &root,
        );
        assert!(service.start_refresh());
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Ready)
        }));
        let status = service.status_json();
        assert_eq!(status["latest_version"], "v2.0.0");
        assert_eq!(status["current_version"], "v1.0.0");
        assert_eq!(status["releases"][0]["version"], "v2.0.0");
        assert_eq!(status["releases"][0]["is_latest"], true);
        assert_eq!(status["releases"][0]["is_current"], false);
        assert_eq!(
            status["releases"][0]["published_at"],
            "2026-01-02T03:04:05Z"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// tar.gz 安装布局（`<root>/muxterm` + `VERSION`）是 Linux 的产物：
    /// macOS 走 DMG 的 `.app` bundle，`restart_command` 找的是
    /// `Contents/MacOS/Muxterm`。这些断言只在非 macOS 上成立。
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn installs_selected_version_and_reports_progress() {
        let root = temp_root("install");
        let transport = Arc::new(FakeTransport::new("v2.0.0", b"new-binary"));
        let launcher = Arc::new(FakeLauncher {
            fail: false,
            launched: Mutex::new(Vec::new()),
        });
        let mut service = service(transport.clone(), launcher.clone(), &root);
        service.start_refresh();
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Ready)
        }));
        service.start_install("v2.0.0").unwrap();
        assert!(
            wait_for(&mut service, |service| {
                matches!(service.phase(), VersionPhase::Installed { .. })
            }),
            "status={}",
            service.status_json()
        );
        assert_eq!(std::fs::read(root.join("muxterm")).unwrap(), b"new-binary");
        assert_eq!(installed_version(&root).as_deref(), Some("v2.0.0"));
        let status = service.status_json();
        assert_eq!(status["phase"], "installed");
        assert_eq!(status["progress"]["percent"], 100);
        assert_eq!(
            transport.downloaded.lock().unwrap().as_slice(),
            ["https://example.invalid/muxterm-linux-x86_64-v2.0.0.tar.gz"]
        );

        let command = service.restart().unwrap();
        assert_eq!(command.program, root.join("muxterm"));
        assert_eq!(launcher.launched.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn checksum_mismatch_keeps_the_current_install() {
        let root = temp_root("checksum");
        std::fs::write(root.join("muxterm"), b"old").unwrap();
        crate::update::install::write_version_marker(&root, "v1.0.0").unwrap();
        let mut transport = FakeTransport::new("v2.0.0", b"new");
        transport.checksum = "00".repeat(32);
        let mut service = service(
            Arc::new(transport),
            Arc::new(FakeLauncher {
                fail: false,
                launched: Mutex::new(Vec::new()),
            }),
            &root,
        );
        service.start_refresh();
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Ready)
        }));
        service.start_install("v2.0.0").unwrap();
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Failed { .. })
        }));
        assert_eq!(std::fs::read(root.join("muxterm")).unwrap(), b"old");
        assert_eq!(installed_version(&root).as_deref(), Some("v1.0.0"));
        assert!(
            service.status_json()["message"]
                .as_str()
                .unwrap()
                .contains("校验失败"),
            "status={}",
            service.status_json()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// tar.gz 安装布局（`<root>/muxterm` + `VERSION`）是 Linux 的产物：
    /// macOS 走 DMG 的 `.app` bundle，`restart_command` 找的是
    /// `Contents/MacOS/Muxterm`。这些断言只在非 macOS 上成立。
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn restart_failure_rolls_back_to_the_previous_version() {
        let root = temp_root("restart");
        std::fs::write(root.join("muxterm"), b"old").unwrap();
        crate::update::install::write_version_marker(&root, "v1.0.0").unwrap();
        let transport = Arc::new(FakeTransport::new("v2.0.0", b"new"));
        let launcher = Arc::new(FakeLauncher {
            fail: true,
            launched: Mutex::new(Vec::new()),
        });
        let mut service = service(transport, launcher, &root);
        service.start_refresh();
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Ready)
        }));
        service.start_install("v2.0.0").unwrap();
        assert!(
            wait_for(&mut service, |service| {
                matches!(service.phase(), VersionPhase::Installed { .. })
            }),
            "status={}",
            service.status_json()
        );
        assert!(service.restart().is_err());
        assert_eq!(std::fs::read(root.join("muxterm")).unwrap(), b"old");
        assert_eq!(installed_version(&root).as_deref(), Some("v1.0.0"));
        assert!(service.status_json()["message"]
            .as_str()
            .unwrap()
            .contains("已回滚"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// tar.gz 安装布局（`<root>/muxterm` + `VERSION`）是 Linux 的产物：
    /// macOS 走 DMG 的 `.app` bundle，`restart_command` 找的是
    /// `Contents/MacOS/Muxterm`。这些断言只在非 macOS 上成立。
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn restart_failure_after_reopen_uses_the_persisted_backup() {
        let root = temp_root("restart-reopen");
        std::fs::write(root.join("muxterm"), b"old").unwrap();
        crate::update::install::write_version_marker(&root, "v1.0.0").unwrap();
        let transport = Arc::new(FakeTransport::new("v2.0.0", b"new"));
        let mut service = service(
            transport,
            Arc::new(FakeLauncher {
                fail: false,
                launched: Mutex::new(Vec::new()),
            }),
            &root,
        );
        service.start_refresh();
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Ready)
        }));
        service.start_install("v2.0.0").unwrap();
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Installed { .. })
        }));
        drop(service);

        // 模拟重开应用：新服务没有内存里的 last_backup，只能靠 VERSION/BACKUP。
        let mut reopened = VersionService::with_parts(
            Arc::new(FakeTransport::new("v2.0.0", b"new")),
            Arc::new(FakeLauncher {
                fail: true,
                launched: Mutex::new(Vec::new()),
            }),
            "v1.0.0",
            "https://example.invalid/releases",
            &root,
        );
        assert!(reopened.restart().is_err());
        assert_eq!(std::fs::read(root.join("muxterm")).unwrap(), b"old");
        assert_eq!(installed_version(&root).as_deref(), Some("v1.0.0"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rate_limit_error_reaches_the_status_message() {
        let root = temp_root("rate");
        let mut transport = FakeTransport::new("v2.0.0", b"x");
        transport.release_error = Some(ReleaseError::RateLimited {
            retry_after: Some("约 23 分钟".into()),
        });
        let mut service = service(
            Arc::new(transport),
            Arc::new(FakeLauncher {
                fail: false,
                launched: Mutex::new(Vec::new()),
            }),
            &root,
        );
        service.start_refresh();
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Failed { .. })
        }));
        let status = service.status_json();
        assert_eq!(status["phase"], "failed");
        assert!(status["message"].as_str().unwrap().contains("限流"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_checksum_is_reported_before_downloading() {
        let root = temp_root("missing-checksum");
        let mut transport = FakeTransport::new("v2.0.0", b"x");
        if let Some(asset) = transport.releases[0].asset.as_mut() {
            asset.checksum_url = None;
        }
        let mut service = service(
            Arc::new(transport),
            Arc::new(FakeLauncher {
                fail: false,
                launched: Mutex::new(Vec::new()),
            }),
            &root,
        );
        service.start_refresh();
        assert!(wait_for(&mut service, |service| {
            matches!(service.phase(), VersionPhase::Ready)
        }));
        let error = service.start_install("v2.0.0").unwrap_err();
        assert!(error.to_string().contains(".sha256"));
        assert!(!root.join("muxterm").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn usage_is_not_written_until_clean_exit() {
        let root = temp_root("usage");
        let usage_path = root.join("version-usage.jsonl");
        let started;
        {
            let mut service = service(
                Arc::new(FakeTransport::new("v2.0.0", b"new")),
                Arc::new(FakeLauncher {
                    fail: false,
                    launched: Mutex::new(Vec::new()),
                }),
                &root,
            );
            service.track_usage_at(usage_path.clone());
            assert!(!usage_path.exists(), "启动时不能写使用记录");

            let status = service.status_json();
            assert_eq!(status["usage"][0]["version"], "v1.0.0");
            assert_eq!(status["usage"][0]["current"], true);
            assert_eq!(status["usage"][0]["session_count"], 1);
            started = status["usage"][0]["first_used_at"].as_i64().unwrap();
            assert!(status["usage"][0]["first_used_label"]
                .as_str()
                .unwrap()
                .ends_with("UTC"));
        }

        let history = VersionUsageHistory::load(&usage_path);
        assert_eq!(history.sessions().len(), 1);
        assert_eq!(history.sessions()[0].version, "v1.0.0");
        assert_eq!(history.sessions()[0].started_at, started);
        assert!(history.sessions()[0].ended_at >= started);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn heartbeat_writes_at_most_once_per_hour() {
        let root = temp_root("usage-heartbeat");
        let usage_path = root.join("version-usage.jsonl");
        {
            let mut service = service(
                Arc::new(FakeTransport::new("v2.0.0", b"new")),
                Arc::new(FakeLauncher {
                    fail: false,
                    launched: Mutex::new(Vec::new()),
                }),
                &root,
            );
            service.track_usage_at(usage_path.clone());
            assert!(!usage_path.exists(), "启动时不能写使用记录");

            service.usage_last_checkpoint = now_unix();
            service.heartbeat_if_due();
            assert!(!usage_path.exists(), "不到 1 小时不能写检查点");

            service.usage_last_checkpoint = now_unix() - HEARTBEAT_SECONDS - 1;
            service.heartbeat_if_due();
            let raw = std::fs::read_to_string(&usage_path).unwrap();
            assert_eq!(raw.lines().count(), 1);
            assert!(raw.contains("\"kind\":\"checkpoint\""));
        }

        // Drop 追加完成记录；读取时完成记录优先，检查点不会重复计为一次会话。
        let raw = std::fs::read_to_string(&usage_path).unwrap();
        assert_eq!(raw.lines().count(), 2);
        assert!(raw.contains("\"kind\":\"complete\""));
        let history = VersionUsageHistory::load(&usage_path);
        assert_eq!(history.sessions().len(), 1);
        assert_eq!(history.sessions()[0].version, "v1.0.0");
        assert!(history.sessions()[0].ended_at >= history.sessions()[0].started_at);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn existing_usage_is_merged_with_the_current_session() {
        let root = temp_root("usage-merge");
        let usage_path = root.join("version-usage.jsonl");
        VersionUsageHistory::append_complete(
            &usage_path,
            "old",
            &VersionUseSession {
                version: "v1.0.0".into(),
                started_at: 1_000,
                ended_at: 1_600,
            },
        )
        .unwrap();

        {
            let mut service = service(
                Arc::new(FakeTransport::new("v2.0.0", b"new")),
                Arc::new(FakeLauncher {
                    fail: false,
                    launched: Mutex::new(Vec::new()),
                }),
                &root,
            );
            service.track_usage_at(usage_path.clone());
            let status = service.status_json();
            assert_eq!(status["usage"][0]["version"], "v1.0.0");
            assert_eq!(status["usage"][0]["session_count"], 2);
            assert_eq!(status["usage"][0]["current"], true);
        }

        let history = VersionUsageHistory::load(&usage_path);
        assert_eq!(history.sessions().len(), 2);
        assert_eq!(history.sessions()[0].started_at, 1_000);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn github_token_is_only_sent_to_the_official_api() {
        assert_eq!(
            auth_for(
                "https://api.github.com/repos/o/r/releases",
                Some("abc".into())
            ),
            Some("Bearer abc".into())
        );
        assert_eq!(
            auth_for("https://mirror.example/releases", Some("abc".into())),
            None,
            "自定义镜像不应收到 GitHub 凭据"
        );
        assert_eq!(
            auth_for("https://api.github.com/repos/o/r/releases", None),
            None
        );
    }

    #[test]
    fn asset_name_matches_release_workflow_fs_version() {
        assert_eq!(fs_version("v2.0.0"), "v2.0.0");
        assert_eq!(
            versioned_linux_asset("v2.0.0"),
            "muxterm-linux-x86_64-v2.0.0.tar.gz"
        );
    }
}
