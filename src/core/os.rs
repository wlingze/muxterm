//! OS 差异的唯一出口：进程终止、用户目录、本地 IPC 能力、默认 shell。
//!
//! 这个模块在三平台都**必须编译**。Unix 专有的东西（UnixSocket / fork /
//! POSIX 信号 / chmod）在这里收口：能跨平台的给实现，不能跨平台的给
//! 能力查询 + 可读错误，避免上层散落 `cfg(unix)` 与悬空符号。

use std::path::PathBuf;

/// 本平台支持 Unix domain socket 吗？
///
/// tmux `-CC` 控制 client、Herdr、shell daemon 都用它；Windows 上这些
/// 后端不可用（本地 shell 走 ConPTY，不经过 socket）。
pub const SUPPORTS_UNIX_SOCKET: bool = cfg!(unix);

/// 终止方式。Windows 没有 POSIX 信号，全部落到 `taskkill /T /F`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminate {
    /// SIGHUP：终端断开。
    Hangup,
    /// SIGTERM：优雅结束。
    Term,
    /// SIGKILL：强制结束。
    Kill,
}

/// 给进程发终止请求。`Ok(())` 包含「进程已经不在」。
#[cfg(unix)]
pub fn terminate_process(pid: i32, how: Terminate) -> std::io::Result<()> {
    let signal = match how {
        Terminate::Hangup => libc::SIGHUP,
        Terminate::Term => libc::SIGTERM,
        Terminate::Kill => libc::SIGKILL,
    };
    // SAFETY: `kill` 只读 pid 与信号编号，失败通过返回值报告。
    if unsafe { libc::kill(pid, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        // 进程已经退出：对调用方来说目标达成。
        return Ok(());
    }
    Err(error)
}

/// Windows：用 `taskkill /PID <pid> /T /F` 结束进程树。
///
/// 没有 PID 级信号语义，三个 `Terminate` 都按强制结束处理：ConPTY 里杀掉
/// 子进程等价于关闭 pane，先 graceful 再 fallback 反而会留下半死的 shell。
#[cfg(windows)]
pub fn terminate_process(pid: i32, _how: Terminate) -> std::io::Result<()> {
    let output = command("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    // 128 = 进程不存在（taskkill 的 "not found"）。
    if output.status.code() == Some(128) {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "taskkill {pid} 失败: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// 家目录：Unix 用 `HOME`，Windows 用 `USERPROFILE`。
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// 配置根目录（不含应用名）。
///
/// Unix：`$XDG_CONFIG_HOME` 或 `~/.config`；
/// Windows：`%APPDATA%`（Roaming）；
/// 都拿不到时返回 `None`，调用方决定退路。
pub fn config_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(home_dir)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|home| home.join(".config")))
    }
}

/// 缓存根目录：自更新下载、临时产物。
///
/// Unix：`$XDG_CACHE_HOME` 或 `~/.cache`；Windows：`%LOCALAPPDATA%`。
pub fn cache_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(home_dir)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|home| home.join(".cache")))
    }
}

/// 图片粘贴的本地落盘目录。
///
/// Unix 固定 `/tmp`：远程目标是同一套 `/tmp` 语义，本地路径也会写回 pane，
/// 用 macOS 的 per-user `TMPDIR` 会让同一个会话里出现两种路径风格。
/// Windows 没有 `/tmp`，用系统临时目录（`%TEMP%`）。
pub fn paste_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::temp_dir()
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/tmp")
    }
}

/// Windows：创建子进程时不要分配控制台窗口的标志。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 创建外部命令的唯一入口。
///
/// Windows 上 GUI 子系统进程没有控制台；直接 `Command::new` 启动 ssh、
/// powershell 等 console 程序会让系统给子进程新分配一个黑色窗口。所有生产
/// 代码都经由这里构造命令，统一加 `CREATE_NO_WINDOW`。Unix 上是原样返回。
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = std::process::Command::new(program);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new(program)
    }
}

/// [`command`] 的 tokio 版本（异步子进程同样不能弹窗）。
pub fn tokio_command(program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut command = tokio::process::Command::new(program);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    {
        tokio::process::Command::new(program)
    }
}

