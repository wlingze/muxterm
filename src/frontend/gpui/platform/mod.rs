//! 平台相关的接线。纯逻辑一律放在 `model/`，这里只做「gpui ↔ 操作系统」。
//!
//! 分层：
//! - [`desktop`]：OS 策略表（默认字体、命令键、菜单呈现、窗口装饰）。纯函数。
//! - [`clipboard_image`]：剪贴板图片 → PNG（各平台取到的原始格式不同）。
//! - `macos_menu` / `macos_keys`：macOS 原生菜单栏与物理键位监视器，
//!   仅 macOS 编译。
//! - 本文件：按 `target_os` 分派的稳定 API，其余模块只调这里。

pub mod clipboard_image;
pub mod desktop;

pub use desktop::{DesktopOs, PrimaryModifier};
use gpui::{Keystroke, Modifiers};

// objc 的 `msg_send!` / `class!` 宏内部会引用 `cargo-clippy` 等 cfg，
// 在 2021 edition 下触发 `unexpected_cfgs`。这是依赖宏的噪音，与本 crate 无关。
#[cfg(target_os = "macos")]
#[allow(unexpected_cfgs)]
pub mod macos_menu;

#[cfg(target_os = "macos")]
pub use macos_menu::{install_menu, refresh_menu};

#[cfg(target_os = "macos")]
#[allow(unexpected_cfgs)]
pub mod macos_keys;

/// 诊断：导出本进程所有线程的当前状态（卡顿现场取样）。
///
/// Linux 读 `/proc/self/task/*`：线程名、调度状态、内核等待点（wchan）
/// 和当前系统调用。macOS 走 `proc_pidinfo`：先列线程，再逐个读
/// `proc_threadinfo`（线程名、运行状态、睡眠时间、CPU 占用）。两者都能在
/// 主线程卡住时给出「谁在等」；没有这层，macOS 上的卡顿日志只有一行心跳，
/// 现场无法复现也排不掉。其它平台返回空，调用方只记耗时。
pub fn thread_states() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let mut rows = Vec::new();
        let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
            return rows;
        };
        for entry in tasks.flatten() {
            let tid = entry.file_name().to_string_lossy().to_string();
            let read = |name: &str| {
                std::fs::read_to_string(entry.path().join(name))
                    .map(|text| text.trim().to_string())
                    .unwrap_or_default()
            };
            let comm = read("comm");
            let stat = read("stat");
            // `stat` 的 comm 字段带括号且可能包含空格，从最后一个 ')' 往后数。
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or("?");
            let wchan = read("wchan");
            let syscall = read("syscall");
            rows.push(format!(
                "tid={tid} comm={comm} state={state} wchan={wchan} syscall={syscall}"
            ));
        }
        rows
    }
    #[cfg(target_os = "macos")]
    {
        macos_thread_states()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Vec::new()
    }
}

/// `sys/proc_info.h` 的 `PROC_PIDLISTTHREADS`（libc 没导出）。
#[cfg(target_os = "macos")]
const PROC_PIDLISTTHREADS: libc::c_int = 6;

/// `sys/proc_info.h` 的线程运行状态。
#[cfg(target_os = "macos")]
fn thread_run_state(state: i32) -> &'static str {
    match state {
        1 => "running",
        2 => "stopped",
        3 => "waiting",
        4 => "uninterruptible",
        5 => "halted",
        _ => "?",
    }
}

#[cfg(target_os = "macos")]
fn macos_thread_states() -> Vec<String> {
    let pid = std::process::id() as libc::c_int;
    let mut tids = vec![0u64; 512];
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDLISTTHREADS,
            0,
            tids.as_mut_ptr() as *mut libc::c_void,
            (tids.len() * std::mem::size_of::<u64>()) as libc::c_int,
        )
    };
    if written <= 0 {
        return Vec::new();
    }
    let count = (written as usize / std::mem::size_of::<u64>()).min(tids.len());
    tids.truncate(count);

    let mut rows = Vec::with_capacity(tids.len());
    for tid in tids {
        let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_threadinfo>() as libc::c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTHREADINFO,
                tid,
                &mut info as *mut _ as *mut libc::c_void,
                size,
            )
        };
        if read < size {
            continue;
        }
        let name = info
            .pth_name
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| *byte as u8 as char)
            .collect::<String>();
        rows.push(format!(
            "tid={tid} comm={name} state={} sleep_s={} cpu_permille={} priority={}",
            thread_run_state(info.pth_run_state),
            info.pth_sleep_time,
            info.pth_cpu_usage,
            info.pth_curpri,
        ));
    }
    rows
}

