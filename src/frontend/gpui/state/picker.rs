//! Quick Panel 的 UI→CommandQueue 接线；导航/查询/持久化规则保持可测。
use super::*;

use crate::frontend::gpui::chrome::panel_view::{
    ActionMenu, AggregateKind, PanelRow, PickerAction, RowAction,
};
use crate::frontend::gpui::model::directory::{
    DirectoryListingResponse, DirectorySuggestionController,
};
use crate::frontend::gpui::model::panel::PanelTab;
use crate::frontend::gpui::model::target::{TargetRuntime, TargetTransport};
use crate::frontend::gpui::model::workspace_picker::{
    same_target, CreateDraft, NamespaceOption, PickerStage, ProjectList,
};
use crate::frontend::utils::corebridge::{
    ClientCandidateRef, ClientError, ClientExistingCandidateRef, ClientOpenIntent,
    ClientOpenRequest, ClientOpenedWorkspace, ClientTarget, CoreBridge,
};
use futures::StreamExt;

/// 发起一次打开时留下的原始请求。
///
/// Core 返回 `namespace_choice_required` 时必须用同一份身份（Project /
/// worktree / target）重试，只是在上面补一个用户选中的 namespace；不能
/// 按显示文案重建请求，也不能默认选 `default`。
#[derive(Debug, Clone)]
pub(super) enum PendingOpen {
    Candidate(ClientOpenRequest),
    Target {
        target: ClientTarget,
        intent: ClientOpenIntent,
    },
}

impl PendingOpen {
    /// 在保留原始身份的前提下补上用户选中的 namespace，并生成重试命令。
    fn with_namespace(mut self, choice: NamespaceOption) -> (Self, ClientCommand) {
        match &mut self {
            PendingOpen::Candidate(request) => {
                request.namespace = Some(choice.name);
                let command = ClientCommand::OpenCandidate {
                    request: request.clone(),
                };
                (self, command)
            }
            PendingOpen::Target { target, intent } => {
                target.session = Some(choice.name);
                if choice.socket.is_some() {
                    target.socket = choice.socket;
                }
                let command = ClientCommand::OpenTarget {
                    target: target.clone(),
                    intent: *intent,
                };
                (self, command)
            }
        }
    }
}

/// 一次 `poll_open` 的失败：可读原因 + 可选的 namespace 候选。
#[derive(Debug)]
pub(super) struct OpenFailure {
    pub message: String,
    pub namespaces: Vec<NamespaceOption>,
}

impl GpuiApp {
    pub(super) fn projected_panel_rows(&self) -> Vec<PanelRow> {
        let mut workspaces = self.sidebar_items();
        let mut number = 0;
        for workspace in &mut workspaces {
            if workspace.runtime != "shell" && !workspace.is_aggregate() {
                number += 1;
                workspace.shortcut = (number <= 9).then_some(number);
            }
        }
        let mut rows = self.panel.rows(
            &workspaces,
            self.attention.as_ref(),
            self.search_snapshot.as_ref(),
            &self.inventory,
        );
        if self.panel.picker.stage == PickerStage::Root {
            rows.retain(|row| match row {
                PanelRow::Target { config } | PanelRow::Existing { config, .. } => {
                    !self.is_workspace_open(config)
                }
                _ => true,
            });
            // 命中全是已打开的 session 时，机器标题别孤零零留在列表里。
            rows = crate::frontend::gpui::chrome::panel_view::drop_empty_headings(rows);
        }
        rows
    }

    /// 这个目标是不是已经打开着（面板里不能再列一遍）。
    ///
    /// 按可信度依次判定：
    /// 1. Project provenance（`spec.provenance.project_id`）——打开 Project /
    ///    worktree 时 Core 自己写的来源，最权威；
    /// 2. canonical target 完全一致（含 SSH 主机、session、socket、Herdr id）；
    /// 3. workspace id 一致（`canonical.workspace_id` 或产品 id）；
    /// 4. canonical 缺失时只在 runtime 一致时用同名兜底；不同 runtime 绝不合并。
    ///    canonical 存在时必须先核对 transport 与 socket，不能跨主机吞掉候选。
    pub(super) fn is_workspace_open(&self, config: &TargetConfig) -> bool {
        let ids = self
            .store
            .workspace_ids()
            .map(str::to_string)
            .collect::<Vec<_>>();
        if config
            .workspace_id
            .as_deref()
            .is_some_and(|id| ids.iter().any(|open| open == id))
        {
            return true;
        }
        for id in &ids {
            if config.persisted_id.is_some() && self.open_provenance(id) == config.persisted_id {
                return true;
            }
            if let Some(open) = self.workspace_target(id) {
                if open.runtime != config.runtime || open.transport != config.transport {
                    continue;
                }
                if matches!((&open.socket, &config.socket), (Some(a), Some(b)) if a != b) {
                    continue;
                }
                if same_target(&open, config) {
                    return true;
                }
                if let (Some(open_id), Some(target_id)) =
                    (open.workspace_id.as_deref(), config.workspace_id.as_deref())
                {
                    if open_id == target_id {
                        return true;
                    }
                    // 两个都带 workspace_id 但不等 = 不同 workspace，同名也不算已打开。
                    continue;
                }
                let same_runtime = open.runtime == config.runtime;
                let same_session = match (open.session.as_deref(), config.session.as_deref()) {
                    (Some(open), Some(target)) => open == target,
                    _ => false,
                };
                // 名字只能是 provisional 身份的兵：两边都有 runtime 自己的
                // workspace_id 时，同名的另一个 workspace 就是另一个目标。
                // Herdr 用户可以同时养两个叫 yaklang 的 worktree，把第二个当成
                // 已打开会让面板里只剩一个（用户报障）。
                let unidentified = open.workspace_id.is_none()
                    && config.workspace_id.is_none()
                    && config.worktree_path.is_none();
                if unidentified && same_runtime && same_session && open.name == config.name {
                    return true;
                }
                continue;
            }
            // shell 的默认名也可能叫 muxterm，但它不是同名 tmux session。
            // 只有「没有 runtime 身份」的目标才能靠名字认：带 workspace_id 的
            // Herdr 目标名字不唯一，同名的另一个 worktree 不是这一条。
            if config.workspace_id.is_none()
                && config.worktree_path.is_none()
                && self
                    .workspace_runtime(id)
                    .eq_ignore_ascii_case(config.runtime.label())
                && self.workspace_name(id).eq_ignore_ascii_case(&config.name)
            {
                return true;
            }
        }
        false
    }

    pub(super) fn reset_panel_selection(&mut self) {
        let rows = self.panel_rows();
        let query_empty = self.panel.model.query().trim().is_empty();
        let preferred = rows
            .iter()
            .position(|row| match (&self.panel.picker.stage, row) {
                (PickerStage::Root, PanelRow::Workspace { active, .. }) => query_empty && *active,
                (PickerStage::Hosts, PanelRow::Action(PickerAction::Host(_))) => true,
                (PickerStage::Sessions(_), PanelRow::Existing { .. }) => !query_empty,
                (PickerStage::Sessions(_), PanelRow::Action(PickerAction::OpenNewPath)) => {
                    query_empty
                }
                (PickerStage::Path(_), PanelRow::Action(PickerAction::OpenThisDirectory)) => true,
                (PickerStage::Confirm(_), PanelRow::Action(PickerAction::Create)) => true,
                (PickerStage::Namespace { .. }, PanelRow::Namespace { .. }) => true,
                _ => false,
            })
            .unwrap_or(0);
        // 分组标题 / 状态说明不是动作行：默认落点不能被它们占住。
        self.panel.selected = next_selectable(&rows, preferred);
        // 打开面板时滚动位置必须是确定的 0。只用 `scroll_to_top_of_item(0)` 不够：
        // 它在 prepaint 里拿上一帧的 `child_bounds` 反推偏移，面板尺寸一变（搜索框/
        // 头部高度调整）就会算出整行高度的偏移，第一行（Shells）被顶出可视区。
        // 先把偏移置零，再保留 active_item 让后续帧对齐。
        self.panel_scroll
            .set_offset(gpui::point(gpui::px(0.), gpui::px(0.)));
        self.panel_scroll.scroll_to_top_of_item(0);
    }

