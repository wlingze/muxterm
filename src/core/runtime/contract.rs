//! Runtime instance contract shared by Core and runtime implementations.
//!
//! Core owns the behavior of one attached Runtime instance.  Implementations
//! depend on this contract instead of leaking wire types into Workspace.

use crate::protocol::state::{BackendStatus, State};
use crate::protocol::task::{Task, TaskOutcome};
use crate::protocol::{PaneId, WorkspaceId};
use async_trait::async_trait;

use super::{RuntimeBatch, RuntimeCapability, RuntimeError, RuntimeResult};

/// Runtime-facing fields needed to construct or reopen one instance.
///
/// Product-only fields such as provenance and templates stay in Core's
/// `WorkspaceSpec`; Core converts explicitly at the provider boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSpec {
    pub transport: String,
    pub alias: Option<String>,
    pub session: String,
    pub runtime: String,
    pub path: String,
    pub socket: Option<String>,
    pub create: bool,
    pub scrollback_lines: u32,
}

/// A git checkout known to a Runtime-native worktree API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: String,
    pub repo_root: String,
    /// Workspace opened for this checkout, when the Runtime reports one.
    pub open_workspace: Option<WorkspaceId>,
    /// Whether this is a linked worktree (`false` means the main checkout).
    pub linked: bool,
}

/// Product-neutral request for a Runtime-native worktree operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeCreateSpec {
    pub branch: String,
    pub path: String,
    pub base: Option<String>,
    pub label: Option<String>,
}

/// Behavior of one connected Runtime instance.
#[async_trait]
pub trait Runtime: State + Send {
    /// Test-only type erasure for integration harnesses.
    #[cfg(feature = "test-harness")]
    fn as_any(&self) -> &dyn std::any::Any;

    /// Establish the Runtime connection.
    async fn connect(&mut self) -> RuntimeResult<()>;

    /// Execute one product task synchronously.
    fn execute(&mut self, task: &Task) -> RuntimeResult<TaskOutcome>;

    /// 提交交互输入。`false` 表示队列已满：调用方保留输入稍后重试。
    /// hover 只表示无按键的鼠标移动，不能当作键盘或点击合并。
    fn try_queue_input(&mut self, pane: PaneId, data: &[u8], _hover: bool) -> RuntimeResult<bool> {
        match self.execute(&Task::WriteRaw {
            target: pane,
            data: data.to_vec(),
        })? {
            TaskOutcome::Rejected { reason } => Err(RuntimeError::message(reason)),
            _ => Ok(true),
        }
    }

    /// Non-blocking drain into the three product lanes.
    ///
    /// Runtime implementations own wire parsing and must deliver a
    /// lane-separated batch. Legacy `StateChange` conversion belongs outside
    /// this contract, at compatibility boundaries such as FFI.
    fn drain_events(&mut self, out: &mut RuntimeBatch);

    /// Convenience alias for the state status.
    fn runtime_status(&self) -> BackendStatus {
        self.status()
    }

    /// Capabilities actually provided by this Runtime instance.
    fn support(&self) -> &'static [RuntimeCapability] {
        &[]
    }

    /// 启动非阻塞更新；平台不接触 runtime 的安装命令。
    fn start_update(&mut self) -> RuntimeResult<()> {
        Err(RuntimeError::Unsupported {
            operation: "RuntimeUpdate",
        })
    }

    fn update_status(&self) -> Option<super::update::RuntimeUpdateStatus> {
        None
    }

    /// List checkouts through a Runtime-native worktree API.
    fn list_worktrees(&self) -> RuntimeResult<Vec<WorktreeInfo>> {
        Err(RuntimeError::Unsupported {
            operation: "WorktreeList",
        })
    }

    /// Create a checkout and return the Runtime-facing workspace spec.
    fn create_worktree_spec(&self, _spec: &WorktreeCreateSpec) -> RuntimeResult<RuntimeSpec> {
        Err(RuntimeError::Unsupported {
            operation: "WorktreeCreate",
        })
    }

    /// Open an existing checkout and return the Runtime-facing workspace spec.
    fn open_worktree_spec(&self, _path: &str) -> RuntimeResult<RuntimeSpec> {
        Err(RuntimeError::Unsupported {
            operation: "WorktreeOpen",
        })
    }

    /// Whether the Runtime has an active status-bar subscription.
    fn status_subscriptions_active(&self) -> bool {
        false
    }

    /// Notify the Runtime that its Workspace is foreground/background.
    fn set_foreground(&mut self, _foreground: bool) {}

    /// Current `(down, up)` byte counters.
    fn traffic_bytes(&self) -> (u64, u64) {
        (0, 0)
    }

    /// Opaque diagnostics for FFI / E2E probes. Default is none.
    fn diagnostics(&self, pane: PaneId) -> Option<serde_json::Value> {
        let _ = pane;
        None
    }

    /// Shut down the Runtime and release its resources.
    async fn shutdown(&mut self) -> RuntimeResult<()>;

    /// Pane 根进程（shell）pid，用于把本机监听端口归属到 pane。
    ///
    /// 只对跑在本机的 Runtime 有意义：远端 transport 的 pid 是远端进程，
    /// 本机 `lsof` 看不到，默认返回空。返回值必须廉价（读缓存，不做网络请求）。
    fn pane_process_roots(&self) -> Vec<(PaneId, crate::protocol::TabId, u32)> {
        Vec::new()
    }

    /// 查询或更改此连接身份的会话剪贴板授权。默认不授权。
    fn session_clipboard_permission(&mut self, _change: Option<bool>) -> bool {
        false
    }

    /// 只有可见且有焦点的 GUI 才提供实际 viewport；None 释放接收端。
    /// 返回的是前台客户端的副作用，不含 pane 身份，也不进入输出历史。
    fn poll_session_clipboard(
        &mut self,
        _viewport: Option<(u16, u16)>,
    ) -> RuntimeResult<Option<String>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_spec_keeps_runtime_boundary_fields_only() {
        let spec = RuntimeSpec {
            transport: "ssh".into(),
            alias: Some("dev".into()),
            session: "demo".into(),
            runtime: "tmux".into(),
            path: "/srv/project".into(),
            socket: Some("muxterm-test-runtime".into()),
            create: true,
            scrollback_lines: 512,
        };
        assert_eq!(spec.transport, "ssh");
        assert_eq!(spec.alias.as_deref(), Some("dev"));
        assert!(spec.create);
        assert_eq!(spec.scrollback_lines, 512);
    }
}
