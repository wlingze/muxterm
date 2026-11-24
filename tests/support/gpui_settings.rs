use super::*;
use muxterm::frontend::gpui::{
    chrome::settings_window::SettingsWindow,
    model::{
        shortcut_editor,
        shortcuts::{KeyAction, KeyChord},
        workspace_picker::{config_from_project, ProjectList},
    },
};

fn user_commands(app: &mut GpuiApp) -> Vec<ClientCommand> {
    app.take_commands_for_tests()
        .into_iter()
        .filter(|command| !matches!(command, ClientCommand::Resize { .. }))
        .collect()
}

fn project_values() -> serde_json::Value {
    serde_json::json!({"projects":[{"id":"remote","name":"Remote project","path":"~/Developer/work","runtime":{"id":"herdr","session":"dev","socket":"/tmp/named.sock"},"transport":{"id":"ssh","target":"ryzen"},"env":{"KEEP":"1"},"worktrees":[]}],"shortcuts":{"preset":"colemak","primary_key":"auto","overrides":[]}})
}

/// 对照 `testSettingsControlsFillAvailablePageWidth` / 用户两张报障截图。
#[gpui::test]
fn projects_fill_the_settings_page_not_the_control_column(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(&settings_manifest(), &project_values(), cx);
            app.settings_select("projects", cx);
        })
    });
    cx.run_until_parked();
    let page = cx.debug_bounds("settings-page").unwrap();
    let projects = cx.debug_bounds("settings-control-projects").unwrap();
    assert!(
        projects.size.width > px(400.0),
        "不能再挤进 180pt 的控件列：{projects:?}"
    );
    assert!(page.contains(&projects.origin));
    assert!(cx.debug_bounds("settings-project-new").is_some());
    assert!(cx.debug_bounds("settings-project-delete-0").is_some());
}

/// 设置页盖在终端上时，滚轮归设置页：不能把下面的终端历史一起滚了。
#[gpui::test]
fn wheel_inside_the_settings_page_does_not_scroll_the_pane(cx: &mut TestAppContext) {
    let (view, cx) = mount(two_tab_store(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.feed_pane_for_tests(
                "local@@dev@tmux@dev",
                10,
                40,
                10,
                "line\n".repeat(30).as_bytes(),
                cx,
            );
            app.open_settings(&settings_manifest(), &project_values(), cx);
        })
    });
    cx.run_until_parked();
    let page = cx.debug_bounds("settings-page").expect("设置页要渲染");
    let pane = cx.debug_bounds("pane-text-10").expect("活动 pane 要渲染");
    assert!(
        pane.contains(&page.center()),
        "设置页中心必须压在 pane 上，否则测不到穿透"
    );
    cx.simulate_mouse_move(page.center(), None, gpui::Modifiers::none());
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: page.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(40.))),
        modifiers: gpui::Modifiers::none(),
        touch_phase: gpui::TouchPhase::Moved,
    });
    cx.run_until_parked();
    let offset = cx.update(|_, cx| {
        view.update(cx, |app, _| {
            app.history_offset_for_tests("local@@dev@tmux@dev", 10)
        })
    });
    assert_eq!(offset, 0, "滚轮在设置页里，不能滚到终端历史");
}

/// 对照 `testProjectsPageEditsAndPersistsProjectFromGUI` / `testProjectEditorPreservesSSHHostWhenEditing`。
#[gpui::test]
fn editing_a_settings_project_preserves_metadata_and_never_opens_a_workspace(
    cx: &mut TestAppContext,
) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(&settings_manifest(), &project_values(), cx);
            let config = config_from_project(&project_values()["projects"][0]).unwrap();
            app.settings_edit_project(Some(&config), cx);
            app.update_target_editor(|editor| editor.set_name("Renamed"), cx);
            app.save_target_editor(cx);
            let value = app.settings_value("/projects").unwrap();
            assert_eq!(value[0]["name"], "Renamed");
            assert_eq!(value[0]["transport"]["target"], "ryzen");
            assert_eq!(value[0]["env"]["KEEP"], "1");
            assert!(app.settings_dirty());
            assert!(user_commands(app).is_empty(), "只改设置草稿，不打开工作区");
            app.settings_discard(cx);
            assert_eq!(
                app.settings_value("/projects").unwrap()[0]["name"],
                "Remote project"
            );
        })
    });
}

