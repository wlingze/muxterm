//! Core-owned persisted configuration documents, schema and validation.
//!
//! This module owns the serialized shapes used by `config.toml` and the
//! configuration transaction service that operates on them.

use anyhow::{anyhow, Context, Result};
use schemars::schema_for;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

use crate::config::{Config, KeyBinding};
use crate::protocol::layout::SplitDir;

pub const CONFIG_VERSION: u32 = 1;

/// The persisted, versioned configuration document.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct ConfigDocument {
    #[serde(default = "default_config_version")]
    pub config_version: u32,
    #[serde(flatten)]
    pub config: Config,
    #[serde(default)]
    pub projects: Vec<ProjectDocument>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub templates: Vec<TemplateDocument>,
    #[serde(default)]
    pub shortcuts: ShortcutConfig,
    #[serde(default)]
    pub platform: PlatformConfig,
    #[serde(default)]
    pub extensions: BTreeMap<String, Value>,
}

fn default_config_version() -> u32 {
    CONFIG_VERSION
}

impl Default for ConfigDocument {
    fn default() -> Self {
        let mut config = Config::default();
        // These are the new service defaults. The compatibility Config facade is
        // intentionally left unchanged until the platform consumers migrate.
        config.font.family = "JetBrains Mono".into();
        config.font.size = 13.0;
        config.font.fallback = vec!["Noto Sans Mono".into(), "monospace".into()];
        config.theme.name = "system".into();
        config.theme.light = "white".into();
        config.theme.dark = "black".into();
        Self {
            config_version: CONFIG_VERSION,
            config,
            projects: Vec::new(),
            templates: Vec::new(),
            shortcuts: ShortcutConfig::default(),
            platform: PlatformConfig::default(),
            extensions: BTreeMap::new(),
        }
    }
}

