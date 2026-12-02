//! 窗口级快捷键表与相邻 Tab 策略。
//!
//! 移植自 `chrome/KeyBindings.swift` 与 `chrome/KeyBindingsConfig.swift`。
//!
//! 这里是**窗口动作**表，与 `terminal::keymap` 的按键字节编码是两件事：
//! 后者决定把什么字节发进 PTY，前者决定窗口要不要吃掉这次按键。
//!
//! macOS 表是事实标准，所以 `command` 字段照抄；gpui 在 macOS 上把
//! `Modifiers::platform()` 映射成 command，在 Linux 上映射成 control，
//! 由平台适配层负责，本模块保持纯粹可测。

use std::collections::{HashMap, HashSet};

/// 设置窗口的直达分区：菜单 `Settings ▸ …` 点开就落在这一页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsSection {
    /// 打开并停在第一页（`⌘,` 的老行为）。
    All,
    /// Appearance & Theme：字体、字号、主题。
    Appearance,
    /// Font：只要字体那一段。
    Font,
    /// Keyboard Shortcuts。
    Shortcuts,
    /// Projects（连接配置）。
    Projects,
}

impl SettingsSection {
    /// 分区对应的 manifest group id；`All` 不回退到固定分类。
    pub fn category(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Appearance => Some("appearance"),
            Self::Font => Some("font"),
            Self::Shortcuts => Some("shortcuts"),
            Self::Projects => Some("projects"),
        }
    }
}

/// 外观偏好：菜单 `Settings ▸ Appearance` 的三个互斥项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearanceMode {
    /// 配置里 `theme.name` 对应的取值。
    pub fn config_value(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "white",
            Self::Dark => "black",
        }
    }

    /// `theme.name` → 外观偏好。未知名字按「跟随系统」处理。
    pub fn from_config(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "white" | "light" => Self::Light,
            "black" | "dark" => Self::Dark,
            _ => Self::System,
        }
    }
}

/// macOS 客户端快捷键动作（与菜单 / Cmd 映射一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyAction {
    NewTab,
    SplitHorizontal,
    SplitVertical,
    SplitAuto,
    CloseWindow,
    ClosePane,
    /// 关闭当前 tab（Swift 命令面板里的 Close Tab；配置里可写 `close_tab`）。
    CloseTab,
    /// 1-based。
    SwitchTab(usize),
    SwitchLastTab,
    /// 当前 tab 的前一个 / 后一个。Cmd-1..9 盖不住第 10 个以后的 tab。
    PreviousTab,
    NextTab,
    NextPane,
    PrevPane,
    /// 在 OSC 133 命令刻度之间向前 / 向后跳转；不向 pane 发送按键。
    PreviousCommand,
    NextCommand,
    CommandPalette,
    QuickConnect,
    Attention,
    SearchWorkspace,
    SearchGlobal,
    Quit,
    IncreaseFontSize,
    DecreaseFontSize,
    ResetFontSize,
    TogglePaneFullscreen,
    /// 整个窗口全屏，与 pane zoom 分开。
    ToggleWindowFullscreen,
    /// 只在当前桌面里把窗口铺满，不进入全屏 Space。
    ToggleWindowZoom,
    OpenSettings,
    /// 独立输入框：写一段话再复制或写进当前 pane。
    OpenComposer,
    /// Cmd-V：读系统剪贴板写进当前 pane（菜单 Edit → Paste 也用它）。
    Paste,
    /// Cmd-C：把终端选区写进系统剪贴板（菜单 Edit → Copy）。
    Copy,
    CycleLayout,
    ToggleSidebar,
    /// 进入前端 Shells 聚合槽；不会向终端发送清屏字符。
    OpenShells,
    /// 进入前端 Agents 聚合槽；只投影已有源 Tab。
    OpenAgents,
    /// 1-based 打开顺序；0 永远是最后一个。
    SwitchWorkspace(usize),
    /// 菜单 File → Rename Workspace…：打开输入浮层。
    RenameWorkspace,
    /// 菜单 Window → Rename Tab…：打开输入浮层。
    RenameTab,
    /// 菜单 Window → Move Tab Left / Right。
    MoveTabLeft,
    MoveTabRight,
    /// 菜单 View → Move Pane to New Tab（Core `Task::BreakPane`）。
    MovePaneToNewTab,
    /// 菜单 Edit → Select All：选中当前 pane 的整个屏幕 + 历史。
    SelectAll,
    /// 菜单 View → Tab Bar on Top / Bottom。
    TabBarTop,
    TabBarBottom,
    /// 菜单 App → About Muxterm / Check for Updates…。
    About,
    CheckForUpdates,
    /// 菜单 `Settings ▸ …`：打开设置并直接落在某个分区。
    OpenSettingsSection(SettingsSection),
    /// 菜单 `Settings ▸ Appearance`：跟随系统 / 浅色 / 深色。
    Appearance(AppearanceMode),
}

impl KeyAction {
    /// 中文注释：动作是否属于「切换 tab」，供测试与菜单勾选使用。
    pub fn is_tab_switch(self) -> bool {
        matches!(
            self,
            KeyAction::SwitchTab(_)
                | KeyAction::SwitchLastTab
                | KeyAction::PreviousTab
                | KeyAction::NextTab
        )
    }
}

/// 修饰键 + 主键（大小写无关）的纯数据描述。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ShortcutCommand {
    Action(KeyAction),
    Record(KeyChord),
    CloseSettings,
}

/// 修饰键 + 主键（大小写无关）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub command: bool,
    pub shift: bool,
    pub option: bool,
    pub control: bool,
    pub key: String,
}

impl KeyChord {
    /// 构造时统一小写，比较就不受键盘布局大小写影响。
    pub fn new(command: bool, shift: bool, option: bool, control: bool, key: &str) -> Self {
        Self {
            command,
            shift,
            option,
            control,
            key: key.to_lowercase(),
        }
    }

    /// `Cmd+X` 简写。
    pub fn command(key: &str) -> Self {
        Self::new(true, false, false, false, key)
    }

    /// `Cmd+Shift+X` 简写。
    pub fn command_shift(key: &str) -> Self {
        Self::new(true, true, false, false, key)
    }

    /// `Alt+X` 简写。
    pub fn option(key: &str) -> Self {
        Self::new(false, false, true, false, key)
    }
}

/// 内置快捷键表。`Cmd+[` / `Cmd+]` 切 pane 必须保持不变。
///
/// 这是 macOS 表（`command` = ⌘），也是各平台菜单与设置的共同默认。
pub fn builtin_action(chord: &KeyChord) -> Option<KeyAction> {
    builtin_action_for(chord, true)
}

