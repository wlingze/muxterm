//! Pane 布局交互：分隔条拖动改比例，标题条拖动交换 pane。
//!
//! 两个交互都遵守同一条规则：拖动过程中只改前端状态（预览），松手才写
//! Core。分隔条提交走 `ResizePaneAxis`（只有自己维护布局树的后端需要），
//! 标题条提交走 `SwapPane` / `BreakPane`。

use super::GpuiApp;
use crate::frontend::command_queue::ClientCommand;
use crate::frontend::gpui::chrome::pane_grid::{self, Divider, RatioOverride, Rect};
use crate::frontend::gpui::model::layout_projection::DragAction;
use crate::frontend::gpui::model::pane_drag::{PaneDrag, PaneResizeDrag};
use crate::frontend::gpui::theme::Theme;
use crate::frontend::utils::corebridge::{ClientLayout, ClientRuntimeCapability, ClientTask};
use gpui::{div, prelude::*, px, AnyElement, Context, CursorStyle, MouseButton};

impl GpuiApp {
    /// 每帧记录 pane 网格的窗口原点与矩形，供拖动命中测试使用。
    pub(crate) fn remember_pane_grid(
        &mut self,
        origin: (f32, f32),
        area: Rect,
        rects: &[(u32, Rect)],
    ) {
        self.pane_grid_origin = origin;
        self.pane_grid_area = area;
        self.pane_grid_rects.clear();
        self.pane_grid_rects.extend_from_slice(rects);
    }

    /// 窗口坐标下的 pane 命中；分隔条空隙返回 `None`。
    pub(crate) fn pane_at_window_point(&self, position: (f32, f32)) -> Option<u32> {
        let x = position.0 - self.pane_grid_origin.0;
        let y = position.1 - self.pane_grid_origin.1;
        pane_grid::pane_at(&self.pane_grid_rects, x, y)
    }

    /// 渲染用的比例：已提交的 override + 正在拖动中的实时比例。
    pub(crate) fn effective_pane_overrides(&self) -> Vec<RatioOverride> {
        let mut overrides = self.pane_ratio_overrides.clone();
        if let Some(drag) = &self.pane_resize {
            overrides.retain(|item| {
                !(item.first_pane == drag.first_pane && item.horizontal == drag.horizontal)
            });
            overrides.push(RatioOverride {
                first_pane: drag.first_pane,
                horizontal: drag.horizontal,
                ratio: drag.ratio,
            });
        }
        overrides
    }

    /// 测试：当前还在前端手里的拖拽比例。
    #[doc(hidden)]
    pub fn pane_ratio_overrides_for_tests(&self) -> Vec<(u32, bool, f64)> {
        self.pane_ratio_overrides
            .iter()
            .map(|item| (item.first_pane, item.horizontal, item.ratio))
            .collect()
    }

    /// 后端已经把拖拽比例回显（或 split 已经不存在）就丢掉前端 override。
    pub(crate) fn prune_pane_ratio_overrides(&mut self, layout: &ClientLayout) {
        if self.pane_resize.is_some() {
            return;
        }
        let dividers = pane_grid::divider_handles(layout, self.pane_grid_area);
        let (cell_width, cell_height) = self.cell();
        self.pane_ratio_overrides.retain(|item| {
            let Some(divider) = dividers.iter().find(|divider| {
                divider.first_pane == item.first_pane && divider.horizontal == item.horizontal
            }) else {
                // split 已经不存在（pane 关了 / 布局换了），预览也失效。
                return false;
            };
            // 后端按字符格取整，比例不可能和预览完全相等：差在一格以内
            // 就认为它已经接住了这次拖动，交回 Core 的比例。
            let cell = if item.horizontal {
                cell_width
            } else {
                cell_height
            };
            let extent = if divider.horizontal {
                divider.node.w
            } else {
                divider.node.h
            };
            let usable = (extent - pane_grid::DIVIDER_LENGTH).max(0.0);
            let delta = (divider.ratio - item.ratio).abs() as f32 * usable;
            delta > cell
        });
    }

