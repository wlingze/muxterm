//! 版本使用记录：按会话记录每个版本从何时用到何时，供设置页展示。
//!
//! 记录必须由 Core 落盘，不能各前端各存一份：
//!
//! * 应用启动时开一个当前版本的会话；
//! * 运行期间每隔 `HEARTBEAT_SECONDS` 更新一次 `last_seen_at`；
//! * 正常退出时关闭会话；
//! * 异常退出留下的未关闭会话，在下次启动时按最后一次心跳收尾。
//!
//! 汇总只暴露「版本 → 首次使用 / 最近使用 / 累计时长 / 会话数」，
//! 不把内部会话数组直接交给前端。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 心跳间隔：异常退出后最多多算 60 秒。
pub const HEARTBEAT_SECONDS: i64 = 60;

/// 会话上限：防止文件无限增长。超出后丢最旧的会话。
pub const MAX_SESSIONS: usize = 1_000;

/// 一次版本使用会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionUseSession {
    pub version: String,
    pub started_at: i64,
    /// 未关闭表示应用仍在运行（或异常退出，尚未收尾）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    /// 最后一次心跳时间；用于异常退出后的收尾。
    #[serde(default)]
    pub last_seen_at: i64,
}

/// 汇总后的一行：一个版本的使用情况。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionUsageSummary {
    pub version: String,
    pub first_used_at: i64,
    pub last_used_at: i64,
    pub total_seconds: u64,
    pub session_count: u32,
    pub current: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_since: Option<i64>,
}

/// 持久化文件：只保存会话，汇总在读取时计算。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionUsageHistory {
    #[serde(default)]
    sessions: Vec<VersionUseSession>,
}

impl VersionUsageHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sessions(&self) -> &[VersionUseSession] {
        &self.sessions
    }

    /// 开一个新的当前版本会话；遗留的未关闭会话按最后心跳收尾。
    pub fn start_session(&mut self, version: &str, now: i64) {
        let now = now.max(1);
        for session in &mut self.sessions {
            if session.ended_at.is_none() {
                let end = session
                    .last_seen_at
                    .max(session.started_at)
                    .min(now)
                    .max(session.started_at);
                session.ended_at = Some(end);
            }
        }
        self.sessions.push(VersionUseSession {
            version: version.to_string(),
            started_at: now,
            ended_at: None,
            last_seen_at: now,
        });
        if self.sessions.len() > MAX_SESSIONS {
            let drop = self.sessions.len() - MAX_SESSIONS;
            self.sessions.drain(0..drop);
        }
    }

    /// 心跳：只更新未关闭的会话。
    pub fn touch(&mut self, now: i64) {
        for session in &mut self.sessions {
            if session.ended_at.is_none() {
                session.last_seen_at = now.max(session.started_at);
            }
        }
    }

    /// 正常退出：关闭所有未关闭的会话。
    pub fn finish(&mut self, now: i64) {
        for session in &mut self.sessions {
            if session.ended_at.is_none() {
                let end = now.max(session.started_at);
                session.ended_at = Some(end);
                session.last_seen_at = end;
            }
        }
    }

    /// 按版本汇总，最近使用的在前。
    pub fn summarize(&self, now: i64) -> Vec<VersionUsageSummary> {
        let mut summaries: Vec<VersionUsageSummary> = Vec::new();
        for session in &self.sessions {
            let start = session.started_at.max(1);
            let end = session
                .ended_at
                .unwrap_or_else(|| now.max(start))
                .max(start);
            let duration = (end - start).max(0) as u64;
            if let Some(summary) = summaries
                .iter_mut()
                .find(|summary| summary.version == session.version)
            {
                summary.first_used_at = summary.first_used_at.min(start);
                summary.last_used_at = summary.last_used_at.max(end);
                summary.total_seconds = summary.total_seconds.saturating_add(duration);
                summary.session_count = summary.session_count.saturating_add(1);
                if session.ended_at.is_none() {
                    summary.current = true;
                    summary.current_since = Some(
                        summary
                            .current_since
                            .map_or(start, |current_since| current_since.min(start)),
                    );
                }
            } else {
                summaries.push(VersionUsageSummary {
                    version: session.version.clone(),
                    first_used_at: start,
                    last_used_at: end,
                    total_seconds: duration,
                    session_count: 1,
                    current: session.ended_at.is_none(),
                    current_since: session.ended_at.is_none().then_some(start),
                });
            }
        }
        summaries.sort_by(|left, right| {
            right
                .last_used_at
                .cmp(&left.last_used_at)
                .then(left.version.cmp(&right.version))
        });
        summaries
    }

    pub fn load(path: &Path) -> Self {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(_) => return Self::default(),
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// 先写临时文件再 rename，避免半截 JSON。
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, format!("{raw}\n"))?;
        std::fs::rename(&temp, path)
    }

    /// 默认路径：与 `config.toml` 同目录的 `version-usage.json`。
    pub fn default_path() -> Option<PathBuf> {
        crate::config::Config::user_config_path()
            .and_then(|path| path.parent().map(|dir| dir.join("version-usage.json")))
    }
}

