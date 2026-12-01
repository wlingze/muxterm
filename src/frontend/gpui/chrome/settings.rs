//! 设置窗口：左侧分类导航 + 右侧分组卡片 + 固定操作栏。
//!
//! 生产环境位于独立 SettingsWindow（菜单 `Settings ▸ …` / `⌘,` 打开），
//! 无头测试复用同一内容构建器。
//!
//! 用户报障（截图 2 / 3）说这个页面「不好看、点击效果不对」：
//! - 所有选择题都是真下拉（见 `settings_controls`），不再点一下循环一个值；
//! - 字体 / 主题是从系统与 manifest 里列出来的清单，可搜索、带勾选；
//! - 行内是「左标签 + 右控件」，控件列固定宽度，长描述不再把控件挤出面板；
//! - 页面有标题头（图标 + 说明），字段按 Typography / Theme / 其它分组进卡片。

use super::icons::{self, Icon, IconSpec};
use super::settings_controls as controls;
use crate::frontend::gpui::{
    model::settings::{self, SettingsCategory},
    state::{GpuiApp, SettingsFocus},
    theme::Theme,
};
use crate::frontend::utils::i18n::{tr, tr_args, TextKey};
use gpui::{div, prelude::*, px, AnyElement, FontWeight, MouseButton, SharedString};

pub const SETTINGS_WIDTH: f32 = 900.0;
pub const SETTINGS_HEIGHT: f32 = 720.0;
pub const RAIL_WIDTH: f32 = 236.0;
const FOOTER_HEIGHT: f32 = 56.0;

impl GpuiApp {
    /// 无头渲染兼容入口；实际 app 不再在终端上叠一层设置。
    pub(crate) fn render_settings(
        &self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> Option<AnyElement> {
        if !self.settings_open || self.settings_detached {
            return None;
        }
        let viewport = window.viewport_size();
        Some(
            div()
                .id("settings-overlay")
                .debug_selector(|| "settings-overlay".into())
                .occlude()
                .absolute()
                .inset_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id("settings-scrim")
                        .debug_selector(|| "settings-scrim".into())
                        .absolute()
                        .inset_0()
                        .bg(gpui::rgba(0x00000055))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.settings_cancel(cx)),
                        ),
                )
                .child(
                    div()
                        .id("settings-panel")
                        .debug_selector(|| "settings-panel".into())
                        .w(px(
                            SETTINGS_WIDTH.min((f32::from(viewport.width) - 32.0).max(360.0))
                        ))
                        .h(px(
                            SETTINGS_HEIGHT.min((f32::from(viewport.height) - 32.0).max(280.0))
                        ))
                        .rounded_lg()
                        .overflow_hidden()
                        .shadow_lg()
                        .child(self.render_settings_content(window, cx)),
                )
                .into_any_element(),
        )
    }

    #[doc(hidden)]
    pub fn render_settings_content(
        &self,
        _window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let theme = settings_skin(&self.theme().clone());
        let categories = self
            .settings_categories()
            .into_iter()
            .map(|category| category_row(category, self, &theme, cx))
            .collect::<Vec<_>>();
        let page = self
            .settings_selected()
            .map(|category| category_page(&category, self, &theme, cx))
            .unwrap_or_else(|| {
                div()
                    .flex_1()
                    .p_6()
                    .text_color(theme.muted)
                    .child(tr(TextKey::SettingsSearchPreferences))
                    .into_any_element()
            });
        div()
            .id("settings-surface")
            .size_full()
            .relative()
            .flex()
            .text_size(px(13.0))
            .line_height(px(18.0))
            .text_color(theme.fg)
            .bg(theme.chrome_bg)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w(px(RAIL_WIDTH))
                    .h_full()
                    .bg(theme.sidebar_bg)
                    .border_r_1()
                    .border_color(theme.border)
                    .child(rail_header(&theme))
                    .child(settings_search_box(self, &theme, cx))
                    .child(
                        div()
                            .id("settings-categories")
                            .debug_selector(|| "settings-categories".into())
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px(px(10.0))
                            .pt(px(10.0))
                            .pb(px(16.0))
                            .children(categories),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(page)
                    .child(settings_footer(self, &theme, cx)),
            )
            .when(self.settings_project_editor, |element| {
                element.children(self.render_target_editor(cx))
            })
            // 下拉面板：遮罩在内容之上，面板本身用 deferred + anchored 画在
            // 最上层（窗口坐标），所以不会被滚动容器裁掉。
            .when(self.settings_menu.is_some(), |element| {
                element.child(controls::menu_scrim(cx))
            })
            .children(controls::menu_panel(self, &theme, cx))
            .into_any_element()
    }
}

