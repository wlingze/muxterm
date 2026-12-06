#![allow(unreachable_code)]
#![allow(dead_code)]
// Muxterm application entry point, called by the thin binary.
//
// Subcommand model:
//   `muxterm <cli-command> [...]` → CLI command mode (new-session / split-pane / list-tabs ...)
//   `muxterm gui [...]`           → GUI frontend (Linux=GTK4, macOS=Swift .app)
//   `muxterm tui [...]`           → TUI frontend (crossterm)
//   `muxterm tmux ...`            → tmux structured CLI (session/tab/pane)
// Backward-compatible flags: `muxterm --tui` / `muxterm --gtk` remain available.
//
// Every CLI command is a clap subcommand; `muxterm --help` lists the full set,
// and each subcommand prints its own usage via `muxterm <cmd> --help`.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// Muxterm 顶层参数（全局 flag + 子命令）。
#[derive(Parser, Debug)]
#[command(
    name = "muxterm",
    version,
    about = "Native UI terminal for tmux control mode"
)]
struct Cli {
    #[arg(short, long)]
    verbose: bool,

    /// 开启 debug 日志（tmux 协议/状态/任务全部落盘）
    #[arg(long)]
    debug: bool,

    /// 把日志写入文件而不是 stderr（macOS .app 推荐使用）
    #[arg(long = "log-file", value_name = "PATH")]
    log_file: Option<PathBuf>,

    /// tmux socket name (`-L`)
    #[arg(short = 'L', long = "socket", value_name = "SOCKET")]
    socket: Option<String>,

    /// session name (`-s`)
    #[arg(short = 's', long = "session", value_name = "NAME")]
    session: Option<String>,

    /// Use the TUI frontend (backward-compatible flag)
    #[arg(long = "tui", default_value_t = false)]
    tui: bool,

    /// Use the GTK4 frontend (backward-compatible flag)
    #[arg(long = "gtk", default_value_t = false)]
    gtk: bool,

    #[command(subcommand)]
    cmd: Option<CliSubcommand>,
}