/// 仅主终端的真实窗口调用；不能用 NSApp.keyWindow（Apply 时它是设置窗口）。
#[cfg(target_os = "macos")]
pub fn bind_main_window_controls(
    owner: &gpui::Entity<super::state::GpuiApp>,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    use objc2_app_kit::{NSView, NSWindowButton};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: gpui 在 AppKit 主线程借出当前 Window 的 NSView；不保存裸指针。
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    let Some(native) = view.window() else { return };
    let set_visible = move |show: bool| {
        for kind in [
            NSWindowButton::CloseButton,
            NSWindowButton::MiniaturizeButton,
            NSWindowButton::ZoomButton,
        ] {
            if let Some(button) = native.standardWindowButton(kind) {
                button.setHidden(!show);
            }
        }
    };
    let mut visible = owner.read(cx).show_title_bar();
    set_visible(visible);
    window
        .observe(owner, cx, move |owner, _, cx| {
            let show = owner.read(cx).show_title_bar();
            if show != visible {
                set_visible(show);
                visible = show;
            }
        })
        .detach();
}

#[cfg(not(target_os = "macos"))]
pub fn bind_main_window_controls(
    _: &gpui::Entity<super::state::GpuiApp>,
    _: &mut gpui::Window,
    _: &mut gpui::App,
) {
}

/// 当前平台。
pub const fn os() -> DesktopOs {
    DesktopOs::current()
}