/// 设置页的 chrome 中性色：不借用终端背景，保持系统设置观感。
fn settings_skin(theme: &Theme) -> Theme {
    let mut theme = theme.clone();
    if theme.is_dark {
        theme.chrome_bg = gpui::rgb(0x1c1c1e);
        theme.sidebar_bg = gpui::rgb(0x232325);
        theme.bg = gpui::rgb(0x232325);
        theme.fg = gpui::rgb(0xf2f2f7);
        theme.muted = gpui::rgb(0x99999f);
        theme.border = gpui::rgb(0x3a3a3c);
        theme.active_bg = gpui::rgb(0x3a3a3c);
    } else {
        theme.chrome_bg = gpui::rgb(0xf2f2f4);
        theme.sidebar_bg = gpui::rgb(0xececf0);
        theme.bg = gpui::rgb(0xffffff);
        theme.fg = gpui::rgb(0x1d1d1f);
        theme.muted = gpui::rgb(0x76767c);
        theme.border = gpui::rgb(0xdedee3);
        theme.active_bg = gpui::rgb(0xdedee3);
    }
    theme
}

fn rail_header(theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .px(px(18.0))
        // 透明标题栏下把标题让开 macOS 红绿灯按钮。
        .pt(px(46.0))
        .pb(px(14.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_size(px(17.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child(tr(TextKey::SettingsTitle)),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.muted)
                .child(tr(TextKey::SettingsSubtitle)),
        )
        .into_any_element()
}

fn settings_search_box(
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let focused = app.settings_focus() == SettingsFocus::Search;
    let query = app.settings_query();
    div()
        .id("settings-search")
        .debug_selector(|| "settings-search".into())
        .mx(px(12.0))
        .mb(px(10.0))
        .h(px(28.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .px(px(8.0))
        .rounded(px(7.0))
        .border_1()
        .border_color(if focused { theme.accent } else { theme.border })
        .bg(theme.bg)
        .child(icons::icon_element(
            IconSpec::with_size(Icon::Search, theme.muted, 12.0),
            14.0,
        ))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(12.0))
                .text_color(if query.is_empty() {
                    theme.muted
                } else {
                    theme.fg
                })
                .child(SharedString::from(if query.is_empty() {
                    tr(TextKey::SettingsSearchPlaceholder)
                } else {
                    query.to_string()
                })),
        )
        .cursor_text()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|app, _, _, cx| {
                cx.stop_propagation();
                app.settings_focus_search(cx);
            }),
        )
        .into_any_element()
}

/// 分类图标（与字段内容对应；不认识的分类退回齿轮）。
fn category_icon(id: &str) -> Icon {
    match id {
        "appearance" => Icon::Palette,
        "font" => Icon::TextFormat,
        "runtime" => Icon::Terminal,
        "projects" => Icon::Folder,
        "shortcuts" => Icon::Keyboard,
        "attention" => Icon::Bell,
        "quick_panel" => Icon::Clock,
        "ui" | "platform" => Icon::Sidebar,
        "debug" => Icon::Clock,
        "update" => Icon::Download,
        _ => Icon::Gear,
    }
}

