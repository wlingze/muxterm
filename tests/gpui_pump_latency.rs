//! 主线程延迟回归：大流量输出不能把 `pump_once` 拖到秒级。
//!
//! 验收口径来自真机报告「一进来就卡住」：`seq 1 200000` 期间 UI 必须可交互。
//! 这里用本机 shell（真 PTY）跑真实输出，逐拍记录 `pump_once` 的耗时，
//! 断言最慢的一拍不超过 [`TICK_BUDGET`]（400ms，与 `state.rs` 的
//! `SLOW_PUMP_TICK_MS` 对齐）。超过就说明主线程在一次 tick 里做了超出预算的
//! 同步工作（喂 Surface / 渲染 / FFI）。

#![cfg(feature = "gpui")]

use std::time::{Duration, Instant};

use gpui::TestAppContext;
use muxterm::frontend::command_queue::CommandQueue;
use muxterm::frontend::event_pump::EventPump;
use muxterm::frontend::gpui::state::GpuiApp;
use muxterm::frontend::utils::corebridge::FfiClient;
use muxterm::frontend::view_store::ViewStore;

/// 单拍预算：与 `state.rs` 里的 `SLOW_PUMP_TICK_MS` 对齐。
const TICK_BUDGET: Duration = Duration::from_millis(400);

/// 把一段字面文本转成 gpui keystroke 串：空格在 gpui 语法里是分隔符。
fn type_text(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            ' ' => "space".to_string(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn app_with_local_shell<'a>(
    cx: &'a mut TestAppContext,
) -> (gpui::Entity<GpuiApp>, &'a mut gpui::VisualTestContext) {
    let client = FfiClient::new_connect("local", None, None, None, Some("")).expect("本机连接");
    let pump = EventPump::new(client);
    let mut store = ViewStore::default();
    pump.sync_view_store(&mut store).expect("初始快照");
    let (view, cx) = cx.add_window_view(|window, cx| {
        let mut app = GpuiApp::new(pump, store, CommandQueue::default(), None, cx);
        app.pump_once(cx);
        window.focus(&app.focus_handle());
        app
    });
    (view, cx)
}

/// 泵到画面出现指定文本；返回这段时间里最慢的一拍。
fn pump_until(
    view: &gpui::Entity<GpuiApp>,
    cx: &mut gpui::VisualTestContext,
    needle: &str,
    timeout: Duration,
) -> (Duration, String) {
    let deadline = Instant::now() + timeout;
    let mut slowest = Duration::ZERO;
    loop {
        let started = Instant::now();
        cx.update(|_, cx| {
            view.update(cx, |app, cx| {
                app.pump_once(cx);
            })
        });
        slowest = slowest.max(started.elapsed());

        let screen = cx.update(|_, cx| {
            view.update(cx, |app, _| {
                app.focused_pane()
                    .and_then(|pane| app.pane_screen(pane))
                    .unwrap_or_default()
            })
        });
        if screen.contains(needle) {
            return (slowest, screen);
        }
        assert!(
            Instant::now() < deadline,
            "等待 {needle:?} 超时，最慢一拍 {slowest:?}\n当前画面:\n{screen}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn screen_tail(screen: &str) -> String {
    screen.lines().rev().take(8).collect::<Vec<_>>().join("\n")
}

/// `seq 1 200000`（约 1.4MiB、20 万行）期间每一拍都要在预算内。
#[gpui::test]
fn large_output_keeps_each_pump_tick_within_budget(cx: &mut TestAppContext) {
    let (view, cx) = app_with_local_shell(cx);
    // 先等 shell 提示符，避免把启动耗时算进输出拍。
    pump_until(&view, cx, "❯", Duration::from_secs(30));

    // 命令里不出现字面量 `MUXDONE`（`$(printf DONE)` 由 shell 展开），
    // 否则回显的命令行会立刻满足等待条件。
    cx.simulate_keystrokes(&type_text("seq 1 200000; echo MUX$(printf DONE)"));
    cx.simulate_keystrokes("enter");

    let (slowest, screen) = pump_until(&view, cx, "MUXDONE", Duration::from_secs(120));
    eprintln!("seq 1 200000 最慢一拍: {slowest:?}");
    assert!(
        slowest <= TICK_BUDGET,
        "输出期间最慢的一拍 {slowest:?} 超过 {TICK_BUDGET:?}，UI 会掉帧/无响应\n画面尾部:\n{}",
        screen_tail(&screen)
    );
}

/// 连续开 5 个 tab（每个都是真 PTY）不能把主线程拖垮。
#[gpui::test]
fn five_tabs_stay_responsive(cx: &mut TestAppContext) {
    let (view, cx) = app_with_local_shell(cx);
    pump_until(&view, cx, "❯", Duration::from_secs(30));

    let mut slowest = Duration::ZERO;
    for expected in 2..=5 {
        cx.simulate_keystrokes("cmd-t");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let started = Instant::now();
            cx.update(|_, cx| {
                view.update(cx, |app, cx| {
                    app.pump_once(cx);
                })
            });
            slowest = slowest.max(started.elapsed());
            let tabs = cx.update(|_, cx| view.update(cx, |app, _| app.tab_items().len()));
            if tabs >= expected {
                break;
            }
            assert!(Instant::now() < deadline, "第 {expected} 个 tab 没出现");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    eprintln!("开 5 个 tab 最慢一拍: {slowest:?}");
    assert!(
        slowest <= TICK_BUDGET,
        "开 5 个 tab 期间最慢的一拍 {slowest:?} 超过 {TICK_BUDGET:?}"
    );
}

/// 5 个 tab 同时产生大流量：主线程每一拍仍要在预算内。
#[gpui::test]
fn five_tabs_with_output_stay_within_budget(cx: &mut TestAppContext) {
    let (view, cx) = app_with_local_shell(cx);
    pump_until(&view, cx, "❯", Duration::from_secs(30));

    let mut slowest = Duration::ZERO;
    for tab in 1..=5 {
        if tab > 1 {
            cx.simulate_keystrokes("cmd-t");
            let deadline = Instant::now() + Duration::from_secs(30);
            while cx.update(|_, cx| view.update(cx, |app, _| app.tab_items().len())) < tab {
                let started = Instant::now();
                cx.update(|_, cx| view.update(cx, |app, cx| app.pump_once(cx)));
                slowest = slowest.max(started.elapsed());
                assert!(Instant::now() < deadline, "第 {tab} 个 tab 没出现");
            }
        }
        // 每个 tab 都灌一段大输出；用 tab 序号当结束标记。
        cx.simulate_keystrokes(&type_text(&format!(
            "seq 1 200000; echo TAB$(printf {tab})DONE"
        )));
        cx.simulate_keystrokes("enter");
        let needle = format!("TAB{tab}DONE");
        let (slow, _) = pump_until(&view, cx, &needle, Duration::from_secs(120));
        slowest = slowest.max(slow);
    }
    eprintln!("5 tab 大流量最慢一拍: {slowest:?}");
    assert!(
        slowest <= TICK_BUDGET,
        "5 个 tab 同时输出时最慢的一拍 {slowest:?} 超过 {TICK_BUDGET:?}"
    );
}
