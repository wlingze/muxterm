//! GitHub Releases 列表与指定版本的资产选择。
//!
//! 设置页的版本切换需要看到「有哪些版本」，而不是只看 `latest.json` 的
//! 最新一个。这里只做纯解析与选择；网络调用在 [`crate::update::versions`]
//! 的后台线程里完成，测试可以直接喂 JSON。

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::platform::{self, AssetSpec};

/// GitHub 官方 release 列表地址。
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/wlingze/muxterm/releases?per_page=30";

/// 版本列表缓存的有效期：15 分钟内直接返回缓存，不发网络请求。
pub const RELEASES_CACHE_TTL_SECONDS: i64 = 15 * 60;

/// 手动刷新与强制刷新的语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshMode {
    /// 优先本地缓存；缓存新鲜就不发请求。
    Cached,
    /// 绕过新鲜度检查，带 ETag 做条件请求；304 时复用缓存正文。
    Manual,
    /// 绕过缓存与 ETag，完整拉取；只在网络/限流失败时回退缓存。
    Force,
}

/// 一次版本列表查询的结果，带缓存元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFeed {
    pub releases: Vec<ReleaseInfo>,
    /// 这份正文最初从网络取到的 Unix 时间；来自缓存时保留原时间。
    pub cache_at: Option<i64>,
    /// 是否为网络/限流失败后的降级缓存。
    pub stale: bool,
    /// 给 UI 的可读提示，例如「GitHub 限流，已显示缓存」。
    pub notice: Option<String>,
}

impl ReleaseFeed {
    pub fn network(releases: Vec<ReleaseInfo>, cache_at: i64) -> Self {
        Self {
            releases,
            cache_at: Some(cache_at),
            stale: false,
            notice: None,
        }
    }

    pub fn from_cache(
        releases: Vec<ReleaseInfo>,
        cache_at: i64,
        stale: bool,
        notice: Option<String>,
    ) -> Self {
        Self {
            releases,
            cache_at: Some(cache_at),
            stale,
            notice,
        }
    }

    /// 「缓存于 5 分钟前」；没有缓存时间时返回 `None`。
    pub fn cache_label(&self, now: i64) -> Option<String> {
        cache_label(now, self.cache_at)
    }
}

/// 磁盘上的版本列表缓存。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseCache {
    /// 缓存对应的 API 地址，避免切换镜像后误用旧数据。
    pub url: String,
    /// GitHub 返回的 ETag（可选）。
    #[serde(default)]
    pub etag: Option<String>,
    /// GitHub API 原始 JSON 正文。
    pub body: String,
    /// 正文最初取到的 Unix 时间。
    pub fetched_at: i64,
    /// 最后一次确认（200 或 304）的 Unix 时间，用于 TTL。
    pub checked_at: i64,
}

impl ReleaseCache {
    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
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

    pub fn is_fresh(&self, now: i64) -> bool {
        now.saturating_sub(self.checked_at) < RELEASES_CACHE_TTL_SECONDS
    }

    /// 把缓存正文解析成当前平台可用的版本列表。
    pub fn feed(&self, stale: bool, notice: Option<String>) -> Option<ReleaseFeed> {
        let releases = parse_releases(&self.body).ok()?;
        Some(ReleaseFeed::from_cache(
            releases,
            self.fetched_at,
            stale,
            notice,
        ))
    }
}

/// Unix 秒 → 「缓存于 …」文案；用于列表与离线提示。
pub fn cache_label(now: i64, cache_at: Option<i64>) -> Option<String> {
    let cache_at = cache_at?;
    Some(format!(
        "缓存于 {}",
        format_age(now.saturating_sub(cache_at).max(0))
    ))
}

/// 把时长变成「3 分钟前 / 2 小时前」这种相对说法。
pub fn format_age(seconds: i64) -> String {
    if seconds < 60 {
        "刚刚".to_string()
    } else if seconds < 3_600 {
        format!("{} 分钟前", seconds / 60)
    } else if seconds < 86_400 {
        format!("{} 小时前", seconds / 3_600)
    } else {
        format!("{} 天前", seconds / 86_400)
    }
}

