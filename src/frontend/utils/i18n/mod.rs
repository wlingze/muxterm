//! 跨平台界面文案 catalog。
//!
//! key/value catalog 是平台层的公共资源；core、CLI、GTK 和其他平台前端都
//! 通过 key 取文案，不把某个平台的控件类型带进核心模型。

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

/// JSON catalog 中允许使用的文案 key。
///
/// JSON 仍然是文案源；所有 Rust 平台通过这个 typed key 访问，避免在业务
/// 代码里重复手写字符串。新增/删除 JSON key 时，catalog parity 测试会立即
/// 报错，防止 enum 与资源悄悄漂移。
macro_rules! define_text_keys {
    ($( $variant:ident => $key:literal ),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum TextKey {
            $( $variant ),+
        }

        impl TextKey {
            pub const ALL: &'static [Self] = &[
                $( Self::$variant ),+
            ];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $key ),+
                }
            }
        }
    };
}

define_text_keys! {
    ImagePasteFailed => "image_paste_failed",
    ImagePasteProgress => "image_paste_progress",
    ImagePasteBusy => "image_paste_busy",
    ImagePasteInvalid => "image_paste_invalid",
    SidebarWorkspaces => "sidebar_workspaces",
    SidebarAgents => "sidebar_agents",
    SidebarCommands => "sidebar_commands",
    SidebarHiddenCommands => "sidebar_hidden_commands",
    ActivityWorking => "activity_working",
    ActivityBlocked => "activity_blocked",
    ActivityDone => "activity_done",
    ActivityFailed => "activity_failed",
    ActivityIdle => "activity_idle",
    CloseWorkspace => "close_workspace",
    SettingsProjectDelete => "settings_project_delete",
    SettingsProjectHint => "settings_project_hint",
    SettingsProjectsEmpty => "settings_projects_empty",
    SettingsShortcutDisabled => "settings_shortcut_disabled",
    SettingsShortcutRecording => "settings_shortcut_recording",
    SettingsShortcutRecord => "settings_shortcut_record",
    SettingsShortcutDisable => "settings_shortcut_disable",
    SettingsShortcutRestore => "settings_shortcut_restore",
    SettingsShortcutHandPositionHint => "settings_shortcut_hand_position_hint",
    SettingsShortcutSearch => "settings_shortcut_search",
    SettingsShortcutAction => "settings_shortcut_action",
    SettingsNoResults => "settings_no_results",
    SettingsSaveFailed => "settings_save_failed",
    PanelNoResults => "panel_no_results",
    PanelNoResultsHint => "panel_no_results_hint",
    PanelMachineLoading => "panel_machine_loading",
    PanelMachineFailed => "panel_machine_failed",
    PanelMachineUnreachable => "panel_machine_unreachable",
    PanelNavigate => "panel_navigate",
    PanelOpen => "panel_open",
    PanelActions => "panel_actions",
    SettingsNewWindow => "settings_new_window",
    SettingsLast => "settings_last",
    SettingsSwitchWorkspace => "settings_switch_workspace",
    SettingsDiscardUnsavedChanges => "settings_discard_unsaved_changes",
    SettingsYourEditsHaveNotBeenAppliedToConfigToml => "settings_your_edits_have_not_been_applied_to_config_toml",
    SettingsDiscard => "settings_discard",
    SettingsShortcuts => "settings_shortcuts",
    SettingsCustomizeActionsWithoutTouchingGtkKeyCodes => "settings_customize_actions_without_touching_gtk_key_codes",
    SettingsClose => "settings_close",
    SettingsUnbind => "settings_unbind",
    SettingsBindShortcut => "settings_bind_shortcut",
    SettingsPressTheKeyCombination => "settings_press_the_key_combination",
    SettingsProjects => "settings_projects",
    SettingsSavedWorkspaceProfilesForQuickConnect => "settings_saved_workspace_profiles_for_quick_connect",
    SettingsNewProject => "settings_new_project",
    SettingsRemove => "settings_remove",
    SettingsBind => "settings_bind",
    SettingsDisabled => "settings_disabled",
    SettingsDefault => "settings_default",
    SettingsEdit => "settings_edit",
    SettingsConfigFile => "settings_config_file",
    SettingsCouldNotSaveSettings => "settings_could_not_save_settings",
    SettingsLastSeen => "settings_last_seen",
    SettingsTabLayoutSizing => "settings_tab_layout_sizing",
    SettingsFontFamily => "settings_font_family",
    SettingsFontSize => "settings_font_size",
    SettingsFallbackFonts => "settings_fallback_fonts",
    SettingsTheme => "settings_theme",
    SettingsLightTheme => "settings_light_theme",
    SettingsDarkTheme => "settings_dark_theme",
    SettingsStatusBarAppearance => "settings_status_bar_appearance",
    SettingsEnableTmuxMouseMode => "settings_enable_tmux_mouse_mode",
    SettingsDefaultWorkspace => "settings_default_workspace",
    SettingsTmuxSocket => "settings_tmux_socket",
    SettingsWorkspaceReminderLimit => "settings_workspace_reminder_limit",
    SettingsScrollbackLines => "settings_scrollback_lines",
    SettingsDefaultShellCommand => "settings_default_shell_command",
    SettingsInitialWorkingDirectory => "settings_initial_working_directory",
    SettingsWorkspaceAttention => "settings_workspace_attention",
    SettingsBlockedOutputPatterns => "settings_blocked_output_patterns",
    SettingsNotificationDelay => "settings_notification_delay",
    SettingsTabBarPosition => "settings_tab_bar_position",
    SettingsTabBarHeight => "settings_tab_bar_height",
    SettingsShowTitleBar => "settings_show_title_bar",
    SettingsTitleBarDescription => "settings_title_bar_description",
    SettingsBorderlessWindow => "settings_borderless_window",
    SettingsDefaultSshHost => "settings_default_ssh_host",
    SettingsSshPort => "settings_ssh_port",
    SettingsSshUser => "settings_ssh_user",
    SettingsSshPrivateKey => "settings_ssh_private_key",
    SettingsWhenTheLastPaneExits => "settings_when_the_last_pane_exits",
    SettingsWhenACommandFails => "settings_when_a_command_fails",
    SettingsClientSideDecorations => "settings_client_side_decorations",
    SettingsTreatOptionAsAlt => "settings_treat_option_as_alt",
    SettingsKeyboardLayout => "settings_keyboard_layout",
    SettingsPrimaryModifier => "settings_primary_modifier",
    SettingsSavedProjects => "settings_saved_projects",
    SettingsCustomShortcuts => "settings_custom_shortcuts",
    SettingsTheTypefaceUsedToDrawTerminalText => "settings_the_typeface_used_to_draw_terminal_text",
    SettingsAdjustTheTerminalScaleWithoutChangingYourDisplaySettings => "settings_adjust_the_terminal_scale_without_changing_your_display_settings",
    SettingsCommaSeparatedFontsUsedWhenThePrimaryFamilyIsMissingAGlyph => "settings_comma_separated_fonts_used_when_the_primary_family_is_missing_a_glyph",
    SettingsChooseAFixedThemeOrFollowYourSystemAppearance => "settings_choose_a_fixed_theme_or_follow_your_system_appearance",
    SettingsThemeUsedWhenTheSystemIsInLightMode => "settings_theme_used_when_the_system_is_in_light_mode",
    SettingsThemeUsedWhenTheSystemIsInDarkMode => "settings_theme_used_when_the_system_is_in_dark_mode",
    SettingsUseTmuxColorsOrKeepTheStatusBarInTheMuxtermTheme => "settings_use_tmux_colors_or_keep_the_status_bar_in_the_muxterm_theme",
    SettingsForwardMouseInteractionsToAttachedTmuxWorkspaces => "settings_forward_mouse_interactions_to_attached_tmux_workspaces",
    SettingsWorkspaceToAttachOnLaunchLeaveEmptyToStartLocally => "settings_workspace_to_attach_on_launch_leave_empty_to_start_locally",
    SettingsOptionalNamedTmuxSocketEmptyUsesTheDefaultServer => "settings_optional_named_tmux_socket_empty_uses_the_default_server",
    SettingsShowAReminderWhenThisManyWarmWorkspacesAreOpen => "settings_show_a_reminder_when_this_many_warm_workspaces_are_open",
    SettingsHistoryKeptForEachNewlyCreatedPane => "settings_history_kept_for_each_newly_created_pane",
    SettingsCommandStartedForANewLocalPane => "settings_command_started_for_a_new_local_pane",
    SettingsDirectoryUsedWhenANewLocalPaneStarts => "settings_directory_used_when_a_new_local_pane_starts",
    SettingsShowAttentionBadgesWhenAWorkspaceIsWaitingForYou => "settings_show_attention_badges_when_a_workspace_is_waiting_for_you",
    SettingsOneRegularExpressionPerLineThatMarksOutputAsBlocked => "settings_one_regular_expression_per_line_that_marks_output_as_blocked",
    SettingsWaitThisLongBeforeRaisingANewAttentionSignal => "settings_wait_this_long_before_raising_a_new_attention_signal",
    SettingsPlaceTheWorkspaceTabBarAboveOrBelowTheTerminal => "settings_place_the_workspace_tab_bar_above_or_below_the_terminal",
    SettingsHeightOfTheCompactTabBarInPixels => "settings_height_of_the_compact_tab_bar_in_pixels",
    SettingsKeepTheNativeWindowTitleVisible => "settings_keep_the_native_window_title_visible",
    SettingsRemoveTheOuterWindowBorderWhenSupportedByTheDesktop => "settings_remove_the_outer_window_border_when_supported_by_the_desktop",
    SettingsFallbackSshHostUsedByRemoteConnections => "settings_fallback_ssh_host_used_by_remote_connections",
    SettingsTcpPortUsedForTheDefaultSshConnection => "settings_tcp_port_used_for_the_default_ssh_connection",
    SettingsRemoteUserNameEmptyUsesTheCurrentLocalUser => "settings_remote_user_name_empty_uses_the_current_local_user",
    SettingsPrivateKeyPathEmptyAllowsSshAgentToProvideCredentials => "settings_private_key_path_empty_allows_ssh_agent_to_provide_credentials",
    SettingsChooseWhatRemainsAfterTheFinalPaneCloses => "settings_choose_what_remains_after_the_final_pane_closes",
    SettingsChooseHowMuxtermHandlesANonZeroCommandExit => "settings_choose_how_muxterm_handles_a_non_zero_command_exit",
    SettingsLetMuxtermDrawItsOwnWindowControls => "settings_let_muxterm_draw_its_own_window_controls",
    SettingsUseTheOptionKeyAsAnAltModifierOnMacos => "settings_use_the_option_key_as_an_alt_modifier_on_macos",
    SettingsStartFromAQwertyOrColemakActionLayout => "settings_start_from_a_qwerty_or_colemak_action_layout",
    SettingsModifierUsedForThePrimaryShortcutSet => "settings_modifier_used_for_the_primary_shortcut_set",
    SettingsReusableWorkspaceLaunchProfilesSharedByQuickConnect => "settings_reusable_workspace_launch_profiles_shared_by_quick_connect",
    SettingsOverrideOrDisableIndividualActionBindings => "settings_override_or_disable_individual_action_bindings",
    SettingsConfigureThisSettingForNewMuxtermSessions => "settings_configure_this_setting_for_new_muxterm_sessions",
    SettingsLive => "settings_live",
    SettingsNextWorkspace => "settings_next_workspace",
    SettingsOnSave => "settings_on_save",
    SettingsFollowSystem => "settings_follow_system",
    SettingsBlack => "settings_black",
    SettingsWhite => "settings_white",
    SettingsMatchTmux => "settings_match_tmux",
    SettingsUseMuxtermTheme => "settings_use_muxterm_theme",
    SettingsTop => "settings_top",
    SettingsBottom => "settings_bottom",
    SettingsCloseTheWindow => "settings_close_the_window",
    SettingsKeepAnEmptyWindow => "settings_keep_an_empty_window",
    SettingsOpenANewShell => "settings_open_a_new_shell",
    SettingsKeepAndNotify => "settings_keep_and_notify",
    SettingsCloseThePane => "settings_close_the_pane",
    SettingsKeepThePane => "settings_keep_the_pane",
    SettingsAutomatic => "settings_automatic",
    SettingsWorkspaceName => "settings_workspace_name",
    SettingsDefaultSocket => "settings_default_socket",
    SettingsOptional => "settings_optional",
    SettingsManageProjects => "settings_manage_projects",
    SettingsManageShortcuts => "settings_manage_shortcuts",
    SettingsChangesAreStagedUntilYouSave => "settings_changes_are_staged_until_you_save",
    SettingsTerminal => "settings_terminal",
    SettingsWorkspaceDefaults => "settings_workspace_defaults",
    SettingsAttention => "settings_attention",
    SettingsInterface => "settings_interface",
    SettingsSshDefaults => "settings_ssh_defaults",
    SettingsExitBehavior => "settings_exit_behavior",
    SettingsPlatform => "settings_platform",
    SettingsWorkspaceProfiles => "settings_workspace_profiles",
    SettingsKeyboardShortcuts => "settings_keyboard_shortcuts",
    SettingsFontsColors => "settings_fonts_colors",
    SettingsWorkspaces => "settings_workspaces",
    SettingsAgentSignals => "settings_agent_signals",
    SettingsWindowChrome => "settings_window_chrome",
    SettingsRemoteAccess => "settings_remote_access",
    SettingsExitRules => "settings_exit_rules",
    SettingsDesktopSpecific => "settings_desktop_specific",
    SettingsLaunchProfiles => "settings_launch_profiles",
    SettingsKeyboard => "settings_keyboard",
    SettingsGeneral => "settings_general",
    SettingsTuneTheTerminalYouLookAtAllDayTypeScaleAndColor => "settings_tune_the_terminal_you_look_at_all_day_type_scale_and_color",
    SettingsSetDefaultsForNewWorkspacesPanesAndTerminalHistory => "settings_set_defaults_for_new_workspaces_panes_and_terminal_history",
    SettingsDecideWhenMuxtermShouldSurfaceWorkThatNeedsYourAttention => "settings_decide_when_muxterm_should_surface_work_that_needs_your_attention",
    SettingsShapeTheSurroundingWindowChromeAndTabBar => "settings_shape_the_surrounding_window_chrome_and_tab_bar",
    SettingsDefaultsUsedWhenOpeningRemoteWorkspacesOverSsh => "settings_defaults_used_when_opening_remote_workspaces_over_ssh",
    SettingsChooseWhatMuxtermDoesWhenPanesOrCommandsExit => "settings_choose_what_muxterm_does_when_panes_or_commands_exit",
    SettingsOptionsSpecificToTheDesktopPlatformYouAreRunningOn => "settings_options_specific_to_the_desktop_platform_you_are_running_on",
    SettingsSaveTheWorkspacesYouReturnToMostOften => "settings_save_the_workspaces_you_return_to_most_often",
    SettingsChooseAKeyboardPresetAndCustomizeIndividualActions => "settings_choose_a_keyboard_preset_and_customize_individual_actions",
    SettingsConfigureThisPartOfMuxterm => "settings_configure_this_part_of_muxterm",
    SettingsTerminalPreview => "settings_terminal_preview",
    SettingsPreview => "settings_preview",
    SettingsConnected2PanesWaitingForInput => "settings_connected_2_panes_waiting_for_input",
    SettingsMakeMuxtermFeelLikeYours => "settings_make_muxterm_feel_like_yours",
    SettingsSearchPreferences => "settings_search_preferences",
    SettingsSearchBySettingNameOrKeyword => "settings_search_by_setting_name_or_keyword",
    SettingsConfiguration => "settings_configuration",
    SettingsChangesAreSavedToConfigTomlWhenYouClickSave => "settings_changes_are_saved_to_config_toml_when_you_click_save",
    SettingsCancel => "settings_cancel",
    SettingsApply => "settings_apply",
    SettingsUnsaved => "settings_unsaved",
    SettingsSyncedWithCore => "settings_synced_with_core",
    SettingsKeepEditing => "settings_keep_editing",
    SettingsWriteChangesToConfigToml => "settings_write_changes_to_config_toml",
    AggregateShells => "aggregate_shells",
    AggregateAgents => "aggregate_agents",
    TabBarStyle => "tab_bar_style",
    TabEqualWidth => "tab_equal_width",
    TabFixedWidth => "tab_fixed_width",
    TabCompact => "tab_compact",
    Cancel => "cancel",
    ChooseDirectoryMessage => "choose_directory_message",
    ChooseRemoteDirectory => "choose_remote_directory",
    ChooseSshHost => "choose_ssh_host",
    ChooseTmuxDirectory => "choose_tmux_directory",
    ChooseWorkspace => "choose_tmux_session",
    AttachCreateTmux => "attach_create_tmux",
    AttachCreateHerdr => "attach_create_herdr",
    InternalError => "internal_error",
    InternalErrorLogged => "internal_error_logged",
    ExistingConnections => "existing_connections",
    ExistingLocal => "existing_local",
    ExistingSsh => "existing_ssh",
    ExistingBack => "existing_back",
    ExistingEmpty => "existing_empty",
    ExistingProbing => "existing_probing",
    WorkspaceCapacityTitle => "workspace_capacity_title",
    WorkspaceCapacityMessage => "workspace_capacity_message",
    WorkspaceCapacityCloseSelected => "workspace_capacity_close_selected",
    WorkspaceCapacityKeepAll => "workspace_capacity_keep_all",
    ClosePane => "close_pane",
    ClosePaneDetail => "close_pane_detail",
    CloseTab => "close_tab",
    CloseTabDetail => "close_tab_detail",
    CloseWindow => "close_window",
    CloseWindowDetail => "close_window_detail",
    CmdNewPane => "cmd_new_pane",
    CmdQuickConnect => "cmd_quick_connect",
    CmdNewPaneVertical => "cmd_new_pane_vertical",
    CmdOpenConfig => "cmd_open_config",
    CmdPreferences => "cmd_preferences",
    CmdReloadConfig => "cmd_reload_config",
    CmdRenamePane => "cmd_rename_pane",
    CmdSearchPanes => "cmd_search_panes",
    CmdSshConnect => "cmd_ssh_connect",
    CmdSshDisconnect => "cmd_ssh_disconnect",
    CmdSwitchPaneNext => "cmd_switch_pane_next",
    CmdSwitchPanePrevious => "cmd_switch_pane_previous",
    CmdSwitchTab => "cmd_switch_tab",
    CmdTmuxAttach => "cmd_tmux_attach",
    CmdTmuxDetach => "cmd_tmux_detach",
    CmdTmuxNew => "cmd_tmux_new",
    CommandPalette => "command_palette",
    CommandPalettePlaceholder => "command_palette_placeholder",
    CreateAndAttach => "create_and_attach",
    Current => "current",
    DefaultNameHint => "default_name_hint",
    TargetIdentity => "target_identity",
    TargetNamespace => "target_namespace",
    TargetSocket => "target_socket",
    TargetInstanceId => "target_instance_id",
    DirectoryListingFailed => "directory_listing_failed",
    EditProject => "edit_project",
    GoUpDirectory => "go_up_directory",
    LocalTransport => "local_transport",
    Name => "name",
    NewProject => "new_project",
    Path => "path",
    PlainShell => "plain_shell",
    Project => "project",
    QuickConnect => "quick_connect",
    QuickConnectPlaceholder => "quick_connect_placeholder",
    PanelTabWorkspaces => "panel_tab_workspaces",
    PanelTabAttention => "panel_tab_attention",
    PanelTabSearch => "panel_tab_search",
    PortsTitle => "ports_title",
    PortsTitleDetail => "ports_title_detail",
    PortsScope => "ports_scope",
    PortsEmpty => "ports_empty",
    PortsPending => "ports_pending",
    PortsOpen => "ports_open",
    PortsCopyUrl => "ports_copy_url",
    PortsError => "ports_error",
    PortsNewToast => "ports_new_toast",
    PortsMachine => "ports_machine",
    PortsForwarded => "ports_forwarded",
    PortsAddPlaceholder => "ports_add_placeholder",
    PortsForward => "ports_forward",
    PortsStop => "ports_stop",
    PortsBindLoopback => "ports_bind_loopback",
    PortsBindLan => "ports_bind_lan",
    PortsUnattributed => "ports_unattributed",
    PortsInvalidPort => "ports_invalid_port",
    PortsActionRejected => "ports_action_rejected",
    PortsRemote => "ports_remote",
    PortsSshEmpty => "ports_ssh_empty",
    PortsForwarding => "ports_forwarding",
    PortsRemoteAddressPending => "ports_remote_address_pending",
    PortsSshScope => "ports_ssh_scope",
    PortsAddRemotePlaceholder => "ports_add_remote_placeholder",
    AttentionCount => "attention_count",
    AttentionEmpty => "attention_empty",
    Peek => "peek",
    ReplyHint => "reply_hint",
    Mute1h => "mute_1h",
    AttentionJump => "attention_jump",
    AttentionZoom => "attention_zoom",
    SearchPlaceholderPhaseC => "search_placeholder_phase_c",
    Recent => "recent",
    Runtime => "runtime",
    Save => "save",
    SshName => "ssh_name",
    SshTransport => "ssh_transport",
    Transport => "transport",
    Detach => "detach",
    DetachDetail => "detach_detail",
    ErrorBridgeConnect => "error_bridge_connect",
    ErrorBridgeCreate => "error_bridge_create",
    ErrorClosePane => "error_close_pane",
    ErrorCloseTab => "error_close_tab",
    ErrorCommandFailed => "error_command_failed",
    ErrorCoreDiscoveryInvalidJson => "error_core_discovery_invalid_json",
    ErrorCoreDiscoveryInvalidUtf8 => "error_core_discovery_invalid_utf8",
    ErrorCoreDiscoveryNoResponse => "error_core_discovery_no_response",
    ErrorCorePoll => "error_core_poll",
    ErrorCoreUnavailable => "error_core_unavailable",
    ErrorCreateFailed => "error_create_failed",
    ErrorMainWindowUnavailable => "error_main_window_unavailable",
    ErrorNewTab => "error_new_tab",
    ErrorNoSshHosts => "error_no_ssh_hosts",
    ErrorPaletteFailed => "error_palette_failed",
    ErrorResizeClient => "error_resize_client",
    ErrorResizeDivider => "error_resize_divider",
    ErrorResizePane => "error_resize_pane",
    ErrorSendControl => "error_send_control",
    ErrorSendInput => "error_send_input",
    ErrorSplitPane => "error_split_pane",
    ErrorSshConfig => "error_ssh_config",
    ErrorSshHostDiscovery => "error_ssh_host_discovery",
    ErrorSwitchPane => "error_switch_pane",
    ErrorSwitchTab => "error_switch_tab",
    ErrorTmuxSessionCreation => "error_tmux_session_creation",
    ErrorTmuxSessionDiscovery => "error_tmux_session_discovery",
    FreeformUseTypedTarget => "freeform_use_typed_target",
    HintPalette => "hint_palette",
    HintPane => "hint_pane",
    HintNewTab => "hint_new_tab",
    HintQuit => "hint_quit",
    HintSplit => "hint_split",
    HintVerticalSplit => "hint_vertical_split",
    Language => "language",
    LanguageCurrent => "language_current",
    LanguageDetail => "language_detail",
    LanguageEnglish => "language_english",
    LanguageSimplifiedChinese => "language_simplified_chinese",
    LanguageSystem => "language_system",
    LayoutSyncing => "layout_syncing",
    Local => "local",
    LocalTmuxSessions => "local_tmux_sessions",
    MenuAbout => "menu_about",
    MenuClosePane => "menu_close_pane",
    MenuCloseWindow => "menu_close_window",
    MenuCommandPalette => "menu_command_palette",
    MenuCheckUpdates => "menu_check_updates",
    MenuComposer => "menu_composer",
    MenuCopy => "menu_copy",
    MenuDecreaseFontSize => "menu_decrease_font_size",
    MenuEdit => "menu_edit",
    MenuFile => "menu_file",
    MenuIncreaseFontSize => "menu_increase_font_size",
    MenuNewTab => "menu_new_tab",
    MenuNextPane => "menu_next_pane",
    MenuPaste => "menu_paste",
    MenuPreviousPane => "menu_previous_pane",
    MenuPreviousTab => "menu_previous_tab",
    MenuNextTab => "menu_next_tab",
    MenuQuit => "menu_quit",
    MenuResetFontSize => "menu_reset_font_size",
    MenuSelectAll => "menu_select_all",
    MenuSearchAllPanes => "menu_search_all_panes",
    MenuSplitAuto => "menu_split_auto",
    MenuSplitHorizontal => "menu_split_horizontal",
    MenuSplitVertical => "menu_split_vertical",
    MenuSwitchTab => "menu_switch_tab",
    MenuTabBarBottom => "menu_tab_bar_bottom",
    MenuTabBarTop => "menu_tab_bar_top",
    MenuSettings => "menu_settings",
    MenuSettingsAppearance => "menu_settings_appearance",
    MenuSettingsFont => "menu_settings_font",
    MenuSettingsShortcuts => "menu_settings_shortcuts",
    MenuSettingsProjects => "menu_settings_projects",
    MenuSettingsAll => "menu_settings_all",
    MenuAppearanceLight => "menu_appearance_light",
    MenuAppearanceDark => "menu_appearance_dark",
    MenuAppearanceSystem => "menu_appearance_system",
    SettingsFont => "settings_font",
    SettingsTitle => "settings_title",
    SettingsSubtitle => "settings_subtitle",
    SettingsSearchPlaceholder => "settings_search_placeholder",
    SettingsChange => "settings_change",
    SettingsFontPick => "settings_font_pick",
    SettingsFontMonospace => "settings_font_monospace",
    SettingsFontOther => "settings_font_other",
    SettingsFontSearch => "settings_font_search",
    SettingsShortcutsResetAll => "settings_shortcuts_reset_all",
    SettingsShortcutsPreset => "settings_shortcuts_preset",
    SettingsShortcutsPrimary => "settings_shortcuts_primary",
    SettingsShortcutsScope => "settings_shortcuts_scope",
    SettingsShortcutScopeGlobal => "settings_shortcuts_scope_global",
    SettingsShortcutPressKeys => "settings_shortcut_press_keys",
    SettingsShortcutConflict => "settings_shortcut_conflict",
    TabBarTopDetail => "tab_bar_top_detail",
    TabBarBottomDetail => "tab_bar_bottom_detail",
    MenuView => "menu_view",
    MovePaneToNewTab => "move_pane_to_new_tab",
    MenuWindow => "menu_window",
    NewSession => "new_session",
    NewSessionDetail => "new_session_detail",
    NewTab => "new_tab",
    NewTabDetail => "new_tab_detail",
    NewTabTooltip => "new_tab_tooltip",
    NextPane => "next_pane",
    NextPaneDetail => "next_pane_detail",
    Pane => "pane",
    PaneAccessibility => "pane_accessibility",
    PaneRenameAction => "pane_rename_action",
    PaneRenameCancel => "pane_rename_cancel",
    PaneRenameHint => "pane_rename_hint",
    PaneRenameTitle => "pane_rename_title",
    PaneSearchPlaceholder => "pane_search_placeholder",
    Panes => "panes",
    PreviousPane => "previous_pane",
    PreviousPaneDetail => "previous_pane_detail",
    QuitMuxterm => "quit_muxterm",
    QuitMuxtermDetail => "quit_muxterm_detail",
    RemoteDirectoryMessage => "remote_directory_message",
    SplitPaneHorizontal => "split_pane_horizontal",
    SplitPaneHorizontalDetail => "split_pane_horizontal_detail",
    SplitPaneVertical => "split_pane_vertical",
    SplitPaneVerticalDetail => "split_pane_vertical_detail",
    Ssh => "ssh",
    SshHosts => "ssh_hosts",
    ConnectOpening => "connect_opening",
    ConnectConnecting => "connect_connecting",
    StatusConnected => "status_connected",
    StatusConnecting => "status_connecting",
    StatusDisconnected => "status_disconnected",
    StatusReconnect => "status_reconnect",
    StatusError => "status_error",
    StatusExited => "status_exited",
    StatusUnknown => "status_unknown",
    StatusBarModeSwitchTo => "statusbar_mode_switch_to",
    StatusBarModeDetail => "statusbar_mode_detail",
    StatusAttention => "status_attention",
    Tabs => "tabs",
    TabsAccessibility => "tabs_accessibility",
    TerminalOutputSnippet => "terminal_output_snippet",
    TerminalPane => "terminal_pane",
    TogglePaneFullscreen => "toggle_pane_fullscreen",
    TogglePaneFullscreenDetail => "toggle_pane_fullscreen_detail",
    QuickConnectDetail => "quick_connect_detail",
    CmdPreferencesDetail => "cmd_preferences_detail",
    MenuIncreaseFontSizeDetail => "menu_increase_font_size_detail",
    MenuDecreaseFontSizeDetail => "menu_decrease_font_size_detail",
    MenuResetFontSizeDetail => "menu_reset_font_size_detail",
    SwitchToTab => "switch_to_tab",
    SwitchToLastTab => "switch_to_last_tab",
    SwitchToLastTabDetail => "switch_to_last_tab_detail",
    Theme => "theme",
    StatusBarModeToggle => "statusbar_mode_toggle",
    EnableSessionClipboard => "enable_session_clipboard",
    DisableSessionClipboard => "disable_session_clipboard",
    SessionClipboardDetail => "session_clipboard_detail",
    RenameTab => "rename_tab",
    RenameTabDetail => "rename_tab_detail",
    RenameWorkspace => "rename_workspace",
    RenameWorkspaceDetail => "rename_workspace_detail",
    MoveTabLeft => "move_tab_left",
    MoveTabLeftDetail => "move_tab_left_detail",
    MoveTabRight => "move_tab_right",
    MoveTabRightDetail => "move_tab_right_detail",
    WindowFullscreenEnter => "window_fullscreen_enter",
    WindowFullscreenEnterDetail => "window_fullscreen_enter_detail",
    WindowFullscreenExit => "window_fullscreen_exit",
    WindowFullscreenExitDetail => "window_fullscreen_exit_detail",
    FillDesktop => "fill_desktop",
    FillDesktopDetail => "fill_desktop_detail",
    CycleLayout => "cycle_layout",
    CycleLayoutDetail => "cycle_layout_detail",
    PreviousCommand => "previous_command",
    PreviousCommandDetail => "previous_command_detail",
    NextCommand => "next_command",
    NextCommandDetail => "next_command_detail",
    SearchPanes => "search_panes",
    SearchPanesDetail => "search_panes_detail",
    StatusBarMode => "statusbar_mode",
    MuxtermInfo => "muxterm_info",
    MuxtermInfoDetail => "muxterm_info_detail",
    ThemeSwitchTo => "theme_switch_to",
    ThemeDetail => "theme_detail",
    TmuxAttachPlaceholder => "tmux_attach_placeholder",
    TmuxAttached => "tmux_attached",
    TmuxCreateDetail => "tmux_create_detail",
    TmuxCreateNew => "tmux_create_new",
    TmuxDaysAgo => "tmux_days_ago",
    TmuxHoursAgo => "tmux_hours_ago",
    TmuxMinutesAgo => "tmux_minutes_ago",
    TmuxSecondsAgo => "tmux_seconds_ago",
    TmuxSessionDetail => "tmux_session_detail",
    TmuxUnknown => "tmux_unknown",
    TmuxWindows => "tmux_windows",
    WindowCloseHint => "window_close_hint",
    UpdateAvailable => "update_available",
    UpdateAvailableMessage => "update_available_message",
    UpdateInstallNow => "update_install_now",
    UpdateInstalling => "update_installing",
    UpdateInstalledRestart => "update_installed_restart",
    UpdateUpToDate => "update_up_to_date",
    UpdateChecking => "update_checking",
    UpdateFailed => "update_failed",
    UpdateCheckNow => "update_check_now",
    UpdateRetry => "update_retry",
    SettingsUpdate => "settings_update",
    SettingsUpdateAutoCheck => "settings_update_auto_check",
    SettingsUpdateManifestUrl => "settings_update_manifest_url",
    SettingsVersion => "settings_version",
    SettingsVersionDescription => "settings_version_description",
    VersionCurrent => "version_current",
    VersionLatest => "version_latest",
    VersionPublishedAt => "version_published_at",
    VersionInstall => "version_install",
    VersionRefresh => "version_refresh",
    VersionForceRefresh => "version_force_refresh",
    VersionLoading => "version_loading",
    VersionEmpty => "version_empty",
    VersionNoAsset => "version_no_asset",
    VersionPrerelease => "version_prerelease",
    VersionInstalledNotice => "version_installed_notice",
    VersionRestartNow => "version_restart_now",
    VersionRestartLater => "version_restart_later",
    VersionPhaseDownloading => "version_phase_downloading",
    VersionPhaseVerifying => "version_phase_verifying",
    VersionPhaseExtracting => "version_phase_extracting",
    VersionPhaseInstalling => "version_phase_installing",
    VersionPhaseRestarting => "version_phase_restarting",
    VersionUnsupported => "version_unsupported",
    VersionInstallFailed => "version_install_failed",
    VersionError => "version_error",
    VersionBusy => "version_busy",
    VersionBadgeCurrent => "version_badge_current",
    VersionBadgeLatest => "version_badge_latest",
    VersionProgress => "version_progress",
    VersionSelectHint => "version_select_hint",
    VersionSelected => "version_selected",
    VersionDone => "version_done",
    VersionUsageRange => "version_usage_range",
    VersionUsageSessions => "version_usage_sessions",
    VersionUsageNever => "version_usage_never",
    VersionDurationDays => "version_duration_days",
    VersionDurationHours => "version_duration_hours",
    VersionDurationMinutes => "version_duration_minutes",
    VersionDurationUnderMinute => "version_duration_under_minute",
}

