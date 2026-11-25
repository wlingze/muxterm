//! 设置页的通用控件：分组卡片、行、开关、下拉、步进、文本框、下拉面板。
//!
//! 用户报障（截图 2 / 3）：以前的「下拉框」点一下就循环到下一个值，字体只能
//! 手打。现在所有选择题都是真下拉：点开一张列表，点选 / 方向键 + 回车 / Esc。
//!
//! 视觉参照 Rex / gorex 与 macOS 系统设置：内容一栏是圆角卡片，每行左标签
//! 右控件；下拉面板浮在触发点下方，带搜索（字体）、分组标题与勾选。

use gpui::{div, prelude::*, px, AnyElement, FontWeight, MouseButton, SharedString};

use super::icons::{self, Icon, IconSpec};
use crate::frontend::gpui::{
    model::settings::{self, ControlKind, SettingsField},
    state::GpuiApp,
    theme::Theme,
};
use crate::frontend::utils::i18n::{tr, TextKey};

/// 控件列宽：普通下拉 / 文本框统一宽度，字体下拉更宽。
pub const CONTROL_WIDTH: f32 = 210.0;
pub const FONT_CONTROL_WIDTH: f32 = 240.0;
/// 行高与内边距。
pub const ROW_HEIGHT: f32 = 58.0;
/// 标签列的最小宽度：再窄就把右侧控件换到下一行。
pub const LABEL_MIN_WIDTH: f32 = 160.0;
const FIELD_HEIGHT: f32 = 30.0;

/// 一张分组卡片：圆角、描边、白底（深色主题下用更亮的底色）。
pub(super) fn card(theme: &Theme, rows: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        // 不要 `w_full()`：卡片宽度由父列 stretch 决定。gpui 里百分比宽度
        // 遇到 stretch 出来的父宽会退化成 max-content，卡片就被内容撑成一条
        // 窄缝（用户报障截图：标签压成一列单字）。
        .min_w_0()
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.bg)
        .overflow_hidden()
        .children(rows)
        .into_any_element()
}

/// 卡片里的分隔线（最后一行不画，由调用方控制）。
pub(super) fn row_separator(theme: &Theme) -> AnyElement {
    // 宽度交给父列 stretch：这里再写 `w_full()` 会因为百分比无法链式解析
    // 退化成 max-content，1px 线直接消失。
    div().h(px(1.0)).bg(theme.border).into_any_element()
}

/// 一行设置：左侧标题 + 说明，右侧控件。
pub(super) fn field_row(
    field: &SettingsField,
    index: usize,
    focused: bool,
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let control = field_control(field, index, app, theme, cx);
    let description = field.description();
    div()
        .id(SharedString::from(format!("settings-field-{}", field.path)))
        .debug_selector({
            let path = field.path.clone();
            move || format!("settings-field-{path}")
        })
        .flex()
        // 窄窗口时允许控件换行，而不是把标签挤成一字一行。
        .flex_wrap()
        .items_center()
        .gap(px(20.0))
        .px(px(18.0))
        .py(px(14.0))
        .min_h(px(ROW_HEIGHT))
        .min_w_0()
        .when(focused, |style| {
            style.bg(gpui::Rgba {
                a: 0.04,
                ..theme.accent
            })
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                app.settings_focus_field(index, cx);
            }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .flex_1()
                .min_w_0()
                // 窄窗口时宁可让控件换到下一行，也不能把标签压成一字一行。
                .min_w(px(LABEL_MIN_WIDTH))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .child(field.title()),
                )
                .when(!description.is_empty(), |style| {
                    style.child(
                        div()
                            .text_size(px(11.5))
                            .line_height(px(16.0))
                            .text_color(theme.muted)
                            .child(description),
                    )
                }),
        )
        .child(div().flex_none().flex().justify_end().child(control))
        .into_any_element()
}