    /// 按下了分隔条：记下起始位置与节点长度。
    pub(crate) fn begin_pane_resize(
        &mut self,
        divider: Divider,
        position: (f32, f32),
        cx: &mut Context<Self>,
    ) {
        let along = if divider.horizontal {
            position.0
        } else {
            position.1
        };
        let node_length = if divider.horizontal {
            divider.node.w
        } else {
            divider.node.h
        };
        self.pane_resize = Some(PaneResizeDrag::new(
            divider.first_pane,
            divider.horizontal,
            f64::from(along),
            divider.ratio,
            f64::from(node_length),
        ));
        // 拖分隔条与拖 pane 互斥。
        self.pane_drag = None;
        cx.notify();
    }

    pub(crate) fn update_pane_resize(&mut self, position: (f32, f32), cx: &mut Context<Self>) {
        let Some(drag) = self.pane_resize.as_mut() else {
            return;
        };
        let along = if drag.horizontal {
            position.0
        } else {
            position.1
        };
        if drag.drag_to(f64::from(along)) {
            cx.notify();
        }
    }

    pub(crate) fn finish_pane_resize(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.pane_resize.take() else {
            return;
        };
        self.pane_ratio_overrides.retain(|item| {
            !(item.first_pane == drag.first_pane && item.horizontal == drag.horizontal)
        });
        self.pane_ratio_overrides.push(RatioOverride {
            first_pane: drag.first_pane,
            horizontal: drag.horizontal,
            ratio: drag.ratio,
        });
        let workspace = self.visible.clone();
        // 只有自己维护 split 树的后端需要绝对轴向尺寸：它的布局是权威，
        // 前端预览不写回就活不过下一次布局刷新（切 tab 回来会变回原样）。
        let shared_resize = workspace.as_deref().is_some_and(|workspace| {
            self.workspace_supports(workspace, ClientRuntimeCapability::SplitResize)
        });
        if shared_resize {
            let cell = if drag.horizontal {
                self.cell().0
            } else {
                self.cell().1
            };
            if let Some(size) = drag.size_in_cells(f64::from(cell)) {
                self.commands.push(ClientCommand::ResizePaneAxis {
                    workspace_id: workspace,
                    pane_id: drag.first_pane,
                    horizontal: drag.horizontal,
                    size,
                });
            }
        }
        cx.notify();
    }

    /// 按住标题条：只记起点，移动超过阈值才变成拖动。
    pub(crate) fn begin_pane_drag(
        &mut self,
        pane_id: u32,
        position: (f32, f32),
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(pane_id, cx);
        self.pane_resize = None;
        self.pane_drag = Some(PaneDrag::new(pane_id, position));
        cx.notify();
    }

    pub(crate) fn update_pane_drag(&mut self, position: (f32, f32), cx: &mut Context<Self>) {
        let hovered = self.pane_at_window_point(position);
        let Some(drag) = self.pane_drag.as_mut() else {
            return;
        };
        if drag.update(position, hovered) {
            cx.notify();
        }
    }