/// 简写别名：平台模块可以使用 `Key::CommandPalette`，不暴露 JSON 字符串。
#[allow(unused_imports)]
pub use TextKey as Key;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    System,
    English,
    SimplifiedChinese,
}

impl Language {
    pub const ALL: [Self; 3] = [Self::System, Self::English, Self::SimplifiedChinese];

    pub fn from_tag(tag: &str) -> Self {
        if tag
            .split(['-', '_', '.', '@'])
            .next()
            .is_some_and(|part| part.eq_ignore_ascii_case("zh"))
        {
            Self::SimplifiedChinese
        } else {
            Self::English
        }
    }

    pub const fn tag(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::English => "en",
            Self::SimplifiedChinese => "zh-CN",
        }
    }

    fn resolved(self) -> Self {
        match self {
            Self::System => detect_language(),
            language => language,
        }
    }
}

static CURRENT_LANGUAGE: OnceLock<RwLock<Language>> = OnceLock::new();

fn language_cell() -> &'static RwLock<Language> {
    CURRENT_LANGUAGE.get_or_init(|| RwLock::new(Language::System))
}

/// 当前进程的界面语言。默认是 `System`，每次取文案时按
/// `MUXTERM_LANG`、`LC_ALL`、`LC_MESSAGES`、`LANG` 顺序检测，无法识别时使用
/// English；这样系统语言变化后无需重启进程即可重新解析。
pub fn current_language() -> Language {
    match language_cell().read() {
        Ok(language) => *language,
        Err(poisoned) => *poisoned.into_inner(),
    }
}

