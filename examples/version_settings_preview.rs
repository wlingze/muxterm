//! 截图 / 视觉验收：只渲染设置页的「版本」区块，不连 Core。
//!
//! 用法：
//!   MUXTERM_VERSION_PREVIEW_STATE=list|progress|restart|error \
//!   MUXTERM_VERSION_PREVIEW_THEME=light|dark \
//!   cargo run --example version_settings_preview --features "gpui test-harness"
//!
//! 进程会保持窗口打开，外部用 Xvfb + ffmpeg 截图后结束进程。

#[cfg(feature = "gpui")]
fn main() {
    use gpui::{
        div, point, prelude::*, px, size, App, Application, Bounds, Context, FocusHandle, Render,
        Window, WindowBounds, WindowOptions,
    };
    use muxterm::frontend::gpui::state::GpuiApp;
    use muxterm::frontend::view_store::ViewStore;

    let state = std::env::var("MUXTERM_VERSION_PREVIEW_STATE").unwrap_or_else(|_| "list".into());
    let dark = std::env::var("MUXTERM_VERSION_PREVIEW_THEME")
        .map(|theme| theme == "dark")
        .unwrap_or(false);
    let status = fixture_status(&state);
    let selected = status.latest_version.clone();
    let error = status.message.clone();
    let manifest = fixture_manifest();
    let values = fixture_values();

    struct PreviewWindow {
        owner: gpui::Entity<GpuiApp>,
        focus: FocusHandle,
    }

    impl Render for PreviewWindow {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let content = self
                .owner
                .update(cx, |app, cx| app.render_settings_content(window, cx));
            div()
                .size_full()
                .relative()
                .track_focus(&self.focus)
                .child(content)
                .into_any_element()
        }
    }

    Application::new().run(move |cx: &mut App| {
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let owner = cx.new(|cx| GpuiApp::new_headless(ViewStore::default(), cx));
        owner.update(cx, |app, cx| {
            app.preview_version_settings(
                &manifest,
                &values,
                status,
                selected.as_deref(),
                error.as_deref(),
                dark,
                cx,
            );
        });
        // 固定左上角，截图脚本按同一坐标裁切，避免整屏截图。
        let bounds = Bounds::new(point(px(40.0), px(40.0)), size(px(1024.0), px(1040.0)));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(860.0), px(620.0))),
            titlebar: None,
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            window.set_window_title("Muxterm Version Preview");
            let focus = cx.focus_handle();
            window.focus(&focus);
            cx.new(|_| PreviewWindow {
                owner: owner.clone(),
                focus,
            })
        })
        .expect("preview window");
    });
}

#[cfg(not(feature = "gpui"))]
fn main() {
    eprintln!("version_settings_preview requires the gpui feature");
}

#[cfg(feature = "gpui")]
fn fixture_status(state: &str) -> muxterm::frontend::utils::corebridge::ClientVersionStatus {
    use muxterm::frontend::utils::corebridge::{
        ClientVersionPhase, ClientVersionProgress, ClientVersionStatus, ClientVersionUsage,
    };
    let releases = vec![
        release("v1.4.0", "2026-11-28", true, false, true, false),
        release("v1.3.1", "2026-11-15", false, true, true, false),
        release("v1.3.0", "2026-11-01", false, false, true, true),
        release("v1.2.0", "2026-10-12", false, false, true, false),
        release("v1.1.0", "2026-09-30", false, false, false, false),
    ];
    let (phase, active, progress, message, installed) = match state {
        "progress" => (
            ClientVersionPhase::Downloading,
            Some("v1.4.0".to_string()),
            ClientVersionProgress {
                received: 4_404_019,
                total: Some(10_485_760),
                percent: Some(42),
            },
            None,
            None,
        ),
        "restart" => (
            ClientVersionPhase::Installed,
            Some("v1.4.0".to_string()),
            ClientVersionProgress {
                received: 10_485_760,
                total: Some(10_485_760),
                percent: Some(100),
            },
            None,
            Some("v1.4.0".to_string()),
        ),
        "error" => (
            ClientVersionPhase::Failed,
            None,
            ClientVersionProgress::default(),
            Some("校验失败：期望 9f2c…，实际 5a1e…".to_string()),
            None,
        ),
        _ => (
            ClientVersionPhase::Ready,
            None,
            ClientVersionProgress::default(),
            None,
            None,
        ),
    };
    ClientVersionStatus {
        supported: true,
        current_version: "v1.3.0".into(),
        installed_version: installed,
        latest_version: Some("v1.4.0".into()),
        phase,
        active_version: active,
        message: message.clone(),
        progress,
        install_dir: "~/Applications/Muxterm".into(),
        restart_command: Some("~/Applications/Muxterm/muxterm gpui".into()),
        busy: matches!(
            phase,
            ClientVersionPhase::Downloading
                | ClientVersionPhase::Verifying
                | ClientVersionPhase::Extracting
                | ClientVersionPhase::Installing
        ),
        releases,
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
            ClientVersionUsage {
                version: "v1.1.0".into(),
                first_used_at: 1_762_016_400,
                last_used_at: 1_762_920_600,
                total_seconds: 904_200,
                session_count: 12,
                current: false,
                first_used_label: Some("2026-11-01 09:00 UTC".into()),
                last_used_label: Some("2026-11-12 22:10 UTC".into()),
                current_since_label: None,
            },
        ],
    }
}

#[cfg(feature = "gpui")]
fn release(
    version: &str,
    date: &str,
    latest: bool,
    prerelease: bool,
    has_asset: bool,
    current: bool,
) -> muxterm::frontend::utils::corebridge::ClientReleaseInfo {
    use muxterm::frontend::utils::corebridge::ClientReleaseInfo;
    ClientReleaseInfo {
        version: version.to_string(),
        published_at: Some(format!("{date}T09:30:00Z")),
        prerelease,
        is_current: current,
        is_latest: latest,
        has_asset,
        asset_name: has_asset.then(|| format!("muxterm-linux-x86_64-{version}.tar.gz")),
        asset_size: has_asset.then_some(10_485_760),
    }
}

#[cfg(feature = "gpui")]
fn fixture_manifest() -> serde_json::Value {
    // 用 Core 真实 manifest，侧栏分类 / 字段标题与生产一致。
    muxterm::config::ConfigDocument::manifest_json()
}

#[cfg(feature = "gpui")]
fn fixture_values() -> serde_json::Value {
    let mut values = serde_json::to_value(muxterm::config::ConfigDocument::default())
        .unwrap_or_else(|_| serde_json::json!({}));
    if let Some(update) = values
        .get_mut("update")
        .and_then(|value| value.as_object_mut())
    {
        update.insert("auto_check".into(), serde_json::json!(true));
        update.insert("manifest_url".into(), serde_json::json!(""));
    }
    values
}
