//! Workspace：池里一格，包装一个 Runtime。
//!
//! 一个 Workspace = 一个 Runtime + 本工作区 pane 文本副本。Runtime 推
//! `RenderEvent::PaneOutput` 时，Workspace 把原始字节喂进对应 Pane 的
//! `TerminalState`（Index 面，供搜索/提醒；live 显示仍走 Surface 原始字节）。

use std::collections::{HashMap, HashSet, VecDeque};

use crate::activity::attention::signal::AttentionSignal;
use crate::activity::attention::state::PaneStatus;
use crate::protocol::state::{PaneAgentInfo, PaneAgentStatus, State, StateChange};
use crate::protocol::task::{Task, TaskOutcome};
use crate::protocol::terminal::emulate::DEFAULT_SCROLLBACK_LINES;
use crate::protocol::terminal::program_status::ProgramStatusSnapshot;
use crate::protocol::WorkspaceId;
use crate::protocol::{PaneId, TabId};
use crate::runtime::{ControlEvent, RenderEvent, Runtime, RuntimeBatch, RuntimeSignal};
use crate::workspace::pane_buf::PaneBuf;
use crate::workspace::provenance::WorkspaceProvenance;
use crate::workspace::ssh_port_discovery::SshPortDiscovery;
use crate::workspace::template::WorkspaceTemplate;
use crate::workspace::template_apply::{TemplateApplication, TemplateApplyReport};
use crate::workspace::terminal_model::TerminalModel;

/// 一次搜索命中：工作区 + tab + pane + scrollback seq + 行文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub workspace_id: String,
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub seq: u64,
    pub line: String,
}

const INDEX_FEED_CHUNK_BYTES: usize = 16 * 1024;
const INDEX_FEED_BUDGET_BYTES: usize = 64 * 1024;
const INDEX_PANE_BACKLOG_LIMIT: usize = 2 * 1024 * 1024;

/// Index 队列里的一块工作。
///
/// 整帧/快照/历史都必须走同一队列，否则一次 attach 洪峰会在单次 poll 里
/// 同步解析几 MB，把共享泵（常在主线程）阻塞上百毫秒。
#[derive(Debug)]
enum IndexFeed {
    /// live 输出：追加到现有解析器。可被预算切分。
    Append(Vec<u8>),
    /// 权威快照/整帧：先重置解析器，再喂字节。可被预算切分。
    Replace { kind: ReplaceKind, data: Vec<u8> },
    /// attach 前的历史行（换行分隔纯文本，非 VT 流）：整块插入 scrollback 前部。
    /// Runtime 每批最多 `HISTORY_BACKFILL_CHUNK_LINES` 行，不切分。
    History(Vec<u8>),
}

impl IndexFeed {
    fn len(&self) -> usize {
        match self {
            Self::Append(data) | Self::History(data) => data.len(),
            Self::Replace { data, .. } => data.len(),
        }
    }
}

/// 权威替换的三种来源；重置后喂字节的语义一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplaceKind {
    /// Runtime capture 的权威快照（`PaneSnapshot`）。
    Snapshot,
    /// Runtime 完整画面帧（`PaneFrame`）。
    Frame,
    /// 只进 Index 的 attach 种子（`PaneIndexSnapshot`）。
    IndexSnapshot,
}

/// `pop` 的一块可喂数据。
struct IndexChunk {
    pane: PaneId,
    data: Vec<u8>,
    /// 必须先重置解析器（只有替换的第一片为 true）。
    reset: Option<ReplaceKind>,
    /// 换行分隔的历史行，不是 VT 流。
    history: bool,
}

#[derive(Default)]
struct PaneIndexBacklog {
    panes: HashMap<PaneId, VecDeque<IndexFeed>>,
    bytes: HashMap<PaneId, usize>,
    order: VecDeque<PaneId>,
    suspended: HashSet<PaneId>,
}

impl PaneIndexBacklog {
    /// Returns true only when this append newly overflows and fences the pane.
    fn append(&mut self, pane: PaneId, data: &[u8]) -> bool {
        if data.is_empty() || self.suspended.contains(&pane) {
            return false;
        }
        let pending = self.bytes.get(&pane).copied().unwrap_or(0);
        if pending.saturating_add(data.len()) > INDEX_PANE_BACKLOG_LIMIT {
            self.remove(pane);
            self.suspended.insert(pane);
            tracing::warn!(
                target: "muxterm::index",
                pane = pane.0,
                backlog_limit = INDEX_PANE_BACKLOG_LIMIT,
                "pane index backlog suspended until authoritative snapshot"
            );
            return true;
        }
        self.push_back(pane, IndexFeed::Append(data.to_vec()));
        false
    }

    /// 权威替换：丢弃更早的待喂 live 输出（已被快照覆盖），保留待插入的历史。
    fn push_replace(&mut self, pane: PaneId, kind: ReplaceKind, data: Vec<u8>) {
        self.suspended.remove(&pane);
        let queue = self.panes.entry(pane).or_default();
        // 历史行不被快照覆盖，但必须排在替换之后，所以保留并让它落在后面。
        let mut kept: VecDeque<IndexFeed> = queue
            .drain(..)
            .filter(|feed| matches!(feed, IndexFeed::History(_)))
            .collect();
        let mut next = VecDeque::new();
        if !data.is_empty() {
            next.push_back(IndexFeed::Replace { kind, data });
        }
        next.append(&mut kept);
        let bytes: usize = next.iter().map(IndexFeed::len).sum();
        *queue = next;
        if bytes == 0 {
            self.panes.remove(&pane);
            self.bytes.remove(&pane);
            self.order.retain(|queued| *queued != pane);
            return;
        }
        self.bytes.insert(pane, bytes);
        if !self.order.contains(&pane) {
            self.order.push_back(pane);
        }
    }

    /// attach 历史：不被快照覆盖，排在已有替换之后。
    fn push_history(&mut self, pane: PaneId, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        let len = data.len();
        let queue = self.panes.entry(pane).or_default();
        if queue.is_empty() && !self.order.contains(&pane) {
            self.order.push_back(pane);
        }
        queue.push_back(IndexFeed::History(data));
        *self.bytes.entry(pane).or_default() += len;
    }

    fn push_back(&mut self, pane: PaneId, feed: IndexFeed) {
        let len = feed.len();
        let queue = self.panes.entry(pane).or_default();
        if queue.is_empty() && !self.order.contains(&pane) {
            self.order.push_back(pane);
        }
        queue.push_back(feed);
        *self.bytes.entry(pane).or_default() += len;
    }

    fn pop(&mut self, max_bytes: usize) -> Option<IndexChunk> {
        let limit = max_bytes.max(1);
        let pane = self.order.pop_front()?;
        let queue = self.panes.get_mut(&pane)?;
        let feed = queue.pop_front()?;
        let chunk = match feed {
            IndexFeed::History(data) => IndexChunk {
                pane,
                data,
                reset: None,
                history: true,
            },
            IndexFeed::Append(mut data) => {
                if data.len() > limit {
                    queue.push_front(IndexFeed::Append(data.split_off(limit)));
                }
                IndexChunk {
                    pane,
                    data,
                    reset: None,
                    history: false,
                }
            }
            IndexFeed::Replace { kind, mut data } => {
                // 第一片负责重置；余下按追加继续，避免重复 reset。
                if data.len() > limit {
                    queue.push_front(IndexFeed::Append(data.split_off(limit)));
                }
                IndexChunk {
                    pane,
                    data,
                    reset: Some(kind),
                    history: false,
                }
            }
        };
        let pending = self.bytes.get(&pane).copied().unwrap_or(0);
        self.bytes
            .insert(pane, pending.saturating_sub(chunk.data.len()));
        // 还有剩余就让位给别的 pane（round-robin），空队列才从 order 移除。
        if self.panes.get(&pane).is_some_and(VecDeque::is_empty) {
            self.panes.remove(&pane);
            self.bytes.remove(&pane);
        } else {
            self.order.push_back(pane);
        }
        Some(chunk)
    }

    /// 取走该 pane 全部待喂工作，保留排队顺序（取消挂起）。
    fn reset(&mut self, pane: PaneId) {
        self.remove(pane);
        self.suspended.remove(&pane);
    }

    fn remove(&mut self, pane: PaneId) {
        self.panes.remove(&pane);
        self.bytes.remove(&pane);
        self.order.retain(|queued| *queued != pane);
    }
}

