#ifndef muxterm_h
#define muxterm_h

#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>

// ── C 友好类型 ──

struct CStateChange {
    uint32_t type_;        // 0=PaneOutput, 1=TabAdded, 2=TabClosed, ...
    uint32_t pane_id;
    uint32_t tab_id;
    uint32_t window_id;
    const uint8_t* data;
    size_t data_len;
    const char* name;
};

// W4：带 WorkspaceId 的 additive 事件 wrapper（window_id 仍为 0）。
struct CWorkspaceStateChange {
    const char* workspace_id;
    struct CStateChange event;
};

struct CTask {
    uint32_t type_;        // 0=SplitPane, 1=NewTab, 2=SwitchTab, ... 9=Detach
    uint32_t target_pane;
    uint32_t target_tab;
    uint32_t dir;          // 0=horizontal, 1=vertical
    const char* name;
};

struct CTab {
    uint32_t id;
    const char* name;
    uint8_t is_active;
};

struct CPane {
    uint32_t id;
    uint16_t cols;
    uint16_t rows;
    const char* title;
    uint8_t is_active;
};

struct CLayoutNode {
    uint32_t type_;        // 0=leaf, 1=split_h, 2=split_v
    uint32_t pane_id;
    uint32_t ratio;        // 0-1000
    const struct CLayoutNode* first;
    const struct CLayoutNode* second;
};

// ── 常量（与 src/core/ffi/types.rs 对齐；Rust 侧未导出符号，用宏定义）──
#define STATE_PANE_OUTPUT         0u
#define STATE_TAB_ADDED           1u
#define STATE_TAB_CLOSED          2u
#define STATE_LAYOUT_CHANGED      3u
#define STATE_PANE_ADDED          4u
#define STATE_PANE_CLOSED         5u
#define STATE_ACTIVE_TAB_CHANGED  6u
#define STATE_ACTIVE_PANE_CHANGED 7u
#define STATE_TAB_RENAMED         8u
#define STATE_PANE_RESIZED        9u
#define STATE_BACKEND_STATUS      10u
#define STATE_STATUS_SUBSCRIPTION 11u
#define STATE_WORKSPACE_RENAMED   12u
#define STATE_POOL_CHANGED        13u
#define STATE_PANE_SNAPSHOT       14u
#define STATE_PANE_AGENT_CHANGED  15u
#define STATE_PANE_HISTORY        17u
#define STATE_TAB_ORDER_CHANGED   18u
#define STATE_PANE_FRAME          19u
#define STATE_PANE_TITLE_CHANGED  20u
#define STATE_CLIPBOARD_WRITE     21u
#define STATE_OTHER               99u

#define TASK_SPLIT_PANE  0u
#define TASK_NEW_TAB     1u
#define TASK_SWITCH_TAB  2u
#define TASK_CLOSE_PANE  3u
#define TASK_CLOSE_TAB   4u
#define TASK_NEXT_PANE   5u
#define TASK_PREV_PANE   6u
#define TASK_SHUTDOWN    7u
#define TASK_SWITCH_PANE 8u
#define TASK_DETACH      9u
#define TASK_TOGGLE_PANE_FULLSCREEN 10u
#define TASK_MOVE_TAB 11u
#define TASK_MOVE_WINDOW TASK_MOVE_TAB
#define TASK_BREAK_PANE 12u
#define TASK_REFRESH_TABS 13u
#define TASK_RENAME_TAB 14u
#define TASK_RENAME_WORKSPACE 15u
#define TASK_REQUEST_PANE_SNAPSHOT 16u
#define TASK_SCROLL_PANE 17u
#define TASK_JOIN_PANE 18u
#define TASK_SWAP_PANE 19u
#define TASK_CYCLE_LAYOUT 20u

#define DIR_HORIZONTAL 0u
#define DIR_VERTICAL   1u
#define TAB_MOVE_BEFORE 0u
#define TAB_MOVE_AFTER  1u

#define LAYOUT_LEAF    0u
#define LAYOUT_SPLIT_H 1u
#define LAYOUT_SPLIT_V 2u

// ── 生命周期（W7：MuxtermHandle = WorkspacePool）──
struct MuxtermHandle;
// 新产品入口：创建不预开 Workspace 的 Catalog handle。
struct MuxtermHandle* muxterm_catalog_new(void);
// deprecated 转发：建池并打开一个工作区（macOS 暂用）。
struct MuxtermHandle* muxterm_new(const char* backend_type, const char* socket, const char* session);
// deprecated 转发：一步建连（macOS 暂用）。
struct MuxtermHandle* muxterm_new_connect(
    const char* backend_type, const char* socket, const char* session,
    const char* ssh_alias, const char* start_directory);
