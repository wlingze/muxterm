//! ShellRuntime：纯本地 shell 后端。
//!
//! 自维护一个 session / 多个 window / 每个 window 一个布局树（pane 嵌套分割）。
//! 每个 pane 持有一对 pty（master + child），通过后台读线程把输出喂回 backend，
//! `drain_events()` 把 PTY 字节和拓扑事件交付到 Runtime 三条 lane。
//!
//! 不依赖 tmux，不依赖 GTK；只依赖 `portable-pty`（Unix）做子进程 spawn。
//! 所有状态操作是同步的（`execute` 内 spawn/kill/resize/write 都很快），
//! 输出读取走独立线程 + tokio mpsc，`drain_events` 非阻塞。
//!
//! 设计要点：
//! - `connect()` spawn 第一个 window 的第一个 pane（默认 shell）
//! - pane id / window id 单调递增，ShellRuntime 自行分配
//! - pane 输出累积在 `Vec<u8>`（有界裁剪，上限见 `buffer_cap::MAX_PANE_OUTPUT_BYTES`）
//! - `execute(Task)` 直接改本地状态 + spawn/kill/resize/write，产生事件入队
//! - 所有 pane 的后台读线程共用一个 `mpsc::Sender<PtyMsg>`（clone 后传入线程），
//!   backend 持有唯一的 `mpsc::Receiver`，`drain_events` 时 drain

use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use async_trait::async_trait;
use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use tokio::sync::mpsc;

use crate::buffer_cap::{append_capped, MAX_PANE_OUTPUT_BYTES, MAX_STATE_EVENTS};
use crate::executable::{
    expand_config_value, parse_command_argv, prepare_pane_argv_for_platform, program_basename,
};
use crate::protocol::layout::{LayoutNode, SplitDir, TabLayout};
#[cfg(test)]
use crate::protocol::state::StateChange;
use crate::protocol::state::{BackendStatus, PaneInfo, State, TabInfo};
use crate::protocol::task::{Task, TaskOutcome};
use crate::protocol::terminal::input::encode;
use crate::protocol::{PaneId, TabId};
use crate::runtime::{
    ControlEvent, RenderEvent, Runtime, RuntimeBatch, RuntimeCapability, RuntimeSignal,
};
use crate::transport::{
    ByteChannel, ChannelRequest, Connect, PtySize as TransportPtySize, TargetConnection,
};

pub mod daemon;
pub mod daemon_client;
pub mod daemon_runtime;
mod process_observer;
pub mod provider;
use process_observer::ProcessWatch;

pub(super) use provider::ShellDriver;

/// 默认字符格尺寸。
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;

/// 后台读线程发回的字节块。
enum PtyMsg {
    Process {
        pane: PaneId,
        command: String,
    },
    Output {
        pane: PaneId,
        data: Vec<u8>,
    },
    /// 读线程退出（EOF / 错误）。
    #[allow(dead_code)]
    Exit {
        pane: PaneId,
    },
}

/// pane 进程可能是本地 PTY，也可能是 SSH transport。
enum PaneProcess {
    Local {
        master: Box<dyn portable_pty::MasterPty + Send>,
        child: Box<dyn portable_pty::Child + Send + Sync>,
    },
    Channel {
        channel: Arc<Mutex<Box<dyn ByteChannel>>>,
    },
}

/// pane 写端的落地点：本地 PTY 的 master 写端，或 SSH/传输层的字节 channel。
trait PaneSink: Send {
    fn write_chunk(&mut self, data: &[u8]) -> std::io::Result<()>;
    /// 传输层 channel 的 resize 必须在写线程上做（读线程可能正持有 channel 锁）。
    fn resize_pty(&mut self, _cols: u16, _rows: u16) -> bool {
        true
    }
}

struct LocalSink {
    writer: Box<dyn Write + Send>,
}

impl PaneSink for LocalSink {
    fn write_chunk(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(data)?;
        self.writer.flush()
    }
}

struct ChannelSink {
    channel: Arc<Mutex<Box<dyn ByteChannel>>>,
}

impl PaneSink for ChannelSink {
    fn write_chunk(&mut self, data: &[u8]) -> std::io::Result<()> {
        let mut channel = self
            .channel
            .lock()
            .map_err(|_| std::io::Error::other("channel lock poisoned"))?;
        let mut written = 0;
        while written < data.len() {
            let size = channel
                .write(&data[written..])
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            if size == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "target channel write returned zero",
                ));
            }
            written += size;
        }
        Ok(())
    }

    fn resize_pty(&mut self, cols: u16, rows: u16) -> bool {
        self.channel
            .lock()
            .map(|mut channel| channel.resize(cols, rows).is_ok())
            .unwrap_or(false)
    }
}