/// 一个工作区：稳定 id + 一个 Runtime + 本工作区 pane 缓冲（PaneBuf）。
pub struct Workspace {
    id: WorkspaceId,
    name: String,
    model: TerminalModel,
    panes: HashMap<PaneId, PaneBuf>,
    /// 本工作区 PaneBuf 的统一 scrollback 上限（行数）。
    ///
    /// Runtime（例如 tmux capture）与索引面必须使用同一上限，否则 attach
    /// 能播种的历史会比搜索/viewport 实际保留的历史更长或更短。
    scrollback_lines: usize,
    agents: HashMap<PaneId, PaneAgentInfo>,
    runtime_attention: HashMap<PaneId, Vec<AttentionSignal>>,
    /// PaneOutput parsing is chunked round-robin so one repaint-heavy agent
    /// cannot monopolize the shared Workspace event pump.
    pending_index_output: PaneIndexBacklog,
    indexed_panes: HashSet<PaneId>,
    /// Catalog 打开时保存的规范化目标（W6 §11.2）。
    /// Recent/重连/高亮只读这份 Core 元数据，禁止从 WorkspaceId 反向猜。
    resolved_target: Option<crate::catalog::ResolvedTarget>,
    /// 异步附件等操作绑定实例，关闭后以相同 ID 重开也不能收到旧输入。
    instance_id: u64,
    /// 从解析后的打开 spec 复制的 Project/Worktree 归属。
    provenance: Option<WorkspaceProvenance>,
    /// 仅 create Workspace 使用的非阻塞模板应用器。
    template_application: Option<TemplateApplication>,
    /// 模板应用完成后的稳定报告。
    template_apply_report: Option<TemplateApplyReport>,
    /// SSH applications explicitly advertising loopback web-server URLs.
    ssh_port_discovery: Option<SshPortDiscovery>,
}

impl Workspace {
    /// 创建工作区，接管给定 backend（W4 改名为 Runtime）。
    pub fn new(id: WorkspaceId, name: String, runtime: Box<dyn Runtime>) -> Self {
        Self::new_with_scrollback(id, name, runtime, DEFAULT_SCROLLBACK_LINES)
    }

    /// 创建工作区并指定 PaneBuf 的 scrollback 上限。
    pub fn new_with_scrollback(
        id: WorkspaceId,
        name: String,
        runtime: Box<dyn Runtime>,
        scrollback_lines: usize,
    ) -> Self {
        static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let ssh_port_discovery =
            (id.transport == "ssh" && id.runtime != "herdr").then(SshPortDiscovery::default);
        Self {
            id,
            name,
            model: TerminalModel::new(runtime),
            panes: HashMap::new(),
            scrollback_lines: scrollback_lines.max(1),
            agents: HashMap::new(),
            runtime_attention: HashMap::new(),
            pending_index_output: PaneIndexBacklog::default(),
            indexed_panes: HashSet::new(),
            resolved_target: None,
            instance_id: NEXT_INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            provenance: None,
            template_application: None,
            template_apply_report: None,
            ssh_port_discovery,
        }
    }

    /// 稳定工作区 id。
    pub fn id(&self) -> &WorkspaceId {
        &self.id
    }

    pub(crate) fn instance_id(&self) -> u64 {
        self.instance_id
    }

    /// Catalog 打开时保存的规范化目标（Core 唯一所有权；Recent/重连只读它）。
    pub fn resolved_target(&self) -> Option<&crate::catalog::ResolvedTarget> {
        self.resolved_target.as_ref()
    }

    /// Workspace 从 Projects 打开时的 Project/Worktree 归属。
    pub fn provenance(&self) -> Option<&WorkspaceProvenance> {
        self.provenance.as_ref()
    }

    /// 设置由 native Worktree provider 返回的 Workspace 归属。
    pub fn set_provenance(&mut self, provenance: Option<WorkspaceProvenance>) {
        self.provenance = provenance;
    }

    /// 保存规范化目标（仅 Catalog::open_resolved 调用；frontend 不得复制第二份）。
    pub fn set_resolved_target(&mut self, resolved: crate::catalog::ResolvedTarget) {
        self.name = resolved.display_name();
        self.provenance = resolved.spec.provenance.clone();
        self.resolved_target = Some(resolved);
    }

    /// 用户可见的工作区名。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 本工作区 PaneBuf 使用的 scrollback 上限。
    pub fn scrollback_lines(&self) -> usize {
        self.scrollback_lines
    }

    /// 只读访问底层 Runtime。
    pub fn runtime(&self) -> &dyn Runtime {
        self.model.runtime()
    }

    /// 换掉底层 Runtime（W17a 自动重连；PaneBuf 副本保留）。
    pub fn swap_runtime(&mut self, runtime: Box<dyn Runtime>) {
        self.model.swap_runtime(runtime);
    }

    /// Pool 前台/后台切换转发（`Runtime::set_foreground`）。
    ///
    /// 只有 Pool 调用（active/background 转换恰好一次）；tmux/shell 默认
    /// no-op，Herdr 用它决定 active pane 是否持有 writable control。
    pub fn set_foreground(&mut self, foreground: bool) {
        self.model.runtime_mut().set_foreground(foreground);
    }

    /// 可变访问底层 Runtime，供测试注入事件。
    pub fn runtime_mut(&mut self) -> &mut dyn Runtime {
        self.model.runtime_mut()
    }

    /// Remote loopback ports advertised by this SSH workspace's pane output.
    pub fn ssh_ports(&self) -> Vec<u16> {
        self.ssh_port_discovery
            .as_ref()
            .map(|discovery| discovery.ports().collect())
            .unwrap_or_default()
    }

    /// Check whether a pane-advertised SSH port was hidden by the user.
    pub fn is_ssh_port_ignored(&self, port: u16) -> bool {
        self.ssh_port_discovery
            .as_ref()
            .is_some_and(|discovery| discovery.is_ignored(port))
    }

    /// Ignore a discovered port until this workspace is closed.
    pub fn ignore_ssh_port(&mut self, port: u16) -> bool {
        self.ssh_port_discovery
            .as_mut()
            .is_some_and(|discovery| discovery.ignore(port))
    }

    /// 只读访问当前状态快照。
    pub fn state(&self) -> &dyn State {
        self.model.state()
    }

    /// 执行一个 Task（NewTab / SplitPane / SendKeys / …）。
    pub fn execute(&mut self, task: Task) -> anyhow::Result<TaskOutcome> {
        self.model.execute(self.apply_workspace_defaults(task))
    }

    /// 未指定 workdir 的 NewTab 使用 Workspace 项目路径；pane split 仍由
    /// Runtime 继承当前 pane cwd。
    fn apply_workspace_defaults(&self, task: Task) -> Task {
        match task {
            Task::NewTab {
                name,
                command,
                workdir: None,
            } => {
                let is_herdr = self.resolved_target.as_ref().is_some_and(|target| {
                    target.canonical.runtime == crate::projects::TargetRuntime::Herdr
                }) || self.id.runtime == "herdr";
                let usable_path = |path: &str| {
                    let path = path.trim();
                    (!path.is_empty() && !(is_herdr && is_herdr_workspace_token(path)))
                        .then(|| path.to_string())
                };
                // Herdr 的 attach 规格（spec.path / WorkspaceId.path）是身份字段
                // `w3` / `wT`，不是目录。只有项目保存的 workpath 能用；没有就
                // 交给 Runtime 用 worktree checkout / pane cwd 兜底。
                let workdir = if is_herdr {
                    self.resolved_target
                        .as_ref()
                        .and_then(|target| usable_path(&target.canonical.path))
                } else {
                    self.resolved_target
                        .as_ref()
                        .and_then(|target| usable_path(&target.canonical.path))
                        .or_else(|| {
                            self.resolved_target
                                .as_ref()
                                .and_then(|target| usable_path(&target.spec.path))
                        })
                        .or_else(|| usable_path(&self.id.path))
                };
                Task::NewTab {
                    name,
                    command,
                    workdir,
                }
            }
            other => other,
        }
    }

    /// 建立连接（spawn tmux / 启动本地 shell）。
    pub async fn connect(&mut self) -> anyhow::Result<()> {
        self.model.connect().await?;
        self.advance_template_application_for_batch(&RuntimeBatch::default());
        Ok(())
    }

    /// 关闭 Runtime 并释放资源。
    pub async fn shutdown(&mut self) -> anyhow::Result<()> {
        self.model.shutdown().await
    }

    /// Start applying a create-time template through normal Runtime Tasks.
    ///
    /// This method only queues bounded work. Any NewTab/SplitPane accepted by
    /// the Runtime remains pending until the corresponding topology events and
    /// MutationSettled event are consumed by refresh/take_events.
    pub fn start_template(&mut self, template: WorkspaceTemplate) -> anyhow::Result<()> {
        if self.template_application.is_some() {
            anyhow::bail!("workspace 已有模板应用正在进行");
        }
        if self.template_apply_report.is_some() {
            anyhow::bail!("workspace 模板已经应用完成");
        }
        let mut application = TemplateApplication::new(template)?;
        application.bootstrap(self.model.state());
        self.template_application = Some(application);
        self.advance_template_application_for_batch(&RuntimeBatch::default());
        Ok(())
    }

    /// Whether a create-time template still has asynchronous work pending.
    pub fn template_application_pending(&self) -> bool {
        self.template_application.is_some()
    }

