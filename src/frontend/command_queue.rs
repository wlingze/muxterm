//! UI-to-Core command queue shared by Rust frontends.
//!
//! UI handlers enqueue owned commands and return immediately.  The frontend
//! event loop flushes one batch through `FfiClient`; consecutive navigation
//! and resize commands are coalesced, while input keeps its original order.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::frontend::utils::corebridge::{ClientTask, FfiClient};

/// One command waiting for the next frontend flush.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientCommand {
    PaneColours {
        workspace_id: String,
        pane_id: u32,
        fg: String,
        bg: String,
    },
    Task {
        workspace_id: Option<String>,
        task: ClientTask,
    },
    Input {
        workspace_id: Option<String>,
        pane_id: u32,
        data: Vec<u8>,
        quiet: bool,
    },
    /// 仅无按键移动；不能与点击、拖动、滚轮或键盘输入混在一起合并。
    Hover {
        workspace_id: String,
        pane_id: u32,
        data: Vec<u8>,
    },
    Resize {
        workspace_id: Option<String>,
        pane_id: Option<u32>,
        cols: u16,
        rows: u16,
    },
    /// 分隔条拖动提交：改某个 pane 所在 split 的 first 轴尺寸（字符格）。
    ///
    /// 只有自己维护布局树的后端（`SharedClientResize`）需要这条；本地
    /// shell 的 pane 尺寸本来由前端每帧的 `Resize` 驱动。
    ResizePaneAxis {
        workspace_id: Option<String>,
        pane_id: u32,
        horizontal: bool,
        size: u16,
    },
    /// 手动端口转发：本机 listener → `127.0.0.1:target_port`（会话级）。
    ManualPortForward {
        workspace_id: String,
        target_port: u16,
        allow_lan: bool,
    },
    /// 停掉一条手动端口转发。
    ManualPortStop {
        workspace_id: String,
        target_port: u16,
    },
    ActivateWorkspace(String),
    CloseWorkspace(String),
    /// 用户看到了某个 pane：让 Core 记已读（不改变 Runtime 状态）。
    ///
    /// 对照 macOS `MainWindow.acknowledgeWorkspacePane` / `AttentionOperation.becameVisible`：
    /// 已读是 Core 的语义，前端不能只把行藏起来。
    AttentionViewed {
        workspace_id: String,
        pane_id: u32,
    },
    /// 设置窗口 Apply：一条 manifest 路径一个 patch，走 Core 的配置事务。
    ConfigApply {
        path: String,
        value: serde_json::Value,
    },
    /// 设置整份草稿原子提交；失败时 Core 回滚全部字段。
    ConfigApplyTransaction {
        patches: Vec<crate::frontend::utils::corebridge::ClientJsonPatchOperation>,
    },
    /// Catalog Candidate 身份完整回传（Herdr session/socket/workspace_id 不丢失）。
    OpenCandidate {
        request: crate::frontend::utils::corebridge::ClientOpenRequest,
    },
    /// 目标配置窗口保存：交给 Catalog resolver 打开 workspace。
    OpenTarget {
        target: crate::frontend::utils::corebridge::ClientTarget,
        intent: crate::frontend::utils::corebridge::ClientOpenIntent,
    },
    /// 重命名 tab（Core `rename_tab`；名字由前端输入，不能塞进 CTask）。
    RenameTab {
        workspace_id: String,
        tab_id: u32,
        name: String,
    },
    /// 重命名 workspace（Core `rename_workspace`）。
    RenameWorkspace {
        workspace_id: String,
        name: String,
    },
    /// 重排 tab：把 `from` 放到 `target` 前/后（Core `move_tab`）。
    MoveTab {
        workspace_id: String,
        from: u32,
        target: u32,
        before: bool,
    },
}

#[derive(Debug, Default)]
pub struct CommandQueue {
    pending: VecDeque<ClientCommand>,
}

