//! 客户端自更新 C ABI。
//!
//! 前端只调用三个动作：读状态、检查、安装。真正的网络/校验/落盘都在 Core，
//! 前端不接触 HTTP 与安装目录。

use std::ffi::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};

use super::support::{cstr_opt, json_error, json_string, MuxtermHandle};

/// 读取当前更新状态（供前端首帧渲染提醒与按钮）。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_update_status_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        handle.updater.poll();
        handle.updater.maybe_auto_check();
        json_string(serde_json::json!({
            "ok": true,
            "status": handle.updater.status_json(),
        }))
    }))
    .unwrap_or_else(|_| json_error("update status panic"))
}

/// 开始检查新版本；结果是异步的，通过 `muxterm_update_take_events_json`
/// 与 `muxterm_update_status_json` 观察。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_update_check_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        let started = handle.updater.start_check();
        json_string(serde_json::json!({
            "ok": true,
            "started": started,
            "status": handle.updater.status_json(),
        }))
    }))
    .unwrap_or_else(|_| json_error("update check panic"))
}

/// 一键更新：下载已发现的新版本，校验后安装。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_update_install_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        let started = handle.updater.start_install();
        json_string(serde_json::json!({
            "ok": true,
            "started": started,
            "status": handle.updater.status_json(),
        }))
    }))
    .unwrap_or_else(|_| json_error("update install panic"))
}

/// 取走更新状态变更事件（与其它 lane 一样是 drain 语义）。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_update_take_events_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        let mut events = handle.updater.take_events_json();
        if let Some(object) = events.as_object_mut() {
            object.insert("ok".into(), serde_json::json!(true));
        }
        json_string(events)
    }))
    .unwrap_or_else(|_| json_error("update events panic"))
}

/// 设置页版本列表与安装状态。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_version_status_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        handle.version_switcher.heartbeat_if_due();
        handle.version_switcher.poll();
        json_string(serde_json::json!({
            "ok": true,
            "status": handle.version_switcher.status_json(),
        }))
    }))
    .unwrap_or_else(|_| json_error("version status panic"))
}

/// 开始记录当前版本的使用会话。应用启动时调用一次；重复调用无副作用。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_version_usage_start_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        handle.version_switcher.start_usage_tracking();
        json_string(serde_json::json!({
            "ok": true,
            "status": handle.version_switcher.status_json(),
        }))
    }))
    .unwrap_or_else(|_| json_error("version usage panic"))
}

/// 刷新 GitHub releases 列表（异步）。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_version_refresh_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        let started = handle.version_switcher.start_refresh();
        json_string(serde_json::json!({
            "ok": true,
            "started": started,
            "status": handle.version_switcher.status_json(),
        }))
    }))
    .unwrap_or_else(|_| json_error("version refresh panic"))
}

/// 读取版本列表（异步）：缓存新鲜时不发网络请求。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_version_refresh_cached_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        let started = handle.version_switcher.start_refresh_cached();
        json_string(serde_json::json!({
            "ok": true,
            "started": started,
            "status": handle.version_switcher.status_json(),
        }))
    }))
    .unwrap_or_else(|_| json_error("version cached refresh panic"))
}

/// 强制刷新 GitHub releases 列表（异步）：绕过 TTL 与 ETag。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_version_refresh_force_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        let started = handle.version_switcher.start_refresh_force();
        json_string(serde_json::json!({
            "ok": true,
            "started": started,
            "status": handle.version_switcher.status_json(),
        }))
    }))
    .unwrap_or_else(|_| json_error("version force refresh panic"))
}