    /// Stable result once template application has completed or failed.
    pub fn template_apply_report(&self) -> Option<&TemplateApplyReport> {
        self.template_apply_report.as_ref()
    }

    /// 拉取尚未消费的状态变更事件，并把 `PaneOutput` 喂进本工作区 pane 文本。
    #[doc(hidden)]
    pub fn take_events(&mut self) -> Vec<StateChange> {
        self.take_batch().into_state_changes()
    }

    /// 先从 Runtime 拉取最新事件（异步输出），再取走并喂进本工作区副本。
    #[doc(hidden)]
    pub fn refresh(&mut self) -> Vec<StateChange> {
        self.refresh_batch().into_state_changes()
    }

    /// 拉取待消费事件，以三条 lane 交付给 Pool。
    pub fn take_batch(&mut self) -> RuntimeBatch {
        let batch = self.model.take_batch();
        self.feed_batch(&batch);
        self.advance_template_application_for_batch(&batch);
        batch
    }

    /// 刷新 Runtime，再以三条 lane 交付给 Pool。
    pub fn refresh_batch(&mut self) -> RuntimeBatch {
        let batch = {
            let _timing = crate::performance::RUNTIME.enter();
            self.model.refresh_batch()
        };
        self.feed_batch(&batch);
        self.advance_template_application_for_batch(&batch);
        batch
    }

    fn advance_template_application_for_batch(&mut self, batch: &RuntimeBatch) {
        let Some(mut application) = self.template_application.take() else {
            return;
        };
        let capabilities = self.model.runtime().support();
        application.observe_batch(self.model.state(), batch);
        loop {
            let Some(task) = application.next_task(self.model.state(), capabilities) else {
                break;
            };
            match self.model.execute(task) {
                Ok(outcome) => application.on_task_outcome(outcome),
                Err(error) => application.on_task_error(error),
            }
            if !application.is_pending() {
                break;
            }
        }
        if application.report().completed {
            self.template_apply_report = Some(application.report().clone());
        } else {
            self.template_application = Some(application);
        }
    }

    /// 某 pane 的文本（可见屏 + scrollback，供搜索/提醒）。
    pub fn pane_text(&self, pane: PaneId) -> String {
        self.panes
            .get(&pane)
            .map(|t| t.last_n_lines(self.scrollback_lines).join("\n"))
            .unwrap_or_default()
    }

    /// 某 pane 的 scrollback 中指定 seq 的行索引（W17c 搜索跳转用）。
    pub fn pane_line_index_by_seq(&self, pane: PaneId, seq: u64) -> Option<usize> {
        self.panes.get(&pane).and_then(|t| t.line_index_by_seq(seq))
    }

    /// 搜索命中 seq 对应的 viewport 偏移（0 = 可见屏 / 未找到）。
    pub fn pane_viewport_offset_for_seq(&self, pane: PaneId, seq: u64) -> u32 {
        self.panes
            .get(&pane)
            .map(|t| t.viewport_offset_for_seq(seq))
            .unwrap_or(0)
    }

    /// 搜索/命令刻度的严格 viewport 查询；`None` 表示 seq 已被有界
    /// scrollback 淘汰，不能把它误当成 offset=0 的可见行。
    pub fn pane_viewport_offset_for_seq_checked(&self, pane: PaneId, seq: u64) -> Option<u32> {
        self.panes
            .get(&pane)
            .and_then(|t| t.viewport_offset_for_seq_checked(seq))
    }

    /// 某 pane 的 OSC 133 命令刻度（W18h 滚动条红绿标记）。
    pub fn pane_command_marks(
        &self,
        pane: PaneId,
    ) -> Vec<crate::protocol::terminal::emulate::CommandMark> {
        self.panes
            .get(&pane)
            .map(|t| t.command_marks().to_vec())
            .unwrap_or_default()
    }

    /// 当前刻度之前最近的一条命令。
    pub fn pane_previous_command_mark(
        &self,
        pane: PaneId,
        current_seq: u64,
    ) -> Option<crate::protocol::terminal::emulate::CommandMark> {
        self.panes
            .get(&pane)
            .and_then(|t| t.previous_command_mark(current_seq))
            .cloned()
    }

    /// 当前刻度之后最近的一条命令。
    pub fn pane_next_command_mark(
        &self,
        pane: PaneId,
        current_seq: u64,
    ) -> Option<crate::protocol::terminal::emulate::CommandMark> {
        self.panes
            .get(&pane)
            .and_then(|t| t.next_command_mark(current_seq))
            .cloned()
    }

    pub fn pane_last_successful_command(
        &self,
        pane: PaneId,
    ) -> Option<crate::protocol::terminal::emulate::CommandMark> {
        self.panes
            .get(&pane)
            .and_then(|t| t.last_successful_command())
            .cloned()
    }

    pub fn pane_last_failed_command(
        &self,
        pane: PaneId,
    ) -> Option<crate::protocol::terminal::emulate::CommandMark> {
        self.panes
            .get(&pane)
            .and_then(|t| t.last_failed_command())
            .cloned()
    }

    /// 某 pane 的一次性 Surface seed。
    pub(crate) fn pane_surface_seed_ansi(&self, pane: PaneId) -> Vec<u8> {
        self.panes
            .get(&pane)
            .map(|t| t.surface_seed_ansi())
            .unwrap_or_default()
    }

    /// 某 pane 最新稳定行 ID。
    pub fn pane_latest_line_seq(&self, pane: PaneId) -> u64 {
        self.panes
            .get(&pane)
            .map(|t| t.latest_line_seq())
            .unwrap_or(0)
    }

    /// 某 pane 的最近 n 行。
    pub fn pane_last_n_lines(&self, pane: PaneId, n: usize) -> Vec<String> {
        self.panes
            .get(&pane)
            .map(|t| t.last_n_lines(n))
            .unwrap_or_default()
    }

    /// 某 pane 的原始字节环（peek / 小终端播种用）。
    pub fn pane_raw_bytes(&self, pane: PaneId) -> Vec<u8> {
        self.panes
            .get(&pane)
            .map(|t| t.raw_bytes())
            .unwrap_or_default()
    }

    /// 取走某 pane 的 OSC/CSI 查询应答。
    pub fn take_reply(&mut self, pane: PaneId) -> Vec<u8> {
        self.panes
            .get_mut(&pane)
            .map(|t| t.take_reply())
            .unwrap_or_default()
    }

    /// 某 pane 的可见网格 ANSI（首屏播种用；禁止当 live 显示）。
    pub(crate) fn pane_visible_ansi(&self, pane: PaneId) -> Vec<u8> {
        self.panes
            .get(&pane)
            .map(|t| t.visible_ansi())
            .unwrap_or_default()
    }

    /// 某 pane 还能往历史上滚的最大 offset（0 = 没有离屏历史）。
    pub fn pane_history_max_offset(&self, pane: PaneId, rows: u32) -> u32 {
        self.panes
            .get(&pane)
            .map(|t| t.history_max_offset(rows))
            .unwrap_or(0)
    }

    /// 某 pane 的配置 scrollback 上限（主要供容量合同测试/诊断）。
    pub fn pane_scrollback_capacity(&self, pane: PaneId) -> usize {
        self.panes
            .get(&pane)
            .map(|t| t.scrollback_capacity())
            .unwrap_or(self.scrollback_lines)
    }

    /// 某 pane 的滚动窗口 ANSI。
    ///
    /// 只给 history 合同测试用；live Surface 禁止走 dump。
    #[doc(hidden)]
    pub fn pane_scroll_ansi(&self, pane: PaneId, offset: u32, rows: u32) -> Vec<u8> {
        self.panes
            .get(&pane)
            .map(|t| t.scroll_ansi(offset, rows))
            .unwrap_or_default()
    }

    /// 某 pane 网格是否全空。
    pub fn pane_is_blank(&self, pane: PaneId) -> bool {
        self.panes.get(&pane).map(|t| t.is_blank()).unwrap_or(true)
    }

    /// 某 pane 是否 bracketed paste 模式。
    pub fn pane_bracketed_paste(&self, pane: PaneId) -> bool {
        self.panes
            .get(&pane)
            .map(|t| t.bracketed_paste())
            .unwrap_or(false)
    }

    /// Runtime 归一化后的 pane agent 完整快照。
    pub fn pane_agent(&self, pane: PaneId) -> Option<&PaneAgentInfo> {
        self.agents.get(&pane)
    }

    /// 某 pane 的 viewport 滚动偏移。
    pub fn pane_viewport(&self, pane: PaneId) -> u32 {
        self.panes.get(&pane).map(|t| t.viewport()).unwrap_or(0)
    }

    /// 设置某 pane 的 viewport 滚动偏移（跳转后恢复）。
    pub fn set_pane_viewport(&mut self, pane: PaneId, offset: u32) {
        if let Some(t) = self.panes.get_mut(&pane) {
            t.set_viewport(offset);
        }
    }

