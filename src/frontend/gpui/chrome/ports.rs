//! 端口面板：点状态点打开。三段列表 + 一行手动转发。
//!
//! - **转发**：用户在底部填端口 + 选绑定地址，Core 在本机起 listener，
//!   代理到 `127.0.0.1:PORT`（目标端口被服务自己占着时换临时端口）；
//! - **按 tab 分组**：Core 用进程树归属出来的本工作区端口；
//! - **本机端口**：归属不到任何 pane 的监听（daemonize、父进程退出），
//!   用户报过「面板全空但机器上跑着一堆」，这段兜住那种情况。
//!
//! 行内「在浏览器打开」/「复制地址」；新端口右下角 toast，状态点带徽标。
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
        let mut rows: Vec<AnyElement> = Vec::new();

        // 手动转发段：Core 已经把 listener 起好了，这里只显示真实端口。
        // SSH 工作区同样复用这一段：有了本地端口的远端端口就是一条转发行。
        if !ports.forwards.is_empty() {
            rows.push(section_header(&tr(TextKey::PortsForwarded), &theme));
            for forward in &ports.forwards {
                rows.push(forward_row(forward, &theme, cx));
            }
        }

        if ports.is_ssh {
            // SSH 工作区：本地进程树扫不到远端 pid，列表来自远端发现 +
            // 用户的 `ssh -L` 转发状态。没有本地端口的条目可以直接转发。
            let remote: Vec<_> = ports
                .ssh_ports
                .iter()
                .filter(|port| port.local_port.is_none())
                .collect();
            if !remote.is_empty() {
                rows.push(section_header(&tr(TextKey::PortsRemote), &theme));
                for port in remote {
                    rows.push(ssh_port_row(
                        port,
                        ports.ssh_host.as_deref(),
                        ports.ssh_host_error.as_deref(),
                        &theme,
                        cx,
                    ));
                }
            }
            if rows.is_empty() {
                rows.push(
                    div()
                        .debug_selector(|| "ports-empty".into())
                        .py(px(18.0))
                        .text_size(px(12.0))
                        .text_color(theme.muted)
                        .child(SharedString::from(if ports.ssh_scan_pending {
                            tr(TextKey::PortsPending)
                        } else {
                            tr(TextKey::PortsSshEmpty)
                        }))
                        .into_any_element(),
                );
            }
            return Some(self.render_ports_panel(&theme, rows, &tr(TextKey::PortsSshScope), cx));
        }

        // 按 tab 分组的归属端口。
        let groups = ports.grouped();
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

        // 归属空了要说清楚原因：否则用户只看到「没有服务」，而机器上跑着一堆。
        if ports.ports.is_empty() && !ports.machine.is_empty() {
            rows.push(
                div()
                    .debug_selector(|| "ports-unattributed".into())
                    .py(px(4.0))
                    .text_size(px(11.0))
                    .text_color(theme.muted)
                    .child(SharedString::from(tr(TextKey::PortsUnattributed)))
                    .into_any_element(),
            );
        }

        // 本机端口段：归属不到的监听，至少能点开。
        if !ports.machine.is_empty() {
            rows.push(section_header(&tr(TextKey::PortsMachine), &theme));
            for port in &ports.machine {
                rows.push(machine_port_row(port, &theme, cx));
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
        Some(self.render_ports_panel(&theme, rows, &tr(TextKey::PortsScope), cx))
    }

    fn render_ports_panel(
        &self,
        theme: &Theme,
        rows: Vec<AnyElement>,
        scope: &str,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let ports = &self.ports;
        let error = ports.error.clone();
        let action_error = ports.action_error.clone();
        // SSH 的 forwards 是从 ssh_ports 投影出来的，不能重复计数。
        let count = if ports.is_ssh {
            ports.ssh_ports.len()
        } else {
            ports.ports.len() + ports.machine.len() + ports.forwards.len()
        };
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
                    .h(px(PORTS_HEIGHT))
                    .max_h(px(PORTS_HEIGHT * 2.0))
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
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.muted)
                                    .child(SharedString::from(format!("{count} · Esc",))),
                            ),
                    )
                    .child(
                        div()
                            .id("ports-list")
                            .debug_selector(|| "ports-list".into())
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(self.ports_scroll_handle())
                            .children(rows),
                    )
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
                    .when_some(action_error, |element, error| {
                        element.child(
                            div()
                                .debug_selector(|| "ports-action-error".into())
                                .text_size(px(11.0))
                                .text_color(theme.danger)
                                .child(SharedString::from(error)),
                        )
                    })
                    .child(self.render_port_form(theme, cx))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme.muted)
                            .child(SharedString::from(scope.to_string())),
                    ),
            )
            .into_any_element()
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
    /// 手动转发一行：`[ 端口… ] [127.0.0.1|0.0.0.0] [转发]`
    ///
    /// 输入框常驻焦点（面板打开时按键都进这里），Tab 切绑定范围、Enter 提交。
    fn render_port_form(&self, theme: &Theme, cx: &mut gpui::Context<Self>) -> AnyElement {
        use crate::frontend::gpui::chrome::input_line::input_line;

        let lan = self.ports.add_lan;
        let bind_row =
            |scope_lan: bool, label: crate::frontend::utils::i18n::TextKey| -> AnyElement {
                let selected = lan == scope_lan;
                let theme = theme.clone();
                div()
                    .id(SharedString::from(format!("ports-bind-{scope_lan}")))
                    .debug_selector(move || format!("ports-bind-{scope_lan}"))
                    .flex_none()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(if selected { theme.accent } else { theme.border })
                    .bg(if selected {
                        theme.active_bg
                    } else {
                        theme.chrome_bg
                    })
                    .text_size(px(10.5))
                    .text_color(if selected { theme.label() } else { theme.muted })
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.border))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |app, _, _, cx| {
                            cx.stop_propagation();
                            if app.ports.add_lan != scope_lan {
                                app.toggle_port_bind(cx);
                            }
                        }),
                    )
                    .child(SharedString::from(tr(label)))
                    .into_any_element()
            };

        div()
            .id("ports-form")
            .debug_selector(|| "ports-form".into())
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .pt(px(6.0))
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("ports-port-input")
                    .debug_selector(|| "ports-port-input".into())
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_none()
                    .w(px(78.0))
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.chrome_bg)
                    .text_size(px(11.5))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(input_line(
                        &self.ports.add_port,
                        &tr(if self.ports.is_ssh {
                            TextKey::PortsAddRemotePlaceholder
                        } else {
                            TextKey::PortsAddPlaceholder
                        }),
                        theme,
                    )),
            )
            .child(bind_row(false, TextKey::PortsBindLoopback))
            .child(bind_row(true, TextKey::PortsBindLan))
            .child(
                div()
                    .id("ports-forward-submit")
                    .debug_selector(|| "ports-forward-submit".into())
                    .flex_none()
                    .px(px(9.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .bg(theme.accent)
                    .text_size(px(11.0))
                    .text_color(theme.chrome_bg)
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.9))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |app, _, _, cx| {
                            cx.stop_propagation();
                            app.submit_manual_port(cx);
                        }),
                    )
                    .child(SharedString::from(tr(TextKey::PortsForward))),
            )
            .child(div().flex_1())
            .into_any_element()
    }

    fn dismiss_port_toast(&mut self, port: u16, cx: &mut gpui::Context<Self>) {
        if self.ports.dismiss_toast(port) {
            cx.notify();
        }
    }
}

