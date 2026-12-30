//! H2：Herdr attach 契约：夹具先涂 `HERDR_LIVE_*`，`Workspace::new` + `connect`
//! 后 `search_workspace` 非空。禁止 MockRuntime 喂字节。

mod support;

use std::sync::Arc;
use std::time::Instant;

use muxterm::test_support::core::activity::attention::signal::AttentionSignal;
use muxterm::test_support::core::activity::attention::state::PaneStatus;
use muxterm::test_support::core::protocol::layout::{LayoutNode, SplitDir};
use muxterm::test_support::core::protocol::state::{
    PaneAgentSessionKind, PaneAgentStatus, StateChange,
};
use muxterm::test_support::core::protocol::task::Task;
use muxterm::test_support::core::protocol::WorkspaceId;
use muxterm::test_support::core::runtime::herdr::session::{HerdrAgentStatus, HerdrSession};
use muxterm::test_support::core::runtime::herdr::HerdrRuntime;
use muxterm::test_support::core::workspace::Workspace;
use support::herdr_test_support::{
    herdr_available, seed_herdr_viewport, IsolatedHerdr, TempAgentCommand,
};

/// 与 SSH 契约同量级（15s）。
const HERDR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// 真实 named session：分隔条拖动提交必须写到 Herdr 自己的布局里。
///
/// 前端只按自己的比例画预览，一旦切 tab 回来就会丢掉这个预览；如果 Core
/// 没把新比例交给 Herdr，用户看到的就是「拖好了，切走再回来又变回去」。
#[test]
fn herdr_pane_axis_resize_persists_in_the_server_layout() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }
    let herdr = IsolatedHerdr::start("axis-resize");
    let (workspace_id, tab_id, first) = herdr.create_workspace("/tmp", "mux-axis-resize");
    let second = herdr.split_pane(&first, "right");
    herdr.paint_until_token(&first, "HERDR_RESIZE_SURFACE");
    herdr.paint_until_token(&second, "HERDR_RESIZE_SURFACE");
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let runtime = HerdrRuntime::new(Arc::clone(&session), &workspace_id);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &workspace_id),
        "herdr-axis-resize".to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("attach named Herdr");
    seed_herdr_viewport(&mut workspace, 60, 40).expect("seed viewport");

    let deadline = Instant::now() + HERDR_TIMEOUT;
    let mut first_pane = None;
    while Instant::now() < deadline && first_pane.is_none() {
        workspace.refresh();
        first_pane = workspace
            .state()
            .layout(&workspace.state().tabs()[0].id)
            .filter(|layout| layout.tree.leaves().len() == 2)
            .and_then(|layout| layout.tree.leaves().first().copied());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let first_pane = first_pane.expect("two-leaf layout");
    let split = |session: &HerdrSession| {
        session
            .pane_layout(&first)
            .expect("server pane layout")
            .splits
            .first()
            .cloned()
            .expect("root split")
    };
    let before = split(&session);
    assert!(
        (before.ratio - 0.5).abs() < 0.02,
        "夹具必须从左右各半开始：{}",
        before.ratio
    );

    // 首子树 120 格里要 90 格 → 比例约 0.756（Herdr 扣掉 1 格分隔列）。
    workspace
        .execute(Task::ResizePaneAxis {
            target: first_pane,
            dir: SplitDir::Horizontal,
            size: 90,
        })
        .expect("resize task");
    // 写回在后台 worker 执行，不能假设刚入队就已经落到服务端。
    let deadline = Instant::now() + HERDR_TIMEOUT;
    let mut after = split(&session);
    while Instant::now() < deadline {
        workspace.refresh();
        after = split(&session);
        if (after.ratio - 0.756).abs() < 0.02 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        (after.ratio - 0.756).abs() < 0.02,
        "分隔条提交必须写进 Herdr 布局：{}",
        after.ratio
    );
    let _ = tab_id;

    // 切到新 tab 再回来：服务端比例没变，Core 投影也不能回退成 500/500。
    let active = workspace.state().active_tab().map(|tab| tab.id);
    workspace
        .execute(Task::NewTab {
            name: None,
            command: None,
            workdir: None,
        })
        .expect("new tab while resized");
    if let Some(active) = active {
        workspace
            .execute(Task::SwitchTab { target: active })
            .expect("switch back");
    }
    let deadline = Instant::now() + HERDR_TIMEOUT;
    let mut last_tree = None;
    let mut kept_ratio = None;
    while Instant::now() < deadline {
        workspace.refresh();
        if let Some(layout) = workspace.state().layout(&workspace.state().tabs()[0].id) {
            last_tree = Some(layout.tree.clone());
            if let LayoutNode::Split { ratio, dir, .. } = &layout.tree {
                if *dir == SplitDir::Horizontal && (*ratio as i32 - 756).abs() <= 20 {
                    kept_ratio = Some(*ratio);
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        kept_ratio.is_some(),
        "切 tab 回来比例不能回退：{last_tree:?}"
    );
}

/// Real named-session regression: a pane zoom task must reach Herdr itself.
/// A frontend-only layout projection leaves the server split at its old size.
#[test]
fn herdr_toggle_pane_fullscreen_updates_server_layout() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }
    let herdr = IsolatedHerdr::start("zoom-task");
    let (workspace_id, tab_id, first) = herdr.create_workspace("/tmp", "mux-zoom-task");
    let second = herdr.split_pane(&first, "right");
    let token = "HERDR_ZOOM_SURFACE_TOKEN";
    herdr.paint_until_token(&first, token);
    herdr.paint_until_token(&second, token);
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let runtime = HerdrRuntime::new(Arc::clone(&session), &workspace_id);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &workspace_id),
        "herdr-zoom-task".to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("attach named Herdr");
    seed_herdr_viewport(&mut workspace, 60, 40).expect("seed split pane viewport");
    let pane = workspace.state().active_pane().expect("active pane").id;
    let mut initial_frame = false;
    let deadline = Instant::now() + HERDR_TIMEOUT;
    while Instant::now() < deadline {
        initial_frame |= workspace.refresh().iter().any(|event| {
            matches!(event, StateChange::PaneFrame { pane: id, data }
                if *id == pane && !data.is_empty())
        });
        if initial_frame {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        initial_frame,
        "split pane must deliver its initial full frame"
    );
    assert!(
        !workspace.search_workspace(token).is_empty(),
        "initial screen token must reach Core"
    );
    let tab = workspace.state().tabs()[0].id;
    assert_eq!(
        workspace
            .state()
            .layout(&tab)
            .expect("split layout")
            .tree
            .leaves()
            .len(),
        2
    );
    let server_zoomed = || {
        session
            .snapshot()
            .expect("Herdr snapshot")
            .layouts
            .into_iter()
            .find(|layout| layout.tab_id == tab_id)
            .expect("zoom tab layout")
            .zoomed
    };
    assert!(!server_zoomed(), "fixture must start unzoomed");
    workspace
        .execute(Task::TogglePaneFullscreen { target: pane })
        .expect("zoom task");
    assert!(server_zoomed(), "Core zoom task must zoom the Herdr tab");
    workspace
        .execute(Task::ResizePane {
            target: pane,
            cols: 120,
            rows: 40,
        })
        .expect("resize zoomed pane");
    let mut zoom_frame = false;
    let deadline = Instant::now() + HERDR_TIMEOUT;
    while Instant::now() < deadline {
        zoom_frame |= workspace.refresh().iter().any(|event| {
            matches!(event, StateChange::PaneFrame { pane: id, data }
                if *id == pane && !data.is_empty())
        });
        if workspace
            .state()
            .layout(&tab)
            .is_some_and(|layout| layout.tree.leaves().len() == 1)
            && zoom_frame
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        workspace
            .state()
            .layout(&tab)
            .expect("zoomed product layout")
            .tree
            .leaves()
            .len(),
        1,
        "Core layout must expose only the zoomed leaf"
    );
    assert!(zoom_frame, "zoom resize must deliver a nonblank full frame");
    workspace
        .execute(Task::TogglePaneFullscreen { target: pane })
        .expect("restore task");
    assert!(
        !server_zoomed(),
        "second Core zoom task must restore the split"
    );
    let deadline = Instant::now() + HERDR_TIMEOUT;
    while Instant::now() < deadline {
        let _ = workspace.refresh();
        if workspace
            .state()
            .layout(&tab)
            .is_some_and(|layout| layout.tree.leaves().len() == 2)
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        workspace
            .state()
            .layout(&tab)
            .expect("restored product layout")
            .tree
            .leaves()
            .len(),
        2,
        "Core layout must restore both leaves"
    );
    rt.block_on(workspace.shutdown())
        .expect("named Herdr shutdown");
}

/// Moving focus with bracket navigation while zoomed must keep the destination
/// pane visible on the server and in the product layout.
#[test]
fn herdr_switch_pane_moves_zoom_to_destination() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }
    let herdr = IsolatedHerdr::start("zoom-focus");
    let (workspace_id, tab_id, first) = herdr.create_workspace("/tmp", "mux-zoom-focus");
    let second = herdr.split_pane(&first, "right");
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let runtime = HerdrRuntime::new(Arc::clone(&session), &workspace_id);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &workspace_id),
        "herdr-zoom-focus".to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("attach named Herdr");
    let active = workspace.state().active_pane().expect("active pane").id;
    let tab = workspace.state().tabs()[0].id;
    let destination = workspace
        .state()
        .panes(&tab)
        .iter()
        .find(|candidate| candidate.id != active)
        .expect("other pane")
        .id;
    let focused_source = session.snapshot().expect("source snapshot").focused_pane_id;
    let destination_source = if focused_source.as_deref() == Some(first.as_str()) {
        &second
    } else {
        &first
    };
    workspace
        .execute(Task::TogglePaneFullscreen { target: active })
        .expect("zoom active pane");
    workspace
        .execute(Task::SwitchPane {
            target: destination,
        })
        .expect("switch while zoomed");
    let deadline = Instant::now() + std::time::Duration::from_secs(3);
    let server_layout = loop {
        let _ = workspace.refresh();
        let layout = session
            .snapshot()
            .expect("server layout")
            .layouts
            .into_iter()
            .find(|layout| layout.tab_id == tab_id)
            .expect("tab layout");
        if layout.focused_pane_id == *destination_source || Instant::now() >= deadline {
            break layout;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(server_layout.zoomed, "server must keep destination zoomed");
    assert_eq!(server_layout.focused_pane_id, *destination_source);
    let deadline = Instant::now() + HERDR_TIMEOUT;
    while Instant::now() < deadline {
        let _ = workspace.refresh();
        if workspace
            .state()
            .layout(&tab)
            .is_some_and(|layout| layout.tree.leaves() == vec![destination])
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        workspace
            .state()
            .layout(&tab)
            .expect("zoom layout")
            .tree
            .leaves(),
        vec![destination]
    );
    rt.block_on(workspace.shutdown())
        .expect("named Herdr shutdown");
}

/// 夹具先涂 token 再 attach：PaneBuf 必须能搜到（直播走 observe 流，
/// 不是 MockRuntime 喂字节）。
#[test]
fn herdr_attach_preexist_token_reaches_workspace() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }
    let herdr = IsolatedHerdr::start("feat");
    // 推进到真实 dogfood 已出现的 pP/pQ/pR，再在同一 tab 造三 pane。
    // 旧实现把所有字母后缀都映射成 PaneId(0)，导致 L0:L0 与 GTK critical。
    let (ws, _tab, [pane_p, pane_q, pane_r]) = herdr.create_alpha_split_workspace("/tmp", "mux-h2");
    let seed_tokens = [
        "HERDR_LIVE_feat_p",
        "HERDR_LIVE_feat_q",
        "HERDR_LIVE_feat_r",
    ];
    for (pane, token) in [
        (pane_p.as_str(), seed_tokens[0]),
        (pane_q.as_str(), seed_tokens[1]),
        (pane_r.as_str(), seed_tokens[2]),
    ] {
        herdr.paint_until_token(pane, token);
    }

    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let runtime = HerdrRuntime::new(session, &ws);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &ws),
        herdr.name().to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("Herdr attach 失败（隔离 named session）");

    let tab = workspace.state().tabs()[0].id;
    let leaves = workspace
        .state()
        .layout(&tab)
        .expect("三 pane tab 必须有 layout")
        .tree
        .leaves();
    let unique: std::collections::HashSet<_> = leaves.iter().copied().collect();
    assert_eq!(
        leaves.len(),
        3,
        "真实 Herdr layout 必须保留三个 leaf: {leaves:?}"
    );
    assert_eq!(
        unique.len(),
        3,
        "pP/pQ/pR 必须映射到三个唯一产品 PaneId，禁止 L0:L0: {leaves:?}"
    );
    assert!(
        leaves.iter().all(|pane| pane.0 != 0),
        "合法 public id 不得映射成 PaneId(0): {leaves:?}"
    );
    match &workspace
        .state()
        .layout(&tab)
        .expect("三 pane tab 必须有 layout")
        .tree
    {
        LayoutNode::Split {
            dir: SplitDir::Horizontal,
            first,
            second,
            ..
        } => {
            assert!(
                matches!(
                    first.as_ref(),
                    LayoutNode::Split {
                        dir: SplitDir::Vertical,
                        ..
                    }
                ),
                "pP 先向右、再向下分割应保留 H(V(pP,pR),pQ)，实际 first={first:?}"
            );
            assert!(
                matches!(second.as_ref(), LayoutNode::Leaf(_)),
                "右侧 pQ 应是 leaf，实际 second={second:?}"
            );
        }
        tree => panic!("right + down 应还原嵌套 H(V(...),...)，实际 {tree:?}"),
    }

    let deadline = Instant::now() + HERDR_TIMEOUT;
    while Instant::now() < deadline {
        let _ = workspace.refresh();
        if seed_tokens
            .iter()
            .all(|token| !workspace.search_workspace(token).is_empty())
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for token in seed_tokens {
        assert!(
            !workspace.search_workspace(token).is_empty(),
            "三个真实 pane 的 attach 快照都必须保留，缺 {token}"
        );
    }
    rt.block_on(workspace.shutdown())
        .expect("Herdr attach contract shutdown 应成功");
}

