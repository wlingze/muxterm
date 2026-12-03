//! HerdrDriver：包装 HerdrRuntime + HerdrSession；SSH 走 socket 转发。

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::anyhow;

use crate::protocol::candidate::ExistingCandidate;
use crate::runtime::herdr::runtime::HerdrRuntime;
use crate::runtime::herdr::session::HerdrSession;
use crate::runtime::RuntimeProvider;
use crate::runtime::{
    Runtime, RuntimeCapability, RuntimeError, RuntimeNamespace, RuntimeResult, RuntimeSpec,
};
use crate::transport::{ChannelKind, ChannelRequest, Connect, TargetConnection};

const HERDR_STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
const HERDR_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(1);
/// SSH 转发刚建立时，本地 socket 可能先出现、远端通道还没就绪。
/// 一次 ping 失败不代表 server 挂了；给 control-master 切换 / Herdr
/// socket handoff 留一个约 800ms 的窗口。
const HERDR_PING_ATTEMPTS: usize = 5;
const HERDR_PING_RETRY_DELAY: Duration = Duration::from_millis(200);

fn retry_ping<F>(attempts: usize, delay: Duration, mut ping: F) -> anyhow::Result<()>
where
    F: FnMut() -> anyhow::Result<()>,
{
    let attempts = attempts.max(1);
    let mut last_error = None;
    for attempt in 0..attempts {
        match ping() {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt + 1 < attempts {
                    thread::sleep(delay);
                }
            }
        }
    }
    Err(last_error.expect("attempts.max(1) 保证至少执行一次"))
}

/// herdr 插件（local / ssh）。
pub struct HerdrDriver;

/// 本地 Herdr API socket：default → `~/.config/herdr/herdr.sock`；
/// named → `~/.config/herdr/sessions/<name>/herdr.sock`。
/// `HERDR_SOCKET_PATH` 仍可整体覆盖（测试隔离用）。
///
/// Windows 的 Herdr 端点不是文件而是命名管道，路径推导没有意义：先问
/// `herdr status --json` 要 `server.socket`（Herdr 0.9.5 起），问不到再按
/// Herdr 的命名规则兜底（default → `herdr`，named → `herdr-<session>`）。
fn local_herdr_socket_for(session: &str) -> String {
    if let Ok(path) = std::env::var("HERDR_SOCKET_PATH") {
        let path = path.trim();
        if !path.is_empty() {
            return path.to_string();
        }
    }
    #[cfg(windows)]
    {
        if let Some(socket) = herdr_status_socket(session) {
            return socket;
        }
        if session.is_empty() || session == "default" {
            "herdr".to_string()
        } else {
            format!("herdr-{session}")
        }
    }
    #[cfg(not(windows))]
    {
        let base = crate::discovery::existing::local_herdr_config_dir();
        if session.is_empty() || session == "default" {
            base.join("herdr.sock").to_string_lossy().into_owned()
        } else {
            base.join("sessions")
                .join(session)
                .join("herdr.sock")
                .to_string_lossy()
                .into_owned()
        }
    }
}

