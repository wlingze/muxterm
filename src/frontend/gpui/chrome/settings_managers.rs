//! 全宽 Projects / Shortcuts 管理器。不能塞进普通表单的固定宽度控件列。
//!
//! 快捷键页参照 Rex / gorex / VS Code 的做法：
//! - 按 Tabs / Panes / Workspaces / Panels / Edit / Window / Application 分组；
//! - 每个动作一行，右侧是键位 chip（点一下就进入录制）；
//! - 自定义过的行才出现「恢复」；键位点 × 直接清空（禁用该动作）；
//! - 录制时整行高亮并提示 Esc 取消，冲突在页头统一报错，绝不静默改键。

use super::settings::button;
use super::settings_controls as controls;
use crate::frontend::gpui::{
    model::{settings, shortcut_editor, workspace_picker::ProjectList},
    state::GpuiApp,
    theme::Theme,
};
use gpui::{div, prelude::*, px, AnyElement, FontWeight, MouseButton, SharedString};

pub(super) fn projects(
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let projects = ProjectList::new(
        &app.settings_value("/projects")
            .unwrap_or_else(|| serde_json::json!([])),
    )
    .configs();
    let total = projects.len();
    let rows = projects
        .into_iter()
        .enumerate()
        .map(|(index, config)| {
            let edit = config.clone();
            let delete = config.clone();
            let detail = format!(
                "{} · {} · {}",
                config.runtime.label().to_lowercase(),
                config.transport.label(),
                config.path
            );
            div()
                .id(SharedString::from(format!("settings-project-{index}")))
                .debug_selector(move || format!("settings-project-{index}"))
                .flex()
                .items_center()
                .gap(px(12.0))
                .min_h(px(58.0))
                .px(px(18.0))
                .py(px(10.0))
                // 最后一行不画分隔线：卡片自己有描边。
                .when(index + 1 < total, |style| style.border_b_1())
                .border_color(theme.border)
                .cursor_pointer()
                .hover(|style| style.bg(theme.active_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        app.settings_edit_project(Some(&edit), cx);
                    }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .child(config.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.muted)
                                .truncate()
                                .child(SharedString::from(detail)),
                        ),
                )
                .child(row_button(
                    format!("settings-project-delete-{index}"),
                    settings::localized("settings_project_delete", "Delete"),
                    theme,
                    cx,
                    move |app, cx| app.settings_delete_project(&delete, cx),
                ))
                .into_any_element()
        })
        .collect::<Vec<_>>();
    div()
        .id("settings-control-projects")
        .debug_selector(|| "settings-control-projects".into())
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(controls::card(
            theme,
            vec![div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .p(px(12.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .line_height(px(16.0))
                        .text_color(theme.muted)
                        .child(settings::localized(
                            "settings_project_hint",
                            "Reusable launch profiles shared by Open. Click a row to edit; Apply saves your changes.",
                        )),
                )
                .child(button(
                    "settings-project-new",
                    settings::localized("settings_new_project", "New project…"),
                    false,
                    theme,
                    cx,
                    |app, cx| app.settings_edit_project(None, cx),
                ))
                .into_any_element()],
        ))
        .child(controls::card(theme, {
            if rows.is_empty() {
                vec![div()
                    .px(px(16.0))
                    .py(px(28.0))
                    .text_size(px(12.0))
                    .text_color(theme.muted)
                    .child(settings::localized(
                        "settings_projects_empty",
                        "No projects yet. Create a launch profile to get started.",
                    ))
                    .into_any_element()]
            } else {
                rows
            }
        }))
        .into_any_element()
}

