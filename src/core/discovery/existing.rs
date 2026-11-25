//! 已有的连接发现（W20）：本地/SSH 的 tmux session + Herdr workspace。
//!
//! 只读、无状态、不建 Runtime。本地 Herdr 走 socket JSON（禁止
//! `Command::new("herdr")`）；SSH 走 `ssh … herdr session list`（discovery
//! 层，与 `ssh … tmux list-sessions` 同类，不是 Runtime）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::projects::{TargetRuntime, TargetTransport};

use super::{list_local_tmux_sessions, list_ssh_tmux_sessions, TmuxSessionInfo};

/// 已有的连接面板里的一行（tmux session 或 Herdr workspace）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingEntry {
    pub title: String,
    pub runtime: TargetRuntime,
    pub transport: TargetTransport,
    pub tmux_session: Option<String>,
    /// tmux target-side socket (`None` means the target's default server).
    /// Local test discovery carries the isolated `-L` name here; SSH carries
    /// the remote socket so an Existing row reattaches to the same server.
    pub tmux_socket: Option<String>,
    /// Herdr named session 名（默认 socket 为 "default"）。
    pub herdr_session: Option<String>,
    pub herdr_workspace_id: Option<String>,
    /// 本机绝对路径；SSH 在 prepare 之后才是本地转发路径。
    pub herdr_socket: Option<String>,
    /// 还没打开成 workspace 的 Herdr git worktree（checkout 路径）。
    ///
    /// 有值 = 这一行是「可打开的 worktree」而不是「已存在的 workspace」；
    /// 身份是 path + branch，不是显示名（同名 worktree 很常见）。
    pub herdr_worktree_path: Option<String>,
    pub herdr_worktree_branch: Option<String>,
}

impl ExistingEntry {
    /// 副标题：`runtime @ transport`（与 Project 行同款）。
    pub fn subtitle(&self) -> String {
        format!("{} @ {}", self.runtime.as_str(), self.transport.label())
    }

    /// 转换成可供 Catalog resolver 使用的目标描述。
    ///
    /// Existing 的 attach identity 必须来自发现结果中的 typed 字段；这里
    /// 不从 workspace id 猜项目路径，也不从本机 HOME 猜 SSH socket。
    pub fn target_config(&self) -> crate::projects::TargetConfig {
        use crate::projects::TargetConfig;

        let path = if let Some(worktree) = &self.herdr_worktree_path {
            worktree.clone()
        } else if self.runtime == TargetRuntime::Herdr {
            String::new()
        } else {
            "~".to_string()
        };
        let mut config = TargetConfig::new(
            self.title.clone(),
            self.runtime,
            self.transport.clone(),
            path,
        );
        config.session = match self.runtime {
            TargetRuntime::Tmux => self.tmux_session.clone(),
            TargetRuntime::Herdr => self.herdr_session.clone(),
            TargetRuntime::Shell => None,
        };
        config.socket = match self.runtime {
            TargetRuntime::Tmux => self.tmux_socket.clone(),
            TargetRuntime::Herdr => self.herdr_socket.clone(),
            TargetRuntime::Shell => None,
        };
        config.workspace_id = self.herdr_workspace_id.clone();
        config
    }
}

/// 本地 tmux：只读 `list-sessions`（测试传 `-L muxterm-test-*`）。
pub fn discover_local_tmux(socket: Option<&str>) -> Vec<ExistingEntry> {
    list_local_tmux_sessions(socket)
        .into_iter()
        .map(|s| tmux_entry(s, TargetTransport::Local, socket.map(str::to_owned)))
        .collect()
}

fn tmux_entry(
    s: TmuxSessionInfo,
    transport: TargetTransport,
    tmux_socket: Option<String>,
) -> ExistingEntry {
    ExistingEntry {
        title: s.name.clone(),
        runtime: TargetRuntime::Tmux,
        transport,
        tmux_session: Some(s.name),
        tmux_socket,
        herdr_session: None,
        herdr_workspace_id: None,
        herdr_socket: None,
        herdr_worktree_path: None,
        herdr_worktree_branch: None,
    }
}