fn category_row(
    category: SettingsCategory,
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let selected = app.settings_draft.selected() == Some(&category.id);
    let id = category.id.clone();
    div()
        .id(SharedString::from(format!("settings-category-{id}")))
        .debug_selector({
            let id = id.clone();
            move || format!("settings-category-{id}")
        })
        .flex()
        .items_center()
        .gap(px(10.0))
        .h(px(32.0))
        .px(px(9.0))
        .my(px(1.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .when(selected, |style| style.bg(theme.active_bg))
        .hover(|style| style.bg(theme.active_bg))
        .child(icons::icon_element(
            IconSpec::with_size(
                category_icon(&id),
                if selected { theme.accent } else { theme.muted },
                16.0,
            ),
            18.0,
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.0))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if selected { theme.accent } else { theme.fg })
                .child(category.title),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, _, _, cx| {
                cx.stop_propagation();
                app.settings_select(&id, cx);
                app.settings_focus_field(0, cx);
            }),
        )
        .into_any_element()
}

/// 字段分成哪些卡片：字体归 Typography，主题归 Theme，其余归 General。
#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldGroup {
    Typography,
    Theme,
    General,
}

impl FieldGroup {
    fn of(path: &str) -> Self {
        if path.starts_with("/font/") {
            Self::Typography
        } else if path.starts_with("/theme/") {
            Self::Theme
        } else {
            Self::General
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Typography => "Typography",
            Self::Theme => "Theme",
            Self::General => "General",
        }
    }
}

fn category_page(
    category: &SettingsCategory,
    app: &GpuiApp,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
) -> AnyElement {
    let focused = match app.settings_focus() {
        SettingsFocus::Field(index) => Some(index),
        _ => None,
    };
    let mut groups: Vec<(FieldGroup, Vec<AnyElement>)> = Vec::new();
    let mut managers: Vec<AnyElement> = Vec::new();
    for (index, field) in category.fields.iter().enumerate() {
        // Projects / Shortcuts 是整页管理器，不塞进固定宽度控件列；
        // 同页的预设 / 主键下拉仍然按普通行画在上面。
        match field.control {
            settings::ControlKind::ProjectEditor => {
                managers.push(super::settings_managers::projects(app, theme, cx));
                continue;
            }
            settings::ControlKind::ShortcutEditor => {
                managers.push(super::settings_managers::shortcuts(app, theme, cx));
                continue;
            }
            _ => {}
        }
        let group = FieldGroup::of(&field.path);
        let row = controls::field_row(field, index, focused == Some(index), app, theme, cx);
        match groups.iter_mut().find(|(existing, _)| *existing == group) {
            Some((_, rows)) => {
                // 同一张卡片里的行用细线分开，页面之间有清楚的阅读节奏。
                rows.push(controls::row_separator(theme));
                rows.push(row);
            }
            None => groups.push((group, vec![row])),
        }
    }
    let mut sections: Vec<AnyElement> = Vec::new();
    for (group, rows) in groups {
        sections.push(section_heading(group.title(), theme));
        sections.push(controls::card(theme, rows));
    }
    if category.id == "update" {
        sections.push(section_heading(&tr(TextKey::SettingsVersion), theme));
        sections.push(super::settings_versions::version_section(app, theme, cx));
    }
    sections.extend(managers);
    page_shell(
        category,
        theme,
        div()
            .flex()
            .flex_col()
            // 这一层是「百分比能解析」的最后一级（父级滚动容器宽度确定）。
            // 再往下的卡片 / 行必须靠 stretch，不能继续写 `w_full()`，
            // 否则会退化成 max-content（用户报障截图：标签压成一列单字）。
            .w_full()
            .min_w_0()
            .gap(px(18.0))
            .children(sections)
            .into_any_element(),
    )
}

