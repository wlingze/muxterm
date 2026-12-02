//! 设置页「版本」区块：当前 / 最新、可切换版本列表、安装进度与重启提示。
//!
//! 所有网络与磁盘动作都在 Core；这里只画状态、把点击转成三个方法：
//! `install_selected_version`、`restart_version`、`refresh_versions`。

use super::settings_controls as controls;
use crate::frontend::gpui::{state::GpuiApp, theme::Theme};
use crate::frontend::utils::corebridge::{
    ClientReleaseInfo, ClientVersionPhase, ClientVersionStatus, ClientVersionUsage,
};
use crate::frontend::utils::i18n::{tr, tr_args, TextKey};
use gpui::{div, prelude::*, px, AnyElement, FontWeight, MouseButton, Rgba, SharedString};

const PROGRESS_TRACK: f32 = 260.0;

pub(super) fn version_section(
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let status = app.version_status();
    let busy = status.is_some_and(|status| status.busy || status.phase.is_busy());
    let selected = app.selected_version().map(str::to_string);
    let current = status
        .map(|status| status.current_version.clone())
        .unwrap_or_default();
    let latest = status
        .and_then(|status| status.latest_version.clone())
        .unwrap_or_default();
    let supported = status.map(|status| status.supported).unwrap_or(true);

    let header = div()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(16.0))
        .px(px(18.0))
        .py(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .child(if current.is_empty() {
                            tr(TextKey::VersionLoading)
                        } else {
                            tr_args(TextKey::VersionCurrent, &[("version", &current)])
                        }),
                )
                .child(div().text_size(px(11.5)).text_color(theme.muted).child(
                    if latest.is_empty() {
                        tr(TextKey::VersionSelectHint)
                    } else {
                        tr_args(TextKey::VersionLatest, &[("version", &latest)])
                    },
                ))
                .when(!supported, |style| {
                    style.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.danger)
                            .child(tr(TextKey::VersionUnsupported)),
                    )
                }),
        )
        .child(plain_button(
            "settings-version-refresh",
            tr(TextKey::VersionRefresh),
            false,
            !busy,
            theme,
            cx,
            |app, cx| app.refresh_versions(cx),
        ));

    let rows = status
        .map(|status| release_rows(status, selected.as_deref(), theme, cx))
        .unwrap_or_else(|| {
            vec![div()
                .px(px(18.0))
                .py(px(24.0))
                .text_size(px(12.0))
                .text_color(theme.muted)
                .child(tr(TextKey::VersionLoading))
                .into_any_element()]
        });

    let action_row = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(18.0))
        .py(px(12.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(11.0))
                .text_color(theme.muted)
                .child(selected_label(app)),
        )
        .child(install_button(app, theme, cx));

    let mut content: Vec<AnyElement> = vec![
        header.into_any_element(),
        controls::row_separator(theme),
        div()
            .id("settings-version-list")
            .debug_selector(|| "settings-version-list".into())
            .flex()
            .flex_col()
            .children(rows)
            .into_any_element(),
        controls::row_separator(theme),
        action_row.into_any_element(),
    ];
    if let Some(status) = status {
        if let Some(progress) = progress_row(status, theme) {
            content.push(controls::row_separator(theme));
            content.push(progress);
        }
        if status.needs_restart() && !app.version_restart_deferred {
            content.push(controls::row_separator(theme));
            content.push(restart_notice(status, theme, cx));
        }
    }
    if let Some(error) = app.version_error_message() {
        content.push(controls::row_separator(theme));
        content.push(error_row(error, theme));
    }

    let mut sections = vec![controls::card(theme, content)];
    if let Some(status) = status {
        if !status.usage.is_empty() {
            sections.push(usage_card(status, theme));
        }
    }

    div()
        .id("settings-version-section")
        .debug_selector(|| "settings-version-section".into())
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .children(sections)
        .into_any_element()
}

