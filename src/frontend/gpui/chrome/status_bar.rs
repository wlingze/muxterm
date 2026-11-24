//! 状态栏：一条 24pt 的 bar，放 tab 单元与右侧状态。
//!
//! 用户报障（截图 4）：左端的 `workspace · runtime`、右端的 `pane N · cols×rows`
//! 和全屏按钮都是噪音；齿轮又把设置塞进工具栏。现在这条 bar 只保留：
//! - 左端：侧栏开关（Swift `sidebarToggleButton`）；
//! - 中段：tab 单元，`TabBarPosition` 决定整条 bar 在上还是在下；
//! - 右端：连接状态点、注意力铃铛、新建 tab。
//!
//! 设置入口统一在菜单栏（macOS 原生菜单 / 自绘菜单条），状态栏不再有齿轮。
//! tmux 自己的 status-left / status-right 只在 `statusbar.mode = tmux` 时出现。

use gpui::{div, prelude::*, px, AnyElement, MouseButton, SharedString};

use crate::frontend::gpui::chrome::tab_bar::{TAB_BAR_HEIGHT, TAB_BAR_INSET};
use crate::frontend::gpui::model::sidebar::Indicator;
use crate::frontend::gpui::state::GpuiApp;
use crate::frontend::gpui::theme::{Theme, TAB_BAR_FONT_SIZE};

/// 状态栏高度 = tab 栏高度：一条 bar 承担两者。
pub const STATUS_BAR_HEIGHT: f32 = TAB_BAR_HEIGHT;

/// 右侧控制按钮尺寸：状态点 18、铃铛 24、新建 28。
pub const STATUS_DOT_WIDTH: f32 = 18.0;
pub const STATUS_BUTTON_WIDTH: f32 = 24.0;
pub const NEW_TAB_BUTTON_WIDTH: f32 = 28.0;
/// 左侧侧栏开关（Swift `sidebarToggleButton`：24×20）。
pub const SIDEBAR_TOGGLE_WIDTH: f32 = 24.0;

/// 连接状态点的颜色：Swift `StatusDotButton` 用系统语义色
///（connected 绿、connecting 黄、error / exited 红、其余灰）。
pub fn connection_color(status: u32, theme: &Theme) -> gpui::Rgba {
    use crate::frontend::gpui::model::sidebar::backend_status;
    match status {
        backend_status::CONNECTED => theme.success,
        backend_status::CONNECTING => theme.warning,
        backend_status::ERROR | backend_status::EXITED => theme.danger,
        _ => theme.muted,
    }
}

/// 一个右侧图标按钮。`id` 同时是 debug selector，测试按它点击。
fn status_button(
    id: &'static str,
    glyph: impl Into<gpui::SharedString>,
    color: gpui::Rgba,
    width: f32,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
    on_click: impl Fn(&mut GpuiApp, &mut gpui::Window, &mut gpui::Context<GpuiApp>) + 'static,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .debug_selector(move || id.to_string())
        .flex_none()
        .w(px(width))
        .h(px(STATUS_BAR_HEIGHT - 4.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .cursor_pointer()
        .text_size(px(TAB_BAR_FONT_SIZE + 1.0))
        .text_color(color)
        .hover(|style| style.bg(theme.active_bg))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, window, cx| {
                cx.stop_propagation();
                on_click(app, window, cx);
            }),
        )
        .child(glyph.into())
        .into_any_element()
}

/// 图标版状态栏按钮的规格。
struct IconButtonSpec {
    id: &'static str,
    icon: crate::frontend::gpui::chrome::icons::Icon,
    color: gpui::Rgba,
    width: f32,
    /// 数字徽标（Attention 未读数）。
    badge: Option<String>,
}

