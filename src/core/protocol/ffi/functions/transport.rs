//! Transport registry and discovery C ABI functions.

use std::ffi::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Duration;

use crate::transport::registry::ConnectionRegistry;

use super::support::{cstr_opt, discovery_timeout, json_error, json_string, MuxtermHandle};

/// Discover Host aliases from the user's SSH configuration.
#[no_mangle]
pub extern "C" fn muxterm_discover_ssh_hosts_json(config_path: *const c_char) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let path = cstr_opt(config_path);
        match crate::discovery::list_ssh_hosts(path.as_deref().map(std::path::Path::new)) {
            Ok(hosts) => json_string(serde_json::json!({
                "ok": true,
                "hosts": hosts,
            })),
            Err(error) => json_error(error),
        }
    }))
    .unwrap_or_else(|_| json_error("SSH host discovery panic"))
}

/// List local or remote directory entries for the start-directory picker.
#[no_mangle]
pub extern "C" fn muxterm_list_dir_json(
    transport_type: *const c_char,
    target: *const c_char,
    config_path: *const c_char,
    path: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let transport = cstr_opt(transport_type)
            .unwrap_or_else(|| "local".into())
            .to_ascii_lowercase();
        let target = cstr_opt(target);
        let config_path = cstr_opt(config_path);
        let path = cstr_opt(path).unwrap_or_else(|| {
            if transport == "ssh" {
                "~".to_string()
            } else {
                ".".to_string()
            }
        });
        let result = match transport.as_str() {
            "local" => {
                let expanded = if path == "~" {
                    std::env::var("HOME").unwrap_or_else(|_| ".".into())
                } else {
                    path
                };
                Ok(crate::discovery::list_local_dir(std::path::Path::new(
                    &expanded,
                )))
            }
            "ssh" => {
                let Some(alias) = target.as_deref().filter(|value| !value.trim().is_empty()) else {
                    return json_error("SSH directory listing requires a host alias");
                };
                crate::discovery::list_remote_dir(
                    alias,
                    &path,
                    config_path.as_deref(),
                    discovery_timeout(timeout_ms),
                )
            }
            _ => return json_error(format!("unsupported directory transport: {transport}")),
        };
        match result {
            Ok(entries) => json_string(serde_json::json!({
                "ok": true,
                "entries": entries,
            })),
            Err(error) => json_error(error),
        }
    }))
    .unwrap_or_else(|_| json_error("directory listing panic"))
}

/// Fetch a tmux-compatible status-bar snapshot for a local or SSH target.
#[no_mangle]
pub extern "C" fn muxterm_status_snapshot_json(
    transport_type: *const c_char,
    target: *const c_char,
    socket: *const c_char,
    session: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let transport = cstr_opt(transport_type)
            .unwrap_or_else(|| "local".into())
            .to_ascii_lowercase();
        let ssh_alias = if transport == "ssh" {
            cstr_opt(target)
        } else {
            None
        };
        let session = match cstr_opt(session) {
            Some(s) if !s.trim().is_empty() => s,
            _ => return json_error("session 为空"),
        };
        let catalog = crate::catalog::Catalog::with_builtins();
        let Some(driver) = catalog.runtime("tmux") else {
            return json_error("tmux runtime 未注册");
        };
        let conn = crate::transport::Connect::new(transport, ssh_alias.as_deref().unwrap_or(""));
        match driver.status_snapshot(conn.as_ref(), &session, cstr_opt(socket).as_deref()) {
            Ok(status) => json_string(serde_json::json!({
                "ok": true,
                "status": status,
            })),
            Err(error) => json_error(error),
        }
    }))
    .unwrap_or_else(|_| json_error("status snapshot panic"))
}

/// List the registered transport providers.
///
/// # Safety
/// `h` is valid and has not been freed.
#[no_mangle]
pub unsafe extern "C" fn muxterm_transport_list_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let list = (*h).catalog.transport_list();
        json_string(serde_json::json!({
            "ok": true,
            "transports": list.iter().map(|t| serde_json::json!({
                "id": t.id,
                "name": t.name,
            })).collect::<Vec<_>>(),
        }))
    }))
    .unwrap_or_else(|_| json_error("transport list panic"))
}

/// List targets exposed by a transport (local singleton or SSH hosts).
///
/// # Safety
/// `h` is valid and has not been freed; `transport` is NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn muxterm_discover_targets_json(
    h: *mut MuxtermHandle,
    transport: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let transport = cstr_opt(transport).unwrap_or_else(|| "local".into());
        match (*h).catalog.discover_targets(&transport) {
            Ok(targets) => json_string(serde_json::json!({
                "ok": true,
                "targets": targets.iter().map(|t| serde_json::json!({
                    "id": t.id,
                    "name": t.name,
                })).collect::<Vec<_>>(),
            })),
            Err(e) => json_error(e),
        }
    }))
    .unwrap_or_else(|_| json_error("discover targets panic"))
}

/// Fan out discovery of attachable sessions on a target.
///
/// # Safety
/// `h` is valid and has not been freed; `transport` and `target` are
/// NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn muxterm_discover_sessions_json(
    h: *mut MuxtermHandle,
    transport: *const c_char,
    target: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let transport = cstr_opt(transport).unwrap_or_else(|| "local".into());
        let target = cstr_opt(target).unwrap_or_default();
        // transport=all fans out across every configured connection target.
        let handle = &mut *h;
        match handle
            .catalog
            .discover_sessions(&mut handle.connections, &transport, &target)
        {
            Ok(rows) => json_string(serde_json::json!({
                "ok": true,
                "workspaces": rows.iter().map(session_candidate_json).collect::<Vec<_>>(),
            })),
            Err(e) => json_error(e),
        }
    }))
    .unwrap_or_else(|_| json_error("discover sessions panic"))
}

