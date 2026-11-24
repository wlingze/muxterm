//! 布局数学：把 `ClientLayout` 摊成每个 pane 的像素矩形。
//!
//! 纯函数。渲染与 resize 都读同一份结果，避免两个写入者给 pane 算出不同的列数
//! （`SURFACE.md` §3 定律 9b）。

use crate::frontend::utils::corebridge::ClientLayout;

/// 像素矩形，原点在窗口左上角。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn max_width(self) -> f32 {
        self.w.max(0.0)
    }

    pub fn max_height(self) -> f32 {
        self.h.max(0.0)
    }
}

/// 分屏之间留出的拖拽带宽度（定义在纯数学模块里，拖拽状态共用）。
pub use crate::frontend::gpui::model::resize_math::DIVIDER_LENGTH;

/// 前端自己记住的分隔比例（后端还没回显拖动结果时先按它画）。
///
/// 用「分隔条 first 子树最靠边的 pane」识别一个 split：布局树没有稳定 id，
/// 而边缘叶子在结构不变时不会变。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RatioOverride {
    pub first_pane: u32,
    pub horizontal: bool,
    pub ratio: f64,
}

/// 一条可拖动的分隔条。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Divider {
    /// first 子树里最靠近分隔条的叶子 pane（提交 resize 时用它）。
    pub first_pane: u32,
    pub horizontal: bool,
    /// 分隔条本身（命中区，容器坐标）。
    pub rect: Rect,
    /// 被分割节点的完整区域（拖动比例按它计算）。
    pub node: Rect,
    /// 当前实际生效的比例（已套用 override，且与渲染宽度一致）。
    pub ratio: f64,
}

/// `ratio` 是千分比：`ratio/1000` 分给 `first`，其余给 `second`。
pub fn pane_rects(layout: &ClientLayout, area: Rect) -> Vec<(u32, Rect)> {
    pane_rects_with(layout, area, &[])
}

/// 同 [`pane_rects`]，但拖动中的比例优先（不改 Core 的布局树）。
pub fn pane_rects_with(
    layout: &ClientLayout,
    area: Rect,
    overrides: &[RatioOverride],
) -> Vec<(u32, Rect)> {
    let mut out = Vec::new();
    split_layout(layout, area, overrides, &mut out);
    out
}

/// 每个 split 一条分隔条（命中区 = 两段之间的 `DIVIDER_LENGTH`）。
pub fn divider_handles(layout: &ClientLayout, area: Rect) -> Vec<Divider> {
    divider_handles_with(layout, area, &[])
}

pub fn divider_handles_with(
    layout: &ClientLayout,
    area: Rect,
    overrides: &[RatioOverride],
) -> Vec<Divider> {
    let mut out = Vec::new();
    collect_dividers(layout, area, overrides, &mut out);
    out
}

/// 容器坐标的命中测试：分隔条空隙不属于任何 pane（拖 pane 落到这里是新 tab）。
pub fn pane_at(rects: &[(u32, Rect)], x: f32, y: f32) -> Option<u32> {
    rects
        .iter()
        .find(|(_, rect)| x >= rect.x && x < rect.x + rect.w && y >= rect.y && y < rect.y + rect.h)
        .map(|(pane, _)| *pane)
}

/// 子树最靠分隔条的叶子：一直走 `second`（Swift `edgePaneID` 同构）。
fn edge_pane_id(layout: &ClientLayout) -> u32 {
    match layout {
        ClientLayout::Leaf { pane_id } => *pane_id,
        ClientLayout::Split { second, .. } => edge_pane_id(second),
    }
}

fn override_ratio(first_pane: u32, horizontal: bool, overrides: &[RatioOverride]) -> Option<f64> {
    overrides
        .iter()
        .rev()
        .find(|item| item.first_pane == first_pane && item.horizontal == horizontal)
        .map(|item| item.ratio.clamp(0.0, 1.0))
}

fn split_pixels(
    ratio: u32,
    horizontal: bool,
    first_pane: u32,
    area: Rect,
    overrides: &[RatioOverride],
) -> (f32, f32, f64) {
    // ratio 是千分比；返回（可用长度，first 长度，渲染比例）。
    let ratio = override_ratio(first_pane, horizontal, overrides)
        .unwrap_or(f64::from(ratio.min(1000)) / 1000.0);
    let (total, ratio) = if horizontal {
        (area.w, ratio)
    } else {
        (area.h, ratio)
    };
    let usable = (total - DIVIDER_LENGTH).max(1.0);
    let first = (usable * ratio as f32).round().clamp(1.0, usable);
    let rendered = f64::from(first / usable);
    (usable, first, rendered)
}