/// 默认 shell：Unix `$SHELL` → `/bin/sh`；Windows `%COMSPEC%` → `cmd.exe`。
pub fn default_shell() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
    }
}

/// 当前有图形会话吗？
///
/// 无子命令启动时用它决定「开窗口」还是「进 TUI」：Windows / macOS 双击
/// 一定有桌面；Linux 看 `WAYLAND_DISPLAY` / `DISPLAY`（SSH 里没有）。
pub fn has_gui_session() -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    {
        true
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|key| {
            std::env::var_os(key)
                .map(|value| !value.is_empty())
                .unwrap_or(false)
        })
    }
}

/// 没有子命令时默认开窗口吗？
///
/// - Windows：默认开窗口。发布版是 GUI 子系统，双击不会分配控制台；
///   Windows 本来也没有 tmux，TUI 只是备用前端（`muxterm tui`）。
///   从终端启动时 `attach_console` 会按需补上标准句柄，这里仍然直接开窗口。
/// - Linux：双击/桌面启动没有终端（`is_terminal()` 为 false）才开窗口，
///   终端里敲 `muxterm` 仍然是 TUI。
/// - macOS：`.app` 自己会传 `gui`，命令行保持 TUI。
pub fn prefers_gui_when_no_subcommand() -> bool {
    #[cfg(windows)]
    {
        true
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        use std::io::IsTerminal;
        !std::io::stdin().is_terminal() && !std::io::stdout().is_terminal()
    }
    #[cfg(target_os = "macos")]
    {
        false
    }
}

/// 连接父进程控制台（Windows GUI 子系统）。
///
/// exe 用 GUI 子系统发布，双击时不会弹黑框；但从 cmd/PowerShell 启动时
/// 也拿不到标准句柄，`--version`、CLI 子命令和 TUI 会没有输出/输入。这里
/// 只在当前进程没有控制台、且 stdout/stderr 没有被重定向时连接父控制台。
/// 管道/文件重定向保持原样，不会把输出抢回控制台。
#[cfg(windows)]
pub fn attach_console() {
    use std::ffi::c_void;
    use std::ptr;

    type Handle = *mut c_void;
    type Bool = i32;
    type Dword = u32;

    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const ATTACH_PARENT_PROCESS: Dword = 0xFFFF_FFFF;
    const STD_INPUT_HANDLE: Dword = -10i32 as Dword;
    const STD_OUTPUT_HANDLE: Dword = -11i32 as Dword;
    const STD_ERROR_HANDLE: Dword = -12i32 as Dword;
    const GENERIC_READ: Dword = 0x8000_0000;
    const GENERIC_WRITE: Dword = 0x4000_0000;
    const FILE_SHARE_READ: Dword = 0x0000_0001;
    const FILE_SHARE_WRITE: Dword = 0x0000_0002;
    const OPEN_EXISTING: Dword = 3;
    const FILE_TYPE_UNKNOWN: Dword = 0;
    const FILE_TYPE_DISK: Dword = 1;
    const FILE_TYPE_PIPE: Dword = 3;

    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process_id: Dword) -> Bool;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: Dword,
            share_mode: Dword,
            security_attributes: *const c_void,
            creation_disposition: Dword,
            flags_and_attributes: Dword,
            template_file: Handle,
        ) -> Handle;
        fn GetConsoleMode(console_handle: Handle, mode: *mut Dword) -> Bool;
        fn GetFileType(file: Handle) -> Dword;
        fn GetStdHandle(std_handle: Dword) -> Handle;
        fn SetStdHandle(std_handle: Dword, handle: Handle) -> Bool;
    }

    fn is_console(handle: Handle) -> bool {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut mode = 0u32;
        // SAFETY: handle 来自 GetStdHandle；函数只读 handle 并写 mode。
        unsafe { GetConsoleMode(handle, &mut mode) != 0 }
    }

    fn is_missing(handle: Handle) -> bool {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return true;
        }
        // SAFETY: handle 来自 GetStdHandle；GetFileType 只读 handle。
        unsafe { GetFileType(handle) == FILE_TYPE_UNKNOWN }
    }

    fn is_redirected(handle: Handle) -> bool {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return false;
        }
        // SAFETY: handle 来自 GetStdHandle；GetFileType 只读 handle。
        matches!(
            unsafe { GetFileType(handle) },
            FILE_TYPE_DISK | FILE_TYPE_PIPE
        )
    }

    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if is_console(stdout) || is_console(stderr) || is_redirected(stdout) || is_redirected(stderr) {
        return;
    }
    // SAFETY: ATTACH_PARENT_PROCESS 不需要额外参数；没有父控制台时失败，
    // 这正是双击启动的预期结果。
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        return;
    }

    let open = |name: &str| -> Handle {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: wide 以 NUL 结尾；句柄只在本进程生命周期内使用。
        unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        }
    };

    let stdin = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if is_missing(stdin) {
        let handle = open("CONIN$");
        if !is_missing(handle) {
            unsafe { SetStdHandle(STD_INPUT_HANDLE, handle) };
        }
    }
    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if is_missing(stdout) {
        let handle = open("CONOUT$");
        if !is_missing(handle) {
            unsafe { SetStdHandle(STD_OUTPUT_HANDLE, handle) };
        }
    }
    let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if is_missing(stderr) {
        let handle = open("CONOUT$");
        if !is_missing(handle) {
            unsafe { SetStdHandle(STD_ERROR_HANDLE, handle) };
        }
    }
}