/// 当前平台的默认键表：剪贴板按平台惯例（macOS `⌘C/V`，其它 `Ctrl+Shift+C/V`）。
pub fn platform_builtin_action(chord: &KeyChord) -> Option<KeyAction> {
    builtin_action_for(
        chord,
        crate::frontend::gpui::platform::os() == crate::frontend::gpui::platform::DesktopOs::MacOs,
    )
}

/// 非 macOS 的剪贴板惯例。
///
/// 用户报障：Linux 上复制/粘贴被绑成 `Alt+C/V`。那是把 macOS 的 `⌘C/V`
/// 直接搬到命令键（Linux 默认 Alt）上，readline 的 `Alt+C` / `Alt+V` 因此失效。
/// 非 macOS 改成 `Ctrl+Shift+C/V`（gnome-terminal / konsole / xfce4-terminal 一致），
/// 并把命令键 + C/V 原样还给终端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardBinding {
    /// 照 macOS 表处理。
    Inherit,
    /// 绑定到动作。
    Bind(KeyAction),
    /// 不吃这个键，交给终端。
    PassThrough,
}

fn clipboard_binding(chord: &KeyChord, macos: bool) -> ClipboardBinding {
    if macos {
        return ClipboardBinding::Inherit;
    }
    if chord.control && chord.shift && !chord.command && !chord.option {
        return match chord.key.as_str() {
            "c" => ClipboardBinding::Bind(KeyAction::Copy),
            "v" => ClipboardBinding::Bind(KeyAction::Paste),
            _ => ClipboardBinding::Inherit,
        };
    }
    if chord.command && !chord.shift && !chord.control && !chord.option {
        return match chord.key.as_str() {
            "c" | "v" => ClipboardBinding::PassThrough,
            _ => ClipboardBinding::Inherit,
        };
    }
    ClipboardBinding::Inherit
}

fn builtin_action_for(chord: &KeyChord, macos: bool) -> Option<KeyAction> {
    match clipboard_binding(chord, macos) {
        ClipboardBinding::Bind(action) => return Some(action),
        ClipboardBinding::PassThrough => return None,
        ClipboardBinding::Inherit => {}
    }
    let key = chord.key.as_str();

    // Cmd-C 复制选区（不发 ^C 进 PTY）。
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "c" {
        return Some(KeyAction::Copy);
    }
    // 剪贴板也走统一动作表，原生菜单与快捷键录制不可绕开它。
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "v" {
        return Some(KeyAction::Paste);
    }
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "q" {
        return Some(KeyAction::Quit);
    }
    // Cmd+T 新建 tab
    if chord.command && !chord.shift && !chord.option && key == "t" {
        return Some(KeyAction::NewTab);
    }
    // Cmd-D 左右、Cmd-Shift-D 上下；Cmd-S 上下、Cmd-Shift-S 左右。
    // Cmd-V 必须留给粘贴。自动切分不再占用默认键。
    if chord.command && !chord.option && !chord.control {
        if key == "d" {
            return Some(if chord.shift {
                KeyAction::SplitVertical
            } else {
                KeyAction::SplitHorizontal
            });
        }
        if key == "s" {
            return Some(if chord.shift {
                KeyAction::SplitHorizontal
            } else {
                KeyAction::SplitVertical
            });
        }
    }
    // Cmd+W 只关当前层；整个窗口显式使用 Cmd+Shift+W。
    if chord.command && !chord.option && !chord.control && key == "w" {
        return Some(if chord.shift {
            KeyAction::CloseWindow
        } else {
            KeyAction::ClosePane
        });
    }
    // Cmd+1..9 切 tab；Cmd+Ctrl+N 留给 Workspace 切换。
    if chord.command && !chord.option && !chord.shift && !chord.control {
        if let Some(n) = single_digit(key) {
            return Some(KeyAction::SwitchTab(n));
        }
        if key == "0" {
            return Some(KeyAction::SwitchLastTab);
        }
        // Cmd-Left / Cmd-Right：相邻 tab。第 10 个以后没有数字键。
        if key == "left" {
            return Some(KeyAction::PreviousTab);
        }
        if key == "right" {
            return Some(KeyAction::NextTab);
        }
    }
    // Cmd+[ / Cmd+]：上一个 / 下一个 pane（焦点跟随）。
    // 中文输入法/键盘布局下平台可能直接给出全角括号，两种写法都认。
    if chord.command && !chord.shift && !chord.option {
        if key == "[" || key == "【" {
            return Some(KeyAction::PrevPane);
        }
        if key == "]" || key == "】" {
            return Some(KeyAction::NextPane);
        }
    }

    // Cmd+Option+↑/↓：在 shell 命令时间线中前后跳转。保留普通
    // ↑/↓、Cmd+↑/↓ 给 shell 与 TUI 自身。
    if chord.command && chord.option && !chord.shift && !chord.control {
        if key == "up" {
            return Some(KeyAction::PreviousCommand);
        }
        if key == "down" {
            return Some(KeyAction::NextCommand);
        }
    }

    // Cmd+A：选中当前 pane 的全部内容（菜单 Edit → Select All）。
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "a" {
        return Some(KeyAction::SelectAll);
    }

    // Cmd+K：进入 Shells 聚合槽（菜单 `View → Shells`，与 Swift 一致）。
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "k" {
        return Some(KeyAction::OpenShells);
    }

    // Cmd+Ctrl+A/S：进入 Agents / Shells 前端聚合槽。
    if chord.command && chord.control && !chord.option && !chord.shift {
        if key == "a" {
            return Some(KeyAction::OpenAgents);
        }
        if key == "s" {
            return Some(KeyAction::OpenShells);
        }
    }

    // Cmd+I：独立输入框。终端正在输入时也能直接用，不抢当前输入。
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "i" {
        return Some(KeyAction::OpenComposer);
    }

    // Cmd+P：QuickConnect 面板。右侧 workspace 图标隐藏，但快捷键保留。
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "p" {
        return Some(KeyAction::QuickConnect);
    }
    // Cmd+Shift+P：旧命令面板（保留）。
    if chord.command && chord.shift && !chord.option && key == "p" {
        return Some(KeyAction::CommandPalette);
    }
    // Cmd+R：通知 / Attention 面板。
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "r" {
        return Some(KeyAction::Attention);
    }
    // Cmd+F：当前 Workspace
    if chord.command && !chord.shift && !chord.option && key == "f" {
        return Some(KeyAction::SearchWorkspace);
    }
    // Cmd+= / Cmd++ 增大字体，Cmd+- 减小，Cmd+Shift+0 重置。
    if chord.command && !chord.option {
        if key == "=" || key == "+" {
            return Some(KeyAction::IncreaseFontSize);
        }
        if key == "-" {
            return Some(KeyAction::DecreaseFontSize);
        }
        if key == "0" && chord.shift && !chord.control {
            return Some(KeyAction::ResetFontSize);
        }
    }
    if chord.control && !chord.command && !chord.shift && !chord.option && key == "0" {
        return Some(KeyAction::ResetFontSize);
    }
    // Cmd+Shift+L：布局格式循环（tmux next-layout / 左右变上下）。
    if chord.command && chord.shift && !chord.option && !chord.control && key == "l" {
        return Some(KeyAction::CycleLayout);
    }
    // Colemak 字母：Cmd-Shift-F 是整个窗口全屏，Cmd-Shift-T 只铺满当前桌面。
    // 不再绑定 E。Cmd-Shift-Enter 仍可全屏；Cmd/Alt-Enter 只放大 pane。
    if chord.command && !chord.option && !chord.control {
        if chord.shift && (key == "f" || key == "\r" || key == "\n") {
            return Some(KeyAction::ToggleWindowFullscreen);
        }
        if chord.shift && key == "t" {
            return Some(KeyAction::ToggleWindowZoom);
        }
        if !chord.shift && key == "," {
            return Some(KeyAction::OpenSettings);
        }
        // Rex / gorex 习惯：Cmd-Shift-[ / ] 切相邻 tab，Cmd-Shift-R 重命名 tab。
        if chord.shift && key == "[" {
            return Some(KeyAction::PreviousTab);
        }
        if chord.shift && key == "]" {
            return Some(KeyAction::NextTab);
        }
        if chord.shift && key == "r" {
            return Some(KeyAction::RenameTab);
        }
    }
    // Ctrl-Tab / Ctrl-Shift-Tab：相邻 tab（Rex、VS Code、iTerm2 的通用习惯）。
    if chord.control && !chord.command && !chord.option && key == "tab" {
        return Some(if chord.shift {
            KeyAction::PreviousTab
        } else {
            KeyAction::NextTab
        });
    }
    if (key == "\r" || key == "\n")
        && !chord.shift
        && !chord.control
        && chord.command
        && !chord.option
    {
        return Some(KeyAction::TogglePaneFullscreen);
    }

    // Option 是终端的 Meta 键（`[platform.macos] option_as_alt` 默认开）：
    // Alt+字母必须留给 shell（readline 的 Alt-F/Alt-B），不做应用动作。
    // Linux / Windows 的命令键就是 Alt，`normalize_keystroke` 已把它折进
    // `command`，所以这里不保留 option-only 绑定不会丢掉任何窗口动作。

    // Cmd-B 切换主窗口侧边栏。
    if chord.command && !chord.shift && !chord.option && !chord.control && key == "b" {
        return Some(KeyAction::ToggleSidebar);
    }

    // Cmd+Ctrl+1..9 固定打开顺序；Cmd+Ctrl+0 永远最后一个。
    if chord.command && chord.control && !chord.shift && !chord.option {
        if key == "0" {
            return Some(KeyAction::SwitchWorkspace(0));
        }
        if let Some(n) = single_digit(key) {
            return Some(KeyAction::SwitchWorkspace(n));
        }
    }

    // Ctrl+Q 退出。Ctrl+D 不属于窗口快捷键：它必须作为 EOF
    // 发送给当前 pane 的前台进程，由 shell / 程序决定是否退出。
    if chord.control && !chord.command && key == "q" {
        return Some(KeyAction::Quit);
    }

    None
}

