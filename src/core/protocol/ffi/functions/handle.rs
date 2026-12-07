//! FFI handle construction and ownership C ABI functions.

use std::ffi::{c_char, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

use crate::activity::ActivityState;
use crate::config::SettingsService;
use crate::logging::{
    active_log_file, build_commit, build_version, init_logging, log_message, resolve_launch_log,
    LoggingConfig,
};
use crate::muxterm::Muxterm;
use crate::projects::{ProjectStore, ProjectsService};
use crate::protocol::task::Task;
use crate::protocol::terminal::emulate::DEFAULT_SCROLLBACK_LINES;
use crate::protocol::WorkspaceId;
use crate::transport::registry::ConnectionRegistry;
use crate::workspace::WorkspacePool;
use crate::workspace::WorkspaceSpec;
use crate::workspace::{TemplateRegistry, WorkspaceTemplate};

/// 启动路径（`muxterm_new_connect`）等到打开完成的上限。
///
/// 这个调用发生在 gpui 建窗口之前：没有上限时，一个卡住的 PTY/子进程
/// 能吃掉整个启动（macOS 表现为 Dock 图标在跳、窗口永远不出现）。
const LEGACY_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

use super::super::callbacks::FfiCallbacks;
use super::support::{cstr_opt, json_string, MuxtermHandle};

fn open_settings_service() -> SettingsService {
    match SettingsService::default_user() {
        Ok(mut service) => {
            if let Err(error) = service.migrate_legacy_quickconnect() {
                tracing::warn!(
                    target = "muxterm::config",
                    "QuickConnect 迁移未完成: {error}"
                );
            }
            if let Err(error) = service.migrate_legacy_linux_preferences() {
                tracing::warn!(
                    target = "muxterm::config",
                    "Linux preferences 迁移未完成: {error}"
                );
            }
            service
        }
        Err(error) => {
            tracing::warn!(
                target = "muxterm::config",
                "配置不可用，使用内存默认值: {error}"
            );
            let path = crate::config::Config::user_config_path()
                .unwrap_or_else(|| std::path::PathBuf::from("config.toml"));
            SettingsService::in_memory_default(path)
        }
    }
}

/// Create an empty Catalog handle.
#[no_mangle]
pub extern "C" fn muxterm_catalog_new() -> *mut MuxtermHandle {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(rt) = new_ffi_runtime() else {
            return ptr::null_mut();
        };
        boxed_handle(
            crate::catalog::Catalog::with_builtins(),
            WorkspacePool::default(),
            rt,
            ConnectionRegistry::new(),
        )
    }))
    .unwrap_or(ptr::null_mut())
}

/// Create a legacy handle and open one workspace.
#[no_mangle]
pub extern "C" fn muxterm_new(
    runtime_type: *const c_char,
    socket: *const c_char,
    session: *const c_char,
) -> *mut MuxtermHandle {
    legacy_new_handle(
        runtime_type,
        socket,
        session,
        ptr::null(),
        ptr::null(),
        None,
    )
}

/// Create and connect a legacy handle in one step.
#[no_mangle]
pub extern "C" fn muxterm_new_connect(
    runtime_type: *const c_char,
    socket: *const c_char,
    session: *const c_char,
    ssh_alias: *const c_char,
    start_directory: *const c_char,
) -> *mut MuxtermHandle {
    legacy_new_handle(
        runtime_type,
        socket,
        session,
        ssh_alias,
        start_directory,
        None,
    )
}

/// Create and connect a legacy handle with an initial client size.
#[no_mangle]
pub extern "C" fn muxterm_new_connect_sized(
    runtime_type: *const c_char,
    socket: *const c_char,
    session: *const c_char,
    ssh_alias: *const c_char,
    start_directory: *const c_char,
    cols: u16,
    rows: u16,
) -> *mut MuxtermHandle {
    legacy_new_handle(
        runtime_type,
        socket,
        session,
        ssh_alias,
        start_directory,
        (cols >= 2 && rows >= 1).then_some((cols, rows)),
    )
}