/// Linux x86_64 的稳定文件名（不带版本号）。
pub const LINUX_STABLE_ASSET: &str = "muxterm-linux-x86_64.tar.gz";

/// 当前平台的一键安装资产前缀。
pub const LINUX_ASSET_PREFIX: &str = "muxterm-linux-x86_64";

/// 版本切换过程中的可读错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseError {
    /// GitHub 返回 403/429，且是限流。
    RateLimited { retry_after: Option<String> },
    /// 其它 HTTP 状态。
    Http { status: u16, message: String },
    /// DNS / TLS / 连接失败。
    Network(String),
    /// API JSON 解析失败。
    Json(String),
    /// 这个版本没有当前平台的安装包。
    MissingAsset { version: String, platform: String },
    /// 这个版本没有 `.sha256` 校验文件。
    MissingChecksum { version: String },
    /// `.sha256` 文件内容不是合法摘要。
    InvalidChecksum { version: String },
    /// 下载内容的摘要与发布不一致。
    ChecksumMismatch { expected: String, actual: String },
    /// 本地磁盘、解压或安装失败。
    Io(String),
    /// 当前平台不支持版本切换。
    UnsupportedPlatform,
    /// 已有安装任务在跑。
    Busy,
}

impl std::fmt::Display for ReleaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited { retry_after } => {
                if let Some(retry_after) = retry_after {
                    write!(
                        formatter,
                        "GitHub 请求过于频繁（限流），请{retry_after}后重试"
                    )
                } else {
                    write!(formatter, "GitHub 请求过于频繁（限流），请稍后重试")
                }
            }
            Self::Http { status, message } => {
                write!(formatter, "GitHub 返回 HTTP {status}: {message}")
            }
            Self::Network(message) => write!(formatter, "网络请求失败: {message}"),
            Self::Json(message) => write!(formatter, "无法解析 GitHub releases: {message}"),
            Self::MissingAsset { version, platform } => {
                write!(formatter, "{version} 没有 {platform} 安装包")
            }
            Self::MissingChecksum { version } => {
                write!(formatter, "{version} 缺少 .sha256 校验文件")
            }
            Self::InvalidChecksum { version } => {
                write!(formatter, "{version} 的 .sha256 文件格式不正确")
            }
            Self::ChecksumMismatch { expected, actual } => {
                write!(formatter, "校验失败：期望 {expected}，实际 {actual}")
            }
            Self::Io(message) => write!(formatter, "本地文件操作失败: {message}"),
            Self::UnsupportedPlatform => write!(
                formatter,
                "当前平台（{}/{}）不支持版本切换",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
            Self::Busy => write!(formatter, "已有版本安装任务正在进行"),
        }
    }
}

impl std::error::Error for ReleaseError {}

impl ReleaseError {
    /// 给 UI 的稳定错误码，前端不依赖中文文案做分支。
    pub fn code(&self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "rate_limited",
            Self::Http { .. } => "http",
            Self::Network(_) => "network",
            Self::Json(_) => "json",
            Self::MissingAsset { .. } => "missing_asset",
            Self::MissingChecksum { .. } => "missing_checksum",
            Self::InvalidChecksum { .. } => "invalid_checksum",
            Self::ChecksumMismatch { .. } => "checksum_mismatch",
            Self::Io(_) => "io",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::Busy => "busy",
        }
    }
}

/// GitHub API 里的一个 release。
#[derive(Debug, Clone, Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiAsset {
    name: String,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    /// GitHub 从 2025 年起给资产提供 `sha256:<hex>` 摘要；有它时作为兜底，
    /// 但首选仍然是发布流程产出的 `.sha256` 文件。
    #[serde(default)]
    digest: Option<String>,
}

/// 一个可选的 Linux 安装资产。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    /// 同名 `.sha256` 资产地址。
    pub checksum_name: Option<String>,
    pub checksum_url: Option<String>,
    /// GitHub API 提供的摘要（可选兜底）。
    pub digest: Option<String>,
}

/// 版本列表里的一行。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// 原始 tag，通常带 `v` 前缀。
    pub version: String,
    pub published_at: Option<String>,
    pub prerelease: bool,
    /// 找不到当前平台资产时是 `None`，UI 仍然显示该版本并标出原因。
    pub asset: Option<ReleaseAsset>,
}