/// 两 pane `down` 是用户本次回归的最小复现：snapshot 的 split 方向、ratio、
/// 每个 pane rect 和输出归属都必须完整进入 Muxterm 产品模型。
#[test]
fn herdr_down_split_preserves_vertical_tree_rects_and_output_isolation() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }

    let herdr = IsolatedHerdr::start("layout-down");
    let (ws, herdr_tab, top_pane) = herdr.create_workspace("/tmp", "mux-layout-down");
    let bottom_pane = herdr.split_pane(&top_pane, "down");
    let top_token = "HERDR_LAYOUT_TOP_ONLY";
    let bottom_token = "HERDR_LAYOUT_BOTTOM_ONLY";
    // 新 pane 的 shell 可能在 split 返回后尚未 ready；等待服务端 recent
    // snapshot 确认 token，避免本地快速 runner 与 CI 慢 runner 的时序差异。
    herdr.paint_until_token(&top_pane, top_token);
    herdr.paint_until_token(&bottom_pane, bottom_token);

    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let snapshot = session.snapshot().expect("应读取真实 Herdr snapshot");
    let source_layout = snapshot
        .layouts
        .iter()
        .find(|layout| layout.tab_id == herdr_tab)
        .expect("snapshot 应含 down split layout");
    assert_eq!(source_layout.panes.len(), 2);

    let runtime = HerdrRuntime::new(Arc::clone(&session), &ws);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &ws),
        "herdr-layout-down".to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("Herdr down split attach 应成功");

    let tab = workspace.state().tabs()[0].id;
    let (top, bottom, ratio) = match &workspace
        .state()
        .layout(&tab)
        .expect("down split 必须有 layout")
        .tree
    {
        LayoutNode::Split {
            dir: SplitDir::Vertical,
            ratio,
            first,
            second,
        } => match (first.as_ref(), second.as_ref()) {
            (LayoutNode::Leaf(top), LayoutNode::Leaf(bottom)) => (*top, *bottom, *ratio),
            pair => panic!("两 pane down split 的两个 child 都应是 leaf，实际 {pair:?}"),
        },
        tree => panic!("Herdr down split 必须还原为 Vertical，实际 {tree:?}"),
    };
    assert!(
        (450..=550).contains(&ratio),
        "默认 down split ratio 应接近一半，实际 {ratio}"
    );

    let pane_infos = workspace.state().panes(&tab);
    let top_info = pane_infos
        .iter()
        .find(|pane| pane.id == top)
        .expect("缺上 pane");
    let bottom_info = pane_infos
        .iter()
        .find(|pane| pane.id == bottom)
        .expect("缺下 pane");
    assert!(
        top_info.rows < source_layout.area.height && bottom_info.rows < source_layout.area.height,
        "上下 pane 必须使用各自 rect 高度，不能都继承 tab 整体 {} 行；实际 top={} bottom={}",
        source_layout.area.height,
        top_info.rows,
        bottom_info.rows
    );
    assert!(
        top_info.cols <= source_layout.area.width && bottom_info.cols <= source_layout.area.width,
        "pane cols 不得超过 layout 整体宽度 {}；实际 top={} bottom={}",
        source_layout.area.width,
        top_info.cols,
        bottom_info.cols
    );
    let mut expected_sizes = source_layout
        .panes
        .iter()
        .map(|pane| (pane.rect.width, pane.rect.height))
        .collect::<Vec<_>>();
    expected_sizes.sort_unstable();
    let mut actual_sizes = pane_infos
        .iter()
        .map(|pane| (pane.cols, pane.rows))
        .collect::<Vec<_>>();
    actual_sizes.sort_unstable();
    assert_eq!(
        actual_sizes, expected_sizes,
        "PaneInfo cols/rows 必须逐 pane 等于 Herdr panes[].rect"
    );

    let deadline = Instant::now() + HERDR_TIMEOUT;
    while Instant::now() < deadline {
        let _ = workspace.refresh();
        let top_output = workspace.state().pane_output(&top).unwrap_or_default();
        let bottom_output = workspace.state().pane_output(&bottom).unwrap_or_default();
        if String::from_utf8_lossy(top_output).contains(top_token)
            && String::from_utf8_lossy(bottom_output).contains(bottom_token)
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let top_output =
        String::from_utf8_lossy(workspace.state().pane_output(&top).unwrap_or_default());
    let bottom_output =
        String::from_utf8_lossy(workspace.state().pane_output(&bottom).unwrap_or_default());
    assert!(top_output.contains(top_token), "上 pane 缺自己的 token");
    assert!(
        !top_output.contains(bottom_token),
        "下 pane 数据不得串到上 pane: {top_output:?}"
    );
    assert!(
        bottom_output.contains(bottom_token),
        "下 pane 缺自己的 token"
    );
    assert!(
        !bottom_output.contains(top_token),
        "上 pane 数据不得串到下 pane: {bottom_output:?}"
    );

    rt.block_on(workspace.shutdown())
        .expect("Herdr layout contract shutdown 应成功");
}