/// 物理位置已由平台换成 Colemak 标签；无法取得物理位置时才用布局字符。
/// 两个标签冲突时绝不再尝试另一套字母绑定，否则同一个键会产生两个语义。
pub fn builtin_action_for_event(physical: Option<&str>, chord: &KeyChord) -> Option<KeyAction> {
    let canonical = KeyChord {
        key: physical.unwrap_or(&chord.key).to_lowercase(),
        ..chord.clone()
    };
    builtin_action(&canonical)
}

/// 只有单个 `1..=9` 的数字键才算 tab 号；`"10"` 不是。
fn single_digit(key: &str) -> Option<usize> {
    let bytes = key.as_bytes();
    if bytes.len() != 1 {
        return None;
    }
    match bytes[0] {
        b'1'..=b'9' => Some((bytes[0] - b'0') as usize),
        _ => None,
    }
}

/// 解析键位。`custom` 来自 Core 的 `[[keybindings]]` / `shortcuts.overrides`，
/// 命中时优先于内置默认；`suppressed` 是被显式清空 bindings 的动作，
/// 它的内置键也必须一起失效。
pub fn action(
    chord: &KeyChord,
    custom: Option<&HashMap<KeyChord, KeyAction>>,
    suppressed: &HashSet<KeyAction>,
) -> Option<KeyAction> {
    if let Some(action) = custom.and_then(|map| map.get(chord)) {
        return Some(*action);
    }
    let builtin = platform_builtin_action(chord)?;
    if suppressed.contains(&builtin) {
        return None;
    }
    Some(builtin)
}

/// 数字键只覆盖前 9 个 tab。第 10 个及以后靠相邻偏移，到头就停。
pub fn adjacent_tab_index(active_index: usize, count: usize, offset: isize) -> Option<usize> {
    if count == 0 || active_index >= count || offset == 0 {
        return None;
    }
    let destination = active_index as isize + offset;
    if destination < 0 || destination >= count as isize {
        return None;
    }
    Some(destination as usize)
}

// ============================================================================
// 配置解析（Core `configDescribeJSON` 的 `values`）
// ============================================================================