impl ReleaseInfo {
    pub fn has_asset(&self) -> bool {
        self.asset.is_some()
    }
}

/// 把 tag 变成发布流程使用的文件名安全版本号。
pub fn fs_version(version: &str) -> String {
    version
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// 某个平台在指定 tag 下的候选资产名，按优先级排列。
///
/// 先找带版本号的正式名，再找稳定名，最后才回退历史命名；同一发布里
/// 同时存在新旧文件时，总是优先选择与 tag 对应的那一个。
pub fn asset_candidates(spec: &AssetSpec, version: &str) -> Vec<String> {
    let fs = fs_version(version);
    let mut names = vec![
        format!("{}-{}.{}", spec.prefix, fs, spec.extension),
        format!("{}.{}", spec.prefix, spec.extension),
    ];
    for legacy in spec.legacy_prefixes {
        names.push(format!("{legacy}-{fs}.{}", spec.extension));
        names.push(format!("{legacy}.{}", spec.extension));
    }
    names
}

/// 带版本号的 Linux 资产文件名，例如 `muxterm-linux-x86_64-v1.2.3.tar.gz`。
pub fn versioned_linux_asset(version: &str) -> String {
    format!("{LINUX_ASSET_PREFIX}-{}.tar.gz", fs_version(version))
}

/// 不带版本号的稳定资产文件名。
pub fn stable_linux_asset() -> &'static str {
    LINUX_STABLE_ASSET
}

/// 给 release 选出指定平台的资产与对应的 `.sha256`。
fn select_asset(spec: &AssetSpec, version: &str, assets: &[ApiAsset]) -> Option<ReleaseAsset> {
    let chosen = asset_candidates(spec, version)
        .iter()
        .find_map(|candidate| assets.iter().find(|asset| &asset.name == candidate))?;
    let checksum_name = format!("{}.sha256", chosen.name);
    let checksum = assets.iter().find(|asset| asset.name == checksum_name);
    Some(ReleaseAsset {
        name: chosen.name.clone(),
        url: chosen.browser_download_url.clone(),
        size: chosen.size,
        checksum_name: checksum.map(|asset| asset.name.clone()),
        checksum_url: checksum.map(|asset| asset.browser_download_url.clone()),
        digest: chosen.digest.clone(),
    })
}

/// 解析 GitHub releases 列表；跳过 draft，保留 prerelease。
///
/// 资产按当前平台选择；当前平台没有发布产物时 `asset` 为 `None`。
pub fn parse_releases(raw: &str) -> Result<Vec<ReleaseInfo>, ReleaseError> {
    parse_releases_for(raw, platform::current_asset_key())
}

/// 按指定资产 key 解析，供跨平台 fixture 测试使用。
pub fn parse_releases_for(
    raw: &str,
    asset_key: Option<&str>,
) -> Result<Vec<ReleaseInfo>, ReleaseError> {
    let releases: Vec<ApiRelease> =
        serde_json::from_str(raw).map_err(|error| ReleaseError::Json(error.to_string()))?;
    let spec = asset_key.and_then(platform::spec_for_key);
    Ok(releases
        .into_iter()
        .filter(|release| !release.draft && !release.tag_name.trim().is_empty())
        .map(|release| ReleaseInfo {
            asset: spec.and_then(|spec| select_asset(spec, &release.tag_name, &release.assets)),
            version: release.tag_name,
            published_at: release.published_at,
            prerelease: release.prerelease,
        })
        .collect())
}

/// 列表里的最新版本：优先正式版（stable），没有正式版才看 pre-release。
///
/// 版本切换允许装 beta/rc，但「最新」标记不能把一个预发布版当成正式最新；
/// 同组内按 semver 取最大，全部无法解析时退回第一行。
pub fn latest_version(releases: &[ReleaseInfo]) -> Option<&str> {
    let highest = |stable_only: bool| {
        releases
            .iter()
            .filter(|release| !stable_only || !release.prerelease)
            .filter_map(|release| {
                super::manifest::parse_version(&release.version)
                    .map(|parsed| (parsed, &release.version))
            })
            .max_by(|left, right| left.0.cmp(&right.0))
            .map(|(_, version)| version.as_str())
    };
    highest(true)
        .or_else(|| highest(false))
        .or_else(|| releases.first().map(|release| release.version.as_str()))
}