    /// 取走某 pane 尚未消费的注意力信号。
    pub fn take_attention_signals(
        &mut self,
        pane: PaneId,
    ) -> Vec<crate::activity::attention::signal::AttentionSignal> {
        let mut signals = self
            .panes
            .get_mut(&pane)
            .map(|t| t.take_attention_signals())
            .unwrap_or_default();
        // 结构化 Runtime 状态放在字节启发式之后，保证同一批里权威状态
        // 最终生效；AttentionEngine 会继续记住该 pane 的权威来源。
        if let Some(runtime) = self.runtime_attention.remove(&pane) {
            signals.extend(runtime);
        }
        signals
    }

    /// 某 pane 的可见屏快照（tmux agent 屏幕规则）。
    /// OSC 7501 程序状态（自上次导出以来变化；无变化为 None）。
    pub fn pane_program_status_snapshot(&self, pane: PaneId) -> Option<ProgramStatusSnapshot> {
        self.panes
            .get(&pane)
            .and_then(|buf| buf.program_status_snapshot())
    }

    pub fn pane_screen_snapshot(
        &self,
        pane: PaneId,
    ) -> crate::activity::attention::screen::ScreenSnapshot {
        self.panes
            .get(&pane)
            .map(|buf| buf.screen_snapshot())
            .unwrap_or_default()
    }

    /// 某 pane 最近一次 feed 的 seq + 最后非空行。
    pub fn pane_last_line_seq(&self, pane: PaneId) -> (String, u64) {
        self.panes
            .get(&pane)
            .map(|t| t.last_line_seq())
            .unwrap_or_default()
    }

    /// 测试/注入用：直接向某 pane 的 PaneBuf 喂字节（绕过 Runtime）。
    pub fn feed_pane_bytes(&mut self, pane: PaneId, bytes: &[u8], cols: u16, rows: u16) {
        let scrollback_lines = self.scrollback_lines;
        let buf = self.panes.entry(pane).or_insert_with(|| {
            PaneBuf::new(usize::from(cols), usize::from(rows), scrollback_lines)
        });
        buf.feed(bytes, cols, rows);
    }

    /// 搜索本工作区某 pane，返回带 tab 的命中。
    pub fn search_pane(&self, pane: PaneId, query: &str) -> Vec<SearchHit> {
        let Some(buf) = self.panes.get(&pane) else {
            return Vec::new();
        };
        let tab_id = self.state().pane(&pane).map(|p| p.tab).unwrap_or(TabId(0));
        buf.search(query)
            .into_iter()
            .map(|(seq, line)| SearchHit {
                workspace_id: self.id.replica_id(),
                tab_id,
                pane_id: pane,
                seq,
                line,
            })
            .collect()
    }

    /// 搜索本工作区全部 pane。
    pub fn search_workspace(&self, query: &str) -> Vec<SearchHit> {
        // C8：空 query 不扫 replica（emulate 已返回空）。
        if query.trim().is_empty() {
            return Vec::new();
        }
        tracing::info!(
            target: "muxterm::search",
            query = query,
            panes = self.panes.len(),
            "search_workspace"
        );
        let mut out = Vec::new();
        for pane in self.panes.keys() {
            out.extend(self.search_pane(*pane, query));
        }
        out
    }

    /// 把三条 lane 路由进本工作区的 Index/attention 副本。
    ///
    /// Control 先落地，随后处理 Runtime signal，再按 baseline → output
    /// 消费 render data。Surface 不从这里读取 ANSI dump；它消费 FFI 的
    /// `PaneFrame` / `PaneOutput` 原始字节。
    fn feed_batch(&mut self, batch: &RuntimeBatch) {
        let closed_panes: std::collections::HashSet<PaneId> = batch
            .control
            .iter()
            .filter_map(|event| match event {
                ControlEvent::PaneClosed { pane } => Some(*pane),
                _ => None,
            })
            .collect();

        if let Some(discovery) = self.ssh_port_discovery.as_mut() {
            for event in &batch.render {
                if let RenderEvent::PaneOutput { pane, data } = event {
                    if !closed_panes.contains(pane) {
                        discovery.feed(data);
                    }
                }
            }
        }

        for event in &batch.control {
            match event {
                ControlEvent::PaneClosed { pane } => {
                    self.panes.remove(pane);
                    self.agents.remove(pane);
                    self.runtime_attention.remove(pane);
                    self.pending_index_output.remove(*pane);
                    self.indexed_panes.remove(pane);
                }
                ControlEvent::WorkspaceRenamed { name } => self.name.clone_from(name),
                _ => {}
            }
        }

        for event in &batch.signals {
            if let RuntimeSignal::PaneAgentChanged {
                pane,
                agent,
                initial,
            } = event
            {
                let signal = match agent {
                    Some(agent) => {
                        self.agents.insert(*pane, agent.as_ref().clone());
                        AttentionSignal::AuthoritativeStatus {
                            status: pane_agent_status(agent.status),
                            initial: *initial,
                        }
                    }
                    None => {
                        self.agents.remove(pane);
                        AttentionSignal::ClearAuthoritativeStatus
                    }
                };
                self.runtime_attention
                    .entry(*pane)
                    .or_default()
                    .push(signal);
            }
        }

        // 所有 render 事件都走 Index 队列：整帧/快照/历史与 live 输出共享同一
        // 64KB 预算，一次 attach 洪峰不会把共享泵（常在主线程）单次阻塞上百毫秒。
        //
        // 入队顺序与旧实现一致：先替换（快照/整帧），再历史，最后 live 输出。
        // 替换必须建立基线（`replace_snapshot` 会清空 scrollback），历史靠后
        // 才插得进去；同一批里的增量输出排在基线之后。
        let mut snapshot_requests = Vec::new();
        for event in batch.render.iter().filter(|event| {
            matches!(
                event,
                RenderEvent::PaneSnapshot { .. }
                    | RenderEvent::PaneFrame { .. }
                    | RenderEvent::PaneIndexSnapshot { .. }
            )
        }) {
            match event {
                RenderEvent::PaneSnapshot { pane, data } => self.pending_index_output.push_replace(
                    *pane,
                    ReplaceKind::Snapshot,
                    data.clone(),
                ),
                RenderEvent::PaneFrame { pane, data } => {
                    self.pending_index_output
                        .push_replace(*pane, ReplaceKind::Frame, data.clone())
                }
                RenderEvent::PaneIndexSnapshot { pane, data } => self
                    .pending_index_output
                    .push_replace(*pane, ReplaceKind::IndexSnapshot, data.clone()),
                _ => {}
            }
        }
        for event in &batch.render {
            if let RenderEvent::PaneHistory { pane, data } = event {
                self.pending_index_output.push_history(*pane, data.clone());
            }
        }
        for event in &batch.render {
            if let RenderEvent::PaneOutput { pane, data } = event {
                if !closed_panes.contains(pane) && self.pending_index_output.append(*pane, data) {
                    snapshot_requests.push(*pane);
                }
            }
        }
        self.drain_index_output();
        for pane in snapshot_requests {
            match self
                .model
                .execute(Task::RequestPaneSnapshot { target: pane })
            {
                Ok(TaskOutcome::Rejected { reason }) => {
                    // Direct PTY runtimes cannot capture an authoritative
                    // baseline. Reset only this Index parser and resume from
                    // the next complete runtime output event.
                    self.pending_index_output.reset(pane);
                    self.panes.remove(&pane);
                    tracing::warn!(
                        target: "muxterm::index",
                        pane = pane.0,
                        %reason,
                        "pane index snapshot unavailable; reset isolated parser"
                    );
                }
                Err(error) => {
                    self.pending_index_output.reset(pane);
                    self.panes.remove(&pane);
                    tracing::warn!(
                        target: "muxterm::index",
                        pane = pane.0,
                        %error,
                        "pane index snapshot request failed; reset isolated parser"
                    );
                }
                Ok(_) => {}
            }
        }
    }

    fn drain_index_output(&mut self) {
        let mut consumed = 0usize;
        let closed = HashSet::new();
        while consumed < INDEX_FEED_BUDGET_BYTES {
            let remaining = INDEX_FEED_BUDGET_BYTES - consumed;
            let Some(chunk) = self
                .pending_index_output
                .pop(remaining.min(INDEX_FEED_CHUNK_BYTES))
            else {
                break;
            };
            consumed = consumed.saturating_add(chunk.data.len());
            // 替换的第一片沿用原有替换路径（重置解析器 + 喂这一片）；
            // 后续分片按普通追加继续，避免重复重置丢掉中间状态。
            let event = match (chunk.reset, chunk.history) {
                (Some(ReplaceKind::Snapshot), _) => RenderEvent::PaneSnapshot {
                    pane: chunk.pane,
                    data: chunk.data,
                },
                (Some(ReplaceKind::Frame), _) => RenderEvent::PaneFrame {
                    pane: chunk.pane,
                    data: chunk.data,
                },
                (Some(ReplaceKind::IndexSnapshot), _) => RenderEvent::PaneIndexSnapshot {
                    pane: chunk.pane,
                    data: chunk.data,
                },
                (None, true) => RenderEvent::PaneHistory {
                    pane: chunk.pane,
                    data: chunk.data,
                },
                (None, false) => RenderEvent::PaneOutput {
                    pane: chunk.pane,
                    data: chunk.data,
                },
            };
            self.feed_render_event(&event, &closed);
            self.indexed_panes.insert(chunk.pane);
        }
    }