/// 本地 Herdr：扫描 `HERDR_SOCKET_PATH`（测试）→ 默认 socket → named sessions。
///
/// `config_dir` 覆盖 `~/.config/herdr`（测试传临时目录，避免扫到用户默认）。
/// 连不上的 socket 跳过，不 panic。
pub fn discover_local_herdr(config_dir: Option<&Path>) -> Vec<ExistingEntry> {
    let mut out = Vec::new();
    for (session_name, socket) in discover_local_herdr_namespaces(config_dir) {
        let workspaces =
            crate::runtime::list_herdr_workspaces_at(&session_name, Path::new(&socket))
                .unwrap_or_default();
        for ws in &workspaces {
            out.push(ExistingEntry {
                title: ws.label.clone(),
                runtime: TargetRuntime::Herdr,
                transport: TargetTransport::Local,
                tmux_session: None,
                tmux_socket: None,
                herdr_session: Some(session_name.clone()),
                herdr_workspace_id: Some(ws.workspace_id.clone()),
                herdr_socket: Some(socket.clone()),
                herdr_worktree_path: None,
                herdr_worktree_branch: None,
            });
        }
        // Herdr 的侧栏也列「还没打开成 workspace」的 git worktree。用户在这边
        // 找不到它们，就会觉得 herdr 里两个同名 yaklang、muxterm 里只有一个。
        // 同一个仓库的多个 workspace 会返回同一批 checkout，按 path 去重。
        let mut repos = std::collections::HashSet::new();
        let worktrees = workspaces.iter().filter_map(|ws| {
            let list = crate::runtime::list_herdr_worktrees_at(
                &session_name,
                Path::new(&socket),
                &ws.workspace_id,
            )?;
            // 同一个仓库的每个 workspace 都会返回同一批 checkout：只问一次。
            let repo = list
                .first()
                .map(|worktree| worktree.repo_root.clone())
                .unwrap_or_default();
            if !repo.is_empty() && !repos.insert(repo) {
                return None;
            }
            Some(list)
        });
        out.extend(unopened_worktree_entries(&session_name, &socket, worktrees));
    }
    out
}

/// 只保留「还没打开成 workspace」的 worktree，并按 checkout 路径去重。
fn unopened_worktree_entries(
    session_name: &str,
    socket: &str,
    lists: impl Iterator<Item = Vec<crate::runtime::HerdrWorktreeProbe>>,
) -> Vec<ExistingEntry> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for worktree in lists.flatten() {
        if worktree.open_workspace_id.is_some() || !seen.insert(worktree.path.clone()) {
            continue;
        }
        out.push(ExistingEntry {
            title: worktree.label,
            runtime: TargetRuntime::Herdr,
            transport: TargetTransport::Local,
            tmux_session: None,
            tmux_socket: None,
            herdr_session: Some(session_name.to_string()),
            herdr_workspace_id: None,
            herdr_socket: Some(socket.to_string()),
            herdr_worktree_path: Some(worktree.path),
            herdr_worktree_branch: Some(worktree.branch),
        });
    }
    out
}

/// 本地正在运行的 Herdr namespace。即使 session 暂时没有 workspace，也
/// 必须出现在 create target 选择中。
pub(crate) fn local_herdr_config_dir() -> PathBuf {
    // Windows 上 Herdr 用 %APPDATA%\herdr；Unix 仍是 XDG/HOME 推导。
    crate::os::config_home()
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        })
        .join("herdr")
}

pub(crate) fn discover_local_herdr_namespaces(config_dir: Option<&Path>) -> Vec<(String, String)> {
    let mut sockets: Vec<PathBuf> = Vec::new();
    // 测试 override：设了 HERDR_SOCKET_PATH 就只扫它，禁止连用户默认。
    if let Ok(env) = std::env::var("HERDR_SOCKET_PATH") {
        if !env.trim().is_empty() {
            sockets.push(PathBuf::from(env));
            return scan_running_sockets(sockets, None);
        }
    }
    let base = config_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(local_herdr_config_dir);
    let default = base.join("herdr.sock");
    if default.exists() {
        sockets.push(default.clone());
    }
    if let Ok(entries) = std::fs::read_dir(base.join("sessions")) {
        for entry in entries.flatten() {
            let socket = entry.path().join("herdr.sock");
            if socket.exists() {
                sockets.push(socket);
            }
        }
    }
    if sockets.is_empty() && config_dir.is_none() {
        // Windows 的 Herdr 端点不是文件，目录扫描永远为空；问 Herdr 自己
        // （`session list --json` 同时给出 session 名和 socket）。
        // 调用方显式给了目录时尊重它：测试用临时目录表示「这里什么都没有」。
        return herdr_session_list_running();
    }
    scan_running_sockets(sockets, Some(default))
}

