//! 本机 web 服务端口：进程树归属的 workspace 端口列表。

use std::ffi::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};

use super::support::{cstr_opt, json_error, json_string, parse_workspace_id, MuxtermHandle};

/// 返回 workspace 当前的 TCP 监听端口（归属到 pane/tab）。
///
/// 每次调用会触发一次后台刷新（2s 节流），并返回已缓存的快照：
/// `pending` 表示新一轮扫描还在跑，`error` 是扫描失败原因。
/// 前端按 `ports` 做新增/消失 diff，弹 toast + 更新状态点徽标。
///
/// # Safety
/// `handle`, when non-null, must point to a live Muxterm handle. `workspace_id`,
/// when non-null, must point to a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn muxterm_workspace_ports_json(
    handle: *mut MuxtermHandle,
    workspace_id: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return json_error("handle is null");
        }
        let Some(workspace_id) = cstr_opt(workspace_id) else {
            return json_error("workspace id is empty");
        };
        let workspace_id = parse_workspace_id(&workspace_id);
        if (*handle).pool().get(&workspace_id).is_none() {
            return json_error("workspace does not exist");
        }
        (*handle).refresh_workspace_ports(&workspace_id);
        let listing = (*handle).workspace_port_snapshot(&workspace_id);
        let tab_names: Vec<(u32, String)> = (*handle)
            .pool()
            .get(&workspace_id)
            .map(|workspace| {
                workspace
                    .state()
                    .tabs()
                    .into_iter()
                    .map(|tab| (tab.id.0, tab.name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let ports: Vec<serde_json::Value> = listing
            .ports
            .iter()
            .map(|port| {
                let tab_name = tab_names
                    .iter()
                    .find(|(id, _)| *id == port.tab.0)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_default();
                serde_json::json!({
                    "port": port.port,
                    "pid": port.pid,
                    "process": port.process,
                    "tab_id": port.tab.0,
                    "tab_name": tab_name,
                    "pane_id": port.pane.0,
                    "url": port.url(),
                })
            })
            .collect();
        json_string(serde_json::json!({
            "ok": true,
            "ports": ports,
            "pending": listing.pending,
            "error": listing.error,
        }))
    }))
    .unwrap_or_else(|_| json_error("workspace ports panic"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ffi::{muxterm_free_string, muxterm_new};
    use crate::protocol::{PaneId, TabId};
    use crate::runtime::MockRuntime;
    use crate::workspace::Workspace;
    use std::ffi::{CStr, CString};

    /// 用 MockRuntime 注入 pane 根进程：本测试进程自己作为根，
    /// 归属结果取决于本机当前监听端口，因此只断言结构与收集到的端口集合。
    fn handle_with_roots(roots: Vec<(PaneId, TabId, u32)>) -> *mut MuxtermHandle {
        let mut handle = crate::protocol::ffi::muxterm_catalog_new();
        assert!(!handle.is_null());
        let id = crate::protocol::WorkspaceId::new("local", None::<&str>, "ports", "mock", "/tmp");
        let mut runtime = MockRuntime::new();
        runtime.pane_process_roots = roots;
        unsafe {
            (*handle).pool.insert_connected(Workspace::new(
                id.clone(),
                "ports".into(),
                Box::new(runtime),
            ));
        }
        handle
    }

    fn free_handle(handle: *mut MuxtermHandle) {
        unsafe {
            crate::protocol::ffi::muxterm_free(handle);
        }
    }

    fn ports_json(handle: *mut MuxtermHandle, id: &str) -> serde_json::Value {
        let id = CString::new(id).unwrap();
        unsafe {
            let result = muxterm_workspace_ports_json(handle, id.as_ptr());
            assert!(!result.is_null());
            let value = serde_json::from_slice(CStr::from_ptr(result).to_bytes()).unwrap();
            muxterm_free_string(result);
            value
        }
    }

    /// pid 用测试进程自己：`ps` 能查到父链，`lsof` 有没有监听端口不确定，
    /// 所以只断言 JSON 结构与扫描收敛。
    #[test]
    fn workspace_ports_returns_a_settled_snapshot() {
        let id = "local//ports/mock//tmp";
        let handle = handle_with_roots(vec![(PaneId(3), TabId(1), std::process::id())]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let value = ports_json(handle, id);
            assert_eq!(value["ok"], true);
            assert!(value["ports"].is_array());
            if value["pending"] == false {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "port scan did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        free_handle(handle);
    }

    /// 端到端：真实子进程起 web 服务 → FFI 的 JSON 里能按 tab/pane 归属。
    /// 缺 `python3` / `lsof` 的环境直接跳过（CI 容器里常见）。
    #[test]
    #[cfg(unix)]
    fn workspace_ports_list_real_services_with_tab_names() {
        use std::process::{Command, Stdio};

        let python = Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !matches!(python, Ok(status) if status.success()) {
            return;
        }
        if crate::os::local_port_snapshot().is_err() {
            return;
        }
        let port = 45_500 + (std::process::id() % 1_000) as u16;
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "exec python3 -m http.server {port} --bind 127.0.0.1"
            ))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn http.server");
        let id = "local//ports/mock//tmp";
        let handle = handle_with_roots(vec![(PaneId(3), TabId(1), child.id())]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut matched = None;
        while std::time::Instant::now() < deadline && matched.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let value = ports_json(handle, id);
            assert_eq!(value["ok"], true);
            matched = value["ports"]
                .as_array()
                .expect("ports array")
                .iter()
                .find(|entry| entry["port"].as_u64() == Some(u64::from(port)))
                .cloned();
        }
        let _ = child.kill();
        let _ = child.wait();
        free_handle(handle);
        let entry = matched.unwrap_or_else(|| panic!("端口 {port} 没出现在 JSON 里"));
        assert_eq!(entry["pane_id"], 3);
        assert_eq!(entry["tab_id"], 1);
        assert_eq!(entry["url"], format!("http://localhost:{port}"));
        assert!(
            entry["process"]
                .as_str()
                .is_some_and(|name| !name.is_empty()),
            "进程名不能空：{entry}"
        );
    }

    #[test]
    fn unknown_workspace_is_an_error() {
        let handle = crate::protocol::ffi::muxterm_catalog_new();
        let value = ports_json(handle, "local@@missing@mock@/tmp");
        assert_eq!(value["ok"], false);
        free_handle(handle);
    }

    /// MockRuntime 默认没有 pane 根进程：端口列表为空、不报错。
    #[test]
    fn runtime_without_pane_roots_reports_an_empty_list() {
        let handle = handle_with_roots(Vec::new());
        let value = ports_json(handle, "local//ports/mock//tmp");
        assert_eq!(value["ok"], true);
        assert_eq!(value["ports"].as_array().unwrap().len(), 0);
        assert_eq!(value["pending"], false);
        free_handle(handle);
    }
}