/// 非 Windows：没有需要连接的控制台。
#[cfg(not(windows))]
pub fn attach_console() {}

/// 启动失败时报告错误。
///
/// GUI 子系统双击启动没有 stderr；只写 eprintln 用户什么都看不到。
/// Windows 上只有 stderr 不可用时才弹 MessageBox，命令行/重定向保持文本输出。
pub fn report_fatal_error(message: &str) {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::io::Write;
        use std::ptr;

        type Handle = *mut c_void;
        type Dword = u32;
        const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
        const STD_ERROR_HANDLE: Dword = -12i32 as Dword;
        const FILE_TYPE_UNKNOWN: Dword = 0;
        const MB_OK: u32 = 0x0000_0000;
        const MB_ICONERROR: u32 = 0x0000_0010;

        #[link(name = "kernel32")]
        extern "system" {
            fn GetFileType(file: Handle) -> Dword;
            fn GetStdHandle(std_handle: Dword) -> Handle;
        }
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(
                window: Handle,
                text: *const u16,
                caption: *const u16,
                box_type: u32,
            ) -> i32;
        }

        let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        let usable = !stderr.is_null()
            && stderr != INVALID_HANDLE_VALUE
            && unsafe { GetFileType(stderr) } != FILE_TYPE_UNKNOWN;
        if usable {
            let _ = writeln!(std::io::stderr(), "{message}");
            return;
        }

        let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        let caption: Vec<u16> = "Muxterm".encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: 两个字符串都以 NUL 结尾，窗口句柄用 null（无父窗口）。
        unsafe {
            MessageBoxW(
                ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(not(windows))]
    {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "{message}");
    }
}

/// 断开控制台（Windows）。从 cmd/PowerShell 启动后转去开窗口时收掉连接，
/// 否则窗口旁边一直挂着控制台。双击启动本来就没有控制台，这里是空操作。
pub fn detach_console() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn FreeConsole() -> i32;
        }
        // SAFETY: FreeConsole 不需要参数，失败（没有控制台）也不影响后续。
        unsafe {
            FreeConsole();
        }
    }
    #[cfg(not(windows))]
    {
        // Unix 上双击启动本来就不会分配终端。
    }
}

/// 本地 IPC 不可用时给用户看的话（错误信息里带上平台原因）。
pub fn unix_socket_unsupported(what: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "{what} 需要 Unix domain socket，当前平台（{}）不支持：\
         请改用本机 shell 或 SSH transport",
        std::env::consts::OS
    )
}

/// 本机监听端口快照：listener 列表 + 进程父链。
///
/// 端口到 pane 的归属由 `crate::ports` 的纯函数完成；这里只负责按平台
/// 选命令、跑命令、把输出交给解析函数。
pub struct LocalPortSnapshot {
    pub listeners: Vec<crate::ports::ListenerSocket>,
    pub parents: std::collections::HashMap<u32, u32>,
}