/// 窗口标题栏配置。
///
/// 启动失败时给用户看的可见提示。
///
/// macOS 的 `.app` 由 LaunchServices 启动，stderr 被丢弃：没有弹窗时用户
/// 只会看到「双击没反应 / 一进来就卡住」。这里在退出前弹一个可读错误框，
/// 同时仍然写一行日志（`--log-file` 里能查）。
///
/// 只有致命启动失败才走这里，不是通用弹窗接口。
#[allow(unexpected_cfgs)] // objc 的宏内部引用 `cargo-clippy` cfg（见文件头）
pub fn report_startup_failure(message: &str) {
    tracing::error!(target = "muxterm", "启动失败: {message}");
    #[cfg(target_os = "macos")]
    {
        use objc::runtime::Object;
        use objc::{class, msg_send, sel, sel_impl};

        /// Rust `&str` → `NSString`（+0 之后由 alert 持有）。
        unsafe fn nsstring(text: &str) -> *mut Object {
            let raw = std::ffi::CString::new(text.replace('\0', "")).unwrap_or_default();
            let allocated: *mut Object = msg_send![class!(NSString), alloc];
            msg_send![allocated, initWithUTF8String: raw.as_ptr()]
        }

        // SAFETY: 全部是 AppKit 的常规同步调用，字符串参数都以 NUL 结尾。
        unsafe {
            // 没有这一步 `NSAlert` 也拿不到运行环境（`main` 还没进 gpui）。
            let _app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
            let alert: *mut Object = msg_send![class!(NSAlert), new];
            if !alert.is_null() {
                let title = nsstring("Muxterm 启动失败");
                let detail = nsstring(message);
                let _: () = msg_send![alert, setMessageText: title];
                let _: () = msg_send![alert, setInformativeText: detail];
                let _: *mut Object = msg_send![alert, addButtonWithTitle: nsstring("退出")];
                let _: () = msg_send![alert, runModal];
                let _: () = msg_send![alert, release];
                let _: () = msg_send![title, release];
                let _: () = msg_send![detail, release];
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{message}");
    }
}

/// macOS：`appears_transparent: true` 让 gpui 用
/// `NSFullSizeContentView + titlebarAppearsTransparent + titleVisibility=hidden`，
/// 系统只剩三个 traffic lights 浮在内容上，标题文字由前端自绘（见
/// `chrome/title_bar.rs` 的原生标题条）。Linux / Windows 的标题栏由窗口
/// 管理器画，传 `None` 让系统决定（Wayland 的 xdg-decoration 走服务端装饰，
/// GNOME 才会给关闭按钮）。
pub fn titlebar_options() -> Option<gpui::TitlebarOptions> {
    titlebar_options_for(os())
}

/// [`titlebar_options`] 的纯函数版本：平台是参数，三个平台的期望值都能在本机测。
pub fn titlebar_options_for(platform: DesktopOs) -> Option<gpui::TitlebarOptions> {
    match platform {
        DesktopOs::MacOs => Some(gpui::TitlebarOptions {
            title: Some(" ".into()),
            // 透明标题栏 + full-size content view：系统不再画那条白底标题栏，
            // 也不会把标题文字画在内容上；前端自己画 28pt 的标题条。
            appears_transparent: true,
            traffic_light_position: None,
        }),
        // Windows：gpui 把 `titlebar: None` 当成「隐藏标题栏」（
        // `appears_transparent` 默认 true），窗口就成了无边框、没有关闭按钮。
        // 传 `appears_transparent: false` 才会保留系统的标题栏 / 关闭按钮。
        DesktopOs::Windows => Some(gpui::TitlebarOptions {
            title: Some("Muxterm".into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        // Linux：标题栏交给窗口管理器；只有客户端装饰（GNOME Wayland）时
        // 前端自绘（见 `chrome/title_bar.rs`）。
        DesktopOs::Linux => None,
    }
}

/// 窗口装饰请求。
///
/// Linux 主动要**客户端装饰**：GNOME（Mutter）不实现服务端装饰，也不回
/// `xdg-decoration` 的 configure；不请求 Client 时 gpui 会先按 Server 记账
/// （`request_decorations` 默认 Server），于是既没有系统标题栏、也不会画我们的
/// —— 用户报的「Linux 没有关闭按钮」就是这个。
///
/// 反过来要 Client 之后：Mutter 保持 Client → 我们自绘；
/// KDE 之类支持服务端装饰的合成器会回 ServerSide，`window_decorations()`
/// 翻回 Server，自绘条自动隐藏，不会出现两条标题栏。
pub fn window_decorations() -> Option<gpui::WindowDecorations> {
    window_decorations_for(os())
}

/// [`window_decorations`] 的纯函数版本（三平台都能在本机测）。
pub fn window_decorations_for(platform: DesktopOs) -> Option<gpui::WindowDecorations> {
    match platform {
        DesktopOs::Linux => Some(gpui::WindowDecorations::Client),
        DesktopOs::MacOs | DesktopOs::Windows => None,
    }
}

/// 需要自绘窗口标题栏吗？
///
/// 只有客户端装饰（Wayland/GNOME 的 `xdg-decoration` 回 client）才需要：服务端
/// 装饰时系统已经画了标题栏和关闭按钮，再画一条就成了两条。macOS 例外
/// （原生窗口 + traffic lights）。
pub fn needs_client_title_bar(decorations: gpui::Decorations) -> bool {
    needs_client_title_bar_for(os(), decorations)
}

/// [`needs_client_title_bar`] 的纯函数版本。
pub fn needs_client_title_bar_for(platform: DesktopOs, decorations: gpui::Decorations) -> bool {
    !matches!(platform, DesktopOs::MacOs) && matches!(decorations, gpui::Decorations::Client { .. })
}

/// 当前平台有原生应用菜单栏吗（macOS 是，Linux / Windows 用自绘菜单条）。
pub const fn uses_native_menu_bar() -> bool {
    os().uses_native_menu_bar()
}

/// 是否是「系统只留 traffic lights、标题条由前端画」的平台（macOS）。
pub const fn needs_native_title_strip() -> bool {
    os().needs_native_title_strip()
}

/// 运行期生效的命令键。默认值由平台决定（macOS = Command，其它 = Alt），
/// 配置 `[shortcuts] primary_key` 生效后覆盖。
static PRIMARY: std::sync::OnceLock<std::sync::Mutex<PrimaryModifier>> = std::sync::OnceLock::new();

fn primary_slot() -> &'static std::sync::Mutex<PrimaryModifier> {
    PRIMARY.get_or_init(|| std::sync::Mutex::new(PrimaryModifier::default_for(os())))
}

/// 写入配置里的 `[shortcuts] primary_key`（`auto` 回到平台默认）。
///
/// 由 `GpuiApp::apply_shortcut_values` 在每次配置快照落地时调用；失败
/// （未知值 / 锁中毒）保持原值，不 panic。
pub fn set_primary_key(value: &str) {
    let next = PrimaryModifier::parse(value).unwrap_or_else(|| PrimaryModifier::default_for(os()));
    if let Ok(mut slot) = primary_slot().lock() {
        *slot = next;
    }
}

/// 当前生效的命令键。
pub fn primary_modifier() -> PrimaryModifier {
    primary_slot()
        .lock()
        .map(|slot| *slot)
        .unwrap_or_else(|poisoned| *poisoned.into_inner())
}

/// 命令键的显示名（macOS `⌘`，Linux/Windows `Alt` / `Ctrl` …）。
pub fn primary_label() -> &'static str {
    desktop::primary_label(os(), primary_modifier())
}

/// 这一次输入事件里「命令键」按下了吗？
///
/// 鼠标链接点击、子视图（命令面板 / 设置窗口）的快捷键都走这里，
/// 不再各自读 `modifiers.platform`（Linux 上那是 Super，Windows 上是 Win）。
pub fn command_held(modifiers: &Modifiers) -> bool {
    desktop::chord_modifiers(os(), primary_modifier(), modifiers).command
}

/// 把 gpui 的原生按键归一化成「命令键」语义的 keystroke。
///
/// macOS 原样返回（Command = `platform`）。Linux / Windows 把配置的命令键
/// 映射到 `platform` 字段，其余字段清掉被消费的那一位——这样 `handle_key`
/// 里既有的 `modifiers.platform` 判定无需改动就能跨平台。
pub fn normalize_keystroke(keystroke: &Keystroke) -> Keystroke {
    let chord = desktop::chord_modifiers(os(), primary_modifier(), &keystroke.modifiers);
    let mut normalized = keystroke.clone();
    normalized.modifiers.platform = chord.command;
    normalized.modifiers.shift = chord.shift;
    normalized.modifiers.alt = chord.option;
    normalized.modifiers.control = chord.control;
    normalized
}

/// 没命中动作表的命令键组合要不要交回终端？
///
/// macOS 上 Command 是纯界面键，任何 Cmd 组合都不进终端；
/// Linux / Windows 上命令键常常同时是终端的 Meta 键（缺省 Alt），
/// 不交回去就会吃掉 readline 的 Alt-F / Alt-B。
pub fn unbound_command_reaches_terminal() -> bool {
    !matches!(os(), DesktopOs::MacOs)
}

/// 菜单 / 设置页里的快捷键提示：macOS 连写（`⌘⇧T`），其它平台加号（`Alt+Shift+T`）。
///
/// `parts` 是已经过滤好、排好序的修饰键显示名。
pub fn format_shortcut(parts: &[&str], key: &str) -> String {
    if desktop::uses_compact_shortcut_labels(os()) {
        let mut out = String::new();
        for label in parts {
            out.push_str(label);
        }
        out.push_str(key);
        out
    } else if parts.is_empty() {
        key.to_string()
    } else {
        format!("{}+{key}", parts.join("+"))
    }
}

/// 和弦的显示文本：修饰键顺序与键名都按平台。
///
/// 平台作为参数，测试可以在任意机器上验证三套写法。
pub fn chord_label_for(
    os: DesktopOs,
    primary: PrimaryModifier,
    command: bool,
    shift: bool,
    option: bool,
    control: bool,
    key: &str,
) -> String {
    let compact = desktop::uses_compact_shortcut_labels(os);
    let key_text = match key {
        "\r" | "enter" => {
            if compact {
                "↩".to_string()
            } else {
                "Enter".to_string()
            }
        }
        "escape" => {
            if compact {
                "⎋".to_string()
            } else {
                "Esc".to_string()
            }
        }
        "left" => "←".to_string(),
        "right" => "→".to_string(),
        "up" => "↑".to_string(),
        "down" => "↓".to_string(),
        " " => "Space".to_string(),
        other => other.to_uppercase(),
    };
    // 命令键就是 Alt 时，`option` 再写一次会变成 "Alt+Alt+I"；这类和弦在
    // Linux / Windows 上本来就没有物理含义，去重后更诚实。
    let mut labels: Vec<&str> = Vec::new();
    let candidates: [(&str, bool); 4] = if compact {
        [("⌃", control), ("⌥", option), ("⇧", shift), ("⌘", command)]
    } else {
        [
            (desktop::primary_label(os, primary), command),
            ("Shift", shift),
            ("Alt", option && primary != PrimaryModifier::Alt),
            ("Ctrl", control),
        ]
    };
    for (label, on) in candidates {
        if on && !labels.contains(&label) {
            labels.push(label);
        }
    }
    if compact {
        let mut out = String::new();
        for label in labels {
            out.push_str(label);
        }
        out.push_str(&key_text);
        out
    } else if labels.is_empty() {
        key_text
    } else {
        format!("{}+{key_text}", labels.join("+"))
    }
}

/// 当前平台 + 当前配置下的和弦显示文本。
pub fn chord_label(command: bool, shift: bool, option: bool, control: bool, key: &str) -> String {
    chord_label_for(
        os(),
        primary_modifier(),
        command,
        shift,
        option,
        control,
        key,
    )
}

/// 安装物理键位记录器（macOS）。其它平台是空操作。
#[cfg(target_os = "macos")]
pub fn install_physical_key_tracker() {
    macos_keys::install();
}

/// 非 macOS：没有需要安装的东西。
#[cfg(not(target_os = "macos"))]
pub fn install_physical_key_tracker() {}

/// 当前事件对应的 Colemak 锚点（不是 US QWERTY 标签）。
#[cfg(target_os = "macos")]
pub fn physical_key_for_event(expected_layout_key: &str) -> Option<&'static str> {
    macos_keys::physical_key_for_event(expected_layout_key)
}

/// 非 macOS 没有 AppKit 键码，回落到布局字符。
#[cfg(not(target_os = "macos"))]
pub fn physical_key_for_event(_expected_layout_key: &str) -> Option<&'static str> {
    None
}

/// 原生快捷键边界与菜单提示使用同一配置。
pub fn configure_shortcuts(
    map: &crate::frontend::gpui::model::shortcut_editor::ShortcutMap,
    modal: bool,
    recording: bool,
    qwerty_labels: bool,
) {
    #[cfg(target_os = "macos")]
    {
        macos_keys::configure(map, modal, recording);
        macos_menu::refresh_shortcut_keys(map, qwerty_labels);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (map, modal, recording, qwerty_labels);
}

/// 非 macOS 没有原生菜单，刷新是空操作（自绘菜单条直接读 `GpuiApp` 的状态）。
#[cfg(not(target_os = "macos"))]
pub fn refresh_menu(_state: crate::frontend::gpui::model::menu::MenuState) -> bool {
    false
}

/// 安装窗口菜单栏，返回菜单动作的接收端。
///
/// 只有 macOS 有原生菜单栏；Linux / Windows 的菜单是窗口内自绘的
/// （`chrome/menu_bar.rs`），不需要接收端。
#[cfg(not(target_os = "macos"))]
pub fn install_menu() -> Option<
    futures::channel::mpsc::UnboundedReceiver<
        crate::frontend::gpui::model::shortcuts::ShortcutCommand,
    >,
> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// macOS：系统只画 traffic lights，标题条由前端画（透明标题栏 + full-size content）。
    #[test]
    fn macos_uses_a_transparent_native_title_strip() {
        let options = titlebar_options_for(DesktopOs::MacOs).expect("macOS 必须有 titlebar 选项");
        assert!(
            options.appears_transparent,
            "macOS 要 NSFullSizeContentView + 隐藏系统标题，否则系统会画一条白底标题栏"
        );
        assert!(DesktopOs::MacOs.needs_native_title_strip());
        assert!(!DesktopOs::Linux.needs_native_title_strip());
        assert!(!DesktopOs::Windows.needs_native_title_strip());
        assert!(
            !titlebar_options_for(DesktopOs::Windows)
                .expect("Windows 保留系统标题栏")
                .appears_transparent,
            "Windows 关掉 transparent 才能保留关闭按钮"
        );
    }

    #[test]
    fn primary_modifier_defaults_to_platform_choice() {
        // 进程启动时还没读到配置，命令键就是平台默认。
        // 只断言**默认值**，不写全局：并行测试下改全局会让别的用例看到中间值。
        assert_eq!(
            PrimaryModifier::default_for(DesktopOs::current()),
            if cfg!(target_os = "macos") {
                PrimaryModifier::Command
            } else {
                PrimaryModifier::Alt
            }
        );
        // `auto` 解析成平台默认；显式值原样生效（纯函数，可并行）。
        assert_eq!(PrimaryModifier::parse("auto"), None);
        assert_eq!(
            PrimaryModifier::parse("control"),
            Some(PrimaryModifier::Control)
        );
        assert_eq!(PrimaryModifier::parse("alt"), Some(PrimaryModifier::Alt));
        assert_eq!(PrimaryModifier::parse("hyper"), None);
    }

    #[test]
    fn normalized_keystroke_keeps_platform_command_semantics() {
        let mut keystroke = Keystroke::parse("t").unwrap();
        keystroke.modifiers = Modifiers {
            control: false,
            alt: cfg!(not(target_os = "macos")),
            shift: false,
            platform: cfg!(target_os = "macos"),
            function: false,
        };
        let normalized = normalize_keystroke(&keystroke);
        assert!(normalized.modifiers.platform, "命令键要落到 platform 字段");
        assert!(!normalized.modifiers.alt, "被消费的 Alt 不能留在 alt 里");
    }

    #[test]
    fn configured_primary_key_can_be_written_and_read_back() {
        // 这里唯一会写全局的用例：写完立刻恢复平台默认，配合 test.sh 的
        // `--test-threads=1` 使用（CI 与本地门禁都这样跑）。
        set_primary_key("control");
        assert_eq!(primary_modifier(), PrimaryModifier::Control);
        set_primary_key("auto");
        assert_eq!(
            primary_modifier(),
            PrimaryModifier::default_for(DesktopOs::current())
        );
    }

    #[test]
    fn command_held_follows_the_platform_not_super() {
        let ctrl = Modifiers {
            control: true,
            alt: false,
            shift: false,
            platform: false,
            function: false,
        };
        let super_key = Modifiers {
            control: false,
            alt: false,
            shift: false,
            platform: true,
            function: false,
        };
        if cfg!(target_os = "macos") {
            assert!(!command_held(&ctrl), "macOS 上 Ctrl 不是命令键");
            assert!(command_held(&super_key));
        } else {
            assert!(!command_held(&ctrl), "Linux/Windows 缺省命令键是 Alt");
            assert!(!command_held(&super_key), "Super/Win 不是缺省命令键");
        }
    }

    #[test]
    fn unbound_command_only_reaches_the_terminal_off_macos() {
        assert_eq!(
            unbound_command_reaches_terminal(),
            !cfg!(target_os = "macos")
        );
    }

    #[test]
    fn menu_bar_kind_matches_the_platform() {
        assert_eq!(uses_native_menu_bar(), cfg!(target_os = "macos"));
    }

    #[test]
    fn shortcut_formatting_matches_platform_style() {
        if cfg!(target_os = "macos") {
            assert_eq!(format_shortcut(&["⇧", "⌘"], "T"), "⇧⌘T");
        } else {
            let label = format_shortcut(&[primary_label(), "Shift"], "T");
            assert!(label.ends_with("+Shift+T"), "实际: {label}");
            assert!(label.contains(primary_label()), "实际: {label}");
        }
        assert_eq!(format_shortcut(&[], "T"), "T");
    }

    /// 卡顿现场取样必须在每个平台都拿得到东西：macOS 曾经返回空，
    /// 用户日志里只有一行「pump stalled」，没有任何线程状态可查。
    #[test]
    fn thread_states_are_available_on_supported_platforms() {
        let rows = thread_states();
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            eprintln!("thread_states: {} 行", rows.len());
            for row in rows.iter().take(3) {
                eprintln!("  {row}");
            }
            assert!(!rows.is_empty(), "至少要能列出本进程的线程");
            assert!(
                rows.iter().any(|row| row.starts_with("tid=")),
                "每行必须带线程 id: {rows:?}"
            );
        }
    }

    #[test]
    fn chord_labels_follow_the_platform_notation() {
        let label = chord_label(true, false, false, false, "d");
        if cfg!(target_os = "macos") {
            assert_eq!(label, "⌘D");
        } else {
            assert_eq!(label, format!("{}+D", primary_label()));
        }
        // 键名也跟着平台：macOS 用符号，其它平台用文字。
        let enter = chord_label(false, false, false, false, "enter");
        if cfg!(target_os = "macos") {
            assert_eq!(enter, "↩");
        } else {
            assert_eq!(enter, "Enter");
        }
    }
}
