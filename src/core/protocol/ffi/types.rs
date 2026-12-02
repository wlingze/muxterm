//! C 友好类型（`#[repr(C)]`）。
//!
//! 与 `docs/ARCHITECTURE-PLAN.md` §1.5 对齐。

use std::os::raw::c_char;

// ── StateChange.type_ ──────────────────────────────────────
pub const STATE_PANE_OUTPUT: u32 = 0;
pub const STATE_TAB_ADDED: u32 = 1;
pub const STATE_TAB_CLOSED: u32 = 2;
pub const STATE_LAYOUT_CHANGED: u32 = 3;
pub const STATE_PANE_ADDED: u32 = 4;
pub const STATE_PANE_CLOSED: u32 = 5;
pub const STATE_ACTIVE_TAB_CHANGED: u32 = 6;
pub const STATE_ACTIVE_PANE_CHANGED: u32 = 7;
pub const STATE_TAB_RENAMED: u32 = 8;
pub const STATE_PANE_RESIZED: u32 = 9;
pub const STATE_BACKEND_STATUS: u32 = 10;
pub const STATE_STATUS_SUBSCRIPTION: u32 = 11;
pub const STATE_WORKSPACE_RENAMED: u32 = 12;
pub const STATE_POOL_CHANGED: u32 = 13;
/// Pane snapshot replacement (not an incremental PaneOutput).
pub const STATE_PANE_SNAPSHOT: u32 = 14;
/// Runtime-neutral agent lifecycle change (not an incremental PaneOutput).
pub const STATE_PANE_AGENT_CHANGED: u32 = 15;
/// 异步 mutation（NewTab/SplitPane）的最终 settlement：data 携带
/// `{"operation_id":..,"kind":..,"result":..}` JSON。
pub const STATE_MUTATION_SETTLED: u32 = 16;
/// Attach-before pane history as newline-separated rows (not a VT dump).
pub const STATE_PANE_HISTORY: u32 = 17;
/// Authoritative tab order changed; consumers should refresh tab metadata.
pub const STATE_TAB_ORDER_CHANGED: u32 = 18;
/// Complete terminal frame that replaces the current screen without resetting
/// the native terminal scrollback. This is distinct from incremental output.
pub const STATE_PANE_FRAME: u32 = 19;
/// Pane title changed; `name` contains the owned title for this poll batch.
pub const STATE_PANE_TITLE_CHANGED: u32 = 20;
/// Pane app asked to write the local clipboard (OSC 52); `data` is UTF-8 text.
pub const STATE_CLIPBOARD_WRITE: u32 = 21;
pub const STATE_OTHER: u32 = 99;

// ── BackendStatus 编码到 CStateChange.pane_id ──────────────
pub const BACKEND_STATUS_DISCONNECTED: u32 = 0;
pub const BACKEND_STATUS_CONNECTING: u32 = 1;
pub const BACKEND_STATUS_CONNECTED: u32 = 2;
pub const BACKEND_STATUS_ERROR: u32 = 3;
pub const BACKEND_STATUS_EXITED: u32 = 4;