/// Muxterm 自己发起的 down split 不能只把请求参数发对；响应落入本地状态时
/// 也必须保留 Vertical。旧实现请求 `down` 后仍硬编码 Horizontal。
#[test]
fn herdr_runtime_split_pane_down_updates_vertical_layout() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }

    let herdr = IsolatedHerdr::start("task-split-down");
    let (ws, _tab, _pane) = herdr.create_workspace("/tmp", "mux-task-split-down");
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let runtime = HerdrRuntime::new(session, &ws);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &ws),
        "herdr-task-split-down".to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("Herdr 单 pane attach 应成功");

    let target = workspace
        .state()
        .active_pane()
        .expect("应有 active pane")
        .id;
    // W5：mutation 异步收敛（Accepted → MutationSettled），不能同步断言拓扑。
    let outcome = workspace
        .execute(Task::SplitPane {
            target: Some(target),
            dir: SplitDir::Vertical,
            command: None,
            workdir: None,
        })
        .expect("Herdr down SplitPane 应成功");
    let operation_id = match outcome {
        muxterm::test_support::core::protocol::task::TaskOutcome::Accepted { operation_id } => {
            operation_id
        }
        other => panic!("SplitPane 必须 Accepted，实际 {other:?}"),
    };

    // 等唯一 MutationSettled(Completed) + 快照收敛出 Vertical 布局。
    let deadline = Instant::now() + HERDR_TIMEOUT;
    let mut settled = false;
    while Instant::now() < deadline {
        for event in workspace.take_events() {
            if let StateChange::MutationSettled {
                operation_id: settled_id,
                result,
                ..
            } = event
            {
                assert_eq!(settled_id, operation_id, "settlement operation 不匹配");
                assert_eq!(
                    result,
                    muxterm::test_support::core::protocol::state::MutationResult::Completed,
                    "SplitPane 必须 Completed"
                );
                settled = true;
            }
        }
        let _ = workspace.refresh();
        let tab = workspace.state().tabs()[0].id;
        if settled
            && matches!(
                workspace.state().layout(&tab).map(|layout| &layout.tree),
                Some(LayoutNode::Split {
                    dir: SplitDir::Vertical,
                    ..
                })
            )
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    let tab = workspace.state().tabs()[0].id;
    assert!(
        matches!(
            workspace.state().layout(&tab).map(|layout| &layout.tree),
            Some(LayoutNode::Split {
                dir: SplitDir::Vertical,
                ..
            })
        ),
        "Task::SplitPane down 后本地 LayoutNode 也必须是 Vertical，实际 {:?}",
        workspace.state().layout(&tab).map(|layout| &layout.tree)
    );

    rt.block_on(workspace.shutdown())
        .expect("Herdr task split shutdown 应成功");
}