/// 两个版本号是否指向同一个版本（允许一个有 `v` 前缀）。
pub fn same_version(left: &str, right: &str) -> bool {
    match (
        super::manifest::parse_version(left),
        super::manifest::parse_version(right),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => left.trim().trim_start_matches('v') == right.trim().trim_start_matches('v'),
    }
}

/// 解析 `.sha256` 文件内容，返回 64 位小写十六进制摘要。
///
/// 兼容 `sha256sum` 的 `<hex>  <file>` 格式、单独一行摘要，以及
/// `sha256:<hex>` 前缀。
pub fn parse_checksum_file(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let token = line.split_whitespace().next()?;
        let token = token
            .strip_prefix("sha256:")
            .unwrap_or(token)
            .trim()
            .to_ascii_lowercase();
        if token.len() == 64 && token.chars().all(|character| character.is_ascii_hexdigit()) {
            return Some(token);
        }
    }
    None
}

/// 把 GitHub API 的错误响应变成可读错误。
///
/// `status`、`x-ratelimit-remaining`、`x-ratelimit-reset` 与响应体都来自
/// 同一次请求；限流时即使响应体是 JSON，也优先按限流提示。
///
/// 重试时间统一转成「约 23 分钟」这种相对说法，不把 UTC 时间戳直接抛给用户。
pub fn describe_http_error(
    status: u16,
    remaining: Option<&str>,
    reset_unix: Option<&str>,
    body: &str,
) -> ReleaseError {
    describe_http_error_at(
        status,
        remaining,
        None,
        reset_unix,
        body,
        super::usage::now_unix(),
    )
}

/// 与 [`describe_http_error`] 相同，但显式给出 `Retry-After` 和当前时间。
pub fn describe_http_error_at(
    status: u16,
    remaining: Option<&str>,
    retry_after: Option<&str>,
    reset_unix: Option<&str>,
    body: &str,
    now: i64,
) -> ReleaseError {
    let limited = status == 429
        || (status == 403
            && (remaining.is_some_and(|value| value.trim() == "0")
                || body.to_ascii_lowercase().contains("rate limit")));
    if limited {
        return ReleaseError::RateLimited {
            retry_after: retry_delay_seconds(retry_after, reset_unix, now).map(format_wait),
        };
    }
    let message = body.trim();
    ReleaseError::Http {
        status,
        message: if message.is_empty() {
            "空响应".to_string()
        } else {
            message.chars().take(240).collect()
        },
    }
}

/// 还要等多少秒：优先 `Retry-After`（秒），否则用 `X-RateLimit-Reset`。
pub fn retry_delay_seconds(
    retry_after: Option<&str>,
    reset_unix: Option<&str>,
    now: i64,
) -> Option<i64> {
    if let Some(seconds) = retry_after.and_then(|raw| raw.trim().parse::<i64>().ok()) {
        return Some(seconds.max(0));
    }
    let reset = reset_unix?.trim().parse::<i64>().ok()?;
    Some(reset.saturating_sub(now).max(0))
}

/// 秒数 → 「约 23 分钟」。小于 1 分钟按 1 分钟算，避免出现「0 分钟」。
pub fn format_wait(seconds: i64) -> String {
    if seconds < 60 {
        "约 1 分钟".to_string()
    } else if seconds < 3_600 {
        format!("约 {} 分钟", (seconds + 59) / 60)
    } else if seconds < 86_400 {
        format!("约 {} 小时", (seconds + 3_599) / 3_600)
    } else {
        format!("约 {} 天", (seconds + 86_399) / 86_400)
    }
}

/// Unix 秒 → `YYYY-MM-DD HH:MM UTC`；版本使用记录只需要分钟精度。
pub(crate) fn format_unix_minutes(seconds: i64) -> Option<String> {
    if seconds <= 0 {
        return None;
    }
    let days = seconds / 86_400;
    let day_seconds = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    Some(format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        day_seconds / 3_600,
        (day_seconds % 3_600) / 60
    ))
}