/// 安装指定版本（异步）。`version` 是 release tag，如 `v1.2.3`。
///
/// # Safety
/// `h` 是有效的 handle；`version` 是合法的 UTF-8 C 字符串或 NULL。
#[no_mangle]
pub unsafe extern "C" fn muxterm_version_install_json(
    h: *mut MuxtermHandle,
    version: *const c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let Some(version) = cstr_opt(version) else {
            return json_error("version 不能为空");
        };
        let handle = &mut *h;
        match handle.version_switcher.start_install(&version) {
            Ok(started) => json_string(serde_json::json!({
                "ok": true,
                "started": started,
                "status": handle.version_switcher.status_json(),
            })),
            Err(error) => json_string(serde_json::json!({
                "ok": false,
                "error": {
                    "code": error.code(),
                    "message": error.to_string(),
                },
                "status": handle.version_switcher.status_json(),
            })),
        }
    }))
    .unwrap_or_else(|_| json_error("version install panic"))
}

/// 启动刚安装的新版本；失败时 Core 自动回滚。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_version_restart_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        match handle.version_switcher.restart() {
            Ok(command) => json_string(serde_json::json!({
                "ok": true,
                "command": command.display(),
                "status": handle.version_switcher.status_json(),
            })),
            Err(error) => json_string(serde_json::json!({
                "ok": false,
                "error": {
                    "code": error.code(),
                    "message": error.to_string(),
                },
                "status": handle.version_switcher.status_json(),
            })),
        }
    }))
    .unwrap_or_else(|_| json_error("version restart panic"))
}

/// 取走版本切换状态事件（drain 语义）。
///
/// # Safety
/// `h` 是有效的 handle。
#[no_mangle]
pub unsafe extern "C" fn muxterm_version_take_events_json(h: *mut MuxtermHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if h.is_null() {
            return json_error("handle 为空");
        }
        let handle = &mut *h;
        let mut events = handle.version_switcher.take_events_json();
        if let Some(object) = events.as_object_mut() {
            object.insert("ok".into(), serde_json::json!(true));
        }
        json_string(events)
    }))
    .unwrap_or_else(|_| json_error("version events panic"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::ptr;

    #[test]
    fn null_handle_reports_an_error_instead_of_crashing() {
        unsafe {
            for function in [
                muxterm_update_status_json,
                muxterm_update_check_json,
                muxterm_update_install_json,
                muxterm_update_take_events_json,
            ] {
                let pointer = function(ptr::null_mut());
                assert!(!pointer.is_null());
                let text = CStr::from_ptr(pointer).to_str().unwrap();
                let value: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(value["ok"], false);
                crate::protocol::ffi::functions::handle::muxterm_free_string(pointer);
            }
            for function in [
                muxterm_version_status_json,
                muxterm_version_usage_start_json,
                muxterm_version_refresh_json,
                muxterm_version_refresh_cached_json,
                muxterm_version_refresh_force_json,
                muxterm_version_restart_json,
                muxterm_version_take_events_json,
            ] {
                let pointer = function(ptr::null_mut());
                assert!(!pointer.is_null());
                let text = CStr::from_ptr(pointer).to_str().unwrap();
                let value: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(value["ok"], false);
                crate::protocol::ffi::functions::handle::muxterm_free_string(pointer);
            }
            let pointer = muxterm_version_install_json(ptr::null_mut(), ptr::null());
            assert!(!pointer.is_null());
            crate::protocol::ffi::functions::handle::muxterm_free_string(pointer);
        }
    }

    #[test]
    fn exported_symbols_are_declared_in_the_c_header() {
        let header = include_str!("../../../../frontend/macos/CoreBridge/include/muxterm.h");
        for symbol in [
            "muxterm_update_status_json",
            "muxterm_update_check_json",
            "muxterm_update_install_json",
            "muxterm_update_take_events_json",
            "muxterm_version_status_json",
            "muxterm_version_usage_start_json",
            "muxterm_version_refresh_json",
            "muxterm_version_refresh_cached_json",
            "muxterm_version_refresh_force_json",
            "muxterm_version_install_json",
            "muxterm_version_restart_json",
            "muxterm_version_take_events_json",
        ] {
            assert!(
                header.contains(symbol),
                "muxterm.h 必须声明 {symbol}，否则 Swift/Windows 前端无法调用"
            );
        }
    }
}
