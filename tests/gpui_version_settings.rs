//! 设置页「版本」区块的无头渲染验收：列表、进度、重启提示、错误。

#![cfg(all(feature = "gpui", feature = "test-harness"))]

use gpui::{px, size, TestAppContext};
use muxterm::frontend::gpui::state::GpuiApp;
use muxterm::frontend::utils::corebridge::{
    ClientReleaseInfo, ClientVersionPhase, ClientVersionProgress, ClientVersionStatus,
    ClientVersionUsage,
};
use muxterm::frontend::view_store::ViewStore;

fn mount(cx: &mut TestAppContext) -> (gpui::Entity<GpuiApp>, &mut gpui::VisualTestContext) {
    let (view, cx) = cx.add_window_view(|window, cx| {
        let app = GpuiApp::new_headless(ViewStore::default(), cx);
        window.focus(&app.focus_handle());
        app
    });
    cx.simulate_resize(size(px(1024.), px(1100.)));
    (view, cx)
}

fn release(
    version: &str,
    latest: bool,
    prerelease: bool,
    has_asset: bool,
    current: bool,
) -> ClientReleaseInfo {
    ClientReleaseInfo {
        version: version.to_string(),
        published_at: Some("2026-11-28T09:30:00Z".into()),
        prerelease,
        is_current: current,
        is_latest: latest,
        has_asset,
        asset_name: has_asset.then(|| format!("muxterm-linux-x86_64-{version}.tar.gz")),
        asset_size: has_asset.then_some(10_485_760),
    }
}

fn status(phase: ClientVersionPhase) -> ClientVersionStatus {
    ClientVersionStatus {
        supported: true,
        current_version: "v1.3.0".into(),
        installed_version: matches!(phase, ClientVersionPhase::Installed)
            .then(|| "v1.4.0".to_string()),
        latest_version: Some("v1.4.0".into()),
        phase,
        active_version: matches!(
            phase,
            ClientVersionPhase::Downloading
                | ClientVersionPhase::Installed
                | ClientVersionPhase::Restarting
        )
        .then(|| "v1.4.0".to_string()),
        message: matches!(phase, ClientVersionPhase::Failed)
            .then(|| "校验失败：期望 9f2c…，实际 5a1e…".to_string()),
        progress: ClientVersionProgress {
            received: 4_404_019,
            total: Some(10_485_760),
            percent: Some(42),
        },
        install_dir: "~/Applications/Muxterm".into(),
        restart_command: Some("~/Applications/Muxterm/muxterm gpui".into()),
        busy: matches!(
            phase,
            ClientVersionPhase::Downloading
                | ClientVersionPhase::Verifying
                | ClientVersionPhase::Extracting
                | ClientVersionPhase::Installing
        ),
        releases_cached_at: Some(1_767_000_000),
        releases_stale: false,
        releases_notice: None,
        cache_label: Some("缓存于 5 分钟前".into()),
        token_configured: false,
        releases: vec![
            release("v1.4.0", true, false, true, false),
            release("v1.3.1", false, true, true, false),
            release("v1.3.0", false, false, true, true),
            release("v1.1.0", false, false, false, false),
        ],
        usage: vec![
            ClientVersionUsage {
                version: "v1.3.0".into(),
                first_used_at: 1_764_594_000,
                last_used_at: 1_764_609_300,
                total_seconds: 15_300,
                session_count: 2,
                current: true,
                first_used_label: Some("2026-12-01 21:00 UTC".into()),
                last_used_label: Some("2026-12-02 01:15 UTC".into()),
                current_since_label: Some("2026-12-02 01:00 UTC".into()),
            },
            ClientVersionUsage {
                version: "v1.2.0".into(),
                first_used_at: 1_763_618_400,
                last_used_at: 1_763_820_120,
                total_seconds: 201_720,
                session_count: 7,
                current: false,
                first_used_label: Some("2026-11-20 10:00 UTC".into()),
                last_used_label: Some("2026-11-30 18:20 UTC".into()),
                current_since_label: None,
            },
        ],
    }
}

