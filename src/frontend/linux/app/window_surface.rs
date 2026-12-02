//! PaneSurface baseline seeding and deferred render-mailbox projection.

use crate::protocol::WorkspaceId;

use super::{ClientEventKind, PaneSurface, UiState};

/// 把 core 里已就绪的 attach 快照播种进尚未播种的 VTE。
///
/// 窗口 present/realize 前 feed 会被 VTE 丢弃（白屏），所以只在 widget
/// 已 realized 时播种；未 realized 的 pane 保持 unseeded，等布局挂载后
/// 由下一次 refresh_ui / sync_pane_outputs 补种。
pub(super) fn seed_unseeded_pane(
    s: &mut UiState,
    view: &std::rc::Rc<PaneSurface>,
    pane_id: u32,
    cols: u16,
    rows: u16,
) {
    let wid = s.active_ws_id();
    seed_unseeded_pane_for(s, &wid, view, pane_id, cols, rows);
}

/// VTE 只有在 realize 且二维分配都有效时才能可靠接收首帧。
pub(super) fn surface_allocation_is_seedable(realized: bool, width: i32, height: i32) -> bool {
    realized && width > 0 && height > 0
}

pub(super) fn seed_unseeded_pane_for(
    s: &mut UiState,
    wid: &WorkspaceId,
    view: &std::rc::Rc<PaneSurface>,
    pane_id: u32,
    cols: u16,
    rows: u16,
) {
    if view.is_seeded() || !view.can_paint_surface() {
        if view.is_seeded() && view.can_paint_surface() {
            view.flush_deferred_history();
            view.flush_deferred_feed();
        }
        return;
    }
    let workspace_key = wid.as_str();
    let bytes = s.view_store.take_pane_baseline(&workspace_key, pane_id);
    if let Some(bytes) = bytes {
        // 历史必须先进入尚未播种的 Surface。VTE feed 是异步的，首帧后
        // 立刻回放历史会读到旧屏，再用旧屏覆盖权威光标与输入框。
        let events = s
            .view_store
            .take_pane_render_events(&workspace_key, pane_id);
        for event in &events {
            if event.kind() == ClientEventKind::PaneHistory {
                view.prepend_history(&event.data);
            }
        }
        tracing::trace!(
            target: "muxterm::surface",
            pane = pane_id,
            bytes = bytes.len(),
            "surface baseline seed from current-generation frame"
        );
        view.seed_raw(&bytes, cols, rows);
        s.snapshot_seeded_this_batch.insert(pane_id);
        for event in events {
            match event.kind() {
                ClientEventKind::PaneFrame => view.feed_full(&event.data),
                ClientEventKind::PaneOutput => view.feed_output(&event.data),
                _ => {}
            }
        }
    } else {
        tracing::trace!(
            target: "muxterm::surface",
            pane = pane_id,
            "pane view awaiting authoritative baseline"
        );
    }
}

/// Flush render events retained while a pane had no realized Surface.
pub(super) fn drain_view_store_render_events(
    s: &mut UiState,
    wid: &WorkspaceId,
    view: &std::rc::Rc<PaneSurface>,
    pane_id: u32,
) {
    let workspace_key = wid.as_str();
    for event in s
        .view_store
        .take_pane_render_events(&workspace_key, pane_id)
    {
        match event.kind() {
            ClientEventKind::PaneHistory => view.prepend_history(&event.data),
            ClientEventKind::PaneFrame | ClientEventKind::PaneSnapshot => {
                view.feed_full(&event.data)
            }
            ClientEventKind::PaneOutput => view.feed_output(&event.data),
            // GTK 前端自己解析 `feed_output` 里的 OSC 52（`pane_input_state`），
            // Core 单独上报的剪贴板事件在这里不重复写，免得两路抢写。
            ClientEventKind::ClipboardWrite => {}
            ClientEventKind::PaneClosed
            | ClientEventKind::PaneResized
            | ClientEventKind::Other(_) => {}
        }
    }
    view.flush_deferred_history();
    view.flush_deferred_feed();
}