fn split_layout(
    layout: &ClientLayout,
    area: Rect,
    overrides: &[RatioOverride],
    out: &mut Vec<(u32, Rect)>,
) {
    match layout {
        ClientLayout::Leaf { pane_id } => out.push((*pane_id, area)),
        ClientLayout::Split {
            horizontal,
            ratio,
            first,
            second,
        } => {
            let first_pane = edge_pane_id(first);
            let (usable, extent, _) =
                split_pixels(*ratio, *horizontal, first_pane, area, overrides);
            if *horizontal {
                split_layout(
                    first,
                    Rect::new(area.x, area.y, extent, area.h),
                    overrides,
                    out,
                );
                split_layout(
                    second,
                    Rect::new(
                        area.x + extent + DIVIDER_LENGTH,
                        area.y,
                        (usable - extent).max(0.0),
                        area.h,
                    ),
                    overrides,
                    out,
                );
            } else {
                split_layout(
                    first,
                    Rect::new(area.x, area.y, area.w, extent),
                    overrides,
                    out,
                );
                split_layout(
                    second,
                    Rect::new(
                        area.x,
                        area.y + extent + DIVIDER_LENGTH,
                        area.w,
                        (usable - extent).max(0.0),
                    ),
                    overrides,
                    out,
                );
            }
        }
    }
}