/// 当前语言选择解析后的界面语言；`System` 会重新读取环境语言。
pub fn resolved_language() -> Language {
    current_language().resolved()
}

/// 设置当前进程的界面语言。
pub fn set_language(language: Language) {
    match language_cell().write() {
        Ok(mut current) => *current = language,
        Err(poisoned) => *poisoned.into_inner() = language,
    }
}

/// 返回当前语言的文案；缺失 key 时返回 key 本身，避免 UI 因 catalog 问题 panic。
pub fn tr(key: TextKey) -> String {
    tr_in(current_language(), key)
}

/// 借用常驻 catalog 文案，供 GTK 标签与静态说明使用，避免重复分配。
pub fn tr_static(key: TextKey) -> &'static str {
    catalog(current_language())
        .get(key.as_str())
        .or_else(|| catalog(Language::English).get(key.as_str()))
        .map(String::as_str)
        .unwrap_or_else(|| key.as_str())
}

/// 使用指定语言取文案，适合测试和生成平台选项。
pub fn tr_in(language: Language, key: TextKey) -> String {
    catalog(language)
        .get(key.as_str())
        .or_else(|| catalog(Language::English).get(key.as_str()))
        .cloned()
        .unwrap_or_else(|| key.as_str().to_string())
}

/// 取文案并替换 `{{name}}` 占位符。
pub fn tr_args(key: TextKey, args: &[(&str, &str)]) -> String {
    let mut text = tr(key);
    for (name, value) in args {
        text = text.replace(&format!("{{{{{name}}}}}"), value);
    }
    text
}