    pub(crate) fn finish_pane_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.pane_drag.take() else {
            return;
        };
        let workspace = self.visible.clone();
        match drag.drop_action() {
            None | Some(DragAction::Cancel) => {}
            Some(DragAction::Swap(target)) => {
                self.commands.push(ClientCommand::Task {
                    workspace_id: workspace,
                    task: ClientTask::SwapPane {
                        a: drag.source,
                        b: target,
                    },
                });
            }
            Some(DragAction::MoveToNewTab) => {
                let break_allowed = workspace.as_deref().is_some_and(|workspace| {
                    self.workspace_supports(workspace, ClientRuntimeCapability::MultiTab)
                });
                if break_allowed {
                    self.commands.push(ClientCommand::Task {
                        workspace_id: workspace,
                        task: ClientTask::BreakPane {
                            pane_id: drag.source,
                        },
                    });
                }
            }
        }
        cx.notify();
    }

    /// 分屏拖拽带：视觉只画 1px，命中区是 6px。
    pub(crate) fn render_pane_dividers(
        &self,
        area: Rect,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(layout) = self.layout() else {
            return Vec::new();
        };
        let overrides = self.effective_pane_overrides();
        let mut out = Vec::new();
        for divider in pane_grid::divider_handles_with(&layout, area, &overrides) {
            let dragging = self.pane_resize.as_ref().is_some_and(|drag| {
                drag.first_pane == divider.first_pane && drag.horizontal == divider.horizontal
            });
            let line = if divider.horizontal {
                div()
                    .w(px(1.0))
                    .h_full()
                    .bg(if dragging { theme.accent } else { theme.border })
                    .into_any_element()
            } else {
                div()
                    .w_full()
                    .h(px(1.0))
                    .bg(if dragging { theme.accent } else { theme.border })
                    .into_any_element()
            };
            let handle = div()
                .id(gpui::SharedString::from(format!(
                    "pane-divider-{}",
                    divider.first_pane
                )))
                .debug_selector(|| format!("pane-divider-{}", divider.first_pane))
                .absolute()
                .left(px(divider.rect.x))
                .top(px(divider.rect.y))
                .w(px(divider.rect.w))
                .h(px(divider.rect.h))
                .flex()
                .items_center()
                .justify_center()
                .cursor(if divider.horizontal {
                    CursorStyle::ResizeLeftRight
                } else {
                    CursorStyle::ResizeUpDown
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |app, event: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        app.begin_pane_resize(
                            divider,
                            (f32::from(event.position.x), f32::from(event.position.y)),
                            cx,
                        );
                    }),
                )
                .child(line);
            out.push(handle.into_any_element());
        }
        out
    }

    /// 拖动期间的整窗遮罩：接管 move / up（指针滑出命中区也不会丢事件）。
    pub(crate) fn render_pane_interaction_overlay(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.pane_resize.is_some() {
            let horizontal = self
                .pane_resize
                .as_ref()
                .is_some_and(|drag| drag.horizontal);
            return div()
                .id("pane-resize-overlay")
                .debug_selector(|| "pane-resize-overlay".into())
                .occlude()
                .absolute()
                .inset_0()
                .cursor(if horizontal {
                    CursorStyle::ResizeLeftRight
                } else {
                    CursorStyle::ResizeUpDown
                })
                .on_mouse_move(cx.listener(|app, event: &gpui::MouseMoveEvent, _, cx| {
                    if event.pressed_button.is_none() {
                        return;
                    }
                    app.update_pane_resize(
                        (f32::from(event.position.x), f32::from(event.position.y)),
                        cx,
                    );
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|app, _: &gpui::MouseUpEvent, _, cx| {
                        app.finish_pane_resize(cx);
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|app, _: &gpui::MouseUpEvent, _, cx| {
                        app.finish_pane_resize(cx);
                    }),
                )
                .into_any_element();
        }
        if self.pane_drag.is_some() {
            let drop_target = self.pane_drag.and_then(|drag| {
                drag.moved
                    .then_some(drag.hovered)
                    .flatten()
                    .filter(|target| *target != drag.source)
            });
            let highlight = drop_target.and_then(|target| {
                self.pane_grid_rects
                    .iter()
                    .find(|(pane, _)| *pane == target)
                    .map(|(_, rect)| *rect)
            });
            return div()
                .id("pane-drag-overlay")
                .debug_selector(|| "pane-drag-overlay".into())
                .occlude()
                .absolute()
                .inset_0()
                .cursor(CursorStyle::ClosedHand)
                .on_mouse_move(cx.listener(|app, event: &gpui::MouseMoveEvent, _, cx| {
                    if event.pressed_button.is_none() {
                        return;
                    }
                    app.update_pane_drag(
                        (f32::from(event.position.x), f32::from(event.position.y)),
                        cx,
                    );
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|app, _: &gpui::MouseUpEvent, _, cx| {
                        app.finish_pane_drag(cx);
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|app, _: &gpui::MouseUpEvent, _, cx| {
                        app.finish_pane_drag(cx);
                    }),
                )
                .when_some(highlight, |element, rect| {
                    element.child(
                        div()
                            .id("pane-drag-target")
                            .debug_selector(|| "pane-drag-target".into())
                            .absolute()
                            .left(px(rect.x))
                            .top(px(rect.y))
                            .w(px(rect.w))
                            .h(px(rect.h))
                            .border_2()
                            .border_color(theme.accent)
                            .bg(gpui::Rgba {
                                a: 0.08,
                                ..theme.accent
                            }),
                    )
                })
                .into_any_element();
        }
        div().into_any_element()
    }
}
