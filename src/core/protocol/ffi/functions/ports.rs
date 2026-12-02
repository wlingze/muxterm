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
        let machine: Vec<serde_json::Value> = listing
            .machine
            .iter()
            .map(|port| {
                serde_json::json!({
                    "port": port.port,
                    "pid": port.pid,
                    "process": port.process,
                    "url": port.url(),
                })
            })
            .collect();
        let forwards: Vec<serde_json::Value> = listing
            .forwards
            .iter()
            .map(|forward| {
                serde_json::json!({
                    "target_port": forward.target_port,
                    "local_port": forward.local_port,
                    "bind": forward.bind,
                    "url": forward.url,
                })
            })
            .collect();
        json_string(serde_json::json!({
            "ok": true,
            "ports": ports,
            "machine_ports": machine,
            "forwards": forwards,
            "pending": listing.pending,
            "error": listing.error,
        }))
    }))
    .unwrap_or_else(|_| json_error("workspace ports panic"))
}

/// 手动端口转发：在 `allow_lan` 选的地址上开 listener，代理到 127.0.0.1:port。
///
/// 返回 `{"ok": true, "local_port": N}`。目标端口被服务自己占着时
/// `local_port` 与 `port` 不同 —— 前端要显示真实端口。
///
/// # Safety
/// `handle`, when non-null, must point to a live Muxterm handle. `workspace_id`,
/// when non-null, must point to a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn muxterm_workspace_manual_port_forward_json(
    handle: *mut MuxtermHandle,
    workspace_id: *const c_char,
    target_port: u32,
    allow_lan: bool,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return json_error("handle is null");
        }
        let Some(workspace_id) = cstr_opt(workspace_id) else {
            return json_error("workspace id is empty");
        };
        let Ok(target_port) = u16::try_from(target_port) else {
            return json_error("port is outside the valid range");
        };
        let workspace_id = parse_workspace_id(&workspace_id);
        // SSH 工作区：远端端口转发走 `ssh -L`，由 Core 起独立隧道进程；
        // 本地端口要等 OpenSSH 起来才知道，所以这里只回 pending。
        if workspace_id.transport == "ssh" {
            return match (*handle).forward_ssh_manual_port(&workspace_id, target_port, allow_lan) {
                Ok(()) => json_string(serde_json::json!({
                    "ok": true,
                    "pending": true,
                })),
                Err(error) => json_error(format!("{error:#}")),
            };
        }
        match (*handle).start_manual_port_forward(&workspace_id, target_port, allow_lan) {
            Ok(local_port) => json_string(serde_json::json!({
                "ok": true,
                "local_port": local_port,
            })),
            Err(error) => json_error(format!("{error:#}")),
        }
    }))
    .unwrap_or_else(|_| json_error("manual port forward panic"))
}