fn legacy_new_handle(
    runtime_type: *const c_char,
    socket: *const c_char,
    session: *const c_char,
    ssh_alias: *const c_char,
    start_directory: *const c_char,
    client_size: Option<(u16, u16)>,
) -> *mut MuxtermHandle {
    let kind = cstr_opt(runtime_type)
        .unwrap_or_else(|| "local".into())
        .to_ascii_lowercase();
    let sock = cstr_opt(socket);
    let sess = cstr_opt(session);
    let alias = cstr_opt(ssh_alias);
    let start_dir = cstr_opt(start_directory);

    let Some(rt) = new_ffi_runtime() else {
        return ptr::null_mut();
    };
    let catalog = crate::catalog::Catalog::with_builtins();
    let legacy = match legacy_runtime_spec(&kind, sock, sess, alias, start_dir, client_size) {
        Some(spec) => spec,
        None => return ptr::null_mut(),
    };
    let mut connections = ConnectionRegistry::new();
    let runtime = match legacy.runtime {
        LegacyRuntime::Provider(spec) => match Muxterm::new_runtime_parts(
            catalog.runtime_registry().as_ref(),
            catalog.transport_registry().as_ref(),
            &mut connections,
            &spec,
        ) {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::warn!(
                    target = "muxterm::ffi",
                    "legacy provider open failed: {error:#}"
                );
                return ptr::null_mut();
            }
        },
        LegacyRuntime::Daemon(runtime) => runtime,
    };
    let mut pool = WorkspacePool::default();
    let fut = pool.open_with_scrollback(
        legacy.id.clone(),
        legacy.name,
        legacy.scrollback_lines,
        move |_| Ok(runtime),
    );
    // 启动路径在 gpui 主线程上同步等：没有超时就是一个永远不出现的窗口。
    // 超时后返回空 handle，前端弹可读错误而不是「双击没反应」。
    let workspace =
        match rt.block_on(async { tokio::time::timeout(LEGACY_CONNECT_TIMEOUT, fut).await }) {
            Ok(Ok(workspace)) => workspace,
            Ok(Err(error)) => {
                tracing::error!(
                    target = "muxterm::ffi",
                    "legacy workspace connect failed: {error:#}"
                );
                return ptr::null_mut();
            }
            Err(_) => {
                tracing::error!(
                    target = "muxterm::ffi",
                    timeout_ms = LEGACY_CONNECT_TIMEOUT.as_millis() as u64,
                    "legacy workspace connect timed out；启动路径不能无限等 PTY/子进程"
                );
                return ptr::null_mut();
            }
        };
    if let Some((cols, rows)) = legacy.client_size {
        let _ = workspace.execute(Task::ResizeClient { cols, rows });
    }

    boxed_handle(catalog, pool, rt, connections)
}

fn new_ffi_runtime() -> Option<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .ok()
}

fn boxed_handle(
    catalog: crate::catalog::Catalog,
    pool: WorkspacePool,
    rt: tokio::runtime::Runtime,
    connections: ConnectionRegistry,
) -> *mut MuxtermHandle {
    // macOS .app 走 FFI，不经过 CLI application::run；这里也做一次。
    crate::forward::prepare_process();
    let runtime_registry = catalog.runtime_registry();
    let transport_registry = catalog.transport_registry();
    let attention_config = crate::config::Config::load()
        .map(|c| c.attention)
        .unwrap_or_default();
    let settings = open_settings_service();
    let templates = settings
        .document()
        .templates
        .iter()
        .cloned()
        .map(WorkspaceTemplate::try_from)
        .collect::<anyhow::Result<Vec<_>>>()
        .and_then(TemplateRegistry::new);
    let templates = match templates {
        Ok(templates) => templates,
        Err(error) => {
            tracing::warn!(
                target = "muxterm::config",
                "WorkspaceTemplate 加载失败，使用空注册表: {error}"
            );
            TemplateRegistry::default()
        }
    };
    let projects = match ProjectStore::from_settings(&settings) {
        Ok(store) => ProjectsService::new(store),
        Err(error) => {
            tracing::warn!(
                target = "muxterm::config",
                "Project 加载失败，使用内存空集合: {error}"
            );
            ProjectsService::in_memory()
        }
    };
    let update_config = settings.document().config.update.clone();
    let usage_path = crate::projects::AttachHistory::default_path();
    let mut usage = usage_path
        .as_deref()
        .map(crate::projects::AttachHistory::load)
        .unwrap_or_default();
    usage.prune(
        settings.document().config.quick_panel.attach_history_days,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0),
    );
    Box::into_raw(Box::new(MuxtermHandle {
        catalog,
        runtime_registry,
        transport_registry,
        connections,
        templates,
        pool,
        ssh_port_forwards: std::collections::HashMap::new(),
        pending_ssh_port_forwards: std::collections::HashMap::new(),
        ssh_port_forward_errors: std::collections::HashMap::new(),
        ssh_machine_ports: std::collections::HashMap::new(),
        ssh_browser_hosts: std::collections::HashMap::new(),
        pending_ssh_port_scans: std::collections::HashMap::new(),
        ssh_port_scan_errors: std::collections::HashMap::new(),
        workspace_ports: std::collections::HashMap::new(),
        manual_port_forwards: std::collections::HashMap::new(),
        pending_port_scans: std::collections::HashMap::new(),
        port_scan_at: std::collections::HashMap::new(),
        port_scan_errors: std::collections::HashMap::new(),
        projects,
        rt,
        callbacks: FfiCallbacks::default(),
        activity: ActivityState::new(attention_config),
        settings,
        usage,
        usage_path,
        event_data: Vec::new(),
        event_names: Vec::new(),
        tab_names: Vec::new(),
        pane_names: Vec::new(),
        layout_nodes: Vec::new(),
        deferred_batches: std::collections::VecDeque::new(),
        deferred_activity_events: std::collections::VecDeque::new(),
        workspace_ids: Vec::new(),
        pending_open: None,
        pending_image_paste: None,
        updater: crate::update::UpdateService::http(
            update_config.auto_check,
            update_config.manifest_url,
        )
        .apply_env_overrides(),
        version_switcher: crate::update::VersionService::http(),
    }))
}

