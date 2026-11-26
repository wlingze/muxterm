//! Pane 布局交互：分隔条拖动改大小、标题条拖动交换位置。
//!
//! 用户在截图里指出「Pane 位置切换有问题、无法调整大小」。这两条都是
//! Swift `PaneLayout` 已有、gpui 之前没接上的交互：分隔条 6pt 命中区 +
//! 整窗拖动遮罩，松手才写 Core；标题条拖动落到别的 pane 交换、落到分隔条
//! 空隙移去新 tab。

use super::*;

fn tmux_info() -> muxterm::frontend::utils::corebridge::ClientRuntimeInfo {
    muxterm::frontend::utils::corebridge::ClientRuntimeInfo {
        id: "tmux".into(),
        name: "tmux".into(),
        support: vec![
            "MultiTab".into(),
            "SplitPane".into(),
            "SharedClientResize".into(),
            "SplitResize".into(),
        ],
        accepted_transports: vec!["local".into()],
    }
}

fn drain(view: &gpui::Entity<GpuiApp>, cx: &mut gpui::VisualTestContext) -> Vec<ClientCommand> {
    cx.update(|_, cx| view.update(cx, |app, _| app.take_commands_for_tests()))
}

/// 分隔条：拖动时只改预览（不发 PTY resize），松手提交 first 子树宽度。
#[gpui::test]
fn dragging_the_pane_divider_resizes_the_split(cx: &mut TestAppContext) {
    let (view, cx) = mount(split_store(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, _| {
            app.set_runtime_info_for_tests(vec![tmux_info()]);
        })
    });
    cx.run_until_parked();
    let before = cx.debug_bounds("pane-text-10").expect("左 pane 要渲染");
    let divider = cx
        .debug_bounds("pane-divider-10")
        .expect("分屏必须有可拖动的分隔条");
    drain(&view, cx);

    let grab = divider.center();
    cx.simulate_mouse_down(grab, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let moved = gpui::point(grab.x + px(160.0), grab.y);
    cx.simulate_mouse_move(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();

    let during = cx.debug_bounds("pane-text-10").expect("拖动中左 pane 仍在");
    assert!(
        during.size.width > before.size.width + px(40.0),
        "拖动预览必须真的变宽：before={:?} during={:?}",
        before.size,
        during.size
    );
    let commands = drain(&view, cx);
    assert!(
        !commands.iter().any(|command| matches!(
            command,
            ClientCommand::Resize {
                pane_id: Some(_),
                ..
            }
        )),
        "拖动过程中不能给每个 pane 发 PTY resize：{commands:?}"
    );

    cx.simulate_mouse_up(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let commands = drain(&view, cx);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            ClientCommand::ResizePaneAxis {
                pane_id: 10,
                horizontal: true,
                size,
                ..
            } if *size > 40
        )),
        "松手必须把 first 子树的新宽度交给 Core：{commands:?}"
    );
    let overrides =
        cx.update(|_, cx| view.update(cx, |app, _| app.pane_ratio_overrides_for_tests()));
    assert_eq!(overrides.len(), 1);
    assert_eq!(overrides[0].0, 10);
    assert!(
        overrides[0].2 > 0.5,
        "拖动后比例应超过起始的 0.4：{overrides:?}"
    );
}

/// 只报 `SplitResize`（不报 `SharedClientResize`）的 runtime 信息。
///
/// Herdr 就是这种形状：它不给共享 client 尺寸，但自己维护 split 树。
fn split_resize_only_info() -> muxterm::frontend::utils::corebridge::ClientRuntimeInfo {
    muxterm::frontend::utils::corebridge::ClientRuntimeInfo {
        id: "tmux".into(),
        name: "tmux".into(),
        support: vec!["MultiTab".into(), "SplitPane".into(), "SplitResize".into()],
        accepted_transports: vec!["local".into()],
    }
}