/// Howard Hinnant 的 days-from-civil 逆变换。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"[
      {
        "tag_name": "v1.4.0",
        "draft": false,
        "prerelease": false,
        "published_at": "2026-09-22T00:00:00Z",
        "assets": [
          {"name": "muxterm-linux-x86_64-v1.4.0.tar.gz", "browser_download_url": "https://example.invalid/v1.4.0.tar.gz", "size": 456, "digest": "sha256:aa11"},
          {"name": "muxterm-linux-x86_64-v1.4.0.tar.gz.sha256", "browser_download_url": "https://example.invalid/v1.4.0.tar.gz.sha256", "size": 90},
          {"name": "muxterm-macos-arm64-v1.4.0.dmg", "browser_download_url": "https://example.invalid/v1.4.0.dmg", "size": 789}
        ]
      },
      {
        "tag_name": "v1.5.0-rc.1",
        "draft": false,
        "prerelease": true,
        "published_at": "2026-10-01T00:00:00Z",
        "assets": [
          {"name": "muxterm-linux-x86_64.tar.gz", "browser_download_url": "https://example.invalid/stable.tar.gz", "size": 111}
        ]
      },
      {
        "tag_name": "v9.9.9",
        "draft": true,
        "prerelease": false,
        "assets": [
          {"name": "muxterm-linux-x86_64-v9.9.9.tar.gz", "browser_download_url": "https://example.invalid/draft.tar.gz", "size": 1}
        ]
      },
      {
        "tag_name": "v1.3.0",
        "prerelease": false,
        "assets": [
          {"name": "muxterm-windows-x86_64-v1.3.0.zip", "browser_download_url": "https://example.invalid/win.zip", "size": 2}
        ]
      }
    ]"#;

    #[test]
    fn parses_releases_and_prefers_the_versioned_asset() {
        let releases =
            parse_releases_for(SAMPLE, Some(platform::LINUX_GUI_X86_64)).expect("样例必须可解析");
        assert_eq!(releases.len(), 3, "draft 必须被跳过");
        assert_eq!(releases[0].version, "v1.4.0");
        let asset = releases[0].asset.as_ref().expect("必须有 Linux 资产");
        assert_eq!(asset.name, "muxterm-linux-x86_64-v1.4.0.tar.gz");
        assert_eq!(
            asset.checksum_url.as_deref(),
            Some("https://example.invalid/v1.4.0.tar.gz.sha256")
        );
        assert_eq!(asset.digest.as_deref(), Some("sha256:aa11"));

        // 没有版本化资产时回退到稳定文件名。
        let asset = releases[1].asset.as_ref().expect("稳定资产可用");
        assert_eq!(asset.name, "muxterm-linux-x86_64.tar.gz");
        assert!(asset.checksum_url.is_none(), "样例没有 .sha256");

        // 只有 Windows 资产的版本仍然显示，但不提供安装。
        assert!(releases[2].asset.is_none());
        assert!(!releases[2].has_asset());
    }

    #[test]
    fn latest_prefers_stable_then_the_highest_semver() {
        let releases = parse_releases(SAMPLE).unwrap();
        // 样例里 v1.5.0-rc.1 比 v1.4.0 新，但它是预发布；最新标记给正式版。
        assert_eq!(latest_version(&releases), Some("v1.4.0"));
        let unsorted = parse_releases(
            r#"[{"tag_name":"v1.2.0"},{"tag_name":"v1.10.0"},{"tag_name":"v1.9.0"}]"#,
        )
        .unwrap();
        assert_eq!(latest_version(&unsorted), Some("v1.10.0"));
    }

    #[test]
    fn version_equality_ignores_the_v_prefix() {
        assert!(same_version("v1.2.3", "1.2.3"));
        assert!(same_version(" v1.2.3 ", "v1.2.3"));
        assert!(!same_version("v1.2.3", "v1.2.4"));
    }

    #[test]
    fn checksum_files_accept_sha256sum_and_prefixed_forms() {
        let hex = "ab".repeat(32);
        assert_eq!(
            parse_checksum_file(&format!("{hex}  muxterm-linux-x86_64-v1.0.0.tar.gz\n")),
            Some(hex.clone())
        );
        assert_eq!(
            parse_checksum_file(&format!("sha256:{hex}\n")),
            Some(hex.clone())
        );
        assert_eq!(
            parse_checksum_file(&format!("AB{}  file\n", "CD".repeat(31))),
            Some(format!("ab{}", "cd".repeat(31)))
        );
        assert_eq!(parse_checksum_file("not a checksum"), None);
        assert_eq!(parse_checksum_file(""), None);
    }

    #[test]
    fn rate_limit_responses_are_reported_separately() {
        let now = 1_767_225_600;
        let error = describe_http_error_at(
            403,
            Some("0"),
            None,
            Some("1767225600"),
            r#"{"message":"API rate limit exceeded"}"#,
            now - 23 * 60,
        );
        assert_eq!(error.code(), "rate_limited");
        assert!(error.to_string().contains("约 23 分钟"), "{error}");
        assert!(!error.to_string().contains("UTC"), "{error}");

        // Retry-After 优先于 X-RateLimit-Reset。
        let error =
            describe_http_error_at(429, None, Some("90"), Some("1767225600"), "slow down", now);
        assert!(error.to_string().contains("约 2 分钟"), "{error}");

        let error = describe_http_error(429, None, None, "slow down");
        assert_eq!(error.code(), "rate_limited");
        assert!(error.to_string().contains("限流"));

        let error = describe_http_error(404, None, None, "Not Found");
        assert_eq!(error.code(), "http");
        assert!(error.to_string().contains("404"));
    }

    #[test]
    fn retry_delays_are_human_readable() {
        assert_eq!(format_wait(0), "约 1 分钟");
        assert_eq!(format_wait(59), "约 1 分钟");
        assert_eq!(format_wait(23 * 60), "约 23 分钟");
        assert_eq!(format_wait(3_600), "约 1 小时");
        assert_eq!(format_wait(26 * 3_600), "约 2 天");
        assert_eq!(
            retry_delay_seconds(Some("120"), Some("9999999999"), 0),
            Some(120)
        );
        assert_eq!(retry_delay_seconds(None, Some("100"), 40), Some(60));
        // reset 已过期：按 0 秒处理，不返回负数。
        assert_eq!(retry_delay_seconds(None, Some("100"), 200), Some(0));
    }

    #[test]
    fn missing_asset_and_checksum_are_actionable_errors() {
        assert_eq!(
            ReleaseError::MissingAsset {
                version: "v2.0.0".into(),
                platform: "Linux x86_64".into(),
            }
            .to_string(),
            "v2.0.0 没有 Linux x86_64 安装包"
        );
        assert_eq!(
            ReleaseError::MissingChecksum {
                version: "v2.0.0".into()
            }
            .to_string(),
            "v2.0.0 缺少 .sha256 校验文件"
        );
    }

    #[test]
    fn asset_names_follow_the_release_workflow() {
        assert_eq!(
            versioned_linux_asset("v1.2.3"),
            "muxterm-linux-x86_64-v1.2.3.tar.gz"
        );
        assert_eq!(
            versioned_linux_asset("v1.2.3-beta.1"),
            "muxterm-linux-x86_64-v1.2.3-beta.1.tar.gz"
        );
        assert_eq!(
            versioned_linux_asset("v1.2.3/weird"),
            "muxterm-linux-x86_64-v1.2.3-weird.tar.gz"
        );
        assert_eq!(stable_linux_asset(), "muxterm-linux-x86_64.tar.gz");
    }

    const CROSS_PLATFORM: &str = r#"[
      {
        "tag_name": "v2.0.0",
        "assets": [
          {"name": "muxterm-linux-x86_64-v2.0.0.tar.gz", "browser_download_url": "https://example.invalid/linux.tar.gz", "size": 1},
          {"name": "muxterm-linux-x86_64-v2.0.0.tar.gz.sha256", "browser_download_url": "https://example.invalid/linux.sha256", "size": 1},
          {"name": "muxterm-macos-arm64-v2.0.0.dmg", "browser_download_url": "https://example.invalid/arm.dmg", "size": 2},
          {"name": "muxterm-macos-arm64-v2.0.0.dmg.sha256", "browser_download_url": "https://example.invalid/arm.sha256", "size": 2},
          {"name": "muxterm-macos-x86_64-v2.0.0.dmg", "browser_download_url": "https://example.invalid/intel.dmg", "size": 3},
          {"name": "muxterm-macos-x86_64-v2.0.0.dmg.sha256", "browser_download_url": "https://example.invalid/intel.sha256", "size": 3},
          {"name": "muxterm-windows-x86_64-v2.0.0.zip", "browser_download_url": "https://example.invalid/win.zip", "size": 4},
          {"name": "muxterm-windows-x86_64-v2.0.0.zip.sha256", "browser_download_url": "https://example.invalid/win.sha256", "size": 4}
        ]
      },
      {
        "tag_name": "v1.1.1",
        "assets": [
          {"name": "muxterm-gtk-linux-x86_64-v1.1.1.tar.gz", "browser_download_url": "https://example.invalid/gtk.tar.gz", "size": 5},
          {"name": "muxterm-macos-arm64.dmg", "browser_download_url": "https://example.invalid/stable.dmg", "size": 6}
        ]
      }
    ]"#;

    #[test]
    fn every_release_platform_selects_its_own_asset() {
        for (key, expected) in [
            (
                platform::LINUX_GUI_X86_64,
                "muxterm-linux-x86_64-v2.0.0.tar.gz",
            ),
            (platform::MACOS_ARM64, "muxterm-macos-arm64-v2.0.0.dmg"),
            (platform::MACOS_X86_64, "muxterm-macos-x86_64-v2.0.0.dmg"),
            (
                platform::WINDOWS_X86_64,
                "muxterm-windows-x86_64-v2.0.0.zip",
            ),
        ] {
            let releases = parse_releases_for(CROSS_PLATFORM, Some(key)).unwrap();
            let asset = releases[0].asset.as_ref().expect("该平台必须有资产");
            assert_eq!(asset.name, expected, "key={key}");
            assert!(
                asset.checksum_url.is_some(),
                "每个正式资产都必须带 .sha256: key={key}"
            );
        }
    }

    #[test]
    fn legacy_linux_and_stable_macos_names_are_still_installable() {
        let old_linux =
            parse_releases_for(CROSS_PLATFORM, Some(platform::LINUX_GUI_X86_64)).unwrap();
        assert_eq!(
            old_linux[1].asset.as_ref().unwrap().name,
            "muxterm-gtk-linux-x86_64-v1.1.1.tar.gz"
        );

        let mac = parse_releases_for(CROSS_PLATFORM, Some(platform::MACOS_ARM64)).unwrap();
        assert_eq!(
            mac[1].asset.as_ref().unwrap().name,
            "muxterm-macos-arm64.dmg"
        );
    }

    #[test]
    fn missing_platform_asset_keeps_the_release_visible() {
        let windows = parse_releases_for(CROSS_PLATFORM, Some(platform::WINDOWS_X86_64)).unwrap();
        assert!(windows[1].asset.is_none());
        assert!(windows[1].has_asset() == false);
        assert_eq!(windows[1].version, "v1.1.1");
    }

    #[test]
    fn cache_round_trips_and_reports_its_age() {
        let dir = std::env::temp_dir().join(format!(
            "muxterm-release-cache-{}-{}",
            std::process::id(),
            super::super::usage::now_unix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("releases.json");
        let cache = ReleaseCache {
            url: "https://example.invalid/releases".into(),
            etag: Some("\"abc\"".into()),
            body: CROSS_PLATFORM.to_string(),
            fetched_at: 1_000,
            checked_at: 1_030,
        };
        cache.save(&path).unwrap();
        let loaded = ReleaseCache::load(&path).expect("缓存必须能读回");
        assert_eq!(loaded, cache);
        assert!(loaded.is_fresh(1_030 + RELEASES_CACHE_TTL_SECONDS - 1));
        assert!(!loaded.is_fresh(1_030 + RELEASES_CACHE_TTL_SECONDS));

        let feed = loaded.feed(true, Some("离线".into())).unwrap();
        assert!(feed.stale);
        assert_eq!(feed.cache_label(1_300).as_deref(), Some("缓存于 5 分钟前"));
        assert_eq!(format_age(10), "刚刚");
        assert_eq!(format_age(3 * 3_600), "3 小时前");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