enum LegacyRuntime {
    Provider(Box<WorkspaceSpec>),
    Daemon(Box<dyn crate::runtime::Runtime>),
}

struct LegacyRuntimeConfig {
    id: WorkspaceId,
    name: String,
    runtime: LegacyRuntime,
    scrollback_lines: usize,
    client_size: Option<(u16, u16)>,
}

/// Legacy runtime specification used by deprecated constructors.
///
/// tmux and shell go through the same provider registry as product opens.
/// The daemon variant remains a direct adapter because it is a host-side
/// compatibility endpoint, not a selectable RuntimeProvider.
fn legacy_runtime_spec(
    kind: &str,
    sock: Option<String>,
    sess: Option<String>,
    alias: Option<String>,
    start_dir: Option<String>,
    client_size: Option<(u16, u16)>,
) -> Option<LegacyRuntimeConfig> {
    let scrollback_lines = configured_scrollback_lines();
    let session = sess.unwrap_or_default();
    let legacy_name = if session.is_empty() {
        "muxterm".to_string()
    } else {
        session.clone()
    };

    let (id, runtime) = match kind {
        "tmux" => {
            let spec = WorkspaceSpec {
                transport: "local".into(),
                alias: None,
                session: session.clone(),
                runtime: "tmux".into(),
                path: start_dir.unwrap_or_default(),
                socket: sock,
                create: false,
                scrollback_lines: scrollback_lines as u32,
                provenance: None,
                template: None,
            };
            (
                WorkspaceId::new("local", alias.as_deref(), &session, "tmux", ""),
                LegacyRuntime::Provider(Box::new(spec)),
            )
        }
        "ssh" | "tmux-ssh" => {
            let (alias_name, socket) = crate::runtime::legacy_ssh_alias_and_tmux_socket(
                sock.as_deref(),
                alias.as_deref(),
            )?;
            let spec = WorkspaceSpec {
                transport: "ssh".into(),
                alias: Some(alias_name),
                session: session.clone(),
                runtime: "tmux".into(),
                path: String::new(),
                socket,
                create: false,
                scrollback_lines: scrollback_lines as u32,
                provenance: None,
                template: None,
            };
            (
                WorkspaceId::new("ssh", alias.as_deref(), &session, "tmux", ""),
                LegacyRuntime::Provider(Box::new(spec)),
            )
        }
        "daemon" => {
            let daemon_name = if session.is_empty() {
                "default".to_string()
            } else {
                session.clone()
            };
            let path = sock
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| crate::protocol::daemon::default_socket_path(&daemon_name));
            (
                WorkspaceId::new("local", alias.as_deref(), &session, "daemon", ""),
                LegacyRuntime::Daemon(crate::runtime::new_daemon_runtime(path, daemon_name)),
            )
        }
        _ => {
            let spec = WorkspaceSpec {
                transport: "local".into(),
                alias: None,
                session: String::new(),
                runtime: "shell".into(),
                path: start_dir.unwrap_or_default(),
                socket: None,
                create: false,
                scrollback_lines: scrollback_lines as u32,
                provenance: None,
                template: None,
            };
            (
                WorkspaceId::new("local", alias.as_deref(), "", "shell", ""),
                LegacyRuntime::Provider(Box::new(spec)),
            )
        }
    };

    Some(LegacyRuntimeConfig {
        id,
        name: legacy_name,
        runtime,
        scrollback_lines,
        client_size,
    })
}