/// 区块标题（转发 / 本机端口）。
fn section_header(title: &str, theme: &Theme) -> AnyElement {
    div()
        .debug_selector(|| "ports-section".into())
        .mt(px(4.0))
        .text_size(px(11.0))
        .text_color(theme.muted)
        .child(SharedString::from(title.to_string()))
        .into_any_element()
}

/// 手动转发行：`目标端口 → 绑定地址:真实端口`，带 Open / Copy / Stop。
fn forward_row(
    forward: &crate::frontend::utils::corebridge::ClientManualForward,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let url = if forward.url.is_empty() {
        format!("http://127.0.0.1:{}", forward.local_port)
    } else {
        forward.url.clone()
    };
    let label = if forward.local_port == forward.target_port {
        format!("{} · {}", forward.target_port, forward.bind)
    } else {
        format!(
            "{} → {}:{}",
            forward.target_port, forward.bind, forward.local_port
        )
    };
    let target = forward.target_port;
    row_shell(
        RowSpec {
            key: format!("port-forward-{target}"),
            open_key: format!("port-forward-{target}-open"),
            copy_key: format!("port-forward-{target}-copy"),
            headline: label,
            process: String::new(),
            url,
            extra: Some((
                format!("port-stop-{target}"),
                tr(TextKey::PortsStop),
                Box::new(move |app: &mut GpuiApp, cx: &mut gpui::Context<GpuiApp>| {
                    app.stop_manual_port(target, cx);
                }),
            )),
        },
        theme,
        cx,
    )
}