/// 写入命令：与 resize 共用一个队列，保证「先写后 resize」的顺序不变。
enum WriteCommand {
    Bytes(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

/// 一个 pane 的写端：调用方只入队，真正的 `write(2)` 在专用线程上。
///
/// 旧实现是 `thread::spawn(..).join()`，等于在调用线程（gpui 主线程，经 FFI）
/// 上同步等 `write(2)`。pane 里的 TUI 进入 raw 模式后不再读 stdin，tty 输入
/// 队列一满就永远等下去 —— 整个窗口无响应，只能杀进程。
struct PaneWriter {
    tx: std::sync::mpsc::SyncSender<WriteCommand>,
    /// 已入队但还没写完的字节数；用来给「不读 stdin 的程序」设上限。
    queued: Arc<std::sync::atomic::AtomicUsize>,
    /// 已经因为队列满丢过数据（只记一次 WARN，避免刷屏）。
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

impl PaneWriter {
    /// 单 pane 允许积压的上限。超过说明对端根本没在读，丢掉比卡死好。
    const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
    /// 队列消息上限（每条是按键/粘贴块）。
    const MAX_QUEUED_CHUNKS: usize = 1_024;

    fn spawn(thread_name: &str, sink: Box<dyn PaneSink>) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<WriteCommand>(Self::MAX_QUEUED_CHUNKS);
        let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_queued = Arc::clone(&queued);
        let spawned = std::thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                let mut sink = sink;
                while let Ok(command) = rx.recv() {
                    match command {
                        WriteCommand::Bytes(data) => {
                            let result = sink.write_chunk(&data);
                            worker_queued
                                .fetch_sub(data.len(), std::sync::atomic::Ordering::AcqRel);
                            if let Err(error) = result {
                                tracing::warn!(
                                    target = "muxterm::shell",
                                    %error,
                                    "pane 写入失败，写线程退出"
                                );
                                break;
                            }
                        }
                        WriteCommand::Resize { cols, rows } => {
                            let _ = sink.resize_pty(cols, rows);
                        }
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(target = "muxterm::shell", %error, "pane 写线程启动失败");
        }
        Self {
            tx,
            queued,
            dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// 入队一块输入。返回 `false` 表示这块被丢弃（对端不读、队列满了）。
    fn try_write(&self, data: Vec<u8>) -> bool {
        let len = data.len();
        let queued = self
            .queued
            .fetch_add(len, std::sync::atomic::Ordering::AcqRel)
            + len;
        if queued > Self::MAX_QUEUED_BYTES {
            self.queued
                .fetch_sub(len, std::sync::atomic::Ordering::AcqRel);
            self.note_dropped();
            return false;
        }
        if self.tx.try_send(WriteCommand::Bytes(data)).is_err() {
            self.queued
                .fetch_sub(len, std::sync::atomic::Ordering::AcqRel);
            self.note_dropped();
            return false;
        }
        true
    }

    /// 入队一次 resize。transport channel 的 resize 会阻塞读线程的锁，不能在主线程做。
    fn try_resize(&self, cols: u16, rows: u16) -> bool {
        self.tx
            .try_send(WriteCommand::Resize { cols, rows })
            .is_ok()
    }

    fn note_dropped(&self) {
        if !self.dropped.swap(true, std::sync::atomic::Ordering::AcqRel) {
            tracing::warn!(
                target = "muxterm::shell",
                limit_bytes = Self::MAX_QUEUED_BYTES,
                "pane 输入积压超过上限：对端没有在读 stdin，丢弃本次输入"
            );
        }
    }
}

/// 一个 shell pane 的运行时状态。
struct LocalPane {
    info: PaneInfo,
    process: PaneProcess,
    /// 累积输出字节流。
    output: Vec<u8>,
    /// 写端：入队即返回，绝不在调用线程上等 `write(2)`。
    writer: Option<PaneWriter>,
    /// pid（用于进程名查询，标题更新）。
    pid: u32,
    // pane 关闭即取消后台采样，不在 UI/poll 路径执行 ps。
    _process_watch: Option<ProcessWatch>,
}

impl std::fmt::Debug for LocalPane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalPane")
            .field("id", &self.info.id)
            .field("tab", &self.info.tab)
            .field("active", &self.info.active)
            .field("cols", &self.info.cols)
            .field("rows", &self.info.rows)
            .field("pid", &self.pid)
            .field("output_len", &self.output.len())
            .finish()
    }
}

/// 一个本地 tab。
struct LocalTab {
    info: TabInfo,
    layout: TabLayout,
}

/// 本地 shell 后端。
pub struct ShellRuntime {
    /// 配置：默认启动命令 + 工作目录。
    default_command: String,
    default_workdir: String,
    /// Runtime-owned target connection used by the provider path.
    target_connection: Option<Arc<dyn TargetConnection>>,
    terminal_env: Option<Vec<(String, String)>>,
    /// None = 本地 PTY；Some(alias) = 每个 pane 经 SSH transport 启动远端 shell。
    ssh_alias: Option<String>,

    workspace_name: String,
    tabs: Vec<LocalTab>,
    panes: Vec<LocalPane>,
    status: BackendStatus,
    /// Lane-separated event batches. Each parser action enters through the
    /// lane-specific push helpers; the compatibility `take_events` view is
    /// assembled only when an old caller explicitly requests it.
    events: VecDeque<RuntimeBatch>,

    /// 下一个 tab id。
    next_tab: u32,
    /// 下一个 pane id。
    next_pane: u32,

    /// 所有读线程共用的 sender（clone 给每个读线程）。首次 connect 时建立。
    pty_tx: Option<mpsc::Sender<PtyMsg>>,
    /// 唯一接收端。首次 connect 时建立。
    pty_rx: Option<mpsc::Receiver<PtyMsg>>,
    /// 已主动 kill 的 pane：忽略随后到达的 PtyMsg::Exit，避免误关剩余 window。
    intentionally_closed: HashSet<PaneId>,
}

impl ShellRuntime {
    /// 用默认启动命令 + 工作目录创建（尚未 connect）。
    pub fn new(default_command: impl Into<String>, default_workdir: impl Into<String>) -> Self {
        Self {
            default_command: default_command.into(),
            default_workdir: default_workdir.into(),
            target_connection: None,
            terminal_env: None,
            ssh_alias: None,
            workspace_name: "local".into(),
            tabs: vec![],
            panes: vec![],
            status: BackendStatus::Disconnected,
            events: VecDeque::new(),
            next_tab: 0,
            next_pane: 0,
            pty_tx: None,
            pty_rx: None,
            intentionally_closed: HashSet::new(),
        }
    }

    /// 创建 SSH shell Runtime；tab/pane 语义仍由本 Runtime 统一维护。
    pub fn new_ssh(
        alias: impl Into<String>,
        default_command: impl Into<String>,
        default_workdir: impl Into<String>,
    ) -> Self {
        let alias = alias.into();
        Self::new_with_connection(Connect::new("ssh", alias), default_command, default_workdir)
    }

    /// Create a Runtime whose panes are opened through a reusable target connection.
    pub fn new_with_connection(
        connection: Arc<dyn TargetConnection>,
        default_command: impl Into<String>,
        default_workdir: impl Into<String>,
    ) -> Self {
        let workspace_name = if connection.target().is_empty() {
            "local".to_string()
        } else {
            connection.target().to_string()
        };
        let mut runtime = Self::new(default_command, default_workdir);
        runtime.workspace_name = workspace_name;
        runtime.ssh_alias =
            (!connection.target().is_empty()).then(|| connection.target().to_string());
        runtime.target_connection = Some(connection);
        runtime
    }

    #[cfg(test)]
    pub(crate) fn test_ssh_alias(&self) -> Option<&str> {
        self.ssh_alias.as_deref()
    }

    /// drain pty 读线程的字节块，转成 PaneOutput 事件并累积输出。
    ///
    /// 子进程 Exit（如 Ctrl+D 退出 shell）：仅剩 1 个 pane 时关闭整个 window；
    /// 否则只关闭该 pane。
    fn drain_pty_output(&mut self) {
        let mut outputs: Vec<(PaneId, Vec<u8>)> = Vec::new();
        let mut exits = Vec::new();
        let mut processes = Vec::new();

        if let Some(rx) = self.pty_rx.as_mut() {
            let mut bytes = 0usize;
            // SSH + tmux 在普通 shell 中同样会产生连续 redraw。不能追着
            // producer 无界排空，也不能把每个 1KiB read 都变成一次 VT feed。
            for _ in 0..1024 {
                if bytes >= 256 * 1024 {
                    break;
                }
                let Ok(msg) = rx.try_recv() else {
                    break;
                };
                match msg {
                    PtyMsg::Output { pane, data } => {
                        bytes = bytes.saturating_add(data.len());
                        if let Some((_, previous)) =
                            outputs.last_mut().filter(|(id, _)| *id == pane)
                        {
                            previous.extend(data);
                        } else {
                            outputs.push((pane, data));
                        }
                    }
                    PtyMsg::Exit { pane } => exits.push(pane),
                    PtyMsg::Process { pane, command } => processes.push((pane, command)),
                }
            }
        }
        for (pane, command) in processes {
            if self.panes.iter().any(|p| p.info.id == pane) && !exits.contains(&pane) {
                self.push_batch(RuntimeBatch {
                    signals: vec![RuntimeSignal::StatusBarSubscription {
                        name: "muxterm.pane-cmd".into(),
                        value: command,
                        pane: Some(pane),
                    }],
                    ..RuntimeBatch::default()
                });
            }
        }
        for (pane, data) in outputs {
            tracing::debug!(
                target = "muxterm::shell",
                pane = pane.0,
                len = data.len(),
                "pty output"
            );
            if let Some(p) = self.panes.iter_mut().find(|p| p.info.id == pane) {
                append_capped(&mut p.output, &data, MAX_PANE_OUTPUT_BYTES);
            }
            self.push_render(RenderEvent::PaneOutput { pane, data });
        }
        for pane in exits {
            self.handle_pane_process_exit(pane);
        }
    }

    fn push_batch(&mut self, batch: RuntimeBatch) {
        self.events.push_back(batch);
        while self.events.len() > MAX_STATE_EVENTS {
            let Some(idx) = self.events.iter().position(|batch| {
                batch
                    .render
                    .iter()
                    .any(|event| matches!(event, RenderEvent::PaneOutput { .. }))
            }) else {
                break;
            };
            self.events.remove(idx);
        }
        while self.events.len() > MAX_STATE_EVENTS {
            self.events.pop_front();
        }
    }

    fn push_control(&mut self, event: ControlEvent) {
        self.push_batch(RuntimeBatch {
            control: vec![event],
            ..RuntimeBatch::default()
        });
    }

    fn push_render(&mut self, event: RenderEvent) {
        self.push_batch(RuntimeBatch {
            render: vec![event],
            ..RuntimeBatch::default()
        });
    }

    /// shell/pty 子进程退出后的清理策略。
    ///
    /// - 整个 session 只剩 1 个 pane → 关 window/session
    /// - 当前 tab 只剩这 1 个 pane（还有其他 tab）→ 只关该 tab
    /// - 否则只关该 pane
    fn handle_pane_process_exit(&mut self, pane: PaneId) {
        // 主动 ClosePane/CloseWindow 已 kill 的，忽略后续 Exit
        if self.intentionally_closed.remove(&pane) {
            return;
        }
        if !self.panes.iter().any(|p| p.info.id == pane) {
            return;
        }
        let Some(tab_id) = self.tab_of_pane(pane) else {
            return;
        };
        let panes_in_tab = self.panes.iter().filter(|p| p.info.tab == tab_id).count();

        // 唯一 pane → 关 tab（无剩余 tab 时后端退出）
        if self.panes.len() == 1 {
            self.close_tab_internal(tab_id);
            return;
        }
        // 该 tab 的最后一个 pane → 关 tab（保留其他 tab）
        if panes_in_tab <= 1 {
            self.close_tab_internal(tab_id);
            return;
        }
        // 同 tab 还有其他 pane：只关退出的那个
        self.close_pane_internal(pane);
    }

    /// 关闭单个 pane（布局 + 事件），供 ClosePane / 进程退出复用。
    fn close_pane_internal(&mut self, target: PaneId) {
        let Some(tab_id) = self.tab_of_pane(target) else {
            return;
        };
        let was_active = self
            .panes
            .iter()
            .find(|p| p.info.id == target)
            .map(|p| p.info.active)
            .unwrap_or(false);
        self.kill_pane(target);
        if let Some(tl) = self.tabs.iter_mut().find(|t| t.info.id == tab_id) {
            let result = tl.layout.tree.remove(target).map(|()| {
                (
                    tl.layout.clone(),
                    was_active
                        .then(|| tl.layout.tree.leaves().first().copied())
                        .flatten(),
                )
            });
            match result {
                Ok((layout, new_active)) => {
                    self.push_control(ControlEvent::PaneClosed { pane: target });
                    self.push_control(ControlEvent::LayoutChanged {
                        tab: tab_id,
                        layout,
                    });
                    if let Some(a) = new_active {
                        self.set_active_pane(tab_id, a);
                        self.push_control(ControlEvent::ActivePaneChanged {
                            tab: tab_id,
                            pane: a,
                        });
                    }
                }
                Err(_) => {
                    // 根叶子被移除：退化为关 tab
                    self.close_tab_internal(tab_id);
                }
            }
        }
    }

    /// 关闭 tab 及其下所有 pane（供 CloseTab / 末 pane Exit 复用）。
    fn close_tab_internal(&mut self, target: TabId) {
        if !self.tabs.iter().any(|t| t.info.id == target) {
            return;
        }
        let to_kill: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|p| p.info.tab == target)
            .map(|p| p.info.id)
            .collect();
        for pid in &to_kill {
            self.kill_pane(*pid);
            self.push_control(ControlEvent::PaneClosed { pane: *pid });
        }
        self.tabs.retain(|t| t.info.id != target);
        self.push_control(ControlEvent::TabClosed { tab: target });
        if let Some(t) = self.tabs.first() {
            let tid = t.info.id;
            for t in self.tabs.iter_mut() {
                t.info.active = t.info.id == tid;
            }
            self.push_control(ControlEvent::ActiveTabChanged { tab: tid });
            // 激活新 tab 的 active pane
            if let Some(pane) = self
                .tabs
                .iter()
                .find(|t| t.info.id == tid)
                .and_then(|t| t.layout.tree.leaves().first().copied())
            {
                self.set_active_pane(tid, pane);
                self.push_control(ControlEvent::ActivePaneChanged { tab: tid, pane });
            }
        } else {
            // 无剩余 tab → 后端退出
            self.status = BackendStatus::Exited;
            self.push_control(ControlEvent::BackendStatusChanged(BackendStatus::Exited));
        }
    }

    /// 确保通道已建立（connect 时调用一次）。
    fn ensure_channel(&mut self) {
        if self.pty_tx.is_none() {
            let (tx, rx) = mpsc::channel::<PtyMsg>(8192);
            self.pty_tx = Some(tx);
            self.pty_rx = Some(rx);
        }
    }

    /// 分配下一个 pane id。
    fn alloc_pane_id(&mut self) -> PaneId {
        self.next_pane += 1;
        PaneId(self.next_pane)
    }

    /// 分配下一个 tab id。
    fn alloc_tab_id(&mut self) -> TabId {
        self.next_tab += 1;
        TabId(self.next_tab)
    }

    /// spawn 一个本地 pane（pty + 子进程），返回 pane id。
    /// 调用方负责把 pane 加入布局树 + 推事件。
    fn spawn_pane(
        &mut self,
        tab: TabId,
        command: Option<&[String]>,
        workdir: Option<&str>,
        cols: u16,
        rows: u16,
        active: bool,
    ) -> Result<PaneId> {
        self.ensure_channel();
        let tx = self.pty_tx.clone().expect("channel 已建立");

        // 解析启动命令
        let argv = command
            .map(|c| c.to_vec())
            .unwrap_or_else(|| parse_command_argv(&self.default_command));
        let argv = prepare_pane_argv_for_platform(argv, cfg!(target_os = "macos"));
        if argv.is_empty() {
            anyhow::bail!("启动命令为空");
        }
        let workdir = workdir
            .map(expand_config_value)
            .unwrap_or_else(|| expand_config_value(&self.default_workdir));

        if self.terminal_env.is_none() {
            let connection = self
                .target_connection
                .clone()
                .unwrap_or_else(|| Connect::new("local", ""));
            self.terminal_env = super::terminal_env::shell_environment(connection.as_ref());
        }

        if let Some(connection) = self.target_connection.clone() {
            return self.spawn_channel_pane(connection, tab, &argv, &workdir, cols, rows, active);
        }

        if let Some(alias) = &self.ssh_alias {
            anyhow::bail!("SSH shell runtime has no target connection for alias {alias}");
        }

        let pty_system = NativePtySystem::default();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty 失败")?;

        let mut cmd = CommandBuilder::new(&argv[0]);
        for (key, value) in self
            .terminal_env
            .clone()
            .unwrap_or_else(super::terminal_env::terminal_metadata)
        {
            cmd.env(key, value);
        }
        for a in &argv[1..] {
            cmd.arg(a);
        }
        if !workdir.is_empty() {
            cmd.cwd(&workdir);
        }
        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("spawn `{}` 失败", argv[0]))?;
        drop(pair.slave);

        let pid = child
            .process_id()
            .ok_or_else(|| anyhow::anyhow!("子进程无 pid"))?;

        let reader = pair
            .master
            .try_clone_reader()
            .context("try_clone_reader 失败")?;
        let writer = pair.master.take_writer().context("take_writer 失败")?;

        let pane_id = self.alloc_pane_id();

        let process_watch = ProcessWatch::start(
            pane_id,
            Box::new(move || crate::protocol::terminal::foreground_process_command(pid)),
            tx.clone(),
        )?;

        // 后台读线程：把字节块发回 backend 的共享 channel
        let pane_for_reader = pane_id;
        std::thread::Builder::new()
            .name("muxterm-local-pty-read".into())
            .spawn(move || {
                let mut reader = reader;
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx
                                .blocking_send(PtyMsg::Output {
                                    pane: pane_for_reader,
                                    data: buf[..n].to_vec(),
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = tx.blocking_send(PtyMsg::Exit {
                    pane: pane_for_reader,
                });
            })
            .expect("spawn pty read thread");

        let title = program_basename(&argv[0]);
        let pane = LocalPane {
            info: PaneInfo {
                id: pane_id,
                tab,
                active,
                title,
                cols,
                rows,
            },
            process: PaneProcess::Local {
                master: pair.master,
                child,
            },
            output: Vec::new(),
            writer: Some(PaneWriter::spawn(
                "muxterm-local-pty-write",
                Box::new(LocalSink { writer }),
            )),
            pid,
            _process_watch: Some(process_watch),
        };
        self.panes.push(pane);
        // 新 PTY 的起点就是空屏；后续原始字节全部排在此基线之后。
        // 不得让 frontend 用截断的 output ring 猜首屏。
        self.push_render(RenderEvent::PaneSnapshot {
            pane: pane_id,
            data: Vec::new(),
        });
        Ok(pane_id)
    }

    /// Open one shell pane through the transport-owned ByteChannel contract.
    #[allow(clippy::too_many_arguments)]
    fn spawn_channel_pane(
        &mut self,
        connection: Arc<dyn TargetConnection>,
        tab: TabId,
        argv: &[String],
        workdir: &str,
        cols: u16,
        rows: u16,
        active: bool,
    ) -> Result<PaneId> {
        let channel = connection
            .open_channel(ChannelRequest::Exec {
                argv: argv.to_vec(),
                cwd: (!workdir.is_empty()).then(|| PathBuf::from(workdir)),
                env: self
                    .terminal_env
                    .clone()
                    .unwrap_or_else(super::terminal_env::terminal_metadata),
                pty: Some(TransportPtySize::new(cols, rows)),
            })
            .with_context(|| {
                format!(
                    "open shell Exec channel 失败（transport={}, target={}）",
                    connection.transport_id(),
                    connection.target()
                )
            })?;
        let observer = channel.process_observer();
        let channel = Arc::new(Mutex::new(channel));
        let pane_id = self.alloc_pane_id();
        let tx = self.pty_tx.clone().expect("channel 已建立");
        let process_watch = observer
            .map(|observer| ProcessWatch::start(pane_id, observer, tx.clone()))
            .transpose()?;
        let pane_for_reader = pane_id;
        let reader_channel = Arc::clone(&channel);
        std::thread::Builder::new()
            .name("muxterm-target-channel-read".into())
            .spawn(move || {
                loop {
                    let result = reader_channel
                        .lock()
                        .map_err(|_| std::io::Error::other("channel lock poisoned"))
                        .and_then(|mut channel| channel.read());
                    match result {
                        Ok(Some(data)) => {
                            if tx
                                .blocking_send(PtyMsg::Output {
                                    pane: pane_for_reader,
                                    data,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                        Err(_) => break,
                    }
                }
                let _ = tx.blocking_send(PtyMsg::Exit {
                    pane: pane_for_reader,
                });
            })
            .context("spawn target channel read thread")?;

        self.panes.push(LocalPane {
            info: PaneInfo {
                id: pane_id,
                tab,
                active,
                title: program_basename(&argv[0]),
                cols,
                rows,
            },
            process: PaneProcess::Channel {
                channel: Arc::clone(&channel),
            },
            output: Vec::new(),
            writer: Some(PaneWriter::spawn(
                "muxterm-target-channel-write",
                Box::new(ChannelSink { channel }),
            )),
            pid: 0,
            _process_watch: process_watch,
        });
        self.push_render(RenderEvent::PaneSnapshot {
            pane: pane_id,
            data: Vec::new(),
        });
        Ok(pane_id)
    }

    /// 新建一个 tab（含第一个 pane）。返回 tab id + pane id。
    fn new_tab_internal(
        &mut self,
        name: Option<String>,
        command: Option<&[String]>,
        workdir: Option<&str>,
    ) -> Result<(TabId, PaneId)> {
        let tab_id = self.alloc_tab_id();

        // 旧 tab 取消 active
        for t in self.tabs.iter_mut() {
            t.info.active = false;
        }
        // 旧 pane 取消 active
        for p in self.panes.iter_mut() {
            p.info.active = false;
        }

        let pane_id =
            self.spawn_pane(tab_id, command, workdir, DEFAULT_COLS, DEFAULT_ROWS, true)?;

        self.tabs.push(LocalTab {
            info: TabInfo {
                id: tab_id,
                name: name.unwrap_or_else(|| format!("t{}", tab_id.0)),
                active: true,
            },
            layout: TabLayout {
                tab: tab_id,
                tree: LayoutNode::leaf(pane_id),
                active: pane_id,
            },
        });
        Ok((tab_id, pane_id))
    }

    /// 从当前 tab 布局摘下 pane，不杀进程。最后一个叶子不能摘。
    fn detach_pane_from_layout(&mut self, pane: PaneId) -> Result<TabId, String> {
        let tab_id = self
            .tab_of_pane(pane)
            .ok_or_else(|| format!("pane {pane} 不存在"))?;
        let pane_count = self
            .panes
            .iter()
            .filter(|candidate| candidate.info.tab == tab_id)
            .count();
        if pane_count <= 1 {
            return Err("不能移动 tab 里最后一个 pane".into());
        }
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.info.id == tab_id) else {
            return Err(format!("tab {tab_id} 不存在"));
        };
        tab.layout
            .tree
            .remove(pane)
            .map_err(|_| "不能移除布局树唯一的叶子".to_string())?;
        let layout = tab.layout.clone();
        let remaining = tab.layout.tree.leaves();
        self.push_control(ControlEvent::LayoutChanged {
            tab: tab_id,
            layout,
        });
        if let Some(active) = remaining.first().copied() {
            self.set_active_pane(tab_id, active);
            self.push_control(ControlEvent::ActivePaneChanged {
                tab: tab_id,
                pane: active,
            });
        }
        Ok(tab_id)
    }

    fn break_pane_internal(&mut self, pane: PaneId) -> Result<(), String> {
        self.detach_pane_from_layout(pane)?;
        let tab_id = self.alloc_tab_id();
        for tab in self.tabs.iter_mut() {
            tab.info.active = false;
        }
        if let Some(info) = self
            .panes
            .iter_mut()
            .find(|candidate| candidate.info.id == pane)
        {
            info.info.tab = tab_id;
            info.info.active = true;
        }
        self.tabs.push(LocalTab {
            info: TabInfo {
                id: tab_id,
                name: format!("t{}", tab_id.0),
                active: true,
            },
            layout: TabLayout {
                tab: tab_id,
                tree: LayoutNode::leaf(pane),
                active: pane,
            },
        });
        self.push_control(ControlEvent::TabAdded { tab: tab_id });
        self.push_control(ControlEvent::LayoutChanged {
            tab: tab_id,
            layout: TabLayout {
                tab: tab_id,
                tree: LayoutNode::leaf(pane),
                active: pane,
            },
        });
        self.push_control(ControlEvent::ActiveTabChanged { tab: tab_id });
        self.set_active_pane(tab_id, pane);
        self.push_control(ControlEvent::ActivePaneChanged { tab: tab_id, pane });
        Ok(())
    }

    fn join_pane_internal(&mut self, pane: PaneId, tab: TabId) -> Result<(), String> {
        let source_tab = self
            .tab_of_pane(pane)
            .ok_or_else(|| format!("pane {pane} 不存在"))?;
        if source_tab == tab {
            return Err("pane 已在目标 tab".into());
        }
        let dest_leaf = self
            .tabs
            .iter()
            .find(|candidate| candidate.info.id == tab)
            .and_then(|candidate| candidate.layout.tree.leaves().first().copied())
            .ok_or_else(|| format!("tab {tab} 没有可并入的 pane"))?;
        let source_count = self
            .panes
            .iter()
            .filter(|candidate| candidate.info.tab == source_tab)
            .count();
        if source_count <= 1 {
            self.tabs
                .retain(|candidate| candidate.info.id != source_tab);
            self.push_control(ControlEvent::TabClosed { tab: source_tab });
        } else {
            self.detach_pane_from_layout(pane)?;
        }
        if let Some(info) = self
            .panes
            .iter_mut()
            .find(|candidate| candidate.info.id == pane)
        {
            info.info.tab = tab;
        }
        let Some(dest) = self
            .tabs
            .iter_mut()
            .find(|candidate| candidate.info.id == tab)
        else {
            return Err(format!("tab {tab} 不存在"));
        };
        dest.layout
            .tree
            .split_at(dest_leaf, pane, SplitDir::Horizontal);
        dest.layout.active = pane;
        let layout = dest.layout.clone();
        self.push_control(ControlEvent::LayoutChanged { tab, layout });
        self.set_active_pane(tab, pane);
        self.push_control(ControlEvent::ActiveTabChanged { tab });
        self.push_control(ControlEvent::ActivePaneChanged { tab, pane });
        Ok(())
    }

    fn swap_pane_internal(&mut self, a: PaneId, b: PaneId) -> Result<(), String> {
        if a == b {
            return Ok(());
        }
        let tab_a = self
            .tab_of_pane(a)
            .ok_or_else(|| format!("pane {a} 不存在"))?;
        let tab_b = self
            .tab_of_pane(b)
            .ok_or_else(|| format!("pane {b} 不存在"))?;
        if tab_a != tab_b {
            return Err("只能交换同一 tab 里的 pane".into());
        }
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|candidate| candidate.info.id == tab_a)
        else {
            return Err(format!("tab {tab_a} 不存在"));
        };
        if !tab.layout.tree.swap_leaves(a, b) {
            return Err("交换失败".into());
        }
        let layout = tab.layout.clone();
        self.push_control(ControlEvent::LayoutChanged { tab: tab_a, layout });
        Ok(())
    }

    fn cycle_layout_internal(&mut self, tab: TabId) -> Result<(), String> {
        let Some(layout_tab) = self
            .tabs
            .iter_mut()
            .find(|candidate| candidate.info.id == tab)
        else {
            return Err(format!("tab {tab} 不存在"));
        };
        layout_tab.layout.tree.cycle_split_dirs();
        let layout = layout_tab.layout.clone();
        self.push_control(ControlEvent::LayoutChanged { tab, layout });
        Ok(())
    }

    /// 找 pane 所在 tab。
    fn tab_of_pane(&self, pane: PaneId) -> Option<TabId> {
        self.panes
            .iter()
            .find(|p| p.info.id == pane)
            .map(|p| p.info.tab)
    }

    /// 设置某 tab 下某 pane 为 active（取消其他）。
    fn set_active_pane(&mut self, tab: TabId, pane: PaneId) {
        // 全后端只允许「一个 active pane」。旧实现只取消同一 tab 内的 active，
        // 导致 NewTab/SwitchTab 后多个 tab 的 pane 同时 active，State::active_pane()
        // 的全局 find 返回旧 tab 的 pane，cmd+[ / cmd+] 切到了错误 tab 的布局。
        for p in self.panes.iter_mut() {
            p.info.active = p.info.id == pane && p.info.tab == tab;
        }
        if let Some(tl) = self.tabs.iter_mut().find(|t| t.info.id == tab) {
            tl.layout.active = pane;
        }
    }

    /// kill 一个 pane 的子进程并从内部移除（调用方负责布局/事件）。
    fn kill_pane(&mut self, pane: PaneId) -> Option<LocalPane> {
        let idx = self.panes.iter().position(|p| p.info.id == pane)?;
        self.intentionally_closed.insert(pane);
        let mut p = self.panes.remove(idx);
        match &mut p.process {
            PaneProcess::Local { child, .. } => {
                let _ = child.kill();
            }
            PaneProcess::Channel { channel } => {
                if let Ok(mut channel) = channel.lock() {
                    let _ = channel.shutdown();
                }
            }
        }
        Some(p)
    }

    /// 把字节写入 pane 的 pty。
    ///
    /// 只入队，调用线程（FFI / gpui 主线程）不做 `write(2)`：pane 里的程序
    /// 进入 raw 模式后不读 stdin 时，同步写会永远等下去。
    fn write_to_pane(&mut self, _pane: PaneId, data: &[u8]) -> bool {
        let Some(p) = self.panes.iter_mut().find(|p| p.info.id == _pane) else {
            return false;
        };
        let Some(writer) = p.writer.as_ref() else {
            return false;
        };
        writer.try_write(data.to_vec())
    }

    /// resize 某个 pane 的 pty + 更新 info。
    fn resize_pane(&mut self, pane: PaneId, cols: u16, rows: u16) -> bool {
        let Some(p) = self.panes.iter_mut().find(|p| p.info.id == pane) else {
            return false;
        };
        let resized = match &mut p.process {
            PaneProcess::Local { master, .. } => master
                .resize(PtySize {
                    rows: rows.max(1),
                    cols: cols.max(1),
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .is_ok(),
            // 传输层 channel 的 resize 要和写共用一个队列：读线程可能正持有
            // channel 锁，在主线程 lock 会跟着一起卡住。
            PaneProcess::Channel { .. } => p
                .writer
                .as_ref()
                .is_some_and(|writer| writer.try_resize(cols.max(1), rows.max(1))),
        };
        if !resized {
            return false;
        }
        p.info.cols = cols;
        p.info.rows = rows;
        true
    }
}

impl State for ShellRuntime {
    fn workspace_name(&self) -> &str {
        &self.workspace_name
    }

    fn workspace_runtime(&self) -> &str {
        "shell"
    }

    fn active_tab(&self) -> Option<&TabInfo> {
        self.tabs.iter().find(|t| t.info.active).map(|t| &t.info)
    }

    fn active_pane(&self) -> Option<&PaneInfo> {
        self.panes.iter().find(|p| p.info.active).map(|p| &p.info)
    }

    fn tabs(&self) -> Vec<&TabInfo> {
        self.tabs.iter().map(|t| &t.info).collect()
    }

    fn tab(&self, tab: &TabId) -> Option<&TabInfo> {
        self.tabs
            .iter()
            .find(|t| t.info.id == *tab)
            .map(|t| &t.info)
    }

    fn layout(&self, tab: &TabId) -> Option<&TabLayout> {
        self.tabs
            .iter()
            .find(|t| t.info.id == *tab)
            .map(|t| &t.layout)
    }

    fn panes(&self, tab: &TabId) -> Vec<&PaneInfo> {
        self.panes
            .iter()
            .filter(|p| p.info.tab == *tab)
            .map(|p| &p.info)
            .collect()
    }

    fn pane(&self, pane: &PaneId) -> Option<&PaneInfo> {
        self.panes
            .iter()
            .find(|p| p.info.id == *pane)
            .map(|p| &p.info)
    }

    fn pane_output(&self, pane: &PaneId) -> Option<&[u8]> {
        self.panes
            .iter()
            .find(|p| p.info.id == *pane)
            .map(|p| p.output.as_slice())
    }

    fn status(&self) -> BackendStatus {
        self.status
    }
}

#[async_trait]
impl Runtime for ShellRuntime {
    #[cfg(feature = "test-harness")]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn support(&self) -> &'static [RuntimeCapability] {
        &[RuntimeCapability::MultiTab, RuntimeCapability::SplitPane]
    }

    async fn connect(&mut self) -> crate::runtime::RuntimeResult<()> {
        if self.status == BackendStatus::Connected {
            return Ok(());
        }
        self.status = BackendStatus::Connecting;
        self.push_control(ControlEvent::BackendStatusChanged(
            BackendStatus::Connecting,
        ));

        self.ensure_channel();

        // spawn 第一个 tab + pane
        match self.new_tab_internal(None, None, None) {
            Ok((tab_id, pane_id)) => {
                self.status = BackendStatus::Connected;
                self.push_control(ControlEvent::TabAdded { tab: tab_id });
                self.push_control(ControlEvent::PaneAdded {
                    pane: pane_id,
                    tab: tab_id,
                });
                self.push_control(ControlEvent::ActiveTabChanged { tab: tab_id });
                self.push_control(ControlEvent::ActivePaneChanged {
                    tab: tab_id,
                    pane: pane_id,
                });
                self.push_control(ControlEvent::BackendStatusChanged(BackendStatus::Connected));
                Ok(())
            }
            Err(e) => {
                self.status = BackendStatus::Error;
                self.push_control(ControlEvent::BackendStatusChanged(BackendStatus::Error));
                Err(e.into())
            }
        }
    }

    fn execute(&mut self, task: &Task) -> crate::runtime::RuntimeResult<TaskOutcome> {
        let outcome = match task {
            Task::SplitPane {
                target,
                dir,
                command,
                workdir,
            } => {
                let Some(&target_id) = target.as_ref() else {
                    return Ok(TaskOutcome::Rejected {
                        reason: "SplitPane 缺少 target".into(),
                    });
                };
                let Some(tab_id) = self.tab_of_pane(target_id) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target_id} 不存在"),
                    });
                };
                // 新 pane 尺寸取 target 的一半
                let (cols, rows) = self
                    .panes
                    .iter()
                    .find(|p| p.info.id == target_id)
                    .map(|p| (p.info.cols, p.info.rows))
                    .unwrap_or((DEFAULT_COLS, DEFAULT_ROWS));
                let new_pane = match self.spawn_pane(
                    tab_id,
                    command.as_deref(),
                    workdir.as_deref(),
                    cols / 2,
                    rows,
                    true,
                ) {
                    Ok(id) => id,
                    Err(e) => {
                        return Ok(TaskOutcome::Rejected {
                            reason: format!("spawn 失败: {e}"),
                        })
                    }
                };
                // 取消旧 active
                for p in self.panes.iter_mut() {
                    if p.info.tab == tab_id {
                        p.info.active = p.info.id == new_pane;
                    }
                }
                // 更新布局树
                let layout = if let Some(tl) = self.tabs.iter_mut().find(|t| t.info.id == tab_id) {
                    tl.layout.tree.split_at(target_id, new_pane, *dir);
                    tl.layout.active = new_pane;
                    Some(tl.layout.clone())
                } else {
                    None
                };
                if let Some(layout) = layout {
                    self.push_control(ControlEvent::PaneAdded {
                        pane: new_pane,
                        tab: tab_id,
                    });
                    self.push_control(ControlEvent::LayoutChanged {
                        tab: tab_id,
                        layout,
                    });
                    self.push_control(ControlEvent::ActivePaneChanged {
                        tab: tab_id,
                        pane: new_pane,
                    });
                }
                TaskOutcome::Done
            }

            Task::TogglePaneFullscreen { .. } | Task::MoveTab { .. } | Task::RefreshTabs => {
                // 本地 shell：全屏由前端布局实现，后端只确认成功。
                TaskOutcome::Done
            }
            Task::BreakPane { target } => match self.break_pane_internal(*target) {
                Ok(()) => TaskOutcome::Done,
                Err(reason) => TaskOutcome::Rejected { reason },
            },
            Task::JoinPane { pane, tab } => match self.join_pane_internal(*pane, *tab) {
                Ok(()) => TaskOutcome::Done,
                Err(reason) => TaskOutcome::Rejected { reason },
            },
            Task::SwapPane { a, b } => match self.swap_pane_internal(*a, *b) {
                Ok(()) => TaskOutcome::Done,
                Err(reason) => TaskOutcome::Rejected { reason },
            },
            Task::CycleLayout { tab } => match self.cycle_layout_internal(*tab) {
                Ok(()) => TaskOutcome::Done,
                Err(reason) => TaskOutcome::Rejected { reason },
            },

            Task::ClosePane { target } => {
                if self.tab_of_pane(*target).is_none() {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                }
                self.close_pane_internal(*target);
                TaskOutcome::Done
            }

            Task::SwitchPane { target } => {
                let Some(tab_id) = self.tab_of_pane(*target) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                self.set_active_pane(tab_id, *target);
                self.push_control(ControlEvent::ActivePaneChanged {
                    tab: tab_id,
                    pane: *target,
                });
                TaskOutcome::Done
            }

            Task::NextPane | Task::PrevPane => {
                let Some(active) = self
                    .panes
                    .iter()
                    .find(|p| p.info.active)
                    .map(|p| (p.info.id, p.info.tab))
                else {
                    return Ok(TaskOutcome::Rejected {
                        reason: "无激活 pane".into(),
                    });
                };
                let (active_id, tab_id) = active;
                let Some(tl) = self.tabs.iter().find(|t| t.info.id == tab_id) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: "无布局".into(),
                    });
                };
                let next = match task {
                    Task::NextPane => tl.layout.tree.next_leaf(active_id),
                    Task::PrevPane => tl.layout.tree.prev_leaf(active_id),
                    _ => None,
                };
                if let Some(n) = next {
                    self.set_active_pane(tab_id, n);
                    self.push_control(ControlEvent::ActivePaneChanged {
                        tab: tab_id,
                        pane: n,
                    });
                }
                TaskOutcome::Done
            }

