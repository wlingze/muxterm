//! 真 AppKit 控件验收：两个窗口都不 show / focus，不碰用户配置或会话。
#[cfg(target_os = "macos")]
fn main() {
    use gpui::{AppContext, Application, Window, WindowOptions};
    use muxterm::frontend::{
        gpui::{platform, state::GpuiApp},
        view_store::ViewStore,
    };
    use objc2_app_kit::{NSView, NSWindowButton};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    if std::env::var("MUXTERM_NATIVE_UI_TESTS").as_deref() != Ok("1") {
        println!("skipped: set MUXTERM_NATIVE_UI_TESTS=1 for off-screen AppKit windows");
        return;
    }
    fn assert_buttons(window: &Window, visible: bool) {
        let handle = HasWindowHandle::window_handle(window).unwrap();
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            panic!("expected AppKit")
        };
        // SAFETY: 在 gpui 主线程持有当前窗口，原始 handle 借出它的 NSView。
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        let native = view.window().unwrap();
        assert!(!native.isVisible(), "测试不能呈现窗口");
        for kind in [
            NSWindowButton::CloseButton,
            NSWindowButton::MiniaturizeButton,
            NSWindowButton::ZoomButton,
        ] {
            assert_eq!(
                !native.standardWindowButton(kind).unwrap().isHidden(),
                visible
            );
        }
    }
    Application::new().run(|cx| {
        let options = || WindowOptions {
            titlebar: platform::titlebar_options(),
            show: false,
            focus: false,
            ..Default::default()
        };
        let main = cx
            .open_window(options(), |window, cx| {
                let view = cx.new(|cx| {
                    let mut app = GpuiApp::new_headless(ViewStore::default(), cx);
                    app.set_show_title_bar(false);
                    app
                });
                platform::bind_main_window_controls(&view, window, cx);
                view
            })
            .unwrap();
        let other = cx
            .open_window(options(), |_, cx| {
                cx.new(|cx| GpuiApp::new_headless(ViewStore::default(), cx))
            })
            .unwrap();
        cx.spawn(async move |cx| {
            for show in [false, true, false] {
                main.update(cx, |app, _, cx| {
                    app.set_show_title_bar(show);
                    cx.notify();
                })
                .unwrap();
                main.update(cx, |_, window, _| assert_buttons(window, show))
                    .unwrap();
                other
                    .update(cx, |_, window, _| assert_buttons(window, true))
                    .unwrap();
            }
            cx.update(|cx| cx.quit()).unwrap();
        })
        .detach();
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {}