/// 对照 `testProjectsPageCreatesProjectAndRefreshesList`。
#[gpui::test]
fn projects_can_be_created_and_deleted_in_the_draft(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(&settings_manifest(), &project_values(), cx);
            app.settings_edit_project(None, cx);
            app.update_target_editor(
                |editor| {
                    editor.set_name("Local project");
                    editor.set_path("/tmp/work");
                },
                cx,
            );
            app.save_target_editor(cx);
            let projects = ProjectList::new(&app.settings_value("/projects").unwrap()).configs();
            assert_eq!(projects.len(), 2);
            let created = projects
                .iter()
                .find(|project| project.name == "Local project")
                .unwrap();
            app.settings_delete_project(created, cx);
            assert_eq!(
                app.settings_value("/projects")
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert!(user_commands(app).is_empty());
        })
    });
}

/// 对照 `testShortcutDialogSearchesDisablesAndSavesWithoutChangingCancel`。
#[gpui::test]
fn shortcut_record_disable_restore_and_cancel_share_one_draft(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(&settings_manifest(), &project_values(), cx);
            app.settings_select("shortcuts", cx);
            app.settings_disable_shortcut(KeyAction::NewTab, cx);
            assert_eq!(
                shortcut_editor::ShortcutMap::from_values(&app.settings_value("/").unwrap())
                    .resolve(&KeyChord::command("t")),
                None
            );
            app.settings_restore_shortcut(KeyAction::NewTab, cx);
            assert_eq!(
                app.settings_value("/shortcuts/overrides").unwrap(),
                serde_json::json!([])
            );
            app.settings_start_recording(KeyAction::NewTab, cx);
            app.settings_record_shortcut(KeyChord::command("h"), cx);
            assert_eq!(
                app.settings_value("/shortcuts/overrides").unwrap()[0]["bindings"][0]["key"],
                "h"
            );
            assert!(user_commands(app).is_empty());
            app.settings_confirm_discard(cx);
            assert_eq!(
                app.settings_value("/shortcuts/overrides").unwrap(),
                serde_json::json!([])
            );
        })
    });
}

#[gpui::test]
fn shortcut_manager_is_visible_and_lists_both_layout_labels(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(&settings_manifest(), &project_values(), cx);
            app.settings_select("shortcuts", cx);
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-category-shortcuts").is_some());
    assert!(cx.debug_bounds("settings-shortcut-manager").is_some());
    assert!(cx.debug_bounds("settings-shortcut-search").is_some());
    assert!(cx.debug_bounds("settings-shortcut-keys-new_tab").is_some());
    // 绑定多少、是否悬停/录制都不能改变列起点。
    let first = cx.debug_bounds("settings-shortcut-keys-new_tab").unwrap();
    let next = cx.debug_bounds("settings-shortcut-keys-next_tab").unwrap();
    let rename = cx
        .debug_bounds("settings-shortcut-keys-rename_tab")
        .unwrap();
    assert_eq!(first.left(), next.left());
    assert_eq!(first.left(), rename.left());
    assert_eq!(first.size.width, rename.size.width);
    // 菜单专属动作（Rename Tab）只展示默认键，不能录制，也没有 Disable。
    assert!(cx
        .debug_bounds("settings-shortcut-disable-rename_tab")
        .is_none());
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.settings_start_recording(KeyAction::RenameTab, cx);
            assert_eq!(app.shortcut_recording(), None, "菜单专属动作不可录制");
        })
    });
    // 键位 chip 点下去就进入录制：不再需要单独的 Record 按钮。
    let keys = cx
        .debug_bounds("settings-shortcut-keys-new_tab")
        .expect("new_tab chips");
    cx.simulate_mouse_down(
        keys.center(),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    assert_eq!(
        cx.update(|_, cx| view.update(cx, |app, _| app.shortcut_recording())),
        Some(KeyAction::NewTab),
        "点键位 chip 必须开始录制"
    );
    // 标签跟平台走：macOS `⌘T`，Linux/Windows `Alt+T`。
    let expected = muxterm::frontend::gpui::platform::chord_label(true, false, false, false, "T");
    assert_eq!(
        shortcut_editor::label(&KeyChord::command("t"), false),
        expected
    );
    let expected_qwerty =
        muxterm::frontend::gpui::platform::chord_label(true, false, false, false, "F");
    assert_eq!(
        shortcut_editor::label(&KeyChord::command("t"), true),
        expected_qwerty
    );
}