/// 一次 flush 的结果。
///
/// `codes` 保持「每条命令一个退出码」的既有形状；`open_error` 只记录
/// **打开类**命令自己的失败原因。批次里别的命令（输入到已关闭 pane、
/// resize、配置事务）失败不能当成「这次打开失败」：否则还在等待的
/// 打开结果会被丢掉，Core 里已经完成的 workspace 永远没人采纳
///（archmini 真机：打开转圈，30s 后报错，重试又被拒）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FlushReport {
    pub codes: Vec<i32>,
    pub open_error: Option<String>,
    /// 手动端口转发 / 停止被拒的原因（端口被占、SSH 不支持）。
    pub port_error: Option<String>,
    pub settings_ok: Option<bool>,
    pub projects_ok: Option<bool>,
    /// 预算用尽后留到下一拍的命令数（顺序保留）。
    pub deferred: usize,
}

/// 单次 flush 的墙钟预算。
///
/// 一个命令在 SSH 目标上是一到两次**同步** RPC（真机单条可到 100ms+）。
/// 一次把几十条全发完，UI 线程会锁死数秒（archmini 就是这样）。
const FLUSH_BUDGET: Duration = Duration::from_millis(40);
/// 单条命令超过这个值记 WARN：定位是哪一种在等网络。
const SLOW_COMMAND: Duration = Duration::from_millis(100);