/// Read the configured scrollback limit for compatibility constructors.
pub(crate) fn configured_scrollback_lines() -> usize {
    crate::config::Config::load()
        .map(|config| config.scrollback.lines.max(1) as usize)
        .unwrap_or(DEFAULT_SCROLLBACK_LINES)
}

/// Free a handle and shut down its workspaces.
///
/// # Safety
/// `h` came from a constructor and is freed at most once.
#[no_mangle]
pub unsafe extern "C" fn muxterm_free(h: *mut MuxtermHandle) {
    if h.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let mut handle = Box::from_raw(h);
        handle.pool_mut().shutdown_all();
    }));
}

/// 初始化核心日志（macOS .app 由 Swift 在创建 CoreBridge 前调用）。
///
/// `level` 取 `trace` / `debug` / `info` / `warn` / `error`；`log_file` 为
/// `NULL` 时写 stderr。重复调用（AlreadyInitialized）视为成功，不会 panic。
/// 返回 0=ok，-1=err。
#[no_mangle]
pub extern "C" fn muxterm_init_logging(log_file: *const c_char, level: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        let level = cstr_opt(level).unwrap_or_else(|| "info".into());
        let file = cstr_opt(log_file).map(std::path::PathBuf::from);
        match init_logging(LoggingConfig { level, file }) {
            Ok(()) => {
                // macOS .app 也走这条 FFI；panic 时先杀已登记的 SSH 转发。
                crate::fault::install_hook();
                0
            }
            Err(_) => -1,
        }
    }))
    .unwrap_or(-1)
}

/// 决定应用启动时是否把 debug 日志写入文件。
///
/// `config_path` 为空时读用户配置。CLI `--log-file` 优先，其次 `--debug`，
/// 再次配置 `[debug]`。返回的字符串用 `muxterm_free_string` 释放。
#[no_mangle]
pub extern "C" fn muxterm_resolve_launch_log_json(
    config_path: *const c_char,
    cli_debug: i32,
    cli_log_file: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let explicit = cstr_opt(config_path).map(std::path::PathBuf::from);
        let path = explicit.unwrap_or_else(|| {
            crate::config::Config::user_config_path()
                .unwrap_or_else(|| std::path::PathBuf::from(""))
        });
        let raw = if path.as_os_str().is_empty() {
            None
        } else {
            std::fs::read_to_string(&path).ok()
        };
        let cli_file = cstr_opt(cli_log_file)
            .filter(|value| !value.trim().is_empty())
            .map(std::path::PathBuf::from);
        let resolved = resolve_launch_log(cli_debug != 0, cli_file.as_deref(), raw.as_deref());
        json_string(serde_json::json!({
            "level": resolved.level,
            "debug": resolved.level == "debug",
            "file": resolved.file.map(|path| path.display().to_string()),
        }))
    }))
    .unwrap_or_else(|_| {
        json_string(serde_json::json!({
            "level": "info",
            "debug": false,
            "file": serde_json::Value::Null,
        }))
    })
}

/// 版本、commit 和当前日志文件。返回的字符串用 `muxterm_free_string` 释放。
#[no_mangle]
pub extern "C" fn muxterm_build_info_json() -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        json_string(serde_json::json!({
            "version": build_version(),
            "commit": build_commit(),
            "log_file": active_log_file().map(|path| path.display().to_string()),
        }))
    }))
    .unwrap_or_else(|_| {
        json_string(serde_json::json!({
            "version": "unknown",
            "commit": "unknown",
            "log_file": serde_json::Value::Null,
        }))
    })
}

/// 把一行 UI 诊断写入 tracing（与 `--log-file` 同一文件）。
#[no_mangle]
pub extern "C" fn muxterm_log_message(level: *const c_char, message: *const c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let level = cstr_opt(level).unwrap_or_else(|| "debug".into());
        let message = cstr_opt(message).unwrap_or_default();
        if !message.is_empty() {
            log_message(&level, &message);
        }
    }));
}

/// 释放 discovery API 返回的 JSON 字符串。
///
/// # Safety
/// `value` 必须是本库返回且尚未释放的指针。
#[no_mangle]
pub unsafe extern "C" fn muxterm_free_string(value: *mut c_char) {
    if !value.is_null() {
        drop(CString::from_raw(value));
    }
}