/// 用户报障（截图 2）：下拉框以前是「点一下换一个值」。现在必须弹出列表，
/// 列表里点选才改值；点面板外面只是关闭，不改草稿。
#[gpui::test]
fn selects_open_a_list_and_only_pick_changes_the_draft(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(
                &settings_manifest(),
                &serde_json::json!({"theme":{"name":"system"}}),
                cx,
            );
            app.settings_select("appearance", cx);
        })
    });
    cx.run_until_parked();
    let trigger = cx
        .debug_bounds("settings-control-/theme/name")
        .expect("theme dropdown");
    cx.simulate_mouse_down(
        trigger.center(),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    let menu = cx
        .debug_bounds("settings-menu")
        .expect("点击下拉必须弹出列表");
    // 不是在指针处弹右键菜单：触发框左右边缘都要与面板对齐。
    assert!(
        (menu.left() - trigger.left()).abs() <= px(1.0),
        "{menu:?} vs {trigger:?}"
    );
    assert!((menu.right() - trigger.right()).abs() <= px(1.0));
    assert!((menu.top() - trigger.bottom() - px(4.0)).abs() <= px(1.0));
    assert!(
        menu.size.width > px(100.0) && menu.size.height > px(20.0),
        "下拉面板尺寸不能塌成 0：{menu:?}"
    );
    assert_eq!(
        cx.update(|_, cx| {
            view.update(cx, |app, _| {
                app.settings_value("/theme/name")
                    .and_then(|value| value.as_str().map(str::to_string))
            })
        }),
        Some("system".to_string()),
        "只打开列表不能改值"
    );
    // 点空白处：只关面板，值不变。
    let scrim = cx.debug_bounds("settings-menu-scrim").expect("scrim");
    cx.simulate_mouse_down(
        gpui::Point::new(scrim.origin.x + px(2.0), scrim.origin.y + px(2.0)),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-menu").is_none(), "点外面必须关闭");
    assert_eq!(
        cx.update(|_, cx| {
            view.update(cx, |app, _| {
                app.settings_value("/theme/name")
                    .and_then(|value| value.as_str().map(str::to_string))
            })
        }),
        Some("system".to_string())
    );

    // 再打开一次，点选另一项。
    let trigger = cx
        .debug_bounds("settings-control-/theme/name")
        .expect("theme dropdown");
    cx.simulate_mouse_down(
        gpui::point(trigger.right() - px(4.0), trigger.top() + px(3.0)),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("settings-menu"), Some(menu));
    let options = cx.update(|_, cx| {
        view.update(cx, |app, _| {
            let menu = app.settings_menu_state().cloned().expect("menu open");
            menu.options
                .iter()
                .map(|option| option.value.clone())
                .collect::<Vec<_>>()
        })
    });
    // 选项顺序由 Core manifest 给：0 = system，1 是第一个具体主题。
    assert_eq!(options.first().map(String::as_str), Some("system"));
    assert!(options.len() > 1, "至少有一个具体主题：{options:?}");
    let index = 1usize;
    let row = cx
        .debug_bounds("settings-option-1")
        .unwrap_or_else(|| panic!("menu option 1 rows: {options:?}"));
    cx.simulate_mouse_down(
        row.center(),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-menu").is_none(), "选完必须关闭");
    assert_eq!(
        cx.update(|_, cx| {
            view.update(cx, |app, _| {
                app.settings_value("/theme/name")
                    .and_then(|value| value.as_str().map(str::to_string))
            })
        }),
        Some(options[index].clone())
    );
}

/// 字体选择器：列出系统字体（无头环境走兜底列表），可输入过滤。
#[gpui::test]
fn font_picker_lists_fonts_and_filters_while_typing(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(
                &settings_manifest(),
                &serde_json::json!({"font":{"family":"Menlo"}}),
                cx,
            );
            app.settings_select("font", cx);
        })
    });
    cx.run_until_parked();
    let trigger = cx
        .debug_bounds("settings-control-/font/family")
        .expect("font dropdown");
    cx.simulate_mouse_down(
        trigger.center(),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.run_until_parked();
    let (searchable, count) = cx.update(|_, cx| {
        view.update(cx, |app, _| {
            let menu = app.settings_menu_state().cloned().expect("font menu");
            (menu.searchable, menu.indices().len())
        })
    });
    assert!(searchable, "字体面板必须可搜索");
    assert!(count >= 5, "字体列表不能是空的：{count}");
    cx.simulate_keystrokes("m e n");
    cx.run_until_parked();
    let labels = cx.update(|_, cx| {
        view.update(cx, |app, _| {
            let menu = app.settings_menu_state().cloned().expect("font menu");
            menu.indices()
                .into_iter()
                .map(|index| menu.options[index].label.clone())
                .collect::<Vec<_>>()
        })
    });
    assert!(
        labels
            .iter()
            .any(|label| label.to_lowercase().contains("men")),
        "过滤要留下匹配项：{labels:?}"
    );
    assert!(
        labels.len() < count,
        "输入关键词必须缩小列表：{} vs {count}",
        labels.len()
    );
}