/// Discover local or SSH sessions through the Core catalog.
///
/// `transport_type` is `local` or `ssh`; for SSH, `target` is the
/// `~/.ssh/config` alias. The socket/config/timeout parameters remain part of
/// the compatibility ABI; catalog discovery owns the actual connection path.
#[no_mangle]
pub extern "C" fn muxterm_discover_workspaces_json(
    transport_type: *const c_char,
    target: *const c_char,
    socket: *const c_char,
    config_path: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let transport = cstr_opt(transport_type)
            .unwrap_or_else(|| "local".into())
            .to_ascii_lowercase();
        let target = cstr_opt(target).unwrap_or_default();
        let _socket = cstr_opt(socket);
        let _config_path = cstr_opt(config_path);
        let _timeout_ms = timeout_ms;
        let catalog = crate::catalog::Catalog::with_builtins();
        let mut connections = ConnectionRegistry::new();
        match catalog.discover_sessions(&mut connections, &transport, &target) {
            Ok(rows) => json_string(serde_json::json!({
                "ok": true,
                "workspaces": rows.iter().map(session_candidate_json).collect::<Vec<_>>(),
            })),
            Err(error) => json_error(error),
        }
    }))
    .unwrap_or_else(|_| json_error("tmux session discovery panic"))
}

/// List sessions on a specific local or SSH tmux server.
#[no_mangle]
pub extern "C" fn muxterm_discover_tmux_sessions_json(
    transport_type: *const c_char,
    target: *const c_char,
    socket: *const c_char,
    config_path: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let transport = cstr_opt(transport_type)
            .unwrap_or_else(|| "local".into())
            .to_ascii_lowercase();
        let target = cstr_opt(target).unwrap_or_default();
        let socket = cstr_opt(socket);
        let config_path = cstr_opt(config_path);
        let timeout = Duration::from_millis(u64::from(timeout_ms.max(1)));
        let result = match transport.as_str() {
            "local" => Ok(crate::discovery::list_local_tmux_sessions(
                socket.as_deref(),
            )),
            "ssh" => crate::discovery::list_ssh_tmux_sessions(
                &target,
                config_path.as_deref(),
                socket.as_deref(),
                timeout,
            ),
            other => Err(anyhow::anyhow!(
                "unknown tmux discovery transport '{other}'"
            )),
        };
        match result {
            Ok(sessions) => json_string(serde_json::json!({
                "ok": true,
                "sessions": sessions.iter().map(|session| serde_json::json!({
                    "name": session.name,
                    "windows": session.windows,
                    "attached": session.attached,
                    "created": session.created,
                })).collect::<Vec<_>>(),
            })),
            Err(error) => json_error(error),
        }
    }))
    .unwrap_or_else(|_| json_error("tmux session discovery panic"))
}

/// List panes in one SSH tmux session.
#[no_mangle]
pub extern "C" fn muxterm_discover_ssh_tmux_panes_json(
    target: *const c_char,
    socket: *const c_char,
    session: *const c_char,
    config_path: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(target) = cstr_opt(target).filter(|value| !value.trim().is_empty()) else {
            return json_error("SSH pane discovery requires a host alias");
        };
        let Some(session) = cstr_opt(session).filter(|value| !value.trim().is_empty()) else {
            return json_error("SSH pane discovery requires a session");
        };
        let socket = cstr_opt(socket);
        let config_path = cstr_opt(config_path);
        let timeout = discovery_timeout(timeout_ms);
        match crate::discovery::list_ssh_tmux_panes(
            &target,
            config_path.as_deref(),
            socket.as_deref(),
            &session,
            timeout,
        ) {
            Ok(panes) => json_string(serde_json::json!({
                "ok": true,
                "panes": panes.iter().map(|(id, active, cols, rows, title)| serde_json::json!({
                    "id": id,
                    "active": active,
                    "cols": cols,
                    "rows": rows,
                    "title": title,
                })).collect::<Vec<_>>(),
            })),
            Err(error) => json_error(error),
        }
    }))
    .unwrap_or_else(|_| json_error("SSH tmux pane discovery panic"))
}

pub(crate) fn session_candidate_json(
    candidate: &crate::protocol::candidate::ExistingCandidate,
) -> serde_json::Value {
    let target = if candidate.transport_id == "local" {
        "local".to_string()
    } else {
        candidate.target.clone()
    };
    // worktree 行的身份是 checkout 路径：同名 worktree 很常见，不能只写 name。
    let id = match candidate.worktree_path.as_deref() {
        Some(path) => format!(
            "{}/{}/{}/{}@{}",
            candidate.transport_id, target, candidate.runtime_id, candidate.name, path
        ),
        None => format!(
            "{}/{}/{}/{}",
            candidate.transport_id, target, candidate.runtime_id, candidate.name
        ),
    };
    serde_json::json!({
        "id": id,
        "name": candidate.name,
        "runtime": candidate.runtime_id,
        "transport": candidate.transport_id,
        "target": target,
        "in_pool": false,
        "namespace": candidate.namespace,
        "session": candidate.session,
        "socket": candidate.socket,
        "workspace_id": candidate.workspace_id,
        "worktree_path": candidate.worktree_path,
        "branch": candidate.branch,
        "extra": candidate.extra,
    })
}