impl ConfigDocument {
    pub fn from_toml(raw: &str) -> Result<Self> {
        let value: toml::Value = raw.parse().context("配置 TOML 解析失败")?;
        validate_toml_shape(&value)?;
        let mut document: Self = toml::from_str(raw).context("配置文档反序列化失败")?;
        document.normalize_legacy_defaults(raw);
        document.normalize_project_ids();
        document.validate()?;
        Ok(document)
    }

    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).context("配置文档序列化失败")
    }

    /// 只写出与内置默认值不同的字段。空表、默认快捷键和由旧 keybindings
    /// 复制出来的 overrides 都不进文件。
    pub fn to_user_toml(&self) -> Result<String> {
        let defaults = Self::default();
        let mut sparse = self.clone();
        sparse.normalize_project_ids();
        if sparse.shortcuts.preset == defaults.shortcuts.preset
            && sparse.shortcuts.primary_key == defaults.shortcuts.primary_key
            && sparse.shortcuts.overrides == legacy_shortcut_overrides(&sparse.config.keybindings)
        {
            sparse.shortcuts.overrides.clear();
        }
        let mut value = toml::Value::try_from(&sparse).context("配置文档序列化失败")?;
        let default_value = toml::Value::try_from(&defaults).context("默认配置序列化失败")?;
        prune_equal_defaults(&mut value, &default_value);
        if let toml::Value::Table(table) = &mut value {
            table.insert(
                "config_version".to_string(),
                toml::Value::Integer(i64::from(sparse.config_version)),
            );
        }
        toml::to_string_pretty(&value).context("配置文档序列化失败")
    }

    /// 把连接指纹形式的 Project id 改成可读 slug。已经可读的 id 保持不变。
    pub fn normalize_project_ids(&mut self) {
        let mut used = BTreeSet::new();
        for project in &self.projects {
            if is_stable_project_id(&project.id) {
                used.insert(project.id.to_ascii_lowercase());
            }
        }
        for project in &mut self.projects {
            if is_stable_project_id(&project.id) {
                continue;
            }
            project.id = allocate_project_id(&project.name, &project.runtime.id, &mut used);
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.config_version > CONFIG_VERSION {
            return Err(anyhow!(
                "不支持的 config_version={}，当前最高版本为 {}",
                self.config_version,
                CONFIG_VERSION
            ));
        }
        if !(9.0..=72.0).contains(&self.config.font.size) {
            return Err(anyhow!("font.size 必须在 9 到 72 之间"));
        }
        if !(0.5..=2.0).contains(&self.config.font.line_spacing) {
            return Err(anyhow!("font.line_spacing 必须在 0.5 到 2.0 之间"));
        }
        if !(0.5..=2.0).contains(&self.config.font.column_spacing) {
            return Err(anyhow!("font.column_spacing 必须在 0.5 到 2.0 之间"));
        }
        if self.config.scrollback.lines == 0 {
            return Err(anyhow!("scrollback.lines 必须大于 0"));
        }
        if self.config.pool.max_slots == 0 {
            return Err(anyhow!("pool.max_slots 必须大于 0"));
        }
        if !(1..=365).contains(&self.config.quick_panel.attach_history_days) {
            return Err(anyhow!(
                "quick_panel.attach_history_days 必须在 1 到 365 天之间"
            ));
        }
        if self.config.theme.name.trim().is_empty() {
            return Err(anyhow!("theme.name 不能为空"));
        }
        if !matches!(self.config.statusbar.mode.as_str(), "tmux" | "theme") {
            return Err(anyhow!("statusbar.mode 只能是 tmux 或 theme"));
        }
        if !matches!(
            self.config.ui.tab_bar_style.as_str(),
            "compact" | "equal_width" | "fixed"
        ) {
            return Err(anyhow!(
                "ui.tab_bar_style 只能是 equal_width、fixed 或 compact"
            ));
        }
        self.validate_projects()?;
        self.validate_templates()?;
        self.validate_shortcuts()?;
        Ok(())
    }

    fn normalize_legacy_defaults(&mut self, raw: &str) {
        if !raw.lines().any(|line| line.trim() == "[font]") {
            self.config.font.family = "JetBrains Mono".into();
            self.config.font.size = 13.0;
            self.config.font.fallback = vec!["Noto Sans Mono".into(), "monospace".into()];
        } else if !raw
            .lines()
            .any(|line| line.trim_start().starts_with("family"))
        {
            self.config.font.family = "JetBrains Mono".into();
        }
        if !raw.lines().any(|line| line.trim() == "[theme]") {
            self.config.theme.name = "system".into();
        }
        if self.config.theme.name == "light" {
            self.config.theme.name = "white".into();
        } else if self.config.theme.name == "dark" {
            self.config.theme.name = "black".into();
        }
        if self.config.keybindings.is_empty()
            && raw.lines().all(|line| !line.contains("[[keybindings]]"))
        {
            self.config.keybindings = crate::config::default_keybindings();
        }
        if self.shortcuts.overrides.is_empty() && !self.config.keybindings.is_empty() {
            self.shortcuts.overrides = self
                .config
                .keybindings
                .iter()
                .map(ShortcutOverride::from_legacy)
                .collect();
        }
    }

    fn validate_projects(&self) -> Result<()> {
        let mut ids = BTreeSet::new();
        for project in &self.projects {
            if project.id.trim().is_empty() || project.name.trim().is_empty() {
                return Err(anyhow!("projects.id 和 projects.name 不能为空"));
            }
            if !ids.insert(project.id.to_ascii_lowercase()) {
                return Err(anyhow!("重复的 project id: {}", project.id));
            }
            if project.path.trim().is_empty() {
                return Err(anyhow!("project {} 的 path 不能为空", project.id));
            }
            if project.runtime.id.trim().is_empty() || project.transport.id.trim().is_empty() {
                return Err(anyhow!(
                    "project {} 必须指定 runtime 和 transport",
                    project.id
                ));
            }
            if !matches!(
                project.runtime.id.to_ascii_lowercase().as_str(),
                "shell" | "tmux" | "herdr"
            ) {
                return Err(anyhow!(
                    "project {} 使用了不支持的 runtime: {}",
                    project.id,
                    project.runtime.id
                ));
            }
            if !matches!(
                project.transport.id.to_ascii_lowercase().as_str(),
                "local" | "ssh"
            ) {
                return Err(anyhow!(
                    "project {} 使用了不支持的 transport: {}",
                    project.id,
                    project.transport.id
                ));
            }
            if project.transport.id.eq_ignore_ascii_case("ssh")
                && project.transport.target.trim().is_empty()
                && project
                    .transport
                    .options
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .is_empty()
            {
                return Err(anyhow!(
                    "project {} 的 SSH transport 缺少 target",
                    project.id
                ));
            }
        }
        Ok(())
    }

    fn validate_templates(&self) -> Result<()> {
        for template in &self.templates {
            template.validate()?;
        }
        Ok(())
    }

    fn validate_shortcuts(&self) -> Result<()> {
        if !matches!(self.shortcuts.preset.as_str(), "qwerty" | "colemak") {
            return Err(anyhow!("shortcuts.preset 只能是 qwerty 或 colemak"));
        }
        if !matches!(
            self.shortcuts.primary_key.as_str(),
            "auto" | "alt" | "command" | "control" | "super"
        ) {
            return Err(anyhow!("shortcuts.primary_key 无效"));
        }
        let mut seen = BTreeSet::new();
        for override_item in &self.shortcuts.overrides {
            if override_item.action.trim().is_empty() {
                return Err(anyhow!("shortcut action 不能为空"));
            }
            for binding in &override_item.bindings {
                if binding.key.trim().is_empty() {
                    return Err(anyhow!("shortcut {} 的 key 不能为空", override_item.action));
                }
                let mut mods = binding.modifiers.clone();
                mods.sort();
                let key = format!("{}+{}", mods.join("+"), binding.key.to_ascii_lowercase());
                if !seen.insert(key.clone()) {
                    return Err(anyhow!("快捷键冲突: {key}"));
                }
            }
        }
        Ok(())
    }

    pub fn schema_json() -> Value {
        let mut schema = serde_json::to_value(schema_for!(ConfigDocument)).unwrap_or_else(|_| {
            Value::Object(Map::from_iter([(
                String::from("type"),
                Value::String("object".into()),
            )]))
        });
        // `Config` remains a compatibility facade with its historical light /
        // monospace defaults. Publish modern service defaults in the schema so
        // renderers never copy defaults into platform code.
        if let Some(defs) = schema.get_mut("$defs").and_then(Value::as_object_mut) {
            if let Some(font) = defs.get_mut("FontConfig") {
                font["properties"]["family"]["default"] = Value::String("JetBrains Mono".into());
                font["properties"]["size"]["default"] = Value::from(13.0);
                font["properties"]["fallback"]["default"] =
                    serde_json::json!(["Noto Sans Mono", "monospace"]);
                if let Some(properties) = font.get_mut("properties").and_then(Value::as_object_mut)
                {
                    for (name, default) in [
                        ("line_spacing", Value::from(1.0)),
                        ("column_spacing", Value::from(1.0)),
                    ] {
                        if let Some(property) = properties.get_mut(name) {
                            if let Some(object) = property.as_object_mut() {
                                object.insert("default".into(), default);
                            }
                        }
                    }
                }
            }
            if let Some(theme) = defs.get_mut("ThemeConfig") {
                theme["properties"]["name"]["default"] = Value::String("system".into());
                theme["properties"]["light"]["default"] = Value::String("white".into());
                theme["properties"]["dark"]["default"] = Value::String("black".into());
            }
        }
        schema["properties"]["font"]["default"] = serde_json::json!({
            "family": "JetBrains Mono",
            "size": 13.0,
            "fallback": ["Noto Sans Mono", "monospace"],
            "line_spacing": 1.0,
            "column_spacing": 1.0
        });
        schema["properties"]["theme"]["default"] = serde_json::json!({
            "name": "system",
            "light": "white",
            "dark": "black"
        });
        schema
    }

    pub fn manifest_json() -> Value {
        // 主题下拉的选项由 Core 发现（内置 + `~/.config/muxterm/themes/*.toml`），
        // 前端只消费 manifest，不自己扫目录。
        let theme_options = crate::config::theme::Theme::available_names();
        let concrete_themes: Vec<String> = theme_options
            .iter()
            .filter(|name| name.as_str() != "system")
            .cloned()
            .collect();
        serde_json::json!({
            "manifest_version": 1,
            "schema_id": "muxterm.config.v1",
            "groups": [
                {"id":"appearance","title_key":"settings.appearance","fields":[
                    {"path":"/theme/name","control":"theme_picker","options":theme_options,"apply":"immediate","title_key":"settings.theme"},
                    {"path":"/theme/light","control":"theme_picker","options":concrete_themes,"apply":"immediate","title_key":"settings.theme.light"},
                    {"path":"/theme/dark","control":"theme_picker","options":concrete_themes,"apply":"immediate","title_key":"settings.theme.dark"}
                ]},
                {"id":"font","title_key":"settings.font","fields":[
                    {"path":"/font/family","control":"font_picker","apply":"immediate","title_key":"settings.font.family"},
                    {"path":"/font/size","control":"number","apply":"immediate","title_key":"settings.font.size"},
                    {"path":"/font/line_spacing","control":"number","apply":"immediate","title_key":"settings.font.line_spacing"},
                    {"path":"/font/column_spacing","control":"number","apply":"immediate","title_key":"settings.font.column_spacing"},
                    {"path":"/font/fallback","control":"font_fallback","apply":"immediate","title_key":"settings.font.fallback"}
                ]},
                {"id":"runtime","title_key":"settings.runtime","fields":[
                    {"path":"/tmux/auto_mouse","control":"switch","apply":"next_workspace","title_key":"settings.tmux.auto_mouse"},
                    {"path":"/tmux/default_session","control":"text","apply":"next_workspace","title_key":"settings.tmux.default_session"},
                    {"path":"/tmux/socket","control":"text","apply":"next_workspace","title_key":"settings.tmux.socket"},
                    {"path":"/pool/max_slots","control":"number","apply":"next_workspace","title_key":"settings.pool"},
                    {"path":"/scrollback/lines","control":"number","apply":"next_workspace","title_key":"settings.scrollback"},
                    {"path":"/pane/default_command","control":"text","apply":"next_workspace","title_key":"settings.pane.command"},
                    {"path":"/pane/workdir","control":"directory","apply":"next_workspace","title_key":"settings.pane.workdir"}
                ]},
                {"id":"quick_panel","title_key":"settings.quick_panel","fields":[
                    {"path":"/quick_panel/attach_history_days","control":"number","apply":"immediate","title_key":"settings.quick_panel.attach_history_days"}
                ]},
                {"id":"attention","title_key":"settings.attention","fields":[
                    {"path":"/attention/enabled","control":"switch","apply":"immediate","title_key":"settings.attention.enabled"},
                    {"path":"/attention/blocked_regex","control":"multiline","apply":"immediate","title_key":"settings.attention.blocked_regex"},
                    {"path":"/attention/debounce_ms","control":"number","apply":"immediate","title_key":"settings.attention.debounce"}
                ]},
                {"id":"ui","title_key":"settings.ui","fields":[
                    {"path":"/ui/tab_bar_position","control":"select","options":["top","bottom"],"apply":"next_workspace","title_key":"settings.ui.tab_bar_position"},
                    {"path":"/ui/language","control":"select","options":["system","en","zh-CN"],"apply":"immediate","title_key":"settings.ui.language"},
                    {"path":"/ui/tab_bar_style","control":"select","options":["equal_width","fixed","compact"],"apply":"immediate","title_key":"settings.ui.tab_bar_style"},
                    {"path":"/statusbar/mode","control":"select","options":["tmux","theme"],"apply":"immediate","title_key":"settings.statusbar"},
                    {"path":"/ui/tab_bar_height","control":"number","platforms":["linux"],"apply":"next_workspace","title_key":"settings.ui.tab_bar_height"},
                    {"path":"/ui/show_title_bar","control":"switch","platforms":["macos"],"apply":"immediate","title_key":"settings.ui.show_title_bar"},
                    {"path":"/ui/borderless","control":"switch","platforms":["linux"],"apply":"next_workspace","title_key":"settings.ui.borderless"}
                ]},
                {"id":"ssh","title_key":"settings.ssh","fields":[
                    {"path":"/ssh/host","control":"text","apply":"commit","title_key":"settings.ssh.host"},
                    {"path":"/ssh/port","control":"number","apply":"commit","title_key":"settings.ssh.port"},
                    {"path":"/ssh/user","control":"text","apply":"commit","title_key":"settings.ssh.user"},
                    {"path":"/ssh/key_path","control":"file","apply":"commit","title_key":"settings.ssh.key_path"}
                ]},
                {"id":"behavior","title_key":"settings.behavior","fields":[
                    {"path":"/behavior/on_last_pane_exit","control":"select","options":["close_window","keep_empty","new_shell"],"apply":"next_workspace","title_key":"settings.behavior.last_pane"},
                    {"path":"/behavior/on_program_exit_abnormal","control":"select","options":["notify","close","keep"],"apply":"next_workspace","title_key":"settings.behavior.abnormal_exit"}
                ]},
                {"id":"platform","title_key":"settings.platform","fields":[
                    {"path":"/platform/linux/client_side_decorations","control":"switch","platforms":["linux"],"apply":"next_workspace","title_key":"settings.platform.linux_csd"},
                    {"path":"/platform/macos/option_as_alt","control":"switch","platforms":["macos"],"apply":"next_workspace","title_key":"settings.platform.macos_option_as_alt"}
                ]},
                {"id":"update","title_key":"settings.update","fields":[
                    {"path":"/update/auto_check","control":"switch","apply":"commit","title_key":"settings.update.auto_check"},
                    {"path":"/update/manifest_url","control":"text","apply":"commit","title_key":"settings.update.manifest_url"}
                ]},
                {"id":"projects","title_key":"settings.projects","fields":[
                    {"path":"/projects","control":"project_editor","apply":"commit","title_key":"settings.projects"}
                ]},
                {"id":"debug","title_key":"settings.debug","fields":[
                    {"path":"/debug/enabled","control":"switch","apply":"commit","title_key":"settings.debug.enabled"},
                    {"path":"/debug/log_dir","control":"text","apply":"commit","title_key":"settings.debug.log_dir"}
                ]},
                {"id":"shortcuts","title_key":"settings.shortcuts","fields":[
                    {"path":"/shortcuts/preset","control":"select","options":["qwerty","colemak"],"apply":"immediate","title_key":"settings.shortcuts.preset"},
                    {"path":"/shortcuts/primary_key","control":"select","options":["auto","alt","command","control","super"],"apply":"immediate","title_key":"settings.shortcuts.primary_key"},
                    {"path":"/shortcuts/overrides","control":"shortcut_editor","apply":"immediate","title_key":"settings.shortcuts.overrides"}
                ]}
            ]
        })
    }
}

