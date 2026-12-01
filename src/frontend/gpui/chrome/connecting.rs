//! 打开 / 连接中的整页提示（对照 Swift 的 `WorkspaceOpeningView`）。
//!
//! Core 的 open 是一次异步 FFI 调用，没有阶段回调：这里至少把「在打开什么、
//! 正在连接」画出来。否则 SSH 握手慢的时候，用户按完回车看到的还是原来那一页，
//! 会以为点击没生效。

use gpui::{div, prelude::*, px, Animation, AnimationExt, AnyElement, SharedString};

use crate::frontend::gpui::state::GpuiApp;
use crate::frontend::gpui::theme::Theme;
use crate::frontend::utils::i18n::{tr, TextKey};

impl GpuiApp {
    /// 打开请求在跑时盖住正文：标题是要打开的 workspace，说明是 runtime/transport。
    pub(crate) fn render_connecting(&self, theme: &Theme) -> Option<AnyElement> {
        if !self.open_in_progress() {
            return None;
        }
        let (title, detail) = self.open_progress().unwrap_or(("", ""));
        let title = if title.trim().is_empty() {
            tr(TextKey::ConnectOpening).to_string()
        } else {
            title.to_string()
        };
        let detail = if detail.trim().is_empty() {
            tr(TextKey::ConnectConnecting).to_string()
        } else {
            detail.to_string()
        };
        Some(
            div()
                .id("connect-progress")
                .debug_selector(|| "connect-progress".into())
                .occlude()
                .absolute()
                .inset_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .bg(theme.bg)
                .text_color(theme.label())
                .child(spinner(theme))
                .child(
                    div()
                        .debug_selector(|| "connect-progress-title".into())
                        .max_w(px(420.0))
                        .text_size(px(14.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .debug_selector(|| "connect-progress-detail".into())
                        .max_w(px(420.0))
                        .text_size(px(11.0))
                        .text_color(theme.muted)
                        .child(SharedString::from(detail)),
                )
                .into_any_element(),
        )
    }
}

/// 三点脉冲：gpui 没有系统 spinner，动画由 `with_animation` 自己驱动帧，
/// 不需要事件泵额外 notify。
fn spinner(theme: &Theme) -> AnyElement {
    let color = theme.accent;
    div()
        .h(px(18.0))
        .flex()
        .items_center()
        .with_animation(
            "connect-progress-dots",
            Animation::new(std::time::Duration::from_millis(900)).repeat(),
            move |_, delta| {
                let mut row = div().flex().flex_row().items_center().gap_1();
                for step in 0..3 {
                    // 三个点相位错开 1/3 周期，读起来是「在转」而不是同时闪。
                    let phase = (delta + step as f32 / 3.0) % 1.0;
                    let wave = 1.0 - (phase * 2.0 - 1.0).abs();
                    row = row.child(
                        div()
                            .size(px(6.0))
                            .rounded_full()
                            .bg(color)
                            .opacity(0.2 + 0.8 * wave),
                    );
                }
                row
            },
        )
        .into_any_element()
}
