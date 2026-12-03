//! 版本使用记录：append-only JSONL，每小时一个检查点，退出时追加完成记录。
//!
//! 记录格式（一行一个 JSON 对象）：
//!
//! ```text
//! {"kind":"checkpoint","session_id":"...","version":"v1.3.0","started_at":...,"last_seen_at":...}
//! {"kind":"complete","session_id":"...","version":"v1.3.0","started_at":...,"ended_at":...}
//! ```
//!
//! 设计取舍：
//!
//! * 启动不写；第一次检查点在启动 1 小时后。
//! * 运行期每小时追加一行，不重写历史。
//! * 正常退出追加一条完成记录，读取时完成记录优先于检查点。
//! * 异常退出没有完成记录，读取时用最后检查点时间收尾，最多少算 1 小时。
//! * 所有行按 `session_id` 分组，多个实例同时运行也不会互相覆盖。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// 检查点间隔：1 小时。
pub const HEARTBEAT_SECONDS: i64 = 3_600;

/// 读取时保留的最近会话上限；文件本身按行追加，不主动重写。
pub const MAX_SESSIONS: usize = 10_000;

/// 一次已完成的版本使用会话。
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// 已完成会话的内存视图；不负责启动/退出/心跳时机。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionUsageHistory {
    sessions: Vec<VersionUseSession>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum UsageRecord<'a> {
    Checkpoint {
        session_id: &'a str,
        version: &'a str,
        started_at: i64,
        last_seen_at: i64,
    },
    Complete {
        session_id: &'a str,
        version: &'a str,
        started_at: i64,
        ended_at: i64,
    },
}

/// 读取用的宽松结构：兼容早期没有 `kind` 的完成记录。
#[derive(Deserialize)]
struct RawRecord {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    version: String,
    started_at: i64,
    #[serde(default)]
    last_seen_at: Option<i64>,
    #[serde(default)]
    ended_at: Option<i64>,
}

struct Group {
    version: String,
    started_at: i64,
    last_seen_at: i64,
    ended_at: Option<i64>,
}

