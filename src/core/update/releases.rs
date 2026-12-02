//! GitHub Releases 列表与指定版本的资产选择。
//!
//! 设置页的版本切换需要看到「有哪些版本」，而不是只看 `latest.json` 的
//! 最新一个。这里只做纯解析与选择；网络调用在 [`crate::update::versions`]
//! 的后台线程里完成，测试可以直接喂 JSON。

use serde::{Deserialize, Serialize};

/// GitHub 官方 release 列表地址。
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/wlingze/muxterm/releases?per_page=30";

/// Linux x86_64 的稳定文件名（不带版本号）。
pub const LINUX_STABLE_ASSET: &str = "muxterm-linux-x86_64.tar.gz";

/// 当前平台的一键安装资产前缀。
pub const LINUX_ASSET_PREFIX: &str = "muxterm-linux-x86_64";

/// 版本切换过程中的可读错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseError {
    /// GitHub 返回 403/429，且是限流。
    RateLimited { reset_at: Option<String> },
    /// 其它 HTTP 状态。
    Http { status: u16, message: String },
    /// DNS / TLS / 连接失败。
    Network(String),
    /// API JSON 解析失败。
    Json(String),
    /// 这个版本没有当前平台的安装包。
    MissingAsset { version: String },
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
            Self::RateLimited { reset_at } => {
                if let Some(reset_at) = reset_at {
                    write!(
                        formatter,
                        "GitHub 请求过于频繁（限流），请在 {reset_at} 后重试"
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
            Self::MissingAsset { version } => {
                write!(formatter, "{version} 没有 Linux x86_64 安装包")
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
            Self::UnsupportedPlatform => write!(formatter, "当前平台不支持版本切换"),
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

/// 带版本号的 Linux 资产文件名，例如 `muxterm-linux-x86_64-v1.2.3.tar.gz`。
pub fn versioned_linux_asset(version: &str) -> String {
    format!("{LINUX_ASSET_PREFIX}-{}.tar.gz", fs_version(version))
}

/// 不带版本号的稳定资产文件名。
pub fn stable_linux_asset() -> &'static str {
    LINUX_STABLE_ASSET
}

/// 给 release 选出 Linux 资产与对应的 `.sha256`。
fn select_linux_asset(version: &str, assets: &[ApiAsset]) -> Option<ReleaseAsset> {
    let exact = versioned_linux_asset(version);
    let chosen = assets
        .iter()
        .find(|asset| asset.name == exact)
        .or_else(|| assets.iter().find(|asset| asset.name == LINUX_STABLE_ASSET))?;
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
pub fn parse_releases(raw: &str) -> Result<Vec<ReleaseInfo>, ReleaseError> {
    let releases: Vec<ApiRelease> =
        serde_json::from_str(raw).map_err(|error| ReleaseError::Json(error.to_string()))?;
    Ok(releases
        .into_iter()
        .filter(|release| !release.draft && !release.tag_name.trim().is_empty())
        .map(|release| ReleaseInfo {
            asset: select_linux_asset(&release.tag_name, &release.assets),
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
pub fn describe_http_error(
    status: u16,
    remaining: Option<&str>,
    reset_unix: Option<&str>,
    body: &str,
) -> ReleaseError {
    let limited = status == 429
        || (status == 403
            && (remaining.is_some_and(|value| value.trim() == "0")
                || body.to_ascii_lowercase().contains("rate limit")));
    if limited {
        return ReleaseError::RateLimited {
            reset_at: reset_unix.and_then(format_unix_timestamp),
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

/// Unix 秒 → `YYYY-MM-DD HH:MM:SS UTC`（不引入 chrono）。
fn format_unix_timestamp(raw: &str) -> Option<String> {
    let seconds: i64 = raw.trim().parse().ok()?;
    format_unix_seconds(seconds, true)
}

/// Unix 秒 → `YYYY-MM-DD HH:MM UTC`；版本使用记录只需要分钟精度。
pub(crate) fn format_unix_minutes(seconds: i64) -> Option<String> {
    format_unix_seconds(seconds, false)
}

fn format_unix_seconds(seconds: i64, include_seconds: bool) -> Option<String> {
    if seconds <= 0 {
        return None;
    }
    let days = seconds / 86_400;
    let day_seconds = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    if include_seconds {
        Some(format!(
            "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
            day_seconds / 3_600,
            (day_seconds % 3_600) / 60,
            day_seconds % 60
        ))
    } else {
        Some(format!(
            "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
            day_seconds / 3_600,
            (day_seconds % 3_600) / 60
        ))
    }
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
        let releases = parse_releases(SAMPLE).expect("样例必须可解析");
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
        let error = describe_http_error(
            403,
            Some("0"),
            Some("1767225600"),
            r#"{"message":"API rate limit exceeded"}"#,
        );
        assert_eq!(error.code(), "rate_limited");
        assert!(error.to_string().contains("2026-01-01 00:00:00 UTC"));

        let error = describe_http_error(429, None, None, "slow down");
        assert_eq!(error.code(), "rate_limited");
        assert!(error.to_string().contains("限流"));

        let error = describe_http_error(404, None, None, "Not Found");
        assert_eq!(error.code(), "http");
        assert!(error.to_string().contains("404"));
    }

    #[test]
    fn missing_asset_and_checksum_are_actionable_errors() {
        assert_eq!(
            ReleaseError::MissingAsset {
                version: "v2.0.0".into()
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
}