    /// Panes whose Index advanced since Activity last observed this Workspace.
    pub(crate) fn take_indexed_panes(&mut self) -> HashSet<PaneId> {
        std::mem::take(&mut self.indexed_panes)
    }

    fn feed_render_event(
        &mut self,
        event: &RenderEvent,
        closed_panes: &std::collections::HashSet<PaneId>,
    ) {
        let (pane, data) = match event {
            RenderEvent::PaneOutput { pane, data }
            | RenderEvent::PaneSnapshot { pane, data }
            | RenderEvent::PaneFrame { pane, data }
            | RenderEvent::PaneIndexSnapshot { pane, data }
            | RenderEvent::PaneHistory { pane, data } => (*pane, data.as_slice()),
        };
        if closed_panes.contains(&pane) {
            return;
        }
        let (cols, rows) = self
            .state()
            .pane(&pane)
            .map(|p| (p.cols, p.rows))
            .unwrap_or((80, 24));
        match event {
            RenderEvent::PaneOutput { .. } => {
                let scrollback_lines = self.scrollback_lines;
                let buf = self.panes.entry(pane).or_insert_with(|| {
                    PaneBuf::new(usize::from(cols), usize::from(rows), scrollback_lines)
                });
                buf.feed(data, cols, rows);
            }
            RenderEvent::PaneSnapshot { .. } | RenderEvent::PaneIndexSnapshot { .. } => {
                let scrollback_lines = self.scrollback_lines;
                let buf = self.panes.entry(pane).or_insert_with(|| {
                    PaneBuf::new(usize::from(cols), usize::from(rows), scrollback_lines)
                });
                // PaneIndexSnapshot 只更新 Core Index；platform 明确忽略它，
                // 不把它当成 live Surface baseline。
                buf.replace_snapshot(data, cols, rows);
            }
            RenderEvent::PaneFrame { .. } => {
                let buf = self.panes.entry(pane).or_insert_with(|| {
                    PaneBuf::new(usize::from(cols), usize::from(rows), self.scrollback_lines)
                });
                buf.replace_frame(data, cols, rows);
            }
            RenderEvent::PaneHistory { .. } => {
                let lines: Vec<String> = String::from_utf8_lossy(data)
                    .split('\n')
                    .map(str::to_string)
                    .collect();
                if lines.iter().all(|line| line.is_empty()) {
                    return;
                }
                let scrollback_lines = self.scrollback_lines;
                let buf = self.panes.entry(pane).or_insert_with(|| {
                    PaneBuf::new(usize::from(cols), usize::from(rows), scrollback_lines)
                });
                buf.prepend_history(&lines);
            }
        }
    }

    /// Compatibility helper for tests and old Core callers.
    #[cfg(test)]
    fn feed_events(&mut self, events: &[StateChange]) {
        let batch = RuntimeBatch::from_state_changes(events.iter().cloned());
        self.feed_batch(&batch);
    }
}

/// Herdr workspace id：`w` + 字母数字（`w3`、`wT`、`w12`），不是目录。
fn is_herdr_workspace_token(path: &str) -> bool {
    let mut chars = path.chars();
    matches!(chars.next(), Some('w'))
        && path.len() > 1
        && chars.all(|ch| ch.is_ascii_alphanumeric())
}

