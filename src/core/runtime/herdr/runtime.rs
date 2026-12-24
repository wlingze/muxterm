//! HerdrRuntime：绑定一个 Herdr workspace 的 Runtime 视图。
//!
//! 一个 `HerdrSession`（Arc）可被多个 `HerdrRuntime` 共享；每个 Runtime
//! 只填一个 Muxterm Workspace。直播字节走 observe 流（client socket），
//! attach 快照用 `pane.read`；键盘输入走同一个 API socket：编辑键
//! `pane.send_keys`（Herdr 按 pane 的键盘协议编码），文本/CSI `pane.send_text`
//! （原样写 PTY，不加 bracketed-paste）。两者串行，字节顺序与逐键顺序一致。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;

use crate::buffer_cap::{CappedBytes, MAX_PANE_OUTPUT_BYTES};
use crate::protocol::layout::{LayoutNode, SplitDir, TabLayout};
#[cfg(test)]
use crate::protocol::state::StateChange;
use crate::protocol::state::{
    AgentVersion, BackendStatus, MutationKind, MutationResult, MutationStage, PaneAgentInfo,
    PaneAgentSession, PaneAgentSessionKind, PaneAgentStatus, PaneInfo, State, TabInfo,
};
use crate::protocol::task::{Task, TaskOutcome};
use crate::protocol::terminal::input::KeyEvent;
use crate::protocol::{PaneId, TabId};
use crate::runtime::batch::coalesce_superseded_frames;
use crate::runtime::{
    ControlEvent, RenderEvent, Runtime, RuntimeBatch, RuntimeCapability, RuntimeSignal,
};

use super::clipboard::ClipboardEndpoint;
use super::events::{EventStream, EventStreamEvent, HerdrEventKind};
use super::input::{ApiInput, InputWriter};
use super::mutation::{MutationQueue, PendingMutation};
use super::observe::{
    mouse_capture_decset, ObserveStream, PaneStreamEvent, StreamMode, StreamStartResult,
};
use super::registry::{
    classify_stream_end, ControlRearm, FrameDecision, PaneStreamSlot, SlotAction, SlotState,
    SurfaceBaseline, CONTROL_FULL_FRAME_DEADLINE, FULL_FRAME_DEADLINE, INPUT_MAX_BYTES,
    INPUT_MAX_WRITES,
};
use super::session::{
    AgentRecord, HerdrAgentStatus, HerdrSession, LayoutRecord, LayoutRect, LayoutSplitDirection,
    SessionSnapshot,
};
use super::wire_compat::WireProtocol;

/// 单条 `pane.send_text` 的上限：API 是 JSON 行，超大粘贴要分片。
pub(super) const TEXT_CHUNK_BYTES: usize = 16 * 1024;

/// 按字符边界切片，避免把 UTF-8 拆坏。
pub(super) fn chunk_text(text: &str, max: usize) -> Vec<&str> {
    if text.len() <= max {
        return vec![text];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + max).min(text.len());
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(&text[start..end]);
        start = end;
    }
    chunks
}

/// HerdrRuntime 支持的能力（v1 不含 WorktreeRemove）。
const HERDR_CAPABILITIES: &[RuntimeCapability] = &[
    RuntimeCapability::PersistDetach,
    RuntimeCapability::RuntimeUpdate,
    RuntimeCapability::ServerScroll,
    RuntimeCapability::Discover,
    RuntimeCapability::MultiTab,
    RuntimeCapability::SplitPane,
    RuntimeCapability::PaneZoom,
    RuntimeCapability::SplitResize,
    RuntimeCapability::WorktreeList,
    RuntimeCapability::WorktreeCreate,
    RuntimeCapability::WorktreeOpen,
    // 留在末尾：旧 wire 版本的实例不提供 shell endpoint。
    RuntimeCapability::SessionClipboard,
];

/// 同时在飞的 stream start 上限。
///
/// 串行开流（留 2 个位置给「切 pane 时的快速替换」）让每个 SSH channel
/// 都能握手成功；不设限时 50 个 pane 一起开流会全部失败。
const MAX_CONCURRENT_STREAM_STARTS: usize = 2;

/// 连续失败多少个 start 之后整个 workspace 一起退避。
const STREAM_STORM_THRESHOLD: u32 = 4;

/// 风暴退避：第 n 次连续失败等多少毫秒（最后一档封顶）。
const STREAM_STORM_BACKOFF_MS: [u64; 4] = [1_000, 2_000, 4_000, 8_000];

/// 单个 start 的兜底上限：worker 既不 Started 也不 Failed 时不能让限流闸门卡死。
const STREAM_START_WATCHDOG: Duration = Duration::from_secs(20);

/// 事件订阅不可用时的权威拓扑校准周期。
///
/// 一次 `session.snapshot` 是一条短连接；3s 的代价远小于「关闭的 pane
/// 永远留在界面上」。事件订阅正常时不会走这条路径，只在显式请求时刷新。
const TOPOLOGY_REFRESH_INTERVAL: Duration = Duration::from_secs(3);

/// mutation/probe worker 的兜底上限。
///
/// `open_channel` / SSH 转发没有总超时时，一个 worker 可以卡很久；它占着
/// `mutation_io` 会让后续 split/new-tab 永远排不上队（用户看到「没反应」）。
const MUTATION_IO_WATCHDOG: Duration = Duration::from_secs(10);

/// Herdr headless/background snapshots use zero-sized rects until a client
/// provides a viewport. Keep that wire sentinel inside this adapter.
const DEFAULT_HERDR_COLS: u16 = 80;
const DEFAULT_HERDR_ROWS: u16 = 24;

/// 绑定一个 Herdr workspace 的 Runtime。
pub struct HerdrRuntime {
    session: Arc<HerdrSession>,
    workspace_id: String,
    workspace_name: String,
    /// Attach 现有 workspace 时保留其初始目录，供没有 Project path 的 NewTab 使用。
    workspace_default_cwd: Option<String>,
    /// Pool 前台/后台状态（`set_foreground` 驱动；决定 active pane 的
    /// desired mode 是否可以是 Control）。
    foreground: bool,
    tabs: Vec<TabInfo>,
    panes: Vec<PaneInfo>,
    layouts: HashMap<TabId, TabLayout>,
    /// 每个 tab 最近一次权威 `LayoutRecord`（含 panes 的格子 rect）。
    ///
    /// 分隔条拖动提交时前端只给「首子树多少格」，要换成 Herdr 的 ratio
    /// 必须知道这个 split 节点占多少格；pane rect 的包围盒就是答案。
    layout_records: HashMap<TabId, LayoutRecord>,
    /// 每 tab 的权威 active pane：只由 session.snapshot（apply_snapshot）与
    /// 本地已同步到 server 的焦点意图（SwitchPane / mutation settle）更新。
    /// `layout.updated` 事件流记录可能携带旧 focused_pane_id（事件与快照
    /// 两条通道无序），切 tab 恢复焦点时必须以本映射为准，否则晚到旧事件
    /// 会把恢复目标回退到创建前（agent e2e 可见）。
    snapshot_active: HashMap<TabId, PaneId>,
    /// 帧携带的 pane 尺寸（权威）：apply_snapshot 重建 panes 时优先使用，
    /// 避免 snapshot rect（可能滞后）覆盖帧刚更新的尺寸、造成 VTE 反复
    /// resize 内容重排（matrix ctrl_l CLB 漂移根因之一）。
    frame_sizes: HashMap<PaneId, (u16, u16)>,
    /// GTK 分配的 client viewport（ResizePane 写入）。Hello 用它，不用
    /// snapshot 的 split-cell rect（76×12 会让 htop Observe 永远缩在小格子里）。
    preferred_client_size: Option<(u16, u16)>,
    /// 每个 pane 最后收到的 UI allocation；不能随 intent/stream 切换丢掉。
    pane_client_sizes: HashMap<PaneId, (u16, u16)>,
    /// attach 后等 UI 第一次 `ResizeClient` 的 deadline。
    ///
    /// 还没有窗口 viewport 就先开流，会按 80×24 拿一遍 full，preferred 到达后
    /// 再重排重发（日志里 17 个 pane 各一次）。只宽限一次，没有 UI 的环境
    /// （CLI/测试）到点仍然按默认尺寸开流。
    initial_grace_deadline: Option<Instant>,
    /// 刚切到可见 tab 的 pane：它的 `pane_client_sizes` 还是上一个 tab 布局的
    /// 尺寸，不能直接拿来发 Control Hello。
    ///
    /// Hello 会改远端 PTY 尺寸：用旧格子开局会让远端 TUI 先重排一次，随后
    /// 真实 allocation 到达再重排第二次，第一帧还会因尺寸不符被丢掉。
    /// 日志实测这种来回要 1.4–2 秒，用户看到的就是切页卡顿。
    /// 等到 `LAYOUT_SETTLE` 或该 pane 的新 allocation 到达后再开流。
    layout_stale: HashMap<PaneId, Instant>,
    outputs: HashMap<PaneId, CappedBytes>,
    agents: HashMap<PaneId, PaneAgentInfo>,
    /// 最近一次接受的 agent 版本（含已释放 agent 的墓碑）。旧 snapshot
    /// 不能凭空把一个刚进入 working 的 pane 改回旧状态。
    agent_versions: HashMap<PaneId, AgentVersion>,
    status: BackendStatus,
    active_tab: Option<TabId>,
    active_pane: Option<PaneId>,
    events: VecDeque<RuntimeBatch>,
    herdr_tab_to_tab: HashMap<String, TabId>,
    herdr_pane_to_pane: HashMap<String, PaneId>,
    tab_to_herdr_tab: HashMap<TabId, String>,
    pane_to_herdr_pane: HashMap<PaneId, String>,
    /// pane-keyed stream registry（W2：唯一所有权；取代 Vec<ObserveStream>）。
    stream_slots: HashMap<PaneId, PaneStreamSlot>,
    stream_rx: Option<mpsc::Receiver<PaneStreamEvent>>,
    stream_tx: Option<mpsc::Sender<PaneStreamEvent>>,
    /// start worker 完成结果（generation-tagged）。
    start_rx: Option<mpsc::Receiver<StreamStartResult>>,
    start_tx: Option<mpsc::Sender<StreamStartResult>>,
    /// 正在握手的 stream start 数（跨 pane 全局）。
    ///
    /// 一个 workspace 可能有几十个 pane。一次 reconcile 就给每个 pane 开一个
    /// SSH channel 会打满连接：实测 50 个 pane 在同一毫秒开流，全部在 Welcome
    /// 阶段失败，然后锁步重试 900 次/2min，整机卡顿。开流必须限流排队。
    stream_starts_inflight: usize,
    /// 等空位的 start 请求（同一 pane 只保留最后一次）。
    stream_start_queue: VecDeque<(PaneId, StreamMode, bool)>,
    /// 最近一次 start 释放的时刻（worker 卡死的兜底）。
    stream_start_at: Option<Instant>,
    /// 连续失败的 start 数；成功一次清零。
    stream_start_failures: u32,
    /// 风暴退避到期时间：整个 workspace 在这之前不再开新流。
    stream_cooldown_until: Option<Instant>,
    event_rx: Option<mpsc::Receiver<EventStreamEvent>>,
    event_tx: Option<mpsc::Sender<EventStreamEvent>>,
    event_stream: Option<EventStream>,
    event_start: Option<(u64, mpsc::Receiver<Result<EventStream>>)>,
    event_restart_pending: bool,
    /// 事件订阅失败后的重试时间与连续失败数（指数退避，封顶）。
    ///
    /// 旧实现失败一次就只等下一次拓扑变化；订阅活在一条死 SSH 通道上时
    /// 可以永远不恢复，UI 停在旧拓扑（关闭的 pane 不消失、mutation 不收敛）。
    event_retry_at: Option<Instant>,
    event_failures: u32,
    /// 当前订阅建立时刻：活过 5s 才清零连续失败计数，防止「连上即断」
    /// 每 250ms 重连一次。
    event_live_since: Option<Instant>,
    /// 事件流不可用时的周期性权威拓扑校准（`session.snapshot`）。
    topology_probe: Option<mpsc::Receiver<anyhow::Result<SessionSnapshot>>>,
    topology_probe_at: Option<Instant>,
    topology_refresh_at: Option<Instant>,
    /// 显式请求一次尽快刷新（close 成功、pane_not_found 等）。
    topology_refresh_due: bool,
    /// Herdr 明确报告 restore 失败（或 terminal 无法 attach）的 pane。
    ///
    /// 这类 pane 在 `pane.list` 里仍然存在，但 `terminal` 流永远开不起来：
    /// 旧实现会按退避无限重连，每轮都新建 SSH channel。
    pane_restore_errors: HashMap<PaneId, String>,
    pending_index_seeds: HashMap<PaneId, mpsc::Receiver<Result<Vec<u8>>>>,
    /// pane 根进程 pid（`pane.process_info` 的 shell_pid），端口归属用。
    ///
    /// 只在 local transport 上有意义：SSH 的 pid 是远端进程，本机 lsof
    /// 看不到。后台线程按 5s 节流刷新，`pane_process_roots()` 只读缓存。
    pane_pids: HashMap<PaneId, u32>,
    pane_pid_probe: Option<mpsc::Receiver<Vec<(PaneId, u32)>>>,
    pane_pid_probe_at: Option<Instant>,
    /// 异步 tab/pane mutation 队列（W5：同时至多一个 in-flight）。
    mutation_queue: MutationQueue,
    /// 网络请求在 worker 执行；每个 Runtime 至多一个 mutation/probe 请求。
    mutation_io: Option<PendingMutationIo>,
    /// tab.close 的 SSH 请求不能阻塞前台事件轮询。
    pending_closes: HashMap<TabId, mpsc::Receiver<Result<()>>>,
    pending_pane_closes: HashMap<PaneId, mpsc::Receiver<Result<()>>>,
    update_revision: u64,
    update_reconnecting: Option<Instant>,
    update_error: Option<String>,
    /// 远端 focus 串行执行，排队期间只保留最后一次用户意图。
    focus_tx: Option<mpsc::Sender<FocusRequest>>,
    input_writer: Option<InputWriter>,
    /// 只有在用户授权、GUI 有焦点时才存在；连接身份是整个 named session。
    session_clipboard: Option<ClipboardEndpoint>,
    /// lifecycle generation：detach/shutdown 后晚到的 mutation 结果直接丢弃。
    lifecycle_generation: u64,
    /// §6.4 完成态焦点：settle Completed 后，事件流里可能还排着 pane.focus
    /// 生效前拍的旧快照（reader 线程与 mutation 探针两条 session.snapshot
    /// 通道未排序），晚到会把焦点回退到创建前。短窗口内钉住 settled 焦点，
    /// 直到用户焦点意图或窗口到期。
    focus_pin: Option<FocusPin>,
    /// 分隔条拖动的写回 worker（export + set_split_ratio 都在后台）。
    ///
    /// 两次 SSH RPC 在真机上约 500ms；放在 poll 线程上做会让拖拽松手时
    /// 整窗冻一拍。请求按 (tab, pane, dir) 合批，只提交最后一次拖动。
    axis_resize_tx: Option<mpsc::Sender<AxisResizeRequest>>,
    axis_resize_rx: Option<mpsc::Receiver<AxisResizeResult>>,
    axis_resize_revision: u64,
    /// Compatibility-only SSH forwarding child for direct test construction.
    /// Production provider paths use TargetConnection-backed channels.
    forward: Option<std::process::Child>,
}

struct AxisResizeRequest {
    tab: TabId,
    herdr_tab: String,
    herdr_pane: String,
    dir: SplitDir,
    size: u16,
    record: Option<LayoutRecord>,
    revision: u64,
}

struct AxisResizeResult {
    tab: TabId,
    revision: u64,
    /// `layout.set_split_ratio` 的原始响应；转换回产品 LayoutNode 放到
    /// poll 线程做（wire pane → 产品 PaneId 的映射以当时为准）。
    result: Result<serde_json::Value, String>,
}

enum MutationIoValue {
    Dispatched(serde_json::Value),
    Snapshot(SessionSnapshot),
}

struct PendingMutationIo {
    operation_id: u64,
    generation: u64,
    is_probe: bool,
    started_at: Instant,
    receiver: mpsc::Receiver<Result<MutationIoValue>>,
}

struct FocusRequest {
    method: &'static str,
    id: String,
}

/// settle Completed 后短暂钉住的权威焦点（产品 id）。
#[derive(Debug, Clone, Copy)]
struct FocusPin {
    tab: TabId,
    pane: PaneId,
    until: Instant,
}

/// 钉住窗口：必须盖过 reader 晚到旧快照的传输延迟；
/// 用户显式切 pane/tab 会立即清除（见 `clear_focus_pin`）。
const FOCUS_PIN_TTL: Duration = Duration::from_secs(5);

/// attach 后等窗口 viewport 的宽限。UI 正常一帧内就发出 ResizeClient。
const INITIAL_LAYOUT_GRACE: Duration = Duration::from_millis(200);

/// 切 tab 后等待 UI 重新量格子的窗口。
///
/// 只盖住同一事件循环里的 layout + resize 派发（日志实测 16–60ms）；
/// 超过这个窗口就算前端不会发 ResizePane（格子没变），直接用缓存格子开流。
const LAYOUT_SETTLE: Duration = Duration::from_millis(150);

fn frame_fingerprint(bytes: &[u8], width: u16, height: u16) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^ (bytes.len() as u64) ^ (u64::from(width) << 32) ^ (u64::from(height) << 48)
}

/// Herdr 自己的客户端在画第一帧之前会发 `CSI ?7 l`。blit 按「自动换行已关」
/// 逐格推进：行宽正好等于列数时，开着 DECAWM 的宿主会在末列挂起换行，
/// 进度条这种满行刷新就会把上一行顶进 scrollback。
const BLIT_AUTOWRAP_OFF: &[u8] = b"\x1b[?7l";
const BLIT_AUTOWRAP_ON: &[u8] = b"\x1b[?7h";

fn surface_blit(bytes: Vec<u8>) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(BLIT_AUTOWRAP_OFF.len() + bytes.len() + BLIT_AUTOWRAP_ON.len());
    if !bytes.starts_with(BLIT_AUTOWRAP_OFF) {
        out.extend_from_slice(BLIT_AUTOWRAP_OFF);
    }
    out.extend_from_slice(&bytes);
    // Herdr frame 是绘制程序，不是持续的 PTY 模式。满行绘制时关闭
    // DECAWM，帧结束后恢复，否则之后的 shell 输出会在末列互相覆盖。
    out.extend_from_slice(BLIT_AUTOWRAP_ON);
    out
}

/// 把 Project 路径变成 Herdr 能 `chdir` 的目录。
///
/// `tab.create` 的 cwd 会进 portable-pty。目录不存在时，Unix
/// `CommandBuilder::as_command` 改用进程 `$HOME`（portable-pty 0.8.1）。
/// SSH 上的 `~/project` 在远端不是目录，原样送出会让新 tab 落到 home。
/// 也不能用本机 HOME 去展开远端路径。
pub(crate) fn herdr_launch_directory(
    raw: &str,
    is_ssh: bool,
    remote_home: Option<&str>,
) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || is_herdr_workspace_token(raw) {
        return None;
    }
    let expanded = if is_ssh {
        expand_remote_home_prefix(raw, remote_home)?
    } else {
        crate::executable::expand_config_value(raw)
    };
    let expanded = expanded.trim();
    if expanded.is_empty()
        || is_herdr_workspace_token(expanded)
        || expanded.starts_with('~')
        || expanded.starts_with("$HOME")
    {
        return None;
    }
    Some(expanded.to_string())
}

/// 非 home 前缀原样返回。`~user` 这类无法展开的前缀返回 None，避免送出无效 cwd。
fn expand_remote_home_prefix(raw: &str, remote_home: Option<&str>) -> Option<String> {
    let relative = if raw == "~" || raw == "$HOME" {
        ""
    } else if let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| raw.strip_prefix("$HOME/"))
    {
        rest
    } else if raw.starts_with('~') || raw.starts_with("$HOME") {
        return None;
    } else {
        return Some(raw.to_string());
    };
    let home = usable_remote_home(remote_home)?;
    if relative.is_empty() {
        Some(home)
    } else {
        Some(format!("{home}/{relative}"))
    }
}

fn usable_remote_home(remote_home: Option<&str>) -> Option<String> {
    let home = remote_home?.trim();
    if home.starts_with('/') && home != "/" && !home.contains('\n') && !home.contains('\0') {
        Some(home.trim_end_matches('/').to_string())
    } else {
        None
    }
}

fn is_herdr_workspace_token(path: &str) -> bool {
    let mut chars = path.chars();
    matches!(chars.next(), Some('w'))
        && path.len() > 1
        && chars.all(|ch| ch.is_ascii_alphanumeric())
}

/// NewTab 的启动目录：显式请求优先，其次 workspace 的已知目录。
///
/// 请求值可能就是旧的 workspace token（`wT`）或远端无法展开的 `~/...`；
/// 这时不能把 invalid 值发出去（herdr 会落到 home），要用回退值。
fn new_tab_cwd(
    requested: Option<&str>,
    fallback: Option<&str>,
    is_ssh: bool,
    remote_home: Option<&str>,
) -> Option<String> {
    requested
        .and_then(|raw| herdr_launch_directory(raw, is_ssh, remote_home))
        .or_else(|| fallback.and_then(|raw| herdr_launch_directory(raw, is_ssh, remote_home)))
}

fn new_tab_params(
    workspace_id: &str,
    name: Option<&str>,
    workdir: Option<&str>,
    is_ssh: bool,
    locale: Option<&str>,
    remote_home: Option<&str>,
) -> serde_json::Value {
    let mut params = serde_json::json!({ "workspace_id": workspace_id, "focus": true });
    if let Some(name) = name {
        params["label"] = serde_json::json!(name);
    }
    if let Some(cwd) = workdir.and_then(|dir| herdr_launch_directory(dir, is_ssh, remote_home)) {
        params["cwd"] = serde_json::json!(cwd);
    }
    super::locale::set_process_locale(&mut params, locale);
    params
}

/// `pane.split` 必须显式带目标 pane 与 workspace：Herdr server 的全局焦点
/// 可能停在另一个 workspace（Muxterm 创建 workspace 用 `focus: false`），
/// 只给 `direction` 时服务端会切到当前焦点 pane，导致在别的 workspace 里分屏。
fn split_pane_params(
    workspace_id: &str,
    target_pane_id: &str,
    direction: &str,
    cwd: Option<&str>,
    locale: Option<&str>,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "workspace_id": workspace_id,
        "target_pane_id": target_pane_id,
        "direction": direction,
    });
    if let Some(cwd) = cwd {
        params["cwd"] = serde_json::json!(cwd);
    }
    super::locale::set_process_locale(&mut params, locale);
    params
}

/// 把鼠标 DECSET 接到这一轮留下的最后一帧后面。没有 full frame 时返回 false。
fn append_mouse_mode_to_last_frame(
    events: &mut std::collections::VecDeque<RuntimeBatch>,
    pane: PaneId,
    bytes: &[u8],
) -> bool {
    for batch in events.iter_mut().rev() {
        for event in batch.render.iter_mut().rev() {
            if let RenderEvent::PaneFrame {
                pane: frame_pane,
                data,
            } = event
            {
                if *frame_pane == pane {
                    if !data.ends_with(bytes) {
                        data.extend_from_slice(bytes);
                    }
                    return true;
                }
            }
        }
    }
    false
}

impl HerdrRuntime {
    fn queue_focus(&mut self, method: &'static str, id: String) -> Result<()> {
        if self.focus_tx.is_none() {
            let (tx, rx) = mpsc::channel::<FocusRequest>();
            let session = Arc::clone(&self.session);
            std::thread::spawn(move || {
                while let Ok(mut request) = rx.recv() {
                    // 慢 SSH 调用期间积压的点击只需要最后一次；同一 worker
                    // 串行发请求，旧焦点不会在新焦点之后到达 Herdr。
                    while let Ok(latest) = rx.try_recv() {
                        request = latest;
                    }
                    let params = if request.method == "tab.focus" {
                        serde_json::json!({ "tab_id": request.id })
                    } else {
                        serde_json::json!({ "pane_id": request.id })
                    };
                    if let Err(error) = session.call(request.method, params) {
                        tracing::warn!(
                            target = "muxterm::herdr",
                            method = request.method,
                            error = %error,
                            "远端 focus 失败"
                        );
                    }
                }
            });
            self.focus_tx = Some(tx);
        }
        self.focus_tx
            .as_ref()
            .expect("focus worker 已建立")
            .send(FocusRequest { method, id })
            .map_err(|_| anyhow!("Herdr focus worker 已退出"))
    }

    fn drain_close_results(&mut self) {
        let mut settled = false;
        self.pending_closes.retain(|tab, receiver| match receiver.try_recv() {
            Ok(Ok(())) => {
                settled = true;
                false
            }
            Ok(Err(error)) => {
                settled = true;
                tracing::warn!(target = "muxterm::herdr", tab = %tab, error = %format_args!("{error:#}"), "tab.close 失败");
                false
            }
            Err(mpsc::TryRecvError::Disconnected) => false,
            Err(mpsc::TryRecvError::Empty) => true,
        });
        self.pending_pane_closes.retain(|pane, receiver| match receiver.try_recv() {
            Ok(Ok(())) => {
                settled = true;
                false
            }
            Ok(Err(error)) => {
                settled = true;
                tracing::warn!(target = "muxterm::herdr", pane = %pane, error = %format_args!("{error:#}"), "pane.close 失败");
                false
            }
            Err(mpsc::TryRecvError::Disconnected) => false,
            Err(mpsc::TryRecvError::Empty) => true,
        });
        // close 已成功（或失败原因可能是目标已不存在）：立即用 snapshot 校准。
        // 事件订阅死掉时，这一拍就是「关闭 pane 立即消失」的唯一途径。
        if settled {
            self.request_topology_refresh();
        }
    }

    /// 绑定共享 session + 一个 Herdr workspace_id（如 `w1`）。
    pub fn new(session: Arc<HerdrSession>, workspace_id: impl Into<String>) -> Self {
        let update_revision = session.runtime_update_revision();
        Self {
            session,
            workspace_id: workspace_id.into(),
            workspace_name: String::new(),
            workspace_default_cwd: None,
            // 独立构造（CLI/测试直连）的 Runtime 就是自己的前台；Pool 打开后会
            // 立即 set_foreground(true)，后台切换再降 false。默认 true 保证
            // 直连场景的 active pane 持有 Control。
            foreground: true,
            tabs: vec![],
            panes: vec![],
            layouts: HashMap::new(),
            layout_records: HashMap::new(),
            snapshot_active: HashMap::new(),
            frame_sizes: HashMap::new(),
            preferred_client_size: None,
            pane_client_sizes: HashMap::new(),
            initial_grace_deadline: None,
            layout_stale: HashMap::new(),
            outputs: HashMap::new(),
            agents: HashMap::new(),
            agent_versions: HashMap::new(),
            status: BackendStatus::Disconnected,
            active_tab: None,
            active_pane: None,
            events: VecDeque::new(),
            herdr_tab_to_tab: HashMap::new(),
            herdr_pane_to_pane: HashMap::new(),
            tab_to_herdr_tab: HashMap::new(),
            pane_to_herdr_pane: HashMap::new(),
            stream_slots: HashMap::new(),
            stream_rx: None,
            stream_tx: None,
            start_rx: None,
            start_tx: None,
            stream_starts_inflight: 0,
            stream_start_queue: VecDeque::new(),
            stream_start_at: None,
            stream_start_failures: 0,
            stream_cooldown_until: None,
            event_rx: None,
            event_tx: None,
            event_stream: None,
            event_start: None,
            event_restart_pending: false,
            event_retry_at: None,
            event_failures: 0,
            event_live_since: None,
            topology_probe: None,
            topology_probe_at: None,
            topology_refresh_at: None,
            topology_refresh_due: false,
            pane_restore_errors: HashMap::new(),
            pending_index_seeds: HashMap::new(),
            pane_pids: HashMap::new(),
            pane_pid_probe: None,
            pane_pid_probe_at: None,
            mutation_queue: MutationQueue::new(),
            mutation_io: None,
            pending_closes: HashMap::new(),
            pending_pane_closes: HashMap::new(),
            update_revision,
            update_reconnecting: None,
            update_error: None,
            focus_tx: None,
            input_writer: None,
            session_clipboard: None,
            lifecycle_generation: 0,
            focus_pin: None,
            axis_resize_tx: None,
            axis_resize_rx: None,
            axis_resize_revision: 0,
            forward: None,
        }
    }

    fn push_control(events: &mut VecDeque<RuntimeBatch>, event: ControlEvent) {
        events.push_back(RuntimeBatch {
            control: vec![event],
            ..RuntimeBatch::default()
        });
    }

    fn push_render(events: &mut VecDeque<RuntimeBatch>, event: RenderEvent) {
        events.push_back(RuntimeBatch {
            render: vec![event],
            ..RuntimeBatch::default()
        });
    }

    fn push_signal(events: &mut VecDeque<RuntimeBatch>, event: RuntimeSignal) {
        events.push_back(RuntimeBatch {
            signals: vec![event],
            ..RuntimeBatch::default()
        });
    }

    /// Compatibility constructor for direct loopback/SSH tests. Provider
    /// construction uses `HerdrSession::shared_with_connection` instead.
    pub fn with_forward(
        session: Arc<HerdrSession>,
        workspace_id: impl Into<String>,
        forward: std::process::Child,
    ) -> Self {
        let mut runtime = Self::new(session, workspace_id);
        runtime.forward = Some(forward);
        runtime
    }

    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub fn session(&self) -> &HerdrSession {
        &self.session
    }

    /// 共享的 session Arc（H3 测试断言同一 socket 只建一条）。
    pub fn session_arc(&self) -> &Arc<HerdrSession> {
        &self.session
    }

    /// 产品 worktree 方法：list 走 session.worktree_list（能力已在 support）。
    pub fn worktrees(&self) -> anyhow::Result<Vec<crate::runtime::WorktreeInfo>> {
        let list = self.session.worktree_list(&self.workspace_id)?;
        Ok(list
            .worktrees
            .into_iter()
            .map(|w| crate::runtime::WorktreeInfo {
                path: w.path,
                branch: w.branch,
                repo_root: w.repo_root,
                // 产品 WorkspaceId 由 session/socket/workspace_id 确定；池层
                // 再按 slots 过滤「是否已打开」。
                open_workspace: w.open_workspace_id.as_deref().map(|wid| {
                    crate::workspace::WorkspaceSpec::herdr(
                        self.session.name(),
                        wid,
                        self.session.socket_path().to_string_lossy(),
                    )
                    .id()
                }),
                linked: w.linked,
            })
            .collect())
    }

    /// 创建 worktree：Herdr 建好后返回新格 WorkspaceSpec。
    pub fn create_worktree(
        &self,
        spec: &crate::runtime::WorktreeCreateSpec,
    ) -> anyhow::Result<crate::workspace::WorkspaceSpec> {
        let record = self.session.worktree_create(
            &self.workspace_id,
            &spec.branch,
            &spec.path,
            spec.base.as_deref(),
            spec.label.as_deref(),
        )?;
        let new_ws = record
            .open_workspace_id
            .ok_or_else(|| anyhow!("worktree.create 未返回 workspace_id"))?;
        Ok(crate::workspace::WorkspaceSpec::herdr(
            self.session.name(),
            new_ws,
            self.session.socket_path().to_string_lossy(),
        ))
    }

    /// 打开已有 checkout：Herdr 返回已有格 WorkspaceSpec。
    pub fn open_worktree(&self, path: &str) -> anyhow::Result<crate::workspace::WorkspaceSpec> {
        let record = self.session.worktree_open(&self.workspace_id, path)?;
        let new_ws = record
            .open_workspace_id
            .ok_or_else(|| anyhow!("worktree.open 未返回 workspace_id"))?;
        Ok(crate::workspace::WorkspaceSpec::herdr(
            self.session.name(),
            new_ws,
            self.session.socket_path().to_string_lossy(),
        ))
    }

    /// 把「首子树多少格」写回 Herdr 的 split 比例（后台执行）。
    ///
    /// Herdr 的 ratio 是首子树占比，且 `first = round(extent * ratio)`（不额外
    /// 扣分隔列，实测 120 格 0.3 → 36）。写回需要两次 RPC：
    /// 1. `layout.export` 拿权威 BSP 树，按「方向 + first 边缘叶子」定位分隔条；
    /// 2. `layout.set_split_ratio` 提交比例。
    ///
    /// 两次 RPC 串行在慢 SSH 上约 500ms，不能占着 poll 线程。
    fn enqueue_axis_resize(&mut self, tab: TabId, dir: SplitDir, herdr_pane: String, size: u16) {
        let Some(herdr_tab) = self.tab_to_herdr_tab.get(&tab).cloned() else {
            tracing::warn!(target = "muxterm::herdr", tab = %tab, "resize_axis: tab 缺 Herdr id");
            return;
        };
        if self.axis_resize_tx.is_none() {
            let (req_tx, req_rx) = mpsc::channel::<AxisResizeRequest>();
            let (res_tx, res_rx) = mpsc::channel::<AxisResizeResult>();
            let session = Arc::clone(&self.session);
            std::thread::Builder::new()
                .name("muxterm-axis-resize".into())
                .spawn(move || {
                    while let Ok(first) = req_rx.recv() {
                        // 同一分隔条连续拖动只提交最后一次。
                        let mut batch: HashMap<(TabId, SplitDir, String), AxisResizeRequest> =
                            HashMap::new();
                        for request in std::iter::once(first).chain(req_rx.try_iter()) {
                            batch.insert(
                                (request.tab, request.dir, request.herdr_pane.clone()),
                                request,
                            );
                        }
                        let mut requests: Vec<_> = batch.into_values().collect();
                        // 同一拍里不同分隔条按提交顺序写回，避免后提交的
                        // 权威树先到、被旧响应覆盖。
                        requests.sort_by_key(|request| request.revision);
                        for request in requests {
                            let result = resize_pane_axis_blocking(
                                &session,
                                request.record.as_ref(),
                                &request.herdr_tab,
                                request.dir,
                                &request.herdr_pane,
                                request.size,
                            );
                            if res_tx
                                .send(AxisResizeResult {
                                    tab: request.tab,
                                    revision: request.revision,
                                    result,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                })
                .ok();
            self.axis_resize_tx = Some(req_tx);
            self.axis_resize_rx = Some(res_rx);
        }
        self.axis_resize_revision = self.axis_resize_revision.saturating_add(1);
        let request = AxisResizeRequest {
            tab,
            herdr_tab,
            herdr_pane,
            dir,
            size,
            record: self.layout_records.get(&tab).cloned(),
            revision: self.axis_resize_revision,
        };
        if self
            .axis_resize_tx
            .as_ref()
            .is_some_and(|tx| tx.send(request).is_ok())
        {
            return;
        }
        // worker 已退出：这次拖动只能丢掉；下一次拖动会重建 worker。
        tracing::warn!(
            target = "muxterm::herdr",
            tab = %tab,
            "resize_axis worker 不可用，丢弃本次写回"
        );
        self.axis_resize_tx = None;
        self.axis_resize_rx = None;
    }

    /// 应用后台写回的权威布局树。
    fn drain_axis_resize_results(&mut self) {
        let Some(rx) = self.axis_resize_rx.as_ref() else {
            return;
        };
        let results: Vec<AxisResizeResult> = rx.try_iter().collect();
        for result in results {
            match result.result {
                Ok(applied) => {
                    if let Some(tree) = applied
                        .get("layout")
                        .and_then(|layout| layout.get("root"))
                        .and_then(ExportNode::from_json)
                        .and_then(|node| node.to_layout_node(&self.herdr_pane_to_pane))
                    {
                        self.apply_ratio_layout(result.tab, tree);
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        target = "muxterm::herdr",
                        tab = %result.tab,
                        revision = result.revision,
                        error = %error,
                        "resize_axis 写回失败"
                    );
                }
            }
        }
    }

    /// 只改树的比例：保留当前 active pane，并让前端收到一次布局事件。
    fn apply_ratio_layout(&mut self, tab: TabId, tree: LayoutNode) {
        let leaves = tree.leaves();
        if leaves.is_empty() {
            return;
        }
        let active = self
            .layouts
            .get(&tab)
            .map(|layout| layout.active)
            .filter(|pane| leaves.contains(pane))
            .unwrap_or(leaves[0]);
        let layout = TabLayout { tab, tree, active };
        self.layouts.insert(tab, layout.clone());
        Self::push_control(
            &mut self.events,
            ControlEvent::LayoutChanged { tab, layout },
        );
    }

    /// 一组 pane 在某个轴上的格子跨度（rect 包围盒）。
    ///
    /// Herdr 的 ratio 按整个节点算，所以节点跨度必须取**所有**子树叶子：
    /// first 的右边界与 second 的左边界相邻，没有额外分隔列。
    fn split_extent_cells(&self, tab: TabId, leaves: &[&str], dir: SplitDir) -> Option<u16> {
        split_extent_cells_from(self.layout_records.get(&tab)?, leaves, dir)
    }

    /// 测试/诊断：当前绑定的 Herdr workspace id。
    pub fn test_workspace_id(&self) -> &str {
        &self.workspace_id
    }

    /// 测试/诊断：产品 TabId 对应的 Herdr public tab id。
    pub fn test_herdr_tab_id(&self, tab: TabId) -> Option<&str> {
        self.tab_to_herdr_tab.get(&tab).map(String::as_str)
    }

    /// 测试/诊断：产品 PaneId 对应的 Herdr public pane id。
    pub fn test_herdr_pane_id(&self, pane: PaneId) -> Option<&str> {
        self.pane_to_herdr_pane.get(&pane).map(String::as_str)
    }

    /// 测试/诊断：某 pane 的 stream 启动次数（按 transition 记录统计）。
    pub fn test_stream_starts(&self, pane: PaneId) -> u64 {
        self.stream_slots
            .get(&pane)
            .map(|slot| {
                slot.transitions
                    .iter()
                    .filter(|t| t.starts_with("start:"))
                    .count() as u64
            })
            .unwrap_or(0)
    }

    /// 测试/诊断：某 pane 的 control（takeover=true）启动次数。
    pub fn test_control_takeover_starts(&self, pane: PaneId) -> u64 {
        self.stream_slots
            .get(&pane)
            .map(|slot| {
                slot.transitions
                    .iter()
                    .filter(|t| t.starts_with("start:") && t.contains("takeover=true"))
                    .count() as u64
            })
            .unwrap_or(0)
    }

    /// 测试/诊断：某 pane 当前是否处于 takeover suppression。
    pub fn test_takeover_suppressed(&self, pane: PaneId) -> bool {
        self.stream_slots
            .get(&pane)
            .map(|slot| slot.control_rearm == ControlRearm::SuppressedAfterTakeover)
            .unwrap_or(false)
    }

    /// 测试/诊断：某 pane 当前实际 stream 模式。
    pub fn test_actual_mode(&self, pane: PaneId) -> Option<StreamMode> {
        self.stream_slots.get(&pane).and_then(|s| s.actual_mode)
    }

    /// 测试/诊断：某 pane 当前 slot 状态。
    pub fn test_slot_state(&self, pane: PaneId) -> Option<SlotState> {
        self.stream_slots.get(&pane).map(|s| s.state)
    }

    /// 把 snapshot 里属于本 workspace 的 tab/pane/layout 填进产品状态。
    fn apply_snapshot(&mut self, snap: &SessionSnapshot, initial: bool) -> bool {
        self.apply_snapshot_with_workspace_name(snap, initial, true)
    }

    fn apply_snapshot_with_workspace_name(
        &mut self,
        snap: &SessionSnapshot,
        initial: bool,
        update_workspace_name: bool,
    ) -> bool {
        let Some(ws) = snap
            .workspaces
            .iter()
            .find(|w| w.workspace_id == self.workspace_id)
        else {
            return false;
        };
        if update_workspace_name {
            self.workspace_name = ws.label.clone();
        }
        // worktree checkout 是项目目录。后到的 checkout 必须盖过第一次
        // snapshot 里 latch 住的 home pane cwd，否则新 tab 会一直停在 home。
        if let Some(checkout) = ws
            .worktree
            .as_ref()
            .map(|worktree| worktree.checkout_path.trim())
            .filter(|path| !path.is_empty())
        {
            self.workspace_default_cwd = Some(checkout.to_string());
        } else if self.workspace_default_cwd.is_none() {
            self.workspace_default_cwd = snap
                .panes
                .iter()
                .filter(|pane| pane.workspace_id == self.workspace_id)
                .find(|pane| {
                    pane.focused
                        && pane
                            .cwd
                            .as_deref()
                            .is_some_and(|cwd| !cwd.trim().is_empty())
                })
                .or_else(|| {
                    snap.panes.iter().find(|pane| {
                        pane.workspace_id == self.workspace_id
                            && pane
                                .cwd
                                .as_deref()
                                .is_some_and(|cwd| !cwd.trim().is_empty())
                    })
                })
                .and_then(|pane| pane.cwd.as_deref())
                .map(str::to_string);
        }
        let previous_pane_sizes = self
            .panes
            .iter()
            .filter_map(|pane| {
                self.pane_to_herdr_pane
                    .get(&pane.id)
                    .map(|herdr_pane| (herdr_pane.clone(), (pane.cols, pane.rows)))
            })
            .collect::<HashMap<_, _>>();
        let previous_layouts = std::mem::take(&mut self.layouts);
        let previous_agents = std::mem::take(&mut self.agents);
        let previous_agent_versions = std::mem::take(&mut self.agent_versions);
        // `focused_*` at snapshot root belongs to the globally focused Herdr
        // workspace. A Muxterm Runtime may bind a background workspace, so its
        // active tab must come from that workspace record instead.
        let active_herdr_tab = ws.active_tab_id.clone();

        self.tabs.clear();
        self.panes.clear();
        self.active_tab = None;
        self.active_pane = None;
        self.herdr_tab_to_tab.clear();
        self.herdr_pane_to_pane.clear();
        self.tab_to_herdr_tab.clear();
        self.pane_to_herdr_pane.clear();
        self.pane_restore_errors.clear();

        for tab in snap
            .tabs
            .iter()
            .filter(|t| t.workspace_id == self.workspace_id)
        {
            let id = TabId(numeric_suffix(&tab.tab_id));
            self.herdr_tab_to_tab.insert(tab.tab_id.clone(), id);
            self.tab_to_herdr_tab.insert(id, tab.tab_id.clone());
            // Herdr 快照可能不返回 label（如新建 tab 尚未命名）：
            // 回退到 public id 后缀的十进制形式（tA → "10"），保证 tab 始终可辨识。
            let name = if tab.label.trim().is_empty() {
                numeric_suffix(&tab.tab_id).to_string()
            } else {
                tab.label.clone()
            };
            self.tabs.push(TabInfo {
                id,
                name,
                active: false,
            });
        }
        for pane in snap
            .panes
            .iter()
            .filter(|p| p.workspace_id == self.workspace_id)
        {
            let id = PaneId(numeric_suffix(&pane.pane_id));
            let tab = self
                .herdr_tab_to_tab
                .get(&pane.tab_id)
                .copied()
                .unwrap_or(TabId(1));
            self.herdr_pane_to_pane.insert(pane.pane_id.clone(), id);
            self.pane_to_herdr_pane.insert(id, pane.pane_id.clone());
            let pane_rect = snap
                .layouts
                .iter()
                .find(|l| l.tab_id == pane.tab_id)
                .and_then(|layout| {
                    layout
                        .panes
                        .iter()
                        .find(|candidate| candidate.pane_id == pane.pane_id)
                })
                .map(|pane| pane.rect);
            let previous = previous_pane_sizes.get(&pane.pane_id).copied();
            // 帧尺寸权威：snapshot rect 可能滞后（resize 前的旧值），若帧
            // 已携带新尺寸则优先（frame_sizes 由 drain_stream 维护），避免
            // VTE 在 snapshot 与帧之间反复 resize 重排内容。
            let frame = self.frame_sizes.get(&id).copied();
            let (cols, rows) = match frame {
                Some((fc, fr)) if fc > 0 && fr > 0 => (fc, fr),
                _ => match previous {
                    Some((pc, pr)) if pc > 0 && pr > 0 => (pc, pr),
                    _ => pane_rect
                        .map(|rect| normalize_pane_size(rect.width, rect.height, None))
                        .unwrap_or_else(|| normalize_pane_size(0, 0, None)),
                },
            };
            self.panes.push(PaneInfo {
                id,
                tab,
                active: false,
                title: if pane.restore_error.is_some() {
                    "restore failed".to_string()
                } else {
                    pane.label
                        .as_ref()
                        .or(pane.title.as_ref())
                        .or(pane.terminal_title_stripped.as_ref())
                        .or(pane.terminal_title.as_ref())
                        .cloned()
                        .or_else(|| {
                            pane.cwd.as_deref().map(|c| {
                                c.rsplit('/')
                                    .next()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("herdr")
                                    .to_string()
                            })
                        })
                        .unwrap_or_else(|| "herdr".into())
                },
                cols,
                rows,
            });
            if let Some(reason) = &pane.restore_error {
                self.pane_restore_errors.insert(id, reason.clone());
            }
        }

        // 拓扑快照可以重建 pane 数组，但不能把 agent 状态当作瞬时字段
        // 一起清空：事件订阅和 mutation probe 可能返回不同时间点的 snapshot。
        // 只保留仍然存在的 pane，真正的 pane close 在这里自然清理墓碑。
        let current_panes = self
            .panes
            .iter()
            .map(|pane| pane.id)
            .collect::<HashSet<_>>();
        self.agents = previous_agents
            .into_iter()
            .filter(|(pane, _)| current_panes.contains(pane))
            .collect();
        self.agent_versions = previous_agent_versions
            .into_iter()
            .filter(|(pane, _)| current_panes.contains(pane))
            .collect();

        let current_tabs = self.tabs.iter().map(|tab| tab.id).collect::<HashSet<_>>();
        self.layouts = previous_layouts
            .into_iter()
            .filter(|(tab, _)| current_tabs.contains(tab))
            .collect();
        self.snapshot_active
            .retain(|tab, _| current_tabs.contains(tab));

        for agent in snap
            .agents
            .iter()
            .filter(|agent| agent.workspace_id == self.workspace_id)
        {
            if let Some(pane) = self.herdr_pane_to_pane.get(&agent.pane_id).copied() {
                let incoming = product_agent(agent);
                let current_version = self
                    .agent_versions
                    .get(&pane)
                    .copied()
                    .or_else(|| self.agents.get(&pane).map(PaneAgentInfo::version))
                    .unwrap_or_default();
                let current_is_detector = self
                    .agents
                    .get(&pane)
                    .is_some_and(|agent| !agent.screen_detection_skipped);
                // `pane.clear_agent_authority` 把 hook seq 冻在清权值上。
                // 之后 screen detector 的 Done/Idle 经常带 seq=0 或复用该
                // seq，不能当成旧 hook 快照丢掉。
                let accept = if !incoming.screen_detection_skipped && current_is_detector {
                    incoming.revision >= current_version.revision
                        && (incoming.state_change_seq == 0
                            || incoming.version().accepts(current_version))
                } else {
                    incoming.version().accepts(current_version)
                };
                if accept {
                    if incoming.version().is_known() {
                        let stored = if incoming.state_change_seq == 0 {
                            AgentVersion::new(current_version.state_change_seq, incoming.revision)
                        } else {
                            incoming.version()
                        };
                        self.agent_versions.insert(pane, stored);
                    }
                    self.agents.insert(pane, incoming);
                }
            }
        }

        // `session.snapshot.agents` 在 agent 退出或 `release_agent` 后会省略
        // 该 pane。Herdr 0.8.0 的 release 常常不抬 pane revision，因此同
        // revision 且 `pane.agent is None` 也是一次合法释放。更旧的 revision
        // 仍视为并发旧快照，不能把更新的 Working/Blocked 抹掉。墓碑保留
        // state-change seq，避免同 seq 的旧记录把已释放 agent 救活。
        let reported_agent_panes = snap
            .agents
            .iter()
            .filter(|agent| agent.workspace_id == self.workspace_id)
            .filter_map(|agent| self.herdr_pane_to_pane.get(&agent.pane_id).copied())
            .collect::<HashSet<_>>();
        let release_candidates = self
            .agents
            .iter()
            .filter(|(pane, _)| !reported_agent_panes.contains(pane))
            .filter_map(|(pane, current)| {
                let herdr_pane = self.pane_to_herdr_pane.get(pane)?;
                let record = snap.panes.iter().find(|record| {
                    record.workspace_id == self.workspace_id && record.pane_id == *herdr_pane
                })?;
                if record.agent.is_some() {
                    return None;
                }
                let current_version = self
                    .agent_versions
                    .get(pane)
                    .copied()
                    .unwrap_or_else(|| current.version());
                let release = AgentVersion::new(current_version.state_change_seq, record.revision);
                (record.revision != 0 && record.revision >= current_version.revision)
                    .then_some((*pane, release))
            })
            .collect::<Vec<_>>();
        for (pane, release) in release_candidates {
            self.agents.remove(&pane);
            self.agent_versions.insert(pane, release);
        }

        // Herdr 的 PaneLayoutSnapshot 已包含完整 BSP split 路径、方向、ratio
        // 和每个 pane rect；这里必须按权威树重建，不能把多 pane 猜成水平。
        let workspace_id = self.workspace_id.clone();
        for layout in snap
            .layouts
            .iter()
            .filter(|l| l.workspace_id == workspace_id)
        {
            self.apply_layout_record(layout, false);
        }
        // 快照重建后，权威表 = 每个 layout 记录的 focused pane（apply_layout_record
        // 的 snapshot 路径已写入）；只保留仍存在的 tab。
        self.snapshot_active
            .retain(|tab, _| self.layouts.contains_key(tab));

        // active 标记。每个 layout 自带该 tab 的 focused pane；只取绑定
        // workspace 的 active tab 对应值，不能误用其它 workspace 的全局焦点。
        self.active_tab = active_herdr_tab
            .as_deref()
            .and_then(|tab| self.herdr_tab_to_tab.get(tab).copied())
            .or_else(|| {
                self.tabs
                    .iter()
                    .find(|tab| {
                        snap.tabs.iter().any(|source| {
                            source.workspace_id == self.workspace_id
                                && source.tab_id == self.tab_to_herdr_tab[&tab.id]
                                && source.focused
                        })
                    })
                    .map(|tab| tab.id)
            })
            .or_else(|| self.tabs.first().map(|tab| tab.id));
        self.active_pane = self
            .active_tab
            .and_then(|tab| self.layouts.get(&tab).map(|layout| layout.active))
            .or_else(|| {
                let active_tab = self.active_tab?;
                self.panes
                    .iter()
                    .find(|pane| pane.tab == active_tab)
                    .map(|pane| pane.id)
            });
        // 晚到旧快照可能把 active 回退到 mutation 创建前：在 diff 计算**之前**
        // 把焦点钉回 settled 值（否则 reconcile 会把错误的 ActiveTabChanged /
        // ActivePaneChanged 发给 GUI，再 clamp 已来不及）。
        let pending_focus = self.pending_expected_focus();
        if let Some((pin_tab, pin_pane)) = self.pinned_focus().or(pending_focus) {
            if pending_focus.is_some() && self.pinned_focus().is_none() {
                self.focus_pin = Some(FocusPin {
                    tab: pin_tab,
                    pane: pin_pane,
                    until: Instant::now() + FOCUS_PIN_TTL,
                });
            }
            self.active_tab = Some(pin_tab);
            self.active_pane = Some(pin_pane);
            if let Some(layout) = self.layouts.get_mut(&pin_tab) {
                layout.active = pin_pane;
            }
        }
        for tab in &mut self.tabs {
            tab.active = Some(tab.id) == self.active_tab;
        }
        for pane in &mut self.panes {
            pane.active = Some(pane.id) == self.active_pane;
        }

        if initial {
            // 事件：拓扑 + 激活 + agent bootstrap。
            for tab in &self.tabs {
                Self::push_control(&mut self.events, ControlEvent::TabAdded { tab: tab.id });
            }
            for pane in &self.panes {
                Self::push_control(
                    &mut self.events,
                    ControlEvent::PaneAdded {
                        pane: pane.id,
                        tab: pane.tab,
                    },
                );
            }
            for (tab, layout) in &self.layouts {
                Self::push_control(
                    &mut self.events,
                    ControlEvent::LayoutChanged {
                        tab: *tab,
                        layout: layout.clone(),
                    },
                );
            }
            for (pane, agent) in &self.agents {
                Self::push_signal(
                    &mut self.events,
                    RuntimeSignal::PaneAgentChanged {
                        pane: *pane,
                        agent: Some(Box::new(agent.clone())),
                        initial: true,
                    },
                );
            }
            if let Some(tab) = self.active_tab {
                Self::push_control(&mut self.events, ControlEvent::ActiveTabChanged { tab });
            }
            if let Some((tab, pane)) = self.active_tab.zip(self.active_pane) {
                Self::push_control(
                    &mut self.events,
                    ControlEvent::ActivePaneChanged { tab, pane },
                );
            }
        }
        true
    }

    /// 把一条 Herdr PaneLayoutSnapshot 应用到现有 id 映射与产品状态。
    fn apply_layout_record(&mut self, layout: &LayoutRecord, emit_event: bool) -> bool {
        let Some(tab) = self.herdr_tab_to_tab.get(&layout.tab_id).copied() else {
            return false;
        };
        self.layout_records.insert(tab, layout.clone());

        for source_pane in &layout.panes {
            let Some(pane) = self.herdr_pane_to_pane.get(&source_pane.pane_id).copied() else {
                continue;
            };
            // 尺寸只由帧事件（drain_stream Frame）更新：layout 事件流与帧流
            // 交替到达，layout rect（54x23）会覆盖帧刚更新的 resize 后尺寸
            // （86x20），造成 VTE 反复 resize 重排内容（ctrl_l CLB 漂移根因）。
            let _ = pane;
        }

        let leaves: Vec<PaneId> = layout
            .panes
            .iter()
            .filter_map(|pane| self.herdr_pane_to_pane.get(&pane.pane_id).copied())
            .collect();
        if leaves.is_empty() {
            return false;
        }

        // Herdr keeps every pane in a zoomed tab's layout record. Only its
        // focused pane is visible; rebuilding the split tree from all pane
        // records would leave Muxterm showing the old split after pane.zoom.
        if layout.zoomed {
            // layout.updated 与 pane.focus 走不同通道。用户刚切到另一个 pane
            // 时，晚到的旧 zoom 布局不能把唯一可见叶子换回原 pane。
            let pinned = self.pinned_focus().and_then(|(pin_tab, pin_pane)| {
                (pin_tab == tab && leaves.contains(&pin_pane)).then_some(pin_pane)
            });
            let Some(active) = pinned.or_else(|| {
                self.herdr_pane_to_pane
                    .get(&layout.focused_pane_id)
                    .copied()
                    .filter(|pane| leaves.contains(pane))
            }) else {
                return false;
            };
            if !emit_event {
                self.snapshot_active.insert(tab, active);
            }
            let product_layout = TabLayout {
                tab,
                tree: LayoutNode::Leaf(active),
                active,
            };
            self.layouts.insert(tab, product_layout.clone());
            self.resync_active_from_layout(tab, active, emit_event);
            if emit_event {
                Self::push_control(
                    &mut self.events,
                    ControlEvent::LayoutChanged {
                        tab,
                        layout: product_layout,
                    },
                );
            }
            return true;
        }

        // Protocol 19 reports zero-area layouts for background workspaces that
        // have no foreground viewport. Those records contain split metadata but
        // no pane placement, so rebuilding would incorrectly hit the horizontal
        // legacy fallback. Preserve the last authoritative tree and only accept
        // the focused pane when it is still one of that tree's leaves.
        if !layout_has_usable_geometry(layout) {
            if let Some(existing) = self.layouts.get(&tab).cloned() {
                let existing_leaves = existing.tree.leaves().into_iter().collect::<HashSet<_>>();
                let incoming_leaves = leaves.iter().copied().collect::<HashSet<_>>();
                if existing_leaves == incoming_leaves {
                    let active = self
                        .herdr_pane_to_pane
                        .get(&layout.focused_pane_id)
                        .copied()
                        .filter(|pane| existing.tree.contains(*pane))
                        .unwrap_or(existing.active);
                    if !emit_event {
                        self.snapshot_active.insert(tab, active);
                    }
                    let product_layout = TabLayout { active, ..existing };
                    self.layouts.insert(tab, product_layout.clone());
                    self.resync_active_from_layout(tab, active, emit_event);
                    if emit_event {
                        Self::push_control(
                            &mut self.events,
                            ControlEvent::LayoutChanged {
                                tab,
                                layout: product_layout,
                            },
                        );
                    }
                    return true;
                }
            }
        }

        // Incomplete layout.updated（dogfood 2105：已知 2 pane 却只带 1 个）
        // 不得把 SV:… 塌成 Leaf，否则 GTK unparent VTE 并反复 rebuild。
        // 真正关 pane 时 self.panes 会先少掉，不会走进这里。
        if let Some(existing) = self.layouts.get(&tab).cloned() {
            let known_tab_panes: HashSet<PaneId> = self
                .panes
                .iter()
                .filter(|pane| pane.tab == tab)
                .map(|pane| pane.id)
                .collect();
            let incoming_leaves: HashSet<PaneId> = leaves.iter().copied().collect();
            let existing_leaves: HashSet<PaneId> = existing.tree.leaves().into_iter().collect();
            if known_tab_panes.len() > incoming_leaves.len()
                && incoming_leaves.is_subset(&known_tab_panes)
                && existing_leaves.is_superset(&known_tab_panes)
            {
                let active = self
                    .herdr_pane_to_pane
                    .get(&layout.focused_pane_id)
                    .copied()
                    .filter(|pane| existing.tree.contains(*pane))
                    .unwrap_or(existing.active);
                if !emit_event {
                    self.snapshot_active.insert(tab, active);
                }
                let product_layout = TabLayout { active, ..existing };
                self.layouts.insert(tab, product_layout.clone());
                self.resync_active_from_layout(tab, active, emit_event);
                if emit_event {
                    Self::push_control(
                        &mut self.events,
                        ControlEvent::LayoutChanged {
                            tab,
                            layout: product_layout,
                        },
                    );
                }
                return true;
            }
            // pane.split 已把新 pane 写进 panes，但 layout.updated / snapshot
            // 仍带着旧叶子。零面积记录会让 BSP 重建失败，再走水平兜底就把
            // 上下切分画成左右，或干脆不进树（dogfood 2135/2249）。
            if known_tab_panes.len() > existing_leaves.len() {
                let mut tree = existing.tree.clone();
                if self.apply_pending_split_to_tree(&mut tree, &known_tab_panes) {
                    let active = self
                        .mutation_queue
                        .in_flight()
                        .and_then(|pending| pending.expected_pane.as_ref())
                        .and_then(|id| self.herdr_pane_to_pane.get(id).copied())
                        .filter(|pane| tree.contains(*pane))
                        .or_else(|| {
                            self.herdr_pane_to_pane
                                .get(&layout.focused_pane_id)
                                .copied()
                                .filter(|pane| tree.contains(*pane))
                        })
                        .unwrap_or(existing.active);
                    if !emit_event {
                        self.snapshot_active.insert(tab, active);
                    }
                    let product_layout = TabLayout { tab, tree, active };
                    self.layouts.insert(tab, product_layout.clone());
                    self.resync_active_from_layout(tab, active, emit_event);
                    if emit_event {
                        Self::push_control(
                            &mut self.events,
                            ControlEvent::LayoutChanged {
                                tab,
                                layout: product_layout,
                            },
                        );
                    }
                    return true;
                }
            }
        }

        let tree = match layout_tree_from_record(layout, &self.herdr_pane_to_pane) {
            Some(tree) => tree,
            None => {
                if let Some(existing) = self.layouts.get(&tab).cloned() {
                    let known_tab_panes: HashSet<PaneId> = self
                        .panes
                        .iter()
                        .filter(|pane| pane.tab == tab)
                        .map(|pane| pane.id)
                        .collect();
                    let mut tree = existing.tree.clone();
                    if self.apply_pending_split_to_tree(&mut tree, &known_tab_panes) {
                        tree
                    } else {
                        if !layout.splits.is_empty() {
                            tracing::warn!(
                                target = "muxterm::herdr",
                                tab = %layout.tab_id,
                                splits = ?layout.splits,
                                "Herdr split tree invalid; using legacy horizontal fallback"
                            );
                        }
                        legacy_horizontal_tree(&leaves)
                    }
                } else {
                    if !layout.splits.is_empty() {
                        tracing::warn!(
                            target = "muxterm::herdr",
                            tab = %layout.tab_id,
                            splits = ?layout.splits,
                            "Herdr split tree invalid; using legacy horizontal fallback"
                        );
                    }
                    legacy_horizontal_tree(&leaves)
                }
            }
        };
        let active = self
            .herdr_pane_to_pane
            .get(&layout.focused_pane_id)
            .copied()
            .filter(|pane| tree.contains(*pane))
            .unwrap_or(leaves[0]);
        if !emit_event {
            self.snapshot_active.insert(tab, active);
        }
        let product_layout = TabLayout { tab, tree, active };
        self.layouts.insert(tab, product_layout.clone());
        self.resync_active_from_layout(tab, active, emit_event);
        if emit_event {
            Self::push_control(
                &mut self.events,
                ControlEvent::LayoutChanged {
                    tab,
                    layout: product_layout,
                },
            );
        }
        true
    }

    /// 用 in-flight SplitPane 把新叶子接到现有树上。layout 记录落后时
    /// 不能等下一次完整几何，否则 GTK 一直停在旧 Leaf。
    fn apply_pending_split_to_tree(&self, tree: &mut LayoutNode, known: &HashSet<PaneId>) -> bool {
        let Some(pending) = self.mutation_queue.in_flight() else {
            return false;
        };
        if pending.kind != MutationKind::SplitPane {
            return false;
        }
        let Some(dir) = pending.split_dir else {
            return false;
        };
        let Some(target) = pending
            .target_pane
            .as_ref()
            .and_then(|id| self.herdr_pane_to_pane.get(id).copied())
        else {
            return false;
        };
        let Some(created) = pending
            .expected_pane
            .as_ref()
            .and_then(|id| self.herdr_pane_to_pane.get(id).copied())
        else {
            return false;
        };
        if !known.contains(&created) || tree.contains(created) || !tree.contains(target) {
            return false;
        }
        tree.split_at(target, created, dir)
    }

    /// 切 tab 时恢复目标 pane：权威快照优先（snapshot_active），layout 兜底。
    /// `layout.updated` 事件流记录与快照两条通道无序，晚到旧事件会把
    /// focused_pane_id 回退到 split 之前，因此恢复绝不能读事件污染的 layout。
    fn restore_active_for(&self, target: TabId) -> Option<PaneId> {
        let belongs = |id: &PaneId| self.panes.iter().any(|p| p.tab == target && p.id == *id);
        self.snapshot_active
            .get(&target)
            .copied()
            .filter(belongs)
            .or_else(|| {
                self.layouts
                    .get(&target)
                    .map(|layout| layout.active)
                    .filter(belongs)
            })
            .or_else(|| self.panes.iter().find(|p| p.tab == target).map(|p| p.id))
    }

    /// `apply_layout_record` 只改 `layouts[tab].active`；若该 tab 正是 active tab，
    /// 必须同步 `active_pane`（否则事件流的 Layout 与 snapshot 乱序时，
    /// 产品 active pane 与 layout.active 会发散，SSH 权威契约可见）。
    /// 钉住窗口内，用钉值覆盖 incoming focused（旧 Layout 事件晚到不得回退）。
    fn resync_active_from_layout(&mut self, tab: TabId, active: PaneId, emit_event: bool) {
        let pin = self.pinned_focus();
        let effective = pin.map_or(
            active,
            |(pin_tab, pin_pane)| {
                if pin_tab == tab {
                    pin_pane
                } else {
                    active
                }
            },
        );
        if self.active_tab == Some(tab) && self.active_pane != Some(effective) {
            let old = self.active_pane;
            self.active_pane = Some(effective);
            for pane in &mut self.panes {
                pane.active = Some(pane.id) == self.active_pane;
            }
            if emit_event && old != Some(effective) {
                Self::push_control(
                    &mut self.events,
                    ControlEvent::ActivePaneChanged {
                        tab,
                        pane: effective,
                    },
                );
            }
        }
        if let Some((pin_tab, pin_pane)) = pin {
            if pin_tab == tab {
                if let Some(layout) = self.layouts.get_mut(&tab) {
                    layout.active = pin_pane;
                }
            }
        }
        // Layout 事件也可能晚到（reader 线程独立拍快照）：钉住 settled 焦点。
        self.enforce_focus_pin();
    }

    /// 用 `pane.read` 播种 attach 快照（禁止当直播轮询）。
    fn seed_pane_read(&mut self) {
        let panes: Vec<(PaneId, String)> = self
            .panes
            .iter()
            .filter_map(|p| {
                self.pane_to_herdr_pane
                    .get(&p.id)
                    .cloned()
                    .map(|h| (p.id, h))
            })
            .collect();
        for (pane, herdr_pane) in panes {
            self.seed_one_pane(pane, &herdr_pane);
        }
    }

    fn seed_one_pane(&mut self, pane: PaneId, herdr_pane: &str) {
        match self.session.pane_read_ansi(herdr_pane) {
            Ok(bytes) if !bytes.is_empty() => {
                self.replace_output(pane, &bytes);
                // pane.read 只进 Index（搜索/attention）；Surface 由
                // current-generation full frame 负责，禁止把无头快照当像素。
                Self::push_render(
                    &mut self.events,
                    RenderEvent::PaneIndexSnapshot { pane, data: bytes },
                );
                // attach 种子就位：该 generation 的首个 full 不得覆盖它。
                if let Some(slot) = self.stream_slots.get_mut(&pane) {
                    slot.seed_pending = true;
                }
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    target = "muxterm::herdr",
                    pane = %herdr_pane,
                    error = %err,
                    "pane.read 快照失败"
                );
            }
        }
    }

    fn seed_new_pane_async(&mut self, pane: PaneId, herdr_pane: &str) {
        // restore 失败的 pane 没有可读屏；`pane.read` 只会返回
        // pane_not_found，白开一条 channel。
        if self.pane_restore_errors.contains_key(&pane) {
            return;
        }
        if self.pending_index_seeds.contains_key(&pane) {
            return;
        }
        let session = Arc::clone(&self.session);
        let target = herdr_pane.to_string();
        let (tx, rx) = mpsc::channel();
        self.pending_index_seeds.insert(pane, rx);
        std::thread::spawn(move || {
            let _ = tx.send(session.pane_read_ansi(&target));
        });
    }

    /// 刷新 pane 根进程 pid（端口归属）。只在 local transport 上探测。
    fn maybe_probe_pane_pids(&mut self, now: Instant) {
        // 后台 workspace 不必刷新：切到前台后下一轮 drain 会补上。
        if !self.foreground || self.session.is_ssh() || self.panes.is_empty() {
            return;
        }
        if self.pane_pid_probe.is_some() {
            return;
        }
        // 大多数时候 shell pid 不变；这是端口归属的辅助信息，30s 一次
        // 足够。旧值 5s 会在几十个 pane 的 workspace 里不断开新 RPC。
        if self
            .pane_pid_probe_at
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(30))
        {
            return;
        }
        let targets: Vec<(PaneId, String)> = self
            .panes
            .iter()
            .filter(|pane| !self.pane_restore_errors.contains_key(&pane.id))
            .filter_map(|pane| {
                self.pane_to_herdr_pane
                    .get(&pane.id)
                    .map(|name| (pane.id, name.clone()))
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let session = Arc::clone(&self.session);
        let (tx, rx) = mpsc::channel();
        self.pane_pid_probe = Some(rx);
        self.pane_pid_probe_at = Some(now);
        std::thread::spawn(move || {
            let mut pids = Vec::new();
            for (pane, target) in targets {
                let result = session.call(
                    "pane.process_info",
                    serde_json::json!({ "pane_id": target }),
                );
                let Ok(result) = result else { continue };
                let Some(pid) = result
                    .get("process_info")
                    .and_then(|info| info.get("shell_pid"))
                    .and_then(serde_json::Value::as_u64)
                else {
                    continue;
                };
                if let Ok(pid) = u32::try_from(pid) {
                    pids.push((pane, pid));
                }
            }
            let _ = tx.send(pids);
        });
    }

    fn drain_pane_pid_probe(&mut self) {
        let Some(rx) = self.pane_pid_probe.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(pids) => {
                self.pane_pid_probe = None;
                for (pane, pid) in pids {
                    if self.panes.iter().any(|known| known.id == pane) && pid != 0 {
                        self.pane_pids.insert(pane, pid);
                    }
                }
                // pane 关掉后清掉缓存。
                let alive: HashSet<PaneId> = self.panes.iter().map(|pane| pane.id).collect();
                self.pane_pids.retain(|pane, _| alive.contains(pane));
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pane_pid_probe = None;
            }
        }
    }

    fn drain_index_seeds(&mut self) {
        let ready: Vec<_> = self
            .pending_index_seeds
            .iter()
            .filter_map(|(pane, rx)| match rx.try_recv() {
                Ok(result) => Some((*pane, result)),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some((*pane, Err(anyhow!("index seed worker disconnected"))))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            })
            .collect();
        for (pane, result) in ready {
            self.pending_index_seeds.remove(&pane);
            if !self.panes.iter().any(|p| p.id == pane) {
                continue;
            }
            match result {
                Ok(bytes) if !bytes.is_empty() => {
                    self.replace_output(pane, &bytes);
                    Self::push_render(
                        &mut self.events,
                        RenderEvent::PaneIndexSnapshot { pane, data: bytes },
                    );
                    if let Some(slot) = self.stream_slots.get_mut(&pane) {
                        slot.seed_pending = slot.surface_baseline == SurfaceBaseline::AwaitingFull;
                    }
                }
                Err(error) => tracing::warn!(%pane, %error, "Herdr index seed failed"),
                _ => {}
            }
        }
    }

    /// Subscribe to the complete global event set plus one scoped agent-status
    /// subscription per pane. The reader performs snapshot refreshes off the UI
    /// thread and sends only normalized data back to Runtime.
    fn start_event_stream(&mut self) -> Result<()> {
        if self.event_tx.is_none() {
            let (tx, rx) = mpsc::channel::<EventStreamEvent>();
            self.event_tx = Some(tx);
            self.event_rx = Some(rx);
        }
        let tx = self
            .event_tx
            .as_ref()
            .cloned()
            .ok_or_else(|| anyhow!("Herdr event channel 未启动"))?;
        let pane_ids = self.attachable_herdr_panes();
        self.event_stream = Some(EventStream::start(
            Arc::clone(&self.session),
            &self.workspace_id,
            &pane_ids,
            tx,
        )?);
        self.event_live_since = Some(Instant::now());
        Ok(())
    }

    /// 事件订阅只需要还能 attach 的 pane scope。
    ///
    /// restore 失败的 pane 仍在 `pane.list` 里，但对它做
    /// `pane.agent_status_changed` scope 只会拖死整条订阅。
    fn attachable_herdr_panes(&self) -> Vec<String> {
        self.panes
            .iter()
            .filter(|pane| !self.pane_restore_errors.contains_key(&pane.id))
            .filter_map(|pane| self.pane_to_herdr_pane.get(&pane.id).cloned())
            .collect()
    }

    fn restart_event_stream(&mut self) {
        self.event_restart_pending = true;
        self.event_retry_at = None;
        self.start_pending_event_subscription();
    }

    fn start_pending_event_subscription(&mut self) {
        if self.event_start.is_some() || !self.event_restart_pending {
            return;
        }
        let Some(tx) = self.event_tx.clone() else {
            return;
        };
        self.event_restart_pending = false;
        let session = Arc::clone(&self.session);
        let workspace = self.workspace_id.clone();
        let panes = self.attachable_herdr_panes();
        let (result_tx, rx) = mpsc::channel();
        self.event_start = Some((self.lifecycle_generation, rx));
        std::thread::spawn(move || {
            let _ = result_tx.send(EventStream::start_with_resync(
                session, &workspace, &panes, tx, true,
            ));
        });
    }

    /// 事件订阅失败后的指数退避：250ms → 500ms → … → 10s。
    fn event_retry_delay(failures: u32) -> Duration {
        let shift = failures.saturating_sub(1).min(6);
        Duration::from_millis(250u64.saturating_mul(1u64 << shift)).min(Duration::from_secs(10))
    }

    fn drain_event_start(&mut self) {
        let Some((generation, rx)) = self.event_start.as_ref() else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(anyhow!("event subscription worker disconnected"))
            }
        };
        let current = *generation == self.lifecycle_generation;
        self.event_start = None;
        if current {
            match result {
                Ok(stream) => {
                    self.event_stream = Some(stream);
                    self.event_retry_at = None;
                    self.event_live_since = Some(Instant::now());
                }
                Err(error) => {
                    self.event_failures = self.event_failures.saturating_add(1);
                    let delay = Self::event_retry_delay(self.event_failures);
                    self.event_retry_at = Some(Instant::now() + delay);
                    self.event_restart_pending = true;
                    // 订阅不通时事件流不会再来拓扑变化：主动用 snapshot 校准，
                    // 否则一个已关闭的 pane 就能把 UI 永久钉在旧状态。
                    self.request_topology_refresh();
                    tracing::warn!(
                        target = "muxterm::herdr",
                        workspace = %self.workspace_id,
                        failures = self.event_failures,
                        retry_ms = delay.as_millis() as u64,
                        error = %format_args!("{error:#}"),
                        "重建 Herdr event subscription 失败（将退避重试）"
                    );
                }
            }
            // 成功时不立刻重新订阅（已有活的流）；失败时交给
            // maybe_retry_event_subscription 在退避到期后重试。
            if self.event_retry_at.is_none() {
                self.start_pending_event_subscription();
            }
        }
    }

    /// 退避到期后重新建立事件订阅。
    fn maybe_retry_event_subscription(&mut self, now: Instant) {
        if self.event_stream.is_some() || self.event_start.is_some() || !self.event_restart_pending
        {
            return;
        }
        if self.event_retry_at.is_some_and(|at| now < at) {
            return;
        }
        self.event_retry_at = None;
        self.start_pending_event_subscription();
    }

    fn request_topology_refresh(&mut self) {
        self.topology_refresh_due = true;
    }

    /// 事件流不可用（或显式请求）时，用权威 snapshot 校准拓扑。
    ///
    /// 订阅死亡后没有 pane.closed/tab.closed 可听；周期性快照是让
    /// 「本端已关闭、远端早已删掉」的 pane 消失的唯一可靠途径。
    fn maybe_refresh_topology(&mut self, now: Instant) {
        if self.status != BackendStatus::Connected {
            return;
        }
        if self.topology_probe.is_some() {
            // worker 卡在 channel open 上也必须能重新发一轮，否则一次网络
            // 抖动就把拓扑刷新永久堵死。
            if self
                .topology_probe_at
                .is_some_and(|at| now.duration_since(at) >= Duration::from_secs(10))
            {
                self.topology_probe = None;
            } else {
                return;
            }
        }
        let periodic = self.event_stream.is_none()
            && self.event_start.is_none()
            && self.topology_refresh_at.is_none_or(|at| now >= at);
        if !self.topology_refresh_due && !periodic {
            return;
        }
        self.topology_refresh_due = false;
        self.topology_refresh_at = Some(now + TOPOLOGY_REFRESH_INTERVAL);
        let session = Arc::clone(&self.session);
        let (tx, rx) = mpsc::channel();
        self.topology_probe = Some(rx);
        self.topology_probe_at = Some(now);
        std::thread::spawn(move || {
            let _ = tx.send(session.snapshot());
        });
    }

    fn drain_topology_probe(&mut self) {
        let Some(rx) = self.topology_probe.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(snapshot)) => {
                self.topology_probe = None;
                self.topology_probe_at = None;
                self.reconcile_snapshot(&snapshot, false);
            }
            Ok(Err(error)) => {
                self.topology_probe = None;
                self.topology_probe_at = None;
                tracing::warn!(
                    target = "muxterm::herdr",
                    workspace = %self.workspace_id,
                    error = %format_args!("{error:#}"),
                    "Herdr 拓扑快照刷新失败"
                );
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.topology_probe = None;
                self.topology_probe_at = None;
            }
        }
    }

    /// 初始化 stream channels（幂等）。
    fn ensure_stream_channels(&mut self) {
        if self.stream_tx.is_none() {
            let (tx, rx) = mpsc::channel::<PaneStreamEvent>();
            self.stream_tx = Some(tx);
            self.stream_rx = Some(rx);
        }
        if self.start_tx.is_none() {
            let (tx, rx) = mpsc::channel::<StreamStartResult>();
            self.start_tx = Some(tx);
            self.start_rx = Some(rx);
        }
    }

    /// 可见 tab 中已有本 pane allocation 的分屏各自持有 Control，保证
    /// 非焦点 pane 的 PTY 也能 resize；隐藏 tab/workspace 只 Observe。
    /// 首次 focus/mutation 的兼容路径仍须等 preferred size，不能以 80×24 接管。
    fn desired_mode_for(&self, pane: &PaneInfo) -> StreamMode {
        if !self.foreground {
            return StreamMode::Observe;
        }
        let has_pending_resize = self
            .stream_slots
            .get(&pane.id)
            .is_some_and(|slot| slot.pending_resize.is_some());
        if self.preferred_client_size.is_none() && !has_pending_resize {
            return StreamMode::Observe;
        }
        let focused = self
            .mutation_queue
            .in_flight()
            .and_then(|pending| pending.expected_focus.as_deref())
            .and_then(|expected| {
                self.panes.iter().find(|candidate| {
                    self.pane_to_herdr_pane
                        .get(&candidate.id)
                        .is_some_and(|wire| wire == expected)
                })
            })
            .or_else(|| {
                self.panes
                    .iter()
                    .find(|candidate| Some(candidate.id) == self.active_pane)
            });
        let visible_tab = focused.map(|focused| focused.tab).or(self.active_tab);
        if focused.is_some_and(|focused| focused.id == pane.id)
            || (visible_tab == Some(pane.tab) && self.pane_client_sizes.contains_key(&pane.id))
        {
            StreamMode::Control
        } else {
            StreamMode::Observe
        }
    }

    /// 为每个 pane 建 registry slot，但不启动异步 stream。
    ///
    /// attach 需要先把 `pane.read` 写入 seed_pending，再允许 worker 发出首个
    /// full frame；否则首帧可能在 seed 标记建立前到达并覆盖历史 Index。
    fn initialize_stream_slots(&mut self) {
        self.ensure_stream_channels();
        for pane in &self.panes {
            // restore 失败的 pane 没有 terminal，开流只会得到 not found。
            if self.pane_restore_errors.contains_key(&pane.id) {
                continue;
            }
            let Some(herdr_pane) = self.pane_to_herdr_pane.get(&pane.id).cloned() else {
                continue;
            };
            let mode = self.desired_mode_for(pane);
            self.stream_slots
                .entry(pane.id)
                .or_insert_with(|| PaneStreamSlot::new(pane.id, herdr_pane, mode))
                .desired_mode = mode;
        }
    }

    /// 唯一 mode transition 入口：先算全体 desired mode，再做最小变更。
    ///
    /// - 已关闭 pane：slot 直接 Stopped（旧事件不能再启动流）；
    /// - 新 pane：建 slot（`ensure_pane_initialized` 负责 seed/初始化）；
    /// - desired 与 actual 不同 → 先递增 generation、关旧流，再启动新流；
    /// - `SuppressedAfterTakeover` 的 pane effective 保持 Observe，不反抢；
    /// - `Degraded` 只由新用户 intent 重新武装（new_user_intent 会解除）。
    fn reconcile_stream_modes(&mut self) {
        let in_topology: HashSet<PaneId> = self.panes.iter().map(|p| p.id).collect();
        self.pane_client_sizes
            .retain(|pane, _| in_topology.contains(pane));
        self.stream_slots.retain(|pane, slot| {
            if !in_topology.contains(pane) {
                slot.state = SlotState::Stopped;
                slot.stream = None;
                slot.actual_mode = None;
                slot.drop_pending_input("pane-closed");
                false
            } else {
                true
            }
        });
        for pane in &self.panes {
            if self.pane_restore_errors.contains_key(&pane.id) {
                if let Some(slot) = self.stream_slots.get_mut(&pane.id) {
                    slot.state = SlotState::Absent;
                    slot.stream = None;
                    slot.actual_mode = None;
                    slot.drop_pending_input("restore-failed");
                }
                continue;
            }
            let Some(herdr_pane) = self.pane_to_herdr_pane.get(&pane.id).cloned() else {
                continue;
            };
            let mode = self.desired_mode_for(pane);
            let slot = self
                .stream_slots
                .entry(pane.id)
                .or_insert_with(|| PaneStreamSlot::new(pane.id, herdr_pane, mode));
            slot.desired_mode = mode;
        }

        let now = Instant::now();
        if let Some(cooldown) = self.stream_cooldown_until.filter(|until| now < *until) {
            // 传输层正在退避：建完 slot 就停，别把 50 个 pane 一起重新开流。
            // 但要开流的 pane 记成 `Backoff + retry_at=cooldown`，
            // `maybe_start_pending_retries` 会在冷却结束后拉起——否则一次
            // 冷却就把这些 pane 的流意图丢了（事件流也断时永远不恢复）。
            let panes: Vec<PaneId> = self.panes.iter().map(|pane| pane.id).collect();
            for pane in panes {
                if let Some(slot) = self.stream_slots.get_mut(&pane) {
                    if slot.state == SlotState::Absent {
                        slot.state = SlotState::Backoff;
                        slot.retry_at = Some(cooldown);
                        slot.transitions.push("defer:cooldown-reconcile".into());
                    }
                }
            }
            return;
        }
        let transitions: Vec<(PaneId, StreamMode, bool)> = self
            .panes
            .iter()
            .filter_map(|pane| {
                let slot = self.stream_slots.get(&pane.id)?;
                // restore 失败的 pane 永远不开流；等下一次快照把它清掉或
                // 恢复到有 terminal 的状态。
                if self.pane_restore_errors.contains_key(&pane.id) {
                    return None;
                }
                if slot.state == SlotState::Stopped
                    || slot.state == SlotState::Degraded
                    // Backoff 只能由 maybe_start_pending_retries 在 retry_at 到期后解除。
                    // 否则每次事件轮询都会绕开退避并为失败的 SSH socket 立即重开流。
                    || slot.state == SlotState::Backoff
                    || slot.has_inflight_start()
                {
                    return None;
                }
                let effective = if slot.control_rearm == ControlRearm::SuppressedAfterTakeover {
                    StreamMode::Observe
                } else {
                    slot.desired_mode
                };
                // 只有 Control 需要本 pane 的格子（Hello 会写远端 PTY 尺寸）。
                // Observe 不再被 awaiting_allocation 拦住：隐藏 tab 的 pane
                // 拿不到 ResizePane，但 Activity 仍要它的字节流。
                if slot.awaiting_allocation
                    && effective.is_control()
                    && !self.has_ui_allocation(pane.id)
                {
                    return None;
                }
                if slot.actual_mode == Some(effective) && slot.state == SlotState::Live {
                    return None;
                }
                // 隐 tab / 切走 Workspace：保持已 Live 的 Control 流。
                // 拆掉再 Observe→Control 会等下一帧 full，切回去整屏重绘。
                if slot.state == SlotState::Live
                    && slot.actual_mode == Some(StreamMode::Control)
                    && effective == StreamMode::Observe
                {
                    return None;
                }
                // 布局给非焦点 pane 建 Control 时不得沿用过去 focus 的接管许可。
                let takeover = effective == StreamMode::Control
                    && self.active_pane == Some(pane.id)
                    && slot.may_takeover();
                // 刚切进来的 tab：旧 allocation 不属于这个布局，Control Hello
                // 必须等 UI 重新量一次（或 lease 过期）。Observe 不受影响。
                if effective.is_control() && self.layout_settle_pending(pane.id) {
                    return None;
                }
                Some((pane.id, effective, takeover))
            })
            .collect();
        for (pane, mode, takeover) in transitions {
            self.start_stream_replacing(pane, mode, takeover);
        }
    }

    /// 首次开流是否还在等 UI 的窗口尺寸。只宽限一次：过点就按默认尺寸开。
    fn initial_grace_pending(&mut self) -> bool {
        match self.initial_grace_deadline {
            Some(deadline) => Instant::now() < deadline,
            None => {
                self.initial_grace_deadline = Some(Instant::now() + INITIAL_LAYOUT_GRACE);
                true
            }
        }
    }

    /// 刚切到可见 tab 的 pane 仍处于布局稳定期：它缓存的 allocation 是
    /// 上一个 tab 布局的格子，不能用来发 Control Hello。
    fn layout_settle_pending(&self, pane: PaneId) -> bool {
        self.layout_stale
            .get(&pane)
            .is_some_and(|at| at.elapsed() < LAYOUT_SETTLE)
    }

    /// 布局稳定期到期：清掉标记并重新评估。
    ///
    /// 没有新 allocation 也要能开流（pane 格子本来就没变时前端不会发
    /// ResizePane），否则切页后会一直停在旧像素。
    fn expire_layout_settle(&mut self, now: Instant) {
        if self.layout_stale.is_empty() {
            return;
        }
        let before = self.layout_stale.len();
        self.layout_stale
            .retain(|_, at| now.duration_since(*at) < LAYOUT_SETTLE);
        if self.layout_stale.len() == before {
            return;
        }
        for slot in self.stream_slots.values_mut() {
            if slot.awaiting_allocation {
                slot.awaiting_allocation = false;
            }
        }
        self.reconcile_stream_modes();
    }

    fn has_ui_allocation(&self, pane: PaneId) -> bool {
        self.pane_client_sizes.contains_key(&pane)
            || self
                .stream_slots
                .get(&pane)
                .is_some_and(|slot| slot.pending_resize.is_some())
    }

    fn replace_output(&mut self, pane: PaneId, bytes: &[u8]) {
        let buf = self.outputs.entry(pane).or_default();
        buf.clear();
        buf.append(bytes, MAX_PANE_OUTPUT_BYTES);
    }

    /// 递增 generation → 关旧流（Drop 发 Detach）→ 启动新流（async worker；
    /// 调用线程只登记 Starting）。generation 递增必须先于旧流 shutdown。
    fn start_stream_replacing(&mut self, pane: PaneId, mode: StreamMode, takeover: bool) {
        // restore 失败的 pane 只有占位记录，没有 terminal：重试多少次都是
        // `terminal ... not found`，而每次重试都会新建一条 SSH channel。
        if self.pane_restore_errors.contains_key(&pane) {
            if let Some(slot) = self.stream_slots.get_mut(&pane) {
                slot.state = SlotState::Absent;
                slot.stream = None;
                slot.actual_mode = None;
                slot.drop_pending_input("restore-failed");
            }
            return;
        }
        let never_started = self
            .stream_slots
            .get(&pane)
            .is_none_or(|slot| slot.generation == 0 && slot.actual_mode.is_none());
        // Control Hello 会把远端 PTY 改成 Hello 里的尺寸，所以必须等本 pane 的
        // 格子，不能用默认 80×24 开局重排远端 TUI。
        //
        // Observe 是只读画布，不会动远端尺寸：隐藏 tab 的 pane 永远拿不到
        // ResizePane（前端只给可见格子发），但 Activity/注意仍需它的字节流，
        // 所以 Observe 必须能先用 preferred/默认 viewport 开流；hello_client_size
        // 已经把窗口 preferred 插在 80×24 之前。
        // 还没有窗口 viewport（刚 attach）时再等一下 UI 的第一次 ResizeClient：
        // 先按 80×24 开流会白拿一整帧，随后还要按真实尺寸重排重发。
        if never_started && self.preferred_client_size.is_none() && self.initial_grace_pending() {
            return;
        }
        let needs_pane_grid = mode.is_control();
        // 刚切到可见 tab：缓存的格子属于旧布局，先等 UI 重新量（见
        // `layout_stale`）。拿旧格子发 Hello 会让远端 TUI 重排两次。
        let stale_layout = needs_pane_grid && self.layout_settle_pending(pane);
        if needs_pane_grid && (stale_layout || (never_started && !self.has_ui_allocation(pane))) {
            if let Some(slot) = self.stream_slots.get_mut(&pane) {
                if !slot.awaiting_allocation {
                    slot.awaiting_allocation = true;
                    tracing::debug!(
                        target = "muxterm::herdr",
                        pane = %pane,
                        "defer Control stream until this pane has a grid; skip 80x24 Hello"
                    );
                }
            }
            return;
        }
        // 传输层刚刚连续失败：整个 workspace 一起退避，别让每个 pane 各自
        // 锁步重试（一次 tab 切换就能再触发一轮 50 个 channel）。
        let now = Instant::now();
        if self.stream_cooldown_active(now) {
            if let Some(slot) = self.stream_slots.get_mut(&pane) {
                slot.state = SlotState::Backoff;
                slot.retry_at = self.stream_cooldown_until;
                slot.transitions.push("defer:cooldown".into());
            }
            return;
        }
        // 开流限流：多出来的请求排队，等前面握手完再起。
        if self.stream_starts_inflight >= MAX_CONCURRENT_STREAM_STARTS {
            self.queue_stream_start(pane, mode, takeover);
            return;
        }
        let Some(slot) = self.stream_slots.get_mut(&pane) else {
            return;
        };
        slot.generation = slot.generation.saturating_add(1);
        slot.awaiting_allocation = false;
        // 重开 Control/Observe 不会销毁前端 Surface。保留上一个 full 的
        // 指纹，首帧完全相同就不重复清屏重画；真正 resize 会单独使它失效。
        // Herdr 不保证新 observe/control 流会重发当前 mouse_capture。
        // 保留上一个已知模式，首帧必须重新交给 Surface；后续通知会覆盖它。
        slot.mouse_dirty = slot.pending_mouse.is_some();
        slot.stream = None;
        slot.actual_mode = None;
        slot.state = SlotState::Starting;
        slot.started_at = Some(Instant::now());
        slot.last_event_ordinal = 0;
        slot.last_frame_seq = None;
        slot.surface_baseline = SurfaceBaseline::AwaitingFull;
        slot.live_since = None;
        slot.pre_full.clear();
        slot.pre_full_bytes = 0;
        if mode.is_control() && takeover {
            slot.takeover_attempted = true;
        }
        let generation = slot.generation;
        let target = slot.target.clone();
        let (cols, rows) = self.hello_client_size(pane);
        let (Some(event_tx), Some(start_tx)) = (
            self.stream_tx.as_ref().cloned(),
            self.start_tx.as_ref().cloned(),
        ) else {
            return;
        };
        tracing::info!(
            target = "muxterm::herdr",
            workspace = %self.workspace_id,
            pane = %pane,
            herdr_pane = %target,
            generation = generation,
            mode = ?mode,
            takeover = takeover,
            cols,
            rows,
            "start pane stream"
        );
        if let Some(slot) = self.stream_slots.get_mut(&pane) {
            slot.transitions.push(format!(
                "start:mode={mode:?}:takeover={takeover}:gen={generation}"
            ));
        }
        ObserveStream::start_async(
            Arc::clone(&self.session),
            target,
            pane,
            generation,
            mode,
            takeover,
            cols,
            rows,
            event_tx,
            start_tx,
        );
        self.stream_starts_inflight += 1;
        self.stream_start_at = Some(now);
    }

    /// 排队一个 start：同一个 pane 只保留最后一次请求（mode/takeover 取最新）。
    ///
    /// Control 是用户正在看的 pane（Control Hello 会写远端 PTY 尺寸），
    /// 必须插到背景 Observe 前面：几十个 pane 的 workspace 里，可见 pane
    /// 不能排在 48 个后台流后面等好几秒。
    fn queue_stream_start(&mut self, pane: PaneId, mode: StreamMode, takeover: bool) {
        let existing = self
            .stream_start_queue
            .iter()
            .position(|(queued, _, _)| *queued == pane);
        if let Some(index) = existing {
            let mut entry = self.stream_start_queue.remove(index).expect("index");
            entry.1 = mode;
            entry.2 = takeover;
            if mode.is_control() {
                self.stream_start_queue.push_front(entry);
            } else {
                self.stream_start_queue
                    .insert(index.min(self.stream_start_queue.len()), entry);
            }
            return;
        }
        if mode.is_control() {
            self.stream_start_queue.push_front((pane, mode, takeover));
        } else {
            self.stream_start_queue.push_back((pane, mode, takeover));
        }
        if let Some(slot) = self.stream_slots.get_mut(&pane) {
            slot.transitions.push("queued:start".into());
        }
    }

    /// 有空位就起队首；没空位或冷却中就等下一 tick。
    fn pump_stream_start_queue(&mut self) {
        while self.stream_starts_inflight < MAX_CONCURRENT_STREAM_STARTS {
            if self.stream_cooldown_active(Instant::now()) {
                return;
            }
            let Some((pane, mode, takeover)) = self.stream_start_queue.pop_front() else {
                return;
            };
            self.start_stream_replacing(pane, mode, takeover);
        }
    }

    /// worker 卡死（既不 Started 也不 Failed）时不能把限流闸门永久堵死。
    fn pump_stream_start_queue_watchdog(&mut self, now: Instant) {
        if self.stream_starts_inflight == 0 {
            self.stream_start_at = None;
            return;
        }
        if self
            .stream_start_at
            .is_some_and(|at| now.duration_since(at) < STREAM_START_WATCHDOG)
        {
            return;
        }
        tracing::warn!(
            target = "muxterm::herdr",
            workspace = %self.workspace_id,
            inflight = self.stream_starts_inflight,
            "pane stream start 超时未回：重置限流闸门"
        );
        self.stream_starts_inflight = 0;
        self.stream_start_at = Some(now);
        self.pump_stream_start_queue();
    }

    /// 释放一个 start 名额（worker 有结果时调用）。
    fn release_stream_start(&mut self) {
        self.stream_starts_inflight = self.stream_starts_inflight.saturating_sub(1);
    }

    fn stream_cooldown_active(&self, now: Instant) -> bool {
        self.stream_cooldown_until.is_some_and(|until| now < until)
    }

    /// 连续失败：超过阈值就整块退避，指数增长、封顶。
    fn note_stream_start_failure(&mut self, now: Instant) {
        self.stream_start_failures = self.stream_start_failures.saturating_add(1);
        if self.stream_start_failures < STREAM_STORM_THRESHOLD {
            return;
        }
        let step = (self.stream_start_failures - STREAM_STORM_THRESHOLD) as usize;
        let delay = STREAM_STORM_BACKOFF_MS[step.min(STREAM_STORM_BACKOFF_MS.len() - 1)];
        self.stream_cooldown_until = Some(now + Duration::from_millis(delay));
        tracing::warn!(
            target = "muxterm::herdr",
            workspace = %self.workspace_id,
            failures = self.stream_start_failures,
            cooldown_ms = delay,
            "pane stream 连续失败：整个 workspace 一起退避"
        );
    }

    /// 一次成功就清掉风暴计数：传输恢复了。
    fn note_stream_start_success(&mut self) {
        self.stream_start_failures = 0;
        self.stream_cooldown_until = None;
    }

    /// 把产品焦点切到某 pane（本地 focus edge：新 control intent，可 takeover）。
    fn promote_focus_to(&mut self, pane: PaneId) {
        // 用户焦点意图 = 新权威：钉住该 pane（旧的 settle 钉作废），
        // 直到 TTL 到期或下一次焦点意图/新 mutation 派发。不能只清除：
        // 否则晚到旧快照会把焦点弹回上一个 pane（e2e 矩阵可见）。
        let tab = self
            .panes
            .iter()
            .find(|candidate| candidate.id == pane)
            .map(|candidate| candidate.tab);
        self.focus_pin = tab.map(|tab| FocusPin {
            tab,
            pane,
            until: Instant::now() + FOCUS_PIN_TTL,
        });
        if let Some(slot) = self.stream_slots.get_mut(&pane) {
            slot.new_user_intent(true);
            if slot.state == SlotState::Degraded {
                slot.state = SlotState::Absent;
                slot.retry_count = 0;
                slot.retry_at = None;
                slot.transitions.push("rearm:focus".into());
            }
        }
        self.reconcile_stream_modes();
    }

    /// 向 pane 写原始输入：当前 control Live 直接发；Starting/Backoff 期间按
    /// intent-bound 队列暂存（256 write/64 KiB）；无 control/被 suppression 时
    /// 建立新 intent（真实 input）并 promote 一次。
    fn send_control_input(&mut self, pane: PaneId, data: &[u8]) -> Result<()> {
        // 向非 active pane 写输入前，产品焦点必须先切到该 pane。
        if self.active_pane != Some(pane) {
            self.execute(&Task::SwitchPane { target: pane })?;
        }
        self.write_control_input_to(pane, data)
    }

    fn write_control_input_to(&mut self, pane: PaneId, data: &[u8]) -> Result<()> {
        let pane_size = self
            .pane_client_sizes
            .get(&pane)
            .copied()
            .or(self.preferred_client_size)
            .unwrap_or_else(|| {
                self.panes
                    .iter()
                    .find(|candidate| candidate.id == pane)
                    .filter(|candidate| candidate.cols >= 2 && candidate.rows >= 1)
                    .map(|candidate| (candidate.cols, candidate.rows))
                    .unwrap_or((DEFAULT_HERDR_COLS, DEFAULT_HERDR_ROWS))
            });
        if self.preferred_client_size.is_none() {
            self.preferred_client_size = Some(pane_size);
        }
        let needs_reconcile = {
            let Some(slot) = self.stream_slots.get_mut(&pane) else {
                return Err(anyhow!("pane {pane} 不存在"));
            };
            let queued = match (slot.state, slot.actual_mode, slot.control_rearm) {
                (SlotState::Live, Some(StreamMode::Control), _) => {
                    let stream = slot
                        .stream
                        .as_mut()
                        .ok_or_else(|| anyhow!("pane {pane} control stream 缺失"))?;
                    if !data.is_empty() {
                        let _timing = crate::performance::INPUT.enter();
                        stream.send_input(data)?;
                    }
                    return Ok(());
                }
                (SlotState::Starting | SlotState::Backoff, _, ControlRearm::Armed) => false,
                _ => {
                    // suppressed 或没有 control：真实 input 建立新 intent。
                    if slot.pending_resize.is_none() {
                        slot.pending_resize = Some(pane_size);
                    }
                    slot.new_user_intent(false);
                    if slot.state == SlotState::Degraded {
                        slot.state = SlotState::Absent;
                        slot.retry_count = 0;
                        slot.retry_at = None;
                        slot.transitions.push("rearm:input".into());
                    }
                    true
                }
            };
            if !data.is_empty() && slot.queue_input(data.to_vec()).is_err() {
                return Err(anyhow!(
                    "pane {pane} input 队列溢出（{INPUT_MAX_WRITES} write/{INPUT_MAX_BYTES} B）"
                ));
            }
            queued
        };
        if needs_reconcile {
            self.reconcile_stream_modes();
        }
        Ok(())
    }

    /// Hello / Observe viewport：pending resize → 本 pane allocation → 首次 fallback。
    /// 绝不用 snapshot split-cell rect（否则 htop 会锁在 76×12）。
    fn hello_client_size(&self, pane: PaneId) -> (u16, u16) {
        if let Some(slot) = self.stream_slots.get(&pane) {
            if let Some((cols, rows)) = slot.pending_resize {
                return normalize_pane_size(cols, rows, None);
            }
        }
        if let Some((cols, rows)) = self
            .pane_client_sizes
            .get(&pane)
            .copied()
            .or(self.preferred_client_size)
        {
            return normalize_pane_size(cols, rows, None);
        }
        (DEFAULT_HERDR_COLS, DEFAULT_HERDR_ROWS)
    }

    /// 窗口级 Hello 尺寸。
    ///
    /// 还没量过的 pane 用 preferred 做 Observe Hello。分屏子 pane 更矮；
    /// 若每次 ResizePane 都覆盖 preferred，下一个 pane 会锁在 12 行。
    /// 只有整窗变大，或这次尺寸来自当前 preferred 对应的那格（窗口在缩），
    /// 才更新。
    fn record_preferred_from_pane(&mut self, previous: Option<(u16, u16)>, next: (u16, u16)) {
        match self.preferred_client_size {
            None => self.preferred_client_size = Some(next),
            Some(current) if next.0 >= current.0 && next.1 >= current.1 => {
                self.preferred_client_size = Some(next);
            }
            Some(current) if previous == Some(current) || self.pane_client_sizes.len() <= 1 => {
                self.preferred_client_size = Some(next);
            }
            Some(_) => {}
        }
    }

    /// resize 发给 current control（PTY）与 Observe（client viewport）。
    /// Starting/Backoff 期间 latest-wins 暂存。
    /// 首次写入 preferred 后 reconcile，把 deferred Observe 升到 Control。
    fn resize_control_stream(&mut self, pane: PaneId, cols: u16, rows: u16) -> Result<()> {
        let first_preferred = self.preferred_client_size.is_none();
        let (cols, rows) = normalize_pane_size(cols, rows, None);
        // UI 刚给这个 pane 量了当前布局的格子：不再需要等布局稳定。
        self.layout_stale.remove(&pane);
        let previous_size = self.pane_client_sizes.insert(pane, (cols, rows));
        // 窗口格子给还没量过的新 pane 当 Hello。分屏子 pane 更矮，不能
        // 把 preferred 盖成 12 行，否则下一个 pane 的 Observe 也锁在半截。
        self.record_preferred_from_pane(previous_size, (cols, rows));
        let first_allocation = previous_size.is_none();
        // 视图格子变了之后 SwiftTerm 会 reflow，旧画面经常变成白屏。
        // 下一帧即使字节相同也必须再画一次，不能被指纹去重吃掉。
        if previous_size.is_some_and(|old| old != (cols, rows)) {
            if let Some(slot) = self.stream_slots.get_mut(&pane) {
                slot.last_full_fingerprint = None;
                slot.stale_repaint_count = 0;
                slot.stale_repaint_size = None;
            }
        }
        let Some(slot) = self.stream_slots.get_mut(&pane) else {
            if first_preferred || first_allocation {
                self.reconcile_stream_modes();
            }
            return Err(anyhow!("pane {pane} 不存在"));
        };
        let result = match (slot.state, slot.actual_mode) {
            (SlotState::Live, Some(StreamMode::Control | StreamMode::Observe)) => {
                let stream = slot
                    .stream
                    .as_mut()
                    .ok_or_else(|| anyhow!("pane {pane} stream 缺失"))?;
                stream.resize(cols, rows)
            }
            (SlotState::Starting | SlotState::Backoff, _) => {
                slot.pending_resize = Some((cols, rows));
                Ok(())
            }
            _ => {
                let needs_reconcile = self.active_pane == Some(pane) || first_allocation;
                slot.pending_resize = Some((cols, rows));
                if needs_reconcile {
                    // active pane 需要 control 才能收 PTY resize；无 intent 时
                    // open/activate 语义（takeover=false）启动即可。
                    // 先结束 slot 借用再 reconcile。
                    return self.resize_pending_then_reconcile(pane, cols, rows);
                }
                Ok(())
            }
        };
        if first_preferred || first_allocation {
            self.reconcile_stream_modes();
        }
        result
    }

    /// 记录 pending resize 后触发 reconcile（避免 &mut 借用与 &mut self 冲突）。
    fn resize_pending_then_reconcile(&mut self, pane: PaneId, cols: u16, rows: u16) -> Result<()> {
        if let Some(slot) = self.stream_slots.get_mut(&pane) {
            slot.pending_resize = Some((cols, rows));
        }
        self.reconcile_stream_modes();
        Ok(())
    }

    /// 取 stream 事件：generation/ordinal/seq 过滤 + 退避 + takeover suppression。
    fn drain_stream(&mut self) {
        let now = Instant::now();
        let mut pending_actions: Vec<(PaneId, SlotAction, String)> = Vec::new();
        // 循环里持着 self.stream_rx 的借用，不能直接调用 &mut self 方法；
        // 先记标记，循环结束再请求快照。
        let mut topology_refresh_requested = false;
        let Some(rx) = &self.stream_rx else {
            return;
        };
        while let Ok(event) = rx.try_recv() {
            match event {
                PaneStreamEvent::Frame {
                    pane,
                    generation,
                    event_ordinal,
                    wire_seq,
                    bytes,
                    width,
                    height,
                    full,
                } => {
                    let Some(slot) = self.stream_slots.get_mut(&pane) else {
                        continue;
                    };
                    if !slot.is_current(generation) || !slot.accept_ordinal(event_ordinal) {
                        continue;
                    }
                    let decision = slot.decide_frame(wire_seq, full);
                    match decision {
                        FrameDecision::DropDuplicate => continue,
                        FrameDecision::GapFailure => {
                            tracing::warn!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation = generation,
                                wire_seq = wire_seq,
                                last_seq = ?slot.last_frame_seq,
                                "diff wire seq gap：generation 有界失败"
                            );
                            slot.state = SlotState::Backoff;
                            slot.stream = None;
                            slot.actual_mode = None;
                            pending_actions.push((pane, SlotAction::Retry, "wire-seq gap".into()));
                            continue;
                        }
                        FrameDecision::GapFullBaseline => {
                            tracing::warn!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation = generation,
                                wire_seq = wire_seq,
                                "full frame gap：重建 baseline"
                            );
                        }
                        FrameDecision::Apply => {}
                    }
                    // ResizePane 已记录真实格子后，旧 Observe/Control 流仍可能
                    // 排着 resize 前的 full frame。不能把这帧的 80×24 再写回
                    // Surface，也不能用它完成新 generation 的 baseline。
                    if let Some(allocation) = self.pane_client_sizes.get(&pane).copied() {
                        let frame_size = normalize_pane_size(width, height, Some(allocation));
                        if frame_size != allocation {
                            // 80×24 / 高度 24 的 Hello 不能把已布局的 pane 缩回去。
                            // 真正的 TUI 帧只是慢了一拍：再要一次当前格子，否则
                            // SwiftTerm 已经按新格子清成背景，匹配帧再也画不上。
                            if full && !is_placeholder_client_frame(frame_size, allocation) {
                                note_stale_full_frame(slot, allocation);
                            }
                            tracing::debug!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation,
                                width,
                                height,
                                allocated_cols = allocation.0,
                                allocated_rows = allocation.1,
                                "drop stale Herdr frame after pane allocation"
                            );
                            continue;
                        }
                        if full {
                            slot.stale_repaint_count = 0;
                            slot.stale_repaint_size = None;
                        }
                    }
                    let synthetic_observe_frame = slot.stream.is_none()
                        && slot.state == SlotState::Live
                        && slot.actual_mode == Some(StreamMode::Observe);
                    if self.preferred_client_size.is_some() || synthetic_observe_frame {
                        if let Some(p) = self.panes.iter_mut().find(|p| p.id == pane) {
                            let prev = (p.cols, p.rows);
                            (p.cols, p.rows) =
                                normalize_pane_size(width, height, Some((p.cols, p.rows)));
                            self.frame_sizes.insert(pane, (p.cols, p.rows));
                            if (p.cols, p.rows) != prev {
                                Self::push_control(
                                    &mut self.events,
                                    ControlEvent::PaneResized {
                                        pane,
                                        cols: p.cols,
                                        rows: p.rows,
                                    },
                                );
                            }
                        }
                    }
                    if full {
                        let first_full = slot.surface_baseline == SurfaceBaseline::AwaitingFull;
                        // 只有 attach 种子（seed_pending）存在时，本 generation
                        // 首个 full（新 client 终端初始化）才保留旧 Index；否则
                        // full 直接替换当前帧（含 generation 切换后的新 full）。
                        let keep_seed = slot.seed_pending
                            && slot.surface_baseline == SurfaceBaseline::AwaitingFull;
                        slot.seed_pending = false;
                        slot.surface_baseline = SurfaceBaseline::Ready;
                        slot.live_since = Some(now);
                        if slot.actual_mode == Some(StreamMode::Control) && slot.stream.is_some() {
                            let scroll = std::mem::take(&mut slot.pending_scroll);
                            let pointer = slot.pending_scroll_pointer.take();
                            if scroll != 0 {
                                if let Some(stream) = slot.stream.as_mut() {
                                    if let Err(err) = stream.scroll_at(
                                        scroll,
                                        pointer.map(|(column, row, _)| (column, row)),
                                        pointer.map_or(0, |(_, _, modifiers)| modifiers),
                                    ) {
                                        tracing::warn!(pane = pane.0, error = %err, "pending scroll failed");
                                    }
                                }
                            }
                            let inputs: Vec<Vec<u8>> = slot.pending_input.drain(..).collect();
                            slot.pending_input_bytes = 0;
                            for data in inputs {
                                if let Some(stream) = slot.stream.as_mut() {
                                    if let Err(err) = stream.send_input(&data) {
                                        tracing::warn!(
                                            target = "muxterm::herdr",
                                            pane = pane.0,
                                            error = %err,
                                            "control full frame 后 input flush 失败"
                                        );
                                    }
                                }
                            }
                        }
                        let fingerprint = frame_fingerprint(&bytes, width, height);
                        if slot.last_full_fingerprint == Some(fingerprint) && !keep_seed {
                            continue;
                        }
                        slot.last_full_fingerprint = Some(fingerprint);
                        let index_snapshot = if keep_seed {
                            self.outputs.entry(pane).or_insert_with(|| {
                                let mut buf = CappedBytes::default();
                                buf.append(&bytes, MAX_PANE_OUTPUT_BYTES);
                                buf
                            });
                            // 追赶 full 之前缓存的严格连续增量。
                            match slot.take_catchup_after_full(wire_seq) {
                                Ok(catchup) => {
                                    for data in catchup {
                                        self.outputs
                                            .entry(pane)
                                            .or_default()
                                            .append(&data, MAX_PANE_OUTPUT_BYTES);
                                        Self::push_render(
                                            &mut self.events,
                                            RenderEvent::PaneOutput { pane, data },
                                        );
                                    }
                                }
                                Err(_) => {
                                    slot.state = SlotState::Backoff;
                                    slot.stream = None;
                                    slot.actual_mode = None;
                                    pending_actions.push((
                                        pane,
                                        SlotAction::Retry,
                                        "pre-full catchup gap".into(),
                                    ));
                                    continue;
                                }
                            }
                            // PaneFrame 会替换 Workspace 的 Surface/Index buffer；
                            // attach 的 pane.read 内容仍是搜索事实源，需在 full
                            // 之后再播种一次，不能让非活动 pane 的 baseline 抹掉
                            // 已存在的历史 token。
                            self.outputs.get(&pane).map(CappedBytes::to_vec)
                        } else {
                            {
                                let buf = self.outputs.entry(pane).or_default();
                                buf.clear();
                                buf.append(&bytes, MAX_PANE_OUTPUT_BYTES);
                            }
                            None
                        };
                        let frame_len = bytes.len();
                        Self::push_render(
                            &mut self.events,
                            RenderEvent::PaneFrame {
                                pane,
                                data: surface_blit(bytes),
                            },
                        );
                        if first_full {
                            tracing::info!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation,
                                wire_seq,
                                width,
                                height,
                                frame_len,
                                "first full frame delivered to Surface"
                            );
                        }
                        if let Some(data) = index_snapshot {
                            Self::push_render(
                                &mut self.events,
                                RenderEvent::PaneIndexSnapshot { pane, data },
                            );
                        }
                    } else if slot.surface_baseline == SurfaceBaseline::AwaitingFull {
                        // full 前 diff：不画进 Surface，只进有界队列。
                        if slot.queue_pre_full(wire_seq, bytes).is_err() {
                            tracing::warn!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation = generation,
                                "pre-full 队列溢出：generation 有界失败"
                            );
                            slot.state = SlotState::Backoff;
                            slot.stream = None;
                            slot.actual_mode = None;
                            pending_actions.push((
                                pane,
                                SlotAction::Retry,
                                "pre-full overflow".into(),
                            ));
                        }
                    } else {
                        // 这一份增量可能改变可见格子；下一次 full 即使与上一次
                        // full 字节相同，也必须覆盖它之后产生的内容。
                        slot.last_full_fingerprint = None;
                        self.outputs
                            .entry(pane)
                            .or_default()
                            .append(&bytes, MAX_PANE_OUTPUT_BYTES);
                        Self::push_render(
                            &mut self.events,
                            RenderEvent::PaneOutput {
                                pane,
                                data: surface_blit(bytes),
                            },
                        );
                    }
                }
                PaneStreamEvent::MouseCapture {
                    pane,
                    generation,
                    event_ordinal,
                    enabled,
                    sgr_pixels,
                } => {
                    let Some(slot) = self.stream_slots.get_mut(&pane) else {
                        continue;
                    };
                    if !slot.is_current(generation) || !slot.accept_ordinal(event_ordinal) {
                        continue;
                    }
                    // 第一帧之前的 MouseCapture 不能丢。Grok 启动时就开 1003，
                    // 丢掉之后 Surface 永远不进鼠标模式，只剩 ServerScroll 的滚轮。
                    slot.pending_mouse = Some((enabled, sgr_pixels));
                    slot.mouse_dirty = true;
                }
                PaneStreamEvent::Clipboard {
                    pane,
                    generation,
                    event_ordinal,
                    data,
                } => {
                    // 逐 pane 侧信道。v22 的官方服务通过单独的前台 shell
                    // endpoint 投递会话级复制，不把它伪装成当前 pane 的事件。
                    if self.session.wire_protocol() == 22 {
                        continue;
                    }
                    let Some(slot) = self.stream_slots.get_mut(&pane) else {
                        continue;
                    };
                    // 旧 generation 的流不能往当前剪贴板里写。
                    if !slot.is_current(generation) || !slot.accept_ordinal(event_ordinal) {
                        continue;
                    }
                    let Some(text) = crate::protocol::terminal::emulate::decode_clipboard_payload(
                        data.as_bytes(),
                    ) else {
                        continue;
                    };
                    Self::push_control(
                        &mut self.events,
                        ControlEvent::ClipboardWrite { pane, text },
                    );
                }
                PaneStreamEvent::KeyboardMode {
                    pane,
                    generation,
                    event_ordinal,
                    flags,
                    modify_other_keys_level,
                } => {
                    let Some(slot) = self.stream_slots.get_mut(&pane) else {
                        continue;
                    };
                    if !slot.is_current(generation) || !slot.accept_ordinal(event_ordinal) {
                        continue;
                    }
                    slot.keyboard_mode = Some((flags, modify_other_keys_level));
                    if Self::enhanced_keyboard_mode(slot.keyboard_mode) {
                        // 不进输入判断：只作诊断。应用要求 kitty /
                        // modifyOtherKeys 时，修饰键交给 Herdr 编码；可打印
                        // 字节与 Enter/Tab/退格仍与 legacy 一致。
                        tracing::debug!(
                            target = "muxterm::herdr",
                            workspace = %self.workspace_id,
                            pane = %pane,
                            flags,
                            modify_other_keys_level,
                            "pane negotiated an enhanced keyboard protocol"
                        );
                    }
                }
                PaneStreamEvent::Closed {
                    pane,
                    generation,
                    event_ordinal,
                    reason,
                } => {
                    let reason_str = reason.clone().unwrap_or_default();
                    let is_takeover = PaneStreamSlot::is_takeover(&reason_str);
                    let action = {
                        let Some(slot) = self.stream_slots.get_mut(&pane) else {
                            continue;
                        };
                        if !slot.is_current(generation) || !slot.accept_ordinal(event_ordinal) {
                            continue;
                        }
                        let action = classify_stream_end(slot, is_takeover, false);
                        slot.stream = None;
                        slot.actual_mode = None;
                        action
                    };
                    let target_missing = stream_end_target_missing(&reason_str);
                    if target_missing {
                        // 目标已不存在：先要一份权威快照，别按普通断线重连。
                        topology_refresh_requested = true;
                    }
                    if target_missing && self.pane_restore_errors.contains_key(&pane) {
                        if let Some(slot) = self.stream_slots.get_mut(&pane) {
                            slot.state = SlotState::Absent;
                            slot.drop_pending_input("restore-failed");
                            slot.transitions.push("stop:target-missing".into());
                        }
                        continue;
                    }
                    let Some(slot) = self.stream_slots.get_mut(&pane) else {
                        continue;
                    };
                    match action {
                        SlotAction::TakenOver => {
                            slot.control_rearm = ControlRearm::SuppressedAfterTakeover;
                            slot.drop_pending_input("takeover");
                            slot.transitions.push("taken-over:suppress".into());
                            tracing::warn!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation = generation,
                                reason = %reason_str,
                                "control stream taken over：suppression + 降 Observe"
                            );
                            pending_actions.push((pane, SlotAction::TakenOver, reason_str));
                        }
                        SlotAction::Retry => {
                            slot.state = SlotState::Backoff;
                            pending_actions.push((pane, SlotAction::Retry, reason_str));
                        }
                        SlotAction::Degrade => {
                            slot.state = SlotState::Degraded;
                            slot.drop_pending_input("degraded");
                            tracing::warn!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation = generation,
                                reason = %reason_str,
                                "stream 第五次重试失败：Degraded"
                            );
                        }
                        SlotAction::Stop => {
                            slot.state = SlotState::Absent;
                        }
                    }
                }
                PaneStreamEvent::Error {
                    pane,
                    generation,
                    event_ordinal,
                    message,
                } => {
                    let is_takeover = PaneStreamSlot::is_takeover(&message);
                    let action = {
                        let Some(slot) = self.stream_slots.get_mut(&pane) else {
                            continue;
                        };
                        if !slot.is_current(generation) || !slot.accept_ordinal(event_ordinal) {
                            continue;
                        }
                        let action = classify_stream_end(slot, is_takeover, false);
                        slot.stream = None;
                        slot.actual_mode = None;
                        action
                    };
                    let target_missing = stream_end_target_missing(&message);
                    if target_missing {
                        topology_refresh_requested = true;
                    }
                    if target_missing && self.pane_restore_errors.contains_key(&pane) {
                        if let Some(slot) = self.stream_slots.get_mut(&pane) {
                            slot.state = SlotState::Absent;
                            slot.drop_pending_input("restore-failed");
                            slot.transitions.push("stop:target-missing".into());
                        }
                        continue;
                    }
                    let Some(slot) = self.stream_slots.get_mut(&pane) else {
                        continue;
                    };
                    match action {
                        SlotAction::TakenOver => {
                            slot.control_rearm = ControlRearm::SuppressedAfterTakeover;
                            slot.drop_pending_input("takeover");
                            slot.transitions.push("taken-over:suppress".into());
                            tracing::warn!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation = generation,
                                error = %message,
                                "control stream taken over：suppression + 降 Observe"
                            );
                            pending_actions.push((pane, SlotAction::TakenOver, message));
                        }
                        SlotAction::Retry => {
                            slot.state = SlotState::Backoff;
                            pending_actions.push((pane, SlotAction::Retry, message));
                        }
                        SlotAction::Degrade => {
                            slot.state = SlotState::Degraded;
                            slot.drop_pending_input("degraded");
                            tracing::warn!(
                                target = "muxterm::herdr",
                                pane = %pane,
                                generation = generation,
                                error = %message,
                                "stream 第五次重试失败：Degraded"
                            );
                        }
                        SlotAction::Stop => {
                            slot.state = SlotState::Absent;
                        }
                    }
                }
            }
        }
        for (pane, action, reason) in pending_actions {
            let Some(slot) = self.stream_slots.get_mut(&pane) else {
                continue;
            };
            match action {
                SlotAction::Retry => {
                    // 普通故障：有界退避。
                    if slot.schedule_retry(now).is_none() {
                        slot.state = SlotState::Degraded;
                        slot.drop_pending_input("degraded");
                        tracing::warn!(
                            target = "muxterm::herdr",
                            pane = %pane,
                            reason = %reason,
                            "自动 retry 次数耗尽：Degraded"
                        );
                    } else {
                        slot.state = SlotState::Backoff;
                    }
                }
                SlotAction::TakenOver => {
                    // 降 Observe：不反抢；reconcile 会启动 Observe 流。
                    slot.state = SlotState::Absent;
                }
                _ => {}
            }
        }
        if topology_refresh_requested {
            self.request_topology_refresh();
        }
    }

    /// 处理 start worker 完成结果（generation-tagged）。
    fn drain_start_results(&mut self) {
        let Some(rx) = &self.start_rx else {
            return;
        };
        let results: Vec<StreamStartResult> = rx.try_iter().collect();
        let drained = !results.is_empty();
        for result in results {
            match result {
                StreamStartResult::Started {
                    pane,
                    generation,
                    stream,
                } => {
                    self.release_stream_start();
                    self.note_stream_start_success();
                    let Some(slot) = self.stream_slots.get_mut(&pane) else {
                        continue;
                    };
                    if !slot.is_current(generation) || slot.state != SlotState::Starting {
                        continue;
                    }
                    let mode = stream.mode();
                    tracing::info!(
                        target = "muxterm::herdr",
                        workspace = %self.workspace_id,
                        pane = %pane,
                        generation = generation,
                        mode = ?mode,
                        "pane stream started"
                    );
                    slot.stream = Some(stream);
                    slot.actual_mode = Some(mode);
                    slot.state = SlotState::Live;
                    // Control：PTY SIGWINCH；Observe：client viewport。两者都要
                    // flush pending_resize，否则 Hello 用默认尺寸后永远卡在小屏。
                    let resize = slot.pending_resize.take();
                    if let Some((cols, rows)) = resize {
                        if let Some(stream) = slot.stream.as_mut() {
                            if let Err(err) = stream.resize(cols, rows) {
                                tracing::warn!(
                                    target = "muxterm::herdr",
                                    pane = %pane,
                                    error = %err,
                                    "stream handshake 后 resize 失败"
                                );
                            }
                        }
                    }
                    // 握手完成后 Herdr 已可接收输入；首帧可能因远端绘制延迟。
                    // 输入不应等待 Surface 建立视觉基线。
                    if mode.is_control() {
                        let scroll = std::mem::take(&mut slot.pending_scroll);
                        let pointer = slot.pending_scroll_pointer.take();
                        if scroll != 0 {
                            if let Some(stream) = slot.stream.as_mut() {
                                if let Err(err) = stream.scroll_at(
                                    scroll,
                                    pointer.map(|(column, row, _)| (column, row)),
                                    pointer.map_or(0, |(_, _, modifiers)| modifiers),
                                ) {
                                    tracing::warn!(pane = pane.0, error = %err, "pending scroll failed");
                                }
                            }
                        }
                        let inputs: Vec<Vec<u8>> = slot.pending_input.drain(..).collect();
                        slot.pending_input_bytes = 0;
                        for data in inputs {
                            if let Some(stream) = slot.stream.as_mut() {
                                if let Err(err) = stream.send_input(&data) {
                                    tracing::warn!(
                                        target = "muxterm::herdr",
                                        pane = pane.0,
                                        error = %err,
                                        "control stream ready 后 input flush 失败"
                                    );
                                }
                            }
                        }
                    }
                }
                StreamStartResult::Failed {
                    pane,
                    generation,
                    message,
                } => {
                    self.release_stream_start();
                    let now = Instant::now();
                    // 风暴计数先记：连续失败会让整个 workspace 一起退避。
                    self.note_stream_start_failure(now);
                    let cooldown = self.stream_cooldown_until;
                    let Some(slot) = self.stream_slots.get_mut(&pane) else {
                        continue;
                    };
                    if !slot.is_current(generation) || slot.state != SlotState::Starting {
                        continue;
                    }
                    tracing::warn!(
                        target = "muxterm::herdr",
                        pane = %pane,
                        generation = generation,
                        error = %message,
                        "pane stream start 失败"
                    );
                    slot.state = SlotState::Backoff;
                    slot.actual_mode = None;
                    match slot.schedule_retry(now) {
                        Some(at) => {
                            // 传输层连续失败：per-pane 退避太小，等全局冷却。
                            if let Some(cooldown) = cooldown {
                                slot.retry_at = Some(at.max(cooldown));
                            }
                        }
                        None => {
                            slot.state = SlotState::Degraded;
                            slot.drop_pending_input("degraded");
                        }
                    }
                }
            }
        }
        if drained {
            // 有 worker 回来了：空位/冷却状态可能变了，补上排队的 start。
            self.pump_stream_start_queue();
        }
    }

    /// 每 poll tick：启动到期的自动 retry（含稳定窗口恢复预算）。
    fn maybe_start_pending_retries(&mut self, now: Instant) {
        // 冷却期由全局闸门统一放行，per-pane 的 retry_at 已经夹到冷却之后。
        if self.stream_cooldown_active(now) {
            return;
        }
        let due: Vec<PaneId> = self
            .stream_slots
            .iter()
            .filter(|(_, s)| {
                s.state == SlotState::Backoff && s.retry_at.is_some_and(|at| now >= at)
            })
            .map(|(p, _)| *p)
            .collect();
        for pane in due {
            let mode = {
                let slot = self.stream_slots.get_mut(&pane);
                let Some(slot) = slot else {
                    continue;
                };
                if slot.stable_window_elapsed(now) {
                    slot.reset_retry_budget();
                    slot.transitions.push("budget-reset:stable".into());
                }
                if slot.control_rearm == ControlRearm::SuppressedAfterTakeover {
                    StreamMode::Observe
                } else {
                    slot.desired_mode
                }
            };
            let takeover = mode.is_control() && {
                self.stream_slots
                    .get(&pane)
                    .is_some_and(|s| s.may_takeover())
            };
            self.start_stream_replacing(pane, mode, takeover);
        }
    }

    /// 每 poll tick：握手后仍未收到 full 的 Live 流必须重试，不能无限白屏。
    /// worker 连握手都没完成时沿用 Degraded 语义，保留旧像素。
    ///
    /// 用户正在看的 Control pane（active_pane）用更短阈值：它面上的旧像素
    /// 就是用户眼前的卡顿；hidden Observe 不值得为此多开订阅。
    fn degrade_stalled_streams(&mut self, now: Instant) {
        let active_pane = self.active_pane;
        let stalled: Vec<PaneId> = self
            .stream_slots
            .iter()
            .filter(|(pane, s)| {
                let deadline =
                    if active_pane == Some(**pane) && s.actual_mode == Some(StreamMode::Control) {
                        CONTROL_FULL_FRAME_DEADLINE
                    } else {
                        FULL_FRAME_DEADLINE
                    };
                matches!(s.state, SlotState::Starting | SlotState::Live)
                    && s.surface_baseline == SurfaceBaseline::AwaitingFull
                    && s.started_at
                        .is_some_and(|started| now.duration_since(started) >= deadline)
            })
            .map(|(p, _)| *p)
            .collect();
        for pane in stalled {
            if let Some(slot) = self.stream_slots.get_mut(&pane) {
                let handshake_complete = slot.state == SlotState::Live;
                slot.stream = None;
                slot.actual_mode = None;
                if handshake_complete && slot.schedule_retry(now).is_some() {
                    slot.state = SlotState::Backoff;
                    tracing::warn!(
                        target = "muxterm::herdr",
                        pane = %pane,
                        generation = slot.generation,
                        retry = slot.retry_count,
                        "握手后首个 full frame 超时：重新订阅，保留旧像素"
                    );
                } else {
                    slot.state = SlotState::Degraded;
                    slot.drop_pending_input("full-timeout");
                    tracing::warn!(
                        target = "muxterm::herdr",
                        pane = %pane,
                        generation = slot.generation,
                        "首个 full frame 超时：Degraded（保留旧像素）"
                    );
                }
            }
        }
    }

    /// 停止全部流（detach/shutdown/drop）。
    fn stop_all_streams(&mut self) {
        self.session_clipboard = None;
        self.input_writer = None;
        self.lifecycle_generation = self.lifecycle_generation.saturating_add(1);
        self.pending_index_seeds.clear();
        self.event_start = None;
        self.event_restart_pending = false;
        self.event_retry_at = None;
        self.event_failures = 0;
        self.event_live_since = None;
        self.topology_probe = None;
        self.topology_probe_at = None;
        self.topology_refresh_due = false;
        self.mutation_io = None;
        self.axis_resize_tx = None;
        self.axis_resize_rx = None;
        let cancelled: Vec<_> = self.mutation_queue.queue.drain(..).collect();
        for pending in cancelled {
            Self::push_control(
                &mut self.events,
                ControlEvent::MutationSettled {
                    operation_id: pending.mutation_id,
                    kind: pending.kind,
                    result: MutationResult::Failed {
                        stage: MutationStage::Dispatch,
                        reason: "runtime 已 detach/shutdown".into(),
                    },
                },
            );
        }
        self.stream_start_queue.clear();
        self.stream_starts_inflight = 0;
        self.stream_start_at = None;
        self.stream_start_failures = 0;
        self.stream_cooldown_until = None;
        for slot in self.stream_slots.values_mut() {
            slot.state = SlotState::Stopped;
            slot.stream = None;
            slot.actual_mode = None;
            slot.drop_pending_input("detach");
        }
        self.stream_tx = None;
        self.stream_rx = None;
        self.start_tx = None;
        self.start_rx = None;
    }

    fn drain_event_stream(&mut self) {
        let pending = self
            .event_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut dead = false;
        for event in pending {
            match event {
                EventStreamEvent::Snapshot { cause, snapshot } => {
                    tracing::trace!(
                        target = "muxterm::herdr",
                        workspace = %self.workspace_id,
                        event = ?cause,
                        "apply Herdr event snapshot"
                    );
                    // Workspace 命名是独立操作。关闭/聚焦 Tab 后的快照可能
                    // 带着活动 Tab 的派生 label；只有 workspace.renamed
                    // 才能覆盖 Workspace 名称。
                    self.reconcile_snapshot(&snapshot, cause == HerdrEventKind::WorkspaceRenamed);
                }
                EventStreamEvent::Layout(layout) => {
                    self.apply_layout_record(&layout, true);
                }
                EventStreamEvent::RefreshFailed(message) => {
                    // 订阅还活着。一次 session.snapshot 超时不能拆流，
                    // 否则 grok 启动那一波失败会把 poll 拖进重启。
                    tracing::warn!(
                        target = "muxterm::herdr",
                        workspace = %self.workspace_id,
                        error = %message,
                        "Herdr snapshot 刷新失败，保留 event 订阅"
                    );
                }
                EventStreamEvent::Closed => {
                    tracing::info!(
                        target = "muxterm::herdr",
                        workspace = %self.workspace_id,
                        "Herdr event subscription closed"
                    );
                    // 订阅已死：必须重建，否则 pane.agent_status_changed
                    // 等事件永久丢失（done/blocked 通知收不到）。
                    dead = true;
                }
                EventStreamEvent::Error(message) => {
                    tracing::warn!(
                        target = "muxterm::herdr",
                        workspace = %self.workspace_id,
                        error = %message,
                        "Herdr event subscription error"
                    );
                    dead = true;
                }
            }
        }
        if dead {
            self.event_stream = None;
            // 连续断开也要退避：SSH 抖动时立即重订阅会形成连接风暴。
            self.event_failures = self.event_failures.saturating_add(1);
            let delay = Self::event_retry_delay(self.event_failures);
            self.event_retry_at = Some(Instant::now() + delay);
            self.event_restart_pending = true;
            self.request_topology_refresh();
            tracing::warn!(
                target = "muxterm::herdr",
                workspace = %self.workspace_id,
                failures = self.event_failures,
                retry_ms = delay.as_millis() as u64,
                "Herdr event subscription 断开（将退避重连）"
            );
        }
    }

    /// Apply a post-connect session snapshot as a diff in the shared Runtime
    /// model. Structural events, titles, focus, layouts and full agent records
    /// all converge here; no Herdr event spelling escapes this module.
    fn reconcile_snapshot(&mut self, snap: &SessionSnapshot, update_workspace_name: bool) {
        let old_name = self.workspace_name.clone();
        let old_tabs: HashMap<TabId, TabInfo> =
            self.tabs.iter().cloned().map(|tab| (tab.id, tab)).collect();
        let old_panes: HashMap<PaneId, PaneInfo> = self
            .panes
            .iter()
            .cloned()
            .map(|pane| (pane.id, pane))
            .collect();
        let old_layouts = self.layouts.clone();
        let old_agents = self.agents.clone();
        let old_active_tab = self.active_tab;
        let old_active_pane = self.active_pane;

        if !snap
            .workspaces
            .iter()
            .any(|workspace| workspace.workspace_id == self.workspace_id)
        {
            for pane in old_agents.keys() {
                Self::push_signal(
                    &mut self.events,
                    RuntimeSignal::PaneAgentChanged {
                        pane: *pane,
                        agent: None,
                        initial: false,
                    },
                );
            }
            for pane in old_panes.keys() {
                Self::push_control(&mut self.events, ControlEvent::PaneClosed { pane: *pane });
            }
            for tab in old_tabs.keys() {
                Self::push_control(&mut self.events, ControlEvent::TabClosed { tab: *tab });
            }
            self.tabs.clear();
            self.panes.clear();
            self.layouts.clear();
            self.agents.clear();
            self.agent_versions.clear();
            self.outputs.clear();
            self.pane_pids.clear();
            self.herdr_tab_to_tab.clear();
            self.herdr_pane_to_pane.clear();
            self.tab_to_herdr_tab.clear();
            self.pane_to_herdr_pane.clear();
            self.pane_restore_errors.clear();
            self.active_tab = None;
            self.active_pane = None;
            self.stop_all_streams();
            self.restart_event_stream();
            return;
        }

        if !self.apply_snapshot_with_workspace_name(snap, false, update_workspace_name) {
            return;
        }

        let new_tabs: HashMap<TabId, TabInfo> =
            self.tabs.iter().cloned().map(|tab| (tab.id, tab)).collect();
        let new_panes: HashMap<PaneId, PaneInfo> = self
            .panes
            .iter()
            .cloned()
            .map(|pane| (pane.id, pane))
            .collect();
        let old_pane_ids = old_panes.keys().copied().collect::<HashSet<_>>();
        let new_pane_ids = new_panes.keys().copied().collect::<HashSet<_>>();

        if old_name != self.workspace_name {
            Self::push_control(
                &mut self.events,
                ControlEvent::WorkspaceRenamed {
                    name: self.workspace_name.clone(),
                },
            );
        }

        for pane in old_panes
            .keys()
            .filter(|pane| !new_panes.contains_key(pane))
        {
            Self::push_control(&mut self.events, ControlEvent::PaneClosed { pane: *pane });
        }
        for tab in old_tabs.keys().filter(|tab| !new_tabs.contains_key(tab)) {
            Self::push_control(&mut self.events, ControlEvent::TabClosed { tab: *tab });
        }
        for tab in self
            .tabs
            .iter()
            .filter(|tab| !old_tabs.contains_key(&tab.id))
        {
            Self::push_control(&mut self.events, ControlEvent::TabAdded { tab: tab.id });
        }
        for tab in &self.tabs {
            if let Some(old) = old_tabs.get(&tab.id) {
                if old.name != tab.name {
                    Self::push_control(
                        &mut self.events,
                        ControlEvent::TabRenamed {
                            tab: tab.id,
                            name: tab.name.clone(),
                        },
                    );
                }
            }
        }
        for pane in &self.panes {
            match old_panes.get(&pane.id) {
                None => Self::push_control(
                    &mut self.events,
                    ControlEvent::PaneAdded {
                        pane: pane.id,
                        tab: pane.tab,
                    },
                ),
                Some(old) if old.tab != pane.tab => {
                    Self::push_control(
                        &mut self.events,
                        ControlEvent::PaneClosed { pane: pane.id },
                    );
                    Self::push_control(
                        &mut self.events,
                        ControlEvent::PaneAdded {
                            pane: pane.id,
                            tab: pane.tab,
                        },
                    );
                }
                Some(old) => {
                    if old.title != pane.title {
                        Self::push_control(
                            &mut self.events,
                            ControlEvent::PaneTitleChanged {
                                pane: pane.id,
                                title: pane.title.clone(),
                            },
                        );
                    }
                    if old.cols != pane.cols || old.rows != pane.rows {
                        Self::push_control(
                            &mut self.events,
                            ControlEvent::PaneResized {
                                pane: pane.id,
                                cols: pane.cols,
                                rows: pane.rows,
                            },
                        );
                    }
                }
            }
        }
        for (tab, layout) in &self.layouts {
            if old_layouts.get(tab) != Some(layout) {
                Self::push_control(
                    &mut self.events,
                    ControlEvent::LayoutChanged {
                        tab: *tab,
                        layout: layout.clone(),
                    },
                );
            }
        }

        let all_agent_panes = old_agents
            .keys()
            .chain(self.agents.keys())
            .copied()
            .collect::<HashSet<_>>();
        for pane in all_agent_panes {
            if old_agents.get(&pane) != self.agents.get(&pane) {
                // Switching between a lifecycle hook and screen detection is a
                // new authority bootstrap, not a user-visible agent transition.
                // Herdr can briefly report Done while the detector settles to
                // Working; marking the handoff initial prevents that transient
                // state from generating a duplicate completion notification.
                let initial = agent_source_handoff_is_bootstrap(
                    old_agents
                        .get(&pane)
                        .map(|agent| agent.screen_detection_skipped),
                    self.agents
                        .get(&pane)
                        .map(|agent| agent.screen_detection_skipped),
                );
                Self::push_signal(
                    &mut self.events,
                    RuntimeSignal::PaneAgentChanged {
                        pane,
                        agent: self.agents.get(&pane).cloned().map(Box::new),
                        initial,
                    },
                );
            }
        }
        if old_active_tab != self.active_tab {
            if let Some(tab) = self.active_tab {
                Self::push_control(&mut self.events, ControlEvent::ActiveTabChanged { tab });
            }
        }
        if old_active_pane != self.active_pane {
            if let Some((tab, pane)) = self.active_tab.zip(self.active_pane) {
                Self::push_control(
                    &mut self.events,
                    ControlEvent::ActivePaneChanged { tab, pane },
                );
            }
        }

        self.outputs.retain(|pane, _| new_pane_ids.contains(pane));
        for pane in new_pane_ids.difference(&old_pane_ids).copied() {
            let Some(herdr_pane) = self.pane_to_herdr_pane.get(&pane).cloned() else {
                continue;
            };
            self.seed_new_pane_async(pane, &herdr_pane);
            // 新 pane 走统一 registry slot（W2）；mutation 收敛见 W5。
            let mode = self.desired_mode_for(
                self.panes
                    .iter()
                    .find(|candidate| candidate.id == pane)
                    .unwrap_or_else(|| panic!("新 pane {pane} 必须已在 panes 里")),
            );
            self.stream_slots
                .entry(pane)
                .or_insert_with(|| PaneStreamSlot::new(pane, herdr_pane, mode))
                .desired_mode = mode;
        }
        self.reconcile_stream_modes();
        if old_pane_ids != new_pane_ids {
            self.restart_event_stream();
        }
        // 晚到旧快照可能把焦点回退到 mutation 创建前：钉住 settled 焦点。
        self.enforce_focus_pin();
    }

    /// 幂等初始化一个新 pane（W5：所有发现新 pane 的入口都走这里）。
    ///
    /// 1. 建/复用 Herdr id ↔ 产品 PaneId 映射；
    /// 2. 建/更新 PaneInfo 与 Layout 关系；
    /// 3. 建 registry slot（存在则 reconcile，不重复 push）；
    /// 4. 为 Index 请求一次 seed（重复结果按 generation/初始化状态去重）；
    /// 5. 更新 event subscription 的 pane scope；
    /// 6. 仅在产品状态确实首次出现时发 PaneAdded。
    fn ensure_pane_initialized(&mut self, herdr_pane: &str, tab: TabId) -> PaneId {
        let pane = if let Some(existing) = self.herdr_pane_to_pane.get(herdr_pane) {
            *existing
        } else {
            let id = PaneId(numeric_suffix(herdr_pane));
            self.herdr_pane_to_pane.insert(herdr_pane.to_string(), id);
            self.pane_to_herdr_pane.insert(id, herdr_pane.to_string());
            id
        };
        if !self.panes.iter().any(|p| p.id == pane) {
            self.panes.push(PaneInfo {
                id: pane,
                tab,
                active: false,
                title: "herdr".into(),
                cols: 80,
                rows: 24,
            });
            Self::push_control(&mut self.events, ControlEvent::PaneAdded { pane, tab });
        }
        let mode = self.desired_mode_for(
            self.panes
                .iter()
                .find(|candidate| candidate.id == pane)
                .unwrap_or_else(|| panic!("新 pane {pane} 必须已在 panes 里")),
        );
        self.stream_slots
            .entry(pane)
            .or_insert_with(|| PaneStreamSlot::new(pane, herdr_pane.to_string(), mode))
            .desired_mode = mode;
        self.seed_new_pane_async(pane, herdr_pane);
        pane
    }

    /// 派发队头 mutation：记录 dispatch-time baseline 后发 socket 请求。
    /// 返回 Err 表示派发失败（settle 为 Failed）。
    fn dispatch_next_mutation(&mut self, now: Instant) -> Result<()> {
        // 新 mutation 派发 = 新权威意图：旧 settle 焦点钉作废，
        // 本 mutation 的 settle 会重新钉住（否则旧钉会把下一轮
        // mutation 的收敛焦点钳回上一个 pane，5 秒内永不收敛）。
        self.clear_focus_pin();
        let tabs: HashSet<String> = self
            .tabs
            .iter()
            .filter_map(|t| self.tab_to_herdr_tab.get(&t.id).cloned())
            .collect();
        let panes: HashSet<String> = self
            .panes
            .iter()
            .filter_map(|p| self.pane_to_herdr_pane.get(&p.id).cloned())
            .collect();
        // 必须在**队列里的真实项**上写 dispatched_at，再快照派发参数；
        // 不能 clone 后只标记副本（副本不写回 -> has_in_flight 永远 false，
        // 同一 mutation 每个 tick 重复派发，服务端会创建重复 tab）。
        let (operation_id, kind, new_tab_name, target_pane, split_dir, workdir) = {
            let Some(head) = self.mutation_queue.head_mut() else {
                return Ok(());
            };
            if head.dispatched_at.is_some() {
                return Ok(());
            }
            head.mark_dispatched(self.lifecycle_generation, tabs, panes, now);
            (
                head.mutation_id,
                head.kind,
                head.new_tab_name.clone(),
                head.target_pane.clone(),
                head.split_dir,
                head.workdir.clone(),
            )
        };
        let session = Arc::clone(&self.session);
        let workspace_id = self.workspace_id.clone();
        // NewTab 的目录在派发时才算：请求值不可用时回退到**当下**已知的
        // workspace 目录（后到的 worktree checkout 也算），不能把入队时的
        // 快照写死。
        let workspace_cwd = self.workspace_default_cwd.clone();
        let (tx, receiver) = mpsc::channel();
        self.mutation_io = Some(PendingMutationIo {
            operation_id,
            generation: self.lifecycle_generation,
            is_probe: false,
            started_at: Instant::now(),
            receiver,
        });
        std::thread::spawn(move || {
            let result = (|| -> Result<MutationIoValue> {
                let remote_home = session.target_home();
                let result = match kind {
                    MutationKind::NewTab => session.call(
                        "tab.create",
                        new_tab_params(
                            &workspace_id,
                            new_tab_name.as_deref(),
                            new_tab_cwd(
                                workdir.as_deref(),
                                workspace_cwd.as_deref(),
                                session.is_ssh(),
                                remote_home.as_deref(),
                            )
                            .as_deref(),
                            session.is_ssh(),
                            session.process_utf8_locale(),
                            remote_home.as_deref(),
                        ),
                    ),
                    MutationKind::SplitPane => {
                        let target = target_pane
                            .clone()
                            .ok_or_else(|| anyhow!("SplitPane 缺 target pane"))?;
                        let direction = match split_dir {
                            Some(SplitDir::Horizontal) => "right",
                            Some(SplitDir::Vertical) => "down",
                            None => return Err(anyhow!("SplitPane 缺 direction")),
                        };
                        let cwd = workdir.as_deref().and_then(|raw| {
                            herdr_launch_directory(raw, session.is_ssh(), remote_home.as_deref())
                        });
                        let params = split_pane_params(
                            &workspace_id,
                            &target,
                            direction,
                            cwd.as_deref(),
                            session.process_utf8_locale(),
                        );
                        session.call("pane.split", params)
                    }
                };
                let value = result?;
                // 创建和聚焦属于同一个远端操作，均不得阻塞事件泵。
                if kind == MutationKind::SplitPane {
                    if let Some(pane) = value
                        .get("pane")
                        .and_then(|p| p.get("pane_id"))
                        .and_then(serde_json::Value::as_str)
                    {
                        session.call("pane.focus", serde_json::json!({ "pane_id": pane }))?;
                    }
                }
                Ok(MutationIoValue::Dispatched(value))
            })();
            let _ = tx.send(result);
        });
        tracing::info!(
            target = "muxterm::herdr",
            workspace = %self.workspace_id,
            operation_id,
            kind = ?kind,
            "Herdr mutation 已派发（等待权威收敛）"
        );
        Ok(())
    }

    fn apply_mutation_dispatch_result(
        &mut self,
        operation_id: u64,
        kind: MutationKind,
        result: Result<serde_json::Value>,
    ) -> Result<()> {
        match result {
            Ok(value) => {
                tracing::info!(
                    target = "muxterm::herdr",
                    workspace = %self.workspace_id,
                    operation_id,
                    kind = ?kind,
                    "Herdr mutation 远端已接受"
                );
                // 响应只填 expected ids，不直接推最终拓扑。
                if let Some(head) = self.mutation_queue.head_mut() {
                    if head.mutation_id == operation_id {
                        if let Some(tab_id) = value
                            .get("tab")
                            .and_then(|t| t.get("tab_id"))
                            .and_then(serde_json::Value::as_str)
                        {
                            head.expected_tab = Some(tab_id.to_string());
                        }
                        if let Some(pane_id) = value
                            .get("pane")
                            .and_then(|p| p.get("pane_id"))
                            .and_then(serde_json::Value::as_str)
                        {
                            head.expected_pane = Some(pane_id.to_string());
                        }
                        if let Some(pane_id) = value
                            .get("root_pane")
                            .and_then(|p| p.get("pane_id"))
                            .and_then(serde_json::Value::as_str)
                        {
                            head.expected_pane = Some(pane_id.to_string());
                        }
                        // pane.split 响应通常不带 tab 字段：created pane 必然属于
                        // 入队时记录的 target_tab（§6.1/§6.4）。
                        if kind == MutationKind::SplitPane && head.expected_tab.is_none() {
                            head.expected_tab = head.target_tab.clone();
                        }
                        // `expected_focus` is the wire-level pane identity
                        // whose stream must become Control before snapshot
                        // reconciliation.  Both tab.create and pane.split
                        // return (or expose) the newly created root pane.
                        head.expected_focus = head.expected_pane.clone();
                    }
                }
                // 派发即钉住期望焦点：mutation 窗口内（settle 前）reader 晚到
                // 旧快照若把 active 弹回旧 pane，desired_mode 会在 Control/
                // Observe 间反复横跳，reconcile 不断 restart 流（generation
                // 递增、AwaitingFull 重置），5 秒内永远到不了 Ready。
                // 产品 id 用 bijective 解码直接算（拓扑里可能还没映射）。
                if let Some(head) = self.mutation_queue.in_flight() {
                    if head.mutation_id == operation_id {
                        if let (Some(tab_id), Some(pane_id)) =
                            (&head.expected_tab, &head.expected_pane)
                        {
                            let tab = TabId(numeric_suffix(tab_id));
                            let pane = PaneId(numeric_suffix(pane_id));
                            self.focus_pin = Some(FocusPin {
                                tab,
                                pane,
                                until: Instant::now() + FOCUS_PIN_TTL,
                            });
                            self.snapshot_active.insert(tab, pane);
                        }
                    }
                }
                Ok(())
            }
            Err(err) => {
                self.settle_mutation(
                    operation_id,
                    kind,
                    MutationResult::Failed {
                        stage: MutationStage::Dispatch,
                        reason: format!("{err:#}"),
                    },
                );
                Err(err)
            }
        }
    }

    /// 发送一次 MutationSettled（同一 operation 恰好一次）并弹出队头。
    fn settle_mutation(&mut self, operation_id: u64, kind: MutationKind, result: MutationResult) {
        // Completed 即权威终态（§6.4）：钉住新 pane 焦点，防止 reader 晚到
        // 的旧快照把焦点回退到创建前（事件通道与 mutation 探针无序）。
        if result == MutationResult::Completed {
            if let Some(head) = self.mutation_queue.in_flight() {
                if let (Some(tab_id), Some(pane_id)) = (&head.expected_tab, &head.expected_pane) {
                    if let (Some(tab), Some(pane)) = (
                        self.herdr_tab_to_tab.get(tab_id).copied(),
                        self.herdr_pane_to_pane.get(pane_id).copied(),
                    ) {
                        self.focus_pin = Some(FocusPin {
                            tab,
                            pane,
                            until: Instant::now() + FOCUS_PIN_TTL,
                        });
                        self.snapshot_active.insert(tab, pane);
                    }
                }
            }
        }
        Self::push_control(
            &mut self.events,
            ControlEvent::MutationSettled {
                operation_id,
                kind,
                result: result.clone(),
            },
        );
        if let MutationResult::Failed { stage, reason } = &result {
            tracing::warn!(
                target = "muxterm::herdr",
                workspace = %self.workspace_id,
                operation_id,
                kind = ?kind,
                stage = ?stage,
                reason = %reason,
                "Herdr mutation 未完成"
            );
        }
        self.mutation_queue.pop_head();
    }

    /// 用户显式焦点意图（切 pane/tab、焦点提升）：立即清除 settle 焦点钉，
    /// 新意图是权威，不能被钉住窗口挡住。
    fn clear_focus_pin(&mut self) {
        self.focus_pin = None;
    }

    /// 钉住窗口内，把焦点钉回 settled 的 pane（旧快照晚到不得回退）。
    fn enforce_focus_pin(&mut self) {
        let Some(pin) = self.focus_pin else {
            return;
        };
        if Instant::now() >= pin.until {
            self.focus_pin = None;
            return;
        }
        let pane_alive = self.panes.iter().any(|pane| pane.id == pin.pane);
        if !pane_alive {
            self.focus_pin = None;
            return;
        }
        if self.active_tab != Some(pin.tab) || self.active_pane != Some(pin.pane) {
            self.active_tab = Some(pin.tab);
            self.active_pane = Some(pin.pane);
            for pane in &mut self.panes {
                pane.active = pane.id == pin.pane;
            }
            if let Some(layout) = self.layouts.get_mut(&pin.tab) {
                layout.active = pin.pane;
            }
        }
    }

    /// 当前生效的焦点钉（未过期且 pane 仍在拓扑）；None = 无钉。
    fn pinned_focus(&self) -> Option<(TabId, PaneId)> {
        let pin = self.focus_pin?;
        if Instant::now() >= pin.until {
            return None;
        }
        if !self.panes.iter().any(|pane| pane.id == pin.pane) {
            return None;
        }
        Some((pin.tab, pin.pane))
    }

    /// Resolve the in-flight mutation's expected wire pane once a snapshot has
    /// installed its product mapping.  This is intentionally separate from
    /// `pinned_focus`: before the new pane appears, the focus pin cannot be
    /// considered alive, but the mutation intent still controls stream modes.
    fn pending_expected_focus(&self) -> Option<(TabId, PaneId)> {
        let expected = self
            .mutation_queue
            .in_flight()
            .and_then(|pending| pending.expected_focus.as_ref())?;
        let pane = self.herdr_pane_to_pane.get(expected).copied()?;
        let tab = self
            .panes
            .iter()
            .find(|candidate| candidate.id == pane)?
            .tab;
        Some((tab, pane))
    }

    /// 检查队头 mutation 是否已权威收敛（§6.4 完成条件）。
    fn mutation_converged(&self, pending: &PendingMutation) -> bool {
        let Some(expected_tab) = &pending.expected_tab else {
            return false;
        };
        let Some(expected_pane) = &pending.expected_pane else {
            return false;
        };
        // snapshot 已包含 created tab/root pane。
        if !self.herdr_tab_to_tab.contains_key(expected_tab) {
            return false;
        }
        if !self.herdr_pane_to_pane.contains_key(expected_pane) {
            return false;
        }
        // 新 pane 的 registry slot 必须 Live 且 full baseline Ready。
        let Some(pane) = self.herdr_pane_to_pane.get(expected_pane) else {
            return false;
        };
        let Some(slot) = self.stream_slots.get(pane) else {
            return false;
        };
        if slot.state != SlotState::Live || slot.surface_baseline != SurfaceBaseline::Ready {
            return false;
        }
        // Herdr active tab/focused pane 与产品 active 一致。
        let Some(tab) = self.herdr_tab_to_tab.get(expected_tab) else {
            return false;
        };
        if self.active_tab != Some(*tab) || self.active_pane != Some(*pane) {
            return false;
        }
        // layout 的 active 也一致。
        if self.layouts.get(tab).map(|l| l.active).unwrap_or(PaneId(0)) != *pane {
            return false;
        }
        true
    }

    fn drain_mutation_io(&mut self) {
        let Some(pending) = self.mutation_io.as_ref() else {
            return;
        };
        let result = match pending.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow!("mutation worker disconnected")),
        };
        let pending = self.mutation_io.take().unwrap();
        let Some(head) = self.mutation_queue.in_flight() else {
            return;
        };
        if pending.generation != self.lifecycle_generation
            || head.mutation_id != pending.operation_id
        {
            return;
        }
        let kind = head.kind;
        match result {
            Ok(MutationIoValue::Dispatched(value)) => {
                let _ = self.apply_mutation_dispatch_result(pending.operation_id, kind, Ok(value));
            }
            Ok(MutationIoValue::Snapshot(snapshot)) => self.reconcile_snapshot(&snapshot, false),
            Err(error) => {
                if !pending.is_probe {
                    let _ =
                        self.apply_mutation_dispatch_result(pending.operation_id, kind, Err(error));
                } else {
                    tracing::warn!(%error, "Herdr mutation snapshot probe failed");
                }
            }
        }
    }

    /// 每 poll tick 驱动 mutation 队列：派发 → probe → 收敛 → settle。
    fn tick_mutations(&mut self, now: Instant) {
        // detach/shutdown 后：清空队列并丢弃晚到结果。
        if self.status != BackendStatus::Connected {
            if !self.mutation_queue.queue.is_empty() {
                let drained: Vec<PendingMutation> = self.mutation_queue.queue.drain(..).collect();
                for pending in drained {
                    Self::push_control(
                        &mut self.events,
                        ControlEvent::MutationSettled {
                            operation_id: pending.mutation_id,
                            kind: pending.kind,
                            result: MutationResult::Failed {
                                stage: MutationStage::Dispatch,
                                reason: "runtime 已 detach/shutdown".into(),
                            },
                        },
                    );
                }
            }
            return;
        }
        self.drain_mutation_io();
        // worker 卡死兜底：释放 mutation_io，否则队列永远无法前进。
        if self.mutation_io.as_ref().is_some_and(|io| {
            let too_old = now.duration_since(io.started_at) >= MUTATION_IO_WATCHDOG;
            let orphaned = self
                .mutation_queue
                .in_flight()
                .is_none_or(|head| head.mutation_id != io.operation_id);
            too_old || orphaned
        }) {
            let io = self.mutation_io.take().expect("checked above");
            tracing::warn!(
                target = "muxterm::herdr",
                workspace = %self.workspace_id,
                operation_id = io.operation_id,
                is_probe = io.is_probe,
                waited_ms = now.duration_since(io.started_at).as_millis() as u64,
                "Herdr mutation worker 超时/已失效，释放队列闸门"
            );
            self.request_topology_refresh();
        }
        // 上一请求即使超时也要等 worker 退出，避免堆积后台请求。
        if self.mutation_io.is_none()
            && !self.mutation_queue.has_in_flight()
            && self.mutation_queue.has_pending()
        {
            if let Err(err) = self.dispatch_next_mutation(now) {
                tracing::warn!(
                    target = "muxterm::herdr",
                    error = %format_args!("{err:#}"),
                    "mutation 派发失败（已 settle Failed）"
                );
            }
        }
        let Some(pending) = self.mutation_queue.in_flight().cloned() else {
            return;
        };
        let operation_id = pending.mutation_id;
        let kind = pending.kind;
        // 端到端 deadline 到期：唯一一次阶段化失败。
        if pending.expired(now) {
            self.settle_mutation(
                operation_id,
                kind,
                MutationResult::Failed {
                    stage: MutationStage::AuthorityConvergence,
                    reason: "5 秒内未权威收敛".into(),
                },
            );
            return;
        }
        // 权威收敛：Completed。
        if self.mutation_converged(&pending) {
            self.settle_mutation(operation_id, kind, MutationResult::Completed);
            return;
        }
        // probe：到点请求 snapshot refresh（至多一个 in-flight probe）。
        let probe_due = self.mutation_queue.in_flight().is_some_and(|head| {
            head.next_probe_at
                .is_some_and(|at| now >= at && !head.probe_in_flight(now))
        });
        if probe_due && self.mutation_io.is_none() {
            let session = Arc::clone(&self.session);
            let (tx, receiver) = mpsc::channel();
            self.mutation_io = Some(PendingMutationIo {
                operation_id,
                generation: self.lifecycle_generation,
                is_probe: true,
                started_at: Instant::now(),
                receiver,
            });
            std::thread::spawn(move || {
                let _ = tx.send(session.snapshot().map(MutationIoValue::Snapshot));
            });
            if let Some(head) = self.mutation_queue.head_mut() {
                // probe 序列耗尽（advance 返回 None）时清空 next_probe_at，
                // 之后只等 deadline 到期统一失败。
                if head.advance_probe(now).is_none() {
                    head.next_probe_at = None;
                }
            }
        }
    }

    /// `Task::WriteRaw` 的字节按语义分类：编辑键走 `pane.send_keys`，文本/CSI
    /// 走 `pane.send_text`，两者都在同一个 API socket 上按顺序执行。
    /// 能原样写进 PTY 的纯文本：不含控制字符、不是转义序列、不是整段粘贴。
    ///
    /// 换行必须排除：`\r` 会立刻执行命令，粘贴要走 bracketed paste；
    /// 制表符排序交给 RPC 路径，保持 `send_keys` 的 tab 语义。
    fn raw_text(data: &[u8]) -> bool {
        !data.is_empty()
            && data.len() <= 1024
            && data
                .iter()
                .all(|byte| (0x20..=0x7e).contains(byte) || *byte >= 0x80)
    }

    /// 单次按键产生的、任何键盘协议下字节都相同的按键。
    ///
    /// 回车 `\r`、Tab `\t`、退格 `0x7f`：kitty / modifyOtherKeys 也不改它们。
    /// 只接受长度 1：`"cmd\r"` 这种带换行的整段输入必须走 `send_text`，
    /// 否则会在 bracketed paste 之外直接执行。
    fn raw_single_key(data: &[u8]) -> bool {
        matches!(data, [b'\r'] | [b'\t'] | [0x7f])
    }

    /// 应用是否协商了增强键盘协议（kitty / modifyOtherKeys）。
    ///
    /// 仅用于诊断：记录哪个 pane 要了 CSI 编码。输入快路不看它，因为这些
    /// 协议只改修饰键，不改可打印字节。
    fn enhanced_keyboard_mode(mode: Option<(u16, u8)>) -> bool {
        mode.is_some_and(|(flags, level)| flags != 0 || level != 0)
    }

    fn write_raw_plan(data: &[u8]) -> Option<ApiInput> {
        if let Some(keys) = Self::protocol_keys(data) {
            return Some(ApiInput::Keys(keys));
        }
        std::str::from_utf8(data)
            .ok()
            .filter(|text| !text.is_empty())
            .map(|text| ApiInput::Text(text.to_owned()))
    }

    /// 编辑键交给 `pane.send_keys`，其余字节仍走 raw text。
    ///
    /// Herdr VT 会跟 shell 协商 kitty / modifyOtherKeys。控制流把 `0x05`
    /// 原样写进 PTY 时，shell 把它回显成 `^E`，行编辑不认。tmux 没有这层
    /// 协商，`send-keys -H` 的同一个字节就能用。这里只翻译纯控制字节
    /// （Ctrl-A/E/P/N、Tab、Enter、Esc、Backspace、Alt+字符），粘贴和 CSI 保持原样。
    fn protocol_keys(data: &[u8]) -> Option<Vec<String>> {
        if data.is_empty() || data.len() > 32 {
            return None;
        }
        // Alt+X：前端把 Meta 前缀编成 ESC + 字符（macOS 的 Option 也走这条）。
        // CSI / SS3 以 `ESC [` / `ESC O` 开头；大写的 ESC+X 保留原字节，
        // 让 shell 自己处理 meta-shift。
        if let [0x1b, second] = data {
            if second.is_ascii_lowercase() || second.is_ascii_digit() {
                return Some(vec![format!("alt+{}", *second as char)]);
            }
        }
        let mut keys = Vec::with_capacity(data.len());
        for &byte in data {
            keys.push(Self::protocol_key_byte(byte)?);
        }
        Some(keys)
    }

    fn protocol_key_byte(byte: u8) -> Option<String> {
        match byte {
            0x09 => Some("tab".into()),
            0x0d => Some("enter".into()),
            0x08 | 0x7f => Some("backspace".into()),
            0x1b => Some("esc".into()),
            0x01..=0x1a => {
                let letter = (b'a' + byte - 1) as char;
                Some(format!("ctrl+{letter}"))
            }
            _ => None,
        }
    }

    /// 把 KeyEvent 映射成 herdr key-combo 字符串。
    fn key_to_herdr(key: &KeyEvent) -> String {
        match key {
            KeyEvent::Char(c) => c.to_string(),
            KeyEvent::Enter => "enter".into(),
            KeyEvent::Tab => "tab".into(),
            KeyEvent::Backspace => "backspace".into(),
            KeyEvent::Escape => "esc".into(),
            KeyEvent::Ctrl(c) => format!("ctrl+{c}"),
            KeyEvent::Alt(c) => format!("alt+{c}"),
            KeyEvent::Chord {
                ctrl,
                alt,
                shift,
                key,
            } => {
                let mut parts = Vec::new();
                if *ctrl {
                    parts.push("ctrl");
                }
                if *alt {
                    parts.push("alt");
                }
                if *shift {
                    parts.push("shift");
                }
                parts.push(key.as_str());
                parts.join("+")
            }
            KeyEvent::Function(n) => format!("f{n}"),
            KeyEvent::Arrow(dir) => match dir {
                crate::protocol::terminal::input::ArrowDir::Up => "up".into(),
                crate::protocol::terminal::input::ArrowDir::Down => "down".into(),
                crate::protocol::terminal::input::ArrowDir::Left => "left".into(),
                crate::protocol::terminal::input::ArrowDir::Right => "right".into(),
            },
        }
    }

    fn herdr_pane(&self, pane: PaneId) -> Option<&str> {
        self.pane_to_herdr_pane.get(&pane).map(String::as_str)
    }

    /// 交接快照的 active tab 经常是第一个 tab。钉住用户当前焦点，避免界面跳走。
    fn pin_focus_across_handoff(&mut self) {
        let Some(tab) = self.active_tab else {
            return;
        };
        let Some(pane) = self.active_pane else {
            return;
        };
        if !self
            .panes
            .iter()
            .any(|candidate| candidate.id == pane && candidate.tab == tab)
        {
            return;
        }
        self.focus_pin = Some(FocusPin {
            tab,
            pane,
            until: Instant::now() + Duration::from_secs(15),
        });
    }

    /// 更新成功后只重开协议流；前端保留旧 Surface，等新 full baseline。
    fn poll_runtime_update(&mut self) {
        if self.status != BackendStatus::Connected {
            return;
        }
        if let Some((revision, snapshot)) = self.session.update_snapshot_after(self.update_revision)
        {
            self.update_revision = revision;
            self.update_error = None;
            let protocol = u32::try_from(snapshot.protocol)
                .ok()
                .and_then(|p| WireProtocol::from_number(p).ok());
            if protocol.is_none() {
                self.update_error = Some(format!(
                    "Updated runtime protocol {} is unsupported",
                    snapshot.protocol
                ));
                return;
            }
            if !snapshot
                .workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == self.workspace_id)
            {
                // 交接后的空快照不能走 reconcile 的缺失分支，那会把 pane/tab 全关掉。
                self.update_error = Some(
                    "Updated server snapshot did not include this workspace; pane processes were left running"
                        .into(),
                );
                self.restart_event_stream();
                return;
            }
            self.pin_focus_across_handoff();
            self.reconcile_snapshot(&snapshot, true);
            self.pending_index_seeds.clear();
            let panes: Vec<_> = self.panes.iter().map(|p| p.id).collect();
            for pane in panes {
                let _ = self.execute(&Task::RequestPaneSnapshot { target: pane });
            }
            self.restart_event_stream();
            self.update_reconnecting = Some(Instant::now());
        }
        if let Some(started) = self.update_reconnecting {
            let ready = self
                .stream_slots
                .values()
                .filter(|slot| slot.generation > 0 && !slot.awaiting_allocation)
                .all(|slot| {
                    slot.state == SlotState::Live && slot.surface_baseline == SurfaceBaseline::Ready
                });
            if ready {
                self.update_reconnecting = None;
            } else if started.elapsed() > Duration::from_secs(30) {
                self.update_reconnecting = None;
                self.update_error =
                    Some("Runtime updated, but workspace reattach timed out".into());
            }
        }
    }

    /// Compatibility cleanup for a Runtime constructed with `with_forward`.
    fn stop_forward(&mut self) {
        let Some(mut forward) = self.forward.take() else {
            return;
        };
        let _ = forward.kill();
        let _ = forward.wait();
        // `ssh -L` leaves both local Unix socket entries behind after the
        // forwarding child exits.  The compatibility constructor owns this
        // forwarding lifecycle, so it must remove the API and observe paths
        // after the child has stopped.
        let _ = std::fs::remove_file(self.session.socket_path());
        let _ = std::fs::remove_file(self.session.client_socket_path());
    }
}

/// Herdr public id 的 bijective base-32 字母表（协议 19）。
const HERDR_PUBLIC_ID_ALPHABET: &[u8; 32] = b"123456789ABCDEFGHJKMNPQRSTVWXYZ0";

/// `w1:t1` / `w1:pR` 的 public 后缀 → 产品 id。
///
/// 后缀不是十进制：pA=10、pR=24、p0=32、p11=33。解析失败才返回
/// 保留值 0；合法字母 ID 绝不能彼此碰撞成 PaneId(0)。
fn numeric_suffix(id: &str) -> u32 {
    id.rsplit(':')
        .next()
        .and_then(|value| value.strip_prefix(['t', 'p']))
        .and_then(|encoded| {
            encoded.bytes().try_fold(0u32, |decoded, byte| {
                let digit = HERDR_PUBLIC_ID_ALPHABET
                    .iter()
                    .position(|candidate| *candidate == byte)?;
                decoded
                    .checked_mul(HERDR_PUBLIC_ID_ALPHABET.len() as u32)?
                    .checked_add(u32::try_from(digit).ok()? + 1)
            })
        })
        .unwrap_or(0)
}

/// 流结束原因是否说明目标 pane/terminal 已经不存在。
///
/// Herdr 在 pane 已关闭、或 restore 失败没有 terminal 时返回
/// `terminal ... not found` / `pane ... not found`。这类错误不能按普通
/// 网络故障无限重连：先要一份权威快照把目标清掉。
fn stream_end_target_missing(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    reason.contains("not found") || reason.contains("pane_not_found")
}

/// 一组 pane 在某个轴上的格子跨度（rect 包围盒）。
///
/// Herdr 的 ratio 按整个节点算，所以节点跨度必须取**所有**子树叶子：
/// first 的右边界与 second 的左边界相邻，没有额外分隔列。
fn split_extent_cells_from(record: &LayoutRecord, leaves: &[&str], dir: SplitDir) -> Option<u16> {
    let mut start: Option<u16> = None;
    let mut end: Option<u16> = None;
    for leaf in leaves {
        let rect = record
            .panes
            .iter()
            .find(|pane| pane.pane_id == *leaf)
            .map(|pane| pane.rect)?;
        let (from, to) = match dir {
            SplitDir::Horizontal => (rect.x, rect.x.saturating_add(rect.width)),
            SplitDir::Vertical => (rect.y, rect.y.saturating_add(rect.height)),
        };
        start = Some(start.map_or(from, |value| value.min(from)));
        end = Some(end.map_or(to, |value| value.max(to)));
    }
    let extent = end? - start?;
    (extent > 0).then_some(extent)
}

/// 分隔条拖动写回（阻塞版，只允许在后台 worker 里调用）。
fn resize_pane_axis_blocking(
    session: &HerdrSession,
    record: Option<&LayoutRecord>,
    herdr_tab: &str,
    dir: SplitDir,
    herdr_pane: &str,
    size: u16,
) -> Result<serde_json::Value, String> {
    let exported = session
        .call("layout.export", serde_json::json!({ "tab_id": herdr_tab }))
        .map_err(|error| format!("Herdr layout.export 失败: {error:#}"))?;
    let root = exported
        .get("layout")
        .and_then(|layout| layout.get("root"))
        .ok_or_else(|| "Herdr layout.export 缺 root".to_string())?;
    let tree = ExportNode::from_json(root)
        .ok_or_else(|| "Herdr layout.export root 无法解析".to_string())?;
    let (path, node) = tree
        .find_split(herdr_pane, dir)
        .ok_or_else(|| format!("pane {herdr_pane} 所在的 {dir:?} 分隔条不存在"))?;
    let mut leaves = Vec::new();
    node.collect_leaves(&mut leaves);
    let record = record.ok_or_else(|| format!("分隔条 {path:?} 的布局记录尚未到达"))?;
    let extent = split_extent_cells_from(record, &leaves, dir)
        .ok_or_else(|| format!("分隔条 {path:?} 的格子跨度未知（布局还没落定）"))?;
    let extent = extent.max(2);
    let ratio = (f32::from(size) / f32::from(extent)).clamp(0.05, 0.95);
    session
        .call(
            "layout.set_split_ratio",
            serde_json::json!({
                "tab_id": herdr_tab,
                "path": path,
                "ratio": ratio,
            }),
        )
        .map_err(|error| format!("Herdr layout.set_split_ratio 失败: {error:#}"))
}

/// Hello 默认 80×24，或分配已经高于 24 行时仍送来的 24 行帧。
/// 这些帧不能触发 repaint，否则会把已经布局好的 pane 再缩回去。
fn is_placeholder_client_frame(frame: (u16, u16), allocation: (u16, u16)) -> bool {
    frame == (DEFAULT_HERDR_COLS, DEFAULT_HERDR_ROWS)
        || (frame.1 == DEFAULT_HERDR_ROWS && allocation.1 > DEFAULT_HERDR_ROWS)
}

/// 丢掉的真实 full frame 再向当前 allocation 要一次画面，同一格子最多两次。
fn note_stale_full_frame(slot: &mut PaneStreamSlot, allocation: (u16, u16)) {
    const MAX_REPAINTS: u8 = 2;
    if slot.stale_repaint_size != Some(allocation) {
        slot.stale_repaint_size = Some(allocation);
        slot.stale_repaint_count = 0;
    }
    if slot.stale_repaint_count >= MAX_REPAINTS {
        return;
    }
    slot.stale_repaint_count = slot.stale_repaint_count.saturating_add(1);
    if let Some(stream) = slot.stream.as_mut() {
        let _ = stream.resize(allocation.0, allocation.1);
    } else {
        slot.pending_resize = Some(allocation);
    }
}

/// 把 Herdr 的零尺寸 wire sentinel 收敛成通用 Runtime 可用的终端尺寸。
fn normalize_pane_size(width: u16, height: u16, previous: Option<(u16, u16)>) -> (u16, u16) {
    let previous = previous.unwrap_or((DEFAULT_HERDR_COLS, DEFAULT_HERDR_ROWS));
    let previous_cols = if previous.0 == 0 {
        DEFAULT_HERDR_COLS
    } else {
        previous.0
    };
    let previous_rows = if previous.1 == 0 {
        DEFAULT_HERDR_ROWS
    } else {
        previous.1
    };
    (
        if width == 0 { previous_cols } else { width },
        if height == 0 { previous_rows } else { height },
    )
}

fn layout_has_usable_geometry(layout: &LayoutRecord) -> bool {
    layout.area.width > 0
        && layout.area.height > 0
        && layout
            .panes
            .iter()
            .all(|pane| pane.rect.width > 0 && pane.rect.height > 0)
        && layout
            .splits
            .iter()
            .all(|split| split.rect.width > 0 && split.rect.height > 0)
}

fn product_agent(agent: &AgentRecord) -> PaneAgentInfo {
    PaneAgentInfo {
        terminal_id: agent.terminal_id.clone(),
        name: agent.name.clone(),
        kind: agent.agent.clone(),
        title: agent.title.clone(),
        terminal_title: agent.terminal_title.clone(),
        terminal_title_stripped: agent.terminal_title_stripped.clone(),
        display_name: agent.display_agent.clone(),
        status: match &agent.agent_status {
            HerdrAgentStatus::Idle => PaneAgentStatus::Idle,
            HerdrAgentStatus::Working => PaneAgentStatus::Working,
            HerdrAgentStatus::Blocked => PaneAgentStatus::Blocked,
            HerdrAgentStatus::Done => PaneAgentStatus::Done,
            HerdrAgentStatus::Unknown(_) => PaneAgentStatus::Unknown,
        },
        screen_detection_skipped: agent.screen_detection_skipped,
        state_labels: agent.state_labels.clone(),
        tokens: agent.tokens.clone(),
        session: agent
            .agent_session
            .as_ref()
            .map(|session| PaneAgentSession {
                source: session.source.clone(),
                agent: session.agent.clone(),
                kind: match session.kind.as_str() {
                    "id" => PaneAgentSessionKind::Id,
                    "path" => PaneAgentSessionKind::Path,
                    other => PaneAgentSessionKind::Unknown(other.to_string()),
                },
                value: session.value.clone(),
            }),
        focused: agent.focused,
        launch_pending: agent.launch_pending,
        interactive_ready: agent.interactive_ready,
        state_change_seq: agent.state_change_seq,
        cwd: agent.cwd.clone(),
        foreground_cwd: agent.foreground_cwd.clone(),
        revision: agent.revision,
    }
}

fn agent_source_handoff_is_bootstrap(old: Option<bool>, new: Option<bool>) -> bool {
    matches!((old, new), (Some(old), Some(new)) if old != new)
}

#[derive(Clone, Copy)]
struct MappedLayoutPane {
    id: PaneId,
    rect: LayoutRect,
}

/// `layout.export` / `layout.set_split_ratio` 返回的 BSP 节点。
///
/// 与快照里的 `splits` 不同，这里带完整的嵌套结构：前端拖的那条分隔条
/// 必须靠它定位（`set_split_ratio` 只认从根开始的 path）。
#[derive(Debug, Clone, PartialEq)]
enum ExportNode {
    Pane(String),
    Split {
        dir: SplitDir,
        ratio: f32,
        first: Box<ExportNode>,
        second: Box<ExportNode>,
    },
}

impl ExportNode {
    fn from_json(v: &serde_json::Value) -> Option<Self> {
        match v.get("type")?.as_str()? {
            "pane" => Some(Self::Pane(v.get("pane_id")?.as_str()?.to_string())),
            "split" => {
                let dir = match v.get("direction")?.as_str()? {
                    "right" => SplitDir::Horizontal,
                    "down" => SplitDir::Vertical,
                    _ => return None,
                };
                Some(Self::Split {
                    dir,
                    ratio: v.get("ratio").and_then(serde_json::Value::as_f64)? as f32,
                    first: Box::new(Self::from_json(v.get("first")?)?),
                    second: Box::new(Self::from_json(v.get("second")?)?),
                })
            }
            _ => None,
        }
    }

    /// 子树最靠分隔条的叶子（一直走 `second`），与前端 `edge_pane_id` 同构。
    fn edge_pane(&self) -> &str {
        match self {
            Self::Pane(pane) => pane,
            Self::Split { second, .. } => second.edge_pane(),
        }
    }

    fn collect_leaves<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::Pane(pane) => out.push(pane),
            Self::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    /// 换成产品布局树：Herdr public pane id → 产品 `PaneId`。
    fn to_layout_node(&self, panes: &HashMap<String, PaneId>) -> Option<LayoutNode> {
        match self {
            Self::Pane(pane) => panes.get(pane).copied().map(LayoutNode::Leaf),
            Self::Split {
                dir,
                ratio,
                first,
                second,
            } => Some(LayoutNode::Split {
                dir: *dir,
                ratio: (ratio * 1000.0).round().clamp(0.0, 1000.0) as u16,
                first: Box::new(first.to_layout_node(panes)?),
                second: Box::new(second.to_layout_node(panes)?),
            }),
        }
    }

    /// 拖动的那条分隔条：方向一致，且 `first` 子树的边缘叶子就是前端报的 pane。
    ///
    /// 前端和 Core 的树都来自同一份 Herdr 布局，正常情况下一次命中；万一
    /// 结构算法在边界上分到不同侧，就退一步取「方向一致、first 子树含这个
    /// pane」的最深节点，避免拖动被静默丢掉。
    fn find_split<'a>(&'a self, edge: &str, dir: SplitDir) -> Option<(Vec<bool>, &'a Self)> {
        self.find_split_edge(edge, dir)
            .or_else(|| self.find_split_containing(edge, dir))
    }

    fn find_split_edge<'a>(&'a self, edge: &str, dir: SplitDir) -> Option<(Vec<bool>, &'a Self)> {
        let Self::Split {
            dir: node_dir,
            first,
            second,
            ..
        } = self
        else {
            return None;
        };
        if *node_dir == dir && first.edge_pane() == edge {
            return Some((Vec::new(), self));
        }
        if let Some((mut path, node)) = first.find_split_edge(edge, dir) {
            path.insert(0, false);
            return Some((path, node));
        }
        if let Some((mut path, node)) = second.find_split_edge(edge, dir) {
            path.insert(0, true);
            return Some((path, node));
        }
        None
    }

    fn find_split_containing<'a>(
        &'a self,
        pane: &str,
        dir: SplitDir,
    ) -> Option<(Vec<bool>, &'a Self)> {
        let Self::Split {
            dir: node_dir,
            first,
            second,
            ..
        } = self
        else {
            return None;
        };
        // 先递归（更深优先），再判断自己。
        if let Some((mut path, node)) = first.find_split_containing(pane, dir) {
            path.insert(0, false);
            return Some((path, node));
        }
        if let Some((mut path, node)) = second.find_split_containing(pane, dir) {
            path.insert(0, true);
            return Some((path, node));
        }
        if *node_dir != dir {
            return None;
        }
        let mut leaves = Vec::new();
        first.collect_leaves(&mut leaves);
        leaves.contains(&pane).then_some((Vec::new(), self))
    }
}

/// 用 Herdr split path 重建 BSP 树。path false/true 分别表示 first/second；
/// pane 没有显式 path，因此按权威 split rect + ratio 将 pane rect 分区。
fn layout_tree_from_record(
    layout: &LayoutRecord,
    pane_ids: &HashMap<String, PaneId>,
) -> Option<LayoutNode> {
    let panes: Vec<MappedLayoutPane> = layout
        .panes
        .iter()
        .filter_map(|pane| {
            pane_ids
                .get(&pane.pane_id)
                .copied()
                .map(|id| MappedLayoutPane {
                    id,
                    rect: pane.rect,
                })
        })
        .collect();
    if panes.is_empty() {
        return None;
    }
    if panes.len() == 1 {
        return Some(LayoutNode::Leaf(panes[0].id));
    }

    let mut splits = HashMap::new();
    for split in &layout.splits {
        if splits.insert(split.path.clone(), split).is_some() {
            return None;
        }
    }
    build_layout_subtree(&[], &panes, &splits)
}

fn build_layout_subtree(
    path: &[bool],
    panes: &[MappedLayoutPane],
    splits: &HashMap<Vec<bool>, &super::session::LayoutSplitRecord>,
) -> Option<LayoutNode> {
    if panes.len() == 1 {
        return Some(LayoutNode::Leaf(panes[0].id));
    }
    let split = splits.get(path)?;
    let dir = match split.direction {
        LayoutSplitDirection::Right => SplitDir::Horizontal,
        LayoutSplitDirection::Down => SplitDir::Vertical,
        LayoutSplitDirection::Unknown(_) => return None,
    };
    let ratio = if split.ratio.is_finite() {
        split.ratio.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let first_span = match dir {
        SplitDir::Horizontal => (f32::from(split.rect.width) * ratio).round() as u16,
        SplitDir::Vertical => (f32::from(split.rect.height) * ratio).round() as u16,
    };
    let boundary_twice = match dir {
        SplitDir::Horizontal => u32::from(split.rect.x.saturating_add(first_span)) * 2,
        SplitDir::Vertical => u32::from(split.rect.y.saturating_add(first_span)) * 2,
    };
    let mut first_panes = Vec::new();
    let mut second_panes = Vec::new();
    for pane in panes {
        let center_twice = match dir {
            SplitDir::Horizontal => u32::from(pane.rect.x) * 2 + u32::from(pane.rect.width),
            SplitDir::Vertical => u32::from(pane.rect.y) * 2 + u32::from(pane.rect.height),
        };
        if center_twice < boundary_twice {
            first_panes.push(*pane);
        } else {
            second_panes.push(*pane);
        }
    }
    if first_panes.is_empty() || second_panes.is_empty() {
        // 后台 / 刚 split 的快照常带 0x0 rect。中心点比较会把所有 pane
        // 分到同一侧，BSP 失败后再走水平兜底，上下切分就画成左右。
        // 叶子按 split path 前序切分：左子树叶子数取自 BSP。
        let mut left_path = path.to_vec();
        left_path.push(false);
        let left_count = subtree_leaf_count(&left_path, splits);
        if left_count == 0 || left_count >= panes.len() {
            return None;
        }
        first_panes = panes[..left_count].to_vec();
        second_panes = panes[left_count..].to_vec();
    }

    let mut first_path = path.to_vec();
    first_path.push(false);
    let mut second_path = path.to_vec();
    second_path.push(true);
    Some(LayoutNode::Split {
        dir,
        ratio: (ratio * 1000.0).round() as u16,
        first: Box::new(build_layout_subtree(&first_path, &first_panes, splits)?),
        second: Box::new(build_layout_subtree(&second_path, &second_panes, splits)?),
    })
}

fn subtree_leaf_count(
    path: &[bool],
    splits: &HashMap<Vec<bool>, &super::session::LayoutSplitRecord>,
) -> usize {
    if splits.contains_key(path) {
        let mut left = path.to_vec();
        left.push(false);
        let mut right = path.to_vec();
        right.push(true);
        subtree_leaf_count(&left, splits) + subtree_leaf_count(&right, splits)
    } else {
        1
    }
}

/// 兼容旧录制快照：没有 splits 时保留原先的确定性水平兜底。
fn legacy_horizontal_tree(leaves: &[PaneId]) -> LayoutNode {
    let mut tree = LayoutNode::leaf(leaves[0]);
    for pane in &leaves[1..] {
        tree.split_at(leaves[0], *pane, SplitDir::Horizontal);
    }
    tree
}

impl State for HerdrRuntime {
    fn workspace_name(&self) -> &str {
        if self.workspace_name.is_empty() {
            self.session.name()
        } else {
            &self.workspace_name
        }
    }

    fn workspace_runtime(&self) -> &str {
        "herdr"
    }

    fn active_tab(&self) -> Option<&TabInfo> {
        self.active_tab
            .and_then(|id| self.tabs.iter().find(|t| t.id == id))
    }

    fn active_pane(&self) -> Option<&PaneInfo> {
        self.active_pane
            .and_then(|id| self.panes.iter().find(|p| p.id == id))
    }

    fn tabs(&self) -> Vec<&TabInfo> {
        self.tabs.iter().collect()
    }

    fn tab(&self, tab: &TabId) -> Option<&TabInfo> {
        self.tabs.iter().find(|t| &t.id == tab)
    }

    fn layout(&self, tab: &TabId) -> Option<&TabLayout> {
        self.layouts.get(tab)
    }

    fn panes(&self, tab: &TabId) -> Vec<&PaneInfo> {
        self.panes.iter().filter(|p| &p.tab == tab).collect()
    }

    fn pane(&self, pane: &PaneId) -> Option<&PaneInfo> {
        self.panes.iter().find(|p| &p.id == pane)
    }

    fn pane_agent(&self, pane: &PaneId) -> Option<&PaneAgentInfo> {
        self.agents.get(pane)
    }

    fn pane_output(&self, pane: &PaneId) -> Option<&[u8]> {
        self.outputs.get(pane).map(CappedBytes::as_slice)
    }

    fn status(&self) -> BackendStatus {
        self.status
    }
}

#[async_trait]
impl Runtime for HerdrRuntime {
    #[cfg(feature = "test-harness")]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn support(&self) -> &'static [RuntimeCapability] {
        if self.session.wire_protocol() == 22 {
            HERDR_CAPABILITIES
        } else {
            &HERDR_CAPABILITIES[..HERDR_CAPABILITIES.len() - 1]
        }
    }

    fn session_clipboard_permission(&mut self, change: Option<bool>) -> bool {
        use std::sync::atomic::Ordering;
        if let Some(allowed) = change {
            self.session
                .clipboard_allowed
                .store(allowed, Ordering::Release);
            if !allowed {
                self.session_clipboard = None;
            }
        }
        self.session.clipboard_allowed.load(Ordering::Acquire)
    }

    fn poll_session_clipboard(
        &mut self,
        viewport: Option<(u16, u16)>,
    ) -> crate::runtime::RuntimeResult<Option<String>> {
        let Some(size) = viewport.filter(|_| {
            self.foreground
                && self.status == BackendStatus::Connected
                && self.session.wire_protocol() == 22
                && self.session_clipboard_permission(None)
        }) else {
            self.session_clipboard = None;
            return Ok(None);
        };
        // 授权和开连接分开：CLI、后台 workspace、失焦窗口都不会接管复制。
        let result = (|| {
            if self.session_clipboard.is_none() {
                self.session_clipboard =
                    Some(ClipboardEndpoint::start(Arc::clone(&self.session), size)?);
            }
            self.session_clipboard
                .as_ref()
                .expect("started endpoint")
                .poll(size)
        })();
        if result.is_err() {
            // 失败后需要显式再开启，不让事件泵循环握手。
            self.session_clipboard_permission(Some(false));
        }
        Ok(result?)
    }

    fn start_update(&mut self) -> crate::runtime::RuntimeResult<()> {
        if self.update_reconnecting.is_some()
            || self
                .session
                .update_snapshot_after(self.update_revision)
                .is_some()
        {
            return Err(anyhow!("Workspace is still reconnecting").into());
        }
        self.session.start_update()?;
        self.update_error = None;
        Ok(())
    }

    fn update_status(&self) -> Option<crate::runtime::update::RuntimeUpdateStatus> {
        let mut status = self.session.runtime_update_status();
        if let Some(error) = self
            .update_error
            .as_ref()
            .filter(|_| status.phase == "updated")
        {
            status.phase = "failed".into();
            status.message = error.clone();
        } else if self.update_reconnecting.is_some()
            || status.phase == "updated"
                && self
                    .session
                    .update_snapshot_after(self.update_revision)
                    .is_some()
        {
            status.phase = "reconnecting".into();
            status.message = "Keeping panes on the updated server…".into();
        } else if status.phase == "updated" {
            status.phase = "succeeded".into();
            if !status.message.contains("handed off") {
                status.message = format!(
                    "Runtime {} handed off; pane processes kept",
                    status.version.as_deref().unwrap_or("")
                );
            }
        }
        Some(status)
    }

    fn set_foreground(&mut self, foreground: bool) {
        if self.foreground == foreground {
            return;
        }
        self.foreground = foreground;
        if !foreground {
            self.session_clipboard = None;
        }
        if foreground {
            // 切回是一次恢复请求，但不是抢占外部 controller 的许可。
            for slot in self.stream_slots.values_mut() {
                if slot.state == SlotState::Degraded {
                    slot.state = SlotState::Absent;
                    slot.reset_retry_budget();
                    slot.user_intent = false;
                    slot.takeover_attempted = false;
                    slot.transitions.push("rearm:foreground".into());
                }
            }
            if self.event_stream.is_none() {
                self.restart_event_stream();
            }
        }
        tracing::info!(
            target = "muxterm::herdr",
            workspace = %self.workspace_id,
            foreground = foreground,
            "Pool foreground 切换"
        );
        self.reconcile_stream_modes();
    }

    async fn connect(&mut self) -> crate::runtime::RuntimeResult<()> {
        if self.status == BackendStatus::Connected {
            return Ok(());
        }
        self.status = BackendStatus::Connecting;
        Self::push_control(
            &mut self.events,
            ControlEvent::BackendStatusChanged(BackendStatus::Connecting),
        );

        self.session
            .ping()
            .context("Herdr ping 失败（隔离 named session）")?;
        let snap = self
            .session
            .snapshot()
            .context("Herdr session.snapshot 失败")?;
        if snap.protocol != 0 {
            let protocol = u32::try_from(snap.protocol)
                .map_err(|_| anyhow!("Herdr socket protocol {} is out of range", snap.protocol))?;
            WireProtocol::from_number(protocol)?;
        }
        if !self.apply_snapshot(&snap, true) {
            return Err(anyhow!(
                "Herdr workspace {} 不在 session.snapshot 中",
                self.workspace_id
            )
            .into());
        }
        if self.panes.is_empty() {
            return Err(anyhow!(
                "Herdr workspace {} 在 snapshot 里没有 pane",
                self.workspace_id
            )
            .into());
        }
        // 先建 slot，再读取 attach seed，最后才启动异步 stream；这样
        // seed_one_pane 能标记 seed_pending，首个 full 不会抹掉历史 Index。
        self.initialize_stream_slots();
        self.seed_pane_read();
        self.reconcile_stream_modes();
        self.start_event_stream()
            .context("Herdr events.subscribe 失败")?;

        self.status = BackendStatus::Connected;
        Self::push_control(
            &mut self.events,
            ControlEvent::BackendStatusChanged(BackendStatus::Connected),
        );
        Ok(())
    }

    fn try_queue_input(
        &mut self,
        target: PaneId,
        data: &[u8],
        hover: bool,
    ) -> crate::runtime::RuntimeResult<bool> {
        let slot = self
            .stream_slots
            .get(&target)
            .filter(|_| self.status == BackendStatus::Connected)
            .ok_or_else(|| anyhow!("Herdr input target is not connected: {target}"))?;
        // 指针离开旧 pane 时，最后一个 hover 可能排在 SwitchTab 后面。
        // 它不是焦点意图，不能夺回刚刚离开的 tab 或远端 controller。
        if hover
            && (self.active_pane != Some(target) || slot.actual_mode != Some(StreamMode::Control))
        {
            return Ok(true);
        }
        // 应用协商了 kitty / modifyOtherKeys 时，修饰键按键要变成 CSI 序列，
        // 编码只能交给 Herdr；普通按键字节三套协议下都一样（见快路注释）。
        let pane = self
            .herdr_pane(target)
            .ok_or_else(|| anyhow!("pane {target} 不存在"))?
            .to_owned();
        let Some(input) = Self::write_raw_plan(data) else {
            // 非 UTF-8 仍经二进制 control stream。不能越过已提交的 API 输入。
            if self.input_writer.as_ref().is_some_and(|w| !w.idle()) {
                return Ok(false);
            }
            self.write_control_input_to(target, data)?;
            return Ok(true);
        };
        if !hover && self.active_pane == Some(target) {
            self.send_control_input(target, &[])?;
            // 纯文本直接写 control 流：写完即返回，不等 API 应答。
            //
            // 用户报障：打字卡顿。API socket 每条连接只回一条响应，SSH 转发
            // 下一次连接要 ~240ms；键盘输入走那里就永远追不上手速。可打印
            // 字符没有修饰键语义，原样进 PTY 与真实终端一致。
            //
            // 回车 / Tab / 退格同属这一类：传递按住它们时，队列每 240ms
            // 才能排掉一个，松手后还继续执行（用户报障「一直有输入」）。
            //
            // 顺序：只有 writer 完全空闲时才走快路。否则留在后面的 RPC
            // 输入可能被这条文本越过（例：Ctrl-E 之后紧接着打字符）。
            //
            // 键盘协议不参与判断：kitty / modifyOtherKeys 只改修饰键的编码，
            // 可打印字符仍是 UTF-8 原文，回车 `\r`、Tab `\t`、退格 `0x7f`
            // 也是 legacy 写法。带修饰键的字节里有 ESC，落不到这两条快路。
            if (Self::raw_text(data) || Self::raw_single_key(data))
                && self.input_writer.as_ref().is_none_or(InputWriter::idle)
            {
                self.write_control_input_to(target, data)?;
                return Ok(true);
            }
        }
        if self.input_writer.is_none() {
            self.input_writer = Some(InputWriter::new(Arc::clone(&self.session))?);
        }
        Ok(self
            .input_writer
            .as_ref()
            .expect("input writer")
            .try_push(&pane, input, hover))
    }

    fn execute(&mut self, task: &Task) -> crate::runtime::RuntimeResult<TaskOutcome> {
        if self.status != BackendStatus::Connected {
            return Ok(TaskOutcome::Rejected {
                reason: "Herdr 未连接".into(),
            });
        }
        match task {
            Task::TogglePaneFullscreen { target } => {
                let Some(herdr_pane) = self.herdr_pane(*target) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                self.session
                    .pane_zoom_toggle(herdr_pane)
                    .map_err(|error| anyhow!("Herdr pane.zoom 失败: {error}"))?;
                Ok(TaskOutcome::Done)
            }
            // 分隔条拖动提交：写成 Herdr 自己的 split 比例。
            //
            // 前端只维护预览（`pane_ratio_overrides`），切 tab 回来就会丢；
            // 不写回 server 的话用户看到的就是「拖好了又变回去」。
            Task::ResizePaneAxis { target, dir, size } => {
                let Some(pane) = self.panes.iter().find(|pane| pane.id == *target) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                let tab = pane.tab;
                let Some(herdr_pane) = self.pane_to_herdr_pane.get(target).cloned() else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 缺 Herdr id"),
                    });
                };
                self.enqueue_axis_resize(tab, *dir, herdr_pane, *size);
                Ok(TaskOutcome::Done)
            }
            Task::RenameWorkspace { name } => {
                if name.trim().is_empty() {
                    return Ok(TaskOutcome::Rejected {
                        reason: "Workspace 名称不能为空".into(),
                    });
                }
                self.session
                    .workspace_rename(&self.workspace_id, name)
                    .map_err(|error| anyhow!("Herdr workspace.rename 失败: {error}"))?;
                self.workspace_name.clone_from(name);
                Self::push_control(
                    &mut self.events,
                    ControlEvent::WorkspaceRenamed { name: name.clone() },
                );
                Ok(TaskOutcome::Done)
            }
            Task::RequestPaneSnapshot { target } => {
                let Some(slot) = self.stream_slots.get(target) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                // Herdr 的权威 Surface 是 observe/control stream 的 full frame。
                // 换 generation 会让 diff 重新等待 full，平台不会收到无头增量。
                let mode = if slot.control_rearm == ControlRearm::SuppressedAfterTakeover {
                    StreamMode::Observe
                } else {
                    slot.actual_mode.unwrap_or(slot.desired_mode)
                };
                self.start_stream_replacing(*target, mode, false);
                Ok(TaskOutcome::Done)
            }
            Task::ScrollPane {
                target,
                lines,
                position,
                modifiers,
            } => {
                if *lines == 0 {
                    return Ok(TaskOutcome::Done);
                }
                // 与键盘共用 focus/接管和异步握手队列，但不注入任何按键。
                self.send_control_input(*target, &[])?;
                let slot = self
                    .stream_slots
                    .get_mut(target)
                    .ok_or_else(|| anyhow!("pane {target} 不存在"))?;
                if slot.state == SlotState::Live
                    && slot.actual_mode == Some(StreamMode::Control)
                    && slot.surface_baseline == SurfaceBaseline::Ready
                {
                    slot.stream
                        .as_mut()
                        .ok_or_else(|| anyhow!("control stream 缺失"))?
                        .scroll_at(*lines, *position, *modifiers)?;
                } else {
                    slot.pending_scroll = slot
                        .pending_scroll
                        .saturating_add(*lines)
                        .clamp(-(u16::MAX as i32), u16::MAX as i32);
                    slot.pending_scroll_pointer =
                        position.map(|(column, row)| (column, row, *modifiers));
                }
                Ok(TaskOutcome::Done)
            }
            Task::WriteRaw { target, data } => {
                if !self.stream_slots.contains_key(target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                }
                let Some(herdr_pane) = self.herdr_pane(*target).map(str::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                // 焦点与 control 接管语义仍走 client stream（这里不注入字节）。
                self.send_control_input(*target, &[])?;
                if let Some(input) = Self::write_raw_plan(data) {
                    input.send(&self.session, &herdr_pane)?;
                } else {
                    self.send_control_input(*target, data)
                        .context("terminal control input 失败")?;
                }
                Ok(TaskOutcome::Done)
            }
            Task::SendKeys { target, keys } => {
                let Some(herdr_pane) = self.herdr_pane(*target) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                let mapped: Vec<String> = keys.iter().map(Self::key_to_herdr).collect();
                self.session
                    .pane_send_keys(herdr_pane, &mapped)
                    .map_err(|e| anyhow!("pane.send_keys 失败: {e}"))?;
                Ok(TaskOutcome::Done)
            }
            Task::ResizePane { target, cols, rows } => {
                if !self.panes.iter().any(|pane| pane.id == *target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                }
                let cols = (*cols).max(2);
                let rows = (*rows).max(1);
                // PaneInfo 可能已随 Observe frame 对齐，但仍要写 preferred 并
                // 推 wire Resize：否则 early-return 会让 Control Hello 卡在 80×24。
                let first_preferred = self.preferred_client_size.is_none();
                match self.resize_control_stream(*target, cols, rows) {
                    Ok(()) => {}
                    Err(_) if !self.stream_slots.contains_key(target) => {
                        if first_preferred {
                            self.reconcile_stream_modes();
                        }
                    }
                    Err(err) => {
                        return Err(anyhow!("Herdr pane control resize 失败: {err}").into());
                    }
                }
                let unchanged = self
                    .panes
                    .iter()
                    .find(|pane| pane.id == *target)
                    .is_some_and(|pane| pane.cols == cols && pane.rows == rows);
                if unchanged {
                    return Ok(TaskOutcome::Done);
                }
                if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == *target) {
                    pane.cols = cols;
                    pane.rows = rows;
                }
                Self::push_control(
                    &mut self.events,
                    ControlEvent::PaneResized {
                        pane: *target,
                        cols,
                        rows,
                    },
                );
                Ok(TaskOutcome::Done)
            }
            Task::ResizeClient { cols, rows } => {
                // 前端 attach 时把窗口格子先写成 preferred，Hello 才不会用 80×24。
                // 分屏子 pane 的 ResizePane 只记自己的格子，不能把 preferred 缩成半截。
                let first = self.preferred_client_size.is_none();
                let (cols, rows) = normalize_pane_size(*cols, *rows, self.preferred_client_size);
                self.preferred_client_size = Some((cols, rows));
                if first {
                    self.reconcile_stream_modes();
                }
                Ok(TaskOutcome::Done)
            }
            Task::SwitchPane { target } => {
                let Some(pane) = self.panes.iter().find(|p| p.id == *target) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                let tab = pane.tab;
                let Some(herdr_pane) = self.herdr_pane(*target).map(ToOwned::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 缺 Herdr id"),
                    });
                };
                self.queue_focus("pane.focus", herdr_pane)
                    .map_err(|e| anyhow!("pane.focus 失败: {e}"))?;
                let tab_changed = self.active_tab != Some(tab);
                for t in self.tabs.iter_mut() {
                    t.active = t.id == tab;
                }
                self.active_tab = Some(tab);
                for p in self.panes.iter_mut() {
                    p.active = p.id == *target;
                }
                if let Some(l) = self.layouts.get_mut(&tab) {
                    l.active = *target;
                }
                // SwitchPane 已同步 pane.focus 到 server：本地焦点意图即权威。
                self.snapshot_active.insert(tab, *target);
                self.active_pane = Some(*target);
                if tab_changed {
                    Self::push_control(&mut self.events, ControlEvent::ActiveTabChanged { tab });
                }
                Self::push_control(
                    &mut self.events,
                    ControlEvent::ActivePaneChanged { tab, pane: *target },
                );
                // 真实本地 focus edge：新 control intent（可 takeover 一次）。
                self.promote_focus_to(*target);
                Ok(TaskOutcome::Done)
            }
            Task::SwitchTab { target } => {
                if !self.tabs.iter().any(|t| t.id == *target) {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {target} 不存在"),
                    });
                }
                let Some(herdr_tab) = self.tab_to_herdr_tab.get(target).cloned() else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {target} 缺 Herdr id"),
                    });
                };
                self.queue_focus("tab.focus", herdr_tab)
                    .map_err(|e| anyhow!("tab.focus 失败: {e}"))?;
                let previous_tab = self.active_tab;
                for t in self.tabs.iter_mut() {
                    t.active = t.id == *target;
                }
                self.active_tab = Some(*target);
                // 切到另一个 tab：目标 tab 的 pane 缓存格子属于旧布局。
                // Control Hello 会写远端 PTY，先用旧格子会让远端 TUI 重排
                // 两次并丢掉第一帧（实测 1.4–2s）。等 UI 重新量或 lease 到期。
                if previous_tab != Some(*target) {
                    let now = Instant::now();
                    for pane in self.panes.iter().filter(|pane| pane.tab == *target) {
                        self.layout_stale.insert(pane.id, now);
                    }
                }
                // 恢复目标必须以权威快照为准（snapshot_active），不能信任
                // layout.updated 事件流记录：事件与快照两条通道无序，晚到旧
                // 事件会把 focused_pane_id 回退到 split 之前（agent e2e）。
                self.active_pane = self.restore_active_for(*target);
                self.clear_focus_pin();
                for candidate in &mut self.panes {
                    candidate.active = Some(candidate.id) == self.active_pane;
                }
                if let Some(pane) = self.active_pane {
                    Self::push_control(
                        &mut self.events,
                        ControlEvent::ActivePaneChanged { tab: *target, pane },
                    );
                }
                Self::push_control(
                    &mut self.events,
                    ControlEvent::ActiveTabChanged { tab: *target },
                );
                tracing::info!(
                    target: "muxterm::navigation",
                    tab = %target,
                    pane = ?self.active_pane,
                    "tab switch applied"
                );
                // tab 切换也是本地 focus edge：新 active pane 获得 control intent。
                if let Some(pane) = self.active_pane {
                    self.promote_focus_to(pane);
                }
                Ok(TaskOutcome::Done)
            }
            Task::NextPane | Task::PrevPane => {
                let Some(active) = self.active_pane else {
                    return Ok(TaskOutcome::Rejected {
                        reason: "无激活 pane".into(),
                    });
                };
                let tab = self
                    .panes
                    .iter()
                    .find(|p| p.id == active)
                    .map(|p| p.tab)
                    .unwrap_or(TabId(1));
                let leaves = self
                    .layouts
                    .get(&tab)
                    .map(|l| l.tree.leaves())
                    .unwrap_or_default();
                let idx = leaves.iter().position(|p| *p == active);
                let next = match (task, idx) {
                    (Task::NextPane, Some(i)) => leaves.get(i + 1).or_else(|| leaves.first()),
                    (Task::PrevPane, Some(i)) => {
                        if i == 0 {
                            leaves.last()
                        } else {
                            leaves.get(i - 1)
                        }
                    }
                    _ => None,
                };
                if let Some(next) = next {
                    return self.execute(&Task::SwitchPane { target: *next });
                }
                Ok(TaskOutcome::Done)
            }
            Task::NewTab {
                name,
                command: _,
                workdir,
            } => {
                // 异步 mutation：入队返回 Accepted，最终由 MutationSettled 收敛。
                let now = Instant::now();
                let operation_id = match self.mutation_queue.enqueue(MutationKind::NewTab, now) {
                    Ok(id) => id,
                    Err(_) => {
                        return Ok(TaskOutcome::Rejected {
                            reason: "mutation 队列满（32 项）".into(),
                        });
                    }
                };
                // 请求参数随 mutation 保存（派发时才真正发 socket）。
                // 按 id 定位：队头可能是仍在 in-flight 的旧 mutation。
                let pending = self
                    .mutation_queue
                    .by_id_mut(operation_id)
                    .expect("刚入队必须存在");
                pending.new_tab_name = name.clone();
                // 只记录请求值；workspace 目录的回退在派发时按最新快照决定，
                // 否则后到的 worktree checkout 赶不上这个 tab。
                pending.workdir = workdir.clone();
                pending.expected_tab = None;
                pending.expected_pane = None;
                pending.expected_focus = None;
                tracing::info!(
                    target = "muxterm::herdr",
                    workspace = %self.workspace_id,
                    operation_id = operation_id,
                    "NewTab 入队（异步收敛）"
                );
                Ok(TaskOutcome::Accepted { operation_id })
            }
            Task::CloseTab { target } => {
                let Some(herdr_tab) = self.tab_to_herdr_tab.get(target).cloned() else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {target} 不存在"),
                    });
                };
                if self.pending_closes.contains_key(target) {
                    return Ok(TaskOutcome::Done);
                }
                let session = Arc::clone(&self.session);
                let (tx, rx) = mpsc::channel();
                self.pending_closes.insert(*target, rx);
                std::thread::spawn(move || {
                    let result = session
                        .call("tab.close", serde_json::json!({ "tab_id": herdr_tab }))
                        .map(|_| ());
                    let _ = tx.send(result);
                });
                Ok(TaskOutcome::Done)
            }
            Task::ClosePane { target } => {
                let Some(herdr_pane) = self.pane_to_herdr_pane.get(target).cloned() else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                if self.pending_pane_closes.contains_key(target) {
                    return Ok(TaskOutcome::Done);
                }
                let session = Arc::clone(&self.session);
                let (tx, rx) = mpsc::channel();
                self.pending_pane_closes.insert(*target, rx);
                std::thread::spawn(move || {
                    let result = session
                        .call("pane.close", serde_json::json!({ "pane_id": herdr_pane }))
                        .map(|_| ());
                    let _ = tx.send(result);
                });
                Ok(TaskOutcome::Done)
            }
            Task::SplitPane {
                target,
                dir,
                command: _,
                workdir,
            } => {
                let target = target.unwrap_or_else(|| self.active_pane.unwrap_or(PaneId(1)));
                let Some(tab) = self
                    .panes
                    .iter()
                    .find(|pane| pane.id == target)
                    .map(|pane| pane.tab)
                else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                let Some(herdr_pane) = self.herdr_pane(target).map(ToOwned::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 缺 Herdr id"),
                    });
                };
                let now = Instant::now();
                let operation_id = match self.mutation_queue.enqueue(MutationKind::SplitPane, now) {
                    Ok(id) => id,
                    Err(_) => {
                        return Ok(TaskOutcome::Rejected {
                            reason: "mutation 队列满（32 项）".into(),
                        });
                    }
                };
                let pending = self
                    .mutation_queue
                    .by_id_mut(operation_id)
                    .expect("刚入队必须存在");
                pending.target_tab = Some(self.tab_to_herdr_tab[&tab].clone());
                pending.target_pane = Some(herdr_pane);
                pending.split_dir = Some(*dir);
                pending.workdir = workdir.clone();
                pending.expected_tab = None;
                pending.expected_pane = None;
                pending.expected_focus = None;
                tracing::info!(
                    target = "muxterm::herdr",
                    workspace = %self.workspace_id,
                    operation_id = operation_id,
                    "SplitPane 入队（异步收敛）"
                );
                Ok(TaskOutcome::Accepted { operation_id })
            }
            Task::Detach => {
                // detach = 客户端断开连接（保留服务端 session）。必须主动
                // 关闭全部 stream/event 流：否则 reopen 的新 runtime
                // takeover 杀掉旧流后，旧流的 Error/Closed 会触发自动重建
                // （新流又被踢掉），流互踢导致服务端内容反复重置。
                self.event_stream = None;
                self.stop_all_streams();
                self.status = BackendStatus::Disconnected;
                Self::push_control(
                    &mut self.events,
                    ControlEvent::BackendStatusChanged(BackendStatus::Disconnected),
                );
                Ok(TaskOutcome::Done)
            }
            Task::Shutdown => {
                self.status = BackendStatus::Exited;
                Self::push_control(
                    &mut self.events,
                    ControlEvent::BackendStatusChanged(BackendStatus::Exited),
                );
                Ok(TaskOutcome::Done)
            }
            Task::BreakPane { target } => {
                let Some(herdr_pane) = self.herdr_pane(*target).map(ToOwned::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {target} 不存在"),
                    });
                };
                self.session
                    .call(
                        "pane.move",
                        serde_json::json!({
                            "pane_id": herdr_pane,
                            "destination": {
                                "type": "new_tab",
                                "workspace_id": self.workspace_id,
                            },
                            "focus": true,
                        }),
                    )
                    .map_err(|e| anyhow!("pane.move 到新 tab 失败: {e}"))?;
                Ok(TaskOutcome::Done)
            }
            Task::JoinPane { pane, tab } => {
                let Some(herdr_pane) = self.herdr_pane(*pane).map(ToOwned::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {pane} 不存在"),
                    });
                };
                let Some(herdr_tab) = self.tab_to_herdr_tab.get(tab).cloned() else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {tab} 不存在"),
                    });
                };
                self.session
                    .call(
                        "pane.move",
                        serde_json::json!({
                            "pane_id": herdr_pane,
                            "destination": {
                                "type": "tab",
                                "tab_id": herdr_tab,
                                "split": "right",
                            },
                            "focus": true,
                        }),
                    )
                    .map_err(|e| anyhow!("pane.move 失败: {e}"))?;
                Ok(TaskOutcome::Done)
            }
            Task::SwapPane { a, b } => {
                if a == b {
                    return Ok(TaskOutcome::Done);
                }
                let Some(source) = self.herdr_pane(*a).map(ToOwned::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {a} 不存在"),
                    });
                };
                let Some(target) = self.herdr_pane(*b).map(ToOwned::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {b} 不存在"),
                    });
                };
                self.session
                    .call(
                        "pane.swap",
                        serde_json::json!({
                            "source_pane_id": source,
                            "target_pane_id": target,
                        }),
                    )
                    .map_err(|e| anyhow!("pane.swap 失败: {e}"))?;
                Ok(TaskOutcome::Done)
            }
            Task::CycleLayout { tab } => {
                let Some(layout) = self.layouts.get(tab) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {tab} 不存在"),
                    });
                };
                let pane = layout.active;
                let Some(sibling) = layout.tree.sibling_leaf(pane) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: "当前 pane 没有可翻转的兄弟叶子".into(),
                    });
                };
                let Some(dir) = layout.tree.parent_dir(pane) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: "当前 pane 没有父 split".into(),
                    });
                };
                let split = match dir.opposite() {
                    SplitDir::Horizontal => "right",
                    SplitDir::Vertical => "down",
                };
                let Some(herdr_pane) = self.herdr_pane(pane).map(ToOwned::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {pane} 不存在"),
                    });
                };
                let Some(herdr_sibling) = self.herdr_pane(sibling).map(ToOwned::to_owned) else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("pane {sibling} 不存在"),
                    });
                };
                let Some(herdr_tab) = self.tab_to_herdr_tab.get(tab).cloned() else {
                    return Ok(TaskOutcome::Rejected {
                        reason: format!("tab {tab} 不存在"),
                    });
                };
                self.session
                    .call(
                        "pane.move",
                        serde_json::json!({
                            "pane_id": herdr_pane,
                            "destination": {
                                "type": "new_tab",
                                "workspace_id": self.workspace_id,
                            },
                            "focus": true,
                        }),
                    )
                    .map_err(|e| anyhow!("pane.move 暂存失败: {e}"))?;
                self.session
                    .call(
                        "pane.move",
                        serde_json::json!({
                            "pane_id": herdr_pane,
                            "destination": {
                                "type": "tab",
                                "tab_id": herdr_tab,
                                "target_pane_id": herdr_sibling,
                                "split": split,
                            },
                            "focus": true,
                        }),
                    )
                    .map_err(|e| anyhow!("pane.move 回挂失败: {e}"))?;
                Ok(TaskOutcome::Done)
            }
            _ => Ok(TaskOutcome::Rejected {
                reason: format!("Herdr v1 未实现 Task {task:?}"),
            }),
        }
    }

    fn pane_process_roots(&self) -> Vec<(crate::protocol::PaneId, crate::protocol::TabId, u32)> {
        if self.session.is_ssh() {
            return Vec::new();
        }
        self.panes
            .iter()
            .filter_map(|pane| {
                self.pane_pids
                    .get(&pane.id)
                    .map(|pid| (pane.id, pane.tab, *pid))
            })
            .collect()
    }

    fn drain_events(&mut self, out: &mut RuntimeBatch) {
        self.poll_runtime_update();
        self.drain_close_results();
        self.drain_topology_probe();
        self.drain_event_start();
        self.drain_event_stream();
        self.drain_index_seeds();
        self.drain_pane_pid_probe();
        self.maybe_probe_pane_pids(Instant::now());
        self.drain_stream();
        self.drain_axis_resize_results();
        self.drain_start_results();
        self.pump_stream_start_queue_watchdog(Instant::now());
        let now = Instant::now();
        if self.event_stream.is_some()
            && self
                .event_live_since
                .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(5))
        {
            self.event_failures = 0;
        }
        self.maybe_retry_event_subscription(now);
        self.maybe_refresh_topology(now);
        self.degrade_stalled_streams(now);
        self.maybe_start_pending_retries(now);
        self.expire_layout_settle(now);
        self.reconcile_stream_modes();
        self.tick_mutations(now);
        coalesce_superseded_frames(&mut self.events);
        self.flush_pending_mouse_modes();
        for batch in self.events.drain(..) {
            out.append(batch);
        }
    }

    fn diagnostics(&self, pane: crate::protocol::PaneId) -> Option<serde_json::Value> {
        Some(serde_json::json!({
            "stream_starts": self.test_stream_starts(pane),
            "control_takeover_starts": self.test_control_takeover_starts(pane),
            "takeover_suppressed": self.test_takeover_suppressed(pane),
            "actual_mode": format!("{:?}", self.test_actual_mode(pane)),
        }))
    }

    async fn shutdown(&mut self) -> crate::runtime::RuntimeResult<()> {
        self.event_stream = None;
        self.event_tx = None;
        self.event_rx = None;
        self.stop_all_streams();
        self.stop_forward();
        self.status = BackendStatus::Disconnected;
        Self::push_control(
            &mut self.events,
            ControlEvent::BackendStatusChanged(BackendStatus::Disconnected),
        );
        Ok(())
    }
    fn list_worktrees(&self) -> crate::runtime::RuntimeResult<Vec<crate::runtime::WorktreeInfo>> {
        Ok(self.worktrees()?)
    }

    fn create_worktree_spec(
        &self,
        spec: &crate::runtime::WorktreeCreateSpec,
    ) -> crate::runtime::RuntimeResult<crate::runtime::RuntimeSpec> {
        Ok(self.create_worktree(spec)?.runtime_spec())
    }

    fn open_worktree_spec(
        &self,
        path: &str,
    ) -> crate::runtime::RuntimeResult<crate::runtime::RuntimeSpec> {
        Ok(self.open_worktree(path)?.runtime_spec())
    }
}

impl Drop for HerdrRuntime {
    fn drop(&mut self) {
        self.event_stream = None;
        self.event_tx = None;
        self.event_rx = None;
        self.stop_all_streams();
        self.stop_forward();
    }
}

impl HerdrRuntime {
    /// full 帧合并之后再补鼠标 DECSET。
    ///
    /// 模式字节必须写进这一轮留下的 full frame 末尾。单独的 `PaneOutput`
    /// 会进前端的增量队列，下一帧 `handleFrame` / `feed_full` 会把还没
    /// flush 的队列清掉，于是 Grok 永远停在「没开鼠标，滚轮走 ServerScroll」。
    fn flush_pending_mouse_modes(&mut self) {
        let pending: Vec<(PaneId, Vec<u8>)> = self
            .stream_slots
            .iter()
            .filter_map(|(pane, slot)| {
                if slot.surface_baseline != SurfaceBaseline::Ready {
                    return None;
                }
                let (enabled, sgr_pixels) = slot.pending_mouse?;
                let framed = self.events.iter().any(|batch| {
                    batch.render.iter().any(|event| {
                        matches!(
                            event,
                            RenderEvent::PaneFrame { pane: frame_pane, .. } if frame_pane == pane
                        )
                    })
                });
                if framed || slot.mouse_dirty {
                    Some((*pane, mouse_capture_decset(enabled, sgr_pixels)))
                } else {
                    None
                }
            })
            .collect();
        for (pane, bytes) in pending {
            if let Some(slot) = self.stream_slots.get_mut(&pane) {
                slot.mouse_dirty = false;
            }
            if !append_mouse_mode_to_last_frame(&mut self.events, pane, &bytes) {
                Self::push_render(
                    &mut self.events,
                    RenderEvent::PaneOutput { pane, data: bytes },
                );
            }
        }
    }
}

#[cfg(test)]
mod tab_input_regression {
    use super::*;

    // 两个回包都由内存通道控制。不需要 Unix socket、sshd 或真实窗口。
    #[test]
    fn switch_does_not_wait_for_input_or_restore_the_old_pane_without_a_layout() {
        let mut rt = HerdrRuntime::new(
            Arc::new(HerdrSession::new("muxterm-test-tab-input", "unused")),
            "w1",
        );
        let (focus, focused) = mpsc::channel();
        rt.focus_tx = Some(focus);
        let (entered, started) = mpsc::channel();
        let (release, held) = mpsc::channel();
        rt.input_writer = Some(
            InputWriter::start(move |_, _| {
                entered.send(()).unwrap();
                held.recv_timeout(Duration::from_secs(3))
                    .expect("input should still be in flight when the tab switches");
                Ok(())
            })
            .unwrap(),
        );
        rt.status = BackendStatus::Connected;
        for n in 1..=2 {
            let (tab, pane) = (TabId(n), PaneId(n));
            let wire = format!("w1:p{n}");
            rt.tabs.push(TabInfo {
                id: tab,
                name: n.to_string(),
                active: n == 1,
            });
            rt.tab_to_herdr_tab.insert(tab, format!("w1:t{n}"));
            rt.panes.push(PaneInfo {
                id: pane,
                tab,
                active: n == 1,
                title: String::new(),
                cols: 80,
                rows: 24,
            });
            rt.pane_to_herdr_pane.insert(pane, wire.clone());
            let mut slot = PaneStreamSlot::new(pane, wire, StreamMode::Control);
            slot.state = SlotState::Starting;
            rt.stream_slots.insert(pane, slot);
        }
        rt.active_pane = Some(PaneId(1));
        rt.active_tab = Some(TabId(1));
        // 可打印单字符现在直写 control 流（不等 API）；这里要的是「一条 RPC
        // 输入还在飞」的场景，所以用必须交给 Herdr 编码的 Ctrl-A。
        assert!(rt.try_queue_input(PaneId(1), b"\x01", false).unwrap());
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            rt.execute(&Task::SwitchTab { target: TabId(2) }).unwrap(),
            TaskOutcome::Done
        );
        assert_eq!(focused.try_recv().unwrap().id, "w1:t2");
        assert_eq!(rt.active_pane, Some(PaneId(2)));
        assert!(rt.try_queue_input(PaneId(1), b"stale hover", true).unwrap());
        rt.enforce_focus_pin();
        assert_eq!(rt.active_tab, Some(TabId(2)));
        assert!(focused.try_recv().is_err());
        release.send(()).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runtime::herdr::session::{
        HerdrAgentStatus, LayoutPaneRecord, LayoutSplitRecord, PaneRecord, TabRecord,
        WorkspaceRecord,
    };
    use crate::runtime::herdr::wire::{read_message, ClientMessage, MAX_FRAME_SIZE};

    #[test]
    fn named_ctrl_alt_chord_stays_a_herdr_key() {
        let key = crate::protocol::terminal::input::KeyEvent::Chord {
            ctrl: true,
            alt: true,
            shift: false,
            key: "h".into(),
        };
        assert_eq!(HerdrRuntime::key_to_herdr(&key), "ctrl+alt+h");
    }

    #[test]
    fn protocol_keys_translate_readline_controls_and_leave_pastes_raw() {
        assert_eq!(
            HerdrRuntime::protocol_keys(&[0x05, 0x10, 0x0e, 0x01, 0x05]),
            Some(vec![
                "ctrl+e".into(),
                "ctrl+p".into(),
                "ctrl+n".into(),
                "ctrl+a".into(),
                "ctrl+e".into(),
            ])
        );
        assert_eq!(
            HerdrRuntime::protocol_keys(&[0x03, 0x09, 0x0d, 0x1b, 0x7f]),
            Some(vec![
                "ctrl+c".into(),
                "tab".into(),
                "enter".into(),
                "esc".into(),
                "backspace".into(),
            ])
        );
        assert!(HerdrRuntime::protocol_keys(b"ls\n").is_none());
        assert!(HerdrRuntime::protocol_keys(b"\x1b[A").is_none());
        assert!(HerdrRuntime::protocol_keys(b"\x1b[<0;1;1M").is_none());
        assert!(HerdrRuntime::protocol_keys(&[]).is_none());
    }

    /// Alt+字符：前端发 ESC + 布局字符，Herdr 那边必须是 `alt+x` 而不是裸字节。
    ///
    /// 用户报障：Herdr 里 Alt-F 不是「前移一个词」，被当成 `^[f` 回显。
    #[test]
    fn alt_letter_pair_becomes_a_herdr_alt_key() {
        assert_eq!(
            HerdrRuntime::protocol_keys(b"\x1bf"),
            Some(vec!["alt+f".into()])
        );
        assert_eq!(
            HerdrRuntime::protocol_keys(b"\x1bb"),
            Some(vec!["alt+b".into()])
        );
        // SS3（ESC O）与 Alt+大写保留原字节。
        assert!(HerdrRuntime::protocol_keys(b"\x1bOP").is_none());
        assert!(HerdrRuntime::protocol_keys(b"\x1bF").is_none());
    }

    /// 编辑键与文本必须分别走 key / raw-text RPC，而且都在 API socket 上。
    #[test]
    fn write_raw_plan_routes_keys_and_text_through_the_api_socket() {
        assert_eq!(
            HerdrRuntime::write_raw_plan(&[0x01]),
            Some(ApiInput::Keys(vec!["ctrl+a".into()]))
        );
        assert_eq!(
            HerdrRuntime::write_raw_plan(b"\x1bf"),
            Some(ApiInput::Keys(vec!["alt+f".into()]))
        );
        assert_eq!(
            HerdrRuntime::write_raw_plan(b"echo hi"),
            Some(ApiInput::Text("echo hi".into()))
        );
        assert_eq!(
            HerdrRuntime::write_raw_plan(b"\x1b[A"),
            Some(ApiInput::Text("\x1b[A".into()))
        );
        assert_eq!(HerdrRuntime::write_raw_plan(&[0xff, 0xfe]), None);
        assert_eq!(HerdrRuntime::write_raw_plan(&[]), None);
    }

    /// 大粘贴分片不能拆坏 UTF-8。
    #[test]
    fn text_chunks_keep_utf8_boundaries() {
        let text = "中".repeat(10);
        for chunk in chunk_text(&text, 7) {
            assert!(std::str::from_utf8(chunk.as_bytes()).is_ok());
            assert!(!chunk.is_empty());
        }
        assert_eq!(chunk_text(&text, 7).concat(), text);
        assert_eq!(chunk_text("short", 16), vec!["short"]);
    }

    #[test]
    fn surface_blit_restores_autowrap_after_the_rendered_frame() {
        let rendered = surface_blit(b"\x1b[1;1H12345678".to_vec());
        assert!(rendered.starts_with(BLIT_AUTOWRAP_OFF));
        assert!(rendered.ends_with(b"\x1b[?7h"));

        let already_prefixed = surface_blit(b"\x1b[?7l\x1b[1;1H12345678".to_vec());
        assert!(already_prefixed.ends_with(b"\x1b[?7h"));
    }

    #[test]
    fn switch_tab_does_not_wait_for_remote_focus_response() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("muxterm-herdr-focus-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            reader.get_mut().write_all(b"{\"result\":{}}\n").unwrap();
            serde_json::from_str::<serde_json::Value>(&line).unwrap()
        });
        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &socket)), "w1");
        runtime.status = BackendStatus::Connected;
        runtime.tabs.push(TabInfo {
            id: TabId(1),
            name: "one".into(),
            active: true,
        });
        runtime.tabs.push(TabInfo {
            id: TabId(2),
            name: "two".into(),
            active: false,
        });
        runtime.tab_to_herdr_tab.insert(TabId(2), "w1:t2".into());

        let started = Instant::now();
        assert_eq!(
            runtime
                .execute(&Task::SwitchTab { target: TabId(2) })
                .unwrap(),
            TaskOutcome::Done
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(150),
            "switch blocked for {elapsed:?}"
        );
        assert_eq!(runtime.active_tab, Some(TabId(2)));
        let request = server.join().unwrap();
        assert_eq!(request["method"], "tab.focus");
        assert_eq!(request["params"]["tab_id"], "w1:t2");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn slow_remote_focus_keeps_the_last_requested_tab() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("muxterm-herdr-focus-order-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (first_tx, first_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let read_request = |listener: &UnixListener| {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                (
                    reader,
                    serde_json::from_str::<serde_json::Value>(&line).unwrap(),
                )
            };
            let (mut first, request) = read_request(&listener);
            first_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            first.get_mut().write_all(b"{\"result\":{}}\n").unwrap();
            let (mut last, latest) = read_request(&listener);
            last.get_mut().write_all(b"{\"result\":{}}\n").unwrap();
            (request, latest)
        });

        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &socket)), "w1");
        runtime.queue_focus("tab.focus", "w1:t1".into()).unwrap();
        first_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        runtime.queue_focus("tab.focus", "w1:t2".into()).unwrap();
        runtime.queue_focus("tab.focus", "w1:t3".into()).unwrap();
        release_tx.send(()).unwrap();
        let (first, last) = server.join().unwrap();
        assert_eq!(first["params"]["tab_id"], "w1:t1");
        assert_eq!(last["params"]["tab_id"], "w1:t3");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn queued_state_changes(runtime: &HerdrRuntime) -> Vec<StateChange> {
        let mut batch = RuntimeBatch::default();
        for queued in &runtime.events {
            batch.append(queued.clone());
        }
        batch.into_state_changes()
    }

    #[test]
    fn runtime_update_does_not_finish_before_every_started_pane_has_full_baseline() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("muxterm-test-update", "/unused")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.active_pane = Some(PaneId(1));
        for id in [1, 2] {
            let mut slot =
                PaneStreamSlot::new(PaneId(id), format!("w1:p{id}"), StreamMode::Observe);
            slot.generation = 1;
            slot.state = SlotState::Live;
            runtime.stream_slots.insert(PaneId(id), slot);
        }
        runtime.update_reconnecting = Some(Instant::now());
        runtime.poll_runtime_update();
        assert!(
            runtime.update_reconnecting.is_some(),
            "handshake alone is not a full frame"
        );
        runtime
            .stream_slots
            .get_mut(&PaneId(1))
            .unwrap()
            .surface_baseline = SurfaceBaseline::Ready;
        runtime.poll_runtime_update();
        assert!(
            runtime.update_reconnecting.is_some(),
            "the second pane still needs a baseline"
        );
        runtime
            .stream_slots
            .get_mut(&PaneId(2))
            .unwrap()
            .surface_baseline = SurfaceBaseline::Ready;
        runtime.poll_runtime_update();
        assert!(runtime.update_reconnecting.is_none());
    }

    fn connected_runtime_on_tab_six() -> HerdrRuntime {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("muxterm-test-update-handoff", "/unused")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.tabs = vec![
            TabInfo {
                id: TabId(1),
                name: "one".into(),
                active: false,
            },
            TabInfo {
                id: TabId(6),
                name: "six".into(),
                active: true,
            },
        ];
        runtime.panes = vec![
            PaneInfo {
                id: PaneId(1),
                tab: TabId(1),
                active: false,
                title: "a".into(),
                cols: 80,
                rows: 24,
            },
            PaneInfo {
                id: PaneId(6),
                tab: TabId(6),
                active: true,
                title: "b".into(),
                cols: 80,
                rows: 24,
            },
        ];
        runtime.active_tab = Some(TabId(6));
        runtime.active_pane = Some(PaneId(6));
        runtime.tab_to_herdr_tab.insert(TabId(1), "w1:t1".into());
        runtime.tab_to_herdr_tab.insert(TabId(6), "w1:t6".into());
        runtime.pane_to_herdr_pane.insert(PaneId(1), "w1:p1".into());
        runtime.pane_to_herdr_pane.insert(PaneId(6), "w1:p6".into());
        runtime
    }

    fn handoff_snapshot(workspace_id: &str, active_tab: &str) -> SessionSnapshot {
        SessionSnapshot::from_json(&serde_json::json!({
            "version": "0.9.1",
            "protocol": 19,
            "workspaces": [{
                "workspace_id": workspace_id,
                "label": "yaklang",
                "active_tab_id": active_tab
            }],
            "tabs": [
                {"tab_id": "w1:t1", "workspace_id": "w1", "label": "one"},
                {"tab_id": "w1:t6", "workspace_id": "w1", "label": "six"}
            ],
            "panes": [
                {"pane_id": "w1:p1", "workspace_id": "w1", "tab_id": "w1:t1", "label": "a"},
                {"pane_id": "w1:p6", "workspace_id": "w1", "tab_id": "w1:t6", "label": "b"}
            ],
            "layouts": [],
            "agents": []
        }))
        .unwrap()
    }

    #[test]
    fn handoff_keeps_the_current_tab_and_does_not_close_panes() {
        let mut runtime = connected_runtime_on_tab_six();
        runtime
            .session
            .publish_test_handoff("0.9.1", "0.8.0", handoff_snapshot("w1", "w1:t1"));
        runtime.poll_runtime_update();
        assert_eq!(runtime.active_tab, Some(TabId(6)));
        assert_eq!(runtime.active_pane, Some(PaneId(6)));
        assert_eq!(runtime.panes.len(), 2);
        assert_eq!(runtime.tabs.len(), 2);
        let changes = queued_state_changes(&runtime);
        assert!(
            changes.iter().all(|change| !matches!(
                change,
                StateChange::PaneClosed { .. }
                    | StateChange::TabClosed { .. }
                    | StateChange::ActiveTabChanged { .. }
            )),
            "{changes:?}"
        );
        let status = runtime.update_status().unwrap();
        assert!(
            status.message.contains("handed off") || status.message.contains("Keeping panes"),
            "{}",
            status.message
        );
    }

    #[test]
    fn handoff_snapshot_missing_this_workspace_does_not_close_it() {
        let mut runtime = connected_runtime_on_tab_six();
        runtime
            .session
            .publish_test_handoff("0.9.1", "0.8.0", handoff_snapshot("w9", "w1:t1"));
        runtime.poll_runtime_update();
        assert_eq!(runtime.panes.len(), 2);
        assert_eq!(runtime.tabs.len(), 2);
        assert_eq!(runtime.active_tab, Some(TabId(6)));
        let error = runtime.update_error.as_deref().unwrap_or("");
        assert!(error.contains("left running"), "{error}");
        let changes = queued_state_changes(&runtime);
        assert!(
            changes.iter().all(|change| !matches!(
                change,
                StateChange::PaneClosed { .. } | StateChange::TabClosed { .. }
            )),
            "{changes:?}"
        );
    }

    #[test]
    fn pane_snapshot_request_restarts_generation_waiting_for_full_frame() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(7);
        let mut slot = PaneStreamSlot::new(pane, "w1:p7", StreamMode::Observe);
        slot.generation = 3;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        slot.surface_baseline = SurfaceBaseline::Ready;
        slot.last_frame_seq = Some(44);
        runtime.stream_slots.insert(pane, slot);

        let outcome = runtime
            .execute(&Task::RequestPaneSnapshot { target: pane })
            .unwrap();

        assert_eq!(outcome, TaskOutcome::Done);
        let slot = runtime.stream_slots.get(&pane).unwrap();
        assert_eq!(slot.generation, 4);
        assert_eq!(slot.state, SlotState::Starting);
        assert_eq!(slot.surface_baseline, SurfaceBaseline::AwaitingFull);
        assert_eq!(slot.last_frame_seq, None);
    }

    fn agent_snapshot(
        status: HerdrAgentStatus,
        state_change_seq: u64,
        revision: u64,
        pane_agent: Option<&str>,
        include_agent: bool,
    ) -> SessionSnapshot {
        agent_snapshot_with(
            status,
            state_change_seq,
            revision,
            pane_agent,
            include_agent,
            false,
        )
    }

    fn agent_snapshot_with(
        status: HerdrAgentStatus,
        state_change_seq: u64,
        revision: u64,
        pane_agent: Option<&str>,
        include_agent: bool,
        screen_detection_skipped: bool,
    ) -> SessionSnapshot {
        SessionSnapshot {
            version: "0.8.0".into(),
            protocol: 19,
            focused_workspace_id: Some("w1".into()),
            focused_tab_id: Some("w1:t1".into()),
            focused_pane_id: Some("w1:p1".into()),
            workspaces: vec![WorkspaceRecord {
                workspace_id: "w1".into(),
                number: 1,
                label: "agent-workspace".into(),
                focused: true,
                pane_count: 1,
                tab_count: 1,
                active_tab_id: Some("w1:t1".into()),
                agent_status: HerdrAgentStatus::Idle,
                tokens: Default::default(),
                worktree: None,
            }],
            tabs: vec![TabRecord {
                tab_id: "w1:t1".into(),
                workspace_id: "w1".into(),
                number: 1,
                label: "agent".into(),
                focused: true,
                pane_count: 1,
                agent_status: HerdrAgentStatus::Idle,
            }],
            panes: vec![PaneRecord {
                pane_id: "w1:p1".into(),
                terminal_id: Some("term-1".into()),
                workspace_id: "w1".into(),
                tab_id: "w1:t1".into(),
                focused: true,
                cwd: Some("/repo".into()),
                foreground_cwd: Some("/repo".into()),
                label: Some("codex".into()),
                agent: pane_agent.map(str::to_string),
                title: Some("codex".into()),
                terminal_title: Some("codex".into()),
                terminal_title_stripped: Some("codex".into()),
                display_agent: Some("Codex".into()),
                agent_status: HerdrAgentStatus::Idle,
                state_labels: Default::default(),
                tokens: Default::default(),
                agent_session: None,
                scroll: None,
                revision,
                restore_error: None,
            }],
            layouts: vec![],
            agents: include_agent
                .then(|| AgentRecord {
                    terminal_id: Some("term-1".into()),
                    name: Some("codex".into()),
                    agent: Some("codex".into()),
                    title: Some("codex".into()),
                    terminal_title: Some("codex".into()),
                    terminal_title_stripped: Some("codex".into()),
                    display_agent: Some("Codex".into()),
                    agent_status: status,
                    screen_detection_skipped,
                    state_labels: Default::default(),
                    tokens: Default::default(),
                    agent_session: None,
                    workspace_id: "w1".into(),
                    tab_id: "w1:t1".into(),
                    pane_id: "w1:p1".into(),
                    focused: true,
                    launch_pending: false,
                    interactive_ready: true,
                    state_change_seq,
                    cwd: Some("/repo".into()),
                    foreground_cwd: Some("/repo".into()),
                    revision,
                })
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn tab_snapshot_does_not_replace_the_herdr_workspace_name() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let mut initial = agent_snapshot(HerdrAgentStatus::Idle, 0, 1, None, false);
        initial.workspaces[0].label = "legion-workspace".into();
        assert!(runtime.apply_snapshot(&initial, true));

        let mut tab_closed_snapshot = initial.clone();
        tab_closed_snapshot.workspaces[0].label = "second-tab-title".into();
        assert!(runtime.apply_snapshot_with_workspace_name(&tab_closed_snapshot, false, false,));
        assert_eq!(runtime.workspace_name, "legion-workspace");

        assert!(runtime.apply_snapshot_with_workspace_name(&tab_closed_snapshot, false, true,));
        assert_eq!(runtime.workspace_name, "second-tab-title");
    }

    #[test]
    fn agent_snapshot_accepts_new_state_and_rejects_old_state() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let idle = agent_snapshot(HerdrAgentStatus::Idle, 10, 10, Some("codex"), true);
        let working = agent_snapshot(HerdrAgentStatus::Working, 11, 11, Some("codex"), true);
        let old_idle = agent_snapshot(HerdrAgentStatus::Idle, 10, 10, Some("codex"), true);

        assert!(runtime.apply_snapshot(&idle, true));
        assert_eq!(
            runtime.pane_agent(&PaneId(1)).unwrap().status,
            PaneAgentStatus::Idle
        );
        assert!(runtime.apply_snapshot(&working, false));
        assert_eq!(
            runtime.pane_agent(&PaneId(1)).unwrap().status,
            PaneAgentStatus::Working
        );
        assert!(runtime.apply_snapshot(&old_idle, false));
        assert_eq!(
            runtime.pane_agent(&PaneId(1)).unwrap().status,
            PaneAgentStatus::Working,
            "旧 snapshot 不得把新 working 覆盖回 idle"
        );
    }

    #[test]
    fn incomplete_agent_snapshot_keeps_current_state_until_release_is_newer() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let working = agent_snapshot(HerdrAgentStatus::Working, 11, 11, Some("codex"), true);
        let omitted_but_pane_still_identified =
            agent_snapshot(HerdrAgentStatus::Idle, 0, 11, Some("codex"), false);
        let released = agent_snapshot(HerdrAgentStatus::Idle, 0, 12, None, false);

        assert!(runtime.apply_snapshot(&working, true));
        assert!(runtime.apply_snapshot(&omitted_but_pane_still_identified, false));
        assert_eq!(
            runtime.pane_agent(&PaneId(1)).unwrap().status,
            PaneAgentStatus::Working,
            "缺少 agents 条目但 pane 仍有 agent 身份时不得清空状态"
        );
        assert!(runtime.apply_snapshot(&released, false));
        assert!(
            runtime.pane_agent(&PaneId(1)).is_none(),
            "pane revision 前进后才允许接受 agent release"
        );
    }

    #[test]
    fn same_revision_omission_releases_when_pane_agent_identity_is_gone() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let blocked = agent_snapshot_with(HerdrAgentStatus::Blocked, 3, 4, Some("pi"), true, true);
        let released = agent_snapshot(HerdrAgentStatus::Idle, 0, 4, None, false);

        assert!(runtime.apply_snapshot(&blocked, true));
        assert!(runtime.apply_snapshot(&released, false));
        assert!(
            runtime.pane_agent(&PaneId(1)).is_none(),
            "release_agent 在同一 pane revision 上省略 agents 也必须释放"
        );
    }

    #[test]
    fn detector_status_after_hook_clear_accepts_unsequenced_done_and_same_revision_release() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let hook_working =
            agent_snapshot_with(HerdrAgentStatus::Working, 4, 1, Some("pi"), true, true);
        let detector_working =
            agent_snapshot_with(HerdrAgentStatus::Working, 4, 1, Some("pi"), true, false);
        let detector_done =
            agent_snapshot_with(HerdrAgentStatus::Done, 0, 1, Some("pi"), true, false);
        let released = agent_snapshot(HerdrAgentStatus::Idle, 0, 1, None, false);

        assert!(runtime.apply_snapshot(&hook_working, true));
        assert!(runtime.apply_snapshot(&detector_working, false));
        assert_eq!(
            runtime.pane_agent(&PaneId(1)).map(|agent| {
                (
                    agent.status,
                    agent.screen_detection_skipped,
                    agent.state_change_seq,
                )
            }),
            Some((PaneAgentStatus::Working, false, 4))
        );
        assert!(runtime.apply_snapshot(&detector_done, false));
        assert_eq!(
            runtime.pane_agent(&PaneId(1)).map(|agent| agent.status),
            Some(PaneAgentStatus::Done),
            "hook 清权后 detector Done（seq=0、同一 revision）必须覆盖 Working"
        );
        assert!(runtime.apply_snapshot(&released, false));
        assert!(
            runtime.pane_agent(&PaneId(1)).is_none(),
            "detector 已到 Done 后，同 revision 的 agents 省略必须释放"
        );
    }

    #[test]
    fn closing_pane_clears_agent_version_tombstone() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let working = agent_snapshot(HerdrAgentStatus::Working, 11, 11, Some("codex"), true);
        let closed = SessionSnapshot {
            panes: vec![],
            agents: vec![],
            ..agent_snapshot(HerdrAgentStatus::Idle, 0, 12, None, false)
        };

        assert!(runtime.apply_snapshot(&working, true));
        assert!(runtime.apply_snapshot(&closed, false));
        assert!(runtime.pane_agent(&PaneId(1)).is_none());
        assert!(runtime.agent_versions.is_empty());
    }

    /// Herdr public ids 使用 bijective base-32，不是十进制。用户真实 session
    /// 已出现 pP/pQ/pR；它们绝不能全部退化成 PaneId(0)。
    #[test]
    fn herdr_public_id_suffix_decodes_alphanumeric_ids() {
        assert_eq!(numeric_suffix("w2:p1"), 1);
        assert_eq!(numeric_suffix("w2:p9"), 9);
        assert_eq!(numeric_suffix("w2:pA"), 10);
        assert_eq!(numeric_suffix("w2:pP"), 22);
        assert_eq!(numeric_suffix("w2:pQ"), 23);
        assert_eq!(numeric_suffix("w2:pR"), 24);
        assert_eq!(numeric_suffix("w2:p0"), 32);
        assert_eq!(numeric_suffix("w2:p11"), 33);
    }

    /// Herdr 快照可能不返回 tab label（新建 tab 尚未命名时）。
    /// 此时 UI 必须回退到 public id 后缀的十进制形式（tA → "10"），
    /// 而不是显示空字符串或原始 bijective 编码。
    #[test]
    fn empty_tab_label_falls_back_to_decimal_suffix() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let snap = SessionSnapshot {
            version: "0.8.0".into(),
            protocol: 19,
            focused_workspace_id: Some("w1".into()),
            focused_tab_id: Some("w1:tA".into()),
            focused_pane_id: Some("w1:p1".into()),
            workspaces: vec![WorkspaceRecord {
                workspace_id: "w1".into(),
                number: 1,
                label: "ws".into(),
                focused: true,
                pane_count: 1,
                tab_count: 2,
                active_tab_id: Some("w1:tA".into()),
                agent_status: HerdrAgentStatus::Idle,
                tokens: Default::default(),
                worktree: None,
            }],
            tabs: vec![
                TabRecord {
                    tab_id: "w1:tA".into(),
                    workspace_id: "w1".into(),
                    number: 1,
                    label: String::new(),
                    focused: true,
                    pane_count: 1,
                    agent_status: HerdrAgentStatus::Idle,
                },
                TabRecord {
                    tab_id: "w1:tB".into(),
                    workspace_id: "w1".into(),
                    number: 2,
                    label: "named".into(),
                    focused: false,
                    pane_count: 1,
                    agent_status: HerdrAgentStatus::Idle,
                },
            ],
            panes: vec![],
            layouts: vec![],
            agents: vec![],
        };
        assert!(runtime.apply_snapshot(&snap, true));
        let names: Vec<&str> = runtime.tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["10", "named"],
            "空 label 回退十进制后缀，非空 label 原样保留"
        );
    }

    /// Herdr protocol 19 uses a zero pane rect for a background workspace
    /// before that workspace has a foreground viewport. The normalized
    /// Runtime model must never expose that wire sentinel to Workspace.
    #[test]
    fn zero_sized_background_layout_uses_last_or_default_terminal_size() {
        assert_eq!(normalize_pane_size(0, 0, None), (80, 24));
        assert_eq!(normalize_pane_size(0, 0, Some((132, 41))), (132, 41));
        assert_eq!(normalize_pane_size(54, 23, Some((132, 41))), (54, 23));
        assert_eq!(normalize_pane_size(0, 0, Some((0, 0))), (80, 24));
    }

    /// dogfood 0826：snapshot rect 76×12 不得变成 Hello；否则 htop Observe 锁死。
    #[test]
    fn hello_client_size_ignores_snapshot_split_rect() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        let pane = PaneId(5);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "htop".into(),
            cols: 76,
            rows: 12,
        });
        runtime.stream_slots.insert(
            pane,
            PaneStreamSlot::new(pane, "w2:p5", StreamMode::Observe),
        );
        assert_eq!(
            runtime.hello_client_size(pane),
            (DEFAULT_HERDR_COLS, DEFAULT_HERDR_ROWS),
            "无 GTK preferred 时 Hello 必须是默认 viewport，不是 split rect"
        );
        runtime.preferred_client_size = Some((132, 41));
        assert_eq!(runtime.hello_client_size(pane), (132, 41));
        assert!(
            !runtime.has_ui_allocation(pane),
            "窗口 preferred 不能代替 pane allocation"
        );
        runtime.preferred_client_size = None;
        assert!(
            !runtime.has_ui_allocation(pane),
            "没有 UI 格子时不得用 80×24 开流"
        );
        if let Some(slot) = runtime.stream_slots.get_mut(&pane) {
            slot.pending_resize = Some((140, 50));
        }
        assert_eq!(
            runtime.hello_client_size(pane),
            (140, 50),
            "pending_resize 优先于 preferred"
        );
    }

    /// dogfood 2030：GTK preferred 未到前不得 Control Hello（默认 80×24 SIGWINCH）。
    #[test]
    fn desired_mode_stays_observe_until_preferred_client_size() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        runtime.foreground = true;
        let pane = PaneId(5);
        runtime.active_pane = Some(pane);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "htop".into(),
            cols: 76,
            rows: 12,
        });
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[0]),
            StreamMode::Observe,
            "无 preferred 时 active 也只能 Observe"
        );
        runtime.preferred_client_size = Some((132, 41));
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[0]),
            StreamMode::Control
        );
    }

    /// PaneInfo 已与 frame 对齐时 ResizePane 仍必须写入 preferred（否则卡 80×24）。
    #[test]
    fn resize_pane_records_preferred_even_when_paneinfo_unchanged() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        let pane = PaneId(5);
        runtime.active_pane = Some(pane);
        runtime.foreground = true;
        runtime.status = BackendStatus::Connected;
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "htop".into(),
            cols: 132,
            rows: 41,
        });
        runtime.stream_slots.insert(
            pane,
            PaneStreamSlot::new(pane, "w2:p5", StreamMode::Observe),
        );
        assert!(runtime.preferred_client_size.is_none());
        let outcome = runtime
            .execute(&Task::ResizePane {
                target: pane,
                cols: 132,
                rows: 41,
            })
            .expect("resize");
        assert!(matches!(outcome, TaskOutcome::Done));
        assert_eq!(runtime.preferred_client_size, Some((132, 41)));
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[0]),
            StreamMode::Control,
            "preferred 写入后 active 应变 Control"
        );
    }

    /// attach 后还没有窗口 viewport 时，先不要用 80x24 开流：UI 一帧内
    /// 就会发 ResizeClient，先开流会白拿一整帧再按真实尺寸重排重发。
    #[test]
    fn first_stream_waits_briefly_for_the_window_viewport() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        runtime.active_tab = Some(TabId(1));
        runtime.active_pane = Some(PaneId(1));
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        runtime.ensure_stream_channels();

        runtime.reconcile_stream_modes();
        runtime.reconcile_stream_modes();
        assert_eq!(
            runtime.test_stream_starts(pane),
            0,
            "没有窗口尺寸时先等 ResizeClient，不要按 80x24 开流"
        );

        // UI 的第一次布局：窗口 viewport + 本 pane 的格子。
        runtime
            .execute(&Task::ResizeClient {
                cols: 186,
                rows: 44,
            })
            .expect("resize client");
        runtime
            .execute(&Task::ResizePane {
                target: pane,
                cols: 92,
                rows: 44,
            })
            .expect("resize pane");
        runtime.reconcile_stream_modes();
        assert_eq!(runtime.test_stream_starts(pane), 1);
        assert_eq!(runtime.hello_client_size(pane), (92, 44));
    }

    /// 没有 UI 的环境（CLI/测试）不能永远等下去：宽限到期后按默认尺寸开流。
    #[test]
    fn first_stream_starts_after_the_viewport_grace_expires() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        runtime.active_tab = Some(TabId(1));
        runtime.active_pane = Some(PaneId(2));
        let pane = PaneId(2);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "headless".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p2".into());
        runtime.ensure_stream_channels();
        runtime.initial_grace_deadline = Some(Instant::now() - Duration::from_millis(1));

        runtime.reconcile_stream_modes();
        assert_eq!(runtime.test_stream_starts(pane), 1);
        assert_eq!(runtime.hello_client_size(pane), (80, 24));
    }

    /// 切到另一个 tab 后，目标 pane 缓存的格子属于旧布局；Control Hello
    /// 必须等 UI 重新量一次，否则远端 TUI 会按旧格子重排、首帧被丢。
    #[test]
    fn tab_switch_waits_for_a_fresh_allocation_before_control_hello() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("muxterm-herdr-settle-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            reader.get_mut().write_all(b"{\"result\":{}}\n").unwrap();
        });

        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &socket)), "w1");
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        runtime.tabs.push(TabInfo {
            id: TabId(1),
            name: "one".into(),
            active: true,
        });
        runtime.tabs.push(TabInfo {
            id: TabId(2),
            name: "two".into(),
            active: false,
        });
        runtime.tab_to_herdr_tab.insert(TabId(2), "w1:t2".into());
        let pane = PaneId(9);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(2),
            active: false,
            title: "split".into(),
            cols: 92,
            rows: 44,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p9".into());
        // 旧 tab 布局里这个 pane 是全宽的 186x44；新 tab 里它只占半屏。
        runtime.preferred_client_size = Some((186, 44));
        runtime.pane_client_sizes.insert(pane, (186, 44));
        runtime.active_tab = Some(TabId(1));
        runtime.active_pane = Some(PaneId(1));
        runtime.ensure_stream_channels();

        assert_eq!(
            runtime
                .execute(&Task::SwitchTab { target: TabId(2) })
                .unwrap(),
            TaskOutcome::Done
        );
        runtime.reconcile_stream_modes();
        let slot = runtime.stream_slots.get(&pane).expect("slot");
        assert_eq!(
            slot.generation, 0,
            "刚切进 tab 不得用旧布局的 186x44 发 Control Hello"
        );

        // UI 量出新布局：立即开流，而且 Hello 用新格子。
        runtime
            .execute(&Task::ResizePane {
                target: pane,
                cols: 92,
                rows: 44,
            })
            .expect("resize");
        // 下一次 poll tick 的 reconcile 才会启动（与生产 drain_events 一致）。
        runtime.reconcile_stream_modes();
        let slot = runtime.stream_slots.get(&pane).expect("slot");
        assert_eq!(slot.generation, 1, "新 allocation 到达后必须开流");
        assert_eq!(runtime.hello_client_size(pane), (92, 44));
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 前端不会给格子没变的 pane 发 ResizePane。布局稳定期必须自己到期，
    /// 否则切页后一直停在旧像素。
    #[test]
    fn layout_settle_expires_without_a_new_allocation() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        let pane = PaneId(4);
        runtime.active_tab = Some(TabId(2));
        runtime.active_pane = Some(pane);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(2),
            active: true,
            title: "pane".into(),
            cols: 92,
            rows: 44,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p4".into());
        runtime.preferred_client_size = Some((92, 44));
        runtime.pane_client_sizes.insert(pane, (92, 44));
        runtime.ensure_stream_channels();
        runtime.layout_stale.insert(pane, Instant::now());

        runtime.reconcile_stream_modes();
        assert_eq!(runtime.test_stream_starts(pane), 0, "稳定期内不得开流");

        let later = Instant::now() + LAYOUT_SETTLE + Duration::from_millis(10);
        runtime.expire_layout_settle(later);
        assert_eq!(
            runtime.test_stream_starts(pane),
            1,
            "稳定期到期后必须用缓存格子开流"
        );
        assert_eq!(runtime.hello_client_size(pane), (92, 44));
    }

    /// Observe 只是只读画布，不会被布局稳定期拦住。
    #[test]
    fn layout_settle_does_not_block_observe_streams() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        runtime.preferred_client_size = Some((178, 50));
        runtime.active_tab = Some(TabId(1));
        runtime.active_pane = Some(PaneId(1));
        let hidden = PaneId(7);
        runtime.panes.push(PaneInfo {
            id: hidden,
            tab: TabId(3),
            active: false,
            title: "hidden".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(hidden, "w1:p7".into());
        runtime.ensure_stream_channels();
        runtime.layout_stale.insert(hidden, Instant::now());
        runtime.reconcile_stream_modes();
        assert_eq!(
            runtime.test_stream_starts(hidden),
            1,
            "Observe 不得被布局稳定期挡住"
        );
    }

    #[test]
    fn resize_client_records_preferred_viewport() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        runtime.status = BackendStatus::Connected;
        let outcome = runtime
            .execute(&Task::ResizeClient {
                cols: 178,
                rows: 50,
            })
            .expect("resize client");
        assert!(matches!(outcome, TaskOutcome::Done));
        assert_eq!(runtime.preferred_client_size, Some((178, 50)));
        assert!(
            !runtime.has_ui_allocation(PaneId(1)),
            "整窗 preferred 不能当 split pane 的 Hello，否则 178x50 再缩成 88x49"
        );
    }

    #[test]
    fn deferred_hello_is_not_retried_until_the_pane_has_a_grid() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w8",
        );
        runtime.foreground = true;
        runtime.preferred_client_size = Some((178, 50));
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(15);
        runtime.active_pane = Some(pane);
        runtime.active_tab = Some(TabId(1));
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: String::new(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w8:pF".into());
        runtime.ensure_stream_channels();
        runtime.reconcile_stream_modes();
        runtime.reconcile_stream_modes();
        let slot = runtime.stream_slots.get(&pane).unwrap();
        assert!(slot.awaiting_allocation);
        assert_eq!(slot.generation, 0, "没有格子时不得每轮 poll 都重开 Hello");
        runtime.pane_client_sizes.insert(pane, (88, 49));
        runtime.reconcile_stream_modes();
        let slot = runtime.stream_slots.get(&pane).unwrap();
        assert!(!slot.awaiting_allocation);
        assert_eq!(slot.generation, 1);
    }

    /// 隐藏 tab 的 pane 拿不到 ResizePane，但 Activity 仍要它的字节流。
    /// Control Hello 会用 Hello 里的尺寸写远端 PTY，才必须等格子；
    /// Observe 只是只读画布，不得被 awaiting_allocation 拦住。
    #[test]
    fn observe_stream_starts_without_a_pane_grid() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w8",
        );
        runtime.foreground = true;
        runtime.preferred_client_size = Some((178, 50));
        runtime.status = BackendStatus::Connected;
        let hidden = PaneId(21);
        runtime.active_pane = Some(PaneId(15));
        runtime.active_tab = Some(TabId(1));
        runtime.panes.push(PaneInfo {
            id: hidden,
            tab: TabId(4),
            active: false,
            title: String::new(),
            cols: 90,
            rows: 30,
        });
        runtime.pane_to_herdr_pane.insert(hidden, "w8:pK".into());
        runtime.ensure_stream_channels();
        runtime.reconcile_stream_modes();
        let slot = runtime.stream_slots.get(&hidden).unwrap();
        assert_eq!(slot.desired_mode, StreamMode::Observe);
        assert!(
            !slot.awaiting_allocation,
            "Observe 不得因为缺本 pane 格子而一直不开流"
        );
        assert_eq!(slot.generation, 1, "Observe 必须已经开流");
        // 开流用的 viewport 取窗口 preferred，不是默认 80×24。
        assert_eq!(runtime.hello_client_size(hidden), (178, 50));
    }

    /// 造一个可以开流的 runtime（socket 不存在 → worker 立刻失败）。
    fn runtime_with_panes(count: u32) -> HerdrRuntime {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.preferred_client_size = Some((80, 24));
        let (event_tx, event_rx) = super::super::observe::channel();
        let (start_tx, start_rx) = mpsc::channel();
        runtime.stream_tx = Some(event_tx);
        runtime.stream_rx = Some(event_rx);
        runtime.start_tx = Some(start_tx);
        runtime.start_rx = Some(start_rx);
        for index in 1..=count {
            let pane = PaneId(index);
            runtime.panes.push(PaneInfo {
                id: pane,
                tab: TabId(1),
                active: index == 1,
                title: format!("pane {index}"),
                cols: 80,
                rows: 24,
            });
            let herdr = format!("w1:p{index}");
            runtime.pane_to_herdr_pane.insert(pane, herdr.clone());
            runtime
                .stream_slots
                .insert(pane, PaneStreamSlot::new(pane, herdr, StreamMode::Observe));
            runtime.pane_client_sizes.insert(pane, (80, 24));
        }
        runtime
    }

    /// 一次 reconcile 不能给几十个 pane 同时开 SSH channel。
    ///
    /// 真实日志：50 个 pane 在同一毫秒开流，全部在 Welcome 阶段失败，然后
    /// 锁步重试 900 次/2min —— 用户看到的就是整机卡顿。开流必须限流排队。
    #[test]
    fn stream_starts_are_capped_and_queued() {
        let mut runtime = runtime_with_panes(6);
        for index in 1..=6 {
            runtime.start_stream_replacing(PaneId(index), StreamMode::Observe, false);
        }
        assert_eq!(
            runtime.stream_starts_inflight, MAX_CONCURRENT_STREAM_STARTS,
            "同时在飞的 start 必须被限流"
        );
        assert_eq!(
            runtime.stream_start_queue.len(),
            6 - MAX_CONCURRENT_STREAM_STARTS,
            "多出来的 pane 要排队：{:?}",
            runtime.stream_start_queue
        );
        // 同一个 pane 重复请求只保留一次（最后一次的 mode 生效）。
        runtime.start_stream_replacing(PaneId(6), StreamMode::Control, false);
        assert_eq!(
            runtime.stream_start_queue.len(),
            6 - MAX_CONCURRENT_STREAM_STARTS,
            "队列必须按 pane 去重"
        );
        assert!(runtime
            .stream_start_queue
            .iter()
            .any(|(pane, mode, _)| *pane == PaneId(6) && *mode == StreamMode::Control));
    }

    /// 用户正在看的 Control 流不能排在几十个后台 Observe 后面。
    #[test]
    fn control_streams_jump_the_start_queue() {
        let mut runtime = runtime_with_panes(4);
        // 先把闸门占满。
        for index in 1..=MAX_CONCURRENT_STREAM_STARTS as u32 {
            runtime.start_stream_replacing(PaneId(index), StreamMode::Observe, false);
        }
        runtime.start_stream_replacing(PaneId(3), StreamMode::Observe, false);
        runtime.start_stream_replacing(PaneId(4), StreamMode::Observe, false);
        assert_eq!(runtime.stream_start_queue.len(), 2);
        // 可见 pane 的 Control 请求插队。
        runtime.start_stream_replacing(PaneId(4), StreamMode::Control, true);
        assert_eq!(
            runtime
                .stream_start_queue
                .front()
                .map(|(pane, mode, _)| (*pane, *mode)),
            Some((PaneId(4), StreamMode::Control)),
            "Control 必须在队首：{:?}",
            runtime.stream_start_queue
        );
        assert_eq!(runtime.stream_start_queue.len(), 2, "去重后仍然只有 2 条");
    }

    /// 一个 start 回来就补位：限流不能把队列永久堵住。
    #[test]
    fn completing_a_start_pumps_the_next_queued_pane() {
        let mut runtime = runtime_with_panes(4);
        for index in 1..=4 {
            runtime.start_stream_replacing(PaneId(index), StreamMode::Observe, false);
        }
        assert_eq!(runtime.stream_starts_inflight, MAX_CONCURRENT_STREAM_STARTS);
        assert_eq!(runtime.stream_start_queue.len(), 2);
        let generation = runtime.stream_slots[&PaneId(1)].generation;
        let (start_tx, start_rx) = mpsc::channel();
        runtime.start_tx = Some(start_tx.clone());
        runtime.start_rx = Some(start_rx);
        start_tx
            .send(super::super::observe::StreamStartResult::Failed {
                pane: PaneId(1),
                generation,
                message: "read Welcome".into(),
            })
            .unwrap();
        let mut out = RuntimeBatch::default();
        runtime.drain_events(&mut out);
        assert_eq!(
            runtime.stream_starts_inflight, MAX_CONCURRENT_STREAM_STARTS,
            "释放一个名额后必须马上补位"
        );
        assert_eq!(
            runtime.stream_start_queue.len(),
            1,
            "队列要往前走：{:?}",
            runtime.stream_start_queue
        );
    }

    /// 连续失败要给整个 workspace 一个共同的冷却期，而不是每个 pane 各自
    /// 100/200/400ms 锁步重试。
    #[test]
    fn repeated_start_failures_open_a_workspace_cooldown() {
        let mut runtime = runtime_with_panes(1);
        let now = Instant::now();
        assert!(!runtime.stream_cooldown_active(now), "没失败过不该退避");
        for _ in 0..STREAM_STORM_THRESHOLD {
            runtime.note_stream_start_failure(now);
        }
        assert!(
            runtime.stream_cooldown_active(now),
            "连续失败后必须立刻退避"
        );
        assert!(
            !runtime.stream_cooldown_active(now + Duration::from_secs(9)),
            "冷却期必须有上限：{:?}",
            runtime.stream_cooldown_until
        );
        // 成功一次就把风暴计数清零。
        runtime.note_stream_start_success();
        assert!(!runtime.stream_cooldown_active(now));
        assert_eq!(runtime.stream_start_failures, 0);
    }

    /// 冷却期里被压下的 reconcile 意图不能丢：记成 Backoff，冷却结束后拉起。
    #[test]
    fn cooldown_defers_reconcile_intents_into_backoff() {
        let mut runtime = runtime_with_panes(2);
        let now = Instant::now();
        for _ in 0..STREAM_STORM_THRESHOLD {
            runtime.note_stream_start_failure(now);
        }
        runtime.reconcile_stream_modes();
        let cooldown = runtime.stream_cooldown_until.expect("cooldown");
        for index in 1..=2 {
            let slot = &runtime.stream_slots[&PaneId(index)];
            assert_eq!(slot.state, SlotState::Backoff);
            assert_eq!(slot.retry_at, Some(cooldown));
        }
        // 冷却到期（retry_at 已过）：重试闸门必须把它们拉起来。
        let expired = Instant::now() - Duration::from_millis(1);
        runtime.stream_cooldown_until = Some(expired);
        for index in 1..=2 {
            runtime
                .stream_slots
                .get_mut(&PaneId(index))
                .unwrap()
                .retry_at = Some(expired);
        }
        runtime.maybe_start_pending_retries(Instant::now());
        assert_eq!(
            runtime.stream_starts_inflight, 2,
            "冷却结束后必须补上被压下的流"
        );
    }

    /// 冷却期内 reconcile 不能再开流（切 tab / 焦点变化都会调它）。
    #[test]
    fn cooldown_suppresses_reconcile_restarts() {
        let mut runtime = runtime_with_panes(3);
        let now = Instant::now();
        for _ in 0..STREAM_STORM_THRESHOLD {
            runtime.note_stream_start_failure(now);
        }
        runtime.reconcile_stream_modes();
        assert_eq!(
            runtime.stream_starts_inflight, 0,
            "冷却期里 reconcile 不能开流"
        );
        assert!(runtime.stream_start_queue.is_empty());
    }

    /// 失败结果回来时，重试时间要推到全局冷却之后。
    #[test]
    fn failure_retry_waits_for_the_cooldown() {
        let mut runtime = runtime_with_panes(1);
        let pane = PaneId(1);
        let now = Instant::now();
        for _ in 0..STREAM_STORM_THRESHOLD {
            runtime.note_stream_start_failure(now);
        }
        let cooldown = runtime.stream_cooldown_until.expect("cooldown");
        let (start_tx, start_rx) = mpsc::channel();
        runtime.start_tx = Some(start_tx.clone());
        runtime.start_rx = Some(start_rx);
        runtime.stream_slots.get_mut(&pane).unwrap().state = SlotState::Starting;
        start_tx
            .send(super::super::observe::StreamStartResult::Failed {
                pane,
                generation: 0,
                message: "读 Herdr Welcome 失败".into(),
            })
            .unwrap();
        let mut out = RuntimeBatch::default();
        runtime.drain_events(&mut out);
        let slot = runtime.stream_slots.get(&pane).unwrap();
        assert_eq!(slot.state, SlotState::Backoff);
        assert!(
            slot.retry_at.is_some_and(|at| at >= cooldown),
            "重试必须等冷却结束：{:?} vs {:?}",
            slot.retry_at,
            Some(cooldown)
        );
    }

    #[test]
    fn identical_full_frames_are_not_replayed() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 7;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        runtime.stream_slots.insert(pane, slot);
        for (ordinal, seq) in [(1u64, 1u64), (2, 2)] {
            tx.send(PaneStreamEvent::Frame {
                pane,
                generation: 7,
                event_ordinal: ordinal,
                wire_seq: seq,
                bytes: b"SAME".to_vec(),
                width: 80,
                height: 24,
                full: true,
            })
            .unwrap();
        }
        let mut out = RuntimeBatch::default();
        runtime.drain_events(&mut out);
        let frames: Vec<_> = out
            .render
            .iter()
            .filter(|event| matches!(event, RenderEvent::PaneFrame { .. }))
            .collect();
        assert_eq!(frames.len(), 1, "相同 full frame 不得再次灌进 Surface");
    }

    #[test]
    fn same_full_frame_bytes_at_new_grid_are_replayed() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.preferred_client_size = Some((80, 24));
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 7;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        runtime.stream_slots.insert(pane, slot);
        let mut frames = 0;
        for (ordinal, seq, width) in [(1u64, 1u64, 80u16), (2, 2, 178)] {
            tx.send(PaneStreamEvent::Frame {
                pane,
                generation: 7,
                event_ordinal: ordinal,
                wire_seq: seq,
                bytes: b"\x1b[H".to_vec(),
                width,
                height: 24,
                full: true,
            })
            .unwrap();
            let mut out = RuntimeBatch::default();
            runtime.drain_events(&mut out);
            frames += out
                .render
                .iter()
                .filter(|event| matches!(event, RenderEvent::PaneFrame { .. }))
                .count();
        }
        assert_eq!(frames, 2, "相同字节在新格子上必须重画完整帧");
    }

    #[test]
    fn identical_full_frame_after_stream_takeover_keeps_existing_surface() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "shell".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        runtime.stream_slots.insert(pane, slot);
        let frame = |generation| PaneStreamEvent::Frame {
            pane,
            generation,
            event_ordinal: 1,
            wire_seq: 1,
            bytes: b"SAME_SCREEN".to_vec(),
            width: 80,
            height: 24,
            full: true,
        };
        tx.send(frame(1)).unwrap();
        let mut first = RuntimeBatch::default();
        runtime.drain_events(&mut first);
        assert!(first
            .render
            .iter()
            .any(|event| matches!(event, RenderEvent::PaneFrame { .. })));

        runtime.start_stream_replacing(pane, StreamMode::Observe, false);
        let slot = runtime.stream_slots.get_mut(&pane).unwrap();
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        tx.send(frame(2)).unwrap();
        let mut second = RuntimeBatch::default();
        runtime.drain_events(&mut second);
        assert!(
            second
                .render
                .iter()
                .all(|event| !matches!(event, RenderEvent::PaneFrame { .. })),
            "相同内容的 Control/Observe 新流不得重新绘制现有 Surface"
        );
    }

    #[test]
    fn full_frame_after_incremental_output_replaces_changed_surface() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "shell".into(),
            cols: 80,
            rows: 24,
        });
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        runtime.stream_slots.insert(pane, slot);
        let mut frames = 0;
        for (ordinal, seq, full, bytes) in [
            (1, 1, true, b"BASE".as_slice()),
            (2, 2, false, b"CHANGED".as_slice()),
            (3, 3, true, b"BASE".as_slice()),
        ] {
            tx.send(PaneStreamEvent::Frame {
                pane,
                generation: 1,
                event_ordinal: ordinal,
                wire_seq: seq,
                bytes: bytes.to_vec(),
                width: 80,
                height: 24,
                full,
            })
            .unwrap();
            let mut out = RuntimeBatch::default();
            runtime.drain_events(&mut out);
            frames += out
                .render
                .iter()
                .filter(|event| matches!(event, RenderEvent::PaneFrame { .. }))
                .count();
        }
        assert_eq!(
            frames, 2,
            "中途发生增量变化后，旧 full 内容必须重新覆盖屏幕"
        );
    }

    #[test]
    fn mouse_capture_before_the_first_frame_still_arms_the_surface() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w8",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(13);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(2),
            active: true,
            title: "grok".into(),
            cols: 88,
            rows: 49,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w8:pD".into());
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w8:pD", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        runtime.stream_slots.insert(pane, slot);

        tx.send(PaneStreamEvent::MouseCapture {
            pane,
            generation: 1,
            event_ordinal: 1,
            enabled: true,
            sgr_pixels: false,
        })
        .unwrap();
        let mut early = RuntimeBatch::default();
        runtime.drain_events(&mut early);
        assert!(
            early.render.is_empty(),
            "第一帧之前不能把鼠标模式写进还没准备好的 Surface"
        );

        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 1,
            event_ordinal: 2,
            wire_seq: 1,
            bytes: b"GROK".to_vec(),
            width: 88,
            height: 49,
            full: true,
        })
        .unwrap();
        let mut out = RuntimeBatch::default();
        runtime.drain_events(&mut out);
        let frames: Vec<_> = out
            .render
            .iter()
            .filter_map(|event| match event {
                RenderEvent::PaneFrame { data, .. } => Some(data.as_slice()),
                RenderEvent::PaneOutput { .. } => {
                    panic!("鼠标模式必须写进 full frame，不能单独排队被下一帧丢掉")
                }
                _ => None,
            })
            .collect();
        assert_eq!(frames.len(), 1);
        assert!(
            frames[0].ends_with(b"\x1b[?1003h\x1b[?1006h"),
            "full 末尾必须是 hover/click 用的 1003+1006，got {:?}",
            frames[0]
        );
        assert!(
            frames[0].windows(b"GROK".len()).any(|w| w == b"GROK"),
            "补模式不能盖掉画面"
        );

        tx.send(PaneStreamEvent::MouseCapture {
            pane,
            generation: 1,
            event_ordinal: 3,
            enabled: true,
            sgr_pixels: false,
        })
        .unwrap();
        let mut live = RuntimeBatch::default();
        runtime.drain_events(&mut live);
        assert!(
            live.render.iter().any(|event| {
                matches!(event, RenderEvent::PaneOutput { data, .. }
                    if data.windows(b"\x1b[?1003h".len()).any(|w| w == b"\x1b[?1003h"))
            }),
            "已经 Ready 的 pane 收到 MouseCapture 必须立刻交给 Surface"
        );

        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 1,
            event_ordinal: 4,
            wire_seq: 2,
            bytes: b"GROK2".to_vec(),
            width: 88,
            height: 49,
            full: true,
        })
        .unwrap();
        let mut again = RuntimeBatch::default();
        runtime.drain_events(&mut again);
        let again_frames: Vec<_> = again
            .render
            .iter()
            .filter_map(|event| match event {
                RenderEvent::PaneFrame { data, .. } => Some(data.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(again_frames.len(), 1);
        assert!(
            again_frames[0].ends_with(b"\x1b[?1003h\x1b[?1006h"),
            "下一帧 full 必须再次把鼠标模式写进帧内，避免前端清掉上一轮增量。got {:?}",
            again_frames[0]
        );
    }

    #[test]
    fn superseded_full_frame_still_carries_mouse_mode() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w8",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(13);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(2),
            active: true,
            title: "grok".into(),
            cols: 88,
            rows: 49,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w8:pD".into());
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w8:pD", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        runtime.stream_slots.insert(pane, slot);
        tx.send(PaneStreamEvent::MouseCapture {
            pane,
            generation: 1,
            event_ordinal: 1,
            enabled: true,
            sgr_pixels: false,
        })
        .unwrap();
        for (ordinal, bytes) in [(2u64, &b"GROK1"[..]), (3, &b"GROK2"[..])] {
            tx.send(PaneStreamEvent::Frame {
                pane,
                generation: 1,
                event_ordinal: ordinal,
                wire_seq: ordinal,
                bytes: bytes.to_vec(),
                width: 88,
                height: 49,
                full: true,
            })
            .unwrap();
        }
        let mut out = RuntimeBatch::default();
        runtime.drain_events(&mut out);
        let frames: Vec<_> = out
            .render
            .iter()
            .filter_map(|event| match event {
                RenderEvent::PaneFrame { data, .. } => Some(data.as_slice()),
                RenderEvent::PaneOutput { .. } => panic!("合并后的帧必须自己带上鼠标模式"),
                _ => None,
            })
            .collect();
        assert_eq!(frames.len(), 1, "同一轮只留最后一帧");
        assert!(frames[0]
            .windows(b"GROK2".len())
            .any(|window| window == b"GROK2"));
        assert!(!frames[0]
            .windows(b"GROK1".len())
            .any(|window| window == b"GROK1"));
        assert!(frames[0].ends_with(b"\x1b[?1003h\x1b[?1006h"));
    }

    #[test]
    fn first_hello_waits_for_pane_allocation_not_window_preferred() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w8",
        );
        let pane = PaneId(15);
        runtime.preferred_client_size = Some((178, 50));
        runtime.stream_slots.insert(
            pane,
            PaneStreamSlot::new(pane, "w8:pF", StreamMode::Observe),
        );
        assert!(!runtime.has_ui_allocation(pane), "只有窗口格子时不得开流");
        runtime.pane_client_sizes.insert(pane, (88, 49));
        assert!(runtime.has_ui_allocation(pane));
        assert_eq!(runtime.hello_client_size(pane), (88, 49));
    }

    #[test]
    fn live_control_is_kept_when_desired_observe() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w8",
        );
        runtime.foreground = true;
        runtime.preferred_client_size = Some((88, 49));
        let pane = PaneId(15);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(6),
            active: true,
            title: String::new(),
            cols: 88,
            rows: 49,
        });
        runtime.active_tab = Some(TabId(6));
        runtime.active_pane = Some(pane);
        runtime.pane_client_sizes.insert(pane, (88, 49));
        runtime.pane_to_herdr_pane.insert(pane, "w8:pF".into());
        let mut slot = PaneStreamSlot::new(pane, "w8:pF", StreamMode::Control);
        slot.generation = 4;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        runtime.stream_slots.insert(pane, slot);

        runtime.foreground = false;
        runtime.reconcile_stream_modes();
        assert_eq!(
            runtime.stream_slots.get(&pane).unwrap().generation,
            4,
            "切走 Workspace 不得拆 Control 流"
        );
        assert_eq!(
            runtime.stream_slots.get(&pane).unwrap().actual_mode,
            Some(StreamMode::Control)
        );
    }

    /// 帧尺寸变化必须先发 PaneResized，再让 Surface 吃 PaneFrame。
    #[test]
    fn frame_size_change_emits_pane_resized_before_frame() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(5);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "htop".into(),
            cols: 76,
            rows: 12,
        });
        let (tx, rx) = std::sync::mpsc::channel();
        runtime.stream_tx = Some(tx);
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w2:p5", StreamMode::Observe);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        slot.surface_baseline = SurfaceBaseline::AwaitingFull;
        runtime.stream_slots.insert(pane, slot);

        runtime
            .stream_tx
            .as_ref()
            .unwrap()
            .send(PaneStreamEvent::Frame {
                pane,
                generation: 1,
                event_ordinal: 1,
                wire_seq: 1,
                bytes: b"HTOP".to_vec(),
                width: 132,
                height: 41,
                full: true,
            })
            .unwrap();
        runtime.drain_stream();

        let mut saw_resized = false;
        let mut saw_frame_after = false;
        let events = queued_state_changes(&runtime);
        for ev in &events {
            match ev {
                StateChange::PaneResized {
                    pane: p,
                    cols: 132,
                    rows: 41,
                } if *p == pane => {
                    saw_resized = true;
                }
                StateChange::PaneFrame { pane: p, .. } if *p == pane => {
                    assert!(saw_resized, "PaneResized 必须先于 PaneFrame");
                    saw_frame_after = true;
                }
                _ => {}
            }
        }
        assert!(saw_resized && saw_frame_after);
        assert_eq!(
            runtime
                .panes
                .iter()
                .find(|p| p.id == pane)
                .map(|p| (p.cols, p.rows)),
            Some((132, 41))
        );
    }

    #[test]
    fn stale_frame_after_pane_allocation_does_not_shrink_surface() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        runtime.status = BackendStatus::Connected;
        runtime.preferred_client_size = Some((178, 50));
        let pane = PaneId(5);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "shell".into(),
            cols: 178,
            rows: 50,
        });
        runtime.pane_client_sizes.insert(pane, (178, 50));
        let (tx, rx) = std::sync::mpsc::channel();
        runtime.stream_tx = Some(tx);
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w2:p5", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        slot.surface_baseline = SurfaceBaseline::AwaitingFull;
        runtime.stream_slots.insert(pane, slot);

        for (event_ordinal, wire_seq, width, height) in [(1, 1, 80, 24), (2, 2, 178, 50)] {
            runtime
                .stream_tx
                .as_ref()
                .unwrap()
                .send(PaneStreamEvent::Frame {
                    pane,
                    generation: 1,
                    event_ordinal,
                    wire_seq,
                    bytes: b"SHELL".to_vec(),
                    width,
                    height,
                    full: true,
                })
                .unwrap();
            runtime.drain_stream();
            assert_eq!(
                runtime
                    .panes
                    .iter()
                    .find(|candidate| candidate.id == pane)
                    .map(|candidate| (candidate.cols, candidate.rows)),
                Some((178, 50)),
            );
            let events = queued_state_changes(&runtime);
            assert!(
                !events.iter().any(|event| {
                    matches!(
                        event,
                        StateChange::PaneResized { pane: id, cols: 80, rows: 24 }
                            if *id == pane
                    )
                }),
                "stale frame must not resize the allocated pane",
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| {
                        matches!(event, StateChange::PaneFrame { pane: id, .. } if *id == pane)
                    })
                    .count(),
                if wire_seq == 1 { 0 } else { 1 },
            );
            if width == 80 {
                assert_eq!(
                    runtime
                        .stream_slots
                        .get(&pane)
                        .and_then(|slot| slot.pending_resize),
                    None,
                    "80x24 placeholder must not schedule another resize"
                );
                assert_eq!(
                    runtime
                        .stream_slots
                        .get(&pane)
                        .map(|slot| slot.stale_repaint_count),
                    Some(0)
                );
            }
        }
    }

    #[test]
    fn stale_live_frame_requests_allocated_repaint_without_painting() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w4",
        );
        runtime.status = BackendStatus::Connected;
        runtime.preferred_client_size = Some((88, 50));
        let pane = PaneId(34);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "grok".into(),
            cols: 88,
            rows: 50,
        });
        runtime.pane_client_sizes.insert(pane, (88, 50));
        let (tx, rx) = std::sync::mpsc::channel();
        runtime.stream_tx = Some(tx);
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w4:p12", StreamMode::Control);
        slot.generation = 2;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        slot.surface_baseline = SurfaceBaseline::Ready;
        runtime.stream_slots.insert(pane, slot);

        for (event_ordinal, wire_seq) in [(1, 1), (2, 2), (3, 3)] {
            runtime
                .stream_tx
                .as_ref()
                .unwrap()
                .send(PaneStreamEvent::Frame {
                    pane,
                    generation: 2,
                    event_ordinal,
                    wire_seq,
                    bytes: b"GROK".to_vec(),
                    width: 85,
                    height: 50,
                    full: true,
                })
                .unwrap();
            runtime.drain_stream();
            let slot = runtime.stream_slots.get(&pane).unwrap();
            assert_eq!(slot.pending_resize, Some((88, 50)));
            let expected_repaints = u8::try_from(event_ordinal).unwrap_or(2).min(2);
            assert_eq!(slot.stale_repaint_count, expected_repaints);
            assert!(
                !queued_state_changes(&runtime).iter().any(|event| {
                    matches!(event, StateChange::PaneFrame { pane: id, .. } if *id == pane)
                }),
                "a mismatched live frame must not paint"
            );
        }

        runtime
            .stream_tx
            .as_ref()
            .unwrap()
            .send(PaneStreamEvent::Frame {
                pane,
                generation: 2,
                event_ordinal: 4,
                wire_seq: 4,
                bytes: b"GROK-LIVE".to_vec(),
                width: 88,
                height: 50,
                full: true,
            })
            .unwrap();
        runtime.drain_stream();
        assert_eq!(
            queued_state_changes(&runtime)
                .iter()
                .filter(|event| {
                    matches!(event, StateChange::PaneFrame { pane: id, .. } if *id == pane)
                })
                .count(),
            1
        );
        let slot = runtime.stream_slots.get(&pane).unwrap();
        assert_eq!(slot.stale_repaint_count, 0);
        assert_eq!(slot.stale_repaint_size, None);
    }

    #[test]
    fn stream_restart_keeps_each_panes_allocated_size() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        // 使用 Starting slot 模拟异步握手，协调不启动真实 socket。
        runtime.preferred_client_size = Some((80, 24));
        for (id, size) in [(PaneId(1), (160, 48)), (PaneId(2), (80, 23))] {
            runtime.panes.push(PaneInfo {
                id,
                tab: TabId(1),
                active: id == PaneId(1),
                title: String::new(),
                cols: size.0,
                rows: size.1,
            });
            let mut slot = PaneStreamSlot::new(id, format!("w2:p{}", id.0), StreamMode::Observe);
            slot.state = SlotState::Starting;
            runtime.stream_slots.insert(id, slot);
            runtime.resize_control_stream(id, size.0, size.1).unwrap();
            // 发出 resize 或 mode 切换后 pending 会清空；已知尺寸必须保留。
            runtime
                .stream_slots
                .get_mut(&id)
                .unwrap()
                .drop_pending_input("mode-switch");
        }
        assert_eq!(runtime.hello_client_size(PaneId(1)), (160, 48));
        assert_eq!(runtime.hello_client_size(PaneId(2)), (80, 23));
    }

    #[test]
    fn observe_live_resize_updates_preferred_client_size() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        let pane = PaneId(5);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "htop".into(),
            cols: 76,
            rows: 12,
        });
        let mut slot = PaneStreamSlot::new(pane, "w2:p5", StreamMode::Observe);
        slot.generation = 1;
        slot.state = SlotState::Starting;
        slot.actual_mode = Some(StreamMode::Observe);
        runtime.stream_slots.insert(pane, slot);

        // Starting：latest-wins 暂存；不得因 snapshot 尺寸 early-return。
        runtime
            .resize_control_stream(pane, 132, 41)
            .expect("observe starting resize");
        assert_eq!(runtime.preferred_client_size, Some((132, 41)));
        assert_eq!(
            runtime
                .stream_slots
                .get(&pane)
                .and_then(|s| s.pending_resize),
            Some((132, 41))
        );
    }

    /// test-2026-1010-1103：分屏把新 pane 量成 88×12 后，下一个 Observe
    /// 也从 12 行 Hello。矮格子只属于那一格，窗口 preferred 保持 88×50。
    #[test]
    fn smaller_split_pane_does_not_replace_window_preferred() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w4",
        );
        for (id, herdr) in [(PaneId(1), "w4:p1"), (PaneId(2), "w4:p2")] {
            runtime.panes.push(PaneInfo {
                id,
                tab: TabId(1),
                active: id == PaneId(1),
                title: String::new(),
                cols: 80,
                rows: 24,
            });
            let mut slot = PaneStreamSlot::new(id, herdr, StreamMode::Observe);
            slot.state = SlotState::Starting;
            runtime.stream_slots.insert(id, slot);
        }

        runtime
            .resize_control_stream(PaneId(1), 88, 50)
            .expect("window pane resize");
        assert_eq!(runtime.preferred_client_size, Some((88, 50)));

        runtime
            .resize_control_stream(PaneId(2), 88, 12)
            .expect("split child resize");
        assert_eq!(
            runtime.preferred_client_size,
            Some((88, 50)),
            "12 行的分屏子 pane 不能变成下一个 Observe 的 Hello"
        );
        assert_eq!(runtime.hello_client_size(PaneId(2)), (88, 12));
        assert_eq!(
            runtime.hello_client_size(PaneId(3)),
            (88, 50),
            "还没量过的 pane 继续用窗口格子"
        );

        runtime
            .resize_control_stream(PaneId(1), 80, 40)
            .expect("window pane shrink");
        assert_eq!(
            runtime.preferred_client_size,
            Some((80, 40)),
            "窗口 pane 自己变小仍要更新 preferred"
        );
    }

    #[test]
    fn new_tab_mutation_keeps_explicit_workdir() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime
            .execute(&Task::NewTab {
                name: None,
                command: None,
                workdir: Some("/tmp/a".into()),
            })
            .expect("NewTab 入队");
        let pending = runtime
            .mutation_queue
            .next_undispatched()
            .expect("NewTab 必须还在队列里");
        assert_eq!(pending.workdir.as_deref(), Some("/tmp/a"));
    }

    #[test]
    fn new_tab_wire_sends_expanded_project_directory() {
        let params = new_tab_params(
            "w8",
            None,
            Some("~/projects/legion"),
            true,
            None,
            Some("/home/wlz"),
        );
        assert_eq!(params["workspace_id"], "w8");
        assert_eq!(params["cwd"], "/home/wlz/projects/legion");
        assert_eq!(params["focus"], true);
        assert!(params.get("label").is_none());
    }

    #[test]
    fn split_pane_wire_targets_explicit_pane_and_workspace() {
        let params = split_pane_params("w28", "w28:p1", "right", Some("/tmp"), None);
        assert_eq!(params["workspace_id"], "w28");
        assert_eq!(params["target_pane_id"], "w28:p1");
        assert_eq!(params["direction"], "right");
        assert_eq!(params["cwd"], "/tmp");
        assert!(
            params.get("pane_id").is_none(),
            "pane.split 不认 pane_id；缺 target_pane_id 时 Herdr 会落到服务端焦点 pane"
        );
    }

    #[test]
    fn split_pane_dispatch_sends_target_and_workspace_on_the_wire() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("muxterm-herdr-split-wire-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                std::io::BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let response = if request["method"] == "pane.split" {
                    r#"{"result":{"pane":{"pane_id":"w28:p2"}}}"#
                } else {
                    r#"{"result":{}}"#
                };
                stream
                    .write_all(format!("{response}\n").as_bytes())
                    .unwrap();
                requests.push(request);
            }
            requests
        });
        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &socket)), "w28");
        runtime.status = BackendStatus::Connected;
        runtime.tabs.push(TabInfo {
            id: TabId(1),
            name: "one".into(),
            active: true,
        });
        runtime.tab_to_herdr_tab.insert(TabId(1), "w28:t1".into());
        runtime.panes.push(PaneInfo {
            id: PaneId(1),
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime
            .pane_to_herdr_pane
            .insert(PaneId(1), "w28:p1".into());
        runtime
            .execute(&Task::SplitPane {
                target: Some(PaneId(1)),
                dir: SplitDir::Horizontal,
                command: None,
                workdir: None,
            })
            .expect("SplitPane 入队");
        runtime.tick_mutations(Instant::now());
        let requests = server.join().unwrap();
        let split = requests
            .iter()
            .find(|request| request["method"] == "pane.split")
            .expect("必须发出 pane.split");
        assert_eq!(split["params"]["workspace_id"], "w28");
        assert_eq!(split["params"]["target_pane_id"], "w28:p1");
        assert_eq!(split["params"]["direction"], "right");
        assert!(split["params"].get("pane_id").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ssh_project_tilde_becomes_remote_directory_not_home() {
        assert_eq!(
            herdr_launch_directory("~/projects/legion", true, Some("/home/wlz")).as_deref(),
            Some("/home/wlz/projects/legion")
        );
        assert_eq!(
            herdr_launch_directory("$HOME/projects/legion", true, Some("/home/wlz")).as_deref(),
            Some("/home/wlz/projects/legion")
        );
        assert_eq!(
            herdr_launch_directory("~", true, Some("/home/wlz")).as_deref(),
            Some("/home/wlz")
        );
        // 没有远端 HOME 时不能送出 `~/...`，也不能用本机 HOME 代替。
        assert_eq!(
            herdr_launch_directory("~/projects/legion", true, None),
            None
        );
        assert_eq!(
            herdr_launch_directory("/projects/legion", true, None).as_deref(),
            Some("/projects/legion")
        );
        assert_eq!(herdr_launch_directory("w8", true, Some("/home/wlz")), None);
        assert_eq!(
            herdr_launch_directory("~other/projects", true, Some("/home/wlz")),
            None
        );
    }

    #[test]
    fn local_tilde_uses_local_home_not_remote_home() {
        let home = std::env::var("HOME").expect("HOME");
        let got = herdr_launch_directory("~/projects/legion", false, Some("/home/remote"))
            .expect("本地 ~ 必须展开");
        assert_eq!(got, format!("{home}/projects/legion"));
        assert_ne!(got, "/home/remote/projects/legion");
    }

    #[test]
    fn new_tab_wire_omits_unexpanded_remote_tilde() {
        let params = new_tab_params("w8", None, Some("~/projects/legion"), true, None, None);
        assert!(params.get("cwd").is_none());
        assert!(params.get("label").is_none());
    }

    #[test]
    fn new_ssh_tab_starts_with_utf8_locale() {
        let params = new_tab_params("w8", None, None, true, Some("C.utf8"), None);
        assert_eq!(params["env"]["LANG"], "C.utf8");
        assert_eq!(params["env"]["LC_ALL"], "C.utf8");
    }

    #[test]
    fn new_local_tab_does_not_override_its_locale() {
        let params = new_tab_params("w8", None, None, false, None, None);
        assert!(params.get("env").is_none());
    }

    #[test]
    fn new_tab_without_project_path_uses_existing_workspace_directory() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let mut snapshot = agent_snapshot(HerdrAgentStatus::Idle, 0, 0, None, false);
        snapshot.panes[0].cwd = Some("/projects/legion".into());
        assert!(runtime.apply_snapshot(&snapshot, true));
        let fallback = runtime.workspace_default_cwd.clone();
        runtime
            .execute(&Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        let pending = runtime.mutation_queue.next_undispatched().unwrap();
        assert_eq!(
            pending.workdir, None,
            "workspace 目录在派发时取，不在入队时写死"
        );
        assert_eq!(
            new_tab_cwd(pending.workdir.as_deref(), fallback.as_deref(), false, None),
            Some("/projects/legion".into())
        );
    }

    #[test]
    fn latched_home_does_not_hide_a_later_project_checkout() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let mut home = agent_snapshot(HerdrAgentStatus::Idle, 0, 0, None, false);
        home.panes[0].cwd = Some("/home/wlz".into());
        assert!(runtime.apply_snapshot(&home, true));
        let mut project = agent_snapshot(HerdrAgentStatus::Idle, 0, 0, None, false);
        project.workspaces[0].worktree =
            Some(crate::runtime::herdr::session::WorkspaceWorktreeRecord {
                repo_key: "/projects/legion/.git".into(),
                repo_name: "legion".into(),
                repo_root: "/projects/legion".into(),
                checkout_path: "/projects/legion".into(),
                linked: false,
            });
        project.panes[0].cwd = Some("/home/wlz".into());
        assert!(runtime.apply_snapshot(&project, false));
        let fallback = runtime.workspace_default_cwd.clone();
        runtime
            .execute(&Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        let pending = runtime.mutation_queue.next_undispatched().unwrap();
        assert_eq!(pending.workdir, None);
        assert_eq!(
            new_tab_cwd(pending.workdir.as_deref(), fallback.as_deref(), false, None),
            Some("/projects/legion".into())
        );
    }

    /// NewTab 的启动目录优先级：请求值 → workspace 已知目录。
    ///
    /// 回归：请求值是旧的 attach token / 远端无法展开的 `~/...` 时，
    /// 旧实现直接把 invalid 值发出去，远端就落到 home。
    #[test]
    fn new_tab_cwd_prefers_the_request_and_falls_back_to_the_workspace() {
        // 本地：请求值是绝对路径，直接用。
        assert_eq!(
            new_tab_cwd(Some("/tmp/x"), Some("/srv/checkout"), false, None),
            Some("/tmp/x".into())
        );
        // 请求值是 attach token：回退到 checkout。
        assert_eq!(
            new_tab_cwd(Some("wT"), Some("/srv/checkout"), false, None),
            Some("/srv/checkout".into())
        );
        // SSH 且没有远端 home：`~/repo` 无法展开，回退到 checkout。
        assert_eq!(
            new_tab_cwd(Some("~/repo"), Some("/srv/checkout"), true, None),
            Some("/srv/checkout".into())
        );
        // 没有请求值：用 workspace 目录。
        assert_eq!(
            new_tab_cwd(None, Some("/srv/checkout"), false, None),
            Some("/srv/checkout".into())
        );
        // 两边都没有：不发 cwd，让 Herdr 用它自己的默认值。
        assert_eq!(new_tab_cwd(None, None, false, None), None);
    }

    /// 回退必须在派发时读最新 workspace 目录，不能在入队时就写死。
    #[test]
    fn new_tab_defers_the_workspace_fallback_to_dispatch() {
        use crate::runtime::Runtime as _;
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        runtime.status = BackendStatus::Connected;
        runtime.workspace_default_cwd = Some("/srv/old-checkout".into());
        let outcome = runtime
            .execute(&Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        assert!(matches!(outcome, TaskOutcome::Accepted { .. }));
        let pending = runtime.mutation_queue.head_mut().expect("queued");
        assert_eq!(pending.workdir, None, "入队时不能烘焙回退值");
        // 快照后到：派发时用新的 checkout。
        runtime.workspace_default_cwd = Some("/srv/new-checkout".into());
        assert_eq!(
            new_tab_cwd(None, runtime.workspace_default_cwd.as_deref(), false, None),
            Some("/srv/new-checkout".into())
        );
    }

    fn explicit_project_path_wins_over_latched_home() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let mut home = agent_snapshot(HerdrAgentStatus::Idle, 0, 0, None, false);
        home.panes[0].cwd = Some("/home/wlz".into());
        assert!(runtime.apply_snapshot(&home, true));
        runtime
            .execute(&Task::NewTab {
                name: None,
                command: None,
                workdir: Some("~/projects/legion".into()),
            })
            .unwrap();
        let pending = runtime.mutation_queue.next_undispatched().unwrap();
        assert_eq!(pending.workdir.as_deref(), Some("~/projects/legion"));
        let params = new_tab_params(
            "w1",
            None,
            pending.workdir.as_deref(),
            true,
            None,
            Some("/home/wlz"),
        );
        assert_eq!(params["cwd"], "/home/wlz/projects/legion");
    }

    #[test]
    fn close_tab_sends_wire_request_without_waiting_for_ssh_response() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("muxterm-herdr-close-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (request_tx, request_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            request_tx
                .send(serde_json::from_str::<serde_json::Value>(&line).unwrap())
                .unwrap();
            release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            reader.get_mut().write_all(b"{\"result\":{}}\n").unwrap();
        });
        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &socket)), "w1");
        runtime.status = BackendStatus::Connected;
        runtime.tab_to_herdr_tab.insert(TabId(2), "w1:t2".into());

        assert_eq!(
            runtime
                .execute(&Task::CloseTab { target: TabId(2) })
                .unwrap(),
            TaskOutcome::Done
        );
        let request = request_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(request["method"], "tab.close");
        assert_eq!(request["params"]["tab_id"], "w1:t2");
        assert!(
            runtime.pending_closes.contains_key(&TabId(2)),
            "未收到响应也必须已返回事件泵"
        );
        release_tx.send(()).unwrap();
        server.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !runtime.pending_closes.is_empty() && Instant::now() < deadline {
            runtime.drain_close_results();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(runtime.pending_closes.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn close_pane_sends_wire_request_without_waiting_for_ssh_response() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("muxterm-herdr-close-pane-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            reader.get_mut().write_all(b"{\"result\":{}}\n").unwrap();
            serde_json::from_str::<serde_json::Value>(&line).unwrap()
        });
        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &socket)), "w1");
        runtime.status = BackendStatus::Connected;
        runtime.pane_to_herdr_pane.insert(PaneId(7), "w1:p7".into());

        let started = Instant::now();
        assert_eq!(
            runtime
                .execute(&Task::ClosePane { target: PaneId(7) })
                .unwrap(),
            TaskOutcome::Done
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(150),
            "close blocked for {elapsed:?}"
        );
        let request = server.join().unwrap();
        assert_eq!(request["method"], "pane.close");
        assert_eq!(request["params"]["pane_id"], "w1:p7");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mouse_capture_survives_stream_takeover_and_rearms_next_frame() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let pane = PaneId(1);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Control);
        slot.generation = 1;
        slot.pending_mouse = Some((true, false));
        runtime.stream_slots.insert(pane, slot);
        runtime.start_stream_replacing(pane, StreamMode::Observe, false);
        let slot = runtime.stream_slots.get(&pane).unwrap();
        assert_eq!(slot.pending_mouse, Some((true, false)));
        assert!(slot.mouse_dirty);
    }

    #[test]
    fn agent_detection_source_handoff_is_a_notification_free_bootstrap() {
        assert!(agent_source_handoff_is_bootstrap(Some(true), Some(false)));
        assert!(agent_source_handoff_is_bootstrap(Some(false), Some(true)));
        assert!(!agent_source_handoff_is_bootstrap(Some(false), Some(false)));
        assert!(!agent_source_handoff_is_bootstrap(Some(true), Some(true)));
        assert!(!agent_source_handoff_is_bootstrap(None, Some(false)));
        assert!(!agent_source_handoff_is_bootstrap(Some(false), None));
    }

    #[test]
    fn allocated_visible_splits_keep_control_without_promoting_hidden_panes() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.foreground = true;
        runtime.preferred_client_size = Some((178, 23));
        runtime.active_tab = Some(TabId(1));
        runtime.active_pane = Some(PaneId(2));
        for (id, tab) in [(1, 1), (2, 1), (3, 2), (4, 1)] {
            runtime.panes.push(PaneInfo {
                id: PaneId(id),
                tab: TabId(tab),
                active: id == 2,
                title: String::new(),
                cols: 80,
                rows: 24,
            });
        }
        for id in 1..=3 {
            runtime.pane_client_sizes.insert(PaneId(id), (178, 23));
        }
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[0]),
            StreamMode::Control
        );
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[1]),
            StreamMode::Control
        );
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[2]),
            StreamMode::Observe
        );
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[3]),
            StreamMode::Observe
        );
        runtime.foreground = false;
        for pane in &runtime.panes {
            assert_eq!(runtime.desired_mode_for(pane), StreamMode::Observe);
        }
    }

    #[test]
    fn pending_mutation_focus_wins_over_stale_active_pane_for_stream_mode() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let tab = TabId(1);
        let old = PaneId(7);
        let created = PaneId(23);
        runtime.foreground = true;
        runtime.preferred_client_size = Some((132, 41));
        runtime.active_pane = Some(old);
        runtime.panes = vec![
            PaneInfo {
                id: old,
                tab,
                active: true,
                title: "old".into(),
                cols: 80,
                rows: 24,
            },
            PaneInfo {
                id: created,
                tab,
                active: false,
                title: "created".into(),
                cols: 80,
                rows: 24,
            },
        ];
        runtime.pane_to_herdr_pane.insert(old, "w1:p7".into());
        runtime.pane_to_herdr_pane.insert(created, "w1:pQ".into());
        let id = runtime
            .mutation_queue
            .enqueue(MutationKind::SplitPane, Instant::now())
            .expect("mutation 入队");
        let pending = runtime
            .mutation_queue
            .by_id_mut(id)
            .expect("pending mutation");
        pending.dispatched_at = Some(Instant::now());
        pending.expected_focus = Some("w1:pQ".into());

        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[0]),
            StreamMode::Observe
        );
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[1]),
            StreamMode::Control
        );
    }

    /// dogfood 2105：mutation expected_focus 也不得在 preferred 未到时 Control。
    #[test]
    fn pending_mutation_focus_stays_observe_until_preferred_client_size() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let tab = TabId(1);
        let created = PaneId(23);
        runtime.foreground = true;
        runtime.active_pane = Some(created);
        runtime.panes = vec![PaneInfo {
            id: created,
            tab,
            active: true,
            title: "created".into(),
            cols: 80,
            rows: 24,
        }];
        runtime.pane_to_herdr_pane.insert(created, "w1:pQ".into());
        let id = runtime
            .mutation_queue
            .enqueue(MutationKind::SplitPane, Instant::now())
            .expect("mutation 入队");
        let pending = runtime
            .mutation_queue
            .by_id_mut(id)
            .expect("pending mutation");
        pending.dispatched_at = Some(Instant::now());
        pending.expected_focus = Some("w1:pQ".into());

        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[0]),
            StreamMode::Observe,
            "preferred 未到时 mutation target 也只能 Observe"
        );
        runtime.preferred_client_size = Some((132, 41));
        assert_eq!(
            runtime.desired_mode_for(&runtime.panes[0]),
            StreamMode::Control
        );
    }

    /// A zero-area background snapshot carries no pane placement information.
    /// It may update focus, but must not turn an existing vertical split into
    /// the legacy horizontal fallback or erase the last usable pane sizes.
    #[test]
    fn zero_sized_background_layout_preserves_existing_tree_and_geometry() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let tab = TabId(1);
        let first = PaneId(1);
        let second = PaneId(2);
        runtime.herdr_tab_to_tab.insert("w1:t1".into(), tab);
        runtime.herdr_pane_to_pane.insert("w1:p1".into(), first);
        runtime.herdr_pane_to_pane.insert("w1:p2".into(), second);
        runtime.panes = vec![
            PaneInfo {
                id: first,
                tab,
                active: true,
                title: "first".into(),
                cols: 90,
                rows: 30,
            },
            PaneInfo {
                id: second,
                tab,
                active: false,
                title: "second".into(),
                cols: 90,
                rows: 30,
            },
        ];
        let expected_tree = LayoutNode::Split {
            dir: SplitDir::Vertical,
            ratio: 500,
            first: Box::new(LayoutNode::Leaf(first)),
            second: Box::new(LayoutNode::Leaf(second)),
        };
        runtime.layouts.insert(
            tab,
            TabLayout {
                tab,
                tree: expected_tree.clone(),
                active: first,
            },
        );
        let zero = LayoutRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let layout = LayoutRecord {
            workspace_id: "w1".into(),
            tab_id: "w1:t1".into(),
            zoomed: false,
            area: zero,
            focused_pane_id: "w1:p2".into(),
            panes: vec![
                LayoutPaneRecord {
                    pane_id: "w1:p1".into(),
                    focused: false,
                    rect: zero,
                },
                LayoutPaneRecord {
                    pane_id: "w1:p2".into(),
                    focused: true,
                    rect: zero,
                },
            ],
            splits: vec![LayoutSplitRecord {
                id: "split_0_root".into(),
                path: vec![],
                direction: LayoutSplitDirection::Down,
                ratio: 0.5,
                rect: zero,
            }],
        };

        assert!(runtime.apply_layout_record(&layout, false));
        let normalized = runtime.layouts.get(&tab).expect("layout must remain");
        assert_eq!(normalized.tree, expected_tree);
        assert_eq!(normalized.active, second);
        assert!(runtime
            .panes
            .iter()
            .all(|pane| (pane.cols, pane.rows) == (90, 30)));
    }

    #[test]
    fn stale_zoom_layout_keeps_pinned_destination_visible() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let tab = TabId(1);
        let first = PaneId(1);
        let destination = PaneId(2);
        runtime.herdr_tab_to_tab.insert("w1:t1".into(), tab);
        runtime.herdr_pane_to_pane.insert("w1:p1".into(), first);
        runtime
            .herdr_pane_to_pane
            .insert("w1:p2".into(), destination);
        runtime.active_tab = Some(tab);
        runtime.active_pane = Some(destination);
        runtime.panes = [first, destination]
            .into_iter()
            .map(|id| PaneInfo {
                id,
                tab,
                active: id == destination,
                title: String::new(),
                cols: 90,
                rows: 30,
            })
            .collect();
        runtime.focus_pin = Some(FocusPin {
            tab,
            pane: destination,
            until: Instant::now() + FOCUS_PIN_TTL,
        });
        let zero = LayoutRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let stale = LayoutRecord {
            workspace_id: "w1".into(),
            tab_id: "w1:t1".into(),
            zoomed: true,
            area: zero,
            focused_pane_id: "w1:p1".into(),
            panes: vec![
                LayoutPaneRecord {
                    pane_id: "w1:p1".into(),
                    focused: true,
                    rect: zero,
                },
                LayoutPaneRecord {
                    pane_id: "w1:p2".into(),
                    focused: false,
                    rect: zero,
                },
            ],
            splits: Vec::new(),
        };

        assert!(runtime.apply_layout_record(&stale, true));
        assert_eq!(runtime.layouts[&tab].tree, LayoutNode::Leaf(destination));
        assert_eq!(runtime.layouts[&tab].active, destination);
    }

    #[test]
    fn zero_sized_down_split_builds_vertical_tree() {
        let zero = LayoutRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let layout = LayoutRecord {
            workspace_id: "w1".into(),
            tab_id: "w1:t1".into(),
            zoomed: false,
            area: zero,
            focused_pane_id: "w1:p2".into(),
            panes: vec![
                LayoutPaneRecord {
                    pane_id: "w1:p1".into(),
                    focused: false,
                    rect: zero,
                },
                LayoutPaneRecord {
                    pane_id: "w1:p2".into(),
                    focused: true,
                    rect: zero,
                },
            ],
            splits: vec![LayoutSplitRecord {
                id: "split_0_root".into(),
                path: vec![],
                direction: LayoutSplitDirection::Down,
                ratio: 0.5,
                rect: zero,
            }],
        };
        let pane_ids = HashMap::from([("w1:p1".into(), PaneId(50)), ("w1:p2".into(), PaneId(54))]);
        assert_eq!(
            layout_tree_from_record(&layout, &pane_ids),
            Some(LayoutNode::Split {
                dir: SplitDir::Vertical,
                ratio: 500,
                first: Box::new(LayoutNode::Leaf(PaneId(50))),
                second: Box::new(LayoutNode::Leaf(PaneId(54))),
            }),
            "0x0 rect 的 down split 不得塌成水平兜底"
        );
    }

    #[test]
    fn zero_sized_nested_down_split_keeps_vertical_child() {
        let zero = LayoutRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let layout = LayoutRecord {
            workspace_id: "w1".into(),
            tab_id: "w1:t1".into(),
            zoomed: false,
            area: zero,
            focused_pane_id: "w1:p3".into(),
            panes: vec![
                LayoutPaneRecord {
                    pane_id: "w1:p1".into(),
                    focused: false,
                    rect: zero,
                },
                LayoutPaneRecord {
                    pane_id: "w1:p2".into(),
                    focused: false,
                    rect: zero,
                },
                LayoutPaneRecord {
                    pane_id: "w1:p3".into(),
                    focused: true,
                    rect: zero,
                },
            ],
            splits: vec![
                LayoutSplitRecord {
                    id: "split_0_root".into(),
                    path: vec![],
                    direction: LayoutSplitDirection::Right,
                    ratio: 0.5,
                    rect: zero,
                },
                LayoutSplitRecord {
                    id: "split_1_0".into(),
                    path: vec![false],
                    direction: LayoutSplitDirection::Down,
                    ratio: 0.5,
                    rect: zero,
                },
            ],
        };
        let pane_ids = HashMap::from([
            ("w1:p1".into(), PaneId(50)),
            ("w1:p2".into(), PaneId(56)),
            ("w1:p3".into(), PaneId(54)),
        ]);
        assert_eq!(
            layout_tree_from_record(&layout, &pane_ids),
            Some(LayoutNode::Split {
                dir: SplitDir::Horizontal,
                ratio: 500,
                first: Box::new(LayoutNode::Split {
                    dir: SplitDir::Vertical,
                    ratio: 500,
                    first: Box::new(LayoutNode::Leaf(PaneId(50))),
                    second: Box::new(LayoutNode::Leaf(PaneId(56))),
                }),
                second: Box::new(LayoutNode::Leaf(PaneId(54))),
            }),
            "左右切分后再上下切分，0x0 几何仍要保留 nested Vertical"
        );
    }

    #[test]
    fn pending_split_grows_tree_when_layout_snapshot_lags() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w2",
        );
        let tab = TabId(26);
        let first = PaneId(50);
        let created = PaneId(54);
        runtime.herdr_tab_to_tab.insert("w2:t1J".into(), tab);
        runtime.herdr_pane_to_pane.insert("w2:p1J".into(), first);
        runtime.herdr_pane_to_pane.insert("w2:p1P".into(), created);
        runtime.panes = vec![
            PaneInfo {
                id: first,
                tab,
                active: false,
                title: "left".into(),
                cols: 54,
                rows: 23,
            },
            PaneInfo {
                id: created,
                tab,
                active: true,
                title: "down".into(),
                cols: 54,
                rows: 11,
            },
        ];
        runtime.layouts.insert(
            tab,
            TabLayout {
                tab,
                tree: LayoutNode::Leaf(first),
                active: first,
            },
        );
        let id = runtime
            .mutation_queue
            .enqueue(MutationKind::SplitPane, Instant::now())
            .expect("enqueue");
        let pending = runtime.mutation_queue.by_id_mut(id).expect("pending");
        pending.dispatched_at = Some(Instant::now());
        pending.split_dir = Some(SplitDir::Vertical);
        pending.target_pane = Some("w2:p1J".into());
        pending.expected_pane = Some("w2:p1P".into());
        pending.expected_focus = Some("w2:p1P".into());
        pending.expected_tab = Some("w2:t1J".into());

        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 54,
            height: 23,
        };
        let lagging = LayoutRecord {
            workspace_id: "w2".into(),
            tab_id: "w2:t1J".into(),
            zoomed: false,
            area,
            focused_pane_id: "w2:p1J".into(),
            panes: vec![LayoutPaneRecord {
                pane_id: "w2:p1J".into(),
                focused: true,
                rect: area,
            }],
            splits: vec![],
        };

        assert!(runtime.apply_layout_record(&lagging, true));
        let got = runtime.layouts.get(&tab).expect("layout");
        assert_eq!(
            got.tree,
            LayoutNode::Split {
                dir: SplitDir::Vertical,
                ratio: 500,
                first: Box::new(LayoutNode::Leaf(first)),
                second: Box::new(LayoutNode::Leaf(created)),
            },
            "layout 快照仍是单叶子时，in-flight SplitPane 必须把新 pane 接进树"
        );
        assert_eq!(got.active, created);
    }

    /// dogfood 2105：已知 tab 仍有 2 pane 时，只带 1 pane 的 layout.updated
    /// 不得把 SV:500:L48:L49 塌成 Leaf（否则 GTK 反复 unparent rebuild）。
    #[test]
    fn incomplete_layout_updated_preserves_existing_split_tree() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let tab = TabId(1);
        let first = PaneId(48);
        let second = PaneId(49);
        runtime.herdr_tab_to_tab.insert("w1:t28".into(), tab);
        runtime.herdr_pane_to_pane.insert("w1:p1G".into(), first);
        runtime.herdr_pane_to_pane.insert("w1:p1H".into(), second);
        runtime.panes = vec![
            PaneInfo {
                id: first,
                tab,
                active: true,
                title: "a".into(),
                cols: 80,
                rows: 24,
            },
            PaneInfo {
                id: second,
                tab,
                active: false,
                title: "b".into(),
                cols: 80,
                rows: 24,
            },
        ];
        let expected_tree = LayoutNode::Split {
            dir: SplitDir::Vertical,
            ratio: 500,
            first: Box::new(LayoutNode::Leaf(first)),
            second: Box::new(LayoutNode::Leaf(second)),
        };
        runtime.layouts.insert(
            tab,
            TabLayout {
                tab,
                tree: expected_tree.clone(),
                active: first,
            },
        );
        let area = LayoutRect {
            x: 0,
            y: 0,
            width: 132,
            height: 41,
        };
        let incomplete = LayoutRecord {
            workspace_id: "w1".into(),
            tab_id: "w1:t28".into(),
            zoomed: false,
            area,
            focused_pane_id: "w1:p1G".into(),
            panes: vec![LayoutPaneRecord {
                pane_id: "w1:p1G".into(),
                focused: true,
                rect: area,
            }],
            splits: vec![],
        };

        assert!(runtime.apply_layout_record(&incomplete, true));
        let kept = runtime.layouts.get(&tab).expect("layout");
        assert_eq!(kept.tree, expected_tree, "不得塌成 Leaf(48)");
        assert_eq!(kept.active, first);
    }

    /// W9 回归：`layout.updated` 事件流记录可能晚到并携带旧 focused_pane_id
    /// （事件与快照两条通道无序）。切 tab 恢复焦点必须用权威快照值
    /// （snapshot_active），不能读被晚到旧事件污染的 layouts[tab].active。
    #[test]
    fn switch_tab_restores_authoritative_snapshot_active_not_stale_event() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        let tab1 = TabId(1);
        let tab2 = TabId(2);
        runtime.herdr_tab_to_tab.insert("w1:t1".into(), tab1);
        runtime.herdr_tab_to_tab.insert("w1:t2".into(), tab2);
        for (herdr, product) in [
            ("w1:p1", PaneId(1)),
            ("w1:p2", PaneId(2)),
            ("w1:p3", PaneId(3)),
            ("w1:p4", PaneId(4)),
        ] {
            runtime.herdr_pane_to_pane.insert(herdr.into(), product);
        }
        runtime.tabs = vec![
            TabInfo {
                id: tab1,
                name: "t1".into(),
                active: false,
            },
            TabInfo {
                id: tab2,
                name: "t2".into(),
                active: false,
            },
        ];
        runtime.panes = vec![
            PaneInfo {
                id: PaneId(1),
                tab: tab1,
                active: false,
                title: "p1".into(),
                cols: 80,
                rows: 24,
            },
            PaneInfo {
                id: PaneId(2),
                tab: tab2,
                active: false,
                title: "p2".into(),
                cols: 54,
                rows: 23,
            },
            PaneInfo {
                id: PaneId(3),
                tab: tab2,
                active: false,
                title: "p3".into(),
                cols: 54,
                rows: 11,
            },
            PaneInfo {
                id: PaneId(4),
                tab: tab2,
                active: false,
                title: "p4".into(),
                cols: 54,
                rows: 11,
            },
        ];
        let left = LayoutRect {
            x: 0,
            y: 0,
            width: 54,
            height: 23,
        };
        let right_top = LayoutRect {
            x: 54,
            y: 0,
            width: 54,
            height: 11,
        };
        let right_bottom = LayoutRect {
            x: 54,
            y: 12,
            width: 54,
            height: 11,
        };
        let root_rect = LayoutRect {
            x: 0,
            y: 0,
            width: 108,
            height: 23,
        };
        let record = |focused: &str| LayoutRecord {
            workspace_id: "w1".into(),
            tab_id: "w1:t2".into(),
            zoomed: false,
            area: root_rect,
            focused_pane_id: focused.into(),
            panes: vec![
                LayoutPaneRecord {
                    pane_id: "w1:p2".into(),
                    focused: false,
                    rect: left,
                },
                LayoutPaneRecord {
                    pane_id: "w1:p3".into(),
                    focused: false,
                    rect: right_top,
                },
                LayoutPaneRecord {
                    pane_id: "w1:p4".into(),
                    focused: true,
                    rect: right_bottom,
                },
            ],
            splits: vec![
                LayoutSplitRecord {
                    id: "split_root".into(),
                    path: vec![],
                    direction: LayoutSplitDirection::Right,
                    ratio: 0.5,
                    rect: root_rect,
                },
                LayoutSplitRecord {
                    id: "split_right".into(),
                    path: vec![true],
                    direction: LayoutSplitDirection::Down,
                    ratio: 0.5,
                    rect: root_rect,
                },
            ],
        };

        // 快照路径：权威 focused = p4。
        assert!(runtime.apply_layout_record(&record("w1:p4"), false));
        assert_eq!(
            runtime.snapshot_active.get(&tab2).copied(),
            Some(PaneId(4)),
            "快照路径必须记录权威 active"
        );
        assert_eq!(runtime.layouts.get(&tab2).unwrap().active, PaneId(4));

        // 晚到旧事件：focused 回退到 p2（split 之前的值）。
        assert!(runtime.apply_layout_record(&record("w1:p2"), true));
        assert_eq!(
            runtime.layouts.get(&tab2).unwrap().active,
            PaneId(2),
            "事件路径可更新 UI 布局 active（本身不报错）"
        );
        assert_eq!(
            runtime.snapshot_active.get(&tab2).copied(),
            Some(PaneId(4)),
            "晚到事件不得污染权威 active"
        );
        assert_eq!(
            runtime.restore_active_for(tab2),
            Some(PaneId(4)),
            "切 tab 恢复必须用权威快照值，而不是被旧事件回退的 layout.active"
        );
    }

    /// `terminal.frame(full=true)` 是 observer 当前屏幕的完整 ANSI 重绘，
    /// 不是可追加的历史增量。Surface 仍需收到原始帧，但 Runtime 的 attach
    /// seed 快照必须替换旧 full frame，否则切 tab 会把数 MB 重复画面重灌 VTE。
    #[test]
    fn full_observe_frame_replaces_seed_buffer_before_incremental_bytes() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 7;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        runtime.stream_slots.insert(pane, slot);

        // generation 7 的首个 full frame（event ordinal 1、wire seq 1）。
        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 7,
            event_ordinal: 1,
            wire_seq: 1,
            bytes: b"FULL_ONE".to_vec(),
            width: 80,
            height: 24,
            full: true,
        })
        .unwrap();
        runtime.drain_stream();
        assert_eq!(runtime.outputs.get(&pane).unwrap().as_slice(), b"FULL_ONE");

        // 第二个 full（seq 2）：必须替换 seed buffer。
        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 7,
            event_ordinal: 2,
            wire_seq: 2,
            bytes: b"FULL_TWO".to_vec(),
            width: 80,
            height: 24,
            full: true,
        })
        .unwrap();
        runtime.drain_stream();
        assert_eq!(
            runtime.outputs.get(&pane).unwrap().as_slice(),
            b"FULL_TWO",
            "第二个 full frame 必须替换 seed buffer，禁止 FULL_ONEFULL_TWO"
        );

        // diff（seq 3）：增量追加。
        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 7,
            event_ordinal: 3,
            wire_seq: 3,
            bytes: b"_DIFF".to_vec(),
            width: 80,
            height: 24,
            full: false,
        })
        .unwrap();
        runtime.drain_stream();
        assert_eq!(
            runtime.outputs.get(&pane).unwrap().as_slice(),
            b"FULL_TWO_DIFF"
        );

        let queued_events = queued_state_changes(&runtime);
        let output_events = queued_events
            .iter()
            .filter_map(|event| match event {
                StateChange::PaneFrame { data, .. } => Some((true, data.as_slice())),
                StateChange::PaneOutput { data, .. } => Some((false, data.as_slice())),
                _ => None,
            })
            .collect::<Vec<_>>();
        let full_one = super::surface_blit(b"FULL_ONE".to_vec());
        let full_two = super::surface_blit(b"FULL_TWO".to_vec());
        let diff = super::surface_blit(b"_DIFF".to_vec());
        assert_eq!(
            output_events,
            vec![
                (true, full_one.as_slice()),
                (true, full_two.as_slice()),
                (false, diff.as_slice())
            ],
            "Runtime 必须保留 full/diff 语义；Surface 帧关掉自动换行，避免满行进度条滚屏"
        );
    }

    /// attach 的 `pane.read` 快照属于 Index 面；首个 observer full 只初始化
    /// Surface，不能把历史 Index 种子抹掉。full 之后必须重新播种一次，确保
    /// Workspace 最终保留 attach 前已经存在的内容。
    #[test]
    fn attach_seed_is_replayed_after_first_full_frame() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        slot.surface_baseline = SurfaceBaseline::AwaitingFull;
        slot.seed_pending = true;
        runtime.stream_slots.insert(pane, slot);
        runtime.replace_output(pane, b"ATTACH_HISTORY");

        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 1,
            event_ordinal: 1,
            wire_seq: 1,
            bytes: b"CURRENT_SCREEN".to_vec(),
            width: 80,
            height: 24,
            full: true,
        })
        .unwrap();
        runtime.drain_stream();

        assert_eq!(
            runtime.outputs.get(&pane).map(CappedBytes::as_slice),
            Some(b"ATTACH_HISTORY".as_slice()),
            "首个 full 不得覆盖 attach 的历史 Index 快照"
        );
        assert!(!runtime.stream_slots.get(&pane).unwrap().seed_pending);
        let queued_events = queued_state_changes(&runtime);
        let events = queued_events
            .iter()
            .filter_map(|event| match event {
                StateChange::PaneFrame { pane: p, data } if *p == pane => {
                    Some(("frame", data.as_slice()))
                }
                StateChange::PaneIndexSnapshot { pane: p, data } if *p == pane => {
                    Some(("index", data.as_slice()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let frame = super::surface_blit(b"CURRENT_SCREEN".to_vec());
        assert_eq!(
            events,
            vec![
                ("frame", frame.as_slice()),
                ("index", b"ATTACH_HISTORY".as_slice()),
            ],
            "首个 full 后必须按 PaneFrame→PaneIndexSnapshot 顺序恢复 attach 快照"
        );
    }

    /// 旧 generation 的 Frame/Closed/Error 全部丢弃（stale 事件零副作用）。
    #[test]
    fn stale_generation_events_are_dropped() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 2;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        runtime.stream_slots.insert(pane, slot);

        // 旧 generation 1 的事件：Frame/Closed/Error 全部不得生效。
        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 1,
            event_ordinal: 1,
            wire_seq: 1,
            bytes: b"STALE_FRAME".to_vec(),
            width: 80,
            height: 24,
            full: true,
        })
        .unwrap();
        tx.send(PaneStreamEvent::Closed {
            pane,
            generation: 1,
            event_ordinal: 2,
            reason: Some("stale close".into()),
        })
        .unwrap();
        tx.send(PaneStreamEvent::Error {
            pane,
            generation: 1,
            event_ordinal: 3,
            message: "stale error".into(),
        })
        .unwrap();
        runtime.drain_stream();
        assert!(
            !runtime.outputs.contains_key(&pane),
            "stale generation 不得写入 outputs"
        );
        assert_eq!(
            runtime.stream_slots.get(&pane).unwrap().state,
            SlotState::Live,
            "stale Closed/Error 不得把 current generation 打进 Backoff"
        );
        assert_eq!(runtime.stream_slots.get(&pane).unwrap().retry_count, 0);
    }

    /// 真机 wire 的 split 记录没有 `path` 字段（Herdr 0.9.5 的 `pane.layout`
    /// 只给 id / direction / ratio / rect），路径编码在 id 里（`split_1_1`
    /// 表示 root 的 second 子节点）。这条用真机抓到的载荷（3 个 pane、
    /// 右分割 + 下分割）验证重建结果：方向、比例、左右/上下顺序都不能错。
    /// `layout.export` 的树 → 分隔条 path + 产品布局树。
    ///
    /// 载荷取自真机：root 是先左右、右边再上下。
    #[test]
    fn export_tree_locates_the_dragged_divider() {
        let raw = serde_json::json!({
            "type": "split",
            "direction": "right",
            "ratio": 0.3,
            "first": {"type": "pane", "pane_id": "w1:p1"},
            "second": {
                "type": "split",
                "direction": "down",
                "ratio": 0.7,
                "first": {"type": "pane", "pane_id": "w1:p2"},
                "second": {"type": "pane", "pane_id": "w1:p3"}
            }
        });
        let tree = ExportNode::from_json(&raw).expect("parse export tree");

        let (path, node) = tree
            .find_split("w1:p1", SplitDir::Horizontal)
            .expect("root divider");
        assert!(path.is_empty(), "根分隔条 path 是空的");
        let mut leaves = Vec::new();
        node.collect_leaves(&mut leaves);
        assert_eq!(
            leaves,
            vec!["w1:p1", "w1:p2", "w1:p3"],
            "根分隔条跨整棵树（算跨度时要用全部叶子）"
        );

        let (path, node) = tree
            .find_split("w1:p2", SplitDir::Vertical)
            .expect("nested divider");
        assert_eq!(path, vec![true], "嵌套分隔条在 root 的 second 侧");
        let mut leaves = Vec::new();
        node.collect_leaves(&mut leaves);
        assert_eq!(leaves, vec!["w1:p2", "w1:p3"], "嵌套分隔条只跨右侧");

        // 方向对不上就不能乱挑一条分隔条。
        assert!(tree.find_split("w1:p3", SplitDir::Horizontal).is_none());

        let panes = HashMap::from([
            ("w1:p1".to_string(), PaneId(1)),
            ("w1:p2".to_string(), PaneId(2)),
            ("w1:p3".to_string(), PaneId(3)),
        ]);
        assert_eq!(
            tree.to_layout_node(&panes),
            Some(LayoutNode::Split {
                dir: SplitDir::Horizontal,
                ratio: 300,
                first: Box::new(LayoutNode::Leaf(PaneId(1))),
                second: Box::new(LayoutNode::Split {
                    dir: SplitDir::Vertical,
                    ratio: 700,
                    first: Box::new(LayoutNode::Leaf(PaneId(2))),
                    second: Box::new(LayoutNode::Leaf(PaneId(3))),
                }),
            })
        );
        // 缺映射（pane 还没进产品状态）时不能造半个树。
        let partial = HashMap::from([("w1:p1".to_string(), PaneId(1))]);
        assert_eq!(tree.to_layout_node(&partial), None);
    }

    #[test]
    fn real_wire_split_ids_encode_the_bsp_path() {
        let raw: serde_json::Value = serde_json::from_str(
            r#"{
                "workspace_id": "w1",
                "tab_id": "w1:t1",
                "zoomed": false,
                "area": {"x": 0, "y": 0, "width": 120, "height": 40},
                "focused_pane_id": "w1:p1",
                "panes": [
                    {"pane_id": "w1:p1", "focused": true, "rect": {"x": 0, "y": 0, "width": 36, "height": 40}},
                    {"pane_id": "w1:p2", "focused": false, "rect": {"x": 36, "y": 0, "width": 84, "height": 28}},
                    {"pane_id": "w1:p3", "focused": false, "rect": {"x": 36, "y": 28, "width": 84, "height": 12}}
                ],
                "splits": [
                    {"id": "split_0_root", "direction": "right", "ratio": 0.3,
                     "rect": {"x": 0, "y": 0, "width": 120, "height": 40}},
                    {"id": "split_1_1", "direction": "down", "ratio": 0.7,
                     "rect": {"x": 36, "y": 0, "width": 84, "height": 40}}
                ]
            }"#,
        )
        .unwrap();
        let layout = LayoutRecord::from_json(&raw).expect("parse real wire layout");
        // split 记录本身没有 path 字段；路径编码在 id 里（`split_1_1` → [true]）。
        assert_eq!(layout.splits[0].path, Vec::<bool>::new());
        assert_eq!(layout.splits[1].path, vec![true]);
        let pane_ids = HashMap::from([
            ("w1:p1".into(), PaneId(1)),
            ("w1:p2".into(), PaneId(2)),
            ("w1:p3".into(), PaneId(3)),
        ]);
        assert_eq!(
            layout_tree_from_record(&layout, &pane_ids),
            Some(LayoutNode::Split {
                dir: SplitDir::Horizontal,
                ratio: 300,
                first: Box::new(LayoutNode::Leaf(PaneId(1))),
                second: Box::new(LayoutNode::Split {
                    dir: SplitDir::Vertical,
                    ratio: 700,
                    first: Box::new(LayoutNode::Leaf(PaneId(2))),
                    second: Box::new(LayoutNode::Leaf(PaneId(3))),
                }),
            })
        );
    }

    #[test]
    fn herdr_layout_paths_preserve_nested_directions_and_ratios() {
        let rect = |x, y, width, height| LayoutRect {
            x,
            y,
            width,
            height,
        };
        let layout = LayoutRecord {
            workspace_id: "w1".into(),
            tab_id: "w1:t1".into(),
            zoomed: false,
            area: rect(0, 0, 100, 40),
            focused_pane_id: "w1:p2".into(),
            panes: vec![
                LayoutPaneRecord {
                    pane_id: "w1:p1".into(),
                    focused: false,
                    rect: rect(0, 0, 30, 10),
                },
                LayoutPaneRecord {
                    pane_id: "w1:p2".into(),
                    focused: true,
                    rect: rect(0, 10, 30, 30),
                },
                LayoutPaneRecord {
                    pane_id: "w1:p3".into(),
                    focused: false,
                    rect: rect(30, 0, 70, 40),
                },
            ],
            splits: vec![
                LayoutSplitRecord {
                    id: "split_0_root".into(),
                    path: vec![],
                    direction: LayoutSplitDirection::Right,
                    ratio: 0.3,
                    rect: rect(0, 0, 100, 40),
                },
                LayoutSplitRecord {
                    id: "split_1_0".into(),
                    path: vec![false],
                    direction: LayoutSplitDirection::Down,
                    ratio: 0.25,
                    rect: rect(0, 0, 30, 40),
                },
            ],
        };
        let pane_ids = HashMap::from([
            ("w1:p1".into(), PaneId(1)),
            ("w1:p2".into(), PaneId(2)),
            ("w1:p3".into(), PaneId(3)),
        ]);

        assert_eq!(
            layout_tree_from_record(&layout, &pane_ids),
            Some(LayoutNode::Split {
                dir: SplitDir::Horizontal,
                ratio: 300,
                first: Box::new(LayoutNode::Split {
                    dir: SplitDir::Vertical,
                    ratio: 250,
                    first: Box::new(LayoutNode::Leaf(PaneId(1))),
                    second: Box::new(LayoutNode::Leaf(PaneId(2))),
                }),
                second: Box::new(LayoutNode::Leaf(PaneId(3))),
            })
        );
    }

    /// herdr server 握手模拟：读 Hello/ControlTerminal，回 Welcome；
    /// 返回保留缓冲的 reader（后续 Input 用同一 reader 读）。
    fn mock_observe_handshake(
        stream: &mut std::os::unix::net::UnixStream,
    ) -> std::io::BufReader<std::os::unix::net::UnixStream> {
        use std::io::Write;
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let _hello: ClientMessage =
            read_message(&mut reader, MAX_FRAME_SIZE).expect("读 Hello 失败");
        // Welcome bincode payload: [0,19,1,0]（version=19, encoding=TerminalAnsi, error=None）。
        stream
            .write_all(b"\x04\x00\x00\x00\x00\x13\x01\x00")
            .expect("写 Welcome 失败");
        stream.flush().unwrap();
        let _control: ClientMessage =
            read_message(&mut reader, MAX_FRAME_SIZE).expect("读 ControlTerminal 失败");
        reader
    }

    /// 可打印文本必须直写 control 流：API 每连接只回一条响应，SSH 转发
    /// 下一次要 ~240ms，走那里打字永远追不上手速。
    #[test]
    fn printable_text_goes_straight_to_the_control_stream() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("muxterm-test-raw-input-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = Arc::new(HerdrSession::new("test", dir.join("herdr.sock")));
        let listener = UnixListener::bind(session.client_socket_path()).unwrap();
        let (input_tx, input_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut channel, _) = listener.accept().unwrap();
            channel
                .set_read_timeout(Some(Duration::from_millis(700)))
                .unwrap();
            let mut reader = mock_observe_handshake(&mut channel);
            let message = read_message::<_, ClientMessage>(&mut reader, MAX_FRAME_SIZE).ok();
            input_tx.send(message).unwrap();
        });

        let pane = PaneId(1);
        let (stream_tx, _) = mpsc::channel();
        let stream = ObserveStream::start_with_session(
            Arc::clone(&session),
            "w1:p1",
            pane,
            1,
            StreamMode::Control,
            false,
            80,
            24,
            stream_tx,
        )
        .unwrap();
        let mut runtime = HerdrRuntime::new(session, "w1");
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        runtime.active_pane = Some(pane);
        runtime.preferred_client_size = Some((80, 24));
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "sh".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        runtime.herdr_pane_to_pane.insert("w1:p1".into(), pane);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        slot.stream = Some(stream);
        runtime.stream_slots.insert(pane, slot);

        // 测试目录里没有 API socket：走 RPC 一定会失败，所以收到这条 Input
        // 就证明文本走的是 control 流。
        assert!(runtime.try_queue_input(pane, b"ls -la", false).unwrap());
        assert_eq!(
            input_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Some(ClientMessage::Input {
                data: b"ls -la".to_vec()
            })
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn raw_text_covers_printable_text_only() {
        assert!(HerdrRuntime::raw_text(b"ls -la"));
        assert!(HerdrRuntime::raw_text("中文".as_bytes()));
        assert!(!HerdrRuntime::raw_text(b""));
        assert!(!HerdrRuntime::raw_text(b"\r"), "回车不能直写：会立刻执行");
        assert!(!HerdrRuntime::raw_text(b"a\tb"), "tab 保持 send_keys 语义");
        assert!(!HerdrRuntime::raw_text(b"\x1b[A"), "转义序列保持原路径");
        assert!(!HerdrRuntime::raw_text(b"\x7f"), "退格走按键路径");
        assert!(!HerdrRuntime::raw_text(&vec![b'x'; 1025]), "整段粘贴不直写");
    }

    #[test]
    fn raw_single_key_covers_repeatable_control_keys() {
        for key in [b"\r", b"\t", b"\x7f"] {
            assert!(HerdrRuntime::raw_single_key(key), "{key:?} 可直写");
        }
        assert!(
            !HerdrRuntime::raw_single_key(b"cmd\r"),
            "带换行的整段要走 paste"
        );
        assert!(
            !HerdrRuntime::raw_single_key(b"\x1b[A"),
            "方向键由 send_keys 编码"
        );
        assert!(!HerdrRuntime::raw_single_key(b""), "空输入不直写");
        assert!(!HerdrRuntime::raw_single_key(b"a"), "普通字符走 raw_text");
    }

    /// 按住回车时，每一次按键都要立刻落到 control 流。
    ///
    /// 走 API RPC 的话每条要 ~240ms，排队的回车在松手后才执行完
    /// （用户报障的「一直有输入」）。同时验证文本与回车同通道保序。
    #[test]
    fn repeated_enter_and_text_keep_order_on_the_control_stream() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("muxterm-test-repeat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = Arc::new(HerdrSession::new("test", dir.join("herdr.sock")));
        let listener = UnixListener::bind(session.client_socket_path()).unwrap();
        let (input_tx, input_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut channel, _) = listener.accept().unwrap();
            channel
                .set_read_timeout(Some(Duration::from_millis(700)))
                .unwrap();
            let mut reader = mock_observe_handshake(&mut channel);
            for _ in 0..5 {
                match read_message::<_, ClientMessage>(&mut reader, MAX_FRAME_SIZE) {
                    Ok(message) => input_tx.send(message).unwrap(),
                    Err(_) => break,
                }
            }
        });

        let pane = PaneId(1);
        let (stream_tx, _) = mpsc::channel();
        let stream = ObserveStream::start_with_session(
            Arc::clone(&session),
            "w1:p1",
            pane,
            1,
            StreamMode::Control,
            false,
            80,
            24,
            stream_tx,
        )
        .unwrap();
        let mut runtime = HerdrRuntime::new(session, "w1");
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        runtime.active_pane = Some(pane);
        runtime.preferred_client_size = Some((80, 24));
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "sh".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        runtime.herdr_pane_to_pane.insert("w1:p1".into(), pane);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        slot.keyboard_mode = Some((0, 0));
        slot.stream = Some(stream);
        runtime.stream_slots.insert(pane, slot);

        assert!(runtime.try_queue_input(pane, b"l", false).unwrap());
        assert!(runtime.try_queue_input(pane, b"s", false).unwrap());
        for _ in 0..3 {
            assert!(runtime.try_queue_input(pane, b"\r", false).unwrap());
        }
        let expected: [&[u8]; 5] = [b"l", b"s", b"\r", b"\r", b"\r"];
        for bytes in expected {
            assert_eq!(
                input_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                ClientMessage::Input {
                    data: bytes.to_vec()
                },
                "每一次按键都必须按顺序到达 control 流"
            );
        }
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// kitty / modifyOtherKeys 只改修饰键编码：可打印字节与 Enter 仍是原样。
    ///
    /// 若把整条快路 gate 在键盘协议上，pi 这种开了 kitty 的 pane 里每次
    /// 按键又要等一次 ~240ms 的 API 应答（用户报障的延迟就在这里）。
    #[test]
    fn kitty_keyboard_mode_still_sends_plain_bytes_directly() {
        assert!(!HerdrRuntime::enhanced_keyboard_mode(None));
        assert!(!HerdrRuntime::enhanced_keyboard_mode(Some((0, 0))));
        assert!(HerdrRuntime::enhanced_keyboard_mode(Some((1, 0))));
        assert!(HerdrRuntime::enhanced_keyboard_mode(Some((0, 2))));

        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("muxterm-test-kitty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket_path = dir.join("herdr.sock");
        let _ = std::fs::remove_file(&socket_path);
        let session = Arc::new(HerdrSession::new("test", socket_path));
        let listener = UnixListener::bind(session.client_socket_path()).unwrap();
        let (input_tx, input_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut channel, _) = listener.accept().unwrap();
            channel
                .set_read_timeout(Some(Duration::from_millis(700)))
                .unwrap();
            let mut reader = mock_observe_handshake(&mut channel);
            for _ in 0..2 {
                if let Ok(message) = read_message::<_, ClientMessage>(&mut reader, MAX_FRAME_SIZE) {
                    let _ = input_tx.send(message);
                }
            }
        });

        let pane = PaneId(1);
        let (stream_tx, _) = mpsc::channel();
        let stream = ObserveStream::start_with_session(
            Arc::clone(&session),
            "w1:p1",
            pane,
            1,
            StreamMode::Control,
            false,
            80,
            24,
            stream_tx,
        )
        .unwrap();
        let mut runtime = HerdrRuntime::new(session, "w1");
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        runtime.active_pane = Some(pane);
        runtime.preferred_client_size = Some((80, 24));
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "sh".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        runtime.herdr_pane_to_pane.insert("w1:p1".into(), pane);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        slot.keyboard_mode = Some((1, 0));
        slot.stream = Some(stream);
        runtime.stream_slots.insert(pane, slot);

        assert!(runtime.try_queue_input(pane, b"a", false).unwrap());
        assert!(runtime.try_queue_input(pane, b"\r", false).unwrap());
        for bytes in [b"a".as_slice(), b"\r".as_slice()] {
            assert_eq!(
                input_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                ClientMessage::Input {
                    data: bytes.to_vec()
                },
                "kitty 协议下可打印字节与 Enter 仍是原样"
            );
        }
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Herdr 把 OSC 52 从流里剥出来单独上报：必须变成一条前端剪贴板事件。
    #[test]
    fn clipboard_event_becomes_a_frontend_write() {
        use std::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("muxterm-test-clip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = Arc::new(HerdrSession::new("test", dir.join("herdr.sock")));
        let mut runtime = HerdrRuntime::new(session, "w1");
        runtime.status = BackendStatus::Connected;
        runtime.ensure_stream_channels();
        let pane = PaneId(1);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        runtime.stream_slots.insert(pane, slot);
        let tx = runtime.stream_tx.as_ref().unwrap().clone();

        // aGVsbG8= 是 "hello"。
        tx.send(PaneStreamEvent::Clipboard {
            pane,
            generation: 1,
            event_ordinal: 1,
            data: "aGVsbG8=".into(),
        })
        .unwrap();
        runtime.drain_stream();
        let batch = runtime
            .events
            .pop_front()
            .expect("剪贴板事件必须进 control lane");
        assert_eq!(
            batch.control,
            vec![ControlEvent::ClipboardWrite {
                pane,
                text: "hello".into()
            }]
        );

        // 旧 generation 与重复 ordinal 都不能再写剪贴板。
        for (generation, ordinal) in [(9, 2), (1, 1)] {
            tx.send(PaneStreamEvent::Clipboard {
                pane,
                generation,
                event_ordinal: ordinal,
                data: "b2xk".into(),
            })
            .unwrap();
            runtime.drain_stream();
            assert!(runtime.events.is_empty(), "旧流不能写剪贴板");
        }

        // 非法 base64 也不能写。
        tx.send(PaneStreamEvent::Clipboard {
            pane,
            generation: 1,
            event_ordinal: 3,
            data: "!!!".into(),
        })
        .unwrap();
        runtime.drain_stream();
        assert!(runtime.events.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn control_input_reaches_herdr_before_first_render_frame() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("muxterm-test-early-input-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let session = Arc::new(HerdrSession::new("test", dir.join("herdr.sock")));
        let listener = UnixListener::bind(session.client_socket_path()).unwrap();
        let (input_tx, input_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut channel, _) = listener.accept().unwrap();
            channel
                .set_read_timeout(Some(Duration::from_millis(700)))
                .unwrap();
            let mut reader = mock_observe_handshake(&mut channel);
            let message = read_message::<_, ClientMessage>(&mut reader, MAX_FRAME_SIZE).ok();
            input_tx.send(message).unwrap();
        });

        let pane = PaneId(1);
        let (stream_tx, _) = mpsc::channel();
        let stream = ObserveStream::start_with_session(
            Arc::clone(&session),
            "w1:p1",
            pane,
            1,
            StreamMode::Control,
            false,
            80,
            24,
            stream_tx,
        )
        .unwrap();
        let mut runtime = HerdrRuntime::new(session, "w1");
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        runtime.active_pane = Some(pane);
        runtime.preferred_client_size = Some((80, 24));
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "cat".into(),
            cols: 80,
            rows: 24,
        });
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        slot.stream = Some(stream);
        assert_eq!(slot.surface_baseline, SurfaceBaseline::AwaitingFull);
        runtime.stream_slots.insert(pane, slot);

        runtime
            .send_control_input(pane, "中\x1b[A\x1b[5~".as_bytes())
            .unwrap();
        assert_eq!(
            input_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Some(ClientMessage::Input {
                data: "中\x1b[A\x1b[5~".as_bytes().to_vec()
            })
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 共享场景：起一个 mock herdr server，建立真实 control 流，发
    /// Error/Closed 事件，断言死流被移除、进入有界退避（不立即重建）、
    /// retry 到期后自动重建且重建后的流能送达输入。
    fn run_observe_removal_scenario(use_error: bool) {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "muxterm-test-observe-{}-{use_error}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let api_socket = dir.join("herdr.sock");
        let session = Arc::new(HerdrSession::new("test", &api_socket));
        let client_socket = session.client_socket_path().to_path_buf();
        let listener = UnixListener::bind(&client_socket).unwrap();

        let (ready_tx, ready_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            // 第一次连接（初始 control 流）。
            let (mut first, _) = listener.accept().expect("accept 初始流失败");
            let first_reader = mock_observe_handshake(&mut first);
            ready_tx.send(0usize).unwrap();
            // 第二次连接：retry 到期后的自动重建。
            let (mut second, _) = listener.accept().expect("accept 重建流失败");
            let mut second_reader = mock_observe_handshake(&mut second);
            ready_tx.send(1usize).unwrap();
            let click = ClientMessage::Input {
                data: b"\x1b[<0;4;10M".to_vec(),
            };
            let hover = ClientMessage::Input {
                data: b"\x1b[<35;5;11M".to_vec(),
            };
            let click_input: ClientMessage =
                read_message(&mut second_reader, MAX_FRAME_SIZE).expect("读 click Input 失败");
            assert_eq!(
                click_input, click,
                "Herdr control socket 必须收到原样的 SGR 点击字节"
            );
            let hover_input: ClientMessage =
                read_message(&mut second_reader, MAX_FRAME_SIZE).expect("读 hover Input 失败");
            assert_eq!(
                hover_input, hover,
                "Herdr control socket 必须收到原样的 SGR hover 字节"
            );
            // 保持连接，避免测试结束前 reader 线程 EOF。
            std::thread::sleep(Duration::from_secs(1));
            drop(first_reader);
            drop(second_reader);
        });

        let mut runtime = HerdrRuntime::new(Arc::clone(&session), "w1");
        runtime.status = BackendStatus::Connected;
        runtime.foreground = true;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.active_pane = Some(pane);
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        runtime.ensure_stream_channels();
        let tx = runtime.stream_tx.as_ref().cloned().unwrap();

        // 初始 control 流（generation 1；open/activate 语义 takeover=false）。
        let generation = 1u64;
        let stream = ObserveStream::start_with_session(
            Arc::clone(&session),
            "w1:p1",
            pane,
            generation,
            StreamMode::Control,
            false,
            80,
            24,
            tx.clone(),
        )
        .expect("初始 control 流启动失败");
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Control);
        slot.generation = generation;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        slot.stream = Some(stream);
        runtime.stream_slots.insert(pane, slot);
        assert_eq!(
            ready_rx.recv_timeout(Duration::from_secs(3)),
            Ok(0),
            "server 必须先完成初始握手"
        );

        // 模拟 reader 线程退出：Error（读帧失败）或 Closed（EOF）。
        let event = if use_error {
            PaneStreamEvent::Error {
                pane,
                generation,
                event_ordinal: 1,
                message: "读 Herdr 帧长度失败".into(),
            }
        } else {
            PaneStreamEvent::Closed {
                pane,
                generation,
                event_ordinal: 1,
                reason: Some("模拟关闭".into()),
            }
        };
        tx.send(event).unwrap();
        runtime.drain_stream();
        // 死流必须移除并进入有界退避，**不是**立即重建。
        let slot = runtime.stream_slots.get(&pane).expect("slot 必须存在");
        assert!(
            slot.stream.is_none(),
            "{} 后死流必须移除",
            if use_error { "Error" } else { "Closed" }
        );
        assert_eq!(
            slot.state,
            SlotState::Backoff,
            "普通故障必须进入 Backoff，不能立即重建"
        );
        assert_eq!(slot.retry_count, 1, "第一次普通故障安排一次 retry");
        assert!(slot.retry_at.is_some(), "retry 必须安排在将来时点");
        assert!(
            ready_rx.try_recv().is_err(),
            "未到 retry 时点前不得重建（禁止无界立即重建）"
        );

        // 模拟时间流逝：retry_at 到期 → maybe_start_pending_retries 重建。
        runtime.stream_slots.get_mut(&pane).unwrap().retry_at =
            Some(Instant::now() - Duration::from_millis(1));
        runtime.maybe_start_pending_retries(Instant::now());
        assert_eq!(
            ready_rx.recv_timeout(Duration::from_secs(3)),
            Ok(1),
            "retry 到期后必须自动重建：server 应收到第二次连接"
        );
        // worker 的 Started 结果可能稍晚于 server 的 ready 信号：轮询到 Live。
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            runtime.drain_start_results();
            let slot = runtime.stream_slots.get(&pane).unwrap();
            if slot.state == SlotState::Live {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "start worker 未在时限内完成（state={:?}）",
                slot.state
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let slot = runtime.stream_slots.get(&pane).unwrap();
        assert_eq!(slot.state, SlotState::Live, "重建后新流必须 Live");
        assert!(slot.stream.is_some(), "重建后新流必须存在");
        // 输入只允许在首个 full frame 建立后进入 control 通道；
        // 本用例聚焦流重建，因此直接标记 baseline 已就绪。
        runtime
            .stream_slots
            .get_mut(&pane)
            .unwrap()
            .surface_baseline = SurfaceBaseline::Ready;

        // 重建后的 control 流必须按序送达真实终端鼠标报告。
        runtime.send_control_input(pane, b"\x1b[<0;4;10M").unwrap();
        runtime.send_control_input(pane, b"\x1b[<35;5;11M").unwrap();

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn observe_error_removes_dead_stream_and_bounded_retry() {
        run_observe_removal_scenario(true);
    }

    #[test]
    fn observe_closed_removes_dead_stream_and_bounded_retry() {
        run_observe_removal_scenario(false);
    }

    /// restore 失败的 pane 只是占位记录：没有可 attach 的 terminal。
    /// 它必须不开流、不 seed，也不能进入 events.subscribe 的 pane scope。
    #[test]
    fn restore_failed_pane_is_inert_and_named() {
        let mut runtime =
            HerdrRuntime::new(Arc::new(HerdrSession::new("test", "/unused-restore")), "w1");
        runtime.preferred_client_size = Some((80, 24));
        let snap = SessionSnapshot::from_json(&serde_json::json!({
            "version": "0.9.5",
            "protocol": 22,
            "workspaces": [{ "workspace_id": "w1", "label": "restore" }],
            "tabs": [{ "tab_id": "w1:t1", "workspace_id": "w1", "label": "one" }],
            "panes": [{
                "pane_id": "w1:p1",
                "tab_id": "w1:t1",
                "workspace_id": "w1",
                "terminal_id": "term-1",
                "restore_error": "Saved directory is unavailable.",
            }],
            "layouts": [],
            "agents": [],
        }))
        .expect("snapshot");

        runtime.reconcile_snapshot(&snap, false);
        assert_eq!(runtime.panes.len(), 1);
        assert_eq!(runtime.panes[0].title, "restore failed");
        assert_eq!(
            runtime
                .pane_restore_errors
                .get(&PaneId(1))
                .map(String::as_str),
            Some("Saved directory is unavailable.")
        );
        assert!(
            runtime.attachable_herdr_panes().is_empty(),
            "restore failed pane must not be included in events.subscribe"
        );

        runtime.initialize_stream_slots();
        runtime.reconcile_stream_modes();
        assert_eq!(
            runtime.test_stream_starts(PaneId(1)),
            0,
            "no stream may be started for a pane without a terminal"
        );
        assert!(runtime
            .stream_slots
            .get(&PaneId(1))
            .is_none_or(|slot| slot.state != SlotState::Starting));
    }

    #[test]
    fn event_retry_delay_backs_off_and_caps() {
        assert_eq!(
            HerdrRuntime::event_retry_delay(1),
            Duration::from_millis(250)
        );
        assert_eq!(
            HerdrRuntime::event_retry_delay(2),
            Duration::from_millis(500)
        );
        assert_eq!(HerdrRuntime::event_retry_delay(20), Duration::from_secs(10));
    }

    #[test]
    fn missing_target_reasons_are_recognized() {
        assert!(stream_end_target_missing(
            "terminal attach ended: terminal term_1 not found"
        ));
        assert!(stream_end_target_missing(
            "terminal session control failed: terminal target w4:pBF not found"
        ));
        assert!(!stream_end_target_missing("terminal attach taken over"));
        assert!(!stream_end_target_missing("socket channel EOF"));
    }

    /// 事件订阅死掉时，周期/显式 snapshot 必须能把已经删掉的 pane 清出去。
    /// 这条是「在 Herdr 关掉 pane，Muxterm 里还在」的回归测试。
    #[test]
    fn topology_probe_prunes_a_pane_that_is_gone_from_the_snapshot() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("muxterm-topology-probe-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let mut stream = stream.unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], "session.snapshot");
                let response = serde_json::json!({
                    "id": request["id"],
                    "result": { "snapshot": {
                        "version": "0.9.5",
                        "protocol": 22,
                        "workspaces": [{ "workspace_id": "w1" }],
                        "tabs": [],
                        "panes": [],
                        "layouts": [],
                        "agents": [],
                    }},
                });
                stream
                    .write_all((response.to_string() + "\n").as_bytes())
                    .unwrap();
                stream.flush().ok();
            }
        });

        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &socket)), "w1");
        runtime.status = BackendStatus::Connected;
        runtime.tabs = vec![TabInfo {
            id: TabId(1),
            name: "one".into(),
            active: true,
        }];
        runtime.panes = vec![PaneInfo {
            id: PaneId(1),
            tab: TabId(1),
            active: true,
            title: "stale".into(),
            cols: 80,
            rows: 24,
        }];
        runtime.active_tab = Some(TabId(1));
        runtime.active_pane = Some(PaneId(1));
        runtime.tab_to_herdr_tab.insert(TabId(1), "w1:t1".into());
        runtime.pane_to_herdr_pane.insert(PaneId(1), "w1:p1".into());
        runtime.herdr_pane_to_pane.insert("w1:p1".into(), PaneId(1));

        runtime.request_topology_refresh();
        runtime.maybe_refresh_topology(Instant::now());
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            runtime.drain_topology_probe();
            if runtime.panes.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "topology probe did not reconcile"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(runtime.stream_slots.is_empty());
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// mock API server：只应答 pane.read，返回固定 ANSI 文本。
    fn mock_pane_read_server(socket_path: &std::path::Path, text: &'static str) {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        let listener = UnixListener::bind(socket_path).expect("bind mock API socket 失败");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                let method = v["method"].as_str().unwrap_or("");
                let id = v["id"].clone();
                let resp = match method {
                    "pane.read" => serde_json::json!({
                        "id": id,
                        "result": { "read": { "text": text } },
                    }),
                    "ping" => serde_json::json!({
                        "id": id,
                        "result": { "type": "pong" },
                    }),
                    _ => serde_json::json!({
                        "id": id,
                        "error": format!("unknown {method}"),
                    }),
                };
                let _ = stream.write_all((resp.to_string() + "\n").as_bytes());
                let _ = stream.flush();
            }
        });
    }

    /// W3：`pane.read` 只产生 `PaneIndexSnapshot`（Index 面），不得产生
    /// `PaneFrame/PaneOutput/PaneSnapshot`（Surface 面）。
    #[test]
    fn pane_read_seeds_index_without_surface_event() {
        let dir = std::env::temp_dir().join(format!("muxterm-test-seed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let api_socket = dir.join("herdr.sock");
        let seed_text = "\x1b[2J\x1b[HSEED_INDEX_TOKEN\r\n";
        mock_pane_read_server(&api_socket, seed_text);

        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &api_socket)), "w1");
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        runtime.stream_slots.insert(
            pane,
            PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe),
        );
        runtime.seed_one_pane(pane, "w1:p1");

        let queued_events = queued_state_changes(&runtime);
        let surface_events = queued_events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    StateChange::PaneFrame { .. }
                        | StateChange::PaneOutput { .. }
                        | StateChange::PaneSnapshot { .. }
                )
            })
            .count();
        assert_eq!(
            surface_events, 0,
            "pane.read 不得产生任何 Surface 事件（PaneFrame/PaneOutput/PaneSnapshot）"
        );
        assert!(
            queued_events.iter().any(|event| {
                matches!(
                    event,
                    StateChange::PaneIndexSnapshot { pane: p, .. } if *p == pane
                )
            }),
            "pane.read 必须产生 PaneIndexSnapshot"
        );
        assert_eq!(
            runtime.outputs.get(&pane).map(CappedBytes::as_slice),
            Some(seed_text.as_bytes()),
            "Index 快照字节必须进 outputs"
        );
        assert!(
            runtime.stream_slots.get(&pane).unwrap().seed_pending,
            "attach seed 必须在 stream slot 建立后标记 seed_pending"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// W3：generation 切换时保留旧像素（outputs），直到新 generation 的
    /// full frame 到达才替换；旧 generation 的 full 不得覆盖当前 Index。
    #[test]
    fn generation_change_keeps_old_surface_until_new_full() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        runtime.preferred_client_size = Some((80, 24));
        let (tx, rx) = super::super::observe::channel();
        runtime.stream_tx = Some(tx.clone());
        runtime.stream_rx = Some(rx);
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        runtime.stream_slots.insert(pane, slot);

        // generation 1 的首个 full：写入 outputs。
        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 1,
            event_ordinal: 1,
            wire_seq: 1,
            bytes: b"GEN1_FULL".to_vec(),
            width: 80,
            height: 24,
            full: true,
        })
        .unwrap();
        runtime.drain_stream();
        assert_eq!(runtime.outputs.get(&pane).unwrap().as_slice(), b"GEN1_FULL");

        // 切换到 generation 2（模拟 promote/demote）：旧像素保留。
        runtime.start_stream_replacing(pane, StreamMode::Observe, false);
        assert_eq!(
            runtime.outputs.get(&pane).unwrap().as_slice(),
            b"GEN1_FULL",
            "generation 切换不得清空旧像素"
        );

        // generation 1 的迟到 full：必须丢弃（stale），不得覆盖当前 Index。
        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: 1,
            event_ordinal: 2,
            wire_seq: 2,
            bytes: b"STALE_GEN1_FULL".to_vec(),
            width: 80,
            height: 24,
            full: true,
        })
        .unwrap();
        runtime.drain_stream();
        assert_eq!(
            runtime.outputs.get(&pane).unwrap().as_slice(),
            b"GEN1_FULL",
            "stale generation full 不得覆盖当前 Index"
        );

        // generation 2 的 full：替换旧像素。
        let gen2 = runtime.stream_slots.get(&pane).unwrap().generation;
        tx.send(PaneStreamEvent::Frame {
            pane,
            generation: gen2,
            event_ordinal: 1,
            wire_seq: 1,
            bytes: b"GEN2_FULL".to_vec(),
            width: 80,
            height: 24,
            full: true,
        })
        .unwrap();
        runtime.drain_stream();
        assert_eq!(
            runtime.outputs.get(&pane).unwrap().as_slice(),
            b"GEN2_FULL",
            "新 generation full 到达后才替换旧像素"
        );
    }

    #[test]
    fn foreground_reactivation_rearms_degraded_stream_without_takeover() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.foreground = false;
        runtime.preferred_client_size = Some((178, 50));
        runtime.active_tab = Some(TabId(1));
        runtime.active_pane = Some(PaneId(6));
        runtime.panes.push(PaneInfo {
            id: PaneId(6),
            tab: TabId(1),
            active: true,
            title: "codex".into(),
            cols: 178,
            rows: 50,
        });
        runtime.pane_to_herdr_pane.insert(PaneId(6), "w1:p6".into());
        runtime.pane_client_sizes.insert(PaneId(6), (178, 50));
        runtime.ensure_stream_channels();
        let mut slot = PaneStreamSlot::new(PaneId(6), "w1:p6", StreamMode::Observe);
        slot.state = SlotState::Degraded;
        slot.new_user_intent(true); // 旧焦点许可不能跨失败后的 workspace 激活继承。
        runtime.stream_slots.insert(PaneId(6), slot);
        runtime.set_foreground(true);
        assert_eq!(
            runtime.test_slot_state(PaneId(6)),
            Some(SlotState::Starting)
        );
        assert_eq!(runtime.test_control_takeover_starts(PaneId(6)), 0);
    }

    #[test]
    fn detached_mutation_results_cannot_update_reconnected_runtime() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let now = Instant::now();
        let old_id = runtime
            .mutation_queue
            .enqueue(MutationKind::NewTab, now)
            .unwrap();
        let (tx, receiver) = mpsc::channel();
        runtime.mutation_io = Some(PendingMutationIo {
            operation_id: old_id,
            generation: runtime.lifecycle_generation,
            is_probe: false,
            started_at: Instant::now(),
            receiver,
        });
        runtime.stop_all_streams();
        let next_id = runtime
            .mutation_queue
            .enqueue(MutationKind::NewTab, now)
            .unwrap();
        runtime.mutation_queue.head_mut().unwrap().mark_dispatched(
            runtime.lifecycle_generation,
            HashSet::new(),
            HashSet::new(),
            now,
        );
        // detach 已清掉旧的 mutation_io（worker 结果没人接收）：晚到结果既
        // 不能更新新 runtime，也不该让测试 panic。
        let _ = tx.send(Ok(MutationIoValue::Dispatched(serde_json::json!({
            "tab": {"tab_id": "w1:t99"}, "pane": {"pane_id": "w1:p99"}
        }))));
        runtime.drain_mutation_io();
        let next = runtime.mutation_queue.in_flight().unwrap();
        assert_eq!(next.mutation_id, next_id);
        assert!(next.expected_pane.is_none());
        assert!(runtime.focus_pin.is_none());
    }

    #[test]
    fn mutation_dispatch_does_not_block_event_pump_on_slow_api() {
        slow_runtime_api_keeps_event_pump_responsive("dispatch");
    }

    #[test]
    fn mutation_probe_does_not_block_event_pump_on_slow_api() {
        slow_runtime_api_keeps_event_pump_responsive("probe");
    }

    #[test]
    fn new_pane_index_seed_does_not_block_event_pump_on_slow_api() {
        slow_runtime_api_keeps_event_pump_responsive("seed");
    }

    #[test]
    fn event_subscription_restart_does_not_block_event_pump_on_slow_api() {
        slow_runtime_api_keeps_event_pump_responsive("subscribe");
    }

    fn slow_runtime_api_keeps_event_pump_responsive(stage: &str) {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let dir = std::env::temp_dir().join(format!(
            "muxterm-test-slow-api-{}-{stage}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("api.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(socket.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let _ = socket.write_all(
                b"{\"result\":{\"tab\":{\"tab_id\":\"w1:t2\"},\"pane\":{\"pane_id\":\"w1:p2\"}}}\n",
            );
        });
        let mut runtime = HerdrRuntime::new(Arc::new(HerdrSession::new("test", &path)), "w1");
        runtime.status = BackendStatus::Connected;
        runtime
            .mutation_queue
            .enqueue(MutationKind::NewTab, Instant::now())
            .unwrap();
        let start = Instant::now();
        if stage == "probe" {
            let head = runtime.mutation_queue.head_mut().unwrap();
            head.mark_dispatched(
                runtime.lifecycle_generation,
                HashSet::new(),
                HashSet::new(),
                start,
            );
            head.next_probe_at = Some(start);
        }
        match stage {
            "seed" => runtime.seed_new_pane_async(PaneId(1), "w1:p1"),
            "subscribe" => {
                let (tx, _rx) = mpsc::channel();
                runtime.event_tx = Some(tx);
                runtime.restart_event_stream();
            }
            _ => runtime.tick_mutations(start),
        }
        let elapsed = start.elapsed();
        server.join().unwrap();
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
        assert!(
            elapsed < Duration::from_millis(150),
            "event pump blocked for {elapsed:?}"
        );
    }

    /// 用户正在看的 Control pane 不能等满 5 秒：1.5 秒无 full 就重新订阅。
    #[test]
    fn active_control_pane_retries_before_the_generic_full_deadline() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(3);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 92,
            rows: 44,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p3".into());
        runtime.active_pane = Some(pane);
        runtime.ensure_stream_channels();
        let mut slot = PaneStreamSlot::new(pane, "w1:p3", StreamMode::Control);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Control);
        slot.started_at = Some(Instant::now() - Duration::from_millis(1600));
        runtime.stream_slots.insert(pane, slot);

        runtime.degrade_stalled_streams(Instant::now());
        assert_eq!(
            runtime.test_slot_state(pane),
            Some(SlotState::Backoff),
            "看的见的 Control pane 1.5s 无 full 应重新订阅，而不是干等 5s"
        );
        assert!(
            runtime.test_stream_starts(pane) == 0,
            "重新订阅要等 retry_at 到期后的 tick，不能在超时回调里同步重开"
        );
    }

    /// hidden Observe 不按用户可见路径加压，仍然等满 5 秒。
    #[test]
    fn hidden_observe_keeps_the_longer_full_deadline() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        runtime.active_pane = Some(PaneId(1));
        let hidden = PaneId(8);
        runtime.panes.push(PaneInfo {
            id: hidden,
            tab: TabId(2),
            active: false,
            title: "hidden".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(hidden, "w1:p8".into());
        runtime.ensure_stream_channels();
        let mut slot = PaneStreamSlot::new(hidden, "w1:p8", StreamMode::Observe);
        slot.generation = 1;
        slot.state = SlotState::Live;
        slot.actual_mode = Some(StreamMode::Observe);
        slot.started_at = Some(Instant::now() - Duration::from_millis(1600));
        runtime.stream_slots.insert(hidden, slot);

        runtime.degrade_stalled_streams(Instant::now());
        assert_eq!(
            runtime.test_slot_state(hidden),
            Some(SlotState::Live),
            "hidden Observe 1.5s 还不能判死"
        );
    }

    /// W3：full frame 超时（fake clock）→ Degraded，且不 fallback 重放
    /// pane.read（outputs 保持未播种）。
    #[test]
    fn full_frame_timeout_after_five_seconds_is_degraded_without_index_fallback() {
        let mut runtime = HerdrRuntime::new(
            Arc::new(HerdrSession::new("test", "/tmp/muxterm-no-socket")),
            "w1",
        );
        runtime.status = BackendStatus::Connected;
        let pane = PaneId(1);
        runtime.panes.push(PaneInfo {
            id: pane,
            tab: TabId(1),
            active: true,
            title: "pane".into(),
            cols: 80,
            rows: 24,
        });
        runtime.pane_to_herdr_pane.insert(pane, "w1:p1".into());
        runtime.ensure_stream_channels();
        let mut slot = PaneStreamSlot::new(pane, "w1:p1", StreamMode::Observe);
        slot.generation = 1;
        slot.state = SlotState::Starting;
        slot.started_at = Some(Instant::now() - std::time::Duration::from_secs(6));
        runtime.stream_slots.insert(pane, slot);

        runtime.degrade_stalled_streams(Instant::now());
        assert_eq!(
            runtime.test_slot_state(pane),
            Some(SlotState::Degraded),
            "5 秒无 full 必须 Degraded"
        );
        assert_eq!(
            runtime.outputs.get(&pane),
            None,
            "Degraded 不得 fallback 重放 pane.read"
        );
        assert_eq!(runtime.test_stream_starts(pane), 0, "超时不触发重试启动");
    }
}
