//! Linux title bar, Alt+P, and workspace sidebar e2e.

#![cfg(feature = "gtk")]

mod support;

use std::process::Command;

use gtk4::gdk;
use gtk4::prelude::*;
use gtk4::{Paned, Revealer, ToggleButton, Widget};

use muxterm::test_support::core::config::Config;
use muxterm::test_support::core::workspace::WorkspaceSpec;
use muxterm::test_support::frontend::linux::window::AppWindow;
use muxterm::test_support::frontend::utils::corebridge::ClientAttentionStatus;

use support::linux_gtk::*;
use support::tmux_test_support::{
    create_session, list_pane_ids, send_keys_line, tmux_available, tmux_ok, wait_for,
    TmuxServerGuard,
};

fn count_widget_names(root: &impl IsA<Widget>, prefix: &str) -> usize {
    let root = root.as_ref();
    let mut n = usize::from(root.widget_name().starts_with(prefix));
    let mut child = root.first_child();
    while let Some(c) = child {
        n += count_widget_names(&c, prefix);
        child = c.next_sibling();
    }
    n
}

fn find_by_css_class(root: &impl IsA<Widget>, class: &str) -> Option<Widget> {
    let root = root.as_ref();
    if root.has_css_class(class) {
        return Some(root.clone());
    }
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Some(found) = find_by_css_class(&widget, class) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn widget_owns_window_focus(win: &gtk4::Window, widget: &impl IsA<Widget>) -> bool {
    let widget = widget.as_ref();
    gtk4::prelude::GtkWindowExt::focus(win).is_some_and(|focused| {
        focused == *widget || gtk4::prelude::WidgetExt::is_ancestor(&focused, widget)
    })
}

fn entry_owns_window_focus(win: &gtk4::Window, entry: &gtk4::Entry) -> bool {
    widget_owns_window_focus(win, entry)
}

fn pane_current_command(socket: &str, target: &str) -> String {
    let output = Command::new("tmux")
        .args([
            "-L",
            socket,
            "display-message",
            "-p",
            "-t",
            target,
            "#{pane_current_command}",
        ])
        .output()
        .expect("query isolated tmux pane command");
    assert!(
        output.status.success(),
        "query isolated tmux pane command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// GTK/VTE teardown cannot safely destroy two AppWindow instances in one
/// process on the Xvfb runner. Keep each scenario in its own child process.
fn enter_isolated(test_name: &'static str) -> bool {
    if skip_no_display() {
        return false;
    }
    if std::env::var_os("MUXTERM_TITLEBAR_CHILD").is_none() {
        let executable = std::env::current_exe().expect("current test executable");
        let status = Command::new(executable)
            .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
            .env("MUXTERM_TITLEBAR_CHILD", "1")
            .status()
            .unwrap_or_else(|error| panic!("spawn GTK titlebar child {test_name}: {error}"));
        assert!(
            status.success(),
            "GTK titlebar child {test_name} exited with {status}"
        );
        return false;
    }
    true
}

#[test]
fn alt_p_panel_escape_restores_terminal_focus() {
    if !enter_isolated("alt_p_panel_escape_restores_terminal_focus") {
        return;
    }
    gtk4::test_synced(|| {
        gtk_test_framework_smoke();
        let app = AppWindow::new(Config::default(), load_theme());
        app.window.present();
        gtk4::test_widget_wait_for_draw(&app.window);

        let ctrl = window_key_controller(&app.window).expect("window key controller");
        simulate_key_press(&ctrl, gdk::Key::p, gdk::ModifierType::ALT_MASK);
        pump_main_loop(100);

        assert!(app.test_panel_open(), "Alt+P must open QuickConnect");
        assert_eq!(app.test_active_panel_tab(), 0, "Alt+P must open Workspaces");

        let entry = find_by_name(&app.window, "muxterm-panel-entry")
            .expect("QuickConnect entry")
            .downcast::<gtk4::Entry>()
            .expect("QuickConnect entry type");
        assert!(
            entry_owns_window_focus(&app.window, &entry),
            "QuickConnect entry must own focus while open"
        );
        let entry_ctrl = window_key_controller(&entry).expect("QuickConnect entry controller");
        simulate_key_press(&entry_ctrl, gdk::Key::Escape, gdk::ModifierType::empty());

        assert!(!app.test_panel_open(), "Escape must close QuickConnect");
        assert!(
            app.test_active_terminal_has_focus(),
            "Escape must synchronously return keyboard focus to the active terminal"
        );
        pump_main_loop(100);
        assert!(
            app.test_active_terminal_has_focus(),
            "active terminal must keep focus after the main loop settles"
        );

        app.shutdown();
        pump_main_loop(100);
    });
}

#[test]
fn title_bar_actions_and_workspace_sidebar() {
    if !enter_isolated("title_bar_actions_and_workspace_sidebar") {
        return;
    }
    gtk4::test_synced(|| {
        gtk_test_framework_smoke();
        let app = AppWindow::new(Config::default(), load_theme());
        // 固定顶层分配，确保拖动 Paned 改的是两列宽度，不是让无窗口管理器的
        // Xvfb 测试窗口按 natural width 自行长大。
        app.window.set_default_size(960, 640);
        app.window.set_resizable(false);
        app.window.present();
        gtk4::test_widget_wait_for_draw(&app.window);

        for name in [
            "muxterm-sidebar-toggle",
            "muxterm-quick-connect-button",
            "muxterm-settings-button",
        ] {
            assert!(
                find_by_name(&app.window, name).is_some(),
                "title bar action {name} must exist"
            );
        }

        let sidebar_toggle = find_by_name(&app.window, "muxterm-sidebar-toggle")
            .expect("sidebar toggle")
            .downcast::<ToggleButton>()
            .expect("sidebar toggle is ToggleButton");
        sidebar_toggle.set_active(true);
        pump_main_loop(100);

        let sidebar = find_by_name(&app.window, "muxterm-sidebar-revealer")
            .expect("sidebar revealer")
            .downcast::<Revealer>()
            .expect("sidebar revealer");
        assert!(
            sidebar.reveals_child(),
            "sidebar toggle must reveal sidebar"
        );
        let workspace_section_toggle =
            find_by_name(&app.window, "muxterm-sidebar-workspaces-toggle")
                .expect("workspace section toggle")
                .downcast::<ToggleButton>()
                .expect("workspace section toggle type");
        let agent_section_toggle = find_by_name(&app.window, "muxterm-sidebar-agents-toggle")
            .expect("agent section toggle")
            .downcast::<ToggleButton>()
            .expect("agent section toggle type");
        let command_section_toggle = find_by_name(&app.window, "muxterm-sidebar-commands-toggle")
            .expect("command section toggle")
            .downcast::<ToggleButton>()
            .expect("command section toggle type");
        let hidden_command_section_toggle =
            find_by_name(&app.window, "muxterm-sidebar-hidden-commands-toggle")
                .expect("hidden command section toggle")
                .downcast::<ToggleButton>()
                .expect("hidden command section toggle type");
        let sections = find_by_name(&app.window, "muxterm-sidebar-sections")
            .expect("vertical sidebar split")
            .downcast::<Paned>()
            .expect("sidebar sections must be a Paned");
        let lower_sections = find_by_name(&app.window, "muxterm-sidebar-lower-sections")
            .expect("agent/command split")
            .downcast::<Paned>()
            .expect("lower sidebar sections must be a Paned");
        let workspace_scroll =
            find_by_name(&app.window, "muxterm-sidebar-scroll").expect("workspace section body");
        let agent_scroll =
            find_by_name(&app.window, "muxterm-sidebar-agent-scroll").expect("agent section body");
        let command_scroll = find_by_name(&app.window, "muxterm-sidebar-command-scroll")
            .expect("command section body");
        let hidden_command_scroll =
            find_by_name(&app.window, "muxterm-sidebar-hidden-command-scroll")
                .expect("hidden command section body");
        assert!(workspace_section_toggle.is_active());
        assert!(agent_section_toggle.is_active());
        assert!(!command_section_toggle.is_active());
        assert!(!hidden_command_section_toggle.is_active());
        assert!(workspace_scroll.is_visible());
        assert!(agent_scroll.is_visible());
        assert!(!command_scroll.is_visible());
        assert!(!hidden_command_scroll.is_visible());
        assert!(
            wait_until_widget(2_000, || {
                workspace_scroll.allocated_height() > 80 && agent_scroll.allocated_height() > 80
            }),
            "default open WORKSPACES/AGENTS lists must have row space; workspace={} agent={} commands={}",
            workspace_scroll.allocated_height(),
            agent_scroll.allocated_height(),
            command_scroll.allocated_height(),
        );

        let workspace_list = find_by_name(&app.window, "muxterm-sidebar-list")
            .expect("workspace list")
            .downcast::<gtk4::ListBox>()
            .expect("workspace list type");
        let first_workspace =
            find_by_name(&app.window, "muxterm-sidebar-shells").expect("fixed Shells row");
        assert!(
            first_workspace.allocated_height() > 0,
            "workspace row widgets must receive height, got {}",
            first_workspace.allocated_height()
        );
        assert!(
            workspace_list.row_at_index(0).is_none(),
            "backing shell must not duplicate S"
        );
        let command_list = find_by_name(&app.window, "muxterm-sidebar-command-list")
            .expect("command list")
            .downcast::<gtk4::ListBox>()
            .expect("command list type");
        let hidden_command_list = find_by_name(&app.window, "muxterm-sidebar-hidden-command-list")
            .expect("hidden command list")
            .downcast::<gtk4::ListBox>()
            .expect("hidden command list type");
        assert!(
            command_list.row_at_index(0).is_none(),
            "idle shells and pane titles must not create command rows"
        );

        command_section_toggle.set_active(false);
        hidden_command_section_toggle.set_active(false);
        pump_main_loop(120);
        assert!(
            lower_sections.height() - lower_sections.position() <= 80,
            "collapsed command headers must stay at bottom: height={} divider={}",
            lower_sections.height(),
            lower_sections.position()
        );
        command_section_toggle.set_active(true);
        pump_main_loop(100);
        let divider = sections.position();
        sections.set_position(divider + 40);
        pump_main_loop(100);
        assert!(
            sections.position() > divider,
            "expanded workspace and activity sections must have an adjustable divider"
        );
        let lower_divider = lower_sections.position();
        lower_sections.set_position(lower_divider + 30);
        pump_main_loop(100);
        assert!(
            lower_sections.position() > lower_divider,
            "expanded Agents and Commands sections must have an adjustable divider"
        );

        agent_section_toggle.set_active(false);
        pump_main_loop(100);
        assert!(workspace_scroll.is_visible());
        assert!(!agent_scroll.is_visible());
        assert!(command_scroll.is_visible());

        workspace_section_toggle.set_active(false);
        pump_main_loop(100);
        assert!(!workspace_scroll.is_visible());
        assert!(!agent_scroll.is_visible());
        assert!(command_scroll.is_visible());
        command_section_toggle.set_active(false);
        pump_main_loop(100);
        assert!(!command_scroll.is_visible());
        assert!(
            !sections.property::<bool>("vexpand"),
            "all collapsed section headers must stack at the top"
        );

        agent_section_toggle.set_active(true);
        pump_main_loop(100);
        assert!(!workspace_scroll.is_visible());
        assert!(agent_scroll.is_visible());
        assert!(!command_scroll.is_visible());
        workspace_section_toggle.set_active(true);
        command_section_toggle.set_active(true);
        pump_main_loop(100);

        let agent_list = find_by_name(&app.window, "muxterm-sidebar-agent-list")
            .expect("agent list")
            .downcast::<gtk4::ListBox>()
            .expect("agent list type");
        app.test_feed_replica(1, b"\x1b]133;B\x07cargo test\x1b]133;C\x07");
        pump_main_loop(100);
        let running_command = command_list
            .row_at_index(0)
            .expect("OSC 133 running command row");
        assert!(
            widget_label_texts(&running_command)
                .iter()
                .any(|label| label == "cargo test"),
            "runtime-neutral OSC command text must reach Commands"
        );
        let command_labels = widget_label_texts(&running_command);
        assert!(
            command_labels.iter().any(|label| {
                let fields = label.split('@').collect::<Vec<_>>();
                fields.len() == 3
                    && !fields[0].trim().is_empty()
                    && fields[1] == "shell"
                    && fields[2] == "local"
            }),
            "command detail must be projectname@runtime@transportname: {command_labels:?}"
        );
        assert!(
            command_labels
                .iter()
                .all(|label| !label.starts_with("(ryzen) ")),
            "pane terminal titles must not be used as command names: {command_labels:?}"
        );
        let command_dot = find_by_name(&running_command, "muxterm-sidebar-command-dot")
            .expect("running command status point");
        assert!(command_dot.has_css_class("working"));

        let hide = find_by_name(&running_command, "muxterm-sidebar-command-hide")
            .expect("command hide action")
            .downcast::<gtk4::Button>()
            .expect("command hide action type");
        hide.emit_clicked();
        pump_main_loop(100);
        assert!(!running_command.is_visible());
        let hidden_command = hidden_command_list
            .row_at_index(0)
            .expect("hidden command row");
        hidden_command_section_toggle.set_active(true);
        pump_main_loop(100);
        assert!(hidden_command_scroll.is_visible());
        assert!(hidden_command.is_visible());
        let show = find_by_name(&hidden_command, "muxterm-sidebar-command-show")
            .expect("command restore action")
            .downcast::<gtk4::Button>()
            .expect("command restore action type");
        show.emit_clicked();
        pump_main_loop(100);
        assert!(running_command.is_visible());
        assert!(!hidden_command.is_visible());
        hidden_command_section_toggle.set_active(false);

        app.test_set_agent_attention(1, "codex", ClientAttentionStatus::Working);
        pump_main_loop(100);
        assert_eq!(
            count_widget_names(&agent_list, "muxterm-sidebar-agent-row"),
            1,
            "all detected agents must appear in the lower section"
        );
        let row = agent_list.row_at_index(0).expect("agent row");
        let dot = find_by_name(&row, "muxterm-sidebar-agent-dot").expect("agent status dot");
        assert!(
            dot.has_css_class("working"),
            "running agent must use the yellow working state"
        );
        assert!(
            command_list.row_at_index(0).is_none(),
            "a pane classified as an agent must not be duplicated under Commands"
        );

        app.test_set_agent_attention(1, "codex", ClientAttentionStatus::Blocked);
        pump_main_loop(100);
        let row = agent_list.row_at_index(0).expect("blocked agent row");
        let dot = find_by_name(&row, "muxterm-sidebar-agent-dot").expect("blocked status dot");
        assert!(
            dot.has_css_class("blocked"),
            "waiting-for-review agent must use the blocked state"
        );
        row.activate();
        pump_main_loop(100);
        let row = agent_list.row_at_index(0).expect("acknowledged agent row");
        let dot = find_by_name(&row, "muxterm-sidebar-agent-dot").expect("blocked stays listed");
        assert!(
            dot.has_css_class("blocked"),
            "blocked agent stays blocked until the runtime clears it"
        );

        app.test_set_agent_attention(1, "codex", ClientAttentionStatus::Done);
        pump_main_loop(100);
        let row = agent_list.row_at_index(0).expect("finished agent row");
        let dot = find_by_name(&row, "muxterm-sidebar-agent-dot").expect("finished status dot");
        assert!(
            dot.has_css_class("done"),
            "finished but unseen agent must be teal done"
        );
        row.activate();
        pump_main_loop(100);
        let row = agent_list
            .row_at_index(0)
            .expect("viewed finished agent row");
        let dot =
            find_by_name(&row, "muxterm-sidebar-agent-dot").expect("viewed done becomes idle");
        assert!(dot.has_css_class("idle"));

        let content = find_by_name(&app.window, "muxterm-content")
            .expect("main split must exist")
            .downcast::<Paned>()
            .expect("main content must be a resizable Paned");
        let sidebar_shell = content
            .start_child()
            .expect("main split must have a sidebar child");
        assert_eq!(
            sidebar_shell.widget_name(),
            "muxterm-sidebar-shell",
            "first content child must be the sidebar"
        );
        let terminal_column = content
            .end_child()
            .expect("main split must have a terminal column");
        assert_eq!(
            terminal_column.widget_name(),
            "muxterm-terminal-column",
            "terminal surface and chrome must share the right column"
        );
        let status = find_by_name(&app.window, "muxterm-status-bar").expect("status bar");
        assert_eq!(
            status.parent().as_ref(),
            Some(&terminal_column),
            "status bar must not span underneath the sidebar"
        );

        let terminal_width = terminal_column.allocated_width();
        assert!(
            terminal_width < 960,
            "terminal must shrink when sidebar is open, got {terminal_width}"
        );
        let divider_width = content
            .allocated_width()
            .saturating_sub(sidebar_shell.allocated_width())
            .saturating_sub(terminal_column.allocated_width());
        assert!(
            divider_width <= 8,
            "sidebar and terminal must be adjacent; divider={divider_width}px"
        );

        let original_terminal_width = terminal_width;
        let original_sidebar_width = sidebar_shell.allocated_width();
        let original_position = content.position();
        content.set_position(original_position + 80);
        pump_main_loop(100);
        assert!(
            sidebar_shell.allocated_width() > original_sidebar_width,
            "dragging the divider must resize the sidebar: position {} -> {}, sidebar {} -> {}, terminal {} -> {}",
            original_position,
            content.position(),
            original_sidebar_width,
            sidebar_shell.allocated_width(),
            original_terminal_width,
            terminal_column.allocated_width(),
        );
        let sidebar_panel = find_by_name(&app.window, "muxterm-sidebar")
            .expect("sidebar panel")
            .downcast::<gtk4::Box>()
            .expect("sidebar panel is Box");
        let terminal = find_by_name(&app.window, "muxterm-sidebar-scroll")
            .and_then(|widget| widget.ancestor(gtk4::Widget::static_type()))
            .expect("sidebar widget has an ancestor");
        let _ = (sidebar_panel, terminal);
        assert_eq!(count_widget_names(&app.window, "muxterm-sidebar-row"), 0);
        let server = TmuxServerGuard::new("sidebar-workspaces");
        create_session(server.socket(), "first", 100, 30);
        create_session(server.socket(), "second", 100, 30);
        app.test_open_spec(WorkspaceSpec::local_tmux(
            Some("first".into()),
            Some(server.socket().into()),
        ));
        pump_main_loop(200);
        let original_workspaces = app.test_workspace_replica_ids();
        let first_workspace_id = app.test_active_workspace_replica_id();
        app.test_open_spec(WorkspaceSpec::local_tmux(
            Some("second".into()),
            Some(server.socket().into()),
        ));
        pump_main_loop(200);
        assert_eq!(
            count_widget_names(&app.window, "muxterm-sidebar-row"),
            2,
            "sidebar must list every connected workspace"
        );
        let scene_stack = find_by_name(&app.window, "muxterm-scene-stack")
            .expect("workspace scenes must be hosted by a GTK Stack")
            .downcast::<gtk4::Stack>()
            .expect("workspace scene host must be a Stack");
        assert_eq!(
            scene_stack.pages().n_items(),
            3,
            "opening a workspace must retain both scene pages"
        );
        let second_scene_page = scene_stack
            .visible_child_name()
            .map(|name| name.to_string())
            .expect("second workspace must reveal a scene page");
        for number in [1, 2] {
            assert!(
                find_by_name(
                    &app.window,
                    &format!("muxterm-sidebar-workspace-shortcut-{number}")
                )
                .is_some(),
                "workspace {number} must show its Ctrl+Alt+{number} shortcut"
            );
        }
        let ordered_workspaces = app.test_workspace_replica_ids();
        let numbered_workspaces = [first_workspace_id, app.test_active_workspace_replica_id()];
        let ctrl = window_key_controller(&app.window).expect("window key controller");
        let workspace_mods = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK;
        let switch_started = std::time::Instant::now();
        simulate_key_press(&ctrl, gdk::Key::_1, workspace_mods);
        let switch_elapsed = switch_started.elapsed();
        let first_scene_page = scene_stack
            .visible_child_name()
            .map(|name| name.to_string())
            .expect("first workspace must reveal a scene page immediately");
        assert!(
            switch_elapsed <= std::time::Duration::from_millis(16),
            "workspace scene switch must fit one 60Hz frame: {switch_elapsed:?}"
        );
        pump_main_loop(100);
        assert_eq!(
            app.test_active_workspace_replica_id(),
            numbered_workspaces[0],
            "Ctrl+Alt+1 must activate the first workspace"
        );
        assert_ne!(
            &first_scene_page, &second_scene_page,
            "switching must only change the visible scene page"
        );
        assert_eq!(
            app.test_workspace_replica_ids(),
            ordered_workspaces,
            "activating a workspace must not reorder the numbered list"
        );
        let switch_started = std::time::Instant::now();
        simulate_key_press(&ctrl, gdk::Key::_2, workspace_mods);
        let switch_elapsed = switch_started.elapsed();
        assert_eq!(
            scene_stack.visible_child_name().as_deref(),
            Some(second_scene_page.as_str()),
            "second workspace scene must be visible immediately"
        );
        assert!(
            switch_elapsed <= std::time::Duration::from_millis(16),
            "workspace scene switch must fit one 60Hz frame: {switch_elapsed:?}"
        );
        pump_main_loop(100);
        assert_eq!(
            app.test_active_workspace_replica_id(),
            numbered_workspaces[1],
            "Ctrl+Alt+2 must activate the second workspace"
        );
        assert_eq!(
            scene_stack.visible_child_name().as_deref(),
            Some(second_scene_page.as_str()),
            "the second workspace must reveal its retained scene page"
        );
        assert!(
            app.test_active_terminal_has_focus(),
            "workspace shortcut switching must leave input focus in the terminal"
        );
        let second_row = workspace_list
            .row_at_index(1)
            .expect("second workspace row");
        let close = find_by_css_class(&second_row, "muxterm-sidebar-close")
            .expect("workspace row must provide a close button")
            .downcast::<gtk4::Button>()
            .expect("workspace close control type");
        assert!(close.has_css_class("muxterm-sidebar-close"));
        close.emit_clicked();
        pump_main_loop(200);
        assert_eq!(
            app.test_workspace_replica_ids(),
            original_workspaces,
            "closing the active workspace must return to the stable neighboring workspace"
        );
        assert_eq!(
            scene_stack.pages().n_items(),
            2,
            "closing a workspace must remove only its scene page"
        );
        assert_eq!(
            scene_stack.visible_child_name().as_deref(),
            Some(first_scene_page.as_str()),
            "closing the active workspace must reveal the fallback scene page"
        );
        assert_eq!(count_widget_names(&app.window, "muxterm-sidebar-row"), 1);
        let last_row = workspace_list.row_at_index(0).expect("last workspace row");
        let close_last = find_by_css_class(&last_row, "muxterm-sidebar-close")
            .expect("last workspace still has close")
            .downcast::<gtk4::Button>()
            .expect("last workspace close type");
        close_last.emit_clicked();
        pump_main_loop(200);
        assert_eq!(app.test_workspace_replica_ids().len(), 1);
        assert_eq!(
            app.test_active_workspace_runtime(),
            "shell",
            "closing the last workspace must leave a fresh usable local shell"
        );

        sidebar_toggle.set_active(false);
        pump_main_loop(100);
        assert!(
            !sidebar.reveals_child(),
            "collapsed sidebar must be invisible"
        );
        assert!(
            terminal_column.allocated_width() >= content.allocated_width() - 8,
            "collapsed sidebar must return all horizontal space to the terminal"
        );

        let quick = find_by_name(&app.window, "muxterm-quick-connect-button")
            .expect("quick connect button")
            .downcast::<gtk4::Button>()
            .expect("quick connect button is Button");
        quick.emit_clicked();
        pump_main_loop(100);
        assert!(app.test_panel_open(), "title-bar quick connect must work");

        app.shutdown();
        pump_main_loop(100);
    });
}

#[test]
fn asynchronous_open_has_navigable_loading_page() {
    if !enter_isolated("asynchronous_open_has_navigable_loading_page") {
        return;
    }
    assert!(tmux_available());
    gtk4::test_synced(|| {
        use muxterm::test_support::frontend::utils::corebridge::{
            ClientCandidateRef, ClientExistingCandidateRef, ClientOpenIntent, ClientOpenRequest,
        };
        gtk_test_framework_smoke();
        let server = TmuxServerGuard::new("linux-async-open");
        std::env::set_var("MUXTERM_TEST_LOCAL_TMUX_SOCKET", server.socket());
        create_session(server.socket(), "async", 100, 30);
        let app = AppWindow::new(Config::default(), load_theme());
        app.window.present();
        gtk4::test_widget_wait_for_draw(&app.window);
        let original = app.test_active_workspace_replica_id();
        let request = ClientOpenRequest {
            candidate: ClientCandidateRef::Existing {
                identity: ClientExistingCandidateRef {
                    runtime_id: "tmux".into(),
                    transport_id: "local".into(),
                    target: "".into(),
                    session: Some("async".into()),
                    socket: Some(server.socket().into()),
                    workspace_id: None,
                },
            },
            intent: ClientOpenIntent::AttachOnly,
            template: None,
            namespace: None,
            activate: true,
        };
        app.test_start_open(request.clone());
        assert!(
            app.test_open_pending(),
            "opening must return before GTK polling"
        );
        app.test_activate_workspace(&original);
        assert!(
            app.test_active_terminal_has_focus(),
            "leaving loading restores terminal input focus"
        );
        wait_for(
            std::time::Duration::from_secs(10),
            "background async open",
            || {
                pump_main_loop(20);
                !app.test_open_pending()
            },
        );
        assert_eq!(
            app.test_workspace_replica_ids().len(),
            2,
            "{:?}",
            app.test_notifications_recorded()
        );
        assert_eq!(
            app.test_active_workspace_replica_id(),
            original,
            "completion must preserve navigation"
        );
        app.test_start_open(request);
        wait_for(
            std::time::Duration::from_secs(10),
            "foreground async open",
            || {
                pump_main_loop(20);
                !app.test_open_pending()
            },
        );
        assert_ne!(app.test_active_workspace_replica_id(), original);
        assert_eq!(app.test_workspace_replica_ids().len(), 2);
        app.shutdown();
        pump_main_loop(100);
    });
}

#[test]
fn empty_shells_opens_local_shell_and_plus_creates_real_tab() {
    if !enter_isolated("empty_shells_opens_local_shell_and_plus_creates_real_tab") {
        return;
    }
    gtk4::test_synced(|| {
        gtk_test_framework_smoke();
        let server = TmuxServerGuard::new("shells-default-tab");
        create_session(server.socket(), "source", 100, 30);
        let mut cfg = Config::default();
        cfg.tmux.socket = server.socket().into();
        cfg.tmux.default_session = "source".into();
        let app = AppWindow::new(cfg, load_theme());
        app.window.present();
        gtk4::test_widget_wait_for_draw(&app.window);
        assert_eq!(app.test_active_workspace_runtime(), "tmux");
        find_by_name(&app.window, "muxterm-sidebar-shells")
            .unwrap()
            .downcast::<gtk4::Button>()
            .unwrap()
            .emit_clicked();
        for _ in 0..100 {
            pump_main_loop(50);
            if !app.test_open_pending()
                && app.test_active_workspace_runtime() == "shell"
                && app.test_active_pane_seeded()
            {
                break;
            }
        }
        assert_eq!(app.test_active_workspace_runtime(), "shell");
        assert!(app.test_active_pane_seeded());
        let before = app.test_tab_names().len();
        assert!(before > 0, "Shells must open with a usable default tab");
        find_by_name(&app.window, "muxterm-new-tab")
            .unwrap()
            .downcast::<gtk4::Button>()
            .unwrap()
            .emit_clicked();
        for _ in 0..100 {
            pump_main_loop(30);
            if app.test_tab_names().len() > before {
                break;
            }
        }
        assert_eq!(app.test_tab_names().len(), before + 1);
        app.test_open_panel(0);
        pump_main_loop(100);
        let list = find_by_name(&app.window, "muxterm-panel-list")
            .unwrap()
            .downcast::<gtk4::ListBox>()
            .unwrap();
        assert_eq!(
            list.row_at_index(0).unwrap().widget_name(),
            "muxterm-panel-workspace-S"
        );
        assert_eq!(
            list.row_at_index(1).unwrap().widget_name(),
            "muxterm-panel-workspace-A"
        );
        // S + A + one tmux workspace + Existing + New Project, no Recent duplicates.
        assert!(list.row_at_index(4).is_some());
        assert!(list.row_at_index(5).is_none());
        app.shutdown();
        pump_main_loop(100);
    });
}

#[test]
fn sustained_output_keeps_neighbor_input_and_chrome_responsive() {
    if !enter_isolated("sustained_output_keeps_neighbor_input_and_chrome_responsive") {
        return;
    }
    assert!(tmux_available());
    gtk4::test_synced(|| {
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::{Duration, Instant};
        gtk_test_framework_smoke();
        let server = TmuxServerGuard::new("linux-flood-ui");
        create_session(server.socket(), "flood", 100, 30);
        tmux_ok(
            server.socket(),
            &["split-window", "-h", "-t", "flood", "/bin/cat"],
        );
        let panes = list_pane_ids(server.socket(), "flood");
        assert_eq!(panes.len(), 2);
        let mut cfg = Config::default();
        cfg.tmux.socket = server.socket().into();
        cfg.tmux.default_session = "flood".into();
        let app = AppWindow::new(cfg, load_theme());
        app.window.present();
        pump_main_loop(400);
        app.test_switch_pane(panes[1]);
        pump_main_loop(100);
        send_keys_line(server.socket(), &format!("%{}", panes[0]),
            "/bin/sh -c 'i=0; while [ \"$i\" -lt 150 ]; do seq 1 500; i=$((i+1)); sleep 0.02; done'");
        let last_tick = Rc::new(Cell::new(Instant::now()));
        let worst_gap = Rc::new(Cell::new(Duration::ZERO));
        let ticks = Rc::new(Cell::new(0usize));
        let heartbeat = {
            let last = last_tick.clone();
            let gap = worst_gap.clone();
            let ticks = ticks.clone();
            gtk4::glib::timeout_add_local(Duration::from_millis(10), move || {
                let now = Instant::now();
                gap.set(gap.get().max(now.duration_since(last.replace(now))));
                ticks.set(ticks.get() + 1);
                gtk4::glib::ControlFlow::Continue
            })
        };
        let token = "FLOOD_NEIGHBOR_INPUT_0123456789";
        for ch in token.chars() {
            assert!(app.test_emit_active_pane_commit(&ch.to_string()));
            pump_main_loop(35);
        }
        app.test_send_input(b"\r");
        for step in 0..12 {
            let toggle = find_by_name(&app.window, "muxterm-sidebar-toggle")
                .unwrap()
                .downcast::<ToggleButton>()
                .unwrap();
            toggle.set_active(step % 2 == 0);
            pump_main_loop(100);
        }
        wait_for(
            Duration::from_secs(5),
            "neighbor input remains visible during flood",
            || {
                pump_main_loop(30);
                app.test_pane_vte_buffer_text(panes[1]).contains(token)
            },
        );
        heartbeat.remove();
        assert!(
            ticks.get() >= 30,
            "GTK heartbeat must continue during output"
        );
        assert!(
            worst_gap.get() < Duration::from_secs(1),
            "GTK stalled for {:?}",
            worst_gap.get()
        );
        support::tmux_test_support::wait_capture_contains(
            server.socket(),
            &format!("%{}", panes[1]),
            token,
            Duration::from_secs(3),
        );
        // 离开后增加历史，再返回：短时提示只能定位该 pane 的稳定行号。
        app.test_switch_pane(panes[0]);
        pump_main_loop(150);
        let history = (0..80)
            .map(|line| format!("LASTSEEN_BACKGROUND_{line}\n"))
            .collect::<String>();
        send_keys_line(server.socket(), &format!("%{}", panes[1]), &history);
        pump_main_loop(300);
        app.test_switch_pane(panes[1]);
        wait_for(
            Duration::from_secs(3),
            "last seen offer after returning",
            || {
                pump_main_loop(30);
                find_by_name(&app.window, "muxterm-last-seen")
                    .unwrap()
                    .is_visible()
            },
        );
        find_by_name(&app.window, "muxterm-last-seen")
            .unwrap()
            .downcast::<gtk4::Button>()
            .unwrap()
            .emit_clicked();
        pump_main_loop(150);
        assert!(
            !find_by_name(&app.window, "muxterm-last-seen")
                .unwrap()
                .is_visible(),
            "click consumes the offer"
        );
        assert!(
            app.test_pane_scroll_offset(panes[1]) > 0.0,
            "last seen scrolls away from live tail"
        );
        app.shutdown();
        pump_main_loop(100);
    });
}

#[test]
fn isolated_tmux_pi_agent_lifecycle_reaches_agent_list() {
    if !enter_isolated("isolated_tmux_pi_agent_lifecycle_reaches_agent_list") {
        return;
    }
    if !tmux_available() {
        panic!("tmux is required for the Linux agent-list regression");
    }
    gtk4::test_synced(|| {
        gtk_test_framework_smoke();
        let server = TmuxServerGuard::new("linux-agent-list");
        let session = "agent-list";
        create_session(server.socket(), session, 100, 30);
        tmux_ok(
            server.socket(),
            &["split-window", "-d", "-h", "-t", session],
        );
        let panes = list_pane_ids(server.socket(), session);
        assert_eq!(panes.len(), 2, "isolated tmux must have two panes");
        let pane = *panes.last().expect("background isolated tmux pane");
        let target = format!("%{pane}");
        send_keys_line(
            server.socket(),
            &target,
            "/bin/bash -c 'exec -a pi sleep 120'",
        );
        wait_for(
            std::time::Duration::from_secs(5),
            "isolated tmux reports pi",
            || pane_current_command(server.socket(), &target) == "pi",
        );

        let app = AppWindow::new(Config::default(), load_theme());
        app.window.set_default_size(960, 640);
        app.window.present();
        gtk4::test_widget_wait_for_draw(&app.window);
        app.test_open_spec(WorkspaceSpec::local_tmux(
            Some(session.into()),
            Some(server.socket().into()),
        ));

        let sidebar_toggle = find_by_name(&app.window, "muxterm-sidebar-toggle")
            .expect("sidebar toggle")
            .downcast::<ToggleButton>()
            .expect("sidebar toggle type");
        sidebar_toggle.set_active(true);
        let agent_list = find_by_name(&app.window, "muxterm-sidebar-agent-list")
            .expect("agent list")
            .downcast::<gtk4::ListBox>()
            .expect("agent list type");
        assert!(
            wait_until_widget(8_000, || agent_list.row_at_index(0).is_some()),
            "tmux pi must appear in the persistent Agent list"
        );
        assert!(
            wait_until_widget(8_000, || {
                app.test_poll_once();
                agent_list.row_at_index(0).is_some_and(|row| {
                    widget_label_texts(&row).iter().any(|text| text == "pi")
                        && find_by_name(&row, "muxterm-sidebar-agent-dot")
                            .is_some_and(|dot| dot.has_css_class("idle"))
                })
            }),
            "sitting tmux agent waits for input instead of looking like a running command"
        );
        let row = agent_list.row_at_index(0).expect("tmux pi row");

        // Idle agents stay in the persistent Agents list, not Attention.
        assert_ne!(
            app.test_active_pane_id(),
            pane,
            "fake pi fixture must start in the background"
        );
        row.activate();
        assert!(
            wait_until_widget(8_000, || {
                app.test_poll_once();
                app.test_active_pane_id() == pane
            }),
            "activating the Agents row must jump to the background tmux agent pane"
        );
        assert!(
            app.test_active_terminal_has_focus(),
            "the target terminal must own focus after the async pane switch"
        );

        app.test_open_spec(WorkspaceSpec::local_shell("/tmp"));
        assert_eq!(
            app.test_active_workspace_runtime(),
            "shell",
            "the tmux agent must remain observable while its workspace is in the background"
        );
        tmux_ok(server.socket(), &["send-keys", "-t", &target, "C-c"]);
        wait_for(
            std::time::Duration::from_secs(5),
            "isolated tmux returns to shell",
            || pane_current_command(server.socket(), &target) != "pi",
        );
        assert!(
            wait_until_widget(8_000, || {
                agent_list.row_at_index(0).is_some_and(|row| {
                    widget_label_texts(&row).iter().any(|text| text == "pi")
                        && find_by_name(&row, "muxterm-sidebar-agent-dot").is_some_and(|dot| {
                            dot.has_css_class("idle") || dot.has_css_class("done")
                        })
                })
            }),
            "exited tmux agent keeps its sidebar identity"
        );

        app.shutdown();
        pump_main_loop(100);
    });
}
