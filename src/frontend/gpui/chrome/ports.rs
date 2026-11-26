//! 端口面板：点状态点打开，列出本机 web 服务（按 tab 分组）。
//!
//! 「这个 tab 启动的 web 服务」靠 Core 的进程树归属，前端只展示：
//! - 端口、进程名、所属 tab；
//! - 行内「在浏览器打开」（`http://localhost:PORT`）与「复制地址」；
//! - 新端口右下角 toast，状态点带数量徽标。
//!
//! 面板是一个 occluding 浮层：它盖住正文后，滚轮不会漏到底下的终端。

use gpui::{div, prelude::*, px, AnyElement, MouseButton, SharedString};

use crate::frontend::gpui::chrome::icons::{self, Icon, IconSpec};
use crate::frontend::gpui::model::ports::PortsState;
use crate::frontend::gpui::state::GpuiApp;
use crate::frontend::gpui::theme::Theme;
use crate::frontend::utils::i18n::{tr, TextKey};

pub const PORTS_WIDTH: f32 = 520.0;
pub const PORTS_HEIGHT: f32 = 340.0;

impl GpuiApp {
    /// 端口面板（`ports_open` 时渲染）。返回 `None` 表示没打开。
    pub(crate) fn render_ports(&self, cx: &mut gpui::Context<Self>) -> Option<AnyElement> {
        if !self.ports_open {
            return None;
        }
        let theme = self.theme().clone();
        let ports = &self.ports;
        let groups = ports.grouped();
        let mut rows: Vec<AnyElement> = Vec::new();
        for (tab_id, tab_name, items) in groups {
            let title = if tab_name.trim().is_empty() {
                format!("tab {tab_id}")
            } else {
                tab_name
            };
            rows.push(
                div()
                    .debug_selector(|| "ports-tab-header".into())
                    .mt(px(2.0))
                    .text_size(px(11.0))
                    .text_color(theme.muted)
                    .child(SharedString::from(title))
                    .into_any_element(),
            );
            for port in items {
                rows.push(port_row(port, &theme, cx));
            }
        }
        if rows.is_empty() {
            rows.push(
                div()
                    .debug_selector(|| "ports-empty".into())
                    .py(px(18.0))
                    .text_size(px(12.0))
                    .text_color(theme.muted)
                    .child(SharedString::from(if ports.pending {
                        tr(TextKey::PortsPending)
                    } else {
                        tr(TextKey::PortsEmpty)
                    }))
                    .into_any_element(),
            );
        }
        let error = ports.error.clone();
        Some(
            div()
                .id("ports-overlay")
                .debug_selector(|| "ports-overlay".into())
                .occlude()
                .absolute()
                .inset_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::rgba(0x00000033))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|app, _, _, cx| app.close_ports(cx)),
                )
                .child(
                    div()
                        .id("ports-panel")
                        .debug_selector(|| "ports-panel".into())
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .w(px(PORTS_WIDTH))
                        .min_h(px(PORTS_HEIGHT * 0.5))
                        .max_h(px(PORTS_HEIGHT * 3.0))
                        .p(px(14.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.chrome_bg)
                        .text_size(px(12.5))
                        .text_color(theme.label())
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(14.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(SharedString::from(tr(TextKey::PortsTitle))),
                                )
                                .child(div().text_size(px(11.0)).text_color(theme.muted).child(
                                    SharedString::from(format!("{} · Esc", ports.ports.len())),
                                )),
                        )
                        .children(rows)
                        .when_some(error, |element, error| {
                            element.child(
                                div()
                                    .debug_selector(|| "ports-error".into())
                                    .text_size(px(11.0))
                                    .text_color(theme.danger)
                                    .child(SharedString::from(
                                        tr(TextKey::PortsError).replace("{error}", &error),
                                    )),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(theme.muted)
                                .child(SharedString::from(tr(TextKey::PortsScope))),
                        ),
                )
                .into_any_element(),
        )
    }

    /// 新端口 toast：右下角一列，4s 自动消失，可点叉关掉。
    pub(crate) fn render_port_toasts(
        &self,
        theme: &Theme,
        cx: &mut gpui::Context<Self>,
    ) -> Option<AnyElement> {
        let state: &PortsState = &self.ports;
        if state.toasts.is_empty() {
            return None;
        }
        let toasts = state
            .toasts
            .iter()
            .map(|toast| {
                let port = toast.port;
                let url = toast.url.clone();
                div()
                    .id(SharedString::from(format!("port-toast-{port}")))
                    .debug_selector(move || format!("port-toast-{port}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(6.0))
                    .bg(theme.chrome_bg)
                    .border_1()
                    .border_color(theme.success)
                    .shadow_md()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div().text_size(px(11.5)).text_color(theme.fg).child(
                                    SharedString::from(
                                        tr(TextKey::PortsNewToast)
                                            .replace("{port}", &port.to_string())
                                            .replace("{process}", &toast.process),
                                    ),
                                ),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.muted)
                                    .child(SharedString::from(toast.url.clone())),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("port-toast-open-{port}")))
                            .debug_selector(move || format!("port-toast-open-{port}"))
                            .flex_none()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(theme.active_bg)
                            .text_size(px(11.0))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.border))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.open_url(&url);
                                }),
                            )
                            .child(SharedString::from(tr(TextKey::PortsOpen))),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("port-toast-dismiss-{port}")))
                            .debug_selector(move || format!("port-toast-dismiss-{port}"))
                            .flex_none()
                            .w(px(14.0))
                            .h(px(14.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(3.0))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.active_bg))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |app, _, _, cx| {
                                    cx.stop_propagation();
                                    app.dismiss_port_toast(port, cx);
                                }),
                            )
                            .child(icons::icon_element(
                                IconSpec::with_size(Icon::Xmark, theme.muted, 8.0),
                                8.0,
                            ))
                            .into_any_element(),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        Some(
            div()
                .id("port-toasts")
                .occlude()
                .debug_selector(|| "port-toasts".into())
                .absolute()
                .right(px(16.0))
                .bottom(px(16.0))
                .flex()
                .flex_col()
                .gap_1()
                .children(toasts)
                .into_any_element(),
        )
    }
}