    pub fn select_panel_row(&mut self, index: usize, cx: &mut Context<Self>) {
        self.panel.selected = index.min(self.panel_rows().len().saturating_sub(1));
        self.activate_panel_row(cx);
    }
    pub fn panel_stage(&self) -> &PickerStage {
        &self.panel.picker.stage
    }
    pub fn panel_scroll_handle(&self) -> &gpui::ScrollHandle {
        &self.panel_scroll
    }
    pub fn panel_placeholder(&self) -> &'static str {
        if self.panel.actions.is_some() {
            return "Type an action or command…";
        }
        // Root 阶段的占位文字跟着 tab 走：三个 tab 的输入框含义不同，
        // 一律写 "Quick Connect" 会让人以为在找机器。
        match self.panel.picker.stage {
            PickerStage::Root => match self.panel.model.tab {
                crate::frontend::gpui::model::panel::PanelTab::Workspaces => "Quick Connect",
                crate::frontend::gpui::model::panel::PanelTab::Attention => "Filter attention",
                crate::frontend::gpui::model::panel::PanelTab::Search => "Search terminal history",
            },
            PickerStage::Hosts => "Filter machines",
            PickerStage::Sessions(_) => "Filter tmux and herdr",
            PickerStage::Path(_) => "Filter path",
            PickerStage::Confirm(_) => "Workspace name",
            PickerStage::Namespace { .. } => "Choose Herdr namespace",
        }
    }

    pub(super) fn edit_panel_query(&mut self, text: Option<&str>, cx: &mut Context<Self>) {
        if let Some(menu) = self.panel.actions.as_mut() {
            if let Some(text) = text {
                menu.query.push_str(text);
            } else {
                menu.query.pop();
            }
            menu.selected = 0;
        } else {
            if let Some(text) = text {
                self.panel.model.input.insert(text);
            } else {
                self.panel.model.input.backspace();
            }
            if let PickerStage::Confirm(draft) = &mut self.panel.picker.stage {
                draft.name = self.panel.model.query();
            } else if matches!(self.panel.picker.stage, PickerStage::Path(_)) {
                self.panel
                    .picker
                    .path
                    .update_input(&self.panel.model.query());
                self.refresh_picker_directories(cx);
            }
            // Search tab 的查询要打到 Core 索引上；改动一格就重跑，结果立刻可见。
            if self.panel.model.tab == crate::frontend::gpui::model::panel::PanelTab::Search {
                self.refresh_search();
            }
            self.reset_panel_selection();
        }
        cx.notify();
    }

    pub fn toggle_panel_actions(&mut self, cx: &mut Context<Self>) {
        if self.panel.actions.take().is_none() {
            if let Some(target) = self.panel_rows().get(self.panel.selected).cloned() {
                self.panel.actions = Some(ActionMenu {
                    target,
                    query: String::new(),
                    selected: 0,
                });
            }
        }
        cx.notify();
    }
    pub fn panel_actions(&self) -> Option<&ActionMenu> {
        self.panel.actions.as_ref()
    }
    pub fn select_panel_action(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.panel.actions {
            menu.selected = index;
        }
        self.run_panel_action(cx);
    }
    pub(super) fn run_panel_action(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = self.panel.actions.as_ref() else {
            return;
        };
        let Some(action) = menu.rows().get(menu.selected).copied() else {
            return;
        };
        let target = menu.target.clone();
        self.panel.actions = None;
        match action {
            RowAction::Open | RowAction::Attach | RowAction::Jump => {
                self.activate_workspace_row(target, cx)
            }
            RowAction::Connect => {
                // Connect 就是"打开这个已存 target"；不新建、不改配置。
                self.activate_workspace_row(target, cx)
            }
            RowAction::Close => {
                if let PanelRow::Workspace { workspace_id, .. } = target {
                    self.close_workspace(workspace_id, cx);
                }
            }
            RowAction::Save => {
                if let PanelRow::Existing { config, .. } = target {
                    self.persist_panel_project(&config, false, cx);
                }
            }
            RowAction::Delete => {
                if let Some(config) = project_config(&target) {
                    self.persist_panel_project(&config, true, cx);
                }
            }
            RowAction::Edit => {
                if let Some(config) = project_config(&target) {
                    self.open_target_editor(Some(&config), cx);
                }
            }
            RowAction::Hide => {
                if let PanelRow::Attention {
                    workspace_id,
                    pane_id,
                    ..
                } = target
                {
                    self.hidden_commands.insert(
                        crate::frontend::gpui::chrome::sidebar_view::CommandKey {
                            workspace_id,
                            pane_id,
                        },
                    );
                }
            }
        }
        cx.notify();
    }
    pub fn save_panel_existing(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(PanelRow::Existing { config, .. }) = self.panel_rows().get(index).cloned() {
            self.persist_panel_project(&config, false, cx);
        }
    }
    /// 刚由 Core 新建的 Herdr workspace：把它的真实身份写回保存的 Project。
    ///
    /// Project 里旧 `workspace_id` 失效时，`CreateIfMissing` 会新建一个
    /// workspace。如果新 id 不写回，下次启动打开同一个 Project 又会再建一个，
    /// Herdr 里就会攒出多个同名 workspace（用户报障）。
    pub(super) fn adopt_opened_project_identities(&mut self) -> bool {
        // 正在等 Core 确认 Project 写入 / 设置页开着（草稿里是旧值）时不动配置，
        // 否则两边会互相覆盖。
        if self.projects_pending || self.settings_open {
            return false;
        }
        let mut projects = self.panel.picker.projects.clone();
        let mut changed = false;
        for (_, view) in self.store.workspaces() {
            let Some(workspace) = view.workspace.as_ref() else {
                continue;
            };
            let Some(resolved) = workspace.resolved_target.as_ref() else {
                continue;
            };
            // 只认 Core 这次新建出来的 workspace（`spec.create`）：attach 已有的
            // 不能反向改用户的配置。
            if resolved["spec"]["create"] != serde_json::Value::Bool(true) {
                continue;
            }
            let Some(project_id) = resolved["spec"]["provenance"]["project_id"].as_str() else {
                continue;
            };
            if projects.adopt_runtime_identity(project_id, &resolved["canonical"]) {
                changed = true;
            }
        }
        if changed {
            self.commands.push(ClientCommand::ConfigApply {
                path: "projects".into(),
                value: projects.value(),
            });
            self.panel.picker.projects = projects;
            self.projects_pending = true;
        }
        changed
    }

    /// 无头测试：不经过事件泵，直接跑一次身份回收。
    #[doc(hidden)]
    pub fn adopt_opened_project_identities_for_tests(&mut self) -> bool {
        self.adopt_opened_project_identities()
    }

    pub(super) fn persist_panel_project(
        &mut self,
        config: &TargetConfig,
        remove: bool,
        cx: &mut Context<Self>,
    ) {
        if self.projects_pending {
            return;
        }
        let mut projects = self.panel.picker.projects.clone();
        if remove {
            projects.remove(config);
        } else {
            projects.upsert(config);
        }
        self.commands.push(ClientCommand::ConfigApply {
            path: "projects".into(),
            value: projects.value(),
        });
        // 不乐观显示 Saved：事件泵收到成功提交后再从 Core describe 更新。
        self.projects_pending = true;
        cx.notify();
    }

    pub(super) fn activate_workspace_row(&mut self, row: PanelRow, cx: &mut Context<Self>) {
        if self.open_pending {
            return;
        }
        // 连接页要显示「在打开什么」：先取标题/说明，match 会把 row 拆开。
        let title = row.title();
        let detail = row.detail();
        match row {
            PanelRow::Aggregate(kind) => {
                self.select_aggregate(kind, cx);
                self.close_panel(cx);
            }
            PanelRow::Workspace { workspace_id, .. } => {
                self.select_workspace(workspace_id, cx);
                self.close_panel(cx);
            }
            // 注意力 / 搜索命中都是「完整身份」：workspace → tab → pane。
            // 只切 workspace + pane 的话，pane 在另一个 tab 时屏幕还停在旧 tab，
            // 用户看到的就是「跳不到位」。
            PanelRow::Attention {
                workspace_id,
                pane_id,
                ..
            } => {
                self.reveal_pane(&workspace_id, pane_id, cx);
                self.close_panel(cx);
            }
            PanelRow::Search(hit) => {
                self.reveal_pane(&hit.workspace_id, hit.pane_id, cx);
                self.close_panel(cx);
            }
            PanelRow::Target { config } => {
                let Some(project_id) = config.persisted_id else {
                    return;
                };
                self.queue_panel_candidate(
                    ClientCandidateRef::Project { project_id },
                    ClientOpenIntent::CreateIfMissing,
                    title,
                    detail,
                    cx,
                );
            }
            PanelRow::Existing { config, .. } => {
                let (transport_id, target) = match config.transport {
                    TargetTransport::Local => ("local".into(), String::new()),
                    TargetTransport::Ssh { name } => ("ssh".into(), name),
                };
                // 未打开的 Herdr worktree 没有 workspace_id：交给 Core 在
                // 同一个 session/socket 上打开这个 checkout（CreateIfMissing）。
                let intent = if config.workspace_id.is_none() && config.worktree_path.is_some() {
                    ClientOpenIntent::CreateIfMissing
                } else {
                    ClientOpenIntent::AttachOnly
                };
                let identity = ClientExistingCandidateRef {
                    runtime_id: config.runtime.label().to_lowercase(),
                    transport_id,
                    target,
                    session: config.session,
                    socket: config.socket,
                    workspace_id: config.workspace_id,
                    worktree_path: config.worktree_path,
                };
                self.queue_panel_candidate(
                    ClientCandidateRef::Existing { identity },
                    intent,
                    title,
                    detail,
                    cx,
                );
            }
            PanelRow::Namespace { name, socket } => {
                self.retry_open_with_namespace(NamespaceOption { name, socket }, cx);
            }
            PanelRow::Action(action) => self.navigate_picker(action, cx),
            // 分组标题 / 状态说明不是动作行。
            PanelRow::Heading { .. } | PanelRow::Status(_) => {}
        }
    }
    fn queue_panel_candidate(
        &mut self,
        candidate: ClientCandidateRef,
        intent: ClientOpenIntent,
        title: String,
        detail: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let request = ClientOpenRequest {
            candidate,
            intent,
            template: None,
            namespace: None,
            activate: true,
        };
        self.retryable_open = Some(PendingOpen::Candidate(request.clone()));
        self.commands.push(ClientCommand::OpenCandidate { request });
        self.open_pending = true;
        self.open_started = Some(std::time::Instant::now());
        self.open_title = Some(title);
        self.open_detail = detail;
        self.panel.picker.error = None;
        cx.notify();
    }

    pub fn begin_panel_open(&mut self, cx: &mut Context<Self>) {
        self.panel
            .show(crate::frontend::gpui::model::panel::PanelTab::Workspaces);
        self.navigate_picker(PickerAction::Open, cx);
    }
    /// 命令面板的 `Local`：直接进本机 session 列表（跳过机器选择）。
    pub(super) fn navigate_picker_host(
        &mut self,
        transport: crate::frontend::gpui::model::target::TargetTransport,
        cx: &mut Context<Self>,
    ) {
        self.navigate_picker(PickerAction::Host(transport), cx);
    }

    fn navigate_picker(&mut self, action: PickerAction, cx: &mut Context<Self>) {
        match action {
            PickerAction::Open => {
                self.panel.picker.navigate(PickerStage::Hosts);
                self.panel.model.input.clear();
                self.discover_picker_aliases(cx);
            }
            PickerAction::Back => {
                self.panel.picker.back();
                if matches!(self.panel.picker.stage, PickerStage::Path(_)) {
                    let text = self.panel.picker.path.text().to_string();
                    self.panel.model.input.set_text(&text);
                } else {
                    self.panel.model.input.clear();
                }
                if matches!(self.panel.picker.stage, PickerStage::Sessions(_)) {
                    self.discover_picker_sessions(cx);
                }
            }
            PickerAction::Host(transport) => {
                self.panel.picker.enter_sessions(transport);
                self.panel.model.input.clear();
                self.discover_picker_sessions(cx);
            }
            PickerAction::OpenNewPath => {
                if let PickerStage::Sessions(transport) = self.panel.picker.stage.clone() {
                    self.panel
                        .picker
                        .navigate(PickerStage::Path(transport.clone()));
                    self.panel.picker.path = DirectorySuggestionController::new("~");
                    let alias = match &transport {
                        TargetTransport::Local => None,
                        TargetTransport::Ssh { name } => Some(name.as_str()),
                    };
                    self.panel.picker.path.set_transport(alias.is_some(), alias);
                    self.panel.model.input.set_text("~");
                    self.refresh_picker_directories(cx);
                }
            }
            PickerAction::Directory(name) => {
                self.panel.picker.path.select(&name);
                let path_text = self.panel.picker.path.text().to_string();
                self.panel.model.input.set_text(&path_text);
                self.refresh_picker_directories(cx);
            }
            PickerAction::OpenThisDirectory => {
                if let PickerStage::Path(transport) = self.panel.picker.stage.clone() {
                    let draft = CreateDraft::new(transport, self.panel.picker.path.text());
                    let draft_name = draft.name.clone();
                    self.panel.model.input.set_text(&draft_name);
                    self.panel.picker.navigate(PickerStage::Confirm(draft));
                }
            }
            PickerAction::Create => {
                if let PickerStage::Confirm(draft) = &self.panel.picker.stage {
                    match draft.config() {
                        Ok(config) => {
                            let target = self.client_target_with_app_socket(&config);
                            let intent = ClientOpenIntent::CreateIfMissing;
                            self.retryable_open = Some(PendingOpen::Target {
                                target: target.clone(),
                                intent,
                            });
                            self.commands
                                .push(ClientCommand::OpenTarget { target, intent });
                            self.open_pending = true;
                            self.open_started = Some(std::time::Instant::now());
                            self.panel.picker.error = None;
                        }
                        Err(error) => self.panel.picker.error = Some(error.into()),
                    }
                }
            }
        }
        self.reset_panel_selection();
        cx.notify();
    }
    pub fn choose_panel_runtime(&mut self, runtime: TargetRuntime, cx: &mut Context<Self>) {
        if let PickerStage::Confirm(draft) = &mut self.panel.picker.stage {
            if matches!(runtime, TargetRuntime::Herdr | TargetRuntime::Tmux) {
                draft.runtime = runtime;
            }
        }
        cx.notify();
    }
    pub fn set_panel_query(&mut self, query: &str, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.panel.actions {
            menu.query.clear();
        } else {
            self.panel.model.input.clear();
        }
        self.edit_panel_query(Some(query), cx);
    }
    pub(super) fn route_panel_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) {
        if key.modifiers.platform && key.key == "k" {
            self.toggle_panel_actions(cx);
            return;
        }
        if key.modifiers.platform {
            match key.key.as_str() {
                // `Cmd-A` 是**全选**，不是清除：以前这里直接把查询清空了。
                "a" => {
                    self.panel.model.input.select_all();
                    cx.notify();
                }
                "v" => {
                    if let Some(item) = cx.read_from_clipboard() {
                        let text = item.entries().iter().find_map(|entry| match entry {
                            gpui::ClipboardEntry::String(text) => Some(text.text().to_string()),
                            _ => None,
                        });
                        if let Some(text) = text {
                            self.panel_push_query(&text, cx);
                        }
                    }
                }
                "c" | "x" => {
                    if let Some(text) = self.panel.model.input.selected_text() {
                        if key.key == "x" {
                            self.panel.model.input.backspace();
                        }
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                        cx.notify();
                    }
                }
                _ => {}
            }
            return;
        }
        // 单行编辑：光标、选区、行首行尾、向后删除、按词删除。
        match key.key.as_str() {
            "left" | "right" | "home" | "end" | "delete" => {
                let input = &mut self.panel.model.input;
                match key.key.as_str() {
                    "delete" => input.delete_forward(),
                    "home" => input.move_to(false, key.modifiers.shift),
                    "end" => input.move_to(true, key.modifiers.shift),
                    "left" if key.modifiers.alt => input.move_word(false, key.modifiers.shift),
                    "right" if key.modifiers.alt => input.move_word(true, key.modifiers.shift),
                    "left" => input.move_cursor(-1, key.modifiers.shift),
                    _ => input.move_cursor(1, key.modifiers.shift),
                }
                cx.notify();
                return;
            }
            "backspace" if key.modifiers.alt || key.modifiers.control => {
                self.panel.model.input.delete_word_backward();
                self.reset_panel_selection();
                cx.notify();
                return;
            }
            _ => {}
        }
        match key.key.as_str() {
            "escape" => {
                if self.panel.actions.take().is_some() {
                    cx.notify();
                } else if self.panel.picker.stage != PickerStage::Root {
                    self.navigate_picker(PickerAction::Back, cx);
                } else {
                    self.close_panel(cx);
                }
            }
            "enter" => self.activate_panel_row(cx),
            "up" => self.move_panel_selection(-1, cx),
            "down" => self.move_panel_selection(1, cx),
            "p" | "n" if key.modifiers.control => {
                self.move_panel_selection(if key.key == "n" { 1 } else { -1 }, cx)
            }
            "backspace" => self.panel_backspace(cx),
            "tab" => {
                if self.panel.actions.is_some() {
                    return;
                }
                if matches!(
                    self.panel.picker.stage,
                    PickerStage::Hosts | PickerStage::Path(_)
                ) {
                    if let Some(row) = self.panel_rows().get(self.panel.selected).cloned() {
                        match row {
                            PanelRow::Action(PickerAction::Host(host)) => {
                                self.set_panel_query(host.label(), cx)
                            }
                            PanelRow::Action(PickerAction::Directory(name)) => {
                                self.navigate_picker(PickerAction::Directory(name), cx)
                            }
                            _ => {}
                        }
                    }
                } else if let PickerStage::Confirm(draft) = &self.panel.picker.stage {
                    self.choose_panel_runtime(
                        if draft.runtime == TargetRuntime::Herdr {
                            TargetRuntime::Tmux
                        } else {
                            TargetRuntime::Herdr
                        },
                        cx,
                    );
                } else {
                    self.cycle_panel_tab(key.modifiers.shift, cx);
                    self.reset_panel_selection();
                }
            }
            _ if !key.modifiers.control && !key.modifiers.alt => {
                let text = key.key_char.as_deref().or_else(|| {
                    if key.key == "space" {
                        Some(" ")
                    } else if key.key.chars().count() == 1 {
                        Some(key.key.as_str())
                    } else {
                        None
                    }
                });
                if let Some(text) = text.filter(|text| text.chars().all(|ch| !ch.is_control())) {
                    self.panel_push_query(text, cx);
                }
            }
            _ => {}
        }
    }

    pub(super) fn discover_picker_root(&mut self, cx: &mut Context<Self>) {
        if self.existing_loading || self.pump.is_none() {
            return;
        }
        self.existing_loading = true;
        let socket = self.socket.clone();
        let background = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            // 1. 机器清单：ssh config 是本机文件，不碰网络。本机永远排第一。
            let hosts = background
                .spawn(async { CoreBridge::discover_ssh_hosts() })
                .await
                .unwrap_or_default();
            let mut targets = vec![TargetTransport::Local];
            for host in hosts {
                let transport = TargetTransport::Ssh { name: host.alias };
                if !targets.contains(&transport) {
                    targets.push(transport);
                }
            }
            let _ = this.update(cx, |app, cx| {
                app.inventory.begin(&targets);
                cx.notify();
            });
            // 2. 每台机器单独请求：谁先回包谁先上屏，慢主机不再挡住整张列表。
            //    并发上限 4，避免几十个 SSH 别名一起起连接。
            let requests = futures::stream::iter(targets)
                .map(|transport| {
                    let socket = socket.clone();
                    let background = background.clone();
                    async move {
                        let worker = transport.clone();
                        let result = background
                            .spawn(async move { discover_rows(Some(&worker), socket.as_deref()) })
                            .await;
                        (transport, result)
                    }
                })
                .buffer_unordered(4);
            futures::pin_mut!(requests);
            while let Some((transport, result)) = requests.next().await {
                let _ = this.update(cx, |app, cx| {
                    app.apply_machine_result(&transport, result, cx);
                });
            }
            let _ = this.update(cx, |app, cx| {
                app.existing_loading = false;
                app.existing_loaded = true;
                cx.notify();
            });
        })
        .detach();
    }

    /// 一台机器的回包落库。
    ///
    /// 只替换这台机器的结果；其他已经回包的机器继续可见。
    pub(super) fn apply_machine_result(
        &mut self,
        transport: &TargetTransport,
        result: anyhow::Result<Vec<crate::frontend::gpui::model::existing::ExistingRuntime>>,
        cx: &mut Context<Self>,
    ) {
        // 迟到的机器结果不能把用户正在看的行顶掉：先记住同一行，合并后再找回来。
        let anchor = self.panel_selected_row();
        match result {
            Ok(rows) => self.inventory.finish(transport, rows),
            Err(error) => self.inventory.fail(transport, error.to_string()),
        }
        self.preserve_panel_selection(anchor);
        cx.notify();
    }

    /// 当前选中的行（合并前后用它保持选中项）。
    fn panel_selected_row(&self) -> Option<PanelRow> {
        self.panel_rows().get(self.panel.selected).cloned()
    }

    /// 按「同一行」找回选中项；找不到时只把下标夹回可选范围。
    fn preserve_panel_selection(&mut self, anchor: Option<PanelRow>) {
        let rows = self.panel_rows();
        if let Some(index) =
            anchor.and_then(|anchor| rows.iter().position(|row| row.same_row(&anchor)))
        {
            self.panel.selected = index;
            return;
        }
        self.panel.selected = next_selectable(&rows, self.panel.selected);
    }
    fn discover_picker_aliases(&mut self, cx: &mut Context<Self>) {
        if self.pump.is_none() {
            return;
        }
        let request = self.panel.picker.request();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async { CoreBridge::discover_ssh_hosts() })
                .await;
            let _ = this.update(cx, |app, cx| {
                if !app.panel.open || !app.panel.picker.accepts(&request) {
                    return;
                }
                match result {
                    Ok(hosts) => {
                        app.panel.picker.aliases =
                            hosts.into_iter().map(|host| host.alias).collect()
                    }
                    Err(error) => app.panel.picker.error = Some(error.to_string()),
                }
                app.reset_panel_selection();
                cx.notify();
            });
        })
        .detach();
    }
    fn discover_picker_sessions(&mut self, cx: &mut Context<Self>) {
        if self.pump.is_none() {
            return;
        }
        let PickerStage::Sessions(transport) = self.panel.picker.stage.clone() else {
            return;
        };
        let request = self.panel.picker.request();
        self.panel.picker.loading = true;
        let socket = matches!(transport, TargetTransport::Local)
            .then(|| self.socket.clone())
            .flatten();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { discover_rows(Some(&transport), socket.as_deref()) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if !app.panel.open || !app.panel.picker.accepts(&request) {
                    return;
                }
                app.panel.picker.loading = false;
                match result {
                    Ok(rows) => app.panel.picker.sessions = rows,
                    Err(error) => {
                        app.panel.picker.error = Some(format!("Discovery failed: {error}"))
                    }
                }
                app.reset_panel_selection();
                cx.notify();
            });
        })
        .detach();
    }
    fn refresh_picker_directories(&mut self, cx: &mut Context<Self>) {
        if self.pump.is_none() {
            return;
        }
        let request = self.panel.picker.path.request();
        let navigation = self.panel.picker.request();
        cx.spawn(async move |this, cx| {
            let query = request.clone();
            let listed = directory_listing_path(&query);
            let result = cx
                .background_executor()
                .spawn(async move {
                    CoreBridge::list_dir(
                        if query.is_ssh { "ssh" } else { "local" },
                        query.alias.as_deref(),
                        &listed,
                    )
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if !app.panel.open || !app.panel.picker.accepts(&navigation) {
                    return;
                }
                match result {
                    Ok(entries) => {
                        app.panel.picker.path.apply(&DirectoryListingResponse {
                            request,
                            directories: entries
                                .into_iter()
                                .filter(|entry| entry.is_dir)
                                .map(|entry| entry.name)
                                .collect(),
                        });
                    }
                    Err(error) => {
                        app.panel.picker.error = Some(format!("Cannot list directory: {error}"))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn poll_panel_operations(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(pump) = self.pump.as_ref() else {
            return false;
        };
        let mut dirty = false;
        if self.projects_pending && !self.commands.has_project_write() {
            self.projects_pending = false;
            if let Ok(snapshot) = pump.client().config_describe() {
                self.panel.picker.projects = ProjectList::new(&snapshot.values["projects"]);
                dirty = true;
            }
        }
        if !self.open_pending || self.commands.has_queued_open() {
            return dirty;
        }
        let outcome = classify_open_poll(
            self.open_started,
            std::time::Instant::now(),
            pump.client().poll_open(true),
        );
        match outcome {
            OpenPollOutcome::Pending => {}
            OpenPollOutcome::TimedOut => {
                // Core 自己 30s 就会回错；这里只是最后的安全网。
                self.open_pending = false;
                self.open_started = None;
                self.retryable_open = None;
                self.panel.picker.error = Some("Open timed out; Core did not answer".into());
                dirty = true;
            }
            OpenPollOutcome::Adopted(workspace) => {
                self.open_pending = false;
                self.open_started = None;
                self.retryable_open = None;
                self.open_title = None;
                self.open_detail = None;
                // 用户主动重新打开同一个 target：撤销关闭墓碑。
                self.closed_workspaces.remove(&workspace.id);
                if let Err(error) = pump.sync_view_store(&mut self.store) {
                    tracing::warn!(%error, "sync after open");
                }
                self.visible = Some(workspace.id);
                self.aggregate = None;
                self.focus_default_pane();
                self.last_sizes.clear();
                self.last_client_size = None;
                self.close_panel(cx);
                dirty = true;
            }
            OpenPollOutcome::Failed(failure) => {
                self.open_pending = false;
                self.open_started = None;
                let retry = self.retryable_open.take();
                let Some(pending) = retry.filter(|_| !failure.namespaces.is_empty()) else {
                    self.panel.picker.error = Some(format!("Open failed: {}", failure.message));
                    dirty = true;
                    return dirty;
                };
                // 多个运行中的 Herdr namespace：不是错误，把候选交给用户选。
                // 保留原请求，选中后只补 namespace 再走同一条打开路径。
                let title = self
                    .open_title
                    .clone()
                    .or_else(|| self.open_detail.clone())
                    .unwrap_or_default();
                self.panel.show(PanelTab::Workspaces);
                self.panel.model.input.clear();
                self.panel.picker.navigate(PickerStage::Namespace {
                    title,
                    choices: failure.namespaces,
                });
                self.retryable_open = Some(pending);
                self.reset_panel_selection();
                dirty = true;
            }
        }
        dirty
    }

    /// 用户在 namespace 选择列表里选中一项：在原始请求上补 `namespace` 重试。
    fn retry_open_with_namespace(&mut self, choice: NamespaceOption, cx: &mut Context<Self>) {
        let Some(pending) = self.retryable_open.take() else {
            return;
        };
        let (updated, command) = pending.with_namespace(choice);
        self.commands.push(command);
        self.retryable_open = Some(updated);
        self.open_pending = true;
        self.open_started = Some(std::time::Instant::now());
        self.panel.picker.navigate(PickerStage::Root);
        self.panel.model.input.clear();
        self.panel.picker.error = None;
        self.reset_panel_selection();
        cx.notify();
    }
    pub fn panel_operation_pending(&self) -> bool {
        self.open_pending || self.projects_pending
    }

    /// 连接页用：打开请求是否在跑。
    pub(crate) fn open_in_progress(&self) -> bool {
        self.open_pending
    }

    /// 连接页用：标题 + 说明。
    pub(crate) fn open_progress(&self) -> Option<(&str, &str)> {
        Some((
            self.open_title.as_deref()?,
            self.open_detail.as_deref().unwrap_or(""),
        ))
    }

    /// 打开结束（成功 / 失败 / 超时）：连接页与超时计时一起清掉。
    pub(crate) fn clear_open_pending(&mut self) {
        self.open_pending = false;
        self.open_started = None;
        self.retryable_open = None;
        self.open_title = None;
        self.open_detail = None;
    }

    /// 验收测试用：模拟 Core 已返回，连接页应当消失。
    #[doc(hidden)]
    pub fn finish_open_for_tests(&mut self) {
        self.clear_open_pending();
    }

    /// 验收测试用：连接页标题与说明（没在打开时为 None）。
    #[doc(hidden)]
    pub fn open_progress_for_tests(&self) -> Option<(String, String)> {
        Some((
            self.open_title.clone()?,
            self.open_detail.clone().unwrap_or_default(),
        ))
    }

    pub(super) fn workspace_target(&self, id: &str) -> Option<TargetConfig> {
        let workspace = self.store.workspace(id)?.workspace.as_ref()?;
        let canonical = &workspace.resolved_target.as_ref()?["canonical"];
        let transport = if canonical["transport"] == "ssh" {
            TargetTransport::Ssh {
                name: crate::frontend::gpui::model::target::canonical_target(canonical).into(),
            }
        } else {
            TargetTransport::Local
        };
        Some(TargetConfig {
            name: canonical["name"].as_str().unwrap_or(&workspace.name).into(),
            runtime: TargetRuntime::parse(&workspace.runtime)?,
            transport,
            path: canonical["path"].as_str().unwrap_or_default().into(),
            session: canonical["session"].as_str().map(str::to_string),
            socket: canonical["socket"].as_str().map(str::to_string),
            workspace_id: canonical["workspace_id"].as_str().map(str::to_string),
            persisted_id: None,
            worktree_path: None,
            branch: String::new(),
        })
    }

    /// 已打开 workspace 的 Catalog provenance（`spec.provenance`）。
    ///
    /// 打开 Project / worktree 时 Core 会把来源 id 写进 canonical 描述；
    /// 它比 target 字段更权威：同一 Project 可能被解析成不同的 session/socket
    /// 展示值，但 provenance 不变。
    fn open_provenance(&self, id: &str) -> Option<String> {
        let workspace = self.store.workspace(id)?.workspace.as_ref()?;
        let provenance = workspace
            .resolved_target
            .as_ref()?
            .get("spec")?
            .get("provenance")?;
        provenance
            .get("project_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    pub fn aggregate_kind(&self) -> Option<AggregateKind> {
        self.aggregate
    }
    pub(super) fn aggregate_tab_items(
        &self,
    ) -> Option<Vec<crate::frontend::gpui::chrome::tab_bar_view::TabBarItem>> {
        self.aggregate?;
        Some(
            self.aggregate_pages()
                .iter()
                .enumerate()
                .map(|(index, (workspace, tab, title))| {
                    crate::frontend::gpui::chrome::tab_bar_view::TabBarItem {
                        tab_id: (index + 1) as u32,
                        index: (index + 1) as u32,
                        title: title.clone(),
                        active: self.visible.as_ref() == Some(workspace)
                            && self
                                .store
                                .workspace(workspace)
                                .and_then(|view| view.active_tab_id())
                                == Some(*tab),
                        pane_count: self
                            .store
                            .workspace(workspace)
                            .map(|view| view.panes_for_tab(*tab).len())
                            .unwrap_or(0),
                        activity: None,
                        identity: self.aggregate.map(|kind| match kind {
                            crate::frontend::gpui::chrome::panel_view::AggregateKind::Shells => {
                                crate::frontend::gpui::model::aggregate::AggregateIdentity::Shells
                            }
                            crate::frontend::gpui::chrome::panel_view::AggregateKind::Agents => {
                                crate::frontend::gpui::model::aggregate::AggregateIdentity::Agents
                            }
                        }),
                    }
                })
                .collect(),
        )
    }
    pub(super) fn select_aggregate_tab(&mut self, display_id: u32, cx: &mut Context<Self>) -> bool {
        if self.aggregate.is_none() {
            return false;
        }
        let Some((workspace, tab, _)) = self
            .aggregate_pages()
            .get(display_id.saturating_sub(1) as usize)
            .cloned()
        else {
            return false;
        };
        {
            self.visible = Some(workspace.clone());
            self.commands
                .push(ClientCommand::ActivateWorkspace(workspace.clone()));
            self.commands.push(ClientCommand::Task {
                workspace_id: Some(workspace),
                task: crate::frontend::utils::corebridge::ClientTask::SwitchTab { tab_id: tab },
            });
            self.focus_default_pane();
            self.last_sizes.clear();
            cx.notify();
        }
        true
    }
    /// 当前聚合投影里选中的是第几页（0-based）。
    ///
    /// `visible` 只记真实 workspace，所以要同时比对它的 active tab。
    pub(super) fn aggregate_page_index(&self) -> Option<usize> {
        self.aggregate?;
        self.aggregate_pages()
            .iter()
            .position(|(workspace, tab, _)| {
                self.visible.as_deref() == Some(workspace.as_str())
                    && self
                        .store
                        .workspace(workspace)
                        .and_then(|view| view.active_tab_id())
                        == Some(*tab)
            })
    }

    pub fn aggregate_pages(&self) -> Vec<(String, u32, String)> {
        use crate::frontend::gpui::model::{aggregate, sidebar};
        match self.aggregate {
            None => vec![],
            Some(AggregateKind::Shells) => {
                let sources: Vec<_> = self
                    .store
                    .workspace_ids()
                    .enumerate()
                    .filter_map(|(order, id)| {
                        let workspace = self.store.workspace(id)?;
                        if workspace.workspace.as_ref()?.runtime != "shell" {
                            return None;
                        }
                        Some(aggregate::ShellAggregateSource {
                            workspace_id: id.into(),
                            transport: workspace
                                .workspace
                                .as_ref()
                                .map(super::transport_label)
                                .unwrap_or_default(),
                            opened_order: order as u64,
                            tabs: workspace
                                .tabs
                                .iter()
                                .map(|tab| aggregate::AggregateSourceTab {
                                    id: tab.id,
                                    title: tab.name.clone(),
                                })
                                .collect(),
                        })
                    })
                    .collect();
                aggregate::shell_tabs(&sources)
                    .into_iter()
                    .map(|tab| (tab.workspace_id, tab.source_tab_id, tab.title))
                    .collect()
            }
            Some(AggregateKind::Agents) => aggregate::agent_tabs(
                &sidebar::agents(&self.sidebar_items(), self.attention.as_ref()),
                &self.workspace_ids(),
            )
            .into_iter()
            .map(|tab| (tab.workspace_id, tab.source_tab_id, tab.title))
            .collect(),
        }
    }
    pub fn select_aggregate(&mut self, kind: AggregateKind, cx: &mut Context<Self>) {
        self.aggregate = Some(kind);
        // 对照 Swift `activateShells`：Shells 里没有任何本机 shell 时开一个，
        // 否则主区会是一片空白（用户点了聚合行却什么都没发生）。
        if kind == AggregateKind::Shells && self.aggregate_pages().is_empty() {
            self.open_local_shell(cx);
            return;
        }
        if let Some((workspace, tab, _)) = self.aggregate_pages().first().cloned() {
            // 固定聚合 ID 从不进入 Core；仅激活真实源 workspace/tab。
            self.visible = Some(workspace.clone());
            self.commands
                .push(ClientCommand::ActivateWorkspace(workspace.clone()));
            self.commands.push(ClientCommand::Task {
                workspace_id: Some(workspace),
                task: crate::frontend::utils::corebridge::ClientTask::SwitchTab { tab_id: tab },
            });
            self.focus_default_pane();
        }
        cx.notify();
    }

    /// 当前可见的本机 shell workspace（Shells 聚合的真实来源）。
    pub(super) fn local_shell_workspace(&self) -> Option<String> {
        self.store
            .workspace_ids()
            .find(|id| {
                self.store
                    .workspace(id)
                    .and_then(|view| view.workspace.as_ref())
                    .is_some_and(|workspace| {
                        workspace.runtime == "shell" && transport_label(workspace) == "local"
                    })
            })
            .map(str::to_string)
    }

    /// 对照 Swift `openLocalShellWorkspace()`：经 Catalog 打开一个新的本机 shell。
    ///
    /// 只在 Shells 里一个 shell 都没有（Cmd-T / 点聚合行）时用；已有 shell
    /// 时新 tab 走 `ClientTask::NewTab`，不能每次重开 workspace。
    pub(super) fn open_local_shell(&mut self, cx: &mut Context<Self>) {
        if self.open_pending {
            return;
        }
        let path = crate::frontend::gpui::model::directory::home_directory()
            .unwrap_or_else(|| "/".to_string());
        let config = TargetConfig::new("local", TargetRuntime::Shell, TargetTransport::Local, path);
        self.open_pending = true;
        self.open_started = Some(std::time::Instant::now());
        self.open_title = Some(
            crate::frontend::utils::i18n::tr(crate::frontend::utils::i18n::TextKey::PlainShell)
                .to_string(),
        );
        self.open_detail = Some(config.path.clone());
        let target = self.client_target_with_app_socket(&config);
        let intent = ClientOpenIntent::CreateIfMissing;
        self.retryable_open = Some(PendingOpen::Target {
            target: target.clone(),
            intent,
        });
        self.commands
            .push(ClientCommand::OpenTarget { target, intent });
        cx.notify();
    }

    #[doc(hidden)]
    pub fn set_picker_data_for_tests(&mut self, projects: serde_json::Value, aliases: Vec<String>) {
        self.panel.picker.projects = ProjectList::new(&projects);
        self.panel.picker.aliases = aliases;
    }
    #[doc(hidden)]
    pub fn set_host_sessions_for_tests(
        &mut self,
        sessions: Vec<crate::frontend::gpui::model::existing::ExistingRuntime>,
    ) {
        self.panel.picker.sessions = sessions;
    }
    #[doc(hidden)]
    pub fn apply_picker_directories_for_tests(&mut self, directories: Vec<String>) -> bool {
        self.panel.picker.path.apply(&DirectoryListingResponse {
            request: self.panel.picker.path.request(),
            directories,
        })
    }
}

/// 从 `from` 开始找第一个可选中的行（找不到就夹住下标）。
///
/// 分组标题与状态说明不可选中：方向键、默认落点、合并后的夹取都要跳过它们。
fn next_selectable(rows: &[PanelRow], from: usize) -> usize {
    if rows.is_empty() {
        return 0;
    }
    rows.iter()
        .enumerate()
        .skip(from)
        .find(|(_, row)| row.is_selectable())
        .map(|(index, _)| index)
        .unwrap_or_else(|| from.min(rows.len() - 1))
}

fn discover_rows(
    transport: Option<&TargetTransport>,
    socket: Option<&str>,
) -> anyhow::Result<Vec<crate::frontend::gpui::model::existing::ExistingRuntime>> {
    use crate::frontend::gpui::model::existing::ExistingRuntime;
    let (kind, alias) = match transport {
        None => ("all", None),
        Some(TargetTransport::Local) => ("local", None),
        Some(TargetTransport::Ssh { name }) => ("ssh", Some(name.as_str())),
    };
    let mut rows = ExistingRuntime::collect(&CoreBridge::discover_existing(kind, alias, None)?);
    if let Some(socket) = socket {
        rows.extend(
            CoreBridge::discover_tmux_sessions("local", None, Some(socket))?
                .iter()
                .map(|entry| ExistingRuntime::from_tmux_session(entry, Some(socket))),
        );
    }
    let mut seen = std::collections::HashSet::new();
    // 去重键必须带 worktree 的 checkout 路径（见 `ExistingRuntime::discovery_key`），
    // 否则两个同名 worktree 会在这里被并成一条。
    rows.retain(|row| seen.insert(row.discovery_key()));
    Ok(rows)
}

/// 已保存 Project 的配置：列表行与已保存的现有 runtime 共用同一套行内动作。
fn project_config(row: &PanelRow) -> Option<TargetConfig> {
    match row {
        PanelRow::Target { config } => Some(config.clone()),
        PanelRow::Existing {
            config,
            saved: true,
            ..
        } => Some(config.clone()),
        _ => None,
    }
}

/// 打开请求的最长等待时间（Core 侧本身有超时，这里只防面板卡死）。
/// 前端自己等待打开结果的上限。
///
/// 必须比 Core 的 pending 超时（30s，`open_async.rs`）长：Core 到时会
/// 报错并清掉 pending，前端先放弃就永远取不到那个回答，成功的结果也
/// 会被一起丢掉（archmini 真机就是这样）。
const OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// 一次 `poll_open` 的判定结果。
///
/// 拆成纯函数：Linux / Windows / macOS 跑同一份判定，平台 gate 里也能测。
#[derive(Debug)]
pub(super) enum OpenPollOutcome {
    Pending,
    TimedOut,
    Adopted(ClientOpenedWorkspace),
    Failed(OpenFailure),
}

/// Core 的回答优先于前端自己的截止时间。
///
/// 只要 `poll_open` 给出了结果（成功或失败）就必须采纳；前端超时只在
/// Core 仍在 pending 时生效。否则 SSH 打开慢一点，Core 已经完成的结果
/// 会被当成「超时」丢掉（archmini：打开永远不落地）。
pub(super) fn classify_open_poll(
    started: Option<std::time::Instant>,
    now: std::time::Instant,
    result: anyhow::Result<Option<ClientOpenedWorkspace>>,
) -> OpenPollOutcome {
    match result {
        Ok(Some(workspace)) => OpenPollOutcome::Adopted(workspace),
        Err(error) => {
            let namespaces = namespace_options(&error);
            OpenPollOutcome::Failed(OpenFailure {
                message: format!("{error:#}"),
                namespaces,
            })
        }
        Ok(None) => {
            if started.is_some_and(|started| now.duration_since(started) > OPEN_TIMEOUT) {
                OpenPollOutcome::TimedOut
            } else {
                OpenPollOutcome::Pending
            }
        }
    }
}

/// 从 Core 的结构化错误信封里取出 namespace 候选。
///
/// 只有 `namespace_choice_required` 且带 `namespaces` 数组时才返回非空；
/// 其他错误仍按普通失败显示。
fn namespace_options(error: &anyhow::Error) -> Vec<NamespaceOption> {
    #[derive(serde::Deserialize)]
    struct NamespaceWire {
        name: String,
        #[serde(default)]
        socket: Option<String>,
    }

    let Some(client) = error.downcast_ref::<ClientError>() else {
        return Vec::new();
    };
    if client.code.as_deref() != Some("namespace_choice_required") {
        return Vec::new();
    }
    let Some(raw) = client.details.get("namespaces") else {
        return Vec::new();
    };
    serde_json::from_value::<Vec<NamespaceWire>>(raw.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|choice| !choice.name.trim().is_empty())
        .map(|choice| NamespaceOption {
            name: choice.name,
            socket: choice.socket,
        })
        .collect()
}

/// 目录列表实际要查的路径。
///
/// 本地必须绝对：Core 的 `list_dir` 只展开字面 `"~"`，`"~/x"` 会被当成
/// 相对目录名（于是「找不到路径」）。SSH 保持 `~`，由远端 shell 展开。
pub(super) fn directory_listing_path(
    request: &crate::frontend::gpui::model::directory::DirectoryListingRequest,
) -> String {
    if request.is_ssh {
        request.path.clone()
    } else {
        crate::frontend::gpui::model::directory::expand_home(&request.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::gpui::model::directory::{home_directory, DirectoryListingRequest};

    fn request(path: &str, is_ssh: bool, alias: Option<&str>) -> DirectoryListingRequest {
        DirectoryListingRequest {
            generation: 1,
            path: path.to_string(),
            is_ssh,
            alias: alias.map(str::to_string),
        }
    }

    /// 本地 `~/Developer` 不展开就列不出来（Core 只认字面 `~`）。
    #[test]
    fn local_directory_listing_uses_an_absolute_path() {
        let home = home_directory().expect("HOME");
        assert_eq!(
            directory_listing_path(&request("~/Developer", false, None)),
            format!("{home}/Developer")
        );
        assert_eq!(directory_listing_path(&request("~", false, None)), home);
    }

    /// SSH 路径保持 `~`：远端 shell 自己展开，本地展开会指向错误的机器。
    #[test]
    fn ssh_directory_listing_keeps_the_remote_tilde() {
        assert_eq!(
            directory_listing_path(&request("~/dev", true, Some("ryzen"))),
            "~/dev"
        );
    }

    /// Core 已经给出打开结果时，前端自己的截止时间不能再把结果丢掉。
    ///
    /// archmini 真机：SSH 打开慢到 30s 边界，Core 完成/报错后前端先放弃，
    /// 结果永远没人取，workspace 不出现。
    #[test]
    fn a_late_core_answer_is_still_adopted() {
        let started = std::time::Instant::now()
            .checked_sub(OPEN_TIMEOUT + std::time::Duration::from_secs(1))
            .expect("instant");
        let workspace = ClientOpenedWorkspace {
            id: "w1".into(),
            name: "one".into(),
            resolved_target: None,
        };
        match classify_open_poll(
            Some(started),
            std::time::Instant::now(),
            Ok(Some(workspace)),
        ) {
            OpenPollOutcome::Adopted(workspace) => assert_eq!(workspace.id, "w1"),
            other => panic!("Core 已完成的打开必须采纳：{other:?}"),
        }
    }

    /// Core 还在 pending 且超过前端截止时间：报可读的超时，解除面板锁定。
    #[test]
    fn silence_past_the_deadline_times_out() {
        let started = std::time::Instant::now()
            .checked_sub(OPEN_TIMEOUT + std::time::Duration::from_secs(1))
            .expect("instant");
        match classify_open_poll(Some(started), std::time::Instant::now(), Ok(None)) {
            OpenPollOutcome::TimedOut => {}
            other => panic!("超过截止时间必须解卡：{other:?}"),
        }
    }

    #[test]
    fn waiting_inside_the_deadline_stays_pending() {
        match classify_open_poll(
            Some(std::time::Instant::now()),
            std::time::Instant::now(),
            Ok(None),
        ) {
            OpenPollOutcome::Pending => {}
            other => panic!("Core 还在 opening 时不能结束等待：{other:?}"),
        }
    }

    /// Core 拒绝打开时要把真实原因带到面板上。
    #[test]
    fn core_refusal_keeps_its_reason() {
        let error = anyhow::anyhow!("a workspace open is already pending");
        match classify_open_poll(
            Some(std::time::Instant::now()),
            std::time::Instant::now(),
            Err(error),
        ) {
            OpenPollOutcome::Failed(failure) => {
                assert!(
                    failure.message.contains("already pending"),
                    "{}",
                    failure.message
                )
            }
            other => panic!("Core 的拒绝要落成可显示的失败：{other:?}"),
        }
    }

    /// 选择 namespace 重试时不能丢掉 Project / worktree 身份，只补上 session。
    #[test]
    fn retrying_a_project_open_keeps_its_identity_and_adds_the_namespace() {
        let request = ClientOpenRequest {
            candidate: ClientCandidateRef::Project {
                project_id: "ga-ssa-scan".into(),
            },
            intent: ClientOpenIntent::CreateIfMissing,
            template: Some("work".into()),
            namespace: None,
            activate: true,
        };
        let (updated, command) = PendingOpen::Candidate(request).with_namespace(NamespaceOption {
            name: "dsh-ga-main-compare".into(),
            socket: Some("/home/wlz/.config/herdr/sessions/dsh-ga-main-compare/herdr.sock".into()),
        });
        match (updated, command) {
            (PendingOpen::Candidate(saved), ClientCommand::OpenCandidate { request }) => {
                assert_eq!(
                    request.candidate,
                    ClientCandidateRef::Project {
                        project_id: "ga-ssa-scan".into()
                    }
                );
                assert_eq!(request.intent, ClientOpenIntent::CreateIfMissing);
                assert_eq!(request.template.as_deref(), Some("work"));
                assert_eq!(request.namespace.as_deref(), Some("dsh-ga-main-compare"));
                assert_eq!(saved.namespace, request.namespace);
            }
            other => panic!("应该重试同一个 Project 候选：{other:?}"),
        }
    }

    /// TargetConfig 路径（目标编辑窗口）重试时同样把选中的 session/socket 写进目标。
    #[test]
    fn retrying_a_target_open_uses_the_selected_namespace() {
        let target = ClientTarget {
            name: "ga-ssa-scan".into(),
            runtime: "herdr".into(),
            transport: "ssh".into(),
            target: Some("ryzen".into()),
            path: "~/Developer/yaklang-workspace/ga-ssa-scan".into(),
            session: None,
            socket: None,
            workspace_id: None,
        };
        let (updated, command) = PendingOpen::Target {
            target,
            intent: ClientOpenIntent::CreateIfMissing,
        }
        .with_namespace(NamespaceOption {
            name: "default".into(),
            socket: Some("/home/wlz/.config/herdr/herdr.sock".into()),
        });
        match (updated, command) {
            (
                PendingOpen::Target { target, .. },
                ClientCommand::OpenTarget {
                    target: retried,
                    intent,
                },
            ) => {
                assert_eq!(intent, ClientOpenIntent::CreateIfMissing);
                assert_eq!(retried.name, "ga-ssa-scan");
                assert_eq!(retried.target.as_deref(), Some("ryzen"));
                assert_eq!(retried.path, "~/Developer/yaklang-workspace/ga-ssa-scan");
                assert_eq!(retried.session.as_deref(), Some("default"));
                assert_eq!(
                    retried.socket.as_deref(),
                    Some("/home/wlz/.config/herdr/herdr.sock")
                );
                assert_eq!(target.session, retried.session);
            }
            other => panic!("应该重试同一个 Target 并补上 namespace：{other:?}"),
        }
    }

    /// GC 的 `namespace_choice_required` 错误信封必须解出结构化候选；
    /// 前端据此进入选择列表，而不是把一串候选文案当普通错误显示。
    #[test]
    fn namespace_choice_error_yields_structured_options() {
        let mut details = std::collections::BTreeMap::new();
        details.insert(
            "namespaces".to_string(),
            serde_json::json!([
                {"name": "default", "socket": "/home/wlz/.config/herdr/herdr.sock"},
                {"name": "dsh-ga-main-compare", "socket": "/home/wlz/.config/herdr/sessions/dsh-ga-main-compare/herdr.sock"},
            ]),
        );
        let error = anyhow::Error::new(ClientError {
            code: Some("namespace_choice_required".into()),
            stage: Some("identity".into()),
            message: "需要选择正在运行的 Runtime namespace".into(),
            details,
        });
        match classify_open_poll(
            Some(std::time::Instant::now()),
            std::time::Instant::now(),
            Err(error),
        ) {
            OpenPollOutcome::Failed(failure) => {
                assert_eq!(
                    failure
                        .namespaces
                        .iter()
                        .map(|choice| choice.name.as_str())
                        .collect::<Vec<_>>(),
                    ["default", "dsh-ga-main-compare"]
                );
                assert_eq!(
                    failure.namespaces[0].socket.as_deref(),
                    Some("/home/wlz/.config/herdr/herdr.sock")
                );
            }
            other => panic!("namespace 选择响应进入失败分支：{other:?}"),
        }
    }
}