/// 某一行的控件。
pub(super) fn field_control(
    field: &SettingsField,
    index: usize,
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let value = app.settings_value(&field.path);
    let editing = app
        .settings_edit()
        .filter(|edit| edit.path == field.path)
        .map(|edit| edit.buffer.clone());
    let is_editing = editing.is_some();
    let open = app
        .settings_menu
        .as_ref()
        .is_some_and(|menu| menu.path == field.path);
    match field.control {
        ControlKind::Switch => switch_control(&field.path, index, app, theme, cx),
        ControlKind::Select | ControlKind::ThemePicker => dropdown_control(
            field,
            theme,
            value.as_ref().and_then(serde_json::Value::as_str),
            open,
            CONTROL_WIDTH,
            app.settings_control_bounds.clone(),
            cx,
        ),
        ControlKind::FontPicker => {
            let current = value
                .as_ref()
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            let label = current
                .clone()
                .unwrap_or_else(|| tr(TextKey::SettingsFontPick));
            dropdown_shell(
                &field.path,
                DropdownLabel {
                    text: label,
                    family: current.map(SharedString::from),
                },
                open,
                FONT_CONTROL_WIDTH,
                theme,
                app.settings_control_bounds.clone(),
                cx,
            )
        }
        ControlKind::Number => number_control(field, app, theme, cx),
        _ => {
            let display = editing.unwrap_or_else(|| match field.control {
                // 数组字段在文本框里用分隔符展开，而不是显示 JSON 方括号。
                ControlKind::FontFallback => value
                    .as_ref()
                    .and_then(serde_json::Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default(),
                ControlKind::Multiline => value
                    .as_ref()
                    .and_then(serde_json::Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default(),
                _ => settings::display_value(value.as_ref()),
            });
            text_control(field, index, display, is_editing, theme, cx)
        }
    }
}

/// 开关：点一次取反（不再依赖「行焦点 + 空格」）。
fn switch_control(
    path: &str,
    index: usize,
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let on = app
        .settings_value(path)
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let id = SharedString::from(format!("settings-control-{path}"));
    let debug = format!("settings-control-{path}");
    div()
        .id(id)
        .debug_selector(move || debug)
        .flex_none()
        .w(px(38.0))
        .h(px(22.0))
        .p(px(2.0))
        .flex()
        .items_center()
        .when(on, |style| style.justify_end())
        .rounded_full()
        .bg(if on { theme.accent } else { theme.active_bg })
        .border_1()
        .border_color(if on { theme.accent } else { theme.border })
        .cursor_pointer()
        .child(
            div()
                .size(px(18.0))
                .rounded_full()
                .bg(gpui::rgb(0xffffff))
                .shadow_sm(),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                app.settings_cycle_field(index, 1, cx);
            }),
        )
        .into_any_element()
}

/// 下拉（枚举字段）：显示当前值，点击弹出列表。
fn dropdown_control(
    field: &SettingsField,
    theme: &Theme,
    current: Option<&str>,
    open: bool,
    width: f32,
    bounds: ControlBounds,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let label = field.option_text(current);
    dropdown_shell(
        &field.path,
        DropdownLabel {
            text: if label.is_empty() {
                "—".to_string()
            } else {
                label
            },
            family: None,
        },
        open,
        width,
        theme,
        bounds,
        cx,
    )
}

/// 下拉显示的文字与字体（字体选择器要用当前字体预览）。
struct DropdownLabel {
    text: String,
    family: Option<SharedString>,
}

/// 设置页控件的测量缓存：控件路径 → 最近一帧的窗口边界。
pub(super) type ControlBounds =
    std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, gpui::Bounds<gpui::Pixels>>>>;