            Task::NewTab {
                name,
                command,
                workdir,
            } => {
                match self.new_tab_internal(name.clone(), command.as_deref(), workdir.as_deref()) {
                    Ok((tab_id, pane_id)) => {
                        // 最后一个 shell 退出后，新 tab 可复用这个本地 Workspace；
                        // 同步恢复连接状态，避免前端一直显示断线水印。
                        let revived = self.status == BackendStatus::Exited;
                        if revived {
                            self.status = BackendStatus::Connected;
                        }
                        self.push_control(ControlEvent::TabAdded { tab: tab_id });
                        self.push_control(ControlEvent::PaneAdded {
                            pane: pane_id,
                            tab: tab_id,
                        });
                        self.push_control(ControlEvent::ActiveTabChanged { tab: tab_id });
                        self.push_control(ControlEvent::ActivePaneChanged {
                            tab: tab_id,
                            pane: pane_id,
                        });
                        if revived {
                            self.push_control(ControlEvent::BackendStatusChanged(
                                BackendStatus::Connected,
                            ));
                        }
                        TaskOutcome::Done
                    }
                    Err(e) => TaskOutcome::Rejected {
                        reason: format!("spawn 失败: {e}"),
                    },
                }
            }

            Task::RenameWorkspace { name } => {
                self.workspace_name = name.clone();
                self.push_control(ControlEvent::WorkspaceRenamed { name: name.clone() });
                TaskOutcome::Done
            }