/// 当前 Unix 秒；系统时钟异常时返回 1，保证会话可记录。
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(1)
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(sessions: Vec<VersionUseSession>) -> VersionUsageHistory {
        VersionUsageHistory { sessions }
    }

    fn session(
        version: &str,
        started_at: i64,
        ended_at: Option<i64>,
        last_seen_at: i64,
    ) -> VersionUseSession {
        VersionUseSession {
            version: version.to_string(),
            started_at,
            ended_at,
            last_seen_at,
        }
    }

    #[test]
    fn start_session_closes_a_stale_session_at_its_last_heartbeat() {
        let mut usage = history(vec![session("v1.0.0", 1_000, None, 1_120)]);
        usage.start_session("v2.0.0", 9_000);

        assert_eq!(usage.sessions()[0].ended_at, Some(1_120));
        assert_eq!(usage.sessions()[1].version, "v2.0.0");
        assert_eq!(usage.sessions()[1].started_at, 9_000);
        assert_eq!(usage.sessions()[1].ended_at, None);
    }

    #[test]
    fn touch_only_extends_open_sessions() {
        let mut usage = history(vec![
            session("v1.0.0", 1_000, Some(1_100), 1_100),
            session("v2.0.0", 2_000, None, 2_000),
        ]);
        usage.touch(2_500);

        assert_eq!(usage.sessions()[0].last_seen_at, 1_100);
        assert_eq!(usage.sessions()[1].last_seen_at, 2_500);
        assert_eq!(usage.sessions()[1].ended_at, None);
    }

    #[test]
    fn finish_closes_the_current_session() {
        let mut usage = history(vec![session("v2.0.0", 2_000, None, 2_000)]);
        usage.finish(2_900);

        assert_eq!(usage.sessions()[0].ended_at, Some(2_900));
        assert_eq!(usage.sessions()[0].last_seen_at, 2_900);
        assert!(!usage.summarize(3_000)[0].current);
    }

    #[test]
    fn summarized_versions_are_ordered_by_recent_use() {
        let usage = history(vec![
            session("v1.0.0", 1_000, Some(1_600), 1_600),
            session("v2.0.0", 2_000, Some(2_900), 2_900),
            session("v1.0.0", 5_000, None, 5_000),
        ]);
        let summary = usage.summarize(5_300);

        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].version, "v1.0.0");
        assert_eq!(summary[0].first_used_at, 1_000);
        assert_eq!(summary[0].last_used_at, 5_300);
        assert_eq!(summary[0].total_seconds, 600 + 300);
        assert_eq!(summary[0].session_count, 2);
        assert!(summary[0].current);
        assert_eq!(summary[0].current_since, Some(5_000));
        assert_eq!(summary[1].version, "v2.0.0");
        assert!(!summary[1].current);
    }

    #[test]
    fn sessions_are_capped_but_newest_survives() {
        let mut usage = VersionUsageHistory::new();
        for index in 0..(MAX_SESSIONS + 2) {
            usage.start_session("v1.0.0", index as i64 + 1);
        }
        assert_eq!(usage.sessions().len(), MAX_SESSIONS);
        assert_eq!(
            usage.sessions().last().unwrap().started_at,
            (MAX_SESSIONS + 2) as i64
        );
    }

    #[test]
    fn history_round_trips_through_disk() {
        let root = std::env::temp_dir().join(format!(
            "muxterm-version-usage-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let path = root.join("version-usage.json");
        let mut usage = history(vec![session("v1.0.0", 1_000, Some(1_600), 1_600)]);
        usage.start_session("v2.0.0", 2_000);

        usage.save(&path).unwrap();
        assert_eq!(VersionUsageHistory::load(&path), usage);

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn corrupt_history_is_ignored() {
        let root = std::env::temp_dir().join(format!(
            "muxterm-version-usage-corrupt-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let path = root.join("version-usage.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, "{not json").unwrap();

        assert!(VersionUsageHistory::load(&path).sessions().is_empty());

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn old_history_without_last_seen_still_loads() {
        let raw = r#"{"sessions":[{"version":"v1.0.0","started_at":100,"ended_at":200}]}"#;
        let usage: VersionUsageHistory = serde_json::from_str(raw).unwrap();
        assert_eq!(usage.sessions()[0].last_seen_at, 0);
        assert_eq!(usage.summarize(300)[0].total_seconds, 100);
    }
}