/// 版本使用记录：每个版本一行，展示使用区间与累计时长。
fn usage_card(status: &ClientVersionStatus, theme: &Theme) -> AnyElement {
    let mut rows = vec![div()
        .px(px(18.0))
        .py(px(12.0))
        .text_size(px(13.0))
        .font_weight(FontWeight::MEDIUM)
        .child(tr(TextKey::VersionUsageTitle))
        .into_any_element()];
    for (index, usage) in status.usage.iter().enumerate() {
        if index > 0 {
            rows.push(controls::row_separator(theme));
        }
        rows.push(usage_row(usage, theme));
    }
    controls::card(theme, rows)
}

fn usage_row(usage: &ClientVersionUsage, theme: &Theme) -> AnyElement {
    let duration = duration_label(usage.total_seconds);
    let range = if usage.current {
        let since = usage
            .current_since_label
            .as_deref()
            .or(usage.first_used_label.as_deref())
            .unwrap_or_default();
        tr_args(
            TextKey::VersionUsageCurrent,
            &[("time", since), ("duration", &duration)],
        )
    } else {
        tr_args(
            TextKey::VersionUsageRange,
            &[
                (
                    "start",
                    usage.first_used_label.as_deref().unwrap_or_default(),
                ),
                ("end", usage.last_used_label.as_deref().unwrap_or_default()),
                ("duration", &duration),
            ],
        )
    };
    let sessions = (usage.session_count > 1).then(|| {
        tr_args(
            TextKey::VersionUsageSessions,
            &[("count", &usage.session_count.to_string())],
        )
    });

    div()
        .id(SharedString::from(format!(
            "settings-version-usage-row-{}",
            usage.version
        )))
        .debug_selector({
            let version = usage.version.clone();
            move || format!("settings-version-usage-row-{version}")
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .px(px(18.0))
        .py(px(10.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .flex_none()
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg)
                        .child(usage.version.clone()),
                )
                .when(usage.current, |style| {
                    style.child(
                        div()
                            .px(px(6.0))
                            .h(px(17.0))
                            .flex()
                            .items_center()
                            .rounded(px(4.0))
                            .bg(Rgba {
                                a: 0.15,
                                ..theme.accent
                            })
                            .text_size(px(9.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.accent)
                            .child(tr(TextKey::VersionBadgeCurrent)),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(2.0))
                .flex_1()
                .min_w_0()
                .text_size(px(11.0))
                .text_color(theme.muted)
                .child(range)
                .when_some(sessions, |style, sessions| {
                    style.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme.muted)
                            .child(sessions),
                    )
                }),
        )
        .into_any_element()
}

fn duration_label(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        tr_args(
            TextKey::VersionDurationDays,
            &[("days", &days.to_string()), ("hours", &hours.to_string())],
        )
    } else if hours > 0 {
        tr_args(
            TextKey::VersionDurationHours,
            &[
                ("hours", &hours.to_string()),
                ("minutes", &minutes.to_string()),
            ],
        )
    } else if minutes > 0 {
        tr_args(
            TextKey::VersionDurationMinutes,
            &[("minutes", &minutes.to_string())],
        )
    } else {
        tr(TextKey::VersionDurationUnderMinute)
    }
}

fn release_rows(
    status: &ClientVersionStatus,
    selected: Option<&str>,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> Vec<AnyElement> {
    if status.releases.is_empty() {
        return vec![div()
            .px(px(18.0))
            .py(px(24.0))
            .text_size(px(12.0))
            .text_color(theme.muted)
            .child(if status.phase == ClientVersionPhase::Loading {
                tr(TextKey::VersionLoading)
            } else {
                tr(TextKey::VersionEmpty)
            })
            .into_any_element()];
    }
    let total = status.releases.len();
    status
        .releases
        .iter()
        .enumerate()
        .map(|(index, release)| release_row(release, index + 1 < total, selected, theme, cx))
        .collect()
}

fn release_row(
    release: &ClientReleaseInfo,
    divider: bool,
    selected: Option<&str>,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let tag = release.version.clone();
    let is_selected = selected == Some(release.version.as_str());
    let date = release
        .published_at
        .as_deref()
        .map(short_date)
        .unwrap_or_default();
    let mut badges = Vec::new();
    if release.is_current {
        badges.push(badge(tr(TextKey::VersionBadgeCurrent), theme.accent));
    }
    if release.prerelease {
        badges.push(badge(tr(TextKey::VersionPrerelease), theme.warning));
    }
    if release.is_latest && !release.is_current {
        badges.push(badge(tr(TextKey::VersionBadgeLatest), theme.success));
    }
    let meta = if !release.has_asset {
        tr(TextKey::VersionNoAsset)
    } else if !date.is_empty() {
        tr_args(TextKey::VersionPublishedAt, &[("date", &date)])
    } else {
        String::new()
    };
    div()
        .id(SharedString::from(format!("settings-version-row-{tag}")))
        .debug_selector({
            let tag = tag.clone();
            move || format!("settings-version-row-{tag}")
        })
        .flex()
        .items_center()
        .gap(px(12.0))
        .min_h(px(46.0))
        .px(px(18.0))
        .py(px(6.0))
        .when(divider, |style| style.border_b_1())
        .border_color(theme.border)
        .when(is_selected, |style| style.bg(theme.active_bg))
        .cursor_pointer()
        .hover(|style| style.bg(theme.active_bg))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                app.version_select(&tag, cx);
            }),
        )
        .child(radio(is_selected, theme))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .child(release.version.clone()),
                        )
                        .children(badges),
                )
                .when(!meta.is_empty(), |style| {
                    style.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(if release.has_asset {
                                theme.muted
                            } else {
                                theme.danger
                            })
                            .child(meta),
                    )
                }),
        )
        .into_any_element()
}