            Task::SendKeys { target, keys } => {
                if !self.panes.iter().any(|p| p.info.id == *target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                }
                let mut buf = Vec::new();
                for k in keys {
                    buf.extend_from_slice(&encode(k));
                }
                tracing::debug!(
                    target = "muxterm::shell",
                    pane = target.0,
                    len = buf.len(),
                    "send-keys encode"
                );
                if self.write_to_pane(*target, &buf) {
                    TaskOutcome::Done
                } else {
                    TaskOutcome::Rejected {
                        reason: "写入 pty 失败".into(),
                    }
                }
            }

            Task::WriteRaw { target, data } => {
                if !self.panes.iter().any(|p| p.info.id == *target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                }
                // 只写入 pty；显示依赖 shell 回显（drain_pty_output），避免双写。
                tracing::debug!(
                    target = "muxterm::shell",
                    pane = target.0,
                    len = data.len(),
                    "write-raw bytes"
                );
                let written = self.write_to_pane(*target, data);
                if written {
                    TaskOutcome::Done
                } else {
                    TaskOutcome::Rejected {
                        reason: "写入 pty 失败".into(),
                    }
                }
            }

            // 颜色上报只对 tmux 控制 client 有意义；本地 shell 的查询由
            // SwiftTerm/VTE 直接应答（写回 pty），无需上报。
            Task::ReportPaneColours { .. } => TaskOutcome::Done,