/// 下拉外观：文案 + chevron；点击弹出面板。
///
/// 面板贴住控件盒子（左边缘与宽度对齐、底边下方 4px），不能拿鼠标点
/// 在哪里当锚点——那样靠右点一下，列表就会跑到控件左边去。
fn dropdown_shell(
    path: &str,
    label: DropdownLabel,
    open: bool,
    width: f32,
    theme: &Theme,
    bounds: ControlBounds,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let id = SharedString::from(format!("settings-control-{path}"));
    let debug = format!("settings-control-{path}");
    let path = path.to_string();
    let measure_path = path.clone();
    let click_path = path.clone();
    let measured = bounds.clone();
    let click_bounds = bounds;
    let trigger = div()
        .id(id)
        .debug_selector(move || debug)
        .w_full()
        .h_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .px(px(10.0))
        .rounded(px(7.0))
        .border_1()
        .border_color(if open { theme.accent } else { theme.border })
        .bg(theme.settings_field(open))
        .cursor_pointer()
        .hover(|style| style.border_color(theme.accent))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, event: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                let anchor = click_bounds
                    .borrow()
                    .get(&click_path)
                    .map(|bounds| (f32::from(bounds.left()), f32::from(bounds.bottom())))
                    .unwrap_or((f32::from(event.position.x), f32::from(event.position.y)));
                app.settings_open_menu(&click_path, anchor, width, cx);
            }),
        )
        .child({
            let text = div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(12.5))
                .child(SharedString::from(label.text));
            match label.family {
                Some(family) => text.font(gpui::font(family)),
                None => text,
            }
        })
        .child(icons::icon_element(
            IconSpec::with_size(Icon::ChevronDown, theme.muted, 11.0),
            12.0,
        ));
    div()
        .relative()
        .flex_none()
        .w(px(width))
        .h(px(FIELD_HEIGHT))
        .child(trigger)
        .child(
            gpui::canvas(
                move |bounds, _, _| {
                    measured.borrow_mut().insert(measure_path.clone(), bounds);
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        )
        .into_any_element()
}

/// 数字：− / 值 / + 三段，点一次动一档。
fn number_control(
    field: &SettingsField,
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let path = field.path.clone();
    let value = app
        .settings_value(&path)
        .map(|value| settings::display_value(Some(&value)))
        .unwrap_or_else(|| "—".to_string());
    let debug = format!("settings-control-{path}");
    let increase_path = path.clone();
    div()
        .id(SharedString::from(format!("settings-control-{path}")))
        .debug_selector(move || debug)
        .flex_none()
        .w(px(132.0))
        .h(px(FIELD_HEIGHT))
        .flex()
        .items_center()
        .rounded(px(7.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.settings_field(false))
        .overflow_hidden()
        .child(stepper_button(
            format!("settings-step-down-{path}"),
            "−",
            path,
            -1,
            theme,
            cx,
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.5))
                .child(SharedString::from(value)),
        )
        .child(stepper_button(
            format!("settings-step-up-{increase_path}"),
            "+",
            increase_path,
            1,
            theme,
            cx,
        ))
        .into_any_element()
}

fn stepper_button(
    id: String,
    label: &'static str,
    path: String,
    delta: i32,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    div()
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id.clone())
        .flex_none()
        .w(px(30.0))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(14.0))
        .text_color(theme.muted)
        .cursor_pointer()
        .hover(|style| style.bg(theme.active_bg).text_color(theme.fg))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                app.settings_step_path(&path, delta, cx);
            }),
        )
        .child(label)
        .into_any_element()
}

/// 文本 / 多行 / 目录 / 字体回退：点一下进入编辑，键盘直接写。
fn text_control(
    field: &SettingsField,
    index: usize,
    display: String,
    editing: bool,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let multiline = field.control == ControlKind::Multiline;
    let debug = format!("settings-control-{}", field.path);
    div()
        .id(SharedString::from(debug.clone()))
        .debug_selector({
            let debug = debug.clone();
            move || debug.clone()
        })
        .flex_none()
        .w(px(CONTROL_WIDTH))
        .when(multiline, |style| style.h(px(64.0)))
        .when(!multiline, |style| style.h(px(FIELD_HEIGHT)))
        .flex()
        .items_center()
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(7.0))
        .border_1()
        .border_color(if editing { theme.accent } else { theme.border })
        .bg(theme.settings_field(false))
        .text_size(px(12.5))
        .line_height(px(16.0))
        .text_color(if display == settings::display_value(None) {
            theme.muted
        } else {
            theme.fg
        })
        .truncate()
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                app.settings_focus_field(index, cx);
            }),
        )
        .child(SharedString::from(display))
        .into_any_element()
}

