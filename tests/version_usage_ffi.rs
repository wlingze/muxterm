//! FFI 验收：启动时开始版本使用会话，释放 handle 时收尾并落盘。
//!
//! 单独一个测试进程，把 `XDG_CONFIG_HOME` 指到临时目录，避免碰用户配置。

use std::ffi::CStr;

use muxterm::update::{VersionUsageHistory, BUILD_VERSION};

#[test]
fn ffi_starts_and_finishes_a_version_usage_session() {
    let root =
        std::env::temp_dir().join(format!("muxterm-version-usage-ffi-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // SAFETY: 本测试二进制只有这一条测试，不会与其它线程并发读配置目录。
    unsafe { std::env::set_var("XDG_CONFIG_HOME", &root) };

    unsafe {
        let handle = muxterm::ffi::muxterm_catalog_new();
        assert!(!handle.is_null());

        let raw = muxterm::ffi::muxterm_version_usage_start_json(handle);
        assert!(!raw.is_null());
        let value: serde_json::Value =
            serde_json::from_str(CStr::from_ptr(raw).to_str().unwrap()).unwrap();
        muxterm::ffi::muxterm_free_string(raw);

        assert_eq!(value["ok"], true);
        assert_eq!(value["status"]["usage"][0]["version"], BUILD_VERSION);
        assert_eq!(value["status"]["usage"][0]["current"], true);
        assert!(
            !root.join("muxterm/version-usage.jsonl").exists(),
            "启动时不能写使用记录"
        );

        muxterm::ffi::muxterm_free(handle);
    }

    let path = root.join("muxterm/version-usage.jsonl");
    let raw = std::fs::read_to_string(&path).unwrap();
    assert_eq!(raw.lines().count(), 1);
    assert!(raw.contains("\"kind\":\"complete\""));
    let history = VersionUsageHistory::load(&path);
    assert_eq!(history.sessions().len(), 1);
    assert_eq!(history.sessions()[0].version, BUILD_VERSION);
    assert!(
        history.sessions()[0].ended_at >= history.sessions()[0].started_at,
        "释放 handle 必须追加一条已完成会话"
    );

    let _ = std::fs::remove_dir_all(&root);
}