fn pane_agent_status(status: PaneAgentStatus) -> PaneStatus {
    match status {
        PaneAgentStatus::Idle => PaneStatus::Idle,
        PaneAgentStatus::Working => PaneStatus::Working,
        PaneAgentStatus::Blocked => PaneStatus::Blocked,
        PaneAgentStatus::Done => PaneStatus::Done,
        PaneAgentStatus::Unknown => PaneStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ResolvedTarget, ResolvedTargetDescriptor};
    use crate::projects::{TargetRuntime, TargetTransport};
    use crate::protocol::task::Task;
    use crate::runtime::MockRuntime;
    use crate::runtime::RuntimeCapability;
    use crate::workspace::provenance::WorkspaceProvenance;
    use crate::workspace::spec::WorkspaceSpec;
    use crate::workspace::template::{
        PaneTemplate, TabTemplate, TemplateLayout, TemplateName, WorkspaceTemplate,
    };

    #[test]
    fn new_tab_without_workdir_uses_workspace_project_path() {
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = MockRuntime::with_single_pane();
        runtime.executed_log = Some(log.clone());
        let id = WorkspaceId::new("local", None, "demo", "tmux", "");
        let mut workspace = Workspace::new(id, "demo".into(), Box::new(runtime));
        let mut spec = WorkspaceSpec::local_tmux(Some("demo".into()), None);
        spec.path = "/tmp/a".into();
        workspace.set_resolved_target(ResolvedTarget {
            spec,
            canonical: ResolvedTargetDescriptor::new(
                "demo",
                TargetRuntime::Tmux,
                TargetTransport::Local,
                "/tmp/a",
            ),
        });
        workspace
            .execute(Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        let executed = log.lock().unwrap().clone();
        assert!(
            executed.iter().any(|task| matches!(
                task,
                Task::NewTab {
                    workdir: Some(path),
                    ..
                } if path == "/tmp/a"
            )),
            "NewTab 必须带上 workspace path，实际 {executed:?}"
        );
    }

    #[test]
    fn new_tab_without_resolved_target_uses_workspace_id_path() {
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = MockRuntime::with_single_pane();
        runtime.executed_log = Some(log.clone());
        let id = WorkspaceId::new("local", None, "demo", "tmux", "/tmp/from-id");
        let mut workspace = Workspace::new(id, "demo".into(), Box::new(runtime));
        workspace
            .execute(Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        let executed = log.lock().unwrap().clone();
        assert!(
            executed.iter().any(|task| matches!(
                task,
                Task::NewTab {
                    workdir: Some(path),
                    ..
                } if path == "/tmp/from-id"
            )),
            "没有 resolved_target 时退回 WorkspaceId.path，实际 {executed:?}"
        );
    }

    #[test]
    fn existing_herdr_workspace_id_is_never_a_new_tab_directory() {
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = MockRuntime::with_single_pane();
        runtime.executed_log = Some(log.clone());
        let id = WorkspaceId::new("ssh", Some("ryzen"), "default", "herdr", "w8");
        let mut workspace = Workspace::new(id, "legion".into(), Box::new(runtime));
        let spec = WorkspaceSpec::ssh_herdr("ryzen", "default", "w8", "/tmp/herdr.sock");
        workspace.set_resolved_target(ResolvedTarget {
            spec,
            canonical: ResolvedTargetDescriptor::new(
                "legion",
                TargetRuntime::Herdr,
                TargetTransport::Ssh {
                    name: "ryzen".into(),
                },
                "w8",
            ),
        });
        workspace
            .execute(Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        let executed = log.lock().unwrap();
        assert!(executed
            .iter()
            .any(|task| matches!(task, Task::NewTab { workdir: None, .. })));
    }

    #[test]
    fn herdr_new_tab_prefers_project_path_over_workspace_identity() {
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = MockRuntime::with_single_pane();
        runtime.executed_log = Some(log.clone());
        let id = WorkspaceId::new("ssh", Some("ryzen"), "default", "herdr", "w8");
        let mut workspace = Workspace::new(id, "legion".into(), Box::new(runtime));
        workspace.set_resolved_target(ResolvedTarget {
            spec: WorkspaceSpec::ssh_herdr("ryzen", "default", "w8", "/tmp/herdr.sock"),
            canonical: ResolvedTargetDescriptor::new(
                "legion",
                TargetRuntime::Herdr,
                TargetTransport::Ssh {
                    name: "ryzen".into(),
                },
                "/projects/legion",
            ),
        });
        workspace
            .execute(Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        let executed = log.lock().unwrap();
        assert!(executed.iter().any(|task| matches!(task,
            Task::NewTab { workdir: Some(path), .. } if path == "/projects/legion"
        )));
    }

    #[test]
    fn herdr_new_tab_passes_tilde_project_path_to_runtime() {
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = MockRuntime::with_single_pane();
        runtime.executed_log = Some(log.clone());
        let id = WorkspaceId::new("ssh", Some("ryzen"), "default", "herdr", "w8");
        let mut workspace = Workspace::new(id, "legion".into(), Box::new(runtime));
        workspace.set_resolved_target(ResolvedTarget {
            spec: WorkspaceSpec::ssh_herdr("ryzen", "default", "w8", "/tmp/herdr.sock"),
            canonical: ResolvedTargetDescriptor::new(
                "legion",
                TargetRuntime::Herdr,
                TargetTransport::Ssh {
                    name: "ryzen".into(),
                },
                "~/Developer/work/legion",
            ),
        });
        workspace
            .execute(Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        let executed = log.lock().unwrap();
        assert!(executed.iter().any(|task| matches!(task,
            Task::NewTab { workdir: Some(path), .. } if path == "~/Developer/work/legion"
        )));
    }

    /// Herdr 的 workspace id 是 `w` + 字母数字（`w3`、`wT`），从来不是目录。
    ///
    /// 用户报障：从 Existing 列表打开的 herdr workspace 新建 tab 会落到奇怪
    /// 的目录。没有项目 workpath 时 canonical.path 可能就是 `wT`，旧 token
    /// 判定只认 `w<数字>`，于是把 `wT` 当目录发给 herdr。
    #[test]
    fn alphanumeric_herdr_id_is_never_a_new_tab_directory() {
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = MockRuntime::with_single_pane();
        runtime.executed_log = Some(log.clone());
        let id = WorkspaceId::new("local", None, "default", "herdr", "wT");
        let mut workspace = Workspace::new(id, "demo".into(), Box::new(runtime));
        workspace.set_resolved_target(ResolvedTarget {
            spec: WorkspaceSpec::herdr("default", "wT", "/tmp/herdr.sock"),
            canonical: ResolvedTargetDescriptor::new(
                "demo",
                TargetRuntime::Herdr,
                TargetTransport::Local,
                "wT",
            ),
        });
        workspace
            .execute(Task::NewTab {
                name: None,
                command: None,
                workdir: None,
            })
            .unwrap();
        let executed = log.lock().unwrap();
        assert!(
            executed
                .iter()
                .any(|task| matches!(task, Task::NewTab { workdir: None, .. })),
            "attach token 不能当目录，实际 {executed:?}"
        );
    }

    fn workspace(name: &str) -> Workspace {
        let id = WorkspaceId::new("local", None, name, "tmux", "");
        Workspace::new(
            id,
            name.to_string(),
            Box::new(MockRuntime::with_single_pane()),
        )
    }

    #[test]
    fn resolved_spec_provenance_is_retained_by_workspace() {
        let mut spec = WorkspaceSpec::local_shell("/tmp/project/worktree");
        spec.provenance = Some(WorkspaceProvenance::worktree("project-a", "worktree-1"));
        let canonical = ResolvedTargetDescriptor::new(
            "project-a",
            TargetRuntime::Shell,
            TargetTransport::Local,
            "/tmp/project/worktree",
        );
        let mut workspace = workspace("project-a");
        workspace.set_resolved_target(ResolvedTarget { canonical, spec });

        let provenance = workspace.provenance().expect("provenance must be retained");
        assert_eq!(
            provenance.project_id.as_ref().unwrap().as_str(),
            "project-a"
        );
        assert_eq!(
            provenance.worktree_id.as_ref().unwrap().as_str(),
            "worktree-1"
        );
    }

    /// mock Runtime 推一段 Render lane 的 PaneOutput 后，
    /// Workspace 应把字节喂进本工作区 pane 文本。
    #[test]
    fn pane_text_contains_token_after_output_event() {
        let mut w = workspace("demo");
        w.execute(Task::WriteRaw {
            target: PaneId(1),
            data: b"hello MUXTERM_TOKEN\r\n".to_vec(),
        })
        .unwrap();
        let events = w.take_events();
        assert!(events.iter().any(|e| matches!(
            e,
            StateChange::PaneOutput {
                pane: PaneId(1),
                ..
            }
        )));
        assert!(w.pane_text(PaneId(1)).contains("MUXTERM_TOKEN"));
    }

    #[test]
    fn index_output_scheduler_gives_quiet_pane_a_turn_during_agent_flood() {
        let mut w = workspace("fair-index");
        let chatty = vec![b'x'; 256 * 1024];
        let quiet = b"QUIET_PANE_READY\r\n".to_vec();
        let mut batch = RuntimeBatch::default();
        batch.render.push(RenderEvent::PaneOutput {
            pane: PaneId(1),
            data: chatty.clone(),
        });
        batch.render.push(RenderEvent::PaneOutput {
            pane: PaneId(2),
            data: quiet.clone(),
        });

        w.feed_batch(&batch);

        assert_eq!(w.pane_raw_bytes(PaneId(2)), quiet);
        assert!(
            w.pane_raw_bytes(PaneId(1)).len() < chatty.len(),
            "chatty pane should remain chunked instead of monopolizing one refresh"
        );
        assert_eq!(
            w.take_indexed_panes(),
            HashSet::from([PaneId(1), PaneId(2)])
        );
    }

    /// attach 洪峰：17 个 pane 各一份 98KB 快照必须分多拍消化，
    /// 不能在单次 refresh 里同步解析完（那会阻塞共享泵）。
    #[test]
    fn index_snapshot_burst_is_spread_over_several_refreshes() {
        let mut w = workspace("burst");
        let snapshot: Vec<u8> = (0..2000)
            .flat_map(|row| {
                format!("hist-{row:05}-abcdefghijklmnopqrstuvwxyz0123456789\r\n").into_bytes()
            })
            .collect();
        let mut batch = RuntimeBatch::default();
        for pane in 1..=17u32 {
            batch.render.push(RenderEvent::PaneIndexSnapshot {
                pane: PaneId(pane),
                data: snapshot.clone(),
            });
        }

        w.feed_batch(&batch);
        let first_refresh = w.pane_raw_bytes(PaneId(17));
        assert!(
            first_refresh.len() < snapshot.len(),
            "最后排队的 pane 不应在同一拍就完成: {}",
            first_refresh.len()
        );

        // 后续 refresh（没有新事件）也要能继续消化积压。
        for _ in 0..64 {
            w.feed_batch(&RuntimeBatch::default());
        }
        for pane in 1..=17u32 {
            assert_eq!(
                w.pane_raw_bytes(PaneId(pane)),
                snapshot,
                "pane {pane} 必须在后续 refresh 里补齐"
            );
        }
    }

    /// 替换的第一片负责重置解析器；后续分片只能追加，不能反复重置。
    #[test]
    fn chunked_snapshot_resets_once_then_appends() {
        let mut w = workspace("chunked-reset");
        w.feed_events(&[StateChange::PaneOutput {
            pane: PaneId(1),
            data: b"STALE_LINE\r\n".to_vec(),
        }]);

        let mut snapshot = vec![b'A'; 40 * 1024];
        snapshot.extend_from_slice(b"\r\nTAIL_TOKEN\r\n");
        w.feed_events(&[StateChange::PaneIndexSnapshot {
            pane: PaneId(1),
            data: snapshot.clone(),
        }]);
        for _ in 0..8 {
            w.feed_batch(&RuntimeBatch::default());
        }

        let text = w.pane_text(PaneId(1));
        assert!(!text.contains("STALE_LINE"), "快照必须清掉旧内容: {text}");
        assert!(text.contains("TAIL_TOKEN"), "分片后续必须接上: {text}");
        assert_eq!(
            w.pane_raw_bytes(PaneId(1)).len(),
            snapshot.len(),
            "分片合并后字节数必须等于快照"
        );
    }

    /// 历史行在快照之后插入（replace_snapshot 会清空 scrollback）。
    #[test]
    fn chunked_history_survives_a_snapshot_replace() {
        let mut w = workspace("chunked-history");
        let mut snapshot = vec![b'B'; 40 * 1024];
        snapshot.extend_from_slice(b"\r\nVISIBLE_TAIL\r\n");
        w.feed_events(&[
            StateChange::PaneHistory {
                pane: PaneId(1),
                data: b"HIST_OFFSCREEN\npud-01".to_vec(),
            },
            StateChange::PaneIndexSnapshot {
                pane: PaneId(1),
                data: snapshot,
            },
        ]);
        for _ in 0..8 {
            w.feed_batch(&RuntimeBatch::default());
        }

        let text = w.pane_text(PaneId(1));
        assert!(
            text.contains("HIST_OFFSCREEN"),
            "历史不能被快照清掉: {text}"
        );
        assert!(text.contains("VISIBLE_TAIL"), "快照内容必须存在: {text}");
    }

    #[test]
    fn overflowing_one_index_backlog_suspends_only_that_pane() {
        let mut backlog = PaneIndexBacklog::default();
        assert!(backlog.append(PaneId(1), &vec![0; INDEX_PANE_BACKLOG_LIMIT + 1]));
        assert!(!backlog.append(PaneId(2), b"ok"));

        let chunk = backlog.pop(16).expect("quiet pane must remain queued");
        assert_eq!(chunk.pane, PaneId(2));
        assert_eq!(chunk.data, b"ok");
        assert!(!chunk.history);
        assert!(backlog.suspended.contains(&PaneId(1)));

        backlog.reset(PaneId(1));
        assert!(!backlog.append(PaneId(1), b"snapshot-tail"));
        assert_eq!(backlog.pop(32).unwrap().pane, PaneId(1));
    }

    #[test]
    fn overflowing_index_backlog_requests_snapshot_for_only_that_pane() {
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = MockRuntime::with_single_pane();
        runtime.executed_log = Some(log.clone());
        let id = WorkspaceId::new("local", None, "overflow", "tmux", "");
        let mut workspace = Workspace::new(id, "overflow".into(), Box::new(runtime));
        workspace.feed_batch(&RuntimeBatch {
            render: vec![RenderEvent::PaneOutput {
                pane: PaneId(1),
                data: vec![b'x'; INDEX_PANE_BACKLOG_LIMIT + 1],
            }],
            ..RuntimeBatch::default()
        });

        let executed = log.lock().unwrap();
        assert_eq!(
            executed
                .iter()
                .filter(|task| matches!(task, Task::RequestPaneSnapshot { .. }))
                .count(),
            1
        );
        assert!(matches!(
            executed.last(),
            Some(Task::RequestPaneSnapshot { target: PaneId(1) })
        ));
    }

    #[test]
    fn pane_history_event_is_searchable_without_replacing_visible() {
        let mut w = workspace("demo");
        w.feed_events(&[StateChange::PaneSnapshot {
            pane: PaneId(1),
            data: b"HIST_TAIL\r\n".to_vec(),
        }]);
        w.feed_events(&[StateChange::PaneHistory {
            pane: PaneId(1),
            data: b"HIST_OFFSCREEN\npad-01".to_vec(),
        }]);
        let text = w.pane_text(PaneId(1));
        assert!(text.contains("HIST_OFFSCREEN"), "{text}");
        assert!(text.contains("HIST_TAIL"), "{text}");
    }

    #[test]
    fn initial_history_before_snapshot_remains_searchable() {
        let mut w = workspace("ordered-history");
        w.feed_events(&[
            StateChange::PaneHistory {
                pane: PaneId(1),
                data: b"HIST_OFFSCREEN\npad-01".to_vec(),
            },
            StateChange::PaneSnapshot {
                pane: PaneId(1),
                data: b"HIST_TAIL\r\n".to_vec(),
            },
        ]);
        let text = w.pane_text(PaneId(1));
        assert!(text.contains("HIST_OFFSCREEN"), "{text}");
        assert!(text.contains("HIST_TAIL"), "{text}");
    }

    #[test]
    fn rename_workspace_updates_pool_visible_name() {
        let mut workspace = workspace("demo");
        workspace
            .execute(Task::RenameWorkspace {
                name: "renamed".into(),
            })
            .unwrap();
        let events = workspace.take_events();
        assert!(events.iter().any(|event| matches!(
            event,
            StateChange::WorkspaceRenamed { name } if name == "renamed"
        )));
        assert_eq!(workspace.name(), "renamed");
    }

    /// Runtime 的完整 pane frame 必须替换 Index 状态；后续普通输出才追加。
    /// Surface 仍由前端直接 feed frame 原始 ANSI，不从 PaneBuf dump 回去。
    #[test]
    fn full_pane_frame_replaces_workspace_index_before_incremental_output() {
        let mut w = workspace("full-frame");
        let first = b"\x1b[2J\x1b[HWORKSPACE_FULL_ONE".to_vec();
        w.feed_events(&[StateChange::PaneFrame {
            pane: PaneId(1),
            data: first.clone(),
        }]);
        assert_eq!(w.pane_raw_bytes(PaneId(1)), first);
        assert!(w.pane_text(PaneId(1)).contains("WORKSPACE_FULL_ONE"));

        let second = b"\x1b[2J\x1b[HWORKSPACE_FULL_TWO".to_vec();
        w.feed_events(&[StateChange::PaneFrame {
            pane: PaneId(1),
            data: second.clone(),
        }]);
        assert_eq!(
            w.pane_raw_bytes(PaneId(1)),
            second,
            "第二个 full frame 必须替换 raw ring，禁止追加 FULL_ONE+FULL_TWO"
        );
        assert!(!w.pane_text(PaneId(1)).contains("WORKSPACE_FULL_ONE"));
        assert!(w.pane_text(PaneId(1)).contains("WORKSPACE_FULL_TWO"));

        w.feed_events(&[StateChange::PaneOutput {
            pane: PaneId(1),
            data: b"_DIFF".to_vec(),
        }]);
        let raw = w.pane_raw_bytes(PaneId(1));
        assert!(raw.ends_with(b"WORKSPACE_FULL_TWO_DIFF"));
    }

    #[test]
    fn lane_batch_applies_frame_before_interleaved_output() {
        let mut w = workspace("lane-order");
        let batch = RuntimeBatch {
            render: vec![
                RenderEvent::PaneOutput {
                    pane: PaneId(1),
                    data: b"_OUTPUT".to_vec(),
                },
                RenderEvent::PaneFrame {
                    pane: PaneId(1),
                    data: b"\x1b[2J\x1b[HBASELINE".to_vec(),
                },
            ],
            ..RuntimeBatch::default()
        };

        w.feed_batch(&batch);

        assert_eq!(
            w.pane_raw_bytes(PaneId(1)),
            b"\x1b[2J\x1b[HBASELINE_OUTPUT",
            "frame must establish the baseline before incremental output"
        );
    }

    /// W3：PaneIndexSnapshot 替换 Index（可搜索），不等价于 PaneFrame。
    #[test]
    fn pane_index_snapshot_replaces_index_and_is_searchable() {
        let mut w = workspace("index-snapshot");
        let first = b"\x1b[2J\x1b[HINDEX_ONE_TOKEN\r\n".to_vec();
        w.feed_events(&[StateChange::PaneIndexSnapshot {
            pane: PaneId(1),
            data: first.clone(),
        }]);
        assert_eq!(w.pane_raw_bytes(PaneId(1)), first);
        assert!(
            !w.search_pane(PaneId(1), "INDEX_ONE_TOKEN").is_empty(),
            "Index 快照必须可搜索"
        );

        // 第二个 Index snapshot 替换（不拼接）。
        let second = b"\x1b[2J\x1b[HINDEX_TWO_TOKEN\r\n".to_vec();
        w.feed_events(&[StateChange::PaneIndexSnapshot {
            pane: PaneId(1),
            data: second.clone(),
        }]);
        assert_eq!(
            w.pane_raw_bytes(PaneId(1)),
            second,
            "第二个 Index snapshot 必须替换，禁止拼接"
        );
        assert!(
            w.search_pane(PaneId(1), "INDEX_ONE_TOKEN").is_empty(),
            "替换后旧 token 必须从 Index 消失"
        );
        assert!(
            !w.search_pane(PaneId(1), "INDEX_TWO_TOKEN").is_empty(),
            "新 snapshot 的 token 必须可搜索"
        );

        // 后续 PaneOutput 增量追加到新 snapshot 之后。
        w.feed_events(&[StateChange::PaneOutput {
            pane: PaneId(1),
            data: b"_DIFF".to_vec(),
        }]);
        let raw = w.pane_raw_bytes(PaneId(1));
        assert!(raw.ends_with(b"INDEX_TWO_TOKEN\r\n_DIFF"));
    }

    #[test]
    fn pane_index_snapshot_preserves_pending_attention_signals() {
        let mut w = workspace("index-attention");
        w.feed_events(&[
            StateChange::PaneOutput {
                pane: PaneId(1),
                data: vec![0x07],
            },
            StateChange::PaneIndexSnapshot {
                pane: PaneId(1),
                data: b"INDEX_SNAPSHOT".to_vec(),
            },
        ]);

        assert_eq!(
            w.take_attention_signals(PaneId(1)),
            vec![AttentionSignal::AttentionRequest {
                source: crate::activity::attention::signal::AttentionSource::Bel,
            }]
        );
    }

    /// W6：search_pane 命中带 tab_id；同 pane 不同 tab 不串。
    #[test]
    fn search_pane_returns_hits_with_tab_id() {
        let mut w = workspace("demo");
        w.feed_pane_bytes(PaneId(1), b"alpha TOKEN_BODY one\r\n", 80, 24);
        w.feed_pane_bytes(PaneId(2), b"beta TOKEN_BODY two\r\n", 80, 24);

        let hits = w.search_pane(PaneId(1), "TOKEN_BODY");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].pane_id, PaneId(1));
        assert_eq!(hits[0].tab_id, TabId(1), "pane 1 属于 tab 1");
        assert!(hits[0].line.contains("TOKEN_BODY"));
        assert!(hits[0].workspace_id.contains("demo"));
    }

    /// W6：search_workspace 覆盖本工作区全部 pane。
    #[test]
    fn search_workspace_finds_all_panes() {
        let mut w = workspace("demo");
        w.feed_pane_bytes(PaneId(1), b"alpha TOKEN_BODY one\r\n", 80, 24);
        w.feed_pane_bytes(PaneId(2), b"beta\r\n", 80, 24);
        w.feed_pane_bytes(PaneId(3), b"gamma TOKEN_BODY two\r\n", 80, 24);

        let hits = w.search_workspace("TOKEN_BODY");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().any(|h| h.pane_id == PaneId(1)));
        assert!(hits.iter().any(|h| h.pane_id == PaneId(3)));
        assert!(w.search_workspace("missing").is_empty());
    }

    /// W6：byte ring 超过 cap 丢最旧，搜索仍能命中最近 token。
    #[test]
    fn byte_ring_drops_oldest_but_search_finds_recent() {
        let mut w = workspace("demo");
        // 灌入远超 MAX_PANE_OUTPUT_BYTES 的旧行（带换行，ring 对齐到行边界），
        // 再写最近 token。
        let line = b"old-data-line\r\n";
        let mut old = Vec::new();
        while old.len() < crate::buffer_cap::MAX_PANE_OUTPUT_BYTES + 1024 {
            old.extend_from_slice(line);
        }
        w.feed_pane_bytes(PaneId(1), &old, 80, 24);
        w.feed_pane_bytes(PaneId(1), b"RECENT_TOKEN\r\n", 80, 24);

        let raw = w.pane_raw_bytes(PaneId(1));
        assert!(
            raw.len() <= crate::buffer_cap::MAX_PANE_OUTPUT_BYTES,
            "byte ring 应有界: {}",
            raw.len()
        );
        assert!(
            String::from_utf8_lossy(&raw).contains("RECENT_TOKEN"),
            "最近 token 应保留在 ring 里"
        );
        let hits = w.search_pane(PaneId(1), "RECENT_TOKEN");
        assert!(
            !hits.is_empty(),
            "搜索仍应命中最近 token（scrollback 有界但保留尾部）"
        );
    }

    /// W6：viewport 可设置/读取（跳转后恢复）。
    #[test]
    fn pane_viewport_roundtrip() {
        let mut w = workspace("demo");
        w.feed_pane_bytes(PaneId(1), b"line\r\n", 80, 24);
        for i in 0..40 {
            w.feed_pane_bytes(PaneId(1), format!("pad-{i:02}\r\n").as_bytes(), 80, 24);
        }
        assert_eq!(w.pane_viewport(PaneId(1)), 0);
        w.set_pane_viewport(PaneId(1), 12);
        assert_eq!(w.pane_viewport(PaneId(1)), 12);
    }

    #[test]
    fn pane_viewport_is_clamped_to_available_history() {
        let mut w = workspace("demo");
        w.feed_pane_bytes(PaneId(1), b"line\r\n", 80, 24);
        w.set_pane_viewport(PaneId(1), u32::MAX);
        assert_eq!(
            w.pane_viewport(PaneId(1)),
            w.pane_history_max_offset(PaneId(1), 24),
            "viewport 不能超过 core 实际历史范围"
        );
    }

    #[test]
    fn configured_scrollback_capacity_reaches_beyond_default() {
        let id = WorkspaceId::new("local", None, "large-history", "tmux", "");
        let mut w = Workspace::new_with_scrollback(
            id,
            "large-history".into(),
            Box::new(MockRuntime::with_single_pane()),
            DEFAULT_SCROLLBACK_LINES + 200,
        );
        let mut lines = Vec::new();
        for i in 0..(DEFAULT_SCROLLBACK_LINES + 100) {
            lines.extend_from_slice(format!("line-{i}\r\n").as_bytes());
        }
        w.feed_pane_bytes(PaneId(1), &lines, 80, 2);
        assert_eq!(
            w.pane_scrollback_capacity(PaneId(1)),
            DEFAULT_SCROLLBACK_LINES + 200
        );
        assert!(
            w.pane_history_max_offset(PaneId(1), 2) > DEFAULT_SCROLLBACK_LINES as u32,
            "配置大于默认值时 core 必须保留超过 10000 行历史"
        );
    }

    /// 滚出可见区之后，history_max_offset + scroll_ansi 必须仍能读到离屏 token。
    #[test]
    fn pane_history_max_offset_exposes_offscreen_token() {
        let mut w = workspace("demo");
        w.feed_pane_bytes(PaneId(1), b"HIST_TOKEN\r\n", 80, 24);
        for i in 0..40 {
            w.feed_pane_bytes(PaneId(1), format!("pad-{i:02}\r\n").as_bytes(), 80, 24);
        }
        w.feed_pane_bytes(PaneId(1), b"HIST_TAIL\r\n", 80, 24);
        let max = w.pane_history_max_offset(PaneId(1), 24);
        assert!(max > 0, "必须能滚离底部, max={max}");
        let top_bytes = w.pane_scroll_ansi(PaneId(1), max, 24);
        let top = String::from_utf8_lossy(&top_bytes);
        assert!(
            top.contains("HIST_TOKEN"),
            "滚到顶必须看见离屏 token。got={top}"
        );
    }

    /// 滚出可见区的搜索命中必须给出 >0 的 viewport 偏移，便于 GUI 喂历史帧。
    #[test]
    fn search_hit_seq_maps_to_nonzero_viewport_offset() {
        let mut w = workspace("demo");
        w.feed_pane_bytes(PaneId(1), b"HIST_TOKEN\r\n", 80, 24);
        for i in 0..40 {
            w.feed_pane_bytes(PaneId(1), format!("pad-{i:02}\r\n").as_bytes(), 80, 24);
        }
        let hits = w.search_pane(PaneId(1), "HIST_TOKEN");
        assert_eq!(hits.len(), 1);
        let offset = w.pane_viewport_offset_for_seq(PaneId(1), hits[0].seq);
        assert!(
            offset > 0,
            "滚出可见区的命中必须给出 >0 的 viewport 偏移, got {offset}"
        );
        let live = w.search_pane(PaneId(1), "pad-39");
        assert!(!live.is_empty());
        assert_eq!(
            w.pane_viewport_offset_for_seq(PaneId(1), live[0].seq),
            0,
            "仍在可见屏的命中偏移应为 0"
        );
        assert_eq!(
            w.pane_viewport_offset_for_seq_checked(PaneId(1), u64::MAX),
            None,
            "不存在的 seq 不能伪装成可见屏 offset=0"
        );
    }

    /// 两个 Workspace、同一 PaneId 数字 → 文本互不污染。
    #[test]
    fn same_pane_id_isolated_between_workspaces() {
        let mut a = workspace("alpha");
        let mut b = workspace("beta");
        a.execute(Task::WriteRaw {
            target: PaneId(1),
            data: b"alpha-only\r\n".to_vec(),
        })
        .unwrap();
        b.execute(Task::WriteRaw {
            target: PaneId(1),
            data: b"beta-only\r\n".to_vec(),
        })
        .unwrap();
        a.take_events();
        b.take_events();

        let a_text = a.pane_text(PaneId(1));
        let b_text = b.pane_text(PaneId(1));
        assert!(a_text.contains("alpha-only"));
        assert!(!a_text.contains("beta-only"));
        assert!(b_text.contains("beta-only"));
        assert!(!b_text.contains("alpha-only"));
    }

    #[test]
    fn workspace_applies_create_template_after_topology_events() {
        let id = WorkspaceId::new("local", None, "templated", "tmux", "");
        let mut runtime = MockRuntime::with_single_pane();
        runtime.capabilities = &[RuntimeCapability::SplitPane];
        let mut workspace = Workspace::new(id, "templated".into(), Box::new(runtime));
        let template = WorkspaceTemplate {
            name: TemplateName::try_from("split").unwrap(),
            tabs: vec![TabTemplate {
                name: None,
                active: true,
                layout: TemplateLayout::Split {
                    dir: crate::protocol::layout::SplitDir::Horizontal,
                    first: Box::new(TemplateLayout::Pane(PaneTemplate {
                        command: None,
                        cwd: None,
                        env: Default::default(),
                        focus: false,
                    })),
                    second: Box::new(TemplateLayout::Pane(PaneTemplate {
                        command: None,
                        cwd: None,
                        env: Default::default(),
                        focus: true,
                    })),
                },
            }],
        };

        workspace.start_template(template).unwrap();
        assert!(workspace.template_application_pending());
        let events = workspace.take_events();
        assert!(events.iter().any(|event| matches!(
            event,
            StateChange::PaneAdded {
                pane: PaneId(2),
                tab: TabId(1)
            }
        )));
        let report = workspace
            .template_apply_report()
            .expect("template should settle after PaneAdded");
        assert!(report.completed);
        assert!(report.failed.is_none());
        assert_eq!(report.applied_tabs, 1);
        assert_eq!(report.applied_panes, 2);
        assert!(report.skipped.is_empty());
    }
}
