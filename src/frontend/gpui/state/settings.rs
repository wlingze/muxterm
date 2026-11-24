//! 独立设置窗口的交互。项目列表只编辑草稿，不会顺带打开 workspace。
use super::GpuiApp;
use crate::frontend::gpui::{
    model::{quick_connect::TargetConfig, settings::ControlKind, workspace_picker::ProjectList},
    terminal::KeyPress,
};
use gpui::{Context, KeyDownEvent, Window};

impl GpuiApp {
    pub fn settings_edit_project(&mut self, config: Option<&TargetConfig>, cx: &mut Context<Self>) {
        self.open_target_editor(config, cx);
        if config.is_none() {
            self.target_editor =
                Some(crate::frontend::gpui::model::target_editor::TargetEditor::new_project());
        }
        self.settings_project_editor = true;
        self.target_editor_focus =
            crate::frontend::gpui::model::target_editor::TargetEditorFocus::Name;
        cx.notify();
    }

    pub fn settings_delete_project(&mut self, config: &TargetConfig, cx: &mut Context<Self>) {
        let mut projects = ProjectList::new(
            &self
                .settings_value("/projects")
                .unwrap_or_else(|| serde_json::json!([])),
        );
        projects.remove(config);
        self.settings_set("/projects", projects.value(), cx);
    }

    /// 菜单 / `⌘,` 的统一入口：打开（或聚焦）设置窗口，可带目标分类。
    ///
    /// manifest 与当前值都来自 Core 的一次 describe；拿不到就开空窗口，
    /// 不编造一份配置树。无头测试用 `open_settings` 直接注入。
    pub(crate) fn open_settings_action(
        &mut self,
        category: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(handle) = self.settings_window {
            if handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
            {
                // 窗口已经开着：只换分类，不重新拉配置（草稿可能还没 Apply）。
                if let Some(category) = category {
                    self.settings_select(category, cx);
                }
                return true;
            }
            self.settings_window = None;
        }
        if self.settings_open {
            if let Some(category) = category {
                self.settings_select(category, cx);
            }
            return true;
        }
        let snapshot = self
            .pump
            .as_ref()
            .and_then(|pump| pump.client().config_describe().ok());
        match snapshot {
            Some(snapshot) => self.open_settings(&snapshot.manifest, &snapshot.values, cx),
            None => {
                self.open_settings(
                    &serde_json::json!({ "groups": [] }),
                    &serde_json::json!({}),
                    cx,
                );
            }
        }
        if let Some(category) = category {
            self.settings_select(category, cx);
        }
        if self.pump.is_some() {
            let _ = self.detach_settings_window(cx);
        }
        true
    }

    /// 菜单 `Settings ▸ Appearance`：写 `theme.name` 并等下一轮事件泵重读。
    pub fn set_appearance(
        &mut self,
        mode: crate::frontend::gpui::model::shortcuts::AppearanceMode,
        cx: &mut Context<Self>,
    ) {
        use crate::frontend::command_queue::ClientCommand;
        let value = mode.config_value();
        if self.theme_name == value {
            return;
        }
        self.theme_name = value.to_string();
        self.commands.push(ClientCommand::ConfigApply {
            path: "theme.name".into(),
            value: serde_json::Value::String(value.to_string()),
        });
        self.config_reload_pending = true;
        cx.notify();
    }

    /// 点开一个下拉：把选项、当前值与控件位置一起交给 `SettingsMenu`。
    ///
    /// `anchor` 是控件左下角的窗口坐标（由控件 prepaint 时测量），面板
    /// 以它为左上角、向下偏移 4px 弹出；靠右的控件由 `anchored` 自动翻边。
    pub fn settings_open_menu(
        &mut self,
        path: &str,
        anchor: (f32, f32),
        width: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::frontend::gpui::model::settings_menu::SettingsMenu;
        let Some((field, _)) = self
            .settings_fields()
            .into_iter()
            .find(|field| field.path == path)
            .map(|field| (field, ()))
        else {
            return false;
        };
        let current = self
            .settings_value(&field.path)
            .and_then(|value| value.as_str().map(str::to_string));
        let current = current.or_else(|| field.options.first().cloned());
        let menu = match field.control {
            ControlKind::FontPicker => SettingsMenu::fonts(
                &field.path,
                &crate::frontend::gpui::chrome::fonts::choices(cx),
                current.as_deref(),
                anchor,
                width,
            ),
            ControlKind::Select | ControlKind::ThemePicker => {
                let options = field
                    .options
                    .iter()
                    .map(|option| (option.clone(), field.option_text(Some(option))))
                    .collect();
                SettingsMenu::enum_field(&field.path, options, current.as_deref(), anchor, width)
            }
            _ => return false,
        };
        self.settings_menu = Some(menu);
        cx.notify();
        true
    }

    /// 测试与渲染层读取当前下拉面板（只读）。
    pub fn settings_menu_state(
        &self,
    ) -> Option<&crate::frontend::gpui::model::settings_menu::SettingsMenu> {
        self.settings_menu.as_ref()
    }

