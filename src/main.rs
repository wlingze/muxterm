// Windows 发布版用 GUI 子系统：双击不分配控制台。CLI/TUI 从终端启动时
// `os::attach_console` 会按需连接父控制台，重定向与管道不受影响。
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    muxterm::os::attach_console();
    if let Err(error) = muxterm::frontend::cli::application::run() {
        // 双击启动没有 stderr；Windows 上这里会退回到 MessageBox。
        muxterm::os::report_fatal_error(&format!("Error: {error:#}"));
        std::process::exit(1);
    }
}