fn radio(selected: bool, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .size(px(15.0))
        .rounded_full()
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .size(px(7.0))
                .rounded_full()
                .when(selected, |style| style.bg(theme.accent)),
        )
        .into_any_element()
}

fn badge(label: String, color: Rgba) -> AnyElement {
    div()
        .flex_none()
        .h(px(17.0))
        .px(px(6.0))
        .flex()
        .items_center()
        .rounded(px(4.0))
        .bg(Rgba { a: 0.14, ..color })
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .border_1()
        .border_color(Rgba { a: 0.35, ..color })
        .child(label)
        .into_any_element()
}

fn selected_label(app: &GpuiApp) -> String {
    app.selected_version()
        .map(|version| tr_args(TextKey::VersionSelected, &[("version", version)]))
        .unwrap_or_else(|| tr(TextKey::VersionSelectHint))
}

fn install_button(app: &GpuiApp, theme: &Theme, cx: &mut gpui::Context<GpuiApp>) -> AnyElement {
    let status = app.version_status();
    let busy = status.is_some_and(|status| status.busy || status.phase.is_busy());
    let selected = app.selected_version();
    let release = status.and_then(|status| status.selected_release(selected));
    let current = release.is_some_and(|release| release.is_current);
    let has_asset = release.is_some_and(|release| release.has_asset);
    let supported = status.map(|status| status.supported).unwrap_or(true);
    let enabled = !busy && supported && has_asset && !current;
    let label = if release.is_some_and(|release| !release.has_asset) {
        tr(TextKey::VersionNoAsset)
    } else if current {
        tr(TextKey::VersionBadgeCurrent)
    } else {
        tr(TextKey::VersionInstall)
    };
    plain_button(
        "settings-version-install",
        label,
        true,
        enabled,
        theme,
        cx,
        |app, cx| app.install_selected_version(cx),
    )
}