#[gpui::test]
fn settings_reject_conflicting_recordings_without_executing_them(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(&settings_manifest(), &project_values(), cx);
            app.settings_start_recording(KeyAction::NewTab, cx);
            app.settings_record_shortcut(KeyChord::command("d"), cx);
            assert_eq!(
                app.settings_value("/shortcuts/overrides").unwrap(),
                serde_json::json!([])
            );
            assert!(user_commands(app).is_empty());
        })
    });
}

#[gpui::test]
fn rejected_settings_apply_keeps_the_window_and_the_draft(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(
                &settings_manifest(),
                &serde_json::json!({"font":{"size":18.0}}),
                cx,
            );
            app.settings_set("/font/size", serde_json::json!(-1), cx);
            app.settings_apply_and_close(cx);
            assert!(app.settings_open);
            app.complete_settings_apply(false, cx);
            assert!(app.settings_open);
            assert!(app.settings_dirty());
            assert_eq!(
                app.settings_value("/font/size"),
                Some(serde_json::json!(-1))
            );
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-apply").is_some());
}

/// 对照 Swift 设置是独立 NSWindow：关设置不会关主窗口，也不会建第二个 Core。
#[gpui::test]
fn settings_are_a_separate_reusable_window(cx: &mut TestAppContext) {
    let (view, cx) = mount(store_with_two_workspaces(), cx);
    cx.update(|_, cx| {
        view.update(cx, |app, cx| {
            app.open_settings(&settings_manifest(), &project_values(), cx);
            app.detach_settings_window(cx).unwrap();
        })
    });
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| cx.windows().len()), 2);
    assert!(
        cx.debug_bounds("settings-overlay").is_none(),
        "主终端不再有遮罩"
    );
    cx.update(|_, cx| view.update(cx, |app, cx| app.detach_settings_window(cx).unwrap()));
    assert_eq!(
        cx.update(|_, cx| cx.windows().len()),
        2,
        "重复打开只聚焦既有设置窗口"
    );
    let handle = cx.update(|_, cx| {
        cx.windows()
            .into_iter()
            .find(|handle| handle.downcast::<SettingsWindow>().is_some())
            .unwrap()
    });
    let _ = handle;
    cx.update(|_, cx| view.update(cx, |app, cx| app.settings_cancel(cx)));
    cx.run_until_parked();
    assert_eq!(
        cx.update(|_, cx| cx.windows().len()),
        1,
        "只关设置，主窗口仍在"
    );
}