/// SSH 远端端口行：`:port` + 远端地址（或转发中 / 失败），可直接起 `ssh -L`。
fn ssh_port_row(
    port: &crate::frontend::utils::corebridge::ClientSshPort,
    host: Option<&str>,
    host_error: Option<&str>,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let remote_port = port.remote_port;
    let url = host
        .map(|host| format!("http://{host}:{remote_port}"))
        .unwrap_or_default();
    let (value, value_color) = if port.pending {
        (tr(TextKey::PortsForwarding), theme.muted)
    } else if let Some(error) = port.error.as_deref() {
        (error.to_string(), theme.danger)
    } else if !url.is_empty() {
        (url.clone(), theme.muted)
    } else if let Some(error) = host_error {
        (error.to_string(), theme.danger)
    } else {
        (tr(TextKey::PortsRemoteAddressPending), theme.muted)
    };
    let forward_port = remote_port;
    let forward_debug = format!("ssh-port-{remote_port}-forward");
    let open_debug = format!("ssh-port-{remote_port}-open");
    let row_key = format!("ssh-port-{remote_port}");
    let error_key = format!("ssh-port-{remote_port}-error");
    let open_url = url.clone();
    div()
        .id(SharedString::from(row_key.clone()))
        .debug_selector(move || row_key.clone())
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
                .min_w(px(52.0))
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(SharedString::from(format!(":{remote_port}"))),
        )
        .child(
            div()
                .debug_selector(move || error_key.clone())
                .flex_1()
                .min_w_0()
                .text_size(px(11.5))
                .text_color(value_color)
                .child(SharedString::from(value)),
        )
        .child(
            div()
                .id(SharedString::from(forward_debug.clone()))
                .debug_selector(move || forward_debug.clone())
                .flex_none()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(4.0))
                .bg(theme.active_bg)
                .text_size(px(11.0))
                .cursor_pointer()
                .when(port.pending, |element| element.opacity(0.5))
                .hover(|style| style.bg(theme.border))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        if !app.ports.pending_ssh_port(forward_port) {
                            app.submit_ssh_port_forward(forward_port, cx);
                        }
                    }),
                )
                .child(SharedString::from(tr(TextKey::PortsForward))),
        )
        .when(!url.is_empty(), |element| {
            element.child(
                div()
                    .id(SharedString::from(open_debug.clone()))
                    .debug_selector(move || open_debug.clone())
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
                            cx.open_url(&open_url);
                        }),
                    )
                    .child(SharedString::from(tr(TextKey::PortsOpen))),
            )
        })
        .into_any_element()
}

/// 本机端口行：不属于本 workspace，但仍然可以点开。
fn machine_port_row(
    port: &crate::frontend::utils::corebridge::ClientMachinePort,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let url = if port.url.is_empty() {
        format!("http://localhost:{}", port.port)
    } else {
        port.url.clone()
    };
    let process = if port.process.is_empty() {
        "unknown".to_string()
    } else {
        port.process.clone()
    };
    row_shell(
        RowSpec {
            key: format!("machine-port-{}", port.port),
            open_key: format!("machine-port-{}-open", port.port),
            copy_key: format!("machine-port-{}-copy", port.port),
            headline: port.port.to_string(),
            process,
            url,
            extra: None,
        },
        theme,
        cx,
    )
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
    let process = if port.process.is_empty() {
        "unknown".to_string()
    } else {
        port.process.clone()
    };
    row_shell(
        RowSpec {
            key: format!("port-row-{}", port.port),
            open_key: format!("port-open-{}", port.port),
            copy_key: format!("port-copy-{}", port.port),
            headline: port.port.to_string(),
            process,
            url,
            extra: None,
        },
        theme,
        cx,
    )
}

/// 行内的额外动作（手动转发才有：停止）。
type RowAction = Box<dyn Fn(&mut GpuiApp, &mut gpui::Context<GpuiApp>)>;

/// 一行端口的三段文本 + 选择器 + 额外动作。
struct RowSpec {
    /// 行本身的 debug selector。
    key: String,
    open_key: String,
    copy_key: String,
    headline: String,
    process: String,
    url: String,
    extra: Option<(String, String, RowAction)>,
}

/// 三种行（归属端口 / 本机端口 / 手动转发）共用的骨架：
/// `端口标签 · 进程 · [额外动作] · Open · Copy URL`。
fn row_shell(spec: RowSpec, theme: &Theme, cx: &mut gpui::Context<GpuiApp>) -> AnyElement {
    let RowSpec {
        key: row_key,
        open_key,
        copy_key,
        headline,
        process,
        url,
        extra,
    } = spec;
    let copy_url = url.clone();
    let open_url = url.clone();
    let open_debug = open_key.clone();
    let copy_debug = copy_key.clone();
    let extra = extra.map(|(id, label, action)| (id.clone(), id, label, action));
    div()
        .id(SharedString::from(row_key.clone()))
        .debug_selector(move || row_key.clone())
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
                .min_w(px(52.0))
                .text_size(px(12.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(SharedString::from(headline)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(11.5))
                .text_color(theme.muted)
                .child(SharedString::from(process)),
        )
        .when_some(extra, |element, (id, selector, label, action)| {
            element.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector)
                    .flex_none()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .text_size(px(11.0))
                    .text_color(theme.danger)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.border))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |app, _, _, cx| {
                            cx.stop_propagation();
                            action(app, cx);
                        }),
                    )
                    .child(SharedString::from(label)),
            )
        })
        .child(
            div()
                .id(SharedString::from(open_key))
                .debug_selector(move || open_debug)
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
                .id(SharedString::from(copy_key))
                .debug_selector(move || copy_debug)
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