// ── Task.type_ ─────────────────────────────────────────────
pub const TASK_SPLIT_PANE: u32 = 0;
pub const TASK_NEW_TAB: u32 = 1;
pub const TASK_SWITCH_TAB: u32 = 2;
pub const TASK_CLOSE_PANE: u32 = 3;
pub const TASK_CLOSE_TAB: u32 = 4;
pub const TASK_NEXT_PANE: u32 = 5;
pub const TASK_PREV_PANE: u32 = 6;
pub const TASK_SHUTDOWN: u32 = 7;
pub const TASK_SWITCH_PANE: u32 = 8;
pub const TASK_DETACH: u32 = 9;
pub const TASK_TOGGLE_PANE_FULLSCREEN: u32 = 10;
pub const TASK_MOVE_TAB: u32 = 11;
/// ABI compatibility for pre-workspace macOS builds.
pub const TASK_MOVE_WINDOW: u32 = TASK_MOVE_TAB;
pub const TASK_BREAK_PANE: u32 = 12;
pub const TASK_REFRESH_TABS: u32 = 13;
pub const TASK_RENAME_TAB: u32 = 14;
pub const TASK_RENAME_WORKSPACE: u32 = 15;
pub const TASK_REQUEST_PANE_SNAPSHOT: u32 = 16;
/// target_tab = 行数；dir 0 向上、1 向下；name 可选 "column,row,modifiers"。
pub const TASK_SCROLL_PANE: u32 = 17;
/// target_pane = 源 pane；target_tab = 目标 tab。
pub const TASK_JOIN_PANE: u32 = 18;
/// target_pane = 源 pane；target_tab 字段复用为另一个 pane id。
pub const TASK_SWAP_PANE: u32 = 19;
/// target_tab = 目标 tab。
pub const TASK_CYCLE_LAYOUT: u32 = 20;

// ── Split dir / layout node ────────────────────────────────
pub const DIR_HORIZONTAL: u32 = 0;
pub const DIR_VERTICAL: u32 = 1;
pub const TAB_MOVE_BEFORE: u32 = 0;
pub const TAB_MOVE_AFTER: u32 = 1;

pub const LAYOUT_LEAF: u32 = 0;
pub const LAYOUT_SPLIT_H: u32 = 1;
pub const LAYOUT_SPLIT_V: u32 = 2;

/// 状态变更事件（核心 → 平台）。
///
/// `data` / `name` 指向由 [`crate::protocol::ffi::api::MuxtermHandle`] 持有的缓冲，
/// 在下一次 `muxterm_poll_events` / `muxterm_free` 前有效。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CStateChange {
    pub type_: u32,
    pub pane_id: u32,
    pub tab_id: u32,
    pub window_id: u32,
    pub data: *const u8,
    pub data_len: usize,
    pub name: *const c_char,
}

/// 带 WorkspaceId 的状态变更事件（`muxterm_poll_workspace_events`）。
///
/// `workspace_id` 指向 handle 持有的 CString（下一次 poll/free 前有效）；
/// `event` 与 `CStateChange` 布局完全一致（`window_id` 继续为 0）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CWorkspaceStateChange {
    pub workspace_id: *const c_char,
    pub event: CStateChange,
}

/// 平台 → 核心的任务描述。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CTask {
    pub type_: u32,
    pub target_pane: u32,
    pub target_tab: u32,
    pub dir: u32,
    pub name: *const c_char,
}

/// Tab 快照。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CTab {
    pub id: u32,
    pub name: *const c_char,
    pub is_active: u8,
}

/// Pane 快照。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CPane {
    pub id: u32,
    pub cols: u16,
    pub rows: u16,
    pub title: *const c_char,
    pub is_active: u8,
}

/// 布局树节点（二叉）。
///
/// `first` / `second` 指向由 handle 持有的节点缓冲。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CLayoutNode {
    pub type_: u32,
    pub pane_id: u32,
    pub ratio: u32,
    pub first: *const CLayoutNode,
    pub second: *const CLayoutNode,
}

impl Default for CStateChange {
    fn default() -> Self {
        Self {
            type_: STATE_OTHER,
            pane_id: 0,
            tab_id: 0,
            window_id: 0,
            data: std::ptr::null(),
            data_len: 0,
            name: std::ptr::null(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_state_change_discriminants_are_stable_and_unique() {
        assert_eq!(
            [
                STATE_PANE_SNAPSHOT,
                STATE_PANE_AGENT_CHANGED,
                STATE_MUTATION_SETTLED,
                STATE_PANE_HISTORY,
                STATE_TAB_ORDER_CHANGED,
                STATE_PANE_FRAME,
            ],
            [14, 15, 16, 17, 18, 19]
        );
    }
}