/// Persisted create-time workspace template record.
///
/// This is intentionally a configuration-owned shape. The workspace domain
/// converts it into `WorkspaceTemplate` before applying it to a live runtime.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct TemplateDocument {
    pub name: String,
    #[serde(default)]
    pub tabs: Vec<TemplateTabDocument>,
}

impl TemplateDocument {
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(anyhow!("template name 不能为空"));
        }
        if self.tabs.is_empty() {
            return Err(anyhow!("template {} 至少需要一个 tab", self.name));
        }
        let mut active_tabs = 0;
        for tab in &self.tabs {
            if tab.active {
                active_tabs += 1;
            }
            tab.layout.validate()?;
        }
        if active_tabs > 1 {
            return Err(anyhow!("template {} 最多只能有一个 active tab", self.name));
        }
        Ok(())
    }
}

/// Persisted template tab record.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct TemplateTabDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub layout: TemplateLayoutDocument,
    #[serde(default)]
    pub active: bool,
}

/// Persisted recursive template layout record.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind")]
pub enum TemplateLayoutDocument {
    Pane(TemplatePaneDocument),
    Split {
        dir: SplitDir,
        first: Box<TemplateLayoutDocument>,
        second: Box<TemplateLayoutDocument>,
    },
}

impl TemplateLayoutDocument {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Pane(pane) => pane.validate(),
            Self::Split { first, second, .. } => {
                first.validate()?;
                second.validate()
            }
        }
    }
}