/// 问本机 Herdr 自己的 API 端点（Windows：命名管道名）。
///
/// 只在 Windows 上调用；Herdr 未运行或输出不可解析时返回 None，由调用方兜底。
fn herdr_status_socket(session: &str) -> Option<String> {
    let mut command = std::process::Command::new("herdr");
    if !session.is_empty() && session != "default" {
        command.arg("--session").arg(session);
    }
    let output = command
        .args(["status", "--json"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let socket = value.get("server")?.get("socket")?.as_str()?.trim();
    if socket.is_empty() {
        None
    } else {
        Some(socket.to_string())
    }
}

fn ensure_ssh_herdr_session(
    connection: &dyn TargetConnection,
    session: &str,
    socket_hint: Option<&str>,
) -> RuntimeResult<String> {
    let alias = connection.target();
    if alias.is_empty() {
        return Err(RuntimeError::message("SSH Herdr 缺 target alias"));
    }

    let ssh_config = std::env::var("MUXTERM_SSH_CONFIG_PATH").ok();
    let remote_sessions = crate::discovery::existing::ssh_herdr_sessions(
        alias,
        ssh_config.as_deref(),
        HERDR_DISCOVERY_TIMEOUT,
    );
    if let Some(sessions) = remote_sessions.as_ref() {
        if let Some((_, socket)) = sessions.iter().find(|(name, _)| {
            let name = if name.is_empty() {
                "default"
            } else {
                name.as_str()
            };
            name == session
        }) {
            if !socket.is_empty() {
                if let Some(socket_hint) = socket_hint.filter(|hint| *hint != socket) {
                    let hinted = HerdrSession::with_connection(
                        Connect::new("ssh", alias),
                        session,
                        socket_hint,
                    );
                    if hinted.ping().is_ok() {
                        return Ok(socket_hint.to_string());
                    }
                }
                return Ok(socket.clone());
            }
            if let Some(socket_hint) = socket_hint {
                let hinted =
                    HerdrSession::with_connection(Connect::new("ssh", alias), session, socket_hint);
                if hinted.ping().is_ok() {
                    return Ok(socket_hint.to_string());
                }
            }
            return Err(RuntimeError::message(format!(
                "SSH Herdr session `{session}` 正在运行，但没有返回 socket 路径"
            )));
        }
    }

    // A configured socket may still be live while session discovery is
    // temporarily unavailable. Probe it before starting another server.
    if let Some(socket) = socket_hint {
        let existing = HerdrSession::with_connection(Connect::new("ssh", alias), session, socket);
        if existing.ping().is_ok() {
            return Ok(socket.to_string());
        }
    }

    start_ssh_herdr_server(connection, session)?;
    let deadline = Instant::now() + HERDR_STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(sessions) = crate::discovery::existing::ssh_herdr_sessions(
            alias,
            ssh_config.as_deref(),
            HERDR_DISCOVERY_TIMEOUT,
        ) {
            if let Some((_, socket)) = sessions.iter().find(|(name, _)| {
                let name = if name.is_empty() {
                    "default"
                } else {
                    name.as_str()
                };
                name == session
            }) {
                if !socket.is_empty() {
                    if let Some(socket_hint) = socket_hint.filter(|hint| *hint != socket) {
                        let hinted = HerdrSession::with_connection(
                            Connect::new("ssh", alias),
                            session,
                            socket_hint,
                        );
                        if hinted.ping().is_ok() {
                            return Ok(socket_hint.to_string());
                        }
                    }
                    return Ok(socket.clone());
                }
            }
        }
        if let Some(socket) = socket_hint {
            let session_api =
                HerdrSession::with_connection(Connect::new("ssh", alias), session, socket);
            if session_api.ping().is_ok() {
                return Ok(socket.to_string());
            }
        }
        thread::sleep(Duration::from_millis(150));
    }

    Err(RuntimeError::message(format!(
        "已在 SSH target `{alias}` 启动 Herdr session `{session}`，但 {HERDR_STARTUP_TIMEOUT:?} 内没有发现可用 socket"
    )))
}

fn start_ssh_herdr_server(connection: &dyn TargetConnection, session: &str) -> RuntimeResult<()> {
    const START_SCRIPT: &str = "unset HERDR_ENV HERDR_SESSION; PATH=\"$HOME/.local/bin:$PATH\"; export PATH; command -v herdr >/dev/null 2>&1 || { printf '%s\\n' 'herdr executable not found in PATH' >&2; exit 127; }; herdr --session \"$1\" server >/dev/null 2>&1 </dev/null &";
    // server 的环境会被它恢复的 pane 继承：探测不到 UTF-8 时 pane 会跑在 C
    // locale，中文输入和提示符符号都会变成 `\M-...` 之类的转义。
    let locale = super::super::terminal_env::installed_utf8_locale(connection);
    if locale.is_none() {
        tracing::warn!(
            target = "muxterm::herdr",
            session,
            "启动 Herdr server 时未探测到 UTF-8 locale：新 pane 会继承 server 的 C locale"
        );
    }
    let output = connection
        .exec_command(ChannelRequest::Exec {
            argv: vec![
                "sh".into(),
                "-c".into(),
                START_SCRIPT.into(),
                "muxterm".into(),
                session.into(),
            ],
            cwd: None,
            env: locale
                .as_deref()
                .map(super::locale::locale_env)
                .unwrap_or_default(),
            pty: None,
        })
        .map_err(|error| {
            RuntimeError::message(format!(
                "通过 SSH 启动 Herdr session `{session}` 失败: {error}"
            ))
        })?;
    if output.status != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("远端命令退出码 {}", output.status)
        } else {
            stderr
        };
        return Err(RuntimeError::message(format!(
            "通过 SSH 启动 Herdr session `{session}` 失败: {detail}"
        )));
    }
    Ok(())
}