/// 下拉面板：浮在触发点下方，可搜索、可键盘导航。
pub(super) fn menu_panel(
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> Option<AnyElement> {
    use crate::frontend::gpui::model::settings_menu::MenuSource;
    let menu = app.settings_menu.as_ref()?;
    let mut rows: Vec<AnyElement> = Vec::new();
    if menu.searchable {
        let query = menu.query.clone();
        rows.push(
            div()
                .flex_none()
                .px(px(10.0))
                .py(px(8.0))
                .border_b_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(icons::icon_element(
                    IconSpec::with_size(Icon::Search, theme.muted, 11.0),
                    12.0,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(if query.is_empty() {
                            theme.muted
                        } else {
                            theme.fg
                        })
                        .child(SharedString::from(if query.is_empty() {
                            tr(TextKey::SettingsFontSearch)
                        } else {
                            query
                        })),
                )
                .into_any_element(),
        );
    }
    let indices = menu.indices();
    if indices.is_empty() {
        rows.push(
            div()
                .px(px(12.0))
                .py(px(14.0))
                .text_size(px(12.0))
                .text_color(theme.muted)
                .child(tr(TextKey::SettingsNoResults))
                .into_any_element(),
        );
    }
    let mut last_group: Option<bool> = None;
    for index in indices {
        let Some(option) = menu.options.get(index) else {
            continue;
        };
        if menu.source == MenuSource::Font && last_group != Some(option.monospace) {
            last_group = Some(option.monospace);
            rows.push(group_header(
                if option.monospace {
                    tr(TextKey::SettingsFontMonospace)
                } else {
                    tr(TextKey::SettingsFontOther)
                },
                theme,
            ));
        }
        let highlighted = menu.highlight == index;
        let selected = option.selected;
        let value = option.value.clone();
        let path = menu.path.clone();
        let label = option.label.clone();
        let detail = option.detail.clone();
        let preview_family =
            (menu.source == MenuSource::Font).then(|| SharedString::from(value.clone()));
        let id = format!("settings-option-{index}");
        let option_row = div()
            .id(SharedString::from(id.clone()))
            .debug_selector(move || id.clone())
            .flex()
            .items_center()
            .gap(px(8.0))
            .h(px(28.0))
            .px(px(10.0))
            .mx(px(4.0))
            .rounded(px(5.0))
            .cursor_pointer()
            .when(highlighted, |style| style.bg(theme.active_bg))
            .on_mouse_move(cx.listener(move |app, _, _, cx| {
                app.settings_hover_menu(index, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |app, _, _, cx| {
                    cx.stop_propagation();
                    app.settings_pick_menu_value(&path, &value, cx);
                }),
            )
            .child(
                div()
                    .w(px(12.0))
                    .flex_none()
                    .when(selected, |style| {
                        style.child(icons::icon_element(
                            IconSpec::with_size(Icon::Check, theme.accent, 11.0),
                            12.0,
                        ))
                    })
                    .into_any_element(),
            )
            .child({
                let text = div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(if selected { theme.accent } else { theme.fg })
                    .child(SharedString::from(label));
                match preview_family {
                    Some(family) => text.font(gpui::font(family)),
                    None => text,
                }
            })
            .when(!detail.is_empty(), |style| {
                style.child(
                    div()
                        .flex_none()
                        .text_size(px(10.5))
                        .text_color(theme.muted)
                        .child(SharedString::from(detail)),
                )
            });
        rows.push(option_row.into_any_element());
    }
    let panel = div()
        .id("settings-menu")
        .debug_selector(|| "settings-menu".into())
        .w(px(menu.width))
        .max_h(px(340.0))
        .flex()
        .flex_col()
        .py(px(4.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.bg)
        .shadow_lg()
        .overflow_hidden()
        .child(
            div()
                .id("settings-menu-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .children(rows),
        );
    let anchor = menu.anchor;
    Some(
        gpui::deferred(
            gpui::anchored()
                .position_mode(gpui::AnchoredPositionMode::Window)
                .position(gpui::point(px(anchor.0), px(anchor.1)))
                .offset(gpui::point(px(0.0), px(4.0)))
                .child(panel),
        )
        .into_any_element(),
    )
}

fn group_header(label: String, theme: &Theme) -> AnyElement {
    div()
        .px(px(12.0))
        .pt(px(8.0))
        .pb(px(4.0))
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.muted)
        .child(SharedString::from(label.to_uppercase()))
        .into_any_element()
}

/// 点击面板外面关闭：整窗透明遮罩，盖住设置内容但不挡面板。
pub(super) fn menu_scrim(cx: &mut gpui::Context<GpuiApp>) -> AnyElement {
    div()
        .id("settings-menu-scrim")
        .debug_selector(|| "settings-menu-scrim".into())
        .absolute()
        .inset_0()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|app, _, _, cx| {
                cx.stop_propagation();
                app.settings_close_menu(cx);
            }),
        )
        .into_any_element()
}