/// 关掉一条手动端口转发。返回 `{"ok": true, "stopped": bool}`。
///
/// # Safety
/// `handle`, when non-null, must point to a live Muxterm handle. `workspace_id`,
/// when non-null, must point to a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn muxterm_workspace_manual_port_stop_json(
    handle: *mut MuxtermHandle,
    workspace_id: *const c_char,
    target_port: u32,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return json_error("handle is null");
        }
        let Some(workspace_id) = cstr_opt(workspace_id) else {
            return json_error("workspace id is empty");
        };
        let Ok(target_port) = u16::try_from(target_port) else {
            return json_error("port is outside the valid range");
        };
        let workspace_id = parse_workspace_id(&workspace_id);
        let stopped = if workspace_id.transport == "ssh" {
            (*handle).stop_ssh_port_forward(&workspace_id, target_port)
        } else {
            (*handle).stop_manual_port_forward(&workspace_id, target_port)
        };
        json_string(serde_json::json!({
            "ok": true,
            "stopped": stopped,
        }))
    }))
    .unwrap_or_else(|_| json_error("manual port stop panic"))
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

    /// 等后台扫描收敛：返回的 `pending` 为 false 时快照是完整的。
    fn settle_ports(handle: *mut MuxtermHandle, id: &str) -> serde_json::Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let value = ports_json(handle, id);
            if value["pending"] == false {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "port scan did not settle: {value}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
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

    /// 手动转发：FFI 起 listener，JSON 里给出真实端口；停止后消失。
    /// 目标端口用一个刚被占用的端口（本测试进程自己 bind），保证走「换端口」分支。
    #[test]
    #[cfg(unix)]
    fn manual_port_forward_reports_the_real_listener_and_stops() {
        let id = "local//ports/mock//tmp";
        let handle = handle_with_roots(Vec::new());
        // 先把首轮扫描跑完，后面强制重扫时不会有旧 receiver 抢先完成。
        settle_ports(handle, id);
        // 占住一个端口当「服务」，转发必然换端口。
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind target");
        let target_port = occupied.local_addr().unwrap().port();

        let started = unsafe {
            let id = CString::new(id).unwrap();
            let result = muxterm_workspace_manual_port_forward_json(
                handle,
                id.as_ptr(),
                u32::from(target_port),
                false,
            );
            assert!(!result.is_null());
            let value: serde_json::Value =
                serde_json::from_slice(CStr::from_ptr(result).to_bytes()).unwrap();
            muxterm_free_string(result);
            value
        };
        assert_eq!(started["ok"], true, "{started}");
        let local_port = started["local_port"].as_u64().expect("local port") as u16;
        assert_ne!(local_port, target_port, "目标端口被占时必须换端口");

        // 面板快照里能看到这条转发（含绑定地址与 URL）。
        let value = ports_json(handle, id);
        let forwards = value["forwards"].as_array().expect("forwards");
        assert_eq!(forwards.len(), 1, "{value}");
        assert_eq!(forwards[0]["target_port"], target_port);
        assert_eq!(forwards[0]["local_port"], local_port);
        assert_eq!(forwards[0]["bind"], "127.0.0.1");
        assert_eq!(forwards[0]["url"], format!("http://127.0.0.1:{local_port}"));

        // 「本机」区：目标端口要列出来（它不属于任何 pane），我们自己的
        // 转发 listener 不能重复列一遍。
        let workspace_id =
            crate::protocol::WorkspaceId::new("local", None::<&str>, "ports", "mock", "/tmp");
        unsafe { (*handle).port_scan_at.remove(&workspace_id) };
        let value = settle_ports(handle, id);
        let machine: Vec<u64> = value["machine_ports"]
            .as_array()
            .expect("machine_ports")
            .iter()
            .filter_map(|port| port["port"].as_u64())
            .collect();
        assert!(
            machine.contains(&u64::from(target_port)),
            "目标端口要出现在「本机」区：{value}"
        );
        assert!(
            !machine.contains(&u64::from(local_port)),
            "转发的 listener 不能在本机区重复出现：{value}"
        );

        let stopped = unsafe {
            let id = CString::new(id).unwrap();
            let result = muxterm_workspace_manual_port_stop_json(
                handle,
                id.as_ptr(),
                u32::from(target_port),
            );
            assert!(!result.is_null());
            let value: serde_json::Value =
                serde_json::from_slice(CStr::from_ptr(result).to_bytes()).unwrap();
            muxterm_free_string(result);
            value
        };
        assert_eq!(stopped["stopped"], true, "{stopped}");
        let value = ports_json(handle, id);
        assert!(value["forwards"].as_array().unwrap().is_empty());
        drop(occupied);
        free_handle(handle);
    }

    /// SSH workspace 的手动转发要明确拒绝：本机 listener 转发不到远端端口，
    /// 静默成功会让用户以为「已经绑出来了」。
    #[test]
    fn manual_port_forward_rejects_ssh_workspaces() {
        let mut handle = crate::protocol::ffi::muxterm_catalog_new();
        let id = crate::protocol::WorkspaceId::new("ssh", Some("ryzen"), "ports", "mock", "/tmp");
        unsafe {
            (*handle).pool.insert_connected(Workspace::new(
                id.clone(),
                "ports".into(),
                Box::new(MockRuntime::new()),
            ));
        }
        let value = unsafe {
            let id = CString::new(id.to_string()).unwrap();
            let result =
                muxterm_workspace_manual_port_forward_json(handle, id.as_ptr(), 5173, false);
            assert!(!result.is_null());
            let value: serde_json::Value =
                serde_json::from_slice(CStr::from_ptr(result).to_bytes()).unwrap();
            muxterm_free_string(result);
            value
        };
        assert_eq!(value["ok"], false, "{value}");
        assert!(
            value["error"].as_str().unwrap_or_default().contains("SSH"),
            "错误要说清 SSH 不支持：{value}"
        );
        unsafe { crate::protocol::ffi::muxterm_free(handle) };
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

    /// MockRuntime 默认没有 pane 根进程：归属结果为空、不报错 —— 但**仍然
    /// 要扫**，否则「本机端口」区就没有数据（用户就是在这个空列表上卡住的）。
    #[test]
    fn runtime_without_pane_roots_still_scans_the_machine() {
        let handle = handle_with_roots(Vec::new());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let value = loop {
            let value = ports_json(handle, "local//ports/mock//tmp");
            assert_eq!(value["ok"], true);
            assert!(value["machine_ports"].is_array());
            if value["pending"] == false {
                break value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "port scan did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(
            value["ports"].as_array().unwrap().len(),
            0,
            "没有 pane 根进程就没有归属：{value}"
        );
        free_handle(handle);
    }
}
