//! 版本使用记录：append-only 日志，每次正常退出只追加一条已完成会话。
//!
//! 设计目标是最少写盘：
//!
//! * 启动时不写文件；当前会话只放内存；
//! * 运行期间不写心跳；
//! * 正常退出时追加一行 `{version, started_at, ended_at}`；
//! * 异常退出没有收尾，因此那一次会话不记录。
//!
//! 一行一个 JSON 对象，避免每次退出重写整份历史；多个实例同时退出时也只是
//! 各自追加一行。读取时跳过损坏或半截的行。

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 读取时保留的最近会话上限；文件本身按行追加，不主动重写。
pub const MAX_SESSIONS: usize = 10_000;

/// 一次已完成的版本使用会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionUseSession {
    pub version: String,
    pub started_at: i64,
    pub ended_at: i64,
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

/// 已完成会话的内存视图；不负责启动/退出时机。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionUsageHistory {
    sessions: Vec<VersionUseSession>,
}

impl VersionUsageHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sessions(&self) -> &[VersionUseSession] {
        &self.sessions
    }

    /// 读取 JSONL；损坏行、时间倒序行直接跳过。
    pub fn load(path: &Path) -> Self {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(_) => return Self::default(),
        };
        let mut sessions: Vec<VersionUseSession> = raw
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() {
                    return None;
                }
                serde_json::from_str::<VersionUseSession>(line)
                    .ok()
                    .filter(|session| session.ended_at >= session.started_at)
            })
            .collect();
        if sessions.len() > MAX_SESSIONS {
            let drop = sessions.len() - MAX_SESSIONS;
            sessions.drain(0..drop);
        }
        Self { sessions }
    }

    /// 追加一条已完成会话；只写这一行，不重写历史。
    pub fn append(path: &Path, session: &VersionUseSession) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(path)?;
        // 上次追加如果被中断，文件可能没有结尾换行；先补一个，避免两条
        // JSON 粘成一行后一起损坏。
        let len = file.metadata()?.len();
        if len > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        let line = serde_json::to_string(session).map_err(std::io::Error::other)?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()
    }

    /// 按版本汇总；`current` 是仍在内存中的当前会话。
    pub fn summarize(&self, current: Option<(&str, i64)>, now: i64) -> Vec<VersionUsageSummary> {
        let mut summaries: Vec<VersionUsageSummary> = Vec::new();
        for session in &self.sessions {
            add_session(
                &mut summaries,
                &session.version,
                session.started_at,
                session.ended_at,
                false,
                None,
            );
        }
        if let Some((version, started_at)) = current {
            let started_at = started_at.max(1);
            let ended_at = now.max(started_at);
            add_session(
                &mut summaries,
                version,
                started_at,
                ended_at,
                true,
                Some(started_at),
            );
        }
        summaries.sort_by(|left, right| {
            right
                .last_used_at
                .cmp(&left.last_used_at)
                .then(left.version.cmp(&right.version))
        });
        summaries
    }

    /// 默认路径：与 `config.toml` 同目录的 `version-usage.jsonl`。
    pub fn default_path() -> Option<PathBuf> {
        crate::config::Config::user_config_path()
            .and_then(|path| path.parent().map(|dir| dir.join("version-usage.jsonl")))
    }
}