pub(super) fn shortcuts(
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    /// 键位列固定宽度：不同行绑定数量不同，列也不能左右跳。
    /// 宽到能容下 Linux/Windows 上四枚 “Alt + …” 键帽。
    const KEYS_COLUMN: f32 = 208.0;
    /// 行尾操作区固定宽度：悬停时出现 Restore / Disable 也不挤动键位。
    const ACTIONS_COLUMN: f32 = 120.0;
    let map = shortcut_editor::ShortcutMap::from_values(app.settings_draft.values());
    let overrides = app
        .settings_value("/shortcuts/overrides")
        .unwrap_or_else(|| serde_json::json!([]));
    let qwerty = app
        .settings_value("/shortcuts/preset")
        .and_then(|value| value.as_str().map(|value| value == "qwerty"))
        .unwrap_or(false);
    let rows = app.shortcut_rows();
    // 分组顺序固定：Tabs → Panes → … 与 `catalog()` 的排序一致。
    let mut groups: Vec<(&'static str, Vec<AnyElement>)> = Vec::new();
    for row in rows {
        let action = row.action;
        let id = row.id.clone();
        // 菜单专属动作不在配置文件里，只展示默认键。
        let configurable = crate::frontend::gpui::model::shortcuts::action_name(action).is_some();
        let recording = app.shortcut_editor.recording == Some(action);
        let customized = overrides
            .as_array()
            .is_some_and(|rows| rows.iter().any(|item| item["action"].as_str() == Some(&id)));
        let chords = map.chords(action);
        let labels: Vec<String> = chords
            .iter()
            .map(|chord| shortcut_editor::label(chord, qwerty))
            .collect();
        let mut chips: Vec<AnyElement> =
            labels.iter().map(|label| key_chip(label, theme)).collect();
        if recording {
            chips = vec![div()
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(theme.accent)
                .bg(gpui::Rgba {
                    a: 0.10,
                    ..theme.accent
                })
                .text_size(px(11.0))
                .text_color(theme.accent)
                .child(settings::localized(
                    "settings_shortcut_press_keys",
                    "Press keys…",
                ))
                .into_any_element()];
        } else if chips.is_empty() {
            chips.push(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.muted)
                    .child(settings::localized(
                        "settings_shortcut_disabled",
                        "Disabled",
                    ))
                    .into_any_element(),
            );
        }
        let record_action = action;
        let disable_action = action;
        let restore_action = action;
        let mut trailing: Vec<AnyElement> = Vec::new();
        if configurable && customized && !recording {
            trailing.push(row_button(
                format!("settings-shortcut-restore-{id}"),
                settings::localized("settings_shortcut_restore", "Restore"),
                theme,
                cx,
                move |app, cx| app.settings_restore_shortcut(restore_action, cx),
            ));
        }
        if configurable && !recording {
            trailing.push(row_button(
                format!("settings-shortcut-disable-{id}"),
                settings::localized("settings_shortcut_disable", "Disable"),
                theme,
                cx,
                move |app, cx| app.settings_disable_shortcut(disable_action, cx),
            ));
        }
        let entry = div()
            .id(SharedString::from(format!("settings-shortcut-{id}")))
            .debug_selector({
                let id = id.clone();
                move || format!("settings-shortcut-{id}")
            })
            .group("shortcut-row")
            .flex()
            .items_center()
            .gap(px(12.0))
            .min_h(px(44.0))
            .px(px(18.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(theme.border)
            .when(recording, |style| {
                style.bg(gpui::Rgba {
                    a: 0.06,
                    ..theme.accent
                })
            })
            .when(configurable, |style| {
                style.hover(|style| style.bg(theme.active_bg))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(if configurable { theme.fg } else { theme.muted })
                    .child(row.title.clone()),
            )
            .child(
                div()
                    .id(SharedString::from(format!("settings-shortcut-keys-{id}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("settings-shortcut-keys-{id}")
                    })
                    .w(px(KEYS_COLUMN))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .children(chips)
                    .when(configurable, |style| {
                        style.cursor_pointer().on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |app, _, _, cx| {
                                cx.stop_propagation();
                                app.settings_start_recording(record_action, cx);
                            }),
                        )
                    }),
            )
            .child(
                div()
                    .w(px(ACTIONS_COLUMN))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(4.0))
                    // 行内操作只在悬停时出现，列表保持安静。
                    .opacity(0.0)
                    .group_hover("shortcut-row", |style| style.opacity(1.0))
                    .children(trailing),
            )
            .into_any_element();
        match groups.iter_mut().find(|(name, _)| *name == row.category) {
            Some((_, entries)) => entries.push(entry),
            None => groups.push((row.category, vec![entry])),
        }
    }
    let sections: Vec<AnyElement> = groups
        .into_iter()
        .map(|(name, rows)| {
            div()
                .flex()
                .flex_col()
                .child(super::settings::section_heading(name, theme))
                .child(controls::card(theme, rows))
                .into_any_element()
        })
        .collect();

    div()
        .id("settings-shortcut-manager")
        .debug_selector(|| "settings-shortcut-manager".into())
        .flex()
        .flex_col()
        .gap(px(18.0))
        .child(controls::card(
            theme,
            vec![div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .p(px(12.0))
                .child(
                    div()
                        .id("settings-shortcut-search")
                        .debug_selector(|| "settings-shortcut-search".into())
                        .flex_1()
                        .min_w_0()
                        .h(px(30.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .px(px(10.0))
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(if app.shortcut_editor.searching {
                            theme.accent
                        } else {
                            theme.border
                        })
                        .bg(theme.settings_field(false))
                        .cursor_text()
                        .text_size(px(12.0))
                        .text_color(if app.shortcut_editor.query.is_empty() {
                            theme.muted
                        } else {
                            theme.fg
                        })
                        .child(if app.shortcut_editor.query.is_empty() {
                            settings::localized("settings_shortcut_search", "Search actions or shortcuts")
                        } else {
                            app.shortcut_editor.query.clone()
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|app, _, _, cx| {
                                cx.stop_propagation();
                                app.shortcut_editor.searching = true;
                                app.shortcut_editor.recording = None;
                                cx.notify();
                            }),
                        ),
                )
                .child(button(
                    "settings-shortcuts-restore-all",
                    settings::localized("settings_shortcuts_reset_all", "Restore All"),
                    false,
                    theme,
                    cx,
                    |app, cx| app.settings_restore_all_shortcuts(cx),
                ))
                .into_any_element()],
        ))
        .child(
            div()
                .text_size(px(11.5))
                .line_height(px(17.0))
                .text_color(theme.muted)
                .child(settings::localized(
                    "settings_shortcut_hand_position_hint",
                    "Default shortcuts are anchored to Colemak physical positions; the QWERTY preset shows the same keys with QWERTY labels.",
                )),
        )
        .when_some(app.shortcut_editor.error.clone(), |element, error| {
            element.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .bg(gpui::Rgba {
                        a: 0.10,
                        ..theme.danger
                    })
                    .text_size(px(11.5))
                    .text_color(theme.danger)
                    .child(error),
            )
        })
        .when(app.shortcut_rows().is_empty(), |element| {
            element.child(
                div()
                    .py_4()
                    .text_size(px(12.0))
                    .text_color(theme.muted)
                    .child(settings::localized("settings_no_results", "No matching actions")),
            )
        })
        .children(sections)
        .into_any_element()
}

/// 键位 chip：等宽字体、浅底描边，像键盘键帽。
fn key_chip(label: &str, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .h(px(22.0))
        .flex()
        .items_center()
        .px(px(7.0))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.settings_field(false))
        .text_size(px(11.0))
        .text_color(theme.fg)
        .child(SharedString::from(label.to_string()))
        .into_any_element()
}

fn row_button(
    id: String,
    label: String,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
    action: impl Fn(&mut GpuiApp, &mut gpui::Context<GpuiApp>) + 'static,
) -> AnyElement {
    div()
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id.clone())
        .flex_none()
        .h(px(22.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.bg)
        .text_size(px(11.0))
        .text_color(theme.muted)
        .cursor_pointer()
        .hover(|style| style.bg(theme.active_bg).text_color(theme.fg))
        .child(label)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                action(app, cx);
            }),
        )
        .into_any_element()
}