/// 配置里的 action 名 → 窗口动作。未知名字返回 `None`，不猜。
pub fn action_from_name(name: &str) -> Option<KeyAction> {
    let fixed = match name {
        "select_all" => KeyAction::SelectAll,
        "new_window" | "new_tab" => KeyAction::NewTab,
        "new_pane" => KeyAction::SplitHorizontal,
        "new_pane_vertical" => KeyAction::SplitVertical,
        "split_auto" | "new_pane_auto" => KeyAction::SplitAuto,
        "switch_pane_prev" => KeyAction::PrevPane,
        "switch_pane_next" => KeyAction::NextPane,
        "previous_command" | "command_prev" => KeyAction::PreviousCommand,
        "next_command" | "command_next" => KeyAction::NextCommand,
        "close_pane" => KeyAction::ClosePane,
        "close_tab" => KeyAction::CloseTab,
        "close_window" => KeyAction::CloseWindow,
        "command_palette" => KeyAction::CommandPalette,
        "quick_connect" => KeyAction::QuickConnect,
        "search" => KeyAction::SearchWorkspace,
        // Swift 的 `KeyBindingsConfig.action(from:)` 漏了这两个名字，于是
        // `name(for:)` 能写出 `attention` / `search_global`，却再也读不回来，
        // 设置窗口保存一次就把用户配置吃掉了。这里补齐，让映射闭合。
        "search_global" => KeyAction::SearchGlobal,
        "attention" => KeyAction::Attention,
        "quit" => KeyAction::Quit,
        "increase_font_size" => KeyAction::IncreaseFontSize,
        "decrease_font_size" => KeyAction::DecreaseFontSize,
        "reset_font_size" => KeyAction::ResetFontSize,
        "toggle_pane_fullscreen" => KeyAction::TogglePaneFullscreen,
        "toggle_window_fullscreen" => KeyAction::ToggleWindowFullscreen,
        "toggle_window_zoom" => KeyAction::ToggleWindowZoom,
        "open_settings" => KeyAction::OpenSettings,
        "open_composer" | "composer" => KeyAction::OpenComposer,
        "paste" => KeyAction::Paste,
        "cycle_layout" | "next_layout" => KeyAction::CycleLayout,
        "switch_tab_last" => KeyAction::SwitchLastTab,
        "switch_tab_previous" | "previous_tab" => KeyAction::PreviousTab,
        "switch_tab_next" | "next_tab" => KeyAction::NextTab,
        "toggle_sidebar" => KeyAction::ToggleSidebar,
        "open_shells" => KeyAction::OpenShells,
        "open_agents" => KeyAction::OpenAgents,
        "switch_workspace_last" => KeyAction::SwitchWorkspace(0),
        _ => {
            if let Some(rest) = name.strip_prefix("switch_workspace_") {
                return rest.parse::<usize>().ok().and_then(|n| {
                    (1..=9)
                        .contains(&n)
                        .then_some(KeyAction::SwitchWorkspace(n))
                });
            }
            if let Some(rest) = name.strip_prefix("switch_tab_") {
                return rest
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| (1..=9).contains(&n).then_some(KeyAction::SwitchTab(n)));
            }
            return None;
        }
    };
    Some(fixed)
}

/// 动作对应的稳定配置标识符（与 Core action_catalog 一致）。
pub fn action_name(action: KeyAction) -> Option<String> {
    let fixed = match action {
        KeyAction::NewTab => "new_tab",
        KeyAction::SplitHorizontal => "new_pane",
        KeyAction::SplitVertical => "new_pane_vertical",
        KeyAction::SplitAuto => "split_auto",
        KeyAction::CloseWindow => "close_window",
        KeyAction::ClosePane => "close_pane",
        KeyAction::CloseTab => "close_tab",
        KeyAction::SwitchLastTab => "switch_tab_last",
        KeyAction::PreviousTab => "previous_tab",
        KeyAction::NextTab => "next_tab",
        KeyAction::NextPane => "switch_pane_next",
        KeyAction::PrevPane => "switch_pane_prev",
        KeyAction::PreviousCommand => "previous_command",
        KeyAction::NextCommand => "next_command",
        KeyAction::CommandPalette => "command_palette",
        KeyAction::QuickConnect => "quick_connect",
        KeyAction::Attention => "attention",
        KeyAction::SearchWorkspace => "search",
        KeyAction::SearchGlobal => "search_global",
        KeyAction::Quit => "quit",
        KeyAction::IncreaseFontSize => "increase_font_size",
        KeyAction::DecreaseFontSize => "decrease_font_size",
        KeyAction::ResetFontSize => "reset_font_size",
        KeyAction::TogglePaneFullscreen => "toggle_pane_fullscreen",
        KeyAction::ToggleWindowFullscreen => "toggle_window_fullscreen",
        KeyAction::ToggleWindowZoom => "toggle_window_zoom",
        KeyAction::OpenSettings => "open_settings",
        KeyAction::OpenComposer => "open_composer",
        KeyAction::Paste => "paste",
        KeyAction::Copy => "copy",
        KeyAction::CycleLayout => "cycle_layout",
        KeyAction::ToggleSidebar => "toggle_sidebar",
        KeyAction::OpenShells => "open_shells",
        KeyAction::OpenAgents => "open_agents",
        KeyAction::SwitchTab(n) => return Some(format!("switch_tab_{n}")),
        KeyAction::SwitchWorkspace(0) => "switch_workspace_last",
        KeyAction::SwitchWorkspace(n) => return Some(format!("switch_workspace_{n}")),
        KeyAction::SelectAll => "select_all",
        // 菜单专属动作：不参与配置文件的自定义键位（Swift 同样没有可配键）。
        KeyAction::RenameWorkspace
        | KeyAction::RenameTab
        | KeyAction::MoveTabLeft
        | KeyAction::MoveTabRight
        | KeyAction::MovePaneToNewTab
        | KeyAction::TabBarTop
        | KeyAction::TabBarBottom
        | KeyAction::About
        | KeyAction::CheckForUpdates
        | KeyAction::OpenSettingsSection(_)
        | KeyAction::Appearance(_) => return None,
    };
    Some(fixed.to_string())
}

/// 设置页行的稳定 id：优先用配置名；菜单专属动作没有配置名，用变体名的
/// snake_case 兜底（`RenameTab` → `rename_tab`），保证标题与 debug selector 不出现驼峰。
pub fn shortcut_id(action: KeyAction) -> String {
    if let Some(name) = action_name(action) {
        return name;
    }
    let mut id = String::new();
    for ch in format!("{action:?}").chars() {
        if ch.is_uppercase() && !id.is_empty() {
            id.push('_');
        }
        id.extend(ch.to_lowercase());
    }
    id
}

/// 配置里的键名对齐 NSEvent：`return` 是回车，`plus`/`equal`/`minus` 是字符。
/// 只裁空白，不能裁换行：`key = "\r"` 解出来就是一个 CR 键。
pub fn normalized_key(raw: &str) -> String {
    let key = raw.to_lowercase();
    match key.trim() {
        "return" | "enter" => "\r".to_string(),
        "plus" => "+".to_string(),
        "equal" | "equals" => "=".to_string(),
        "minus" | "hyphen" => "-".to_string(),
        _ => key,
    }
}