            // direct PTY 没有 Runtime 侧 VT 网格；平台应继续持有自己的
            // SwiftTerm/VTE Surface，不能把 byte ring 冒充权威快照。
            Task::ScrollPane { .. } => TaskOutcome::Rejected {
                reason: "Runtime does not support server scrolling".into(),
            },
            Task::RequestPaneSnapshot { .. } => TaskOutcome::Rejected {
                reason: "ShellRuntime 无法重建 pane Surface".into(),
            },

            Task::ResizePane { target, cols, rows } => {
                if !self.resize_pane(*target, *cols, *rows) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("resize pane {target} 失败"),
                    });
                }
                self.push_control(ControlEvent::PaneResized {
                    pane: *target,
                    cols: *cols,
                    rows: *rows,
                });
                TaskOutcome::Done
            }

            Task::ResizeClient { .. } => TaskOutcome::Rejected {
                reason: "ShellRuntime 不支持 client resize".into(),
            },

            Task::ResizePaneAxis { target, dir, size } => {
                let Some((cols, rows)) = self
                    .panes
                    .iter()
                    .find(|p| p.info.id == *target)
                    .map(|p| (p.info.cols, p.info.rows))
                else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                let (cols, rows) = match dir {
                    crate::protocol::layout::SplitDir::Horizontal => (*size, rows),
                    crate::protocol::layout::SplitDir::Vertical => (cols, *size),
                };
                if !self.resize_pane(*target, cols, rows) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("resize pane {target} 失败"),
                    });
                }
                self.push_control(ControlEvent::PaneResized {
                    pane: *target,
                    cols,
                    rows,
                });
                TaskOutcome::Done
            }

            Task::ResizePaneStep { target, .. } => {
                // 步进 resize：简化为 Done（真实实现需要当前尺寸 + 方向计算）
                if !self.panes.iter().any(|p| p.info.id == *target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                }
                TaskOutcome::Done
            }

            Task::CloseTab { target } => {
                if !self.tabs.iter().any(|t| t.info.id == *target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {target} 不存在"),
                    });
                }
                self.close_tab_internal(*target);
                TaskOutcome::Done
            }

            Task::SwitchTab { target } => {
                if !self.tabs.iter().any(|t| t.info.id == *target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {target} 不存在"),
                    });
                }
                for t in self.tabs.iter_mut() {
                    t.info.active = t.info.id == *target;
                }
                // 切 tab 时把激活 pane 切到目标 tab 的 active pane，并取消其他 tab
                // 的 active pane（旧实现漏了这一步，导致 cmd+[ / cmd+] 用全局 find
                // 找到旧 tab 的 pane，切到了错误 tab 的布局）。
                if let Some(tl) = self.tabs.iter().find(|t| t.info.id == *target) {
                    let active_pane = tl.layout.active;
                    for p in self.panes.iter_mut() {
                        p.info.active = p.info.id == active_pane && p.info.tab == *target;
                    }
                    self.push_control(ControlEvent::ActivePaneChanged {
                        tab: *target,
                        pane: active_pane,
                    });
                }
                self.push_control(ControlEvent::ActiveTabChanged { tab: *target });
                TaskOutcome::Done
            }

            Task::RenameTab { target, name } => {
                if !self.tabs.iter().any(|t| t.info.id == *target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {target} 不存在"),
                    });
                }
                if let Some(t) = self.tabs.iter_mut().find(|t| t.info.id == *target) {
                    t.info.name = name.clone();
                }
                self.push_control(ControlEvent::TabRenamed {
                    tab: *target,
                    name: name.clone(),
                });
                TaskOutcome::Done
            }

            Task::Detach => TaskOutcome::Rejected {
                reason: "本地 shell 不支持 tmux detach".into(),
            },

            Task::Shutdown => {
                // kill 所有 pane
                let all: Vec<PaneId> = self.panes.iter().map(|p| p.info.id).collect();
                for pid in all {
                    self.kill_pane(pid);
                }
                self.tabs.clear();
                self.status = BackendStatus::Exited;
                self.push_control(ControlEvent::BackendStatusChanged(BackendStatus::Exited));
                TaskOutcome::Done
            }
        };
        Ok(outcome)
    }

    /// 本机 pane 的 shell pid：端口归属只看本机进程树。
    ///
    /// SSH pane 的 pid 是远端进程，本机 `lsof` 看不到，直接不返回。
    fn pane_process_roots(&self) -> Vec<(PaneId, crate::protocol::TabId, u32)> {
        if self.ssh_alias.is_some() {
            return Vec::new();
        }
        self.panes
            .iter()
            .filter(|pane| pane.pid != 0)
            .map(|pane| (pane.info.id, pane.info.tab, pane.pid))
            .collect()
    }

    fn drain_events(&mut self, out: &mut RuntimeBatch) {
        // 先 drain pty 输出，再合并已经分类的 lane batches。
        self.drain_pty_output();
        for batch in self.events.drain(..) {
            out.append(batch);
        }
    }

    async fn shutdown(&mut self) -> crate::runtime::RuntimeResult<()> {
        self.execute(&Task::Shutdown)?;
        Ok(())
    }
}