fn detect_language() -> Language {
    ["MUXTERM_LANG", "LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|value| Language::from_tag(&value))
        .next()
        .unwrap_or(Language::English)
}

fn catalog(language: Language) -> &'static HashMap<String, String> {
    static EN: OnceLock<HashMap<String, String>> = OnceLock::new();
    static ZH_CN: OnceLock<HashMap<String, String>> = OnceLock::new();
    match language.resolved() {
        // `detect_language` 当前只返回具体 catalog；保留无害 fallback，避免
        // 外部新增语言来源时 catalog 读取路径变成 panic。
        Language::System => EN.get_or_init(|| load(include_str!("locales/en.json"))),
        Language::English => EN.get_or_init(|| load(include_str!("locales/en.json"))),
        Language::SimplifiedChinese => {
            ZH_CN.get_or_init(|| load(include_str!("locales/zh-CN.json")))
        }
    }
}

fn load(raw: &str) -> HashMap<String, String> {
    // catalog 是嵌入资源，解析失败时使用空 catalog；tr_in 会回退到英文，
    // 英文也失败时返回 typed key 名称，保证 UI 报错而不是 panic。
    serde_json::from_str(raw).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;

    static LANGUAGE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn catalogs_have_the_same_keys() {
        let expected: HashSet<_> = TextKey::ALL.iter().map(|key| key.as_str()).collect();
        let en = catalog(Language::English);
        let zh = catalog(Language::SimplifiedChinese);
        let en_keys: HashSet<_> = en.keys().map(String::as_str).collect();
        let zh_keys: HashSet<_> = zh.keys().map(String::as_str).collect();
        assert_eq!(expected, en_keys);
        assert_eq!(expected, zh_keys);
    }

    #[test]
    fn language_tags_and_arguments_are_stable() {
        let _guard = LANGUAGE_TEST_LOCK.lock().unwrap();
        assert_eq!(
            Language::from_tag("zh_CN.UTF-8"),
            Language::SimplifiedChinese
        );
        assert_eq!(Language::from_tag("en_US.UTF-8"), Language::English);
        assert_eq!(tr_in(Language::English, Key::TmuxWindows), "{{count}} tabs");
        set_language(Language::English);
        assert_eq!(tr_args(Key::TmuxWindows, &[("count", "3")]), "3 tabs");
        assert_eq!(
            tr_args(Key::DefaultNameHint, &[("name", "muxterm")]),
            "Default: muxterm"
        );
        assert!(!tr_args(Key::ThemeSwitchTo, &[("theme", "Dark")]).contains("{{"));
        assert_eq!(Language::System.tag(), "system");
        assert!(!tr(Key::CommandPalette).is_empty());
    }

    #[test]
    fn switching_language_changes_existing_key_lookup_immediately() {
        let _guard = LANGUAGE_TEST_LOCK.lock().unwrap();
        set_language(Language::English);
        assert_eq!(tr(Key::CommandPalette), "Command Palette");

        set_language(Language::SimplifiedChinese);
        assert_eq!(tr(Key::CommandPalette), "命令面板");

        // 测试不能把全局语言状态留在中文，避免影响同进程后续测试或调用方。
        set_language(Language::English);
    }

    #[test]
    fn malformed_catalog_falls_back_without_panic() {
        assert!(load("{not-json").is_empty());
    }
}