/// 采集本机 TCP 监听端口与进程父链。
///
/// 失败不是致命错误：调用方把错误展示成「端口扫描不可用」，pane 照常工作。
/// 扫描本身可能耗时几十毫秒，**只能在后台线程调用**。
pub fn local_port_snapshot() -> std::io::Result<LocalPortSnapshot> {
    #[cfg(unix)]
    {
        let listeners = unix_listeners()?;
        let parents = parse_ps_tree(&run_quiet("ps", &["-eo", "pid=,ppid="])?);
        Ok(LocalPortSnapshot { listeners, parents })
    }
    #[cfg(windows)]
    {
        windows_port_snapshot()
    }
}

/// 跑一个只读命令，返回 stdout。命令不存在或非零退出都算错误。
#[cfg(unix)]
fn run_quiet(program: &str, args: &[&str]) -> std::io::Result<String> {
    let output = command(program).args(args).output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "{program} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Unix：优先 `lsof`（macOS 自带），Linux 上没有 lsof 时退回 iproute2 的 `ss`。
#[cfg(unix)]
fn unix_listeners() -> std::io::Result<Vec<crate::ports::ListenerSocket>> {
    if let Ok(output) = run_quiet("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"]) {
        let listeners = crate::ports::parse_lsof_listeners(&output);
        // 空结果也可能真的没有监听端口；但一条 p 记录都没有说明 lsof
        // 在这个内核上不可用（容器里常见），退回 ss。
        if !listeners.is_empty() || output.contains("\np") {
            return Ok(listeners);
        }
    }
    let output = run_quiet("ss", &["-ltnpH"])?;
    Ok(crate::ports::parse_ss_listeners(&output))
}

/// `ps -eo pid=,ppid=` → 父链。
#[cfg(unix)]
fn parse_ps_tree(output: &str) -> std::collections::HashMap<u32, u32> {
    crate::ports::parse_ps_parents(output)
}

/// Windows：`netstat -ano` 给 pid + 端口，`tasklist` 给进程名，
/// PowerShell 给父链（`Get-CimInstance`；wmic 在新系统上已被移除）。
#[cfg(windows)]
fn windows_port_snapshot() -> std::io::Result<LocalPortSnapshot> {
    let netstat = run_quiet_windows("netstat", &["-ano"])?;
    let tasklist = run_quiet_windows("tasklist", &["/FO", "CSV", "/NH"]).unwrap_or_default();
    let names = crate::ports::parse_tasklist_names(&tasklist);
    let listeners = crate::ports::parse_netstat_listeners(&netstat, &names);
    let parents = run_quiet_windows(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId)\" }",
        ],
    )
    .map(|output| crate::ports::parse_ps_parents(&output))
    .unwrap_or_default();
    Ok(LocalPortSnapshot { listeners, parents })
}

#[cfg(windows)]
fn run_quiet_windows(program: &str, args: &[&str]) -> std::io::Result<String> {
    let output = command(program).args(args).output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "{program} exited with {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_matches_the_target_family() {
        assert_eq!(SUPPORTS_UNIX_SOCKET, cfg!(unix));
    }

    #[test]
    fn home_and_config_dirs_are_available_on_every_platform() {
        // CI 三个平台都有 HOME/USERPROFILE/APPDATA，缺了就是环境异常。
        assert!(home_dir().is_some(), "家目录必须可解析");
        assert!(config_home().is_some(), "配置目录必须可解析");
        assert!(cache_home().is_some(), "缓存目录必须可解析");
    }

    #[test]
    fn paste_dir_is_absolute() {
        let dir = paste_dir();
        assert!(dir.is_absolute(), "粘贴目录必须是绝对路径: {dir:?}");
    }

    #[test]
    fn default_shell_is_non_empty() {
        assert!(!default_shell().trim().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn terminating_a_missing_process_does_not_panic() {
        // 一个几乎不可能存在的 pid：内核回 ESRCH，本函数映射成 Ok；
        // 其它 errno 允许原样返回 Err，但绝不能 panic。
        let _ = terminate_process(i32::MAX / 2, Terminate::Term);
    }

    #[test]
    fn unix_socket_error_mentions_the_platform() {
        let message = unix_socket_unsupported("tmux -CC").to_string();
        assert!(message.contains("tmux -CC"));
        assert!(message.contains(std::env::consts::OS));
    }
}