fn open_preview(
    view: &gpui::Entity<GpuiApp>,
    cx: &mut gpui::VisualTestContext,
    status: ClientVersionStatus,
    selected: Option<&str>,
    error: Option<&str>,
) {
    let manifest = muxterm::config::ConfigDocument::manifest_json();
    let values = serde_json::to_value(muxterm::config::ConfigDocument::default()).unwrap();
    let selected = selected.map(str::to_string);
    let error = error.map(str::to_string);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.preview_version_settings(
                &manifest,
                &values,
                status,
                selected.as_deref(),
                error.as_deref(),
                false,
                cx,
            )
        })
    });
    cx.run_until_parked();
}

#[gpui::test]
fn version_list_renders_rows_and_selection(cx: &mut TestAppContext) {
    let (view, cx) = mount(cx);
    open_preview(
        &view,
        cx,
        status(ClientVersionPhase::Ready),
        Some("v1.4.0"),
        None,
    );

    assert!(cx.debug_bounds("settings-version-section").is_some());
    assert!(cx.debug_bounds("settings-version-row-v1.4.0").is_some());
    assert!(cx.debug_bounds("settings-version-row-v1.3.0").is_some());
    assert!(cx.debug_bounds("settings-version-install").is_some());

    // 点另一行必须改变选择。
    let row = cx
        .debug_bounds("settings-version-row-v1.3.0")
        .expect("row must render");
    cx.simulate_click(row.center(), Default::default());
    let selected =
        cx.update(|_, cx| view.update(cx, |app, _| app.selected_version().map(str::to_string)));
    assert_eq!(selected.as_deref(), Some("v1.3.0"));
}

#[gpui::test]
fn progress_state_renders_the_download_bar(cx: &mut TestAppContext) {
    let (view, cx) = mount(cx);
    open_preview(
        &view,
        cx,
        status(ClientVersionPhase::Downloading),
        Some("v1.4.0"),
        None,
    );
    assert!(cx.debug_bounds("settings-version-progress").is_some());
    assert!(cx.debug_bounds("settings-version-install").is_some());
}

#[gpui::test]
fn installed_state_offers_restart_and_later_dismisses_it(cx: &mut TestAppContext) {
    let (view, cx) = mount(cx);
    open_preview(
        &view,
        cx,
        status(ClientVersionPhase::Installed),
        Some("v1.4.0"),
        None,
    );
    assert!(cx.debug_bounds("settings-version-restart").is_some());
    let later = cx
        .debug_bounds("settings-version-later")
        .expect("later button");
    cx.simulate_click(later.center(), Default::default());
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("settings-version-restart").is_none(),
        "点 Later 后重启提示必须收起"
    );
}

#[gpui::test]
fn restart_notice_survives_a_list_refresh(cx: &mut TestAppContext) {
    let (view, cx) = mount(cx);
    let mut status = status(ClientVersionPhase::Ready);
    status.installed_version = Some("v1.4.0".into());
    open_preview(&view, cx, status, Some("v1.4.0"), None);
    assert!(
        cx.debug_bounds("settings-version-restart").is_some(),
        "VERSION 文件已指向新版本时，刷新列表不能把重启提示吞掉"
    );
}

#[gpui::test]
fn failed_state_renders_a_readable_error(cx: &mut TestAppContext) {
    let (view, cx) = mount(cx);
    open_preview(
        &view,
        cx,
        status(ClientVersionPhase::Failed),
        Some("v1.4.0"),
        Some("校验失败：期望 9f2c…，实际 5a1e…"),
    );
    assert!(cx.debug_bounds("settings-version-error").is_some());
    let reported = cx
        .update(|_, cx| view.update(cx, |app, _| app.version_error_message().map(str::to_string)));
    assert!(reported.unwrap().contains("校验失败"));
}

#[gpui::test]
fn usage_summary_is_embedded_in_each_release_row(cx: &mut TestAppContext) {
    let (view, cx) = mount(cx);
    open_preview(
        &view,
        cx,
        status(ClientVersionPhase::Ready),
        Some("v1.4.0"),
        None,
    );

    for selector in [
        "settings-version-usage-v1.4.0",
        "settings-version-usage-v1.3.1",
        "settings-version-usage-v1.3.0",
        "settings-version-usage-v1.1.0",
    ] {
        assert!(
            cx.debug_bounds(selector).is_some(),
            "{selector} 的版本行必须带使用汇总"
        );
    }
    assert!(
        cx.debug_bounds("settings-version-usage-row-v1.3.0")
            .is_none(),
        "使用记录不能拆成独立卡片"
    );
}
