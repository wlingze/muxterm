//! 快捷键设置与原生边界的共享接线。所有写入只改变草稿，Apply 才经 CommandQueue。
use super::GpuiApp;
use crate::frontend::gpui::model::{
    shortcut_editor::{self, ShortcutMap, ShortcutRow},
    shortcuts::{KeyAction, KeyChord},
};
use gpui::Context;
use serde_json::Value;

impl GpuiApp {
    pub fn apply_shortcut_values(&mut self, values: &Value) {
        // `[shortcuts] primary_key` 决定 Linux / Windows 上哪个键是「命令键」
        // （`auto`：macOS = Command，其它平台 = Alt）。平台层持有它，
        // 子视图（命令面板 / 设置窗）不必各自传一遍配置。
        crate::frontend::gpui::platform::set_primary_key(
            values
                .pointer("/shortcuts/primary_key")
                .and_then(Value::as_str)
                .unwrap_or("auto"),
        );
        self.shortcuts = ShortcutMap::from_values(values);
        self.sync_native_shortcuts();
    }

    pub(crate) fn sync_native_shortcuts(&self) {
        crate::frontend::gpui::platform::configure_shortcuts(
            &self.shortcuts,
            self.panel.open
                || self.palette.open
                || self.composer_open
                || self.target_editor.is_some()
                || self.prompt.is_some(),
            self.shortcut_editor.recording.is_some(),
            self.qwerty_labels,
        );
    }

    pub fn shortcut_rows(&self) -> Vec<ShortcutRow> {
        let query = self.shortcut_editor.query.trim().to_lowercase();
        shortcut_editor::catalog()
            .into_iter()
            .filter(|row| {
                query.is_empty()
                    || row.title.to_lowercase().contains(&query)
                    || row.id.contains(&query)
            })
            .collect()
    }

    pub fn settings_start_recording(&mut self, action: KeyAction, cx: &mut Context<Self>) {
        // 菜单专属动作没有配置名（`action_name` 为 None），录制下来也写不回
        // Core；这些行只展示默认键，不允许录制。
        if crate::frontend::gpui::model::shortcuts::action_name(action).is_none() {
            return;
        }
        self.shortcut_editor.recording = Some(action);
        self.shortcut_editor.error = None;
        self.sync_native_shortcuts();
        cx.notify();
    }

    pub fn settings_record_shortcut(&mut self, chord: KeyChord, cx: &mut Context<Self>) {
        let Some(action) = self.shortcut_editor.recording else {
            return;
        };
        if chord.key == "escape" {
            self.shortcut_editor.recording = None;
            self.sync_native_shortcuts();
            cx.notify();
            return;
        }
        if !chord.command && !chord.control && !chord.option {
            self.shortcut_editor.error = Some("Use Command, Control or Option with a key.".into());
            cx.notify();
            return;
        }
        let map = ShortcutMap::from_values(self.settings_draft.values());
        if let Some(conflict) = map.resolve(&chord).filter(|bound| *bound != action) {
            use crate::frontend::utils::i18n::{tr_args, TextKey};
            let title = shortcut_editor::catalog()
                .into_iter()
                .find(|row| row.action == conflict)
                .map(|row| row.title)
                .unwrap_or_else(|| format!("{conflict:?}"));
            self.shortcut_editor.error = Some(tr_args(
                TextKey::SettingsShortcutConflict,
                &[
                    ("shortcut", &shortcut_editor::label(&chord, false)),
                    ("action", &title),
                ],
            ));
            cx.notify();
            return;
        }
        let value =
            shortcut_editor::set_override(self.settings_draft.values(), action, Some(&chord));
        self.settings_set("/shortcuts/overrides", value, cx);
        self.shortcut_editor.recording = None;
        self.shortcut_editor.error = None;
        self.sync_native_shortcuts();
        cx.notify();
    }

    pub fn settings_disable_shortcut(&mut self, action: KeyAction, cx: &mut Context<Self>) {
        if crate::frontend::gpui::model::shortcuts::action_name(action).is_none() {
            return;
        }
        let value = shortcut_editor::set_override(self.settings_draft.values(), action, None);
        self.settings_set("/shortcuts/overrides", value, cx);
    }

    pub fn settings_restore_shortcut(&mut self, action: KeyAction, cx: &mut Context<Self>) {
        if crate::frontend::gpui::model::shortcuts::action_name(action).is_none() {
            return;
        }
        let value = shortcut_editor::restore(self.settings_draft.values(), action);
        self.settings_set("/shortcuts/overrides", value, cx);
    }

    /// 「全部恢复」：清空 overrides，回到内建键表。
    pub fn settings_restore_all_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.shortcut_editor.error = None;
        self.shortcut_editor.recording = None;
        self.settings_set(
            "/shortcuts/overrides",
            serde_json::Value::Array(Vec::new()),
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::gpui::model::shortcuts::KeyChord;

    /// Core 的 `values.keybindings` 是**默认表**（Linux 风格 Alt+字母）。
    /// macOS 的 Option 是终端的 Meta 前缀，默认 Alt+T 不能被当成窗口动作；
    /// 用户显式写的 `[shortcuts] overrides` 仍按原样生效。
    #[test]
    fn core_default_keybindings_are_only_defaults() {
        let values = serde_json::to_value(crate::config::ConfigDocument::default()).unwrap();
        assert!(
            values["keybindings"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "Core 默认表必须非空，这个测试才有意义"
        );
        let map = ShortcutMap::from_values(&values);
        if crate::frontend::gpui::platform::os()
            == crate::frontend::gpui::platform::DesktopOs::MacOs
        {
            // Core 默认表里 new_tab = Alt+T（QWERTY），前端锚点是 Colemak `g`。
            for key in ["t", "g", "s", "v", "[", "]", "0", "1"] {
                assert_eq!(
                    map.resolve(&KeyChord::option(key)),
                    None,
                    "Core 默认的 Alt+{key} 不能进入前端覆盖表（Option 是终端 Meta）"
                );
            }
        }

        // 用户显式写的 override 仍然生效。
        let authored = serde_json::json!({
            "shortcuts": {"overrides": [
                {"action": "new_tab", "bindings": [{"key": "t", "modifiers": ["option"]}]}
            ]}
        });
        let map = ShortcutMap::from_values(&authored);
        assert_eq!(
            map.resolve(&KeyChord::option("t")),
            Some(KeyAction::NewTab),
            "用户显式绑定 Option+T 必须保留"
        );
    }
}