/// 服务端全局焦点停在别的 workspace 时，SplitPane 仍必须切到目标 workspace
/// 的目标 pane。旧 wire 参数用了 `pane_id`（Herdr API 只认 `workspace_id` +
/// `target_pane_id`），服务端找不到目标就退回全局焦点 pane，导致在 2 号
/// workspace 按 Cmd-D 却把新 pane 建到另一个 workspace。
#[test]
fn herdr_split_pane_targets_its_own_workspace_not_server_focus() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }

    let herdr = IsolatedHerdr::start("split-workspace-target");
    let (focused_ws, _focused_tab, focused_pane) =
        herdr.create_workspace("/tmp", "mux-split-focus-other");
    let (target_ws, _target_tab, target_pane) = herdr.create_workspace("/tmp", "mux-split-target");
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    session
        .call(
            "workspace.focus",
            serde_json::json!({ "workspace_id": &focused_ws }),
        )
        .expect("把 Herdr 全局焦点放回另一个 workspace");
    assert_eq!(
        session.snapshot().expect("snapshot").focused_workspace_id,
        Some(focused_ws.clone()),
        "前置条件：服务端全局焦点在另一个 workspace"
    );

    let runtime = HerdrRuntime::new(Arc::clone(&session), &target_ws);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &target_ws),
        "herdr-split-workspace-target".to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("attach 目标 Herdr workspace");

    let target = workspace
        .state()
        .active_pane()
        .expect("目标 workspace 应有 active pane")
        .id;
    let outcome = workspace
        .execute(Task::SplitPane {
            target: Some(target),
            dir: SplitDir::Horizontal,
            command: None,
            workdir: None,
        })
        .expect("SplitPane 入队");
    match outcome {
        muxterm::test_support::core::protocol::task::TaskOutcome::Accepted { .. } => {}
        other => panic!("SplitPane 必须 Accepted，实际 {other:?}"),
    };

    let tab = workspace.state().tabs()[0].id;
    let deadline = Instant::now() + HERDR_TIMEOUT;
    let mut target_layout = None;
    while Instant::now() < deadline {
        let _ = workspace.refresh();
        let local_split = matches!(
            workspace.state().layout(&tab).map(|layout| &layout.tree),
            Some(LayoutNode::Split {
                dir: SplitDir::Horizontal,
                ..
            })
        );
        let layout = session.pane_layout(&target_pane).ok();
        if local_split
            && layout
                .as_ref()
                .is_some_and(|layout| layout.panes.len() == 2)
        {
            target_layout = layout;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let target_layout = target_layout.unwrap_or_else(|| {
        panic!(
            "SplitPane 必须落在目标 workspace 且反映到本地布局; target={:?}; focused={:?}; local={:?}",
            session.pane_layout(&target_pane).map(|layout| layout.panes),
            session.pane_layout(&focused_pane).map(|layout| layout.panes),
            workspace.state().layout(&tab).map(|layout| &layout.tree),
        )
    });
    assert_eq!(
        target_layout.panes.len(),
        2,
        "新 pane 必须落在目标 workspace 的 layout 里"
    );
    assert!(
        target_layout
            .panes
            .iter()
            .all(|pane| pane.pane_id.starts_with(&format!("{target_ws}:"))),
        "目标 layout 不得混入其他 workspace 的 pane: {:?}",
        target_layout.panes
    );
    let focused_layout = session
        .pane_layout(&focused_pane)
        .expect("焦点 workspace tab layout");
    assert_eq!(
        focused_layout.panes.len(),
        1,
        "服务端焦点 workspace 不应被误切分: {:?}",
        focused_layout.panes
    );

    rt.block_on(workspace.shutdown())
        .expect("Herdr task split shutdown 应成功");
}

/// 本地 Herdr 单 pane 输入契约：模拟 VTE 每次 commit 一个字符，最后单独
/// commit Enter。bracketed-paste 开启时，`pane.send_input` 会把 Enter 当作
/// 粘贴内容；只有 WriteRaw 走 `pane.send_text` 才会真的提交命令。
#[test]
fn herdr_local_write_raw_executes_echo_command() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }

    let herdr = IsolatedHerdr::start("input-local");
    let (ws, _tab, pane) = herdr.create_workspace("/tmp", "mux-input-local");
    let ready_command = "echo HERDR_READY_\"LOCAL\"";
    let ready_token = "HERDR_READY_LOCAL";
    assert!(!ready_command.contains(ready_token));
    herdr.paint(&pane, ready_command);

    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let runtime = HerdrRuntime::new(session, &ws);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &ws),
        "local-herdr-input".to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("本地 Herdr Runtime connect 应成功");
    // 无 GUI：显式模拟前端 viewport，否则该 pane 的流永远不会启动。
    seed_herdr_viewport(&mut workspace, 120, 40).expect("种子 viewport");

    let ready_deadline = Instant::now() + HERDR_TIMEOUT;
    let mut live_frame_pane = None;
    while Instant::now() < ready_deadline {
        let events = workspace.refresh();
        live_frame_pane = events
            .iter()
            .find_map(|event| match event {
                StateChange::PaneFrame { pane, .. } => Some(*pane),
                _ => None,
            })
            .or(live_frame_pane);
        if !workspace.search_workspace(ready_token).is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        !workspace.search_workspace(ready_token).is_empty(),
        "本地 Herdr shell 必须先完成 ready echo"
    );
    let active = workspace
        .state()
        .active_pane()
        .expect("本地 Herdr 应有 active pane")
        .id;
    // `pane.read`/Index seed can satisfy the ready-token assertion before the
    // asynchronous control stream has completed its first full frame.  Wait
    // for that real stream event so the following VTE-style per-byte commits
    // exercise a live control path rather than racing startup on slow CI.
    let mut saw_live_frame = live_frame_pane == Some(active);
    if !saw_live_frame {
        let frame_deadline = Instant::now() + HERDR_TIMEOUT;
        while Instant::now() < frame_deadline {
            let events = workspace.refresh();
            if events.iter().any(|event| {
                matches!(
                    event,
                    StateChange::PaneFrame { pane, .. } if *pane == active
                )
            }) {
                saw_live_frame = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    assert!(
        saw_live_frame,
        "本地 Herdr active pane 必须先收到 control stream full frame"
    );
    let command = "echo HERDR_EXEC_\"LOCALCORE\"";
    let output_token = "HERDR_EXEC_LOCALCORE";
    assert!(!command.contains(output_token));
    assert!(workspace.search_workspace(output_token).is_empty());
    for byte in command.bytes().chain(std::iter::once(b'\r')) {
        workspace
            .execute(Task::WriteRaw {
                target: active,
                data: vec![byte],
            })
            .expect("本地 Herdr 逐字 WriteRaw 应成功");
    }

    let deadline = Instant::now() + HERDR_TIMEOUT;
    while Instant::now() < deadline {
        let _ = workspace.refresh();
        if !workspace.search_workspace(output_token).is_empty() {
            let _ = rt.block_on(workspace.shutdown());
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let pane_output = workspace
        .state()
        .pane_output(&active)
        .map(|bytes| String::from_utf8_lossy(bytes).to_string())
        .unwrap_or_default();
    let _ = rt.block_on(workspace.shutdown());
    panic!(
        "本地 Herdr 逐字输入 + Enter 必须执行 echo。token={output_token} output={pane_output:?}"
    );
}

/// Herdr 的 agent snapshot 与订阅事件必须先在 Runtime 层翻译成统一的
/// PaneAgent/Attention 语义，再由 Workspace 缓存和转交；上层不能解析
/// `pane.agent_status_changed` 或 Herdr public pane id。
#[test]
fn herdr_agent_snapshot_and_transitions_reach_workspace_with_full_metadata() {
    if !herdr_available() {
        eprintln!("skip: 无 herdr 二进制");
        return;
    }

    let agent_command = TempAgentCommand::pi("events");
    let herdr = IsolatedHerdr::start("agent-events");
    let (ws, _tab, herdr_pane) = herdr.create_workspace(
        agent_command
            .cwd()
            .to_str()
            .expect("临时 agent cwd 不是 UTF-8"),
        "mux-agent-events",
    );
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    // `herdr:pi` is a protocol-defined full-lifecycle authority. Sources such
    // as `herdr:codex` report session identity only and therefore cannot drive
    // this real working -> blocked transition fixture.
    let source = "herdr:pi";
    let agent_session_path = agent_command.cwd().join("pi-session.jsonl");
    std::fs::write(&agent_session_path, "{}").expect("创建临时 pi session 失败");

    herdr.paint(&herdr_pane, agent_command.invocation());
    let deadline = Instant::now() + HERDR_TIMEOUT;
    loop {
        let snapshot = session
            .snapshot()
            .expect("等待 pi detection 时读取 snapshot 失败");
        if snapshot
            .agents
            .iter()
            .any(|agent| agent.pane_id == herdr_pane && agent.agent.as_deref() == Some("pi"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Herdr 未识别隔离 pane 里的真实 pi agent: {snapshot:#?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    session
        .call(
            "pane.report_agent_session",
            serde_json::json!({
                "pane_id": herdr_pane,
                "source": source,
                "agent": "pi",
                "seq": 1,
                "agent_session_path": agent_session_path,
                "session_start_source": "startup",
            }),
        )
        .expect("应能报告完整 pi agent session 引用");
    session
        .call(
            "pane.report_agent",
            serde_json::json!({
                "pane_id": herdr_pane,
                "source": source,
                "agent": "pi",
                "state": "working",
                "message": "implementing runtime events",
                "seq": 2,
                "agent_session_path": agent_session_path,
            }),
        )
        .expect("应能在隔离 Herdr pane 上报告 working agent");
    session
        .call(
            "pane.report_metadata",
            serde_json::json!({
                "pane_id": herdr_pane,
                "source": "muxterm-test:display",
                "agent": "pi",
                "applies_to_source": source,
                "title": "Implement runtime events",
                "display_agent": "Pi reviewer",
                "state_labels": {
                    "working": "Implementing",
                    "blocked": "Needs approval"
                },
                "tokens": {
                    "phase": "tests",
                    "context": "73%"
                },
                "seq": 1,
            }),
        )
        .expect("应能报告完整 agent display metadata");

    let runtime = HerdrRuntime::new(Arc::clone(&session), &ws);
    let mut workspace = Workspace::new(
        WorkspaceId::new("local", None, herdr.name(), "herdr", &ws),
        "herdr-agent-events".to_string(),
        Box::new(runtime),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio");
    rt.block_on(workspace.connect())
        .expect("Herdr agent Runtime connect 应成功");

    let pane = workspace
        .state()
        .active_pane()
        .expect("agent workspace 应有 active pane")
        .id;
    let initial_events = workspace.take_events();
    assert!(
        initial_events.iter().any(|event| matches!(
            event,
            StateChange::PaneAgentChanged {
                pane: event_pane,
                agent: Some(agent),
                initial: true,
            } if *event_pane == pane && agent.status == PaneAgentStatus::Working
        )),
        "initial agent event missing: {initial_events:#?}"
    );
    let agent = workspace
        .pane_agent(pane)
        .expect("Workspace 应缓存 agent 快照");
    assert_eq!(agent.kind.as_deref(), Some("pi"));
    assert_eq!(agent.title.as_deref(), Some("Implement runtime events"));
    assert_eq!(agent.display_name.as_deref(), Some("Pi reviewer"));
    assert_eq!(
        agent.state_labels.get("blocked").map(String::as_str),
        Some("Needs approval")
    );
    assert_eq!(agent.tokens.get("phase").map(String::as_str), Some("tests"));
    let agent_session = agent
        .session
        .as_ref()
        .expect("完整快照应保留 agent session");
    assert_eq!(agent_session.kind, PaneAgentSessionKind::Path);
    assert_eq!(agent_session.value, agent_session_path.to_string_lossy());
    assert!(workspace.take_attention_signals(pane).iter().any(|signal| {
        matches!(
            signal,
            AttentionSignal::AuthoritativeStatus {
                status: PaneStatus::Working,
                initial: true,
            }
        )
    }));

    session
        .call(
            "pane.report_agent",
            serde_json::json!({
                "pane_id": herdr_pane,
                "source": source,
                "agent": "pi",
                "state": "blocked",
                "message": "approve the command",
                "seq": 3,
                "agent_session_path": agent_session_path,
            }),
        )
        .expect("应能报告 blocked transition");
    let direct_snapshot = session
        .snapshot()
        .expect("blocked 后应能读取 Herdr snapshot");
    assert!(
        direct_snapshot.agents.iter().any(|agent| {
            agent.pane_id == herdr_pane && agent.agent_status == HerdrAgentStatus::Blocked
        }),
        "Herdr fixture itself did not reach blocked: {direct_snapshot:#?}"
    );

    let deadline = Instant::now() + HERDR_TIMEOUT;
    let mut blocked_event = false;
    while Instant::now() < deadline {
        let events = workspace.refresh();
        blocked_event |= events.iter().any(|event| {
            matches!(
                event,
                StateChange::PaneAgentChanged {
                    pane: event_pane,
                    agent: Some(agent),
                    initial: false,
                } if *event_pane == pane && agent.status == PaneAgentStatus::Blocked
            )
        });
        if blocked_event {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        blocked_event,
        "真实 Herdr blocked 事件必须进入统一 StateChange"
    );
    assert_eq!(
        workspace.pane_agent(pane).map(|agent| agent.status),
        Some(PaneAgentStatus::Blocked)
    );
    assert!(workspace.take_attention_signals(pane).iter().any(|signal| {
        matches!(
            signal,
            AttentionSignal::AuthoritativeStatus {
                status: PaneStatus::Blocked,
                initial: false,
            }
        )
    }));

    session
        .call(
            "pane.release_agent",
            serde_json::json!({
                "pane_id": herdr_pane,
                "source": source,
                "agent": "pi",
                "seq": 4,
            }),
        )
        .expect("应能释放测试 agent authority");
    session
        .pane_send_keys(&herdr_pane, &["ctrl+c".to_string()])
        .expect("应能停止隔离 pi agent");
    let deadline = Instant::now() + HERDR_TIMEOUT;
    let mut released = false;
    while Instant::now() < deadline {
        let events = workspace.refresh();
        released |= events.iter().any(|event| {
            matches!(
                event,
                StateChange::PaneAgentChanged {
                    pane: event_pane,
                    agent: None,
                    initial: false,
                } if *event_pane == pane
            )
        });
        if released {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        released,
        "agent release 必须清除 Workspace 的 pane agent: workspace={:?} herdr={:#?}",
        workspace.pane_agent(pane),
        session
            .snapshot()
            .expect("release 后应能读取 Herdr snapshot")
    );
    assert!(workspace.pane_agent(pane).is_none());
    assert!(workspace
        .take_attention_signals(pane)
        .iter()
        .any(|signal| matches!(signal, AttentionSignal::ClearAuthoritativeStatus)));

    rt.block_on(workspace.shutdown())
        .expect("Herdr agent contract shutdown 应成功");
}