// 与 muxterm_new_connect 相同；cols/rows 为初始 tmux control-client 网格，
// 传 0 使用兼容默认值。
struct MuxtermHandle* muxterm_new_connect_sized(
    const char* backend_type, const char* socket, const char* session,
    const char* ssh_alias, const char* start_directory,
    uint16_t cols, uint16_t rows);
void muxterm_free(struct MuxtermHandle* h);
int muxterm_connect(struct MuxtermHandle* h);
int muxterm_workspace_reconnect(struct MuxtermHandle* h, const char* workspace_id);
int muxterm_shutdown(struct MuxtermHandle* h);
int muxterm_detach(struct MuxtermHandle* h);
int muxterm_init_logging(const char* log_file, const char* level);
void muxterm_log_message(const char* level, const char* message);
char* muxterm_resolve_launch_log_json(const char* config_path, int cli_debug, const char* cli_log_file);
char* muxterm_build_info_json(void);

// ── Workspace 池（W7 新接口）──
int muxterm_workspace_open(
    struct MuxtermHandle* h,
    const char* transport, const char* alias, const char* session,
    const char* runtime, const char* path, const char* socket);
char* muxterm_workspace_open_target_json(
    struct MuxtermHandle* h, const char* target_json, const char* intent);
char* muxterm_candidates_json(struct MuxtermHandle* h, uint32_t recent_limit);
char* muxterm_open_json(struct MuxtermHandle* h, const char* request_json);
// Nonblocking open. Poll on the handle owner thread; pending=true means retry later.
char* muxterm_open_start_json(struct MuxtermHandle* h, const char* request_json);
char* muxterm_open_poll_json(struct MuxtermHandle* h, bool activate);
/* PNG bytes are copied before return. Poll pastes the target path into the original pane, without Enter. */
char* muxterm_image_paste_start_json(struct MuxtermHandle* h, const char* workspace, uint32_t pane, const uint8_t* png, size_t len);
/* Same storage, but poll only returns the path; the pane receives nothing (composer). */
char* muxterm_image_store_start_json(struct MuxtermHandle* h, const char* workspace, uint32_t pane, const uint8_t* png, size_t len);
/* pending=true means the transfer is still running. injected tells whether the pane already got the path. */
char* muxterm_image_paste_poll_json(struct MuxtermHandle* h);
int32_t muxterm_workspace_session_clipboard_permission(struct MuxtermHandle* h, const char* workspace, int32_t change);
char* muxterm_workspace_session_clipboard_poll_json(struct MuxtermHandle* h, const char* workspace, uint16_t cols, uint16_t rows);
char* muxterm_workspace_list(struct MuxtermHandle* h);
int muxterm_workspace_activate(struct MuxtermHandle* h, const char* id);
int muxterm_workspace_close(struct MuxtermHandle* h, const char* id);
char* muxterm_workspace_ssh_ports_json(struct MuxtermHandle* h, const char* workspace_id);
char* muxterm_workspace_ports_json(struct MuxtermHandle* h, const char* workspace_id);
char* muxterm_workspace_manual_port_forward_json(
    struct MuxtermHandle* h, const char* workspace_id, uint32_t target_port, bool allow_lan);
char* muxterm_workspace_manual_port_stop_json(
    struct MuxtermHandle* h, const char* workspace_id, uint32_t target_port);
char* muxterm_workspace_ssh_port_forward(
    struct MuxtermHandle* h, const char* workspace_id, uint32_t remote_port);
char* muxterm_workspace_ssh_port_forward_with_access(
    struct MuxtermHandle* h, const char* workspace_id, uint32_t remote_port, bool allow_lan);
int muxterm_workspace_ssh_port_ignore(
    struct MuxtermHandle* h, const char* workspace_id, uint32_t remote_port);
int muxterm_workspace_ssh_port_stop(
    struct MuxtermHandle* h, const char* workspace_id, uint32_t remote_port);
char* muxterm_workspace_update_start_json(struct MuxtermHandle* h, const char* workspace_id);
char* muxterm_workspace_updates_json(struct MuxtermHandle* h);
char* muxterm_workspace_traffic_json(struct MuxtermHandle* h, const char* workspace_id);

// ── Core-owned configuration transactions ──
// Each function returns a JSON envelope allocated by Rust; release it with
// muxterm_free_string. Patch is an RFC 6902-style JSON array.
char* muxterm_config_describe_json(struct MuxtermHandle* h);
char* muxterm_config_validate_json(const char* path);
char* muxterm_config_begin_json(struct MuxtermHandle* h);
char* muxterm_config_patch_json(
    struct MuxtermHandle* h, const char* transaction, const char* patch_json);