impl CommandQueue {
    pub fn push(&mut self, command: ClientCommand) {
        if let Some(previous) = self.pending.back_mut() {
            if coalesces(previous, &command) {
                *previous = command;
                return;
            }
        }
        self.pending.push_back(command);
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn has_queued_open(&self) -> bool {
        self.pending.iter().any(|c| {
            matches!(
                c,
                ClientCommand::OpenCandidate { .. } | ClientCommand::OpenTarget { .. }
            )
        })
    }

    pub fn has_project_write(&self) -> bool {
        self.pending
            .iter()
            .any(|c| matches!(c, ClientCommand::ConfigApply { path, .. } if path == "projects"))
    }

    pub fn drain(&mut self) -> Vec<ClientCommand> {
        self.pending.drain(..).collect()
    }

    /// Submit the current batch without making UI callers wait for a result.
    /// Return codes are retained for diagnostics, not used as synchronous UI
    /// state; Core events remain the source of truth for completion.
    ///
    /// 每拍最多花 `FLUSH_BUDGET`；剩下的按原顺序留到下一拍。
    pub fn flush(&mut self, client: &FfiClient) -> FlushReport {
        let mut report = FlushReport::default();
        let started = Instant::now();
        let mut deferred: VecDeque<ClientCommand> = VecDeque::new();
        let mut over_budget = false;
        let mut input_blocked = false;
        for command in dedupe_resizes(self.drain()) {
            if over_budget || (!report.codes.is_empty() && started.elapsed() >= FLUSH_BUDGET) {
                over_budget = true;
                deferred.push_back(command);
                continue;
            }
            if input_blocked
                && !matches!(
                    &command,
                    ClientCommand::Task {
                        workspace_id: Some(_),
                        task: ClientTask::SwitchTab { .. } | ClientTask::SwitchPane { .. }
                    } | ClientCommand::AttentionViewed { .. }
                )
            {
                // 焦点可越过绑定到具体 pane 的输入，不能越过关闭等有副作用的命令。
                if !matches!(
                    &command,
                    ClientCommand::Input {
                        workspace_id: Some(_),
                        ..
                    } | ClientCommand::Hover { .. }
                ) {
                    over_budget = true;
                }
                deferred.push_back(command);
                continue;
            }
            let tag = command.tag();
            let settings = matches!(&command, ClientCommand::ConfigApplyTransaction { .. });
            let projects =
                matches!(&command, ClientCommand::ConfigApply {path, ..} if path == "projects");
            let command_started = Instant::now();
            // 打开类命令的失败原因要能显示出来：`dispatch` 只回 int。
            let queued_input = match &command {
                ClientCommand::Input {
                    workspace_id: Some(ws),
                    pane_id,
                    data,
                    quiet,
                } => Some(client.try_queue_workspace_input(ws, *pane_id, data, *quiet, false)),
                ClientCommand::Hover {
                    workspace_id,
                    pane_id,
                    data,
                } => {
                    Some(client.try_queue_workspace_input(workspace_id, *pane_id, data, true, true))
                }
                _ => None,
            };
            let code = if let Some(code) = queued_input {
                if code == 1 {
                    // Core 没有接收：保留输入顺序，但不要把切换 tab 堵在输入后面。
                    deferred.push_back(command);
                    input_blocked = true;
                    continue;
                }
                code
            } else {
                match command {
                    ClientCommand::OpenCandidate { request } => match client.start_open(&request) {
                        Ok(()) => 0,
                        Err(error) => {
                            report.open_error = Some(format!("{error:#}"));
                            -1
                        }
                    },
                    ClientCommand::OpenTarget { target, intent } => {
                        match client.start_open_target(&target, intent) {
                            Ok(()) => 0,
                            Err(error) => {
                                report.open_error = Some(format!("{error:#}"));
                                -1
                            }
                        }
                    }
                    // 手动端口转发的失败原因要显示出来：「被拒绝」没法排查。
                    ClientCommand::ManualPortForward {
                        workspace_id,
                        target_port,
                        allow_lan,
                    } => match client.forward_workspace_manual_port(
                        &workspace_id,
                        target_port,
                        allow_lan,
                    ) {
                        Ok(_) => 0,
                        Err(error) => {
                            report.port_error = Some(format!("{error:#}"));
                            -1
                        }
                    },
                    ClientCommand::ManualPortStop {
                        workspace_id,
                        target_port,
                    } => match client.stop_workspace_manual_port(&workspace_id, target_port) {
                        Ok(_) => 0,
                        Err(error) => {
                            report.port_error = Some(format!("{error:#}"));
                            -1
                        }
                    },
                    other => dispatch(client, other),
                }
            };
            let took = command_started.elapsed();
            if took >= SLOW_COMMAND {
                tracing::warn!(
                    target = "muxterm::command",
                    command = tag,
                    took_ms = took.as_millis() as u64,
                    "slow command"
                );
            }
            if settings {
                report.settings_ok = Some(code == 0);
            }
            if projects {
                report.projects_ok = Some(code == 0);
            }
            report.codes.push(code);
        }
        report.deferred = deferred.len();
        // 放回队首，保持顺序：下一拍先发这些。
        for command in deferred.into_iter().rev() {
            self.pending.push_front(command);
        }
        report
    }
}

/// 一次拖拽会给每个 pane 发很多 `Resize`。只保留每个 (workspace, pane)
/// 的最后一条：中间尺寸没有意义，而每一条都是同步 RPC。
fn dedupe_resizes(commands: Vec<ClientCommand>) -> Vec<ClientCommand> {
    let mut keep = vec![true; commands.len()];
    let mut seen = std::collections::HashSet::new();
    for (index, command) in commands.iter().enumerate().rev() {
        if let ClientCommand::Resize {
            workspace_id,
            pane_id,
            ..
        } = command
        {
            if !seen.insert((workspace_id.clone(), *pane_id)) {
                keep[index] = false;
            }
        }
    }
    commands
        .into_iter()
        .zip(keep)
        .filter_map(|(command, keep)| keep.then_some(command))
        .collect()
}

impl ClientCommand {
    /// 诊断标签：慢命令日志用它，不把 payload 打进去。
    pub fn tag(&self) -> &'static str {
        match self {
            Self::PaneColours { .. } => "pane_colours",
            Self::Task { .. } => "task",
            Self::Input { .. } => "input",
            Self::Hover { .. } => "hover",
            Self::Resize { .. } => "resize",
            Self::ResizePaneAxis { .. } => "resize_axis",
            Self::ManualPortForward { .. } => "manual_port_forward",
            Self::ManualPortStop { .. } => "manual_port_stop",
            Self::ActivateWorkspace(_) => "activate_workspace",
            Self::CloseWorkspace(_) => "close_workspace",
            Self::AttentionViewed { .. } => "attention_viewed",
            Self::ConfigApply { .. } => "config_apply",
            Self::ConfigApplyTransaction { .. } => "config_tx",
            Self::OpenCandidate { .. } => "open_candidate",
            Self::OpenTarget { .. } => "open_target",
            Self::RenameTab { .. } => "rename_tab",
            Self::RenameWorkspace { .. } => "rename_workspace",
            Self::MoveTab { .. } => "move_tab",
        }
    }
}