fn progress_row(status: &ClientVersionStatus, theme: &Theme) -> Option<AnyElement> {
    let (label, percent) = match status.phase {
        ClientVersionPhase::Downloading => {
            let percent = status.progress.percent.unwrap_or(0);
            (
                tr_args(
                    TextKey::VersionPhaseDownloading,
                    &[("percent", &percent.to_string())],
                ),
                Some(percent),
            )
        }
        ClientVersionPhase::Verifying => (tr(TextKey::VersionPhaseVerifying), None),
        ClientVersionPhase::Extracting => (tr(TextKey::VersionPhaseExtracting), None),
        ClientVersionPhase::Installing => (tr(TextKey::VersionPhaseInstalling), None),
        ClientVersionPhase::Restarting => (tr(TextKey::VersionPhaseRestarting), None),
        _ => return None,
    };
    let mut children = vec![div()
        .text_size(px(11.5))
        .text_color(theme.fg)
        .child(label)
        .into_any_element()];
    if let Some(percent) = percent {
        let filled = PROGRESS_TRACK * (f32::from(percent) / 100.0).clamp(0.0, 1.0);
        children.push(
            div()
                .mt(px(8.0))
                .h(px(6.0))
                .w(px(PROGRESS_TRACK))
                .rounded(px(3.0))
                .bg(theme.border)
                .child(
                    div()
                        .h_full()
                        .w(px(filled))
                        .rounded(px(3.0))
                        .bg(theme.accent),
                )
                .into_any_element(),
        );
        if let Some(total) = status.progress.total {
            children.push(
                div()
                    .mt(px(4.0))
                    .text_size(px(10.5))
                    .text_color(theme.muted)
                    .child(tr_args(
                        TextKey::VersionProgress,
                        &[
                            ("received", &human_bytes(status.progress.received)),
                            ("total", &human_bytes(total)),
                        ],
                    ))
                    .into_any_element(),
            );
        }
    }
    Some(
        div()
            .id("settings-version-progress")
            .debug_selector(|| "settings-version-progress".into())
            .flex()
            .flex_col()
            .px(px(18.0))
            .py(px(12.0))
            .children(children)
            .into_any_element(),
    )
}

fn restart_notice(
    status: &ClientVersionStatus,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let version = status
        .active_version
        .clone()
        .or_else(|| status.installed_version.clone())
        .unwrap_or_default();
    div()
        .id("settings-version-restart")
        .debug_selector(|| "settings-version-restart".into())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(18.0))
        .py(px(12.0))
        .bg(Rgba {
            a: 0.10,
            ..theme.success
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.0))
                .text_color(theme.fg)
                .child(tr_args(
                    TextKey::VersionInstalledNotice,
                    &[("version", &version)],
                )),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .gap(px(8.0))
                .child(plain_button(
                    "settings-version-later",
                    tr(TextKey::VersionRestartLater),
                    false,
                    true,
                    theme,
                    cx,
                    |app, cx| app.defer_version_restart(cx),
                ))
                .child(plain_button(
                    "settings-version-restart-now",
                    tr(TextKey::VersionRestartNow),
                    true,
                    true,
                    theme,
                    cx,
                    |app, cx| app.restart_version(cx),
                )),
        )
        .into_any_element()
}

fn error_row(error: &str, theme: &Theme) -> AnyElement {
    div()
        .id("settings-version-error")
        .debug_selector(|| "settings-version-error".into())
        .px(px(18.0))
        .py(px(10.0))
        .text_size(px(11.5))
        .text_color(theme.danger)
        .child(tr_args(TextKey::VersionError, &[("message", error)]))
        .into_any_element()
}

fn plain_button(
    id: &'static str,
    label: String,
    primary: bool,
    enabled: bool,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
    action: impl Fn(&mut GpuiApp, &mut gpui::Context<GpuiApp>) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .h(px(26.0))
        .px(px(12.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .border_1()
        .border_color(if primary { theme.accent } else { theme.border })
        .bg(if primary { theme.accent } else { theme.bg })
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if !enabled {
            theme.muted
        } else if primary {
            gpui::rgb(0xffffff)
        } else {
            theme.fg
        })
        .when(!enabled, |style| style.opacity(0.55))
        .when(enabled, |style| {
            style
                .cursor_pointer()
                .hover(|style| {
                    if primary {
                        style.opacity(0.92)
                    } else {
                        style.bg(theme.active_bg)
                    }
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        action(app, cx);
                    }),
                )
        })
        .child(label)
        .into_any_element()
}

fn short_date(raw: &str) -> String {
    raw.split('T').next().unwrap_or(raw).to_string()
}

fn human_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}