fn collect_dividers(
    layout: &ClientLayout,
    area: Rect,
    overrides: &[RatioOverride],
    out: &mut Vec<Divider>,
) {
    let ClientLayout::Split {
        horizontal,
        ratio,
        first,
        second,
    } = layout
    else {
        return;
    };
    let first_pane = edge_pane_id(first);
    let (usable, extent, rendered) = split_pixels(*ratio, *horizontal, first_pane, area, overrides);
    let divider = if *horizontal {
        Divider {
            first_pane,
            horizontal: true,
            rect: Rect::new(area.x + extent, area.y, DIVIDER_LENGTH, area.h),
            node: area,
            ratio: rendered,
        }
    } else {
        Divider {
            first_pane,
            horizontal: false,
            rect: Rect::new(area.x, area.y + extent, area.w, DIVIDER_LENGTH),
            node: area,
            ratio: rendered,
        }
    };
    out.push(divider);
    if *horizontal {
        collect_dividers(
            first,
            Rect::new(area.x, area.y, extent, area.h),
            overrides,
            out,
        );
        collect_dividers(
            second,
            Rect::new(
                area.x + extent + DIVIDER_LENGTH,
                area.y,
                (usable - extent).max(0.0),
                area.h,
            ),
            overrides,
            out,
        );
    } else {
        collect_dividers(
            first,
            Rect::new(area.x, area.y, area.w, extent),
            overrides,
            out,
        );
        collect_dividers(
            second,
            Rect::new(
                area.x,
                area.y + extent + DIVIDER_LENGTH,
                area.w,
                (usable - extent).max(0.0),
            ),
            overrides,
            out,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(pane_id: u32) -> ClientLayout {
        ClientLayout::Leaf { pane_id }
    }

    fn split(
        horizontal: bool,
        ratio: u32,
        first: ClientLayout,
        second: ClientLayout,
    ) -> ClientLayout {
        ClientLayout::Split {
            horizontal,
            ratio,
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    #[test]
    fn leaf_fills_area() {
        let rects = pane_rects(&leaf(1), Rect::new(0.0, 0.0, 800.0, 600.0));
        assert_eq!(rects, vec![(1, Rect::new(0.0, 0.0, 800.0, 600.0))]);
    }

    /// 左右分屏：扣掉 6pt 拖拽带后按比例分，两段之间留 `DIVIDER_LENGTH`。
    #[test]
    fn horizontal_split_divides_width() {
        let layout = split(true, 500, leaf(1), leaf(2));
        let rects = pane_rects(&layout, Rect::new(10.0, 0.0, 800.0, 600.0));
        // 可用 794，各 397。
        assert_eq!(rects[0], (1, Rect::new(10.0, 0.0, 397.0, 600.0)));
        assert_eq!(
            rects[1],
            (
                2,
                Rect::new(10.0 + 397.0 + DIVIDER_LENGTH, 0.0, 397.0, 600.0)
            )
        );
    }

    /// 上下分屏同样留一条水平拖拽带。
    #[test]
    fn vertical_split_divides_height() {
        let layout = split(false, 250, leaf(1), leaf(2));
        let rects = pane_rects(&layout, Rect::new(0.0, 0.0, 800.0, 600.0));
        // 可用 594，first = 148.5 → round 149，second = 445。
        assert_eq!(rects[0], (1, Rect::new(0.0, 0.0, 800.0, 149.0)));
        assert_eq!(
            rects[1],
            (2, Rect::new(0.0, 149.0 + DIVIDER_LENGTH, 800.0, 445.0))
        );
    }

    #[test]
    fn nested_split_keeps_children_inside_parent() {
        let layout = split(true, 500, leaf(1), split(false, 500, leaf(2), leaf(3)));
        let rects = pane_rects(&layout, Rect::new(0.0, 0.0, 800.0, 600.0));
        assert_eq!(rects.len(), 3);
        // 右半边：x = 397 + 6 = 403，宽 397；高度按 594 平分（297 / 297）。
        assert_eq!(rects[1].1, Rect::new(403.0, 0.0, 397.0, 297.0));
        assert_eq!(
            rects[2].1,
            Rect::new(403.0, 297.0 + DIVIDER_LENGTH, 397.0, 297.0)
        );
    }

    #[test]
    fn ratio_is_clamped_to_full_range() {
        let layout = split(true, 2000, leaf(1), leaf(2));
        let rects = pane_rects(&layout, Rect::new(0.0, 0.0, 100.0, 100.0));
        assert_eq!(rects[0].1.w, 94.0);
        assert_eq!(rects[1].1.w, 0.0);
    }

    /// 拖动预览：只有被拖的那个 split 换比例，其它 split 不动。
    #[test]
    fn ratio_override_moves_only_its_own_split() {
        let layout = split(true, 500, split(false, 500, leaf(1), leaf(2)), leaf(3));
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let overrides = [RatioOverride {
            first_pane: 2,
            horizontal: true,
            ratio: 0.75,
        }];
        let rects = pane_rects_with(&layout, area, &overrides);
        // 根 split（first 边缘叶子 = 2）宽度 0.75 × 794 ≈ 596。
        assert_eq!(rects[0].1.w, 596.0);
        assert_eq!(rects[2].1.x, 596.0 + DIVIDER_LENGTH);
        // 上下 split 没有 override，仍然各半：可用 594 → 297。
        assert_eq!(rects[0].1.h, 297.0);
        assert_eq!(rects[1].1.h, 297.0);
    }

    /// 分隔条命中区正好盖住两段之间 6pt 的空隙，居中于分隔线。
    #[test]
    fn each_split_gets_one_divider_covering_the_gap() {
        let layout = split(true, 500, leaf(1), leaf(2));
        let area = Rect::new(10.0, 0.0, 800.0, 600.0);
        let dividers = divider_handles(&layout, area);
        assert_eq!(dividers.len(), 1);
        assert_eq!(dividers[0].first_pane, 1);
        assert!(dividers[0].horizontal);
        assert_eq!(
            dividers[0].rect,
            Rect::new(10.0 + 397.0, 0.0, DIVIDER_LENGTH, 600.0)
        );
        assert_eq!(dividers[0].node, area);
    }

    /// 嵌套：每个 split 都有自己的分隔条，边缘叶子识别正确（拿右边/下边那个）。
    #[test]
    fn nested_splits_expose_one_divider_each() {
        let layout = split(true, 500, leaf(1), split(false, 500, leaf(2), leaf(3)));
        let area = Rect::new(0.0, 0.0, 800.0, 600.0);
        let dividers = divider_handles(&layout, area);
        assert_eq!(dividers.len(), 2);
        assert_eq!(
            dividers[0].first_pane, 1,
            "根 split 的 first 子树就是左边 pane"
        );
        assert!(dividers[0].horizontal);
        assert_eq!(
            dividers[1].first_pane, 2,
            "上下 split 的 first 子树就是上面那个"
        );
        assert!(!dividers[1].horizontal);
        assert_eq!(dividers[1].rect.y, 297.0);
    }

    /// 命中测试不把分隔条空隙算进任何 pane。
    #[test]
    fn pane_hit_testing_skips_the_divider_gap() {
        let rects = vec![
            (1, Rect::new(0.0, 0.0, 100.0, 100.0)),
            (2, Rect::new(106.0, 0.0, 100.0, 100.0)),
        ];
        assert_eq!(pane_at(&rects, 50.0, 50.0), Some(1));
        assert_eq!(pane_at(&rects, 106.0, 50.0), Some(2));
        assert_eq!(pane_at(&rects, 103.0, 50.0), None, "6pt 空隙不是 pane");
        assert_eq!(pane_at(&rects, 250.0, 50.0), None);
    }
}