impl GpuiApp {
    fn dismiss_port_toast(&mut self, port: u16, cx: &mut gpui::Context<Self>) {
        if self.ports.dismiss_toast(port) {
            cx.notify();
        }
    }
}

fn port_row(
    port: &crate::frontend::utils::corebridge::ClientWorkspacePort,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let url = if port.url.is_empty() {
        format!("http://localhost:{}", port.port)
    } else {
        port.url.clone()
    };
    let copy_url = url.clone();
    let open_url = url.clone();
    let process = if port.process.is_empty() {
        "unknown".to_string()
    } else {
        port.process.clone()
    };
    div()
        .id(SharedString::from(format!("port-row-{}", port.port)))
        .debug_selector(move || format!("port-row-{}", port.port))
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px(px(6.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .hover(|style| style.bg(theme.active_bg))
        .child(
            div()
                .flex_none()
                .w(px(52.0))
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(SharedString::from(port.port.to_string())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(11.5))
                .text_color(theme.muted)
                .child(SharedString::from(process)),
        )
        .child(
            div()
                .id(SharedString::from(format!("port-open-{}", port.port)))
                .debug_selector(move || format!("port-open-{}", port.port))
                .flex_none()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(4.0))
                .bg(theme.active_bg)
                .text_size(px(11.0))
                .cursor_pointer()
                .hover(|style| style.bg(theme.border))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.open_url(&open_url);
                    }),
                )
                .child(SharedString::from(tr(TextKey::PortsOpen))),
        )
        .child(
            div()
                .id(SharedString::from(format!("port-copy-{}", port.port)))
                .debug_selector(move || format!("port-copy-{}", port.port))
                .flex_none()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(4.0))
                .text_size(px(11.0))
                .text_color(theme.muted)
                .cursor_pointer()
                .hover(|style| style.bg(theme.border))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_url.clone()));
                    }),
                )
                .child(SharedString::from(tr(TextKey::PortsCopyUrl))),
        )
        .into_any_element()
}