/// `herdr session list --json` 里的运行中 session。
///
/// 端点字符串原样返回：Unix 是 socket 路径，Windows 是命名管道名（或
/// `\\.\pipe\...`），连接侧由 [`crate::ipc::endpoint_from_raw`] 解释。
fn herdr_session_list_running() -> Vec<(String, String)> {
    let output = std::process::Command::new("herdr")
        .args(["session", "list", "--json"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    let Some(sessions) = value.get("sessions").and_then(|value| value.as_array()) else {
        return out;
    };
    for session in sessions {
        if !session
            .get("running")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let name = session
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let socket = session
            .get("socket_path")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if socket.is_empty() {
            continue;
        }
        if !out.iter().any(|(existing, _)| existing == &name) {
            out.push((name, socket.to_string()));
        }
    }
    out
}

/// 逐个 socket ping，产出可安全用于 workspace.create 的运行中 namespace。
fn scan_running_sockets(sockets: Vec<PathBuf>, default: Option<PathBuf>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for socket in sockets {
        let session_name = if default.as_deref() == Some(socket.as_path()) {
            "default".to_string()
        } else {
            socket
                .parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        };
        let Some(_) = crate::runtime::list_herdr_workspaces_at(&session_name, &socket) else {
            continue;
        };
        let socket = socket.to_string_lossy().to_string();
        if seen.insert((session_name.clone(), socket.clone())) {
            out.push((session_name, socket));
        }
    }
    out
}

/// SSH tmux：`ssh … tmux list-sessions`（超时 2s，失败 = 没有 tmux）。
pub fn discover_ssh_tmux(
    alias: &str,
    ssh_config_path: Option<&str>,
    remote_socket: Option<&str>,
    timeout: Duration,
) -> Vec<ExistingEntry> {
    match list_ssh_tmux_sessions(alias, ssh_config_path, remote_socket, timeout) {
        Ok(sessions) => sessions
            .into_iter()
            .map(|s| {
                tmux_entry(
                    s,
                    TargetTransport::Ssh {
                        name: alias.to_string(),
                    },
                    remote_socket.map(str::to_owned),
                )
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// SSH Herdr：`ssh … env -u HERDR_ENV -u HERDR_SESSION herdr session list --json`，
/// 再对每个 running session 拉 `workspace list`。失败 = 该 host 无 Herdr。
pub fn discover_ssh_herdr(
    alias: &str,
    ssh_config_path: Option<&str>,
    timeout: Duration,
) -> Vec<ExistingEntry> {
    let Some(sessions) = ssh_herdr_sessions(alias, ssh_config_path, timeout) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (session_name, socket_path) in sessions {
        let cmd = if session_name == "default" {
            "env -u HERDR_ENV -u HERDR_SESSION PATH=\"$HOME/.local/bin:$PATH\" herdr workspace list"
                .to_string()
        } else {
            format!(
                "env -u HERDR_ENV -u HERDR_SESSION PATH=\"$HOME/.local/bin:$PATH\" herdr --session {session_name} workspace list"
            )
        };
        let Some(stdout) = ssh_run(alias, ssh_config_path, &cmd, timeout) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&stdout) else {
            continue;
        };
        let Some(workspaces) = v
            .get("result")
            .and_then(|r| r.get("workspaces"))
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for ws in workspaces {
            let Some(ws_id) = ws.get("workspace_id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let label = ws
                .get("label")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(ws_id);
            out.push(ExistingEntry {
                title: label.to_string(),
                runtime: TargetRuntime::Herdr,
                transport: TargetTransport::Ssh {
                    name: alias.to_string(),
                },
                tmux_session: None,
                tmux_socket: None,
                herdr_session: Some(session_name.clone()),
                herdr_workspace_id: Some(ws_id.to_string()),
                herdr_socket: Some(socket_path.clone()),
                herdr_worktree_path: None,
                herdr_worktree_branch: None,
            });
        }
    }
    out
}

/// 查远端已运行 Herdr named session 的 API socket 路径。
///
/// 用于 SSH Herdr 身份解析：只返回当前正在运行的 session socket。
/// `session == "default"` 时匹配名为 default / 空名的条目；按创建请求
/// 启动缺失 server 的行为由 RuntimeProvider 负责。
pub fn ssh_herdr_running_socket(
    alias: &str,
    session: &str,
    ssh_config_path: Option<&str>,
    timeout: Duration,
) -> Option<String> {
    let sessions = ssh_herdr_sessions(alias, ssh_config_path, timeout)?;
    let want = if session.is_empty() {
        "default"
    } else {
        session
    };
    sessions.into_iter().find_map(|(name, socket)| {
        let name = if name.is_empty() {
            "default"
        } else {
            name.as_str()
        };
        if name == want && !socket.is_empty() {
            Some(socket)
        } else {
            None
        }
    })
}

/// `ssh … herdr session list --json` → `(session_name, socket_path)`（running 的）。
pub(crate) fn ssh_herdr_sessions(
    alias: &str,
    ssh_config_path: Option<&str>,
    timeout: Duration,
) -> Option<Vec<(String, String)>> {
    let cmd = "env -u HERDR_ENV -u HERDR_SESSION PATH=\"$HOME/.local/bin:$PATH\" herdr session list --json";
    let stdout = ssh_run(alias, ssh_config_path, cmd, timeout)?;
    let v: serde_json::Value = serde_json::from_str(&stdout).ok()?;
    let sessions = v.get("sessions").or_else(|| v.get("result"))?;
    let sessions = sessions
        .as_array()
        .cloned()
        .or_else(|| {
            sessions
                .get("sessions")
                .and_then(serde_json::Value::as_array)
                .cloned()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for s in sessions {
        let status = s
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let running = s
            .get("running")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if status != "running" && !running {
            continue;
        }
        let name = s
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("default")
            .to_string();
        let socket = s
            .get("socket_path")
            .or_else(|| s.get("socket"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push((name, socket));
    }
    Some(out)
}

/// 跑一条 ssh 只读命令，硬超时；失败返回 None。
///
/// 用读线程收 output，主线程只等 channel：`try_wait` 会 reap 子进程，
/// 之后再 `wait_with_output` 拿不到 stdout。
fn ssh_run(
    alias: &str,
    ssh_config_path: Option<&str>,
    remote_cmd: &str,
    timeout: Duration,
) -> Option<String> {
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=2"]);
    if let Some(cfg) = ssh_config_path {
        cmd.args(["-F", cfg]);
    }
    cmd.arg(alias).arg("--").arg(remote_cmd);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<Vec<u8>>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let result = std::io::Read::read_to_end(&mut stdout, &mut buf).map(|_| buf);
        let _ = tx.send(result);
    });
    let deadline = Instant::now() + timeout;
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(bytes)) => {
                let status = child.wait().ok()?;
                if !status.success() {
                    return None;
                }
                return Some(String::from_utf8_lossy(&bytes).to_string());
            }
            Ok(Err(_)) => return None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W20d 纯逻辑：空目录 + 无 env → 空列表，不 panic。
    #[test]
    fn discover_local_herdr_empty_without_sockets() {
        let tmp = std::env::temp_dir().join(format!(
            "muxterm-test-herdr-disc-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HERDR_SOCKET_PATH", "");
        let entries = discover_local_herdr(Some(&tmp));
        assert!(entries.is_empty(), "空目录 + 无 env 必须为空: {entries:?}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn probe(path: &str, branch: &str, open: Option<&str>) -> crate::runtime::HerdrWorktreeProbe {
        crate::runtime::HerdrWorktreeProbe {
            path: path.to_string(),
            branch: branch.to_string(),
            label: "yaklang".to_string(),
            open_workspace_id: open.map(str::to_string),
            repo_root: "/Yak/yaklang".to_string(),
        }
    }

    /// 只列没打开的 worktree；同名不同 checkout 两行都要在，同一 checkout 不重复。
    #[test]
    fn unopened_worktrees_keep_same_named_checkouts_and_skip_open_ones() {
        let lists = vec![
            vec![
                probe("/Yak/yaklang", "main", Some("wT")),
                probe("/Yak/mitm", "fix/mitm", None),
                probe("/Yak/jar", "test/java", None),
            ],
            // 同一仓库的另一个 workspace 会返回同一批 checkout。
            vec![probe("/Yak/mitm", "fix/mitm", None)],
        ];
        let rows = unopened_worktree_entries("default", "/tmp/herdr.sock", lists.into_iter());
        let paths: Vec<_> = rows
            .iter()
            .map(|row| row.herdr_worktree_path.clone().unwrap_or_default())
            .collect();
        assert_eq!(paths, ["/Yak/mitm", "/Yak/jar"]);
        assert!(rows.iter().all(|row| row.title == "yaklang"));
        assert_eq!(
            rows[0].herdr_worktree_branch.as_deref(),
            Some("fix/mitm"),
            "分支只是展示字段，不能丢"
        );
        assert!(rows.iter().all(|row| row.herdr_workspace_id.is_none()));
    }
}