/// Persisted process and focus defaults for one template pane.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct TemplatePaneDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub focus: bool,
}

impl TemplatePaneDocument {
    fn validate(&self) -> Result<()> {
        if self
            .command
            .as_deref()
            .is_some_and(|command| command.trim().is_empty())
        {
            return Err(anyhow!("template pane command 不能为空"));
        }
        if self.env.keys().any(|key| key.trim().is_empty()) {
            return Err(anyhow!("template pane env key 不能为空"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct ProjectDocument {
    pub id: String,
    pub name: String,
    pub path: String,
    pub runtime: ProjectRuntime,
    pub transport: ProjectTransport,
    /// Optional template applied only when the Project creates a Workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Git worktrees registered under this Project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<WorktreeDocument>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// Persisted Project child describing one git checkout.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct WorktreeDocument {
    pub id: String,
    pub path: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub repo_root: String,
    #[serde(default)]
    pub linked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct ProjectRuntime {
    pub id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
    /// tmux/Herdr named session, when the runtime supports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Runtime socket (tmux `-L` name or Herdr API socket).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    /// Herdr workspace id (`wN`); tmux/shell remain `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct ProjectTransport {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Default)]
#[serde(default)]
pub struct PlatformConfig {
    pub linux: LinuxPlatformConfig,
    pub macos: MacosPlatformConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
#[serde(default)]
pub struct LinuxPlatformConfig {
    pub client_side_decorations: bool,
}

impl Default for LinuxPlatformConfig {
    fn default() -> Self {
        Self {
            client_side_decorations: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
#[serde(default)]
pub struct MacosPlatformConfig {
    pub option_as_alt: bool,
}

impl Default for MacosPlatformConfig {
    fn default() -> Self {
        Self {
            option_as_alt: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
#[serde(default)]
pub struct ShortcutConfig {
    pub preset: String,
    pub primary_key: String,
    pub overrides: Vec<ShortcutOverride>,
}

impl Default for ShortcutConfig {
    fn default() -> Self {
        Self {
            preset: "qwerty".into(),
            primary_key: "auto".into(),
            overrides: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct ShortcutOverride {
    pub action: String,
    #[serde(default)]
    pub bindings: Vec<ShortcutBinding>,
}

impl ShortcutOverride {
    fn from_legacy(binding: &KeyBinding) -> Self {
        Self {
            action: binding.action.clone(),
            bindings: vec![ShortcutBinding {
                key: binding.key.clone(),
                modifiers: binding.mods.clone(),
            }],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq)]
pub struct ShortcutBinding {
    pub key: String,
    #[serde(default)]
    pub modifiers: Vec<String>,
}

fn validate_toml_shape(value: &toml::Value) -> Result<()> {
    let table = value
        .as_table()
        .ok_or_else(|| anyhow!("配置根节点必须是 TOML table"))?;
    check_keys(
        table,
        &[
            "config_version",
            "font",
            "theme",
            "statusbar",
            "pool",
            "quick_panel",
            "tmux",
            "ssh",
            "scrollback",
            "attention",
            "ui",
            "pane",
            "behavior",
            "update",
            "debug",
            "keybindings",
            "projects",
            "templates",
            "shortcuts",
            "platform",
            "extensions",
        ],
        "root",
    )?;
    check_table(
        table,
        "font",
        &[
            "family",
            "size",
            "fallback",
            "line_spacing",
            "column_spacing",
        ],
    )?;
    check_table(table, "theme", &["name", "light", "dark"])?;
    check_table(table, "statusbar", &["mode"])?;
    check_table(table, "pool", &["max_slots"])?;
    check_table(table, "quick_panel", &["attach_history_days"])?;
    check_table(table, "tmux", &["auto_mouse", "default_session", "socket"])?;
    check_table(table, "ssh", &["host", "port", "user", "key_path"])?;
    check_table(table, "scrollback", &["lines"])?;
    check_table(
        table,
        "attention",
        &["enabled", "blocked_regex", "debounce_ms"],
    )?;
    check_table(table, "update", &["auto_check", "manifest_url"])?;
    check_table(table, "debug", &["enabled", "log_dir"])?;
    check_table(
        table,
        "ui",
        &[
            "tab_bar_position",
            "tab_bar_style",
            "tab_bar_height",
            "show_title_bar",
            "borderless",
            "language",
        ],
    )?;
    check_table(table, "pane", &["default_command", "workdir"])?;
    check_table(
        table,
        "behavior",
        &["on_last_pane_exit", "on_program_exit_abnormal"],
    )?;
    check_table(table, "shortcuts", &["preset", "primary_key", "overrides"])?;
    check_table(table, "platform", &["linux", "macos"])?;
    if let Some(platform) = table.get("platform").and_then(toml::Value::as_table) {
        check_keys(
            platform
                .get("linux")
                .and_then(toml::Value::as_table)
                .unwrap_or(&toml::map::Map::new()),
            &["client_side_decorations"],
            "platform.linux",
        )?;
        check_keys(
            platform
                .get("macos")
                .and_then(toml::Value::as_table)
                .unwrap_or(&toml::map::Map::new()),
            &["option_as_alt"],
            "platform.macos",
        )?;
    }
    Ok(())
}

fn check_table(
    root: &toml::map::Map<String, toml::Value>,
    name: &str,
    allowed: &[&str],
) -> Result<()> {
    if let Some(table) = root.get(name).and_then(toml::Value::as_table) {
        check_keys(table, allowed, name)?;
    }
    Ok(())
}

fn legacy_shortcut_overrides(bindings: &[KeyBinding]) -> Vec<ShortcutOverride> {
    bindings.iter().map(ShortcutOverride::from_legacy).collect()
}

/// 长度前缀的 `4:tmux|3:ssh|...` 是 attach identity，不是用户配置 id。
fn is_attach_identity(id: &str) -> bool {
    let parts: Vec<&str> = id.split('|').collect();
    if parts.len() < 2 {
        return false;
    }
    parts.iter().all(|part| {
        let Some((len, value)) = part.split_once(':') else {
            return false;
        };
        len.parse::<usize>().ok() == Some(value.len())
    })
}

fn is_stable_project_id(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty() && !is_attach_identity(id)
}

fn project_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if !slug.is_empty() {
        return slug;
    }
    let trimmed = name.trim();
    if !trimmed.is_empty() && !trimmed.contains('|') && !trimmed.contains('\n') {
        return trimmed.to_string();
    }
    "project".to_string()
}

fn allocate_project_id(name: &str, runtime: &str, used: &mut BTreeSet<String>) -> String {
    let base = project_slug(name);
    let runtime = runtime.trim().to_ascii_lowercase();
    let mut candidates = vec![base.clone()];
    if !runtime.is_empty() {
        candidates.push(format!("{base}-{runtime}"));
    }
    for candidate in candidates {
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{base}-{suffix}");
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn prune_equal_defaults(value: &mut toml::Value, defaults: &toml::Value) {
    let toml::Value::Table(default_table) = defaults else {
        return;
    };
    let toml::Value::Table(current) = value else {
        return;
    };
    let keys: Vec<String> = current.keys().cloned().collect();
    for key in keys {
        let Some(default_child) = default_table.get(&key).cloned() else {
            continue;
        };
        if let Some(child) = current.get_mut(&key) {
            prune_equal_defaults(child, &default_child);
        }
        let remove = match current.get(&key) {
            Some(toml::Value::Table(table)) if table.is_empty() => true,
            Some(child) => child == &default_child,
            None => true,
        };
        if remove {
            current.remove(&key);
        }
    }
}

fn check_keys(
    table: &toml::map::Map<String, toml::Value>,
    allowed: &[&str],
    section: &str,
) -> Result<()> {
    for key in table.keys() {
        let unknown_table_is_legacy_extension =
            section == "root" && table.get(key).and_then(toml::Value::as_table).is_some();
        if !allowed.iter().any(|candidate| candidate == key)
            && !section.starts_with("extensions")
            && !unknown_table_is_legacy_extension
        {
            return Err(anyhow!(
                "未知配置字段 {section}.{key}；扩展数据请放入 extensions.<vendor>"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(command: &str) -> TemplateLayoutDocument {
        TemplateLayoutDocument::Pane(TemplatePaneDocument {
            command: Some(command.into()),
            cwd: None,
            env: BTreeMap::new(),
            focus: false,
        })
    }

    fn template() -> TemplateDocument {
        TemplateDocument {
            name: "review".into(),
            tabs: vec![TemplateTabDocument {
                name: Some("main".into()),
                layout: TemplateLayoutDocument::Split {
                    dir: SplitDir::Horizontal,
                    first: Box::new(pane("editor")),
                    second: Box::new(pane("tests")),
                },
                active: true,
            }],
        }
    }

    #[test]
    fn template_document_round_trips_as_config_data() {
        let document = template();
        let raw = toml::to_string(&document).expect("template document 应可序列化");
        let restored: TemplateDocument =
            toml::from_str(&raw).expect("template document 应可反序列化");

        assert_eq!(restored, document);
        restored.validate().expect("模板记录应通过配置校验");
    }

    #[test]
    fn config_document_round_trips_template_records() {
        let mut document = ConfigDocument::default();
        document.templates.push(template());
        let raw = document.to_toml().expect("配置文档应可序列化");
        let restored = ConfigDocument::from_toml(&raw).expect("配置文档应可反序列化");

        assert_eq!(restored.templates, document.templates);
    }

    #[test]
    fn template_document_rejects_invalid_record_without_domain_registry() {
        let mut document = template();
        document.tabs[0].layout = TemplateLayoutDocument::Pane(TemplatePaneDocument {
            command: Some("   ".into()),
            cwd: None,
            env: BTreeMap::new(),
            focus: false,
        });

        let error = document.validate().expect_err("空 command 应被拒绝");
        assert!(error.to_string().contains("command"));
    }

    #[test]
    fn user_toml_omits_defaults_and_empty_project_tables() {
        let mut document = ConfigDocument::default();
        document.config.font.family = "monaco".into();
        document.config.font.size = 18.0;
        document.config.statusbar.mode = "theme".into();
        document.projects.push(ProjectDocument {
            id: "4:tmux|3:ssh|5:ryzen|6:legion|0:".into(),
            name: "legion".into(),
            path: "~/Developer/work/legion".into(),
            runtime: ProjectRuntime {
                id: "tmux".into(),
                options: BTreeMap::new(),
                session: None,
                socket: None,
                workspace_id: None,
            },
            transport: ProjectTransport {
                id: "ssh".into(),
                target: "ryzen".into(),
                options: BTreeMap::new(),
            },
            template: None,
            worktrees: Vec::new(),
            command: Vec::new(),
            env: BTreeMap::new(),
        });

        let raw = document.to_user_toml().unwrap();
        assert!(raw.contains("family = \"monaco\""));
        assert!(raw.contains("mode = \"theme\""));
        assert!(raw.contains("id = \"legion\""));
        assert!(raw.contains("target = \"ryzen\""));
        assert!(!raw.contains("[pool]"));
        assert!(!raw.contains("[ssh]"));
        assert!(!raw.contains("keybindings"));
        assert!(!raw.contains("[projects.runtime.options]"));
        assert!(!raw.contains("[projects.env]"));
        assert!(!raw.contains("command"));
        let restored = ConfigDocument::from_toml(&raw).unwrap();
        assert_eq!(restored.config.font.family, "monaco");
        assert_eq!(restored.config.font.size, 18.0);
        assert_eq!(restored.config.pool.max_slots, 20);
        assert_eq!(restored.projects[0].id, "legion");
        assert!(restored.projects[0].command.is_empty());
    }

    #[test]
    fn attach_identity_project_ids_become_stable_slugs_without_colliding() {
        let mut document = ConfigDocument::default();
        document.projects = vec![
            project_named("5:herdr|3:ssh|5:ryzen|6:legion|0:", "legion", "herdr"),
            project_named("4:tmux|3:ssh|5:ryzen|6:legion|0:", "legion", "tmux"),
            project_named("muxterm", "Muxterm", "tmux"),
        ];
        document.normalize_project_ids();
        assert_eq!(document.projects[0].id, "legion");
        assert_eq!(document.projects[1].id, "legion-tmux");
        assert_eq!(document.projects[2].id, "muxterm");
        document.normalize_project_ids();
        assert_eq!(document.projects[1].id, "legion-tmux");
    }

    fn project_named(id: &str, name: &str, runtime: &str) -> ProjectDocument {
        ProjectDocument {
            id: id.into(),
            name: name.into(),
            path: "~/work".into(),
            runtime: ProjectRuntime {
                id: runtime.into(),
                options: BTreeMap::new(),
                session: None,
                socket: None,
                workspace_id: None,
            },
            transport: ProjectTransport {
                id: "local".into(),
                target: String::new(),
                options: BTreeMap::new(),
            },
            template: None,
            worktrees: Vec::new(),
            command: Vec::new(),
            env: BTreeMap::new(),
        }
    }
}
