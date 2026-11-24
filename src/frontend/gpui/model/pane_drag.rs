//! Pane 拖拽的纯状态：分隔条拖动与标题条拖动。
//!
//! 对照 macOS `UI/PaneLayout.swift`：
//! - `SplitContainerView` 拖动时只改本地比例，松手才提交 first 子树的长度；
//! - 标题条拖动 5pt 之后才算「拖动」，落到别的 pane 上交换，落到空白处
//!   移去新 tab，落回自己取消。
//!
//! 这里只放数值与状态迁移，渲染与 Core 调用留在 chrome / state。

use super::resize_math::{character_count, ratio_after_drag, DIVIDER_LENGTH};

/// 标题条拖动超过这个距离才变成「移动 pane」。
pub const PANE_DRAG_THRESHOLD: f32 = 4.0;

/// 正在拖动的分隔条。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneResizeDrag {
    /// 分隔条左侧/上侧子树最靠近分隔条的叶子 pane（提交时用它）。
    pub first_pane: u32,
    /// true = 左右分割（拖动改变宽度）。
    pub horizontal: bool,
    /// 起始指针位置（沿拖动轴的窗口坐标）。
    pub start_position: f64,
    /// 起始比例（0..1）。
    pub start_ratio: f64,
    /// 被分割节点的总长度（像素，包含分隔条本身）。
    pub node_length: f64,
    /// 当前预览比例。
    pub ratio: f64,
}

impl PaneResizeDrag {
    pub fn new(
        first_pane: u32,
        horizontal: bool,
        start_position: f64,
        start_ratio: f64,
        node_length: f64,
    ) -> Self {
        Self {
            first_pane,
            horizontal,
            start_position,
            start_ratio,
            node_length,
            ratio: start_ratio,
        }
    }

    /// 指针移动：更新预览比例。返回比例是否真的变了。
    pub fn drag_to(&mut self, position: f64) -> bool {
        let next = ratio_after_drag(
            self.start_ratio,
            position - self.start_position,
            self.node_length,
            f64::from(DIVIDER_LENGTH),
        );
        if (next - self.ratio).abs() < f64::EPSILON {
            return false;
        }
        self.ratio = next;
        true
    }

    /// 松手时 first 子树的像素长度（扣掉分隔条后按比例分）。
    pub fn first_extent(&self) -> f64 {
        let usable = (self.node_length - f64::from(DIVIDER_LENGTH)).max(0.0);
        usable * self.ratio
    }

    /// 松手时提交给 Core 的字符格数。单位与 `cell_pixels` 必须一致。
    pub fn size_in_cells(&self, cell_pixels: f64) -> Option<u16> {
        character_count(self.first_extent(), cell_pixels.round() as i32)
    }
}

/// 正在拖动的 pane（从标题条开始）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneDrag {
    pub source: u32,
    pub start: (f32, f32),
    /// 指针下的 pane；`None` = 分隔条/空白，松手会移去新 tab。
    pub hovered: Option<u32>,
    /// 是否已经超过拖动阈值。
    pub moved: bool,
}

impl PaneDrag {
    pub fn new(source: u32, position: (f32, f32)) -> Self {
        Self {
            source,
            start: position,
            hovered: Some(source),
            moved: false,
        }
    }

    /// 指针移动：更新目标 pane；超过阈值后锁定为「拖动中」。
    pub fn update(&mut self, position: (f32, f32), hovered: Option<u32>) -> bool {
        let dx = position.0 - self.start.0;
        let dy = position.1 - self.start.1;
        if !self.moved && (dx * dx + dy * dy).sqrt() >= PANE_DRAG_THRESHOLD {
            self.moved = true;
        }
        if self.hovered == hovered {
            return false;
        }
        self.hovered = hovered;
        true
    }

    /// 松手结果；没拖动时是 `None`（只是点击标题条）。
    pub fn drop_action(&self) -> Option<super::layout_projection::DragAction> {
        self.moved
            .then(|| super::layout_projection::drag_action(self.source, self.hovered))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::gpui::model::layout_projection::DragAction;

    const ACCURACY: f64 = 1e-6;

    #[test]
    fn resize_drag_moves_the_ratio_and_keeps_the_divider_out_of_it() {
        let mut drag = PaneResizeDrag::new(7, true, 100.0, 0.5, 1000.0);
        assert!(drag.drag_to(200.0));
        // usable = 994；起始 497，+100 → 597。
        assert!((drag.ratio - 597.0 / 994.0).abs() < ACCURACY);
        assert!((drag.first_extent() - 597.0).abs() < ACCURACY);
        // 格子宽 12pt：597 / 12 = 49.75 → 49 列。
        assert_eq!(drag.size_in_cells(12.0), Some(49));
    }

    #[test]
    fn resize_drag_is_clamped_and_never_sends_a_degenerate_width() {
        let mut drag = PaneResizeDrag::new(3, false, 0.0, 0.5, 600.0);
        drag.drag_to(-10_000.0);
        assert!((drag.ratio - 0.05).abs() < ACCURACY);
        assert_eq!(drag.size_in_cells(20.0), None, "1 格不提交");
    }

    #[test]
    fn tiny_moves_do_not_mark_the_pane_as_dragged() {
        let mut drag = PaneDrag::new(1, (10.0, 10.0));
        drag.update((12.0, 12.0), Some(1));
        assert!(!drag.moved);
        assert_eq!(drag.drop_action(), None);
        drag.update((20.0, 10.0), Some(2));
        assert!(drag.moved);
        assert_eq!(drag.drop_action(), Some(DragAction::Swap(2)));
    }

    #[test]
    fn dropping_on_the_source_cancels_and_dropping_on_the_gap_moves_to_a_new_tab() {
        let mut drag = PaneDrag::new(4, (0.0, 0.0));
        drag.update((30.0, 0.0), Some(4));
        assert_eq!(drag.drop_action(), Some(DragAction::Cancel));
        drag.update((30.0, 0.0), None);
        assert_eq!(drag.drop_action(), Some(DragAction::MoveToNewTab));
    }
}