/// All subcommands.
///
/// CLI commands pass their raw arguments through to
/// `frontend::cli::routing::run_cli` via `trailing_var_arg` +
/// `allow_hyphen_values` (reusing the existing hand-written parser), so short
/// flags such as `split-pane -h` (horizontal) are not swallowed by clap.
/// `disable_help_flag` keeps `-h` from conflicting with help.
#[derive(Subcommand, Debug)]
enum CliSubcommand {
    /// Create a new workspace
    #[command(alias = "new", alias = "new-session", disable_help_flag = true)]
    NewWorkspace {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Close a workspace
    #[command(alias = "kill-session", disable_help_flag = true)]
    CloseWorkspace {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List workspaces
    #[command(alias = "ls", alias = "list-sessions", disable_help_flag = true)]
    ListWorkspaces {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Attach to a workspace
    #[command(alias = "attach", alias = "attach-session", disable_help_flag = true)]
    AttachWorkspace {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Detach from the current workspace
    #[command(disable_help_flag = true)]
    Detach {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Rename a workspace
    #[command(alias = "rename-session", disable_help_flag = true)]
    RenameWorkspace {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Create a new tab
    #[command(alias = "neww", alias = "new-window", disable_help_flag = true)]
    NewTab {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Kill a tab
    #[command(alias = "killw", alias = "kill-window", disable_help_flag = true)]
    KillTab {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List tabs
    #[command(
        alias = "lst",
        alias = "list-windows",
        alias = "lsw",
        disable_help_flag = true
    )]
    ListTabs {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Select a tab
    #[command(alias = "selectw", alias = "select-window", disable_help_flag = true)]
    SelectTab {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Rename a tab
    #[command(alias = "renamew", alias = "rename-window", disable_help_flag = true)]
    RenameTab {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Split a pane (`-h` horizontal / `-v` vertical)
    #[command(alias = "splitp", disable_help_flag = true)]
    SplitPane {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Kill a pane
    #[command(alias = "killp", disable_help_flag = true)]
    KillPane {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List panes
    #[command(alias = "lsp", disable_help_flag = true)]
    ListPanes {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Select a pane
    #[command(alias = "selectp", disable_help_flag = true)]
    SelectPane {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Resize a pane
    #[command(alias = "resizep", disable_help_flag = true)]
    ResizePane {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Resize the tmux control client (`-x COLS -y ROWS`)
    #[command(alias = "resizec", disable_help_flag = true)]
    ResizeClient {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Send keystrokes
    #[command(alias = "send", disable_help_flag = true)]
    SendKeys {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Write raw bytes
    #[command(disable_help_flag = true)]
    WriteRaw {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Capture the pane screen
    #[command(alias = "capturep", disable_help_flag = true)]
    CapturePane {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List the pane layout
    #[command(disable_help_flag = true)]
    ListLayout {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Display a message
    #[command(disable_help_flag = true)]
    DisplayMessage {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// tmux structured CLI (session/tab/pane)
    #[command(disable_help_flag = true)]
    Tmux {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Inspect and edit the core configuration document
    #[command(alias = "settings", disable_help_flag = true)]
    Config {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch the TUI frontend
    Tui {
        /// tmux socket name (`-L`)
        #[arg(short = 'L', long = "socket", value_name = "SOCKET")]
        socket: Option<String>,
        /// session name (`-s`)
        #[arg(short = 's', long = "session", value_name = "NAME")]
        session: Option<String>,
    },
    /// Launch the GPUI cross-platform frontend
    Gpui {
        /// tmux socket name (`-L`)
        #[arg(short = 'L', long = "socket", value_name = "SOCKET")]
        socket: Option<String>,
        /// session name (`-s`)
        #[arg(short = 's', long = "session", value_name = "NAME")]
        session: Option<String>,
        /// 开启 debug 日志（tmux / Herdr 协议、状态、任务全部落盘）
        #[arg(long)]
        debug: bool,
        /// 把日志写入文件而不是 stderr
        #[arg(long = "log-file", value_name = "PATH")]
        log_file: Option<PathBuf>,
    },
    /// Launch the GUI frontend
    Gui {
        /// tmux socket name (`-L`)
        #[arg(short = 'L', long = "socket", value_name = "SOCKET")]
        socket: Option<String>,
        /// session name (`-s`)
        #[arg(short = 's', long = "session", value_name = "NAME")]
        session: Option<String>,
        /// 开启 debug 日志（tmux 协议/状态/任务全部落盘）
        #[arg(long)]
        debug: bool,
        /// 把日志写入文件而不是 stderr
        #[arg(long = "log-file", value_name = "PATH")]
        log_file: Option<PathBuf>,
    },
}

pub fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // 级别解析：--verbose/--debug 升到 debug；CLI 未给时由环境变量兜底。
    // `gui` 子命令也接受 --debug/--log-file，优先取子命令上的值。
    let (cli_level, cli_log_file) = match &cli.cmd {
        Some(CliSubcommand::Gui {
            debug, log_file, ..
        })
        | Some(CliSubcommand::Gpui {
            debug, log_file, ..
        }) => (
            if *debug {
                Some("debug".to_string())
            } else {
                None
            },
            log_file.clone(),
        ),
        _ => (
            if cli.verbose || cli.debug {
                Some("debug".to_string())
            } else {
                None
            },
            cli.log_file.clone(),
        ),
    };
    let cfg = crate::logging::resolve_config(cli_level, cli_log_file);
    let is_macos_gui_launcher =
        cfg!(target_os = "macos") && matches!(&cli.cmd, Some(CliSubcommand::Gui { .. }));
    if !is_macos_gui_launcher {
        crate::logging::init_logging(cfg)?;
        // W19d：日志就绪后装 panic hook，未接住的 panic 也进 --log-file。
        crate::fault::install_hook();
    }
    // macOS 的 `muxterm gui` 只是启动器：Swift app 进程会自己 init 同一个
    // log-file；CLI 再 init 会两个进程同时写文件造成日志双写。
    log_socket(&cli);
    // 启动时清理上次崩溃留下的 SSH 转发孤儿，并安装 SIGTERM/SIGINT 清理。
    crate::forward::prepare_process();

    // 子命令分派
    if let Some(cmd) = &cli.cmd {
        let dispatch = |name: &str, args: &Vec<String>| {
            dispatch_cli(name, args, cli.socket.as_deref(), cli.session.as_deref())
        };
        return match cmd {
            // CLI 命令模式：把 canonical 命令名 + 原始参数交给既有 run_cli。
            CliSubcommand::NewWorkspace { args } => dispatch("new-workspace", args),
            CliSubcommand::CloseWorkspace { args } => dispatch("close-workspace", args),
            CliSubcommand::ListWorkspaces { args } => dispatch("list-workspaces", args),
            CliSubcommand::AttachWorkspace { args } => dispatch("attach-workspace", args),
            CliSubcommand::Detach { args } => dispatch("detach", args),
            CliSubcommand::RenameWorkspace { args } => dispatch("rename-workspace", args),
            CliSubcommand::NewTab { args } => dispatch("new-tab", args),
            CliSubcommand::KillTab { args } => dispatch("kill-tab", args),
            CliSubcommand::ListTabs { args } => dispatch("list-tabs", args),
            CliSubcommand::SelectTab { args } => dispatch("select-tab", args),
            CliSubcommand::RenameTab { args } => dispatch("rename-tab", args),
            CliSubcommand::SplitPane { args } => dispatch("split-pane", args),
            CliSubcommand::KillPane { args } => dispatch("kill-pane", args),
            CliSubcommand::ListPanes { args } => dispatch("list-panes", args),
            CliSubcommand::SelectPane { args } => dispatch("select-pane", args),
            CliSubcommand::ResizePane { args } => dispatch("resize-pane", args),
            CliSubcommand::ResizeClient { args } => dispatch("resize-client", args),
            CliSubcommand::SendKeys { args } => dispatch("send-keys", args),
            CliSubcommand::WriteRaw { args } => dispatch("write-raw", args),
            CliSubcommand::CapturePane { args } => dispatch("capture-pane", args),
            CliSubcommand::ListLayout { args } => dispatch("list-layout", args),
            CliSubcommand::DisplayMessage { args } => dispatch("display-message", args),
            CliSubcommand::Tmux { args } => dispatch("tmux", args),
            CliSubcommand::Config { args } => dispatch("config", args),
            CliSubcommand::Tui { socket, session } => {
                run_tui_inner(socket.clone(), session.clone())
            }
            CliSubcommand::Gpui {
                socket, session, ..
            } => run_gpui_inner(socket.clone(), session.clone()),
            CliSubcommand::Gui {
                socket,
                session,
                debug,
                log_file,
            } => run_gui_inner(socket.clone(), session.clone(), *debug, log_file.clone()),
        };
    }

    // 无子命令时的默认前端，见 `core::os::prefers_gui_when_no_subcommand`：
    // Windows 一律开窗口（TUI 用 `muxterm tui`）；Linux 只在没有终端时开窗口；
    // macOS 命令行保持 TUI（`.app` 自己传 `gui`）。
    // TUI 没编进这个二进制时（发布的 gpui 包就是这样）没有子命令也只能开窗口，
    // 否则 `muxterm` 会打印「没有可用的前端」。
    if !cli.tui
        && !cli.gtk
        && crate::os::has_gui_session()
        && (crate::os::prefers_gui_when_no_subcommand() || !cfg!(feature = "tui"))
    {
        #[cfg(feature = "gpui")]
        {
            return run_gpui_inner(cli.socket, cli.session);
        }
    }

    // 无子命令：向后兼容 `--tui` / `--gtk` flag。
    let want_tui = cli.tui || (!cli.gtk && cfg!(not(feature = "gtk")) && cfg!(feature = "tui"));
    let want_gtk = !want_tui && cfg!(feature = "gtk");

    if want_tui {
        return run_tui_inner(cli.socket, cli.session);
    }
    if want_gtk {
        return run_gui_inner(cli.socket, cli.session, cli.debug, cli.log_file);
    }
    anyhow::bail!("没有可用的前端（启用 `gtk` 或 `tui` feature）")
}

/// 组装 canonical 命令名 + 原始参数，交给既有 CLI 路由。
fn dispatch_cli(
    name: &str,
    args: &[String],
    socket: Option<&str>,
    session: Option<&str>,
) -> anyhow::Result<()> {
    let mut full = vec![name.to_string()];
    if let Some(socket) = socket {
        full.extend(["-L".to_string(), socket.to_string()]);
    }
    if let Some(session) = session {
        full.extend(["-s".to_string(), session.to_string()]);
    }
    full.extend_from_slice(args);
    crate::frontend::cli::routing::run_cli(&full)
}

fn log_socket(cli: &Cli) {
    if let Some(ref sock) = cli.socket {
        tracing::info!(target = "muxterm", socket = %sock, "使用独立 tmux socket (-L)");
    }
}

#[allow(unused_variables)]
#[allow(clippy::needless_return)]
fn run_gui_inner(
    socket: Option<String>,
    session: Option<String>,
    debug: bool,
    log_file: Option<PathBuf>,
) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        return crate::frontend::macos::launch_app_bundle(
            socket.as_deref(),
            session.as_deref(),
            debug,
            log_file.as_deref().and_then(|p| p.to_str()),
        );
    }
    #[cfg(feature = "gtk")]
    {
        tracing::info!(target = "muxterm", "muxterm 启动（GTK4 UI）");
        crate::frontend::linux::app::run(socket)
    }
    #[cfg(all(not(target_os = "macos"), not(feature = "gtk")))]
    {
        anyhow::bail!("GUI 前端未编译（需要 --features gtk）")
    }
}

#[allow(unused_variables)]
fn run_tui_inner(socket: Option<String>, session: Option<String>) -> anyhow::Result<()> {
    #[cfg(feature = "tui")]
    {
        tracing::info!(target = "muxterm", "muxterm 启动（TUI）");
        if let Some(ref name) = session {
            if socket.is_none() {
                crate::frontend::cli::routing::ensure_local_daemon(name)?;
            }
        }
        crate::frontend::tui::app::run(crate::frontend::tui::app::TuiOpts { socket, session })
    }
    #[cfg(not(feature = "tui"))]
    {
        anyhow::bail!("TUI 前端未编译（需要 --features tui）")
    }
}

fn run_gpui_inner(socket: Option<String>, session: Option<String>) -> anyhow::Result<()> {
    #[cfg(feature = "gpui")]
    {
        // 从终端启动时 `main` 可能连上了父控制台；开窗前断开，别让窗口旁边
        // 一直挂着控制台。双击启动没有控制台，这里是空操作。
        crate::os::detach_console();
        tracing::info!(target = "muxterm", "muxterm 启动（GPUI）");
        if let Some(ref name) = session {
            if socket.is_none() {
                crate::frontend::cli::routing::ensure_local_daemon(name)?;
            }
        }
        crate::frontend::gpui::run(socket, session)
    }
    #[cfg(not(feature = "gpui"))]
    {
        let _ = (socket, session);
        anyhow::bail!("GPUI 前端未编译（需要 --features gpui）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_short_l_socket() {
        let cli = Cli::try_parse_from(["muxterm", "-L", "muxterm-dev"]).unwrap();
        assert_eq!(cli.socket.as_deref(), Some("muxterm-dev"));
        assert!(!cli.verbose);
        assert!(!cli.tui);
        assert!(!cli.gtk);
    }

    /// bundle 的启动脚本会给 `gpui` 传 `--debug --log-file`：
    /// LaunchServices 丢弃 stderr，不落盘就等于没有日志。
    #[test]
    fn gpui_accepts_the_bundle_log_flags() {
        let cli = Cli::try_parse_from([
            "muxterm",
            "gpui",
            "--debug",
            "--log-file",
            "/tmp/muxterm-test.log",
        ])
        .unwrap();
        match cli.cmd {
            Some(CliSubcommand::Gpui {
                debug, log_file, ..
            }) => {
                assert!(debug);
                assert_eq!(
                    log_file.as_deref(),
                    Some(std::path::Path::new("/tmp/muxterm-test.log"))
                );
            }
            _ => panic!("gpui 子命令必须接受 --debug/--log-file"),
        }
    }

    #[test]
    fn cli_parses_long_socket() {
        let cli = Cli::try_parse_from(["muxterm", "--socket", "iso"]).unwrap();
        assert_eq!(cli.socket.as_deref(), Some("iso"));
    }

    #[test]
    fn cli_parses_socket_with_verbose() {
        let cli = Cli::try_parse_from(["muxterm", "-v", "-L", "dev"]).unwrap();
        assert!(cli.verbose);
        assert_eq!(cli.socket.as_deref(), Some("dev"));
    }

    #[test]
    fn cli_socket_defaults_to_none() {
        let cli = Cli::try_parse_from(["muxterm"]).unwrap();
        assert!(cli.socket.is_none());
        assert!(!cli.verbose);
        assert!(!cli.tui);
        assert!(!cli.gtk);
    }

    #[test]
    fn cli_parses_tui_flag() {
        let cli = Cli::try_parse_from(["muxterm", "--tui"]).unwrap();
        assert!(cli.tui);
        assert!(!cli.gtk);
    }

    #[test]
    fn cli_parses_session_short_s() {
        let cli = Cli::try_parse_from(["muxterm", "--tui", "-s", "mywork"]).unwrap();
        assert!(cli.tui);
        assert_eq!(cli.session.as_deref(), Some("mywork"));
        assert!(cli.socket.is_none());
    }

    #[test]
    fn cli_parses_tui_with_socket_and_session() {
        let cli = Cli::try_parse_from(["muxterm", "--tui", "-L", "test1", "-s", "demo"]).unwrap();
        assert!(cli.tui);
        assert_eq!(cli.socket.as_deref(), Some("test1"));
        assert_eq!(cli.session.as_deref(), Some("demo"));
    }

    #[test]
    fn cli_parses_gtk_flag() {
        let cli = Cli::try_parse_from(["muxterm", "--gtk"]).unwrap();
        assert!(cli.gtk);
        assert!(!cli.tui);
    }

    #[test]
    fn subcommand_new_workspace_captures_args() {
        let cli =
            Cli::try_parse_from(["muxterm", "new-session", "-n", "dev", "-s", "sock"]).unwrap();
        match cli.cmd {
            Some(CliSubcommand::NewWorkspace { args }) => {
                assert_eq!(
                    args,
                    vec![
                        "-n".to_string(),
                        "dev".to_string(),
                        "-s".to_string(),
                        "sock".to_string()
                    ]
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn subcommand_split_pane_hyphen_passthrough() {
        // `-h` 是水平分屏，不能被 clap 当成帮助 flag 吞掉
        let cli = Cli::try_parse_from(["muxterm", "split-pane", "-h", "-t", "@1"]).unwrap();
        match cli.cmd {
            Some(CliSubcommand::SplitPane { args }) => {
                assert_eq!(
                    args,
                    vec!["-h".to_string(), "-t".to_string(), "@1".to_string()]
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn subcommand_tui_parses_socket_and_session() {
        let cli = Cli::try_parse_from(["muxterm", "tui", "-L", "test1", "-s", "demo"]).unwrap();
        match cli.cmd {
            Some(CliSubcommand::Tui { socket, session }) => {
                assert_eq!(socket.as_deref(), Some("test1"));
                assert_eq!(session.as_deref(), Some("demo"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn subcommand_gui_parses_socket() {
        let cli = Cli::try_parse_from(["muxterm", "gui", "-L", "sock"]).unwrap();
        match cli.cmd {
            Some(CliSubcommand::Gui { socket, .. }) => {
                assert_eq!(socket.as_deref(), Some("sock"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn subcommand_gui_parses_debug_and_log_file() {
        let cli =
            Cli::try_parse_from(["muxterm", "gui", "--debug", "--log-file", "a.log"]).unwrap();
        match cli.cmd {
            Some(CliSubcommand::Gui {
                debug, log_file, ..
            }) => {
                assert!(debug);
                assert_eq!(log_file.as_deref(), Some(std::path::Path::new("a.log")));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn subcommand_alias_new_maps_to_new_workspace() {
        let cli = Cli::try_parse_from(["muxterm", "new", "-n", "test"]).unwrap();
        assert!(matches!(cli.cmd, Some(CliSubcommand::NewWorkspace { .. })));
    }

    #[test]
    fn subcommand_alias_ls_maps_to_list_workspaces() {
        let cli = Cli::try_parse_from(["muxterm", "ls"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Some(CliSubcommand::ListWorkspaces { .. })
        ));
    }

    #[test]
    fn subcommand_config_captures_nested_arguments() {
        let cli = Cli::try_parse_from([
            "muxterm",
            "config",
            "set",
            "font.size",
            "15",
            "--format",
            "json",
        ])
        .unwrap();
        match cli.cmd {
            Some(CliSubcommand::Config { args }) => {
                assert_eq!(args, vec!["set", "font.size", "15", "--format", "json"])
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