char* muxterm_config_commit_json(struct MuxtermHandle* h, const char* transaction);
char* muxterm_config_cancel_json(struct MuxtermHandle* h, const char* transaction);
char* muxterm_config_reload_json(struct MuxtermHandle* h);
char* muxterm_config_events_json(struct MuxtermHandle* h);

// ── 命令执行 ──
int muxterm_execute(struct MuxtermHandle* h, const struct CTask* task);
int muxterm_execute_workspace(struct MuxtermHandle* h, const char* workspace_id, const struct CTask* task);
int muxterm_send_named_key(struct MuxtermHandle* h, uint32_t pane_id, const char* key);
int muxterm_send_input(struct MuxtermHandle* h, uint32_t pane_id, const uint8_t* data, size_t len);
int muxterm_send_input_quiet(struct MuxtermHandle* h, uint32_t pane_id, const uint8_t* data, size_t len);
int muxterm_workspace_send_input(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, const uint8_t* data, size_t len);
int muxterm_workspace_send_input_quiet(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, const uint8_t* data, size_t len);
// Interactive: 0 accepted, 1 retry later (not accepted), -1 rejected.
int muxterm_workspace_try_queue_input(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, const uint8_t* data, size_t len, bool quiet, bool hover);
int muxterm_report_pane_colours(struct MuxtermHandle* h, uint32_t pane_id, const char* fg_hex, const char* bg_hex);
int muxterm_report_all_pane_colours(struct MuxtermHandle* h, const char* fg_hex, const char* bg_hex);
int muxterm_workspace_report_pane_colours(
    struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id,
    const char* fg_hex, const char* bg_hex);
int muxterm_workspace_report_all_pane_colours(
    struct MuxtermHandle* h, const char* workspace_id,
    const char* fg_hex, const char* bg_hex);
int muxterm_resize_pane(struct MuxtermHandle* h, uint32_t pane_id, uint16_t cols, uint16_t rows);
int muxterm_resize_client(struct MuxtermHandle* h, uint16_t cols, uint16_t rows);
int muxterm_workspace_resize_pane(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, uint16_t cols, uint16_t rows);
int muxterm_workspace_resize_client(struct MuxtermHandle* h, const char* workspace_id, uint16_t cols, uint16_t rows);
int muxterm_status_subscription_active(struct MuxtermHandle* h);
int muxterm_resize_pane_axis(struct MuxtermHandle* h, uint32_t pane_id, uint32_t axis, uint16_t size);
int muxterm_workspace_resize_pane_axis(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, uint32_t axis, uint16_t size);

// ── 事件轮询 ──
int muxterm_poll_events(struct MuxtermHandle* h, struct CStateChange* out, int max_count);
int muxterm_poll_workspace_events(struct MuxtermHandle* h, struct CWorkspaceStateChange* out, int max_count);

// ── 状态查询 ──
int muxterm_get_tabs(struct MuxtermHandle* h, struct CTab* out, int max_count);
int muxterm_get_panes(struct MuxtermHandle* h, uint32_t tab_id, struct CPane* out, int max_count);
int muxterm_get_pane_output(struct MuxtermHandle* h, uint32_t pane_id, uint8_t* buf, size_t buf_len);
int muxterm_get_layout(struct MuxtermHandle* h, uint32_t tab_id, struct CLayoutNode* out);
int muxterm_workspace_get_tabs(struct MuxtermHandle* h, const char* workspace_id, struct CTab* out, int max_count);
int muxterm_workspace_get_panes(struct MuxtermHandle* h, const char* workspace_id, uint32_t tab_id, struct CPane* out, int max_count);
int muxterm_workspace_get_pane_output(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, uint8_t* buf, size_t buf_len);
int muxterm_workspace_get_layout(struct MuxtermHandle* h, const char* workspace_id, uint32_t tab_id, struct CLayoutNode* out);