fn coalesces(previous: &ClientCommand, next: &ClientCommand) -> bool {
    match (previous, next) {
        (
            ClientCommand::Task {
                workspace_id: previous_workspace,
                task: ClientTask::SwitchTab { .. },
            },
            ClientCommand::Task {
                workspace_id: next_workspace,
                task: ClientTask::SwitchTab { .. },
            },
        ) => previous_workspace == next_workspace,
        (ClientCommand::ActivateWorkspace(_), ClientCommand::ActivateWorkspace(_)) => true,
        (
            ClientCommand::Hover {
                workspace_id: a,
                pane_id: p,
                ..
            },
            ClientCommand::Hover {
                workspace_id: b,
                pane_id: q,
                ..
            },
        ) => a == b && p == q,
        (
            ClientCommand::Resize {
                workspace_id: previous_workspace,
                pane_id: previous_pane,
                ..
            },
            ClientCommand::Resize {
                workspace_id: next_workspace,
                pane_id: next_pane,
                ..
            },
        ) => previous_workspace == next_workspace && previous_pane == next_pane,
        (
            ClientCommand::AttentionViewed {
                workspace_id: previous_workspace,
                pane_id: previous_pane,
            },
            ClientCommand::AttentionViewed {
                workspace_id: next_workspace,
                pane_id: next_pane,
            },
        ) => previous_workspace == next_workspace && previous_pane == next_pane,
        _ => false,
    }
}