impl VersionUsageHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sessions(&self) -> &[VersionUseSession] {
        &self.sessions
    }

    /// 读取 JSONL，按 `session_id` 合并检查点与完成记录。
    ///
    /// 完成记录优先；只有检查点说明进程异常退出，用最后检查点收尾。
    pub fn load(path: &Path) -> Self {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(_) => return Self::default(),
        };
        let mut groups: Vec<Group> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();

        for (line_index, line) in raw.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<RawRecord>(line) else {
                continue;
            };
            if record.started_at <= 0 {
                continue;
            }
            let kind = record.kind.as_deref();
            match kind {
                Some("checkpoint") => {}
                None | Some("complete") if record.ended_at.is_some() => {}
                _ => continue,
            }
            let session_id = record
                .session_id
                .unwrap_or_else(|| format!("legacy-{line_index}"));

            let position = match index.get(&session_id) {
                Some(&position) => position,
                None => {
                    groups.push(Group {
                        version: record.version.clone(),
                        started_at: record.started_at,
                        last_seen_at: record.started_at,
                        ended_at: None,
                    });
                    let position = groups.len() - 1;
                    index.insert(session_id, position);
                    position
                }
            };
            let group = &mut groups[position];
            group.started_at = group.started_at.min(record.started_at);

            match kind {
                Some("checkpoint") => {
                    let last_seen = record.last_seen_at.unwrap_or(record.started_at);
                    group.last_seen_at = group.last_seen_at.max(last_seen);
                }
                // 完成记录；早期版本没有 `kind`，但有 `ended_at`。
                _ => {
                    if let Some(ended_at) = record.ended_at {
                        group.ended_at = Some(
                            group
                                .ended_at
                                .map_or(ended_at, |current| current.max(ended_at)),
                        );
                        group.last_seen_at = group.last_seen_at.max(ended_at);
                    }
                }
            }
        }

        let mut sessions: Vec<VersionUseSession> = groups
            .into_iter()
            .filter_map(|group| {
                let ended_at = group.ended_at.unwrap_or(group.last_seen_at);
                (ended_at >= group.started_at).then_some(VersionUseSession {
                    version: group.version,
                    started_at: group.started_at,
                    ended_at,
                })
            })
            .collect();
        sessions.sort_by_key(|session| session.started_at);
        if sessions.len() > MAX_SESSIONS {
            let drop = sessions.len() - MAX_SESSIONS;
            sessions.drain(0..drop);
        }
        Self { sessions }
    }

    /// 追加一条小时检查点；只写这一行。
    pub fn append_checkpoint(
        path: &Path,
        session_id: &str,
        version: &str,
        started_at: i64,
        last_seen_at: i64,
    ) -> std::io::Result<()> {
        append_line(
            path,
            &UsageRecord::Checkpoint {
                session_id,
                version,
                started_at,
                last_seen_at,
            },
        )
    }

    /// 追加一条完成记录；只写这一行。
    pub fn append_complete(
        path: &Path,
        session_id: &str,
        session: &VersionUseSession,
    ) -> std::io::Result<()> {
        append_line(
            path,
            &UsageRecord::Complete {
                session_id,
                version: &session.version,
                started_at: session.started_at,
                ended_at: session.ended_at,
            },
        )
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

fn append_line(path: &Path, record: &UsageRecord<'_>) -> std::io::Result<()> {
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
    let line = serde_json::to_string(record).map_err(std::io::Error::other)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    file.flush()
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

/// 新的会话 id：进程 id + 纳秒时间 + 进程内序号，避免会话互相合并。
pub fn new_session_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{sequence}", std::process::id())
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
    fn checkpoints_and_complete_merge_into_one_session() {
        let path = temp_path("merge");
        VersionUsageHistory::append_checkpoint(&path, "s1", "v1.0.0", 1_000, 4_600).unwrap();
        VersionUsageHistory::append_checkpoint(&path, "s1", "v1.0.0", 1_000, 8_200).unwrap();
        VersionUsageHistory::append_complete(&path, "s1", &session("v1.0.0", 1_000, 9_000))
            .unwrap();

        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), 1);
        assert_eq!(history.sessions()[0], session("v1.0.0", 1_000, 9_000));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn checkpoint_without_complete_is_closed_at_last_seen() {
        let path = temp_path("crash");
        VersionUsageHistory::append_checkpoint(&path, "s1", "v1.0.0", 1_000, 4_600).unwrap();
        VersionUsageHistory::append_checkpoint(&path, "s1", "v1.0.0", 1_000, 8_200).unwrap();

        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), 1);
        assert_eq!(history.sessions()[0], session("v1.0.0", 1_000, 8_200));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn sessions_from_different_instances_do_not_merge() {
        let path = temp_path("instances");
        VersionUsageHistory::append_checkpoint(&path, "a", "v1.0.0", 1_000, 4_600).unwrap();
        VersionUsageHistory::append_complete(&path, "a", &session("v1.0.0", 1_000, 5_000)).unwrap();
        VersionUsageHistory::append_checkpoint(&path, "b", "v2.0.0", 2_000, 5_600).unwrap();
        VersionUsageHistory::append_complete(&path, "b", &session("v2.0.0", 2_000, 6_000)).unwrap();

        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), 2);
        assert_eq!(history.sessions()[0], session("v1.0.0", 1_000, 5_000));
        assert_eq!(history.sessions()[1], session("v2.0.0", 2_000, 6_000));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn legacy_completed_lines_still_load() {
        let path = temp_path("legacy");
        std::fs::write(
            &path,
            "{\"version\":\"v1.0.0\",\"started_at\":100,\"ended_at\":200}\n",
        )
        .unwrap();

        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), 1);
        assert_eq!(history.sessions()[0], session("v1.0.0", 100, 200));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn partial_or_corrupt_lines_are_skipped() {
        let path = temp_path("corrupt");
        std::fs::write(
            &path,
            concat!(
                "{\"kind\":\"checkpoint\",\"session_id\":\"s1\",\"version\":\"v1.0.0\",\"started_at\":100,\"last_seen_at\":200}\n",
                "{not json\n",
                "{\"kind\":\"complete\",\"session_id\":\"s1\",\"version\":\"v1.0.0\",\"started_at\":100,\"ended_at\":200}\n",
                "{\"kind\":\"complete\",\"session_id\":\"s2\",\"version\":\"v1.1.0\",\"started_at\":300}\n",
                "{\"kind\":\"complete\",\"session_id\":\"s3\",\"version\":\"v1.2.0\",\"started_at\":400,\"ended_at\":200}\n",
                "{\"kind\":\"complete\",\"session_id\":\"s4\",\"version\":\"v2.0.0\",\"started_at\":500,\"ended_at\":600}\n",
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
        VersionUsageHistory::append_checkpoint(&path, "s1", "v2.0.0", 300, 400).unwrap();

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
            VersionUsageHistory::append_complete(
                &path,
                &format!("s{index}"),
                &session("v1.0.0", start, start + 1),
            )
            .unwrap();
        }
        let history = VersionUsageHistory::load(&path);
        assert_eq!(history.sessions().len(), MAX_SESSIONS);
        assert_eq!(
            history.sessions().last().unwrap().started_at,
            (MAX_SESSIONS + 2) as i64
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn session_ids_are_unique() {
        assert_ne!(new_session_id(), new_session_id());
    }
}
