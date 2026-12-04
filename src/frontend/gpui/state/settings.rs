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

    /// 预览渲染入口（截图 / 无头验收）：不连 Core，直接注入版本状态。
    #[cfg(feature = "test-harness")]
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn preview_version_settings(
        &mut self,
        manifest: &serde_json::Value,
        values: &serde_json::Value,
        status: crate::frontend::utils::corebridge::ClientVersionStatus,
        selected: Option<&str>,
        error: Option<&str>,
        dark: bool,
        cx: &mut Context<Self>,
    ) {
        self.theme = if dark {
            crate::frontend::gpui::theme::Theme::dark()
        } else {
            crate::frontend::gpui::theme::Theme::default()
        };
        self.open_settings(manifest, values, cx);
        self.settings_select("update", cx);
        self.version_status = Some(status);
        self.version_selected = selected.map(str::to_string);
        self.version_error = error.map(str::to_string);
        self.version_restart_deferred = false;
        self.version_polled_at = Some(std::time::Instant::now());
        cx.notify();
    }

    /// 当前版本切换状态（设置页「版本」区块的数据源）。
    pub fn version_status(
        &self,
    ) -> Option<&crate::frontend::utils::corebridge::ClientVersionStatus> {
        self.version_status.as_ref()
    }

    /// 用户当前选中的版本 tag。
    pub fn selected_version(&self) -> Option<&str> {
        self.version_selected.as_deref()
    }

    /// 最近一次版本操作的错误（Core 后台错误也会同步到这里）。
    pub fn version_error_message(&self) -> Option<&str> {
        self.version_error.as_deref()
    }

    pub fn version_select(&mut self, version: &str, cx: &mut Context<Self>) {
        self.version_selected = Some(version.to_string());
        self.version_error = None;
        cx.notify();
    }

    /// 首次打开设置页的「版本」区块时加载列表。
    pub fn ensure_version_loaded(&mut self, cx: &mut Context<Self>) {
        if self.version_status.as_ref().is_some_and(|status| {
            status.phase != crate::frontend::utils::corebridge::ClientVersionPhase::Idle
        }) {
            return;
        }
        let Some(pump) = self.pump.as_ref() else {
            self.version_error = Some("Core is not connected".into());
            cx.notify();
            return;
        };
        match pump.client().version_refresh_cached() {
            Ok(status) => {
                self.apply_version_status(status);
                self.version_error = None;
            }
            Err(error) => self.version_error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// 用户点「刷新」：绕过 TTL 并带 ETag 重新拉 GitHub releases。
    pub fn refresh_versions(&mut self, cx: &mut Context<Self>) {
        let Some(pump) = self.pump.as_ref() else {
            self.version_error = Some("Core is not connected".into());
            cx.notify();
            return;
        };
        match pump.client().version_refresh() {
            Ok(status) => {
                self.apply_version_status(status);
                self.version_error = None;
            }
            Err(error) => self.version_error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// 用户点「强制刷新」：绕过 TTL 与 ETag，完整拉取。
    pub fn force_refresh_versions(&mut self, cx: &mut Context<Self>) {
        let Some(pump) = self.pump.as_ref() else {
            self.version_error = Some("Core is not connected".into());
            cx.notify();
            return;
        };
        match pump.client().version_refresh_force() {
            Ok(status) => {
                self.apply_version_status(status);
                self.version_error = None;
            }
            Err(error) => self.version_error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// 安装当前选中的版本；下载与校验在 Core 后台线程执行。
    pub fn install_selected_version(&mut self, cx: &mut Context<Self>) {
        if self
            .version_status
            .as_ref()
            .is_some_and(|status| status.busy)
        {
            self.version_error = Some(crate::frontend::utils::i18n::tr(
                crate::frontend::utils::i18n::TextKey::VersionBusy,
            ));
            cx.notify();
            return;
        }
        self.version_restart_deferred = false;
        let Some(version) = self.version_selected.clone() else {
            self.version_error = Some(crate::frontend::utils::i18n::tr(
                crate::frontend::utils::i18n::TextKey::VersionNoAsset,
            ));
            cx.notify();
            return;
        };
        let Some(pump) = self.pump.as_ref() else {
            self.version_error = Some("Core is not connected".into());
            cx.notify();
            return;
        };
        match pump.client().version_install(&version) {
            Ok(status) => {
                self.apply_version_status(status);
                self.version_error = None;
            }
            Err(error) => self.version_error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// 用户选择「稍后」：收起重启提示，但保留已安装状态。
    pub fn defer_version_restart(&mut self, cx: &mut Context<Self>) {
        self.version_restart_deferred = true;
        cx.notify();
    }

    /// 重启到已安装版本；spawn 失败由 Core 回滚并返回错误。
    pub fn restart_version(&mut self, cx: &mut Context<Self>) {
        let Some(pump) = self.pump.as_ref() else {
            self.version_error = Some("Core is not connected".into());
            cx.notify();
            return;
        };
        match pump.client().version_restart() {
            Ok(status) => {
                self.apply_version_status(status);
                // 新进程已经起来了；当前进程退出，由新版本接手。
                self.quit_requested = true;
            }
            Err(error) => self.version_error = Some(error.to_string()),
        }
        cx.notify();
    }

    /// 设置页打开期间轮询 Core 版本状态。返回是否有可见变化。
    pub fn poll_versions(&mut self) -> bool {
        let now = std::time::Instant::now();
        let busy = self
            .version_status
            .as_ref()
            .is_some_and(|status| status.busy || status.phase.is_busy());
        let interval = if busy {
            std::time::Duration::from_millis(100)
        } else {
            std::time::Duration::from_secs(1)
        };
        if self
            .version_polled_at
            .is_some_and(|last| now.duration_since(last) < interval)
        {
            return false;
        }
        let Some(pump) = self.pump.as_ref() else {
            return false;
        };
        self.version_polled_at = Some(now);
        let status = match pump.client().version_status() {
            Ok(status) => status,
            Err(error) => {
                self.version_error = Some(error.to_string());
                return true;
            }
        };
        let changed = self.version_status.as_ref() != Some(&status);
        self.apply_version_status(status);
        changed
    }

    fn apply_version_status(
        &mut self,
        status: crate::frontend::utils::corebridge::ClientVersionStatus,
    ) {
        use crate::frontend::utils::corebridge::ClientVersionPhase;
        if status.phase == ClientVersionPhase::Failed {
            self.version_error = status.message.clone();
        } else if !status.busy {
            self.version_error = None;
        }
        let selection_valid = self.version_selected.as_deref().is_some_and(|selected| {
            status
                .releases
                .iter()
                .any(|release| release.version == selected)
        });
        if !selection_valid {
            self.version_selected = status
                .latest_version
                .clone()
                .filter(|latest| {
                    status
                        .releases
                        .iter()
                        .any(|release| &release.version == latest && release.has_asset)
                })
                .or_else(|| {
                    status
                        .releases
                        .iter()
                        .find(|release| release.has_asset && !release.is_current)
                        .map(|release| release.version.clone())
                })
                .or_else(|| {
                    status
                        .releases
                        .iter()
                        .find(|release| release.has_asset)
                        .map(|release| release.version.clone())
                })
                .or_else(|| {
                    status
                        .releases
                        .first()
                        .map(|release| release.version.clone())
                });
        }
        self.version_status = Some(status);
    }
}