fn add_session(
    summaries: &mut Vec<VersionUsageSummary>,
    version: &str,
    started_at: i64,
    ended_at: i64,
    current: bool,
    current_since: Option<i64>,
) {
    let start = started_at.max(1);
    let end = ended_at.max(start);
    let duration = (end - start).max(0) as u64;
    if let Some(summary) = summaries
        .iter_mut()
        .find(|summary| summary.version == version)
    {
        summary.first_used_at = summary.first_used_at.min(start);
        summary.last_used_at = summary.last_used_at.max(end);
        summary.total_seconds = summary.total_seconds.saturating_add(duration);
        summary.session_count = summary.session_count.saturating_add(1);
        if current {
            summary.current = true;
            summary.current_since = Some(
                summary
                    .current_since
                    .map_or(start, |current_since| current_since.min(start)),
            );
        }
    } else {
        summaries.push(VersionUsageSummary {
            version: version.to_string(),
            first_used_at: start,
            last_used_at: end,
            total_seconds: duration,
            session_count: 1,
            current,
            current_since,
        });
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

    fn session(version: &str, started_at: i64, ended_at: i64) -> VersionUseSession {
        VersionUseSession {
            version: version.to_string(),
            started_at,
            ended_at,
        }
    }

    fn history(sessions: Vec<VersionUseSession>) -> VersionUsageHistory {
        VersionUsageHistory { sessions }
    }

    fn temp_path(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "muxterm-version-usage-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root.join("version-usage.jsonl")
    }

    #[test]
    fn appends_and_loads_completed_sessions() {
        let path = temp_path("append");
        VersionUsageHistory::append(&path, &session("v1.0.0", 1_000, 1_600)).unwrap();
        VersionUsageHistory::append(&path, &session("v2.0.0", 2_000, 2_900)).unwrap();

        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), 2);
        assert_eq!(history.sessions()[0], session("v1.0.0", 1_000, 1_600));
        assert_eq!(history.sessions()[1], session("v2.0.0", 2_000, 2_900));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn partial_or_corrupt_lines_are_skipped() {
        let path = temp_path("corrupt");
        std::fs::write(
            &path,
            concat!(
                "{\"version\":\"v1.0.0\",\"started_at\":100,\"ended_at\":200}\n",
                "{not json\n",
                "{\"version\":\"v1.1.0\",\"started_at\":300}\n",
                "{\"version\":\"v1.2.0\",\"started_at\":400,\"ended_at\":200}\n",
                "{\"version\":\"v2.0.0\",\"started_at\":500,\"ended_at\":600}\n",
            ),
        )
        .unwrap();

        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), 2);
        assert_eq!(history.sessions()[0].version, "v1.0.0");
        assert_eq!(history.sessions()[1].version, "v2.0.0");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn append_repairs_a_missing_trailing_newline() {
        let path = temp_path("newline");
        std::fs::write(
            &path,
            "{\"version\":\"v1.0.0\",\"started_at\":100,\"ended_at\":200}",
        )
        .unwrap();
        VersionUsageHistory::append(&path, &session("v2.0.0", 300, 400)).unwrap();

        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), 2);
        assert_eq!(history.sessions()[1].version, "v2.0.0");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn summarizes_completed_sessions_and_the_current_one() {
        let history = history(vec![
            session("v1.0.0", 1_000, 1_600),
            session("v2.0.0", 2_000, 2_900),
            session("v1.0.0", 5_000, 5_200),
        ]);
        let summary = history.summarize(Some(("v1.0.0", 6_000)), 6_300);

        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].version, "v1.0.0");
        assert_eq!(summary[0].first_used_at, 1_000);
        assert_eq!(summary[0].last_used_at, 6_300);
        assert_eq!(summary[0].total_seconds, 600 + 200 + 300);
        assert_eq!(summary[0].session_count, 3);
        assert!(summary[0].current);
        assert_eq!(summary[0].current_since, Some(6_000));
        assert_eq!(summary[1].version, "v2.0.0");
        assert!(!summary[1].current);
    }

    #[test]
    fn current_version_without_history_still_appears() {
        let history = VersionUsageHistory::new();
        let summary = history.summarize(Some(("v2.0.0", 1_000)), 1_500);
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].version, "v2.0.0");
        assert_eq!(summary[0].total_seconds, 500);
        assert_eq!(summary[0].session_count, 1);
        assert!(summary[0].current);
    }

    #[test]
    fn sessions_are_capped_on_load() {
        let path = temp_path("cap");
        for index in 0..(MAX_SESSIONS + 2) {
            let start = index as i64 + 1;
            VersionUsageHistory::append(&path, &session("v1.0.0", start, start + 1)).unwrap();
        }
        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), MAX_SESSIONS);
        assert_eq!(
            history.sessions().last().unwrap().started_at,
            (MAX_SESSIONS + 2) as i64
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