// ── 搜索 / 注意力 / 历史（W14/W16 跨平台契约）──
char* muxterm_search_all(struct MuxtermHandle* h, const char* query);
char* muxterm_attention_snapshot(struct MuxtermHandle* h);
// 注意力状态指纹：前端每帧只查这个值，没变就不拉整池快照 JSON。
uint64_t muxterm_attention_revision(struct MuxtermHandle* h);
char* muxterm_activity_snapshot_json(struct MuxtermHandle* h);
char* muxterm_activity_take_events_json(struct MuxtermHandle* h);
int muxterm_attention_configure_json(struct MuxtermHandle* h, const char* config_json);
char* muxterm_attention_take_notifications(struct MuxtermHandle* h);
int muxterm_attention_on_became_visible(struct MuxtermHandle* h, uint32_t pane_id);
int muxterm_attention_acknowledge(struct MuxtermHandle* h, uint32_t pane_id);
int muxterm_attention_set_process_name(struct MuxtermHandle* h, uint32_t pane_id, const char* name);
int muxterm_attention_mute(struct MuxtermHandle* h, uint32_t pane_id, uint64_t seconds);
int muxterm_pane_viewport(struct MuxtermHandle* h, uint32_t pane_id);
int muxterm_set_pane_viewport(struct MuxtermHandle* h, uint32_t pane_id, uint32_t offset);
int muxterm_pane_history_max_offset(struct MuxtermHandle* h, uint32_t pane_id, uint32_t rows);
char* muxterm_pane_command_marks_json(struct MuxtermHandle* h, uint32_t pane_id);
int64_t muxterm_pane_latest_line_seq(struct MuxtermHandle* h, uint32_t pane_id);
int muxterm_pane_viewport_for_seq(struct MuxtermHandle* h, uint32_t pane_id, uint64_t seq);
char* muxterm_pane_last_n_lines(struct MuxtermHandle* h, uint32_t pane_id, uint32_t n);
int muxterm_workspace_pane_viewport(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id);
int muxterm_workspace_set_pane_viewport(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, uint32_t offset);
int muxterm_workspace_pane_history_max_offset(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, uint32_t rows);
char* muxterm_workspace_pane_command_marks_json(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id);
int64_t muxterm_workspace_pane_latest_line_seq(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id);
int muxterm_workspace_pane_viewport_for_seq(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, uint64_t seq);
char* muxterm_workspace_pane_last_n_lines(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, uint32_t n);

int muxterm_workspace_attention_on_became_visible(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id);
int muxterm_workspace_attention_acknowledge(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id);
int muxterm_workspace_attention_set_process_name(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, const char* name);
int muxterm_workspace_attention_mute(struct MuxtermHandle* h, const char* workspace_id, uint32_t pane_id, uint64_t seconds);

// ── 无状态 discovery（由 core 读取 SSH config / 查询 tmux）──
// 返回 malloc 风格的 JSON 字符串，调用 muxterm_free_string 释放。
char* muxterm_runtime_list_json(struct MuxtermHandle* h);
char* muxterm_discover_sessions_json(
    struct MuxtermHandle* h, const char* transport, const char* target);
char* muxterm_discover_ssh_hosts_json(const char* config_path);
char* muxterm_list_dir_json(
    const char* backend_type,
    const char* target,
    const char* config_path,
    const char* path,
    uint32_t timeout_ms
);
char* muxterm_discover_workspaces_json(
    const char* backend_type,
    const char* target,
    const char* socket,
    const char* config_path,
    uint32_t timeout_ms
);
// deprecated 别名（W7 改名）。
char* muxterm_discover_tmux_sessions_json(
    const char* backend_type,
    const char* target,
    const char* socket,
    const char* config_path,
    uint32_t timeout_ms
);
char* muxterm_status_snapshot_json(
    const char* backend_type,
    const char* target,
    const char* socket,
    const char* session
);
char* muxterm_workspace_create(
    const char* backend_type,
    const char* target,
    const char* socket,
    const char* config_path,
    const char* session,
    const char* directory,
    uint32_t timeout_ms
);
// deprecated 别名（W7 改名）。
char* muxterm_create_tmux_session_json(
    const char* backend_type,
    const char* target,
    const char* socket,
    const char* config_path,
    const char* session,
    const char* directory,
    uint32_t timeout_ms
);
void muxterm_free_string(char* value);

// ── 客户端自更新 ──
// Core 负责检查发布、下载、校验与安装；前端只渲染提醒与按钮。
// 返回值都是 JSON，非 NULL，用完必须 muxterm_free_string。
char* muxterm_update_status_json(struct MuxtermHandle* h);
char* muxterm_update_check_json(struct MuxtermHandle* h);
char* muxterm_update_install_json(struct MuxtermHandle* h);
char* muxterm_update_take_events_json(struct MuxtermHandle* h);

// ── 设置页版本切换（Linux / macOS / Windows）──
// 列出 GitHub releases、安装指定版本、重启。异步结果通过 status/events 观察。
// refresh 走 ETag 条件请求；refresh_force 绕过缓存完整拉取。
char* muxterm_version_status_json(struct MuxtermHandle* h);
char* muxterm_version_usage_start_json(struct MuxtermHandle* h);
char* muxterm_version_refresh_json(struct MuxtermHandle* h);
char* muxterm_version_refresh_cached_json(struct MuxtermHandle* h);
char* muxterm_version_refresh_force_json(struct MuxtermHandle* h);
char* muxterm_version_install_json(struct MuxtermHandle* h, const char* version);
char* muxterm_version_restart_json(struct MuxtermHandle* h);
char* muxterm_version_take_events_json(struct MuxtermHandle* h);

#endif /* muxterm_h */