/// `SplitResize` 单独就够了：不需要 `SharedClientResize` 也必须提交。
///
/// 这条盯的是 Herdr：09-xx 之前的 gate 只认 `SharedClientResize`，于是
/// 拖动结果只活在前端预览里，切 tab 回来又变回 herdr 的旧比例。
#[gpui::test]
fn split_resize_alone_commits_the_divider_drag(cx: &mut TestAppContext) {
    let (view, cx) = mount(split_store(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, _| {
            app.set_runtime_info_for_tests(vec![split_resize_only_info()]);
        })
    });
    cx.run_until_parked();
    let divider = cx
        .debug_bounds("pane-divider-10")
        .expect("分屏必须有可拖动的分隔条");
    drain(&view, cx);
    let grab = divider.center();
    cx.simulate_mouse_down(grab, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let moved = gpui::point(grab.x + px(160.0), grab.y);
    cx.simulate_mouse_move(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_up(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let commands = drain(&view, cx);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            ClientCommand::ResizePaneAxis {
                pane_id: 10,
                horizontal: true,
                ..
            }
        )),
        "SplitResize 的后端必须收到轴向 resize：{commands:?}"
    );
}

/// 没有 `SplitResize` 的后端（本地 shell）不该收到轴向 resize：
/// 它的 pane 尺寸由前端每帧的 `Resize` 驱动。
#[gpui::test]
fn a_runtime_without_split_resize_stays_frontend_only(cx: &mut TestAppContext) {
    let (view, cx) = mount(split_store(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, _| {
            app.set_runtime_info_for_tests(vec![
                muxterm::frontend::utils::corebridge::ClientRuntimeInfo {
                    id: "tmux".into(),
                    name: "tmux".into(),
                    support: vec!["MultiTab".into(), "SplitPane".into()],
                    accepted_transports: vec!["local".into()],
                },
            ]);
        })
    });
    cx.run_until_parked();
    let divider = cx.debug_bounds("pane-divider-10").expect("分隔条");
    drain(&view, cx);
    let grab = divider.center();
    cx.simulate_mouse_down(grab, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let moved = gpui::point(grab.x + px(160.0), grab.y);
    cx.simulate_mouse_move(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_up(moved, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let commands = drain(&view, cx);
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, ClientCommand::ResizePaneAxis { .. })),
        "没有 SplitResize 的后端不该收到轴向 resize：{commands:?}"
    );
}

/// 标题条拖动：落到另一个 pane 上交换两者。
#[gpui::test]
fn dragging_a_pane_onto_another_swaps_them(cx: &mut TestAppContext) {
    let (view, cx) = mount(split_store(), cx);
    cx.run_until_parked();
    drain(&view, cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| app.note_pane_hover(10, true, cx));
    });
    cx.run_until_parked();
    let title = cx
        .debug_bounds("pane-title-10")
        .expect("悬停顶部要有标题条");
    let target = cx.debug_bounds("pane-text-11").expect("右 pane 要渲染");

    cx.simulate_mouse_down(
        title.center(),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    let drop = target.center();
    cx.simulate_mouse_move(drop, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("pane-drag-target").is_some(),
        "拖到另一个 pane 上要显示落点"
    );
    cx.simulate_mouse_up(drop, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let commands = drain(&view, cx);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            ClientCommand::Task {
                task: ClientTask::SwapPane { a: 10, b: 11 },
                ..
            }
        )),
        "落到别的 pane 必须交换：{commands:?}"
    );
}

/// 标题条拖动：落到分隔条空隙（不属于任何 pane）移去新 tab。
#[gpui::test]
fn dropping_a_pane_on_the_divider_moves_it_to_a_new_tab(cx: &mut TestAppContext) {
    let (view, cx) = mount(split_store(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, _| {
            app.set_runtime_info_for_tests(vec![tmux_info()]);
        })
    });
    cx.run_until_parked();
    drain(&view, cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| app.note_pane_hover(10, true, cx));
    });
    cx.run_until_parked();
    let title = cx.debug_bounds("pane-title-10").expect("标题条");
    let gap = cx.debug_bounds("pane-divider-10").expect("分隔条");

    cx.simulate_mouse_down(
        title.center(),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    let drop = gap.center();
    cx.simulate_mouse_move(drop, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    cx.simulate_mouse_up(drop, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    let commands = drain(&view, cx);
    assert!(
        commands.iter().any(|command| matches!(
            command,
            ClientCommand::Task {
                task: ClientTask::BreakPane { pane_id: 10 },
                ..
            }
        )),
        "落到分隔条空隙要移到新 tab：{commands:?}"
    );
}