fn binding(key: &str, mods: &[String], action_name: &str) -> Option<(KeyChord, KeyAction)> {
    let action = action_from_name(action_name)?;
    let normalized = normalized_key(key);
    if normalized.is_empty() {
        return None;
    }
    let chord = KeyChord::new(
        mods.iter().any(|m| m == "command" || m == "super"),
        mods.iter().any(|m| m == "shift"),
        mods.iter().any(|m| m == "option" || m == "alt"),
        mods.iter().any(|m| m == "control"),
        &normalized,
    );
    Some((chord, action))
}

fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// macOS：丢掉 Core 默认表里 Alt-only 的行。
///
/// Core 的 `[[keybindings]]` 默认表是 Linux 风格的 Alt 命令键（`Alt+T` 新 tab…）。
/// macOS 的 Option 是终端的 Meta 前缀（`[platform.macos] option_as_alt` 默认开），
/// `Alt+F` 必须作为 ESC f 进 shell。只过滤默认表；`[shortcuts] overrides`
/// 是用户显式写的，原样保留。
pub fn without_option_default_keybindings(values: &serde_json::Value) -> serde_json::Value {
    let Some(rows) = values.get("keybindings").and_then(|v| v.as_array()) else {
        return values.clone();
    };
    let kept: Vec<serde_json::Value> = rows
        .iter()
        .filter(|row| {
            let mods = string_list(row.get("mods"));
            let option_only = mods.iter().any(|m| m == "alt")
                && !mods
                    .iter()
                    .any(|m| m == "command" || m == "super" || m == "control");
            !option_only
        })
        .cloned()
        .collect();
    let mut filtered = values.clone();
    if let Some(object) = filtered.as_object_mut() {
        object.insert("keybindings".into(), serde_json::Value::Array(kept));
    }
    filtered
}