    /// 正在录制的动作（`None` 表示没在录制）。
    pub fn shortcut_recording(&self) -> Option<crate::frontend::gpui::model::shortcuts::KeyAction> {
        self.shortcut_editor.recording
    }

    /// 关闭下拉（点外面 / Esc / 选完）。
    pub fn settings_close_menu(&mut self, cx: &mut Context<Self>) {
        if self.settings_menu.take().is_some() {
            cx.notify();
        }
    }

    /// 选中下拉里的某一项：写草稿并关面板。
    pub fn settings_pick_menu_value(&mut self, path: &str, value: &str, cx: &mut Context<Self>) {
        self.settings_menu = None;
        self.settings_set(path, serde_json::Value::String(value.to_string()), cx);
        cx.notify();
    }

    /// 下拉面板的键盘处理。返回 `true` 表示这一下已消费。
    pub fn settings_menu_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(menu) = self.settings_menu.as_mut() else {
            return false;
        };
        let plain = !key.modifiers.platform
            && !key.modifiers.control
            && !key.modifiers.alt
            && !key.modifiers.function;
        match key.key.as_str() {
            "escape" => {
                self.settings_menu = None;
                cx.notify();
                true
            }
            "up" => {
                menu.move_highlight(-1);
                cx.notify();
                true
            }
            "down" => {
                menu.move_highlight(1);
                cx.notify();
                true
            }
            "enter" => {
                if let Some(value) = menu.highlighted_value() {
                    let path = menu.path.clone();
                    self.settings_pick_menu_value(&path, &value, cx);
                }
                true
            }
            "backspace" if menu.searchable => {
                menu.backspace();
                cx.notify();
                true
            }
            _ if plain && menu.searchable => {
                if let Some(text) = key
                    .key_char
                    .as_deref()
                    .filter(|text| !text.is_empty() && text.chars().all(|ch| !ch.is_control()))
                {
                    menu.type_text(text);
                    cx.notify();
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// 独立窗口有自己的按键入口，绝不把设置里的键交给终端全局路由。
    pub(crate) fn handle_settings_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_project_editor {
            self.handle_key(event, window, cx);
            cx.stop_propagation();
            return;
        }
        // 设置窗自己的按键入口同样要归一化：Linux / Windows 的命令键是
        // `[shortcuts] primary_key`（缺省 Alt），不是 Super/Win。
        let normalized = crate::frontend::gpui::platform::normalize_keystroke(&event.keystroke);
        let key = &normalized;
        // 下拉面板打开时先吃掉导航键（Search 面板的输入也是在这里进来的）。
        if self.settings_menu.is_some() && self.settings_menu_key(key, cx) {
            cx.stop_propagation();
            return;
        }
        if self.shortcut_editor.recording.is_some() {
            let canonical = crate::frontend::gpui::platform::physical_key_for_event(&key.key)
                .unwrap_or(&key.key);
            self.settings_record_shortcut(
                crate::frontend::gpui::model::shortcuts::KeyChord::new(
                    key.modifiers.platform,
                    key.modifiers.shift,
                    key.modifiers.alt,
                    key.modifiers.control,
                    canonical,
                ),
                cx,
            );
            cx.stop_propagation();
            return;
        }
        if key.modifiers.platform {
            match key.key.as_str() {
                "w" => self.settings_cancel(cx),
                "a" => {
                    self.settings_select_all = true;
                    cx.notify();
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.settings_type(&text, cx);
                    }
                }
                "f" => {
                    self.settings_focus_search(cx);
                }
                _ => {}
            }
            cx.stop_propagation();
            return;
        }
        let press = KeyPress {
            key: key.key.clone(),
            key_char: key.key_char.clone(),
            ctrl: key.modifiers.control,
            alt: key.modifiers.alt,
            shift: key.modifiers.shift,
            cmd: false,
        };
        if crate::frontend::gpui::terminal::keymap::defers_to_ime(&press) {
            // 平台输入法拥有普通文字（包括组词的第一键）。
            return;
        }
        self.route_settings_key(key, cx);
        cx.stop_propagation();
    }

    /// 明确的多窗口回归入口：复用现有状态，不创建另一个 FFI handle。
    pub fn detach_settings_window(&mut self, cx: &mut Context<Self>) -> anyhow::Result<()> {
        if let Some(handle) = self.settings_window {
            if handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
            {
                return Ok(());
            }
        }
        self.settings_detached = true;
        let owner = cx.entity();
        // open_window 可能立即渲染新窗口，必须先把 owner 交还 EntityMap，
        // 否则新窗口读同一 owner 会触发重入借用 panic。
        cx.defer(move |cx| {
            if !owner.read(cx).settings_open || owner.read(cx).settings_window.is_some() {
                return;
            }
            let result = crate::frontend::gpui::chrome::settings_window::SettingsWindow::open(
                owner.clone(),
                cx,
            );
            owner.update(cx, |app, cx| {
                match result {
                    Ok(handle) => app.settings_window = Some(handle),
                    Err(error) => {
                        app.settings_error = Some(format!("Unable to open Settings: {error}"))
                    }
                }
                cx.notify();
            });
        });
        cx.notify();
        Ok(())
    }
}