impl RuntimeProvider for HerdrDriver {
    fn id(&self) -> &'static str {
        "herdr"
    }

    fn name(&self) -> &'static str {
        "herdr"
    }

    fn support(&self) -> &'static [RuntimeCapability] {
        &[
            RuntimeCapability::PersistDetach,
            RuntimeCapability::RuntimeUpdate,
            RuntimeCapability::ServerScroll,
            RuntimeCapability::SessionClipboard,
            RuntimeCapability::Discover,
            RuntimeCapability::MultiTab,
            RuntimeCapability::SplitPane,
            RuntimeCapability::PaneZoom,
            RuntimeCapability::SplitResize,
            RuntimeCapability::WorktreeList,
            RuntimeCapability::WorktreeCreate,
            RuntimeCapability::WorktreeOpen,
        ]
    }

    fn channel_requirements(&self) -> &'static [ChannelKind] {
        &[ChannelKind::UnixSocket]
    }

    fn discover(
        &self,
        connect: &dyn TargetConnection,
        namespace: Option<&str>,
    ) -> crate::runtime::RuntimeResult<Vec<ExistingCandidate>> {
        if connect.transport_id() == "ssh" {
            let entries = crate::discovery::existing::discover_ssh_herdr(
                connect.target(),
                std::env::var("MUXTERM_SSH_CONFIG_PATH").ok().as_deref(),
                Duration::from_secs(2),
            );
            return Ok(entries
                .into_iter()
                .filter(|e| {
                    namespace.is_none_or(|ns| ns == e.herdr_session.as_deref().unwrap_or(""))
                })
                .map(|e| ExistingCandidate {
                    runtime_id: "herdr".into(),
                    transport_id: connect.transport_id().into(),
                    target: connect.target().into(),
                    namespace: e.herdr_session.clone(),
                    name: e.title,
                    extra: e.herdr_workspace_id.clone().unwrap_or_default(),
                    // W6 §11.1：typed 身份字段由 Core 转换。
                    session: e.herdr_session.clone(),
                    socket: e.herdr_socket.clone(),
                    workspace_id: e.herdr_workspace_id.clone(),
                    worktree_path: e.herdr_worktree_path.clone(),
                    branch: e.herdr_worktree_branch.clone().unwrap_or_default(),
                })
                .collect());
        }
        // 本地：HERDR_SOCKET_PATH / config_dir 注入由调用方负责；无注入也允许
        // 扫本机（W20 生产行为）。
        let entries = crate::discovery::existing::discover_local_herdr(None);
        Ok(entries
            .into_iter()
            .filter(|e| namespace.is_none_or(|ns| ns == e.herdr_session.as_deref().unwrap_or("")))
            .map(|e| ExistingCandidate {
                runtime_id: "herdr".into(),
                transport_id: "local".into(),
                target: String::new(),
                namespace: e.herdr_session.clone(),
                name: e.title,
                extra: e.herdr_workspace_id.clone().unwrap_or_default(),
                // W6 §11.1：typed 身份字段由 Core 转换。
                session: e.herdr_session.clone(),
                socket: e.herdr_socket.clone(),
                workspace_id: e.herdr_workspace_id.clone(),
                worktree_path: e.herdr_worktree_path.clone(),
                branch: e.herdr_worktree_branch.clone().unwrap_or_default(),
            })
            .collect())
    }

    fn namespaces(
        &self,
        connect: &dyn TargetConnection,
    ) -> crate::runtime::RuntimeResult<Vec<RuntimeNamespace>> {
        if connect.transport_id() == "ssh" {
            let sessions = crate::discovery::existing::ssh_herdr_sessions(
                connect.target(),
                std::env::var("MUXTERM_SSH_CONFIG_PATH").ok().as_deref(),
                Duration::from_secs(2),
            )
            .unwrap_or_default();
            return Ok(sessions
                .into_iter()
                .map(|(name, socket)| RuntimeNamespace {
                    name: if name.trim().is_empty() {
                        "default".into()
                    } else {
                        name
                    },
                    socket: (!socket.trim().is_empty()).then_some(socket),
                })
                .collect());
        }
        let config_dir = std::env::var("HERDR_CONFIG_DIR")
            .ok()
            .map(std::path::PathBuf::from);
        Ok(
            crate::discovery::existing::discover_local_herdr_namespaces(config_dir.as_deref())
                .into_iter()
                .map(|(name, socket)| RuntimeNamespace {
                    name,
                    socket: Some(socket),
                })
                .collect(),
        )
    }

    fn discover_scoped(
        &self,
        connect: &dyn TargetConnection,
        spec: &RuntimeSpec,
    ) -> RuntimeResult<Vec<ExistingCandidate>> {
        let Some(socket) = spec.socket.as_deref().filter(|_| !spec.session.is_empty()) else {
            return self.discover(
                connect,
                (!spec.session.is_empty()).then_some(spec.session.as_str()),
            );
        };
        // 显式身份必须查询它自己的服务，不能扫描默认目录后误判为缺失。
        let session = HerdrSession::with_connection(
            Connect::new(connect.transport_id(), connect.target()),
            &spec.session,
            socket,
        );
        Ok(session
            .workspace_list()
            .map_err(RuntimeError::message)?
            .into_iter()
            .map(|workspace| ExistingCandidate {
                runtime_id: "herdr".into(),
                transport_id: connect.transport_id().into(),
                target: connect.target().into(),
                namespace: Some(spec.session.clone()),
                name: workspace.label,
                extra: workspace.workspace_id.clone(),
                session: Some(spec.session.clone()),
                socket: Some(socket.into()),
                workspace_id: Some(workspace.workspace_id),
                worktree_path: None,
                branch: String::new(),
            })
            .collect())
    }

    fn prepare_create(
        &self,
        connect: &dyn TargetConnection,
        spec: &RuntimeSpec,
    ) -> RuntimeResult<Option<String>> {
        if connect.transport_id() != "ssh" {
            return Ok(None);
        }

        let ssh_config = std::env::var("MUXTERM_SSH_CONFIG_PATH").ok();
        let sessions = crate::discovery::existing::ssh_herdr_sessions(
            connect.target(),
            ssh_config.as_deref(),
            HERDR_DISCOVERY_TIMEOUT,
        );
        if spec.session.is_empty()
            && sessions
                .as_ref()
                .is_some_and(|sessions| !sessions.is_empty())
        {
            // A target with existing named sessions needs the normal namespace
            // choice flow; do not create a default server beside them.
            return Ok(None);
        }

        let session = if spec.session.is_empty() {
            "default"
        } else {
            spec.session.as_str()
        };
        let socket = ensure_ssh_herdr_session(connect, session, spec.socket.as_deref())?;
        Ok(Some(socket))
    }

    fn new_instance(
        &self,
        connect: Arc<dyn TargetConnection>,
        spec: &RuntimeSpec,
    ) -> crate::runtime::RuntimeResult<Box<dyn Runtime>> {
        let session_name = if spec.session.is_empty() {
            "default"
        } else {
            &spec.session
        };
        let socket = match spec.socket.clone() {
            Some(socket) => socket,
            None if connect.transport_id() == "local" => local_herdr_socket_for(session_name),
            None => return Err(anyhow!("SSH Herdr 缺远端 socket 路径").into()),
        };
        let session = HerdrSession::shared_with_connection(connect, session_name, socket);
        Ok(Box::new(HerdrRuntime::new(session, &spec.path)))
    }

    fn create_identity(
        &self,
        connection: &dyn TargetConnection,
        spec: &RuntimeSpec,
        label: Option<&str>,
    ) -> RuntimeResult<RuntimeSpec> {
        let is_ssh = connection.transport_id() == "ssh";
        // `~/project` 必须展开成目标机器上的绝对路径。原样送给 Herdr 时，
        // portable-pty 发现目录不存在，会把新 workspace 落到 home。
        let remote_home = if is_ssh {
            super::session::probe_target_home(connection)
        } else {
            None
        };
        let mut spec = spec.clone();
        if spec.session.is_empty() {
            return Err(RuntimeError::message(
                "Herdr session 未选择。请先选择一个正在运行的 named/default session",
            ));
        }
        let session_name = spec.session.as_str();
        let socket = if is_ssh {
            let socket =
                ensure_ssh_herdr_session(connection, session_name, spec.socket.as_deref())?;
            spec.socket = Some(socket.clone());
            socket
        } else {
            spec.socket
                .clone()
                .unwrap_or_else(|| local_herdr_socket_for(session_name))
        };
        let connection = Connect::new(connection.transport_id(), connection.target());
        let herdr = HerdrSession::with_connection(connection, session_name, &socket);
        // 本地 server 不需要等 SSH 转发就绪，失败就立即报错。
        let ping_attempts = if is_ssh { HERDR_PING_ATTEMPTS } else { 1 };
        if let Err(error) = retry_ping(ping_attempts, HERDR_PING_RETRY_DELAY, || herdr.ping()) {
            return Err(RuntimeError::message(format!(
                "Herdr session `{session_name}` 无法通过 socket `{socket}` 响应（{error:#}）；请检查远端 Herdr 启动状态和 SSH Unix socket 转发"
            )));
        }
        let cwd =
            super::runtime::herdr_launch_directory(&spec.path, is_ssh, remote_home.as_deref())
                .unwrap_or_default();
        let created = herdr
            .workspace_create(&cwd, label.unwrap_or(&spec.session))
            .map_err(RuntimeError::message)?;
        spec.path = created.workspace_id;
        Ok(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingSsh {
        commands: Mutex<Vec<ChannelRequest>>,
    }

    impl TargetConnection for RecordingSsh {
        fn transport_id(&self) -> &str {
            "ssh"
        }

        fn target(&self) -> &str {
            "test-target"
        }

        fn open_channel(
            &self,
            _request: ChannelRequest,
        ) -> crate::transport::TransportResult<Box<dyn crate::transport::ByteChannel>> {
            unreachable!()
        }

        fn exec_command(
            &self,
            request: ChannelRequest,
        ) -> crate::transport::TransportResult<crate::transport::CommandOutput> {
            let is_locale_probe =
                matches!(&request, ChannelRequest::Exec { argv, .. } if argv == &["locale", "-a"]);
            self.commands.lock().unwrap().push(request);
            Ok(crate::transport::CommandOutput {
                status: 0,
                stdout: if is_locale_probe {
                    b"C\nC.utf8\nPOSIX\n".to_vec()
                } else {
                    Vec::new()
                },
                stderr: Vec::new(),
            })
        }

        fn probe(&self) -> crate::transport::TransportResult<()> {
            Ok(())
        }
    }

    #[test]
    fn retry_ping_recovers_from_transient_forward_failures() {
        use std::cell::Cell;

        let calls = Cell::new(0usize);
        let result = retry_ping(3, Duration::ZERO, || {
            let attempt = calls.get() + 1;
            calls.set(attempt);
            if attempt < 3 {
                Err(anyhow!("forward not ready ({attempt})"))
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn retry_ping_returns_the_last_error_after_exhausting_attempts() {
        use std::cell::Cell;

        let calls = Cell::new(0usize);
        let result = retry_ping(2, Duration::ZERO, || {
            let attempt = calls.get() + 1;
            calls.set(attempt);
            Err(anyhow!("forward failed ({attempt})"))
        });
        let error = result.expect_err("所有尝试都失败时必须返回错误");
        assert_eq!(calls.get(), 2);
        assert!(
            error.to_string().contains("forward failed (2)"),
            "{error:#}"
        );
    }

    #[test]
    fn ssh_server_starts_with_an_installed_utf8_locale() {
        let connection = RecordingSsh::default();
        start_ssh_herdr_server(&connection, "muxterm-test-locale").unwrap();
        let commands = connection.commands.lock().unwrap();
        assert_eq!(commands.len(), 2);
        let ChannelRequest::Exec { env, argv, .. } = &commands[1] else {
            panic!("expected SSH command");
        };
        assert_eq!(argv.last().map(String::as_str), Some("muxterm-test-locale"));
        assert!(env.contains(&("LANG".into(), "C.utf8".into())));
        assert!(env.contains(&("LC_ALL".into(), "C.utf8".into())));
    }
}