/// 图标版状态栏按钮：矢量图标 + 可选数字徽标。
fn icon_status_button(
    spec: IconButtonSpec,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
    on_click: impl Fn(&mut GpuiApp, &mut gpui::Window, &mut gpui::Context<GpuiApp>) + 'static,
) -> AnyElement {
    let IconButtonSpec {
        id,
        icon,
        color,
        width,
        badge,
    } = spec;
    use crate::frontend::gpui::chrome::icons;
    div()
        .id(SharedString::from(id))
        .debug_selector(move || id.to_string())
        .flex_none()
        .w(px(width))
        .h(px(STATUS_BAR_HEIGHT - 4.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(2.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .hover(|style| style.bg(theme.active_bg))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, window, cx| {
                cx.stop_propagation();
                on_click(app, window, cx);
            }),
        )
        .child(icons::status_icon(icon, color))
        .when_some(badge, |element, badge| {
            element.child(
                div()
                    .text_size(px(TAB_BAR_FONT_SIZE - 1.0))
                    .line_height(px(10.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(SharedString::from(badge)),
            )
        })
        .into_any_element()
}

impl GpuiApp {
    /// 唯一的窗口底（或顶）栏杆：tab 单元 + 右侧状态。
    ///
    /// 不再有 workspace 名与 pane 网格尺寸（用户报障截图 4 的红框内容）。
    pub(crate) fn render_status_bar(&self, cx: &mut gpui::Context<Self>) -> AnyElement {
        let theme = self.theme().clone();
        // `statusbar.mode = tmux` 时显示 tmux 自己的 status 左右段；
        // `theme` 模式不显示右端网格尺寸。
        let (tmux_left, tmux_right) = self
            .tmux_status_segments()
            .map(|(left, right)| (Some(left), Some(right)))
            .unwrap_or((None, None));
        let tmux_right_text = tmux_right.filter(|text| !text.trim().is_empty());
        let tmux_left_text = tmux_left.filter(|text| !text.trim().is_empty());

        let attention = self.status_attention();
        let attention_color = attention
            .indicator
            .map(|indicator| indicator_color(indicator, &theme))
            .unwrap_or(theme.muted);
        // 铃铛：没有未读时是灰色空心铃；有未读显示数量并按主导色着色。
        let attention_button = icon_status_button(
            IconButtonSpec {
                id: "status-attention",
                icon: crate::frontend::gpui::chrome::icons::Icon::Bell,
                color: attention_color,
                width: STATUS_BUTTON_WIDTH,
                badge: if attention.is_active() {
                    Some(attention.count.to_string())
                } else {
                    None
                },
            },
            &theme,
            cx,
            |app, _, cx| {
                app.show_panel(crate::frontend::gpui::model::panel::PanelTab::Attention, cx);
            },
        );
        let connection = connection_color(self.visible_backend_status(), &theme);
        let status_dot = icon_status_button(
            IconButtonSpec {
                id: "status-dot",
                icon: crate::frontend::gpui::chrome::icons::Icon::CircleFilled,
                color: connection,
                width: STATUS_DOT_WIDTH,
                badge: None,
            },
            &theme,
            cx,
            |app, _, cx| {
                app.open_info(cx);
            },
        );
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .debug_selector(|| "status-bar".to_string())
            .h(px(STATUS_BAR_HEIGHT))
            .px(px(TAB_BAR_INSET))
            .overflow_hidden()
            .bg(theme.chrome_bg)
            .border_color(theme.border)
            .when(
                self.tab_bar_position()
                    == crate::frontend::gpui::chrome::tab_bar_view::TabBarPosition::Top,
                |element| element.border_b_1(),
            )
            .when(
                self.tab_bar_position()
                    == crate::frontend::gpui::chrome::tab_bar_view::TabBarPosition::Bottom,
                |element| element.border_t_1(),
            )
            .child(icon_status_button(
                IconButtonSpec {
                    id: "sidebar-toggle",
                    icon: crate::frontend::gpui::chrome::icons::Icon::Sidebar,
                    color: theme.muted,
                    width: SIDEBAR_TOGGLE_WIDTH,
                    badge: None,
                },
                &theme,
                cx,
                |app, window, cx| {
                    app.run_action(
                        crate::frontend::gpui::model::shortcuts::KeyAction::ToggleSidebar,
                        window,
                        cx,
                    );
                },
            ))
            .child(div().flex_none().w(px(1.0)).h(px(12.0)).bg(theme.border))
            .when_some(tmux_left_text, |element, text| {
                element.child(
                    div()
                        .id("tmux-status-left")
                        .debug_selector(|| "tmux-status-left".into())
                        .flex_none()
                        .max_w(px(240.0))
                        .overflow_hidden()
                        .text_size(px(TAB_BAR_FONT_SIZE))
                        .line_height(px(14.0))
                        .text_color(theme.muted)
                        .child(SharedString::from(text)),
                )
            })
            // tab 带吃掉中间所有空间：等宽样式就在这整段里平分；fixed/compact
            // 保持自然宽度靠左，右侧按钮仍在最右。
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(self.render_tabs(cx)),
            )
            .when_some(tmux_right_text, |element, text| {
                element.child(
                    div()
                        .id("tmux-status-right")
                        .debug_selector(|| "tmux-status-right".into())
                        .flex_none()
                        .max_w(px(240.0))
                        .overflow_hidden()
                        .text_size(px(TAB_BAR_FONT_SIZE))
                        .line_height(px(14.0))
                        .text_color(theme.muted)
                        .child(SharedString::from(text)),
                )
            })
            // 右端：状态点 → 铃铛 → 新建。全屏与设置在菜单栏里。
            .child(status_dot)
            .child(attention_button)
            .child({
                let theme = theme.clone();
                div()
                    .id("new-tab")
                    .debug_selector(|| "new-tab".into())
                    .flex_none()
                    .w(px(NEW_TAB_BUTTON_WIDTH))
                    .h(px(STATUS_BAR_HEIGHT - 6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .text_size(px(TAB_BAR_FONT_SIZE + 2.0))
                    .text_color(theme.muted)
                    .hover(|style| style.bg(theme.active_bg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.run_action(
                                crate::frontend::gpui::model::shortcuts::KeyAction::NewTab,
                                window,
                                cx,
                            );
                        }),
                    )
                    .child(SharedString::from("+"))
                    .into_any_element()
            })
            .into_any_element()
    }
}

fn indicator_color(indicator: Indicator, theme: &Theme) -> gpui::Rgba {
    // 与 macOS `WorkspaceSidebar.indicatorColor` 完全一致：
    // working = systemYellow、blocked = systemPink、done = systemTeal。
    match indicator {
        Indicator::Done => theme.done,
        Indicator::Blocked => theme.blocked,
        Indicator::Working => theme.working,
        Indicator::Idle => theme.muted,
    }
}