/// 页面骨架：标题头 + 可滚动内容。
fn page_shell(category: &SettingsCategory, theme: &Theme, body: AnyElement) -> AnyElement {
    div()
        .id("settings-page")
        .debug_selector(|| "settings-page".into())
        .flex_1()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_none()
                .px(px(28.0))
                .pt(px(24.0))
                .pb(px(16.0))
                .flex()
                .items_center()
                .gap(px(12.0))
                .child(
                    div()
                        .flex_none()
                        .size(px(34.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(9.0))
                        .bg(gpui::Rgba {
                            a: 0.12,
                            ..theme.accent
                        })
                        .child(icons::icon_element(
                            IconSpec::with_size(category_icon(&category.id), theme.accent, 17.0),
                            20.0,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(category.title.clone()),
                        )
                        .when(!category.description.is_empty(), |style| {
                            style.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.muted)
                                    .child(category.description.clone()),
                            )
                        }),
                ),
        )
        .child(
            div()
                .id("settings-page-scroll")
                .debug_selector(|| "settings-page-scroll".into())
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(28.0))
                .pb(px(24.0))
                .child(body),
        )
        .into_any_element()
}

pub(super) fn section_heading(title: &str, theme: &Theme) -> AnyElement {
    div()
        .pb(px(6.0))
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.muted)
        .child(SharedString::from(title.to_uppercase()))
        .into_any_element()
}

fn settings_footer(app: &GpuiApp, theme: &Theme, cx: &mut gpui::Context<GpuiApp>) -> AnyElement {
    let pending = app.settings_discard_pending();
    let count = app
        .settings_value("/projects")
        .and_then(|value| value.as_array().map(Vec::len))
        .unwrap_or(0);
    let summary = app.settings_error.clone().unwrap_or_else(|| {
        if pending {
            tr(TextKey::SettingsDiscardUnsavedChanges)
        } else if app.settings_dirty() {
            tr(TextKey::SettingsUnsaved)
        } else {
            tr_args(
                TextKey::SettingsSyncedWithCore,
                &[("count", &count.to_string())],
            )
        }
    });
    let mut buttons = Vec::new();
    if pending {
        buttons.push(button(
            "settings-keep-editing",
            tr(TextKey::SettingsKeepEditing),
            false,
            theme,
            cx,
            |app, cx| app.settings_keep_editing(cx),
        ));
        buttons.push(button(
            "settings-discard",
            tr(TextKey::SettingsDiscard),
            true,
            theme,
            cx,
            |app, cx| app.settings_confirm_discard(cx),
        ));
    } else {
        buttons.push(button(
            "settings-cancel",
            tr(TextKey::SettingsCancel),
            false,
            theme,
            cx,
            |app, cx| app.settings_cancel(cx),
        ));
        buttons.push(button(
            "settings-apply",
            tr(TextKey::SettingsApply),
            true,
            theme,
            cx,
            |app, cx| app.settings_apply_and_close(cx),
        ));
    }
    div()
        .id("settings-footer")
        .debug_selector(|| "settings-footer".into())
        .flex_none()
        .h(px(FOOTER_HEIGHT))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(28.0))
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.sidebar_bg)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(11.0))
                .text_color(if app.settings_error.is_some() {
                    theme.danger
                } else {
                    theme.muted
                })
                .child(summary),
        )
        .child(div().flex_none().flex().gap(px(8.0)).children(buttons))
        .into_any_element()
}

pub(super) fn button(
    id: &'static str,
    label: String,
    primary: bool,
    theme: &Theme,
    cx: &mut gpui::Context<GpuiApp>,
    action: impl Fn(&mut GpuiApp, &mut gpui::Context<GpuiApp>) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .flex_none()
        .h(px(28.0))
        .px(px(14.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(7.0))
        .border_1()
        .border_color(if primary { theme.accent } else { theme.border })
        .bg(if primary { theme.accent } else { theme.bg })
        .shadow_sm()
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if primary {
            gpui::rgb(0xffffff)
        } else {
            theme.fg
        })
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
        .child(label)
        .into_any_element()
}