fn dispatch(client: &FfiClient, command: ClientCommand) -> i32 {
    match command {
        ClientCommand::PaneColours {
            workspace_id,
            pane_id,
            fg,
            bg,
        } => client.report_workspace_pane_colours(&workspace_id, pane_id, &fg, &bg),
        ClientCommand::Task { workspace_id, task } => workspace_id.map_or_else(
            || client.execute_task(task),
            |workspace_id| client.execute_workspace_task(&workspace_id, task),
        ),
        ClientCommand::Input {
            workspace_id: None,
            pane_id,
            data,
            quiet,
        } => {
            if quiet {
                client.send_input_quiet(pane_id, &data)
            } else {
                client.send_input(pane_id, &data)
            }
        }
        ClientCommand::Hover { .. }
        | ClientCommand::Input {
            workspace_id: Some(_),
            ..
        } => unreachable!("addressed input is submitted by flush"),
        ClientCommand::Resize {
            workspace_id,
            pane_id,
            cols,
            rows,
        } => match (workspace_id, pane_id) {
            (Some(workspace_id), Some(pane_id)) => {
                client.resize_workspace_pane(&workspace_id, pane_id, cols, rows)
            }
            (Some(workspace_id), None) => client.resize_workspace_client(&workspace_id, cols, rows),
            (None, Some(pane_id)) => client.resize_pane(pane_id, cols, rows),
            (None, None) => client.resize_client(cols, rows),
        },
        ClientCommand::ManualPortForward {
            workspace_id,
            target_port,
            allow_lan,
        } => match client.forward_workspace_manual_port(&workspace_id, target_port, allow_lan) {
            Ok(_) => 0,
            Err(_) => -1,
        },
        ClientCommand::ManualPortStop {
            workspace_id,
            target_port,
        } => match client.stop_workspace_manual_port(&workspace_id, target_port) {
            Ok(_) => 0,
            Err(_) => -1,
        },
        ClientCommand::AttentionViewed {
            workspace_id,
            pane_id,
        } => client.workspace_attention_on_became_visible(&workspace_id, pane_id),
        ClientCommand::ResizePaneAxis {
            workspace_id,
            pane_id,
            horizontal,
            size,
        } => {
            let axis = if horizontal {
                crate::frontend::utils::corebridge::ClientResizeAxis::Horizontal
            } else {
                crate::frontend::utils::corebridge::ClientResizeAxis::Vertical
            };
            match workspace_id {
                Some(workspace_id) => {
                    client.resize_workspace_pane_axis(&workspace_id, pane_id, axis, size)
                }
                None => client.resize_pane_axis(pane_id, axis, size),
            }
        }
        ClientCommand::ConfigApply { path, value } => {
            match client.config_apply_path(&path, value) {
                Ok(_) => 0,
                Err(_) => -1,
            }
        }
        ClientCommand::ConfigApplyTransaction { patches } => match client.config_apply(&patches) {
            Ok(_) => 0,
            Err(error) => {
                tracing::error!("settings transaction rejected: {error}");
                -1
            }
        },
        // 打开类命令在 `flush` 里单独处理，为了带上失败原因（这里只回 int）。
        ClientCommand::OpenCandidate { .. } | ClientCommand::OpenTarget { .. } => {
            unreachable!("open commands are dispatched by CommandQueue::flush")
        }
        ClientCommand::RenameTab {
            workspace_id,
            tab_id,
            name,
        } => client.rename_workspace_tab(&workspace_id, tab_id, &name),
        ClientCommand::RenameWorkspace { workspace_id, name } => {
            client.rename_workspace(&workspace_id, &name)
        }
        ClientCommand::MoveTab {
            workspace_id,
            from,
            target,
            before,
        } => client.move_workspace_tab(&workspace_id, from, target, before),
        ClientCommand::ActivateWorkspace(workspace_id) => {
            client.activate_workspace(&workspace_id).map_or(-1, |_| 0)
        }
        ClientCommand::CloseWorkspace(workspace_id) => {
            client.close_workspace(&workspace_id).map_or(-1, |_| 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientCommand, CommandQueue};
    use crate::frontend::utils::corebridge::{ClientTask, FfiClient};

    #[test]
    fn consecutive_switches_keep_only_the_last_target() {
        let mut queue = CommandQueue::default();
        queue.push(ClientCommand::Task {
            workspace_id: None,
            task: ClientTask::SwitchTab { tab_id: 61 },
        });
        queue.push(ClientCommand::Task {
            workspace_id: None,
            task: ClientTask::SwitchTab { tab_id: 0 },
        });

        assert_eq!(queue.len(), 1);
        assert_eq!(
            queue.drain(),
            vec![ClientCommand::Task {
                workspace_id: None,
                task: ClientTask::SwitchTab { tab_id: 0 },
            }]
        );
    }

    #[test]
    fn input_order_is_preserved_and_not_coalesced() {
        let mut queue = CommandQueue::default();
        for byte in *b"abc" {
            queue.push(ClientCommand::Input {
                workspace_id: None,
                pane_id: 7,
                data: vec![byte],
                quiet: false,
            });
        }

        assert_eq!(queue.len(), 3);
        assert_eq!(queue.drain().len(), 3);
    }

    #[test]
    fn resize_coalesces_only_for_the_same_workspace_and_pane() {
        let mut queue = CommandQueue::default();
        queue.push(ClientCommand::Resize {
            workspace_id: Some("one".into()),
            pane_id: Some(7),
            cols: 80,
            rows: 24,
        });
        queue.push(ClientCommand::Resize {
            workspace_id: Some("one".into()),
            pane_id: Some(7),
            cols: 120,
            rows: 40,
        });
        queue.push(ClientCommand::Resize {
            workspace_id: Some("two".into()),
            pane_id: Some(7),
            cols: 100,
            rows: 30,
        });

        assert_eq!(queue.len(), 2);
        assert_eq!(
            queue.drain()[0],
            ClientCommand::Resize {
                workspace_id: Some("one".into()),
                pane_id: Some(7),
                cols: 120,
                rows: 40,
            }
        );
    }

    /// 对照 macOS `CommandQueueTests.testRepeatedVisibilityAcknowledgeForOnePaneCoalesces`：
    /// 同一 pane 的重复“已看”只发一次，不同 pane 不能合并。
    #[test]
    fn repeated_view_marks_coalesce_only_for_the_same_pane() {
        let mut queue = CommandQueue::default();
        for pane_id in [3, 3, 4] {
            queue.push(ClientCommand::AttentionViewed {
                workspace_id: "one".into(),
                pane_id,
            });
        }

        assert_eq!(queue.len(), 2);
        assert_eq!(
            queue.drain(),
            vec![
                ClientCommand::AttentionViewed {
                    workspace_id: "one".into(),
                    pane_id: 3,
                },
                ClientCommand::AttentionViewed {
                    workspace_id: "one".into(),
                    pane_id: 4,
                },
            ]
        );
    }

    /// 打开失败要把 Core 的原因留下来：面板只显示「Core rejected the
    /// operation」的话，用户和 agent 都没法判断是哪个 target 出了问题。
    #[test]
    fn open_failure_keeps_the_core_reason() {
        let client = FfiClient::new_catalog().expect("catalog handle");
        let request: crate::frontend::utils::corebridge::ClientOpenRequest =
            serde_json::from_value(serde_json::json!({
                "candidate": {"kind": "project", "value": {"project_id": "missing-project"}},
                "intent": "attach_only",
            }))
            .expect("open request");
        let mut first = CommandQueue::default();
        first.push(ClientCommand::OpenCandidate {
            request: request.clone(),
        });
        assert_eq!(first.flush(&client).codes, vec![0], "第一次打开要被接受");

        // 同一次打开还没落地：第二次必须被拒，而且原因要能显示出来。
        let mut second = CommandQueue::default();
        second.push(ClientCommand::OpenCandidate { request });
        let report = second.flush(&client);
        assert_eq!(report.codes, vec![-1], "重复打开要被拒绝");
        let reason = report.open_error.expect("失败原因");
        assert!(
            reason.contains("already pending"),
            "原因要具体到「上一个打开还没完成」：{reason}"
        );
    }

    /// 批次里别的命令失败，不是「这次打开失败」。
    ///
    /// archmini 真机：打开还在等 Core 时，一条发往已关闭 pane 的 Input /
    /// Resize 失败，前端把整批都当成打开失败，清掉 `open_pending`，
    /// 于是 Core 完成后的结果永远没人取。
    #[test]
    fn unrelated_failure_is_not_an_open_failure() {
        let client = FfiClient::new_catalog().expect("catalog handle");
        let request: crate::frontend::utils::corebridge::ClientOpenRequest =
            serde_json::from_value(serde_json::json!({
                "candidate": {"kind": "project", "value": {"project_id": "missing-project"}},
                "intent": "attach_only",
            }))
            .expect("open request");
        let mut queue = CommandQueue::default();
        queue.push(ClientCommand::Resize {
            workspace_id: Some("local//missing/shell/".into()),
            pane_id: Some(7),
            cols: 80,
            rows: 24,
        });
        queue.push(ClientCommand::OpenCandidate { request });

        let report = queue.flush(&client);
        assert_eq!(report.codes.len(), 2);
        assert_ne!(report.codes[0], 0, "不存在的 workspace 上 resize 必须失败");
        assert_eq!(report.codes[1], 0, "打开命令本身要被接受");
        assert_eq!(report.open_error, None, "别的命令失败不能算打开失败");
    }

    /// `OpenTarget`（目标配置窗口那条路）失败也要带原因，不能只回 -1。
    #[test]
    fn open_target_failure_keeps_a_reason() {
        let client = FfiClient::new_catalog().expect("catalog handle");
        let request: crate::frontend::utils::corebridge::ClientOpenRequest =
            serde_json::from_value(serde_json::json!({
                "candidate": {"kind": "project", "value": {"project_id": "missing-project"}},
                "intent": "attach_only",
            }))
            .expect("open request");
        let mut first = CommandQueue::default();
        first.push(ClientCommand::OpenCandidate { request });
        assert_eq!(first.flush(&client).codes, vec![0]);

        let mut second = CommandQueue::default();
        second.push(ClientCommand::OpenTarget {
            target: crate::frontend::utils::corebridge::ClientTarget {
                name: "probe".into(),
                runtime: "tmux".into(),
                transport: "local".into(),
                target: None,
                path: "~".into(),
                session: Some("probe".into()),
                socket: None,
                workspace_id: None,
            },
            intent: crate::frontend::utils::corebridge::ClientOpenIntent::AttachOnly,
        });
        let reason = second
            .flush(&client)
            .open_error
            .expect("OpenTarget 失败也要有原因");
        assert!(reason.contains("already pending"), "原因要能显示：{reason}");
    }

    #[test]
    fn flush_dispatches_owned_workspace_batch_and_consumes_it() {
        let client = FfiClient::new_catalog().expect("catalog handle");
        let mut queue = CommandQueue::default();
        queue.push(ClientCommand::Input {
            workspace_id: Some("local//missing/shell/".into()),
            pane_id: 7,
            data: b"x".to_vec(),
            quiet: false,
        });

        let report = queue.flush(&client);

        assert_eq!(report.codes.len(), 1);
        assert_ne!(
            report.codes[0], 0,
            "catalog must reject the missing workspace"
        );
        assert_eq!(report.open_error, None, "输入失败不是打开失败");
        assert!(queue.is_empty());
    }
}