/// 解析 Core 的 `values`。同时吃旧 `keybindings` 和新 `shortcuts.overrides`；
/// 后者后写入，同键覆盖。空 bindings 表示关掉该动作。
pub fn parse_values(values: &serde_json::Value) -> HashMap<KeyChord, KeyAction> {
    let mut result = HashMap::new();

    if let Some(rows) = values.get("keybindings").and_then(|v| v.as_array()) {
        for row in rows {
            let (Some(key), Some(action_name)) = (
                row.get("key").and_then(|v| v.as_str()),
                row.get("action").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            let mods = string_list(row.get("mods"));
            if let Some((chord, action)) = binding(key, &mods, action_name) {
                result.insert(chord, action);
            }
        }
    }

    if let Some(overrides) = values
        .get("shortcuts")
        .and_then(|v| v.get("overrides"))
        .and_then(|v| v.as_array())
    {
        for item in overrides {
            let (Some(action_name), Some(action)) = (
                item.get("action").and_then(|v| v.as_str()),
                item.get("action")
                    .and_then(|v| v.as_str())
                    .and_then(action_from_name),
            ) else {
                continue;
            };
            let bindings = item
                .get("bindings")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if bindings.is_empty() {
                result.retain(|_, value| *value != action);
                continue;
            }
            for row in &bindings {
                let Some(key) = row.get("key").and_then(|v| v.as_str()) else {
                    continue;
                };
                let mods = string_list(row.get("modifiers").or_else(|| row.get("mods")));
                if let Some((chord, action)) = binding(key, &mods, action_name) {
                    result.insert(chord, action);
                }
            }
        }
    }

    result
}

/// 空 bindings 的 override 才是禁用：Core 的 `resolve_effective_keybindings`
/// 对空数组会删掉该动作的全部预设键，非空则是在预设键之外**追加**。
/// 所以只有显式禁用的动作才需要把内置键也压掉；否则 Linux 时代写下的
/// Alt 类 override（`primary_key = "auto"` 在 macOS 是 Command）会把
/// Cmd-1 / Cmd-[ 这类内置键一起杀掉。
pub fn suppressed_actions(values: &serde_json::Value) -> HashSet<KeyAction> {
    let mut suppressed = HashSet::new();
    let Some(overrides) = values
        .get("shortcuts")
        .and_then(|v| v.get("overrides"))
        .and_then(|v| v.as_array())
    else {
        return suppressed;
    };
    for item in overrides {
        let Some(action) = item
            .get("action")
            .and_then(|v| v.as_str())
            .and_then(action_from_name)
        else {
            continue;
        };
        let empty = item
            .get("bindings")
            .and_then(|v| v.as_array())
            .map(|items| items.is_empty())
            .unwrap_or(true);
        if empty {
            suppressed.insert(action);
        }
    }
    suppressed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Linux / Windows：剪贴板是 Ctrl+Shift+C/V，命令键（默认 Alt）+C/V 还给终端。
    #[test]
    fn non_mac_clipboard_uses_ctrl_shift_and_leaves_alt_to_the_terminal() {
        let ctrl_shift_c = KeyChord::new(false, true, false, true, "c");
        let ctrl_shift_v = KeyChord::new(false, true, false, true, "v");
        assert_eq!(
            builtin_action_for(&ctrl_shift_c, false),
            Some(KeyAction::Copy)
        );
        assert_eq!(
            builtin_action_for(&ctrl_shift_v, false),
            Some(KeyAction::Paste)
        );
        // Linux 的命令键是 Alt：不能拿来当复制，readline 的 Alt-C / Alt-V 要用。
        assert_eq!(builtin_action_for(&KeyChord::command("c"), false), None);
        assert_eq!(builtin_action_for(&KeyChord::command("v"), false), None);
        // macOS 表不变：⌘C 复制，Ctrl+Shift+C 仍进终端。
        assert_eq!(
            builtin_action_for(&KeyChord::command("c"), true),
            Some(KeyAction::Copy)
        );
        assert_eq!(builtin_action_for(&ctrl_shift_c, true), None);
    }

    // === KeyBindingsTests（FlatChromeTests.swift）===

    /// 用户确认：Colemak ⌘D/⌘S/⌘T 对应 QWERTY ⌘G/⌘D/⌘F。
    #[test]
    fn colemak_is_the_anchor_for_every_default_shortcut() {
        for key in [
            "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q",
            "r", "s", "t", "u", "v", "w", "x", "y", "z", "1", "[", ",",
        ] {
            let physical = crate::frontend::gpui::model::physical_key::key_code(key).unwrap();
            let qwerty = crate::frontend::gpui::model::physical_key::us_char(physical).unwrap();
            for (command, shift, option, control) in [
                (true, false, false, false),
                (true, true, false, false),
                (true, false, false, true),
                (false, false, true, false),
                (false, false, false, true),
            ] {
                let canonical = KeyChord::new(command, shift, option, control, key);
                let qwerty_event = KeyChord {
                    key: qwerty.to_string(),
                    ..canonical.clone()
                };
                assert_eq!(
                    builtin_action_for_event(Some(key), &qwerty_event),
                    builtin_action(&canonical)
                );
            }
        }
    }

    #[test]
    fn physical_anchor_never_falls_back_to_a_conflicting_layout_action() {
        assert_eq!(
            builtin_action_for_event(Some("g"), &KeyChord::command("t")),
            None
        );
        assert_eq!(
            builtin_action_for_event(Some("d"), &KeyChord::command("g")),
            Some(KeyAction::SplitHorizontal)
        );
        assert_eq!(
            builtin_action_for_event(Some("t"), &KeyChord::command("f")),
            Some(KeyAction::NewTab)
        );
    }

    /// 没有物理键位（方向键 / 中文输入法全角括号 / 非 macOS）时行为不变。
    #[test]
    fn missing_physical_key_falls_back_to_the_layout_char() {
        assert_eq!(
            builtin_action_for_event(None, &KeyChord::command("left")),
            Some(KeyAction::PreviousTab)
        );
        assert_eq!(
            builtin_action_for_event(None, &KeyChord::command("【")),
            Some(KeyAction::PrevPane)
        );
    }

    /// Colemak 规范标签必须与 Swift 内置表逐键相同。
    #[test]
    fn canonical_labels_match_the_swift_builtin_table() {
        for key in [
            "t", "d", "s", "c", "v", "w", "a", "p", "f", "r", "k", "i", "1", "9", "[", "]",
        ] {
            let chord = KeyChord::command(key);
            assert_eq!(
                builtin_action_for_event(Some(key), &chord),
                builtin_action(&chord),
                "key {key}"
            );
        }
    }

    /// Option 是终端的 Meta 键：Alt+T/S/V/[ ]/0/1..9 都进 shell，不做窗口动作。
    ///
    /// 用户报障：Herdr 里 Alt-F（物理 F，Colemak 锚点 t）被当成 NewTab。
    #[test]
    fn option_letters_stay_terminal_keys() {
        for key in ["t", "s", "v", "[", "]", "0", "1", "9", "f", "b"] {
            assert_eq!(
                builtin_action(&KeyChord::option(key)),
                None,
                "Option+{key} 必须进终端"
            );
        }
        // Cmd 侧的动作都在，不受影响。
        assert_eq!(
            builtin_action(&KeyChord::command("t")),
            Some(KeyAction::NewTab)
        );
    }

    /// 对照 `testCommandZeroSwitchesToLastTab`。
    #[test]
    fn command_zero_switches_to_last_tab() {
        assert_eq!(
            builtin_action(&KeyChord::command("0")),
            Some(KeyAction::SwitchLastTab)
        );
    }

    /// 对照 `testCommandShiftZeroResetsFontSize`。
    #[test]
    fn command_shift_zero_resets_font_size() {
        assert_eq!(
            builtin_action(&KeyChord::command_shift("0")),
            Some(KeyAction::ResetFontSize)
        );
    }

    /// 对照 `testCommandArrowsSwitchAdjacentTabsPastTheNinth`。
    #[test]
    fn command_arrows_switch_adjacent_tabs_past_the_ninth() {
        assert_eq!(
            builtin_action(&KeyChord::command("left")),
            Some(KeyAction::PreviousTab)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("right")),
            Some(KeyAction::NextTab)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("9")),
            Some(KeyAction::SwitchTab(9))
        );
        assert_eq!(
            builtin_action(&KeyChord::command("10")),
            None,
            "没有第 10 个数字键；第 10 个 tab 只能靠左右相邻切换"
        );
        assert_eq!(builtin_action(&KeyChord::command_shift("left")), None);
        assert_eq!(
            builtin_action(&KeyChord::new(true, false, true, false, "right")),
            None
        );
        assert_eq!(
            builtin_action(&KeyChord::new(false, false, false, false, "left")),
            None
        );
        assert_eq!(
            action_from_name("switch_tab_previous"),
            Some(KeyAction::PreviousTab)
        );
        assert_eq!(action_from_name("next_tab"), Some(KeyAction::NextTab));
    }

    /// 对照 `testAdjacentTabStopsAtTheEnds`。
    #[test]
    fn adjacent_tab_stops_at_the_ends() {
        assert_eq!(adjacent_tab_index(8, 12, 1), Some(9));
        assert_eq!(adjacent_tab_index(9, 12, 1), Some(10));
        assert_eq!(adjacent_tab_index(11, 12, -1), Some(10));
        assert_eq!(
            adjacent_tab_index(11, 12, 1),
            None,
            "最后一个 tab 再向右必须停住"
        );
        assert_eq!(adjacent_tab_index(0, 12, -1), None);
        assert_eq!(adjacent_tab_index(3, 12, 0), None);
        assert_eq!(adjacent_tab_index(12, 12, -1), None);
    }

    /// 对照 `testCmdBracketPaneSwitchMapping`。
    #[test]
    fn command_bracket_maps_to_pane_switch() {
        assert_eq!(
            builtin_action(&KeyChord::command("[")),
            Some(KeyAction::PrevPane)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("]")),
            Some(KeyAction::NextPane)
        );
    }

    /// 对照 `testCmdBracketIgnoresShift`；但 Rex / gorex 习惯用 `Shift-Cmd-[ / ]`
    /// 切相邻 tab，所以带 shift 时落的是 tab 动作而不是 pane 动作。
    #[test]
    fn command_bracket_ignores_shift() {
        // 中文键盘布局下就是全角括号，必须同样触发。
        assert_eq!(
            builtin_action(&KeyChord::command("【")),
            Some(KeyAction::PrevPane)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("】")),
            Some(KeyAction::NextPane)
        );
        assert_eq!(
            builtin_action(&KeyChord::command_shift("[")),
            Some(KeyAction::PreviousTab)
        );
        assert_eq!(
            builtin_action(&KeyChord::command_shift("]")),
            Some(KeyAction::NextTab)
        );
    }

    /// Ctrl-Tab / Ctrl-Shift-Tab：相邻 tab（Rex、VS Code、iTerm2 通用习惯）。
    #[test]
    fn control_tab_switches_tabs() {
        let next = KeyChord::new(false, false, false, true, "tab");
        let previous = KeyChord::new(false, true, false, true, "tab");
        assert_eq!(builtin_action(&next), Some(KeyAction::NextTab));
        assert_eq!(builtin_action(&previous), Some(KeyAction::PreviousTab));
    }

    /// Shift-Cmd-R 重命名当前 tab（Rex 习惯）；Cmd-R 仍是 Attention。
    #[test]
    fn shift_command_r_renames_the_tab() {
        assert_eq!(
            builtin_action(&KeyChord::command_shift("r")),
            Some(KeyAction::RenameTab)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("r")),
            Some(KeyAction::Attention)
        );
    }

    /// 对照 `testCommandTimelineShortcutsUseOnlyCommandOptionArrows`。
    #[test]
    fn command_timeline_shortcuts_use_only_command_option_arrows() {
        let up = KeyChord::new(true, false, true, false, "up");
        let down = KeyChord::new(true, false, true, false, "down");
        assert_eq!(builtin_action(&up), Some(KeyAction::PreviousCommand));
        assert_eq!(builtin_action(&down), Some(KeyAction::NextCommand));
        assert_eq!(builtin_action(&KeyChord::command("up")), None);
        assert_eq!(builtin_action(&KeyChord::option("down")), None);
    }

    /// 对照 `testCommonCmdShortcutsUnchanged`。
    #[test]
    fn common_command_shortcuts_unchanged() {
        assert_eq!(
            builtin_action(&KeyChord::command("t")),
            Some(KeyAction::NewTab)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("d")),
            Some(KeyAction::SplitHorizontal),
            "Cmd-D 固定左右切分，不再按形状自动选方向"
        );
        assert_eq!(
            builtin_action(&KeyChord::command_shift("d")),
            Some(KeyAction::SplitVertical),
            "Cmd-Shift-D 上下切分"
        );
        assert_eq!(
            builtin_action(&KeyChord::command("s")),
            Some(KeyAction::SplitVertical),
            "Cmd-S 上下切分"
        );
        assert_eq!(
            builtin_action(&KeyChord::command_shift("s")),
            Some(KeyAction::SplitHorizontal),
            "Cmd-Shift-S 左右切分"
        );
        assert_eq!(
            builtin_action(&KeyChord::command("v")),
            Some(KeyAction::Paste),
            "Cmd-V 统一派发为粘贴，不能再拦截成切分"
        );
        assert_eq!(
            builtin_action(&KeyChord::command("w")),
            Some(KeyAction::ClosePane)
        );
        assert_eq!(
            builtin_action(&KeyChord::command_shift("w")),
            Some(KeyAction::CloseWindow)
        );
        assert_eq!(
            builtin_action(&KeyChord::new(true, false, false, true, "w")),
            None
        );
        assert_eq!(
            builtin_action(&KeyChord::command("2")),
            Some(KeyAction::SwitchTab(2))
        );
        assert_eq!(
            builtin_action(&KeyChord::new(false, false, false, true, "d")),
            None,
            "Ctrl+D 必须留给当前 pane 的前台进程处理 EOF"
        );
        assert_eq!(
            builtin_action(&KeyChord::command_shift("p")),
            Some(KeyAction::CommandPalette)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("p")),
            Some(KeyAction::QuickConnect)
        );
    }

    /// 聚合槽不占数字编号：Shells = `Cmd-Ctrl-S`，Agents = `Cmd-Ctrl-A`。
    ///
    /// 回归：Shells 曾占用 `Cmd-Shift-1`，于是侧栏第一个 workspace 的「1」
    /// 与它撞位；现在 1..9 只属于打开的 workspace。
    #[test]
    fn aggregates_use_letters_and_never_take_a_number() {
        assert_eq!(
            builtin_action(&KeyChord::new(true, false, false, true, "s")),
            Some(KeyAction::OpenShells)
        );
        assert_eq!(
            builtin_action(&KeyChord::new(true, false, false, true, "a")),
            Some(KeyAction::OpenAgents)
        );
        // `Cmd-Ctrl-1..9` 是已打开 workspace 的编号，不能被聚合抢走。
        for number in 1..=9 {
            assert_eq!(
                builtin_action(&KeyChord::new(
                    true,
                    false,
                    false,
                    true,
                    &number.to_string()
                )),
                Some(KeyAction::SwitchWorkspace(number))
            );
        }
        // `Cmd-Shift-1` 不再是 Shells：它属于 tab 快捷键那一层。
        assert_ne!(
            builtin_action(&KeyChord::command_shift("1")),
            Some(KeyAction::OpenShells)
        );
    }

    /// 对照 `testCmdFontZoomShortcuts`。
    #[test]
    fn command_font_zoom_shortcuts() {
        assert_eq!(
            builtin_action(&KeyChord::command("=")),
            Some(KeyAction::IncreaseFontSize)
        );
        assert_eq!(
            builtin_action(&KeyChord::command_shift("=")),
            Some(KeyAction::IncreaseFontSize)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("+")),
            Some(KeyAction::IncreaseFontSize)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("-")),
            Some(KeyAction::DecreaseFontSize)
        );
        assert_eq!(
            builtin_action(&KeyChord::command_shift("0")),
            Some(KeyAction::ResetFontSize)
        );
    }

    /// 对照 `testCmdShiftLCyclesLayout`。
    #[test]
    fn command_shift_l_cycles_layout() {
        assert_eq!(
            builtin_action(&KeyChord::command_shift("l")),
            Some(KeyAction::CycleLayout)
        );
    }

    /// 对照 `testCmdEnterTogglesPaneFullscreen`。
    #[test]
    fn command_enter_toggles_pane_fullscreen() {
        assert_eq!(
            builtin_action(&KeyChord::command("\r")),
            Some(KeyAction::TogglePaneFullscreen)
        );
        assert_eq!(
            builtin_action(&KeyChord::command("\n")),
            Some(KeyAction::TogglePaneFullscreen)
        );
    }

    /// 对照 `testAltEnterTogglesPaneFullscreen` 的 Cmd 部分：Option+Enter 是
    /// 终端的 Meta-Enter（ESC CR），不能拿来放大 pane。
    #[test]
    fn option_enter_stays_a_terminal_key() {
        assert_eq!(
            builtin_action(&KeyChord::command("\r")),
            Some(KeyAction::TogglePaneFullscreen)
        );
        assert_eq!(
            builtin_action(&KeyChord::option("\r")),
            None,
            "Option+Enter 必须进终端"
        );
        assert_eq!(
            builtin_action(&KeyChord::option("\n")),
            None,
            "Option+Enter 必须进终端"
        );
        assert_eq!(
            builtin_action(&KeyChord::new(true, false, true, false, "\r")),
            None
        );
    }

    // === ShortcutEditorTests（配置侧）===

    /// 对照 `testPresetStyleOverridesKeepBuiltinChords`：非空 override 是追加，
    /// 不能把内置 Cmd 键一起压掉。
    #[test]
    fn preset_style_overrides_keep_builtin_chords() {
        let values = json!({
            "shortcuts": {
                "preset": "qwerty",
                "primary_key": "auto",
                "overrides": [
                    {"action": "switch_tab_1", "bindings": [{"key": "1", "modifiers": ["alt"]}]},
                    {"action": "switch_pane_prev", "bindings": [{"key": "[", "modifiers": ["alt"]}]},
                    {"action": "switch_pane_next", "bindings": [{"key": "]", "modifiers": ["alt"]}]}
                ]
            }
        });
        let custom = parse_values(&values);
        let suppressed = suppressed_actions(&values);
        assert!(suppressed.is_empty(), "非空 override 不是禁用");
        for chord in [
            KeyChord::command("1"),
            KeyChord::command("["),
            KeyChord::command("]"),
        ] {
            assert!(
                action(&chord, Some(&custom), &suppressed).is_some(),
                "内置键必须仍然生效: {}",
                chord.key
            );
        }
        // 用户显式写的 Alt 绑定仍然生效：默认表不占 Option，但不夺走用户的选择。
        assert_eq!(
            action(&KeyChord::option("1"), Some(&custom), &suppressed),
            Some(KeyAction::SwitchTab(1))
        );
    }

    /// 对照 `testEmptyOverrideSuppressesBuiltinChord`：空 bindings 才是真禁用。
    #[test]
    fn empty_override_suppresses_builtin_chord() {
        let values = json!({
            "shortcuts": {
                "overrides": [{"action": "switch_pane_next", "bindings": []}]
            }
        });
        let custom = parse_values(&values);
        let suppressed = suppressed_actions(&values);
        assert_eq!(suppressed, HashSet::from([KeyAction::NextPane]));
        assert_eq!(
            action(&KeyChord::command("]"), Some(&custom), &suppressed),
            None
        );
        assert!(
            action(&KeyChord::command("["), Some(&custom), &suppressed).is_some(),
            "只禁用被显式关闭的那一个动作"
        );
    }

    /// 旧 `[[keybindings]]` 段也吃，且 mods 里的 `super` / `alt` 别名要认。
    #[test]
    fn legacy_keybindings_section_is_parsed() {
        let values = json!({
            "keybindings": [
                {"key": "d", "mods": ["super", "shift"], "action": "new_pane"},
                {"key": "Return", "mods": ["alt"], "action": "new_tab"},
                {"key": "plus", "mods": ["command"], "action": "increase_font_size"},
                {"key": "d", "mods": ["alt"], "action": "자모"} // 未知 action 被丢弃
            ]
        });
        let custom = parse_values(&values);
        assert_eq!(
            custom.get(&KeyChord::command_shift("d")),
            Some(&KeyAction::SplitHorizontal)
        );
        assert_eq!(
            custom.get(&KeyChord::option("\r")),
            Some(&KeyAction::NewTab),
            "return 必须归一成 CR"
        );
        assert_eq!(
            custom.get(&KeyChord::command("+")),
            Some(&KeyAction::IncreaseFontSize),
            "plus 必须归一成 +"
        );
        assert_eq!(custom.len(), 3, "未知 action 不进表");
    }

    /// 对照 `testOverrideDisablesBuiltinChord` 的语义：override 值覆盖同键默认。
    #[test]
    fn override_values_win_over_builtin() {
        let values = json!({
            "shortcuts": {
                "overrides": [{"action": "open_agents", "bindings": [{"key": "t", "modifiers": ["command"]}]}]
            }
        });
        let custom = parse_values(&values);
        assert_eq!(
            action(&KeyChord::command("t"), Some(&custom), &HashSet::new()),
            Some(KeyAction::OpenAgents),
            "自定义键位优先于内置"
        );
        assert_eq!(
            action(&KeyChord::command("d"), Some(&custom), &HashSet::new()),
            Some(KeyAction::SplitHorizontal),
            "未覆盖的键仍走默认"
        );
    }

    /// action 名与动作的双向映射必须闭合，否则设置窗口写不回去。
    #[test]
    fn action_names_round_trip() {
        let cases = [
            KeyAction::NewTab,
            KeyAction::SplitHorizontal,
            KeyAction::SplitVertical,
            KeyAction::SplitAuto,
            KeyAction::CloseWindow,
            KeyAction::ClosePane,
            KeyAction::SwitchTab(3),
            KeyAction::SwitchLastTab,
            KeyAction::PreviousTab,
            KeyAction::NextTab,
            KeyAction::NextPane,
            KeyAction::PrevPane,
            KeyAction::PreviousCommand,
            KeyAction::NextCommand,
            KeyAction::CommandPalette,
            KeyAction::QuickConnect,
            KeyAction::Attention,
            KeyAction::SearchWorkspace,
            KeyAction::SearchGlobal,
            KeyAction::Quit,
            KeyAction::IncreaseFontSize,
            KeyAction::DecreaseFontSize,
            KeyAction::ResetFontSize,
            KeyAction::TogglePaneFullscreen,
            KeyAction::ToggleWindowFullscreen,
            KeyAction::ToggleWindowZoom,
            KeyAction::OpenSettings,
            KeyAction::OpenComposer,
            KeyAction::CycleLayout,
            KeyAction::ToggleSidebar,
            KeyAction::OpenShells,
            KeyAction::OpenAgents,
            KeyAction::SwitchWorkspace(0),
            KeyAction::SwitchWorkspace(4),
        ];
        for case in cases {
            let name = action_name(case).expect("每个动作都要有配置名");
            assert_eq!(action_from_name(&name), Some(case), "往返失败: {name}");
        }
    }

    /// 配置名解析不接受越界编号，避免 `switch_tab_10` 这种假键位。
    #[test]
    fn out_of_range_action_names_are_rejected() {
        assert_eq!(action_from_name("switch_tab_10"), None);
        assert_eq!(action_from_name("switch_workspace_10"), None);
        assert_eq!(action_from_name("switch_tab_0"), None);
        assert_eq!(action_from_name("nonsense"), None);
    }
}