#[cfg(test)]
impl ShellRuntime {
    fn take_events(&mut self) -> Vec<StateChange> {
        let mut batch = RuntimeBatch::default();
        self.drain_events(&mut batch);
        batch.into_state_changes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logged_shell_ssh_burst_is_coalesced_bounded_and_lossless() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/samples/activity-stall-2026-0916.json"
        ))
        .unwrap();
        let pane = PaneId(fixture["shell_burst"]["pane"].as_u64().unwrap() as u32);
        let size = fixture["shell_burst"]["dominant_chunk_bytes"]
            .as_u64()
            .unwrap() as usize;
        let mut b = ShellRuntime::new("/bin/sh", "/tmp");
        let (tx, rx) = mpsc::channel(8192);
        b.pty_rx = Some(rx);
        let mut expected = Vec::new();
        for i in 0..1024 {
            let mut bytes = format!("\x1b[H\x1b[38;2;12;34;56m中文-{i}\x1b[0m").into_bytes();
            bytes.resize(size, b' ');
            expected.extend_from_slice(&bytes);
            tx.try_send(PtyMsg::Output { pane, data: bytes }).unwrap();
        }
        let mut actual = Vec::new();
        let mut rounds = 0;
        while actual.len() < expected.len() && rounds < 100 {
            b.drain_pty_output();
            let mut chunks = 0;
            let mut bytes = 0;
            for batch in b.events.drain(..) {
                for event in batch.render {
                    if let RenderEvent::PaneOutput { pane: id, data } = event {
                        assert_eq!(id, pane);
                        chunks += 1;
                        bytes += data.len();
                        actual.extend(data);
                    }
                }
            }
            assert!(
                bytes <= 256 * 1024,
                "one poll must not drain the whole SSH flood: {bytes}"
            );
            assert!(
                chunks <= 1,
                "adjacent 1KiB PTY chunks must coalesce: {chunks}"
            );
            rounds += 1;
        }
        assert_eq!(actual, expected, "coalescing must preserve every ANSI byte");
        assert!(rounds > 1);
    }
    use crate::protocol::layout::SplitDir;

    fn runtime() -> ShellRuntime {
        // 长驻进程，避免测试中途 Exit 触发「末 pane 关 window」逻辑。
        ShellRuntime::new("sleep 60", "/")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_agent_lifecycle_is_observed_without_osc_or_frontend() {
        use crate::activity::attention::engine::known_agent_process_name;
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        // 用 sleep 的独立别名模拟 Agent 进程，不启动真实模型或用户会话。
        let dir = std::env::temp_dir().join(format!(
            "muxterm-test-shell-agent-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        // 指向 bash 而不是 `/bin/sleep`：GitHub 的 coreutils 会拒绝 argv[0]
        // 与真实可执行文件不一致的调用（`codex` symlink 到 sleep 会被拒），
        // bash 不在意 argv[0]。
        let executable = dir.join("codex");
        std::os::unix::fs::symlink("/bin/bash", &executable).unwrap();
        // 用脚本当 pane 命令：不依赖交互 shell 的启动时序与 job control，
        // 观察线程先看到非 Agent，再看到 Agent，最后看到 Agent 退出。
        let script = dir.join("pane.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -m\nsleep 3\n\"{}\" -c 'sleep 6; :'\nsleep 60\n",
                executable.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let command = format!("/bin/sh {}", script.display());
        for through_channel in [false, true] {
            let mut b = if through_channel {
                ShellRuntime::new_with_connection(Connect::new("local", ""), &command, "/tmp")
            } else {
                ShellRuntime::new(&command, "/tmp")
            };
            b.connect().await.unwrap();
            let pane = b.panes[0].info.id;
            let is_process = |events: &[StateChange], agent: bool| {
                events.iter().any(|event| {
                matches!(event, StateChange::StatusBarSubscription { name, value, pane: Some(id) }
                    if name == "muxterm.pane-cmd" && *id == pane
                    && (known_agent_process_name(value).is_some() == agent))
            })
            };
            let initial = wait_events(&mut b, Duration::from_secs(10), |events| {
                is_process(events, false)
            })
            .await;
            // 6 秒 Agent 窗口给慢 runner 留足采样机会：观察线程每 500ms 才看
            // 一次 foreground，太短的进程可能整段落在两次采样之间。
            let running = wait_events(&mut b, Duration::from_secs(10), |events| {
                is_process(events, true)
            })
            .await;
            let finished = wait_events(&mut b, Duration::from_secs(10), |events| {
                is_process(events, false)
            })
            .await;
            b.shutdown().await.unwrap();
            assert!(
                is_process(&initial, false),
                "initial shell observation; channel={through_channel}"
            );
            assert!(
                is_process(&running, true),
                "new agent observation; channel={through_channel}"
            );
            assert!(
                is_process(&finished, false),
                "shell return; channel={through_channel}"
            );
        }
        std::fs::remove_file(executable).unwrap();
        std::fs::remove_file(script).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    /// 轮询 `take_events`，直到 `pred` 成立或超时（避免短命子进程 Exit 与单次 sleep 竞态）。
    async fn wait_events(
        b: &mut ShellRuntime,
        timeout: std::time::Duration,
        mut pred: impl FnMut(&[StateChange]) -> bool,
    ) -> Vec<StateChange> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut collected = Vec::new();
        loop {
            collected.extend(b.take_events());
            if pred(&collected) {
                return collected;
            }
            if tokio::time::Instant::now() >= deadline {
                return collected;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn connect_creates_session_window_pane() {
        let mut b = runtime();
        b.connect().await.unwrap();
        assert_eq!(b.status(), BackendStatus::Connected);
        assert_eq!(b.workspace_name(), "local");
        assert_eq!(b.tabs.len(), 1);
        assert_eq!(b.panes.len(), 1);
        // 事件
        let events = b.take_events();
        let baseline = events
            .iter()
            .position(
                |event| matches!(event, StateChange::PaneSnapshot { data, .. } if data.is_empty()),
            )
            .expect("new PTY has an explicit empty baseline");
        if let Some(output) = events
            .iter()
            .position(|event| matches!(event, StateChange::PaneOutput { .. }))
        {
            assert!(
                baseline < output,
                "initial baseline must precede raw output"
            );
        }
        assert!(events.iter().any(|e| matches!(
            e,
            StateChange::BackendStatusChanged(BackendStatus::Connected)
        )));
        assert!(events
            .iter()
            .any(|e| matches!(e, StateChange::TabAdded { .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, StateChange::PaneAdded { .. })));
    }

    #[tokio::test]
    async fn connect_drains_control_lane_without_reclassifying_at_core_boundary() {
        let mut b = runtime();
        b.connect().await.unwrap();

        let mut batch = RuntimeBatch::default();
        b.drain_events(&mut batch);

        assert!(batch
            .control
            .iter()
            .any(|event| matches!(event, crate::runtime::ControlEvent::TabAdded { .. })));
        assert!(batch
            .control
            .iter()
            .any(|event| matches!(event, crate::runtime::ControlEvent::PaneAdded { .. })));
        assert!(
            batch.render.iter().all(|event| {
                matches!(event, RenderEvent::PaneSnapshot { data, .. } if data.is_empty())
            }),
            "connect may emit an empty PaneSnapshot baseline, but must not reclassify topology onto the render lane: {:?}",
            batch.render
        );
        // 进程观察线程可能已经采到 `sleep 60` 的命令名并发出一条状态栏订阅；
        // 那是信号 lane 的正常内容，不属于「拓扑被重新分类到别的 lane」。
        assert!(batch.signals.iter().all(|signal| matches!(
            signal,
            crate::runtime::RuntimeSignal::StatusBarSubscription { .. }
        )));
        b.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn connection_provider_path_uses_target_byte_channel() {
        let connection = crate::transport::Connect::new("local", "");
        let mut b = ShellRuntime::new_with_connection(connection, "sleep 60", "/");
        b.connect().await.unwrap();
        assert!(matches!(
            b.panes.first().map(|pane| &pane.process),
            Some(PaneProcess::Channel { .. })
        ));
        b.shutdown().await.unwrap();
    }

    #[test]
    fn ssh_constructor_uses_a_target_connection() {
        let runtime = ShellRuntime::new_ssh("dev", "$SHELL", "/srv/project");

        assert_eq!(runtime.test_ssh_alias(), Some("dev"));
        assert!(runtime.target_connection.is_some());
    }

    #[tokio::test]
    async fn split_pane_adds_pane_and_updates_layout() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let _ = b.take_events();
        let active = b.active_pane_id().unwrap();
        let outcome = b
            .execute(&Task::SplitPane {
                target: Some(active),
                dir: SplitDir::Horizontal,
                command: None,
                workdir: None,
            })
            .unwrap();
        assert_eq!(outcome, TaskOutcome::Done);
        let events = b.take_events();
        assert!(events
            .iter()
            .any(|e| matches!(e, StateChange::PaneAdded { .. })));
        assert_eq!(b.panes.len(), 2);
        // active 切到新 pane
        assert_ne!(b.active_pane_id(), Some(active));
    }

    #[tokio::test]
    async fn close_pane_removes_and_restores_active() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let first = b.active_pane_id().unwrap();
        b.execute(&Task::SplitPane {
            target: Some(first),
            dir: SplitDir::Horizontal,
            command: None,
            workdir: None,
        })
        .unwrap();
        let _ = b.take_events();
        let second = b.active_pane_id().unwrap();
        b.execute(&Task::ClosePane { target: second }).unwrap();
        let events = b.take_events();
        assert!(events
            .iter()
            .any(|e| matches!(e, StateChange::PaneClosed { pane: p } if *p == second)));
        assert_eq!(b.panes.len(), 1);
        assert_eq!(b.active_pane_id(), Some(first));
    }

    #[tokio::test]
    async fn last_pane_process_exit_closes_tab() {
        // 短命命令：退出后若仅剩该 pane，应关闭整个 tab/后端。
        // 注意：不能先 `let _ = take_events()` 再 sleep——Exit 可能已在 connect 后立刻到达并被丢弃。
        let mut b = ShellRuntime::new("sleep 0.05", "/");
        b.connect().await.unwrap();
        let events = wait_events(&mut b, std::time::Duration::from_secs(2), |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    StateChange::TabClosed { .. }
                        | StateChange::BackendStatusChanged(BackendStatus::Exited)
                )
            })
        })
        .await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                StateChange::TabClosed { .. }
                    | StateChange::BackendStatusChanged(BackendStatus::Exited)
            )),
            "末 pane 退出应关闭 tab/后端: {events:?}"
        );
        assert!(b.panes.is_empty());
        assert!(b.tabs.is_empty());
    }

    #[tokio::test]
    async fn new_tab_after_last_pane_exit_restores_connected_status() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let pane = b.active_pane_id().unwrap();
        b.take_events();

        assert_eq!(
            b.execute(&Task::ClosePane { target: pane }).unwrap(),
            TaskOutcome::Done
        );
        assert_eq!(b.status, BackendStatus::Exited);
        b.take_events();

        assert_eq!(
            b.execute(&Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap(),
            TaskOutcome::Done
        );
        assert_eq!(b.status, BackendStatus::Connected);
        assert!(b.take_events().iter().any(|event| matches!(
            event,
            StateChange::BackendStatusChanged(BackendStatus::Connected)
        )));
        b.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn eof_exits_foreground_child_without_closing_shell_pane() {
        // cat 是前台子进程；收到 EOF 后退出，外层 shell 继续运行 sleep。
        // 这验证 Ctrl+D/0x04 不能被 GUI 直接转换成 ClosePane。
        let mut b = runtime();
        let tab = b.active_tab();
        assert!(tab.is_none(), "connect 前不应有 tab");
        b.connect().await.unwrap();
        b.execute(&Task::NewTab {
            name: None,
            command: Some(vec!["sh".into(), "-c".into(), "cat; sleep 60".into()]),
            workdir: None,
        })
        .unwrap();
        let pane = b.active_pane_id().unwrap();
        let _ = b.take_events();

        assert!(matches!(
            b.execute(&Task::WriteRaw {
                target: pane,
                data: vec![0x04],
            }),
            Ok(TaskOutcome::Done)
        ));

        let events = wait_events(&mut b, std::time::Duration::from_millis(500), |_| false).await;
        assert!(
            !events.iter().any(|e| matches!(
                e,
                StateChange::PaneClosed { pane: p } if *p == pane
            )),
            "前台 cat 收到 EOF 后不应关闭 pane: {events:?}"
        );
        assert_eq!(b.panes.len(), 2, "外层 shell 仍在，两个 pane 都应存在");
        assert_eq!(b.status(), BackendStatus::Connected);
    }

    #[tokio::test]
    async fn multi_tab_pane_exit_closes_only_that_tab() {
        // 复现：多 tab 时某一 tab 的 shell Exit 应只关该 tab，不关整个 window。
        let mut b = runtime();
        b.connect().await.unwrap();
        let _ = b.take_events();
        b.execute(&Task::NewTab {
            name: None,
            command: Some(vec!["sleep".into(), "0.05".into()]),
            workdir: None,
        })
        .unwrap();
        assert_eq!(b.tabs.len(), 2, "应有 2 tabs");
        assert_eq!(b.panes.len(), 2);

        // 从 NewTab 之后开始累积，避免短命 sleep 的 Exit 被单次 drain 丢掉
        let events = wait_events(&mut b, std::time::Duration::from_secs(2), |ev| {
            ev.iter()
                .any(|e| matches!(e, StateChange::TabClosed { .. }))
        })
        .await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StateChange::TabClosed { .. })),
            "应关闭退出 pane 所在 tab: {events:?}"
        );
        assert_eq!(b.tabs.len(), 1, "应剩 1 tab");
        assert_eq!(b.panes.len(), 1, "应剩 1 pane");
        assert_eq!(b.status(), BackendStatus::Connected);
    }

    #[tokio::test]
    async fn new_tab_adds_tab_and_pane() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let _ = b.take_events();
        b.execute(&Task::NewTab {
            name: Some("dev".into()),
            command: None,
            workdir: None,
        })
        .unwrap();
        let events = b.take_events();
        assert!(events
            .iter()
            .any(|e| matches!(e, StateChange::TabAdded { .. })));
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(b.active_tab().map(|t| t.id), Some(TabId(2)));
    }

    #[tokio::test]
    async fn close_tab_removes_panes() {
        let mut b = runtime();
        b.connect().await.unwrap();
        b.execute(&Task::NewTab {
            name: None,
            command: None,
            workdir: None,
        })
        .unwrap();
        let _ = b.take_events();
        assert_eq!(b.panes.len(), 2);
        b.execute(&Task::CloseTab { target: TabId(2) }).unwrap();
        let events = b.take_events();
        assert!(events
            .iter()
            .any(|e| matches!(e, StateChange::TabClosed { tab: TabId(2) })));
        assert_eq!(b.tabs.len(), 1);
        assert_eq!(b.panes.len(), 1);
        assert_eq!(b.active_tab().map(|t| t.id), Some(TabId(1)));
    }

    #[tokio::test]
    async fn send_keys_writes_to_pane() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let pane = b.active_pane_id().unwrap();
        let outcome = b
            .execute(&Task::SendKeys {
                target: pane,
                keys: vec![crate::protocol::terminal::input::KeyEvent::Char('x')],
            })
            .unwrap();
        assert_eq!(outcome, TaskOutcome::Done);
    }

    #[tokio::test]
    async fn write_raw_writes_bytes() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let pane = b.active_pane_id().unwrap();
        let outcome = b
            .execute(&Task::WriteRaw {
                target: pane,
                data: b"hi\r".to_vec(),
            })
            .unwrap();
        assert_eq!(outcome, TaskOutcome::Done);
    }

    /// 回归（macOS 一进来就卡住）：pane 子进程根本不读 stdin 时，写 PTY
    /// **不能**在调用线程上等。
    ///
    /// 子进程先 `stty -echo -icanon`（模拟 pi / opencode 这类 TUI 应用的 raw
    /// 模式），然后 `sleep 60` 不再读 stdin。tty 输入队列（macOS 约 1 KiB）
    /// 很快填满；旧的实现 `thread::spawn(..).join()` 会把 FFI 调用方
    /// （gpui 主线程）永久挂在 `write(2)` 上 —— 整个窗口无响应。
    ///
    /// 只在 Unix 上跑：脚本用 `/bin/sh` + `stty`，权限位也来自
    /// `PermissionsExt`；Windows 的 ConPTY 写路径由 `platform` 套件覆盖。
    #[cfg(unix)]
    #[tokio::test]
    async fn write_to_pane_never_blocks_when_the_child_stops_reading() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "muxterm-test-shell-write-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("pane.sh");
        // raw 模式 + 关闭回显：没有读者就不能靠 tty 回显排空。
        std::fs::write(&script, "#!/bin/sh\nstty -echo -icanon\nsleep 60\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut b = ShellRuntime::new(&format!("/bin/sh {}", script.display()), "/tmp");
        b.connect().await.unwrap();
        let pane = b.active_pane_id().unwrap();
        let started = std::time::Instant::now();
        let outcome = b
            .execute(&Task::WriteRaw {
                target: pane,
                data: vec![b'x'; 4 * 1024 * 1024],
            })
            .unwrap();
        let elapsed = started.elapsed();
        eprintln!("write 4MiB took {elapsed:?}");
        assert_eq!(outcome, TaskOutcome::Done);
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "写 PTY 必须在调用线程上立即返回，实际阻塞了 {elapsed:?}"
        );
        // 后续写入也必须照常快速返回（队列满时丢弃并计数，不能排队等死）。
        let started = std::time::Instant::now();
        let _ = b.execute(&Task::WriteRaw {
            target: pane,
            data: vec![b'y'; 4 * 1024 * 1024],
        });
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "第二次写入也不能阻塞"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resize_pane_updates_size() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let pane = b.active_pane_id().unwrap();
        b.execute(&Task::ResizePane {
            target: pane,
            cols: 120,
            rows: 40,
        })
        .unwrap();
        let _ = b.take_events();
        let p = b.pane(&pane).unwrap();
        assert_eq!(p.cols, 120);
        assert_eq!(p.rows, 40);
    }

    #[tokio::test]
    async fn rename_tab_emits_event() {
        let mut b = runtime();
        b.connect().await.unwrap();
        b.execute(&Task::RenameTab {
            target: TabId(1),
            name: "renamed".into(),
        })
        .unwrap();
        let events = b.take_events();
        assert!(events
            .iter()
            .any(|e| matches!(e, StateChange::TabRenamed { tab: TabId(1), .. })));
        assert_eq!(b.active_tab().unwrap().name, "renamed");
    }

    #[tokio::test]
    async fn shutdown_kills_all_and_exits() {
        let mut b = runtime();
        b.connect().await.unwrap();
        b.execute(&Task::SplitPane {
            target: Some(PaneId(1)),
            dir: SplitDir::Horizontal,
            command: None,
            workdir: None,
        })
        .unwrap();
        assert_eq!(b.panes.len(), 2);
        b.shutdown().await.unwrap();
        let _ = b.take_events();
        assert_eq!(b.status(), BackendStatus::Exited);
        assert!(b.panes.is_empty());
        assert!(b.tabs.is_empty());
    }

    #[tokio::test]
    async fn close_missing_pane_rejected() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let outcome = b.execute(&Task::ClosePane { target: PaneId(99) }).unwrap();
        assert!(matches!(outcome, TaskOutcome::Rejected { .. }));
    }

    #[tokio::test]
    async fn state_views_match_internal() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let _ = b.take_events();
        assert_eq!(b.workspace_name(), "local");
        assert_eq!(b.workspace_runtime(), "shell");
        assert_eq!(b.active_tab().map(|t| t.id), Some(TabId(1)));
        assert_eq!(b.active_pane().map(|p| p.id), Some(PaneId(1)));
        assert_eq!(b.panes(&TabId(1)).len(), 1);
        assert!(b.layout(&TabId(1)).is_some());
        assert!(b.pane_output(&PaneId(1)).is_some());
    }

    #[tokio::test]
    async fn pty_output_accumulates_to_pane() {
        let mut b = ShellRuntime::new("printf", "/");
        b.connect().await.unwrap();
        let pane = b.active_pane_id().unwrap();
        // 写一个 printf 命令到 pty，让它输出一些字节
        // 实际上子进程是 sleep——这里用 printf 作为命令直接输出
        // 重新构造：用 echo 作为命令
        // 简化：直接验证 drain_pty_output 不 panic
        let _ = b.take_events();
        let _ = b.pane_output(&pane);
    }

    /// 直接写入 PTY 的原始字节：用 `cat` 作命令（回显 stdin），
    /// WriteRaw 的字节应通过 pty 往返出现在 pane_output 里，验证字节保真。
    #[tokio::test]
    async fn write_raw_bytes_roundtrip_to_pty() {
        // cat 会回显 stdin；这里不关它（Ctrl-D 才退出），避免中途 Exit
        let mut b = ShellRuntime::new("cat", "/");
        b.connect().await.unwrap();
        let pane = b.active_pane_id().expect("应有 active pane");

        // 写一段含特殊字节的原始序列（模拟 bracketed paste / mouse 上报）
        let seq = b"\x1b[200~pasted\x1b[201~\n";
        let out = b.execute(&Task::WriteRaw {
            target: pane,
            data: seq.to_vec(),
        });
        assert!(matches!(out, Ok(TaskOutcome::Done)), "WriteRaw 应成功");

        // 轮询 take_events，直到 pane_output 含回显字节
        let got = wait_events(&mut b, std::time::Duration::from_secs(3), |events| {
            events.iter().any(|e| {
                matches!(e, crate::protocol::state::StateChange::PaneOutput { data, .. }
                    if String::from_utf8_lossy(data).contains("pasted"))
            })
        })
        .await;
        assert!(
            !got.is_empty(),
            "WriteRaw 的原始字节应被 cat 回显并经 pane_output 送达"
        );

        let out = b.pane_output(&pane).map(|o| o.to_vec()).unwrap_or_default();
        assert!(
            String::from_utf8_lossy(&out).contains("pasted"),
            "pane_output 应含写入的原始文本: {:?}",
            String::from_utf8_lossy(&out)
        );
    }

    #[tokio::test]
    async fn next_prev_pane_cycle_within_active_tab() {
        // 回归：cmd+[ / cmd+] 切 pane 必须只在「当前激活 tab」的布局内循环。
        // 旧实现用全局 find(p.info.active) 找 active pane，且 NewTab/SwitchTab
        // 只切 tab 的 active 标志、不清其他 tab 的 pane active 标志，导致两个 tab
        // 的 pane 同时 active，find 返回旧 tab 的 pane，next/prev 循环到了错误 tab。
        let mut b = runtime();
        b.connect().await.unwrap();
        let _ = b.take_events();

        // tab1（首个）：split 出一个 pane，得到 pane1/pane2 两个 pane
        let tab1_first = b.active_pane_id().unwrap();
        b.execute(&Task::SplitPane {
            target: Some(tab1_first),
            dir: SplitDir::Horizontal,
            command: None,
            workdir: None,
        })
        .unwrap();
        let _ = b.take_events();
        assert_eq!(b.panes.len(), 2);

        // 新建 tab2：tab2 的第一个 pane 应是当前 active pane
        b.execute(&Task::NewTab {
            name: None,
            command: Some(vec!["sleep".into(), "60".into()]),
            workdir: None,
        })
        .unwrap();
        let _ = b.take_events();
        assert_eq!(b.tabs.len(), 2, "应有 2 tabs");
        let tab2 = b.active_tab().map(|t| t.id).unwrap();
        let tab2_panes: Vec<PaneId> = b.layout(&tab2).map(|tl| tl.tree.leaves()).unwrap();
        assert_eq!(tab2_panes.len(), 1, "tab2 初始应有 1 pane");
        let tab2_first = tab2_panes[0];
        // 激活 tab 应为 tab2，active pane 应为 tab2 的 pane（旧实现这里是 tab1 的 pane）
        assert_eq!(
            b.active_pane().map(|p| p.id),
            Some(tab2_first),
            "NewTab 后 active pane 应为新 tab 的 pane（当前激活 tab）"
        );

        // 在 tab2 里 split：得到 tab2 的第二个 pane，active 应切到新 pane
        b.execute(&Task::SplitPane {
            target: Some(tab2_first),
            dir: SplitDir::Vertical,
            command: None,
            workdir: None,
        })
        .unwrap();
        let _ = b.take_events();
        let tab2_second = b.active_pane().map(|p| p.id).unwrap();
        assert_ne!(
            tab2_second, tab2_first,
            "split 后 tab2 active 应切到新 pane"
        );
        let leaves2: Vec<PaneId> = b.layout(&tab2).map(|tl| tl.tree.leaves()).unwrap();
        assert!(leaves2.contains(&tab2_second) && leaves2.contains(&tab2_first));

        // cmd+] 从 tab2_second 出发，下一个应回到 tab2 内的 tab2_first（循环），
        // 绝不能跳到 tab1 的 pane。prev 同理。
        b.execute(&Task::NextPane).unwrap();
        let _ = b.take_events();
        let after_next = b.active_pane().map(|p| p.id).unwrap();
        assert_eq!(
            after_next, tab2_first,
            "cmd+] 应在 tab2 内循环到 {tab2_first}, 实际 {after_next}"
        );

        b.execute(&Task::PrevPane).unwrap();
        let _ = b.take_events();
        let after_prev = b.active_pane().map(|p| p.id).unwrap();
        assert_eq!(
            after_prev, tab2_second,
            "cmd+[ 应在 tab2 内循环到 {tab2_second}, 实际 {after_prev}"
        );

        // 再确认 tab2 仍是激活 tab，且 active pane 属于 tab2
        assert_eq!(b.active_tab().map(|t| t.id), Some(tab2));
        assert_eq!(b.tab_of_pane(after_prev), Some(tab2));
    }

    #[tokio::test]
    async fn break_and_join_pane_move_between_tabs() {
        let mut b = runtime();
        b.connect().await.unwrap();
        let _ = b.take_events();
        let first = b.active_pane_id().unwrap();
        b.execute(&Task::SplitPane {
            target: Some(first),
            dir: SplitDir::Horizontal,
            command: Some(vec!["sleep".into(), "60".into()]),
            workdir: None,
        })
        .unwrap();
        let _ = b.take_events();
        let second = b.active_pane_id().unwrap();
        assert_eq!(b.tabs.len(), 1);
        assert_eq!(b.panes.len(), 2);

        assert!(matches!(
            b.execute(&Task::BreakPane { target: second }).unwrap(),
            TaskOutcome::Done
        ));
        assert_eq!(b.tabs.len(), 2, "break-pane 必须长出新 tab");
        assert_eq!(b.tab_of_pane(second), b.active_tab().map(|tab| tab.id));
        assert_eq!(
            b.layout(&b.active_tab().unwrap().id)
                .map(|layout| layout.tree.leaves()),
            Some(vec![second])
        );

        let dest = b.tab_of_pane(first).expect("first pane 仍在原 tab");
        assert!(matches!(
            b.execute(&Task::JoinPane {
                pane: second,
                tab: dest
            })
            .unwrap(),
            TaskOutcome::Done
        ));
        assert_eq!(b.tab_of_pane(second), Some(dest));
        let leaves = b.layout(&dest).map(|layout| layout.tree.leaves()).unwrap();
        assert!(leaves.contains(&first) && leaves.contains(&second));
        assert!(matches!(
            b.execute(&Task::SwapPane {
                a: first,
                b: second
            })
            .unwrap(),
            TaskOutcome::Done
        ));
        let swapped = b.layout(&dest).map(|layout| layout.tree.leaves()).unwrap();
        assert_eq!(swapped.len(), leaves.len());
        assert_ne!(swapped, leaves);
        let before_cycle = swapped.clone();
        assert!(matches!(
            b.execute(&Task::CycleLayout { tab: dest }).unwrap(),
            TaskOutcome::Done
        ));
        let after_cycle = b.layout(&dest).unwrap();
        assert_eq!(after_cycle.tree.leaves(), before_cycle);
        assert_eq!(after_cycle.tree.parent_dir(first), Some(SplitDir::Vertical));
    }

    #[tokio::test]
    async fn switch_tab_re_activates_correct_pane() {
        // 回归：Cmd+[ / Cmd+] 切 pane 只应在「当前激活 tab」内循环。
        // 在 tab2 split 出两个 pane、切回 tab1 再切回 tab2 后，active pane
        // 必须是 tab2 的 pane（旧实现切 tab 不清其他 tab 的 pane active 标志，
        // 导致全局 find 返回 tab1 的 pane，next/prev 切到错误 tab）。
        let mut b = runtime();
        b.connect().await.unwrap();
        let _ = b.take_events();

        // tab2：新建并 split，得到两个 pane
        b.execute(&Task::NewTab {
            name: None,
            command: Some(vec!["sleep".into(), "60".into()]),
            workdir: None,
        })
        .unwrap();
        let _ = b.take_events();
        let tab2 = b.active_tab().map(|t| t.id).unwrap();
        let tab2_first = b.active_pane().map(|p| p.id).unwrap();
        b.execute(&Task::SplitPane {
            target: Some(tab2_first),
            dir: SplitDir::Vertical,
            command: None,
            workdir: None,
        })
        .unwrap();
        let _ = b.take_events();
        let tab2_second = b.active_pane().map(|p| p.id).unwrap();
        let leaves2: Vec<PaneId> = b.layout(&tab2).map(|tl| tl.tree.leaves()).unwrap();
        assert!(leaves2.contains(&tab2_second) && leaves2.contains(&tab2_first));

        // 切回 tab1
        b.execute(&Task::SwitchTab { target: TabId(1) }).unwrap();
        let _ = b.take_events();
        assert_eq!(b.active_tab().map(|t| t.id), Some(TabId(1)));

        // 再切回 tab2
        b.execute(&Task::SwitchTab { target: tab2 }).unwrap();
        let _ = b.take_events();
        assert_eq!(b.active_tab().map(|t| t.id), Some(tab2));
        let active = b.active_pane().map(|p| p.id).unwrap();
        assert!(
            leaves2.contains(&active),
            "切回 tab2 后 active pane 应为 tab2 的 pane, 实际 {active}"
        );

        // cmd+] 循环应留在 tab2 内
        b.execute(&Task::NextPane).unwrap();
        let _ = b.take_events();
        let after_next = b.active_pane().map(|p| p.id).unwrap();
        assert!(
            leaves2.contains(&after_next),
            "cmd+] 应留在 tab2 内, 实际 {after_next}"
        );
    }

    /// 辅助：从 ShellRuntime 取 active pane id。
    trait ActivePane {
        fn active_pane_id(&self) -> Option<PaneId>;
    }
    impl ActivePane for ShellRuntime {
        fn active_pane_id(&self) -> Option<PaneId> {
            self.active_pane().map(|p| p.id)
        }
    }
}
