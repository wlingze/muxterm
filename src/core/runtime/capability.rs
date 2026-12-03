//! Runtime capability contract.
//!
//! Capabilities describe what one Runtime instance can do.  They are kept
//! separate from the Runtime trait so resolver and frontend-facing support
//! views do not need to depend on a concrete runtime implementation.

/// A capability provided by a Runtime instance.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuntimeCapability {
    /// shutdown/关窗后远端还在，能再 attach。
    PersistDetach,
    /// 能更新运行时并通过非破坏性交接重新连接。
    RuntimeUpdate,
    /// 连接前能列出可 open 的候选。
    Discover,
    /// `NewTab` / `SwitchTab` 有意义。
    MultiTab,
    /// `SplitPane` 有意义。
    SplitPane,
    /// Runtime can zoom one pane and restore its tab layout.
    PaneZoom,
    /// Runtime 的全部 pane 共享一个 client viewport。
    SharedClientResize,
    /// Runtime 自己维护 split 树：分隔条拖动必须提交绝对轴向尺寸
    /// （`Task::ResizePaneAxis`），否则前端比例只能活到下次布局刷新。
    SplitResize,
    /// Runtime 持有终端历史，滚动通过 ScrollPane 返回权威画面。
    ServerScroll,
    /// 允许用户按连接身份授权接收会话级应用剪贴板。
    SessionClipboard,
    /// 能列出当前仓库的 checkout。
    WorktreeList,
    /// 能建 checkout 并打开成新 Workspace。
    WorktreeCreate,
    /// 能打开已有 checkout。
    WorktreeOpen,
    /// 能 `git worktree remove`（不删分支）。
    WorktreeRemove,
}
