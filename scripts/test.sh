#!/usr/bin/env bash
# 本地测试入口：一次编译、一起跑，与 CI 各 job 的命令一一对应。
#
#   scripts/test.sh run core    # core/tui + ffi 全部测试（含 four-mode 矩阵）
#   scripts/test.sh run gpui    # GPUI 前端：fmt/clippy + headless 测试 + release 构建
#   scripts/test.sh run gpui-cross  # GPUI 跨平台门禁：无 tmux 依赖，Linux/Windows 跑这一条
#   scripts/test.sh run platform    # 平台专属不变量（路径/IPC/shell/终止进程），三平台各跑一次
#   scripts/test.sh run linux   # GTK e2e 全部测试（xvfb）
#   scripts/test.sh run macos   # macOS ffi + Swift 测试（需 macOS）
#
# 纪律：tmux/herdr 测试全部走隔离 named session（-L muxterm-test-* /
# --session muxterm-test-*），绝不碰用户默认 server/session。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

THREADS="${MUXTERM_TEST_THREADS:-1}"
TEST_ZDOTDIR=""

run_architecture() {
    bash "$ROOT/scripts/check-architecture.sh"
}

# tmux inherits the runner user's login shell.  Keep zsh parity with local
# development while isolating startup files: runner images may carry a
# .zshrc that runs compinit and emits an interactive security prompt into the
# pane byte stream, which would corrupt tests that assert exact frame bytes.
prepare_test_shell() {
    if ! command -v zsh >/dev/null 2>&1; then
        return
    fi
    if [ -n "${MUXTERM_TEST_ZDOTDIR:-}" ]; then
        export ZDOTDIR="$MUXTERM_TEST_ZDOTDIR"
        export SHELL="$(command -v zsh)"
        return
    fi
    TEST_ZDOTDIR="$(mktemp -d "${TMPDIR:-/tmp}/muxterm-test-zsh.XXXXXX")"
    chmod 700 "$TEST_ZDOTDIR"
    # Stop both global and user zsh startup files after .zshenv.  The empty
    # files make the contract explicit for interactive and login variants.
    printf '%s\n' 'unsetopt rcs' > "$TEST_ZDOTDIR/.zshenv"
    : > "$TEST_ZDOTDIR/.zprofile"
    : > "$TEST_ZDOTDIR/.zshrc"
    : > "$TEST_ZDOTDIR/.zlogin"
    export ZDOTDIR="$TEST_ZDOTDIR"
    export SHELL="$(command -v zsh)"
    trap 'if [ -n "${TEST_ZDOTDIR:-}" ] && [ -d "$TEST_ZDOTDIR" ]; then rm -rf -- "$TEST_ZDOTDIR"; fi' EXIT
}

usage() {
    sed -n '2,8p' "${BASH_SOURCE[0]}"
    exit 1
}

run_core() {
    run_architecture
    cargo fmt --all -- --check
    cargo clippy --no-default-features --features tui,test-harness -- -D warnings

    # 一次编译、一起跑：lib/bins + 全部集成测试 target。
    cargo test --no-default-features --features tui,test-harness --lib --bins \
        -- --test-threads="$THREADS"
    # 平台专属不变量也进统一入口：本地跑 `run core` 就能发现路径 / IPC 回归。
    cargo test --no-default-features --features tui,test-harness \
        --test platform \
        -- --test-threads="$THREADS"
    cargo test --no-default-features --features tui,test-harness \
        --test cli_integration \
        --test tmux_backend_integration \
        --test tui_integration \
        --test herdr_session_contract \
        --test herdr_feature_contract \
        --test herdr_locale_contract \
        --test herdr_runtime_update \
        --test tmux_locale_contract \
        --test herdr_authority_contract \
        --test herdr_stability_contract \
        --test herdr_protocol_compat \
        --test herdr_multi_workspace_contract \
        --test herdr_worktree_contract \
        --test existing_ssh_contract \
        --test runtime_transport_matrix_contract \
        -- --test-threads="$THREADS"

    cargo test --no-default-features --features ffi,test-harness \
        --test sendkeys_regression \
        --test split_regression \
        --test tui_split_ffi_regression \
        --test tui_wizard_ffi_regression \
        --test tui_wizard_ssh_ffi_regression \
        --test ffi_tmux_discovery \
        --test ssh_no_fallback \
        --test ssh_transport_unit \
        --test four_mode_integration \
        --test version_switch_integration \
        --test version_usage_ffi \
        -- --test-threads="$THREADS"
}

run_linux() {
    run_architecture
    cargo clippy --features gtk,test-harness -- -D warnings
    cargo check --features gtk,test-harness

    # 一次编译、一起跑：全部 GTK e2e target（xvfb 下 --test-threads=1）。
    # GDK_DISABLE：禁用 GDK GL API，规避 xvfb/Mesa 下连续建窗销毁的
    # GL context double-free（SIGABRT；见 docs/HERDR-RUNTIME-STABILITY.md §GL）。
    # --jobs 1：多个 GTK target 共享同一个 Xvfb，串行跑避免窗口/GL 资源竞争。
    # xvfb-run 自带 set -e，其 kill 已退出的 Xvfb 会误报失败；必须捕获
    # cargo test 的真实退出码后再退出（否则全绿也可能 EXIT=1）。
    # 首选 -d/--auto-display（displayfd 探测空闲 display）：残留 Xvfb
    # 进程的 lock 可能已清理，-a 会撞上被占用的 display 导致新 Xvfb 立即
    # 退出（kill 失败 + EXIT=1）。但 Ubuntu 24.04 的 xvfb 21.1.12 包
    # 不支持 -d（CI 上直接报 invalid option）；探测能力后回退 -a（CI 是
    # 干净 runner，无残留 lock 问题）。
    local xvfb_opts=-d
    if ! xvfb-run --help 2>&1 | grep -q -- '--auto-display'; then
        xvfb_opts=-a
    fi
    set +e
    xvfb-run "$xvfb_opts" env GTK_A11Y=none GDK_DISABLE=gl-api,gles-api cargo test --features gtk,test-harness --jobs 1 \
        --test linux_gtk_integration \
        --test linux_herdr_e2e \
        --test linux_herdr_switch_e2e \
        --test linux_herdr_worktree_e2e \
        --test linux_herdr_ssh_e2e \
        --test linux_herdr_agent_e2e \
        --test herdr_direct_reattach \
        --test linux_herdr_authority_e2e \
        --test linux_catalog_ssh_e2e \
        --test linux_existing_e2e \
        --test linux_fault_e2e \
        --test linux_scroll_wheel_e2e \
        --test linux_zoom_input_e2e \
        --test linux_panel_e2e \
        --test linux_render_e2e \
        --test linux_attach_history_e2e \
        --test linux_pane_history_integration \
        --test linux_attention_semantics_e2e \
        --test linux_search_e2e \
        --test linux_runtime_transport_matrix_e2e \
        --test linux_titlebar_sidebar_e2e \
        --test linux_config_hot_apply_e2e \
        --test linux_ssh_pause_resume_e2e \
        --test linux_hidden_workspace_activity_e2e \
        -- --test-threads="$THREADS"
    RETVAL=$?
    set -e
    echo "run linux: cargo test exit=$RETVAL" >&2
    return "$RETVAL"
}

run_macos() {
    run_architecture
    # macOS 发布物包含跨平台 TUI；必须在 macOS target 上实际解析并编译
    # crossterm / ratatui，避免依赖误落入 Linux-only 表后直到发布才失败。
    cargo check --no-default-features --features tui,test-harness
    cargo build --release --no-default-features --features ffi,test-harness
    cargo test --no-default-features --features ffi,test-harness \
        --test macos_integration -- --test-threads="$THREADS"
    cargo test --no-default-features --features ffi,test-harness \
        --test macos_e2e -- --test-threads="$THREADS"

    # Swift 侧（headless unit tests），需 macOS + Xcode。
    if [[ "$(uname -s)" == "Darwin" ]]; then
        mkdir -p src/frontend/macos/Vendor
        ln -sfn "$PWD/target/release/libmuxterm.a" src/frontend/macos/Vendor/libmuxterm.a
        (cd src/frontend/macos && ../../../scripts/patch-swiftterm.sh)
        # 先构建 AppKit executable，再跑 headless tests；否则 SettingsWindow 等
        # app-only 源文件的语法错误可能被 swift test 的测试目标选择漏掉。
        (cd src/frontend/macos && swift build)
        (cd src/frontend/macos && swift test --disable-swift-testing)
    else
        echo "run macos 需要 macOS；跳过 Swift 测试" >&2
    fi
}

run_gpui() {
    run_architecture
    cargo fmt --all -- --check
    cargo clippy --no-default-features --features gpui --lib -- -D warnings

    # headless GPUI 测试。原生窗口用例（gpui_settings_native 需
    # MUXTERM_NATIVE_UI_TESTS=1、gpui_native_shortcuts 要 NSApplication 真事件循环）
    # 不进 CI。
    # 只跑 frontend 模块：core/runtime 的 tmux 用例归 ci-core，GPUI job 不装
    # tmux 也要能跑；`--lib frontend::` 仍覆盖 gpui 与共享的 command_queue/utils。
    cargo test --no-default-features --features gpui --lib frontend:: -- --test-threads="$THREADS"
    cargo test --no-default-features --features gpui \
        --test gpui_acceptance \
        --test gpui_acceptance_herdr \
        --test gpui_chrome \
        --test gpui_harness_smoke \
        --test gpui_platform \
        --test gpui_reported_regressions \
        --test gpui_surface_e2e \
        --test gpui_surface_events \
        --test gpui_workspace_picker \
        -- --test-threads="$THREADS"
    cargo test --no-default-features --features gpui,test-harness \
        --test gpui_version_settings \
        -- --test-threads="$THREADS"

    # 发布 profile 也要能编过（release-only cfg 比 debug 测试更容易漏）。
    cargo build --release --no-default-features --features gpui
}

# 跨平台门禁：Linux / Windows 原生 runner 用这一条。
#
# 与 `run_gpui` 的差别：不跑依赖 tmux/herdr 的 acceptance 套件（那两个后端
# 在 Windows 上不存在），也不假定 macOS 的像素基线。跑的是：
# - fmt / clippy（三平台同一份 lint 阈值）
# - frontend 单元测试（平台差异表、菜单条状态机、快捷键归一化…）
# - 无头 UI 验收：菜单条、快捷键、布局（`gpui_platform` / `gpui_chrome`）
# - release profile 构建（release-only cfg 比 debug 更容易漏）
run_gpui_cross() {
    run_architecture
    cargo fmt --all -- --check
    cargo clippy --no-default-features --features gpui --lib -- -D warnings

    cargo test --no-default-features --features gpui --lib frontend:: -- --test-threads="$THREADS"
    cargo test --no-default-features --features gpui --lib tab_input_regression -- --test-threads="$THREADS"
    cargo test --no-default-features --features gpui --lib runtime::herdr::input::tests -- --test-threads="$THREADS"
    # 打开 / 选择器 / 报障回归不依赖 tmux / herdr / macOS：Linux 与 Windows
    # 的 gate 必须跑同一份。以前它们只在 `run gpui`（macOS）里，Linux 侧
    # 基础功能坏了 CI 也看不见。
    cargo test --no-default-features --features gpui \
        --test gpui_harness_smoke \
        --test gpui_platform \
        --test gpui_chrome \
        --test gpui_workspace_picker \
        --test gpui_reported_regressions \
        --test gpui_surface_events \
        -- --test-threads="$THREADS"
    cargo test --no-default-features --features gpui,test-harness \
        --test gpui_version_settings \
        -- --test-threads="$THREADS"
    # 平台不变量（路径 / shell / IPC / 终止进程）在任意平台都能整份跑完。
    cargo test --no-default-features --features tui,test-harness \
        --test platform \
        -- --test-threads="$THREADS"

    cargo build --release --no-default-features --features gpui
}

# 平台专属不变量：每个 OS 各跑一次。
#
# 与「统一测试」（run core / run gpui / run gpui-cross）的分工：统一测试验证
# 三平台应当一致的行为；这一条只验证当前 OS 自己的事实（XDG vs APPDATA、
# $SHELL vs %COMSPEC%、Unix socket vs 命名管道 vs TCP loopback、缺失 PID 的
# 终止语义）。不含 tmux / herdr / sshd 依赖，Windows 也能整份跑完。
run_platform() {
    run_architecture
    cargo fmt --all -- --check
    cargo test --no-default-features --features tui,test-harness \
        --test platform \
        -- --test-threads="$THREADS"
}

doctor() {
    # 只读环境/版本/fixture capability 预检（§13.1/§13.2），不安装任何工具。
    echo "== 工具版本 =="
    echo "rustc: $(rustc --version 2>/dev/null || echo MISSING)"
    echo "cargo: $(cargo --version 2>/dev/null || echo MISSING)"
    echo "tmux: $(tmux -V 2>/dev/null || echo MISSING)"
    echo "herdr: $(herdr --version 2>/dev/null | head -1 || echo MISSING)"
    echo "sshd: $(command -v sshd 2>/dev/null || echo MISSING)"
    echo "== locale =="
    echo "LANG=$LANG LC_ALL=${LC_ALL:-unset}"
    echo "== DISPLAY / Xvfb =="
    echo "DISPLAY=${DISPLAY:-unset}"
    echo "xvfb: $(command -v xvfb-run 2>/dev/null || echo MISSING)"
    echo "== 用户默认 server 只读快照（绝不写/杀） =="
    echo "tmux sessions: $(tmux ls 2>/dev/null | wc -l)"
    echo "herdr default: $(herdr status 2>/dev/null | head -1 || echo none)"

    # required 版本（与 §13.1 一致；CI 必须精确匹配，开发机只读提示）。
    local fail=0
    if ! rustc --version 2>/dev/null | grep -q "1.97.1"; then
        echo "WARN: rustc 应为 1.97.1" >&2
        fail=1
    fi
    if ! cargo --version 2>/dev/null | grep -q "1.97.1"; then
        echo "WARN: cargo 应为 1.97.1" >&2
        fail=1
    fi
    if ! command -v tmux >/dev/null 2>&1; then
        echo "WARN: 缺 tmux（CI setup 使用 runner 预编译包）" >&2
        fail=1
    fi
    if ! command -v herdr >/dev/null 2>&1; then
        echo "WARN: 缺 herdr（CI setup 安装 GitHub latest 稳定版）" >&2
        fail=1
    fi
    if ! command -v sshd >/dev/null 2>&1; then
        echo "WARN: 缺 sshd（loopback SSH 格会 skip/失败）" >&2
        fail=1
    fi
    if ! command -v xvfb-run >/dev/null 2>&1; then
        echo "WARN: 缺 xvfb-run（Linux GTK e2e 需要）" >&2
        fail=1
    fi
    [ "$fail" -eq 0 ] && echo "doctor: OK" || echo "doctor: 有 WARN（见上）" >&2
}

case "${1:-}" in
doctor)
    doctor
    ;;
run)
    prepare_test_shell
    case "${2:-}" in
    core) run_core ;;
    gpui) run_gpui ;;
    gpui-cross) run_gpui_cross ;;
    platform) run_platform ;;
    linux) run_linux ;;
    macos) run_macos ;;
    *) usage ;;
    esac
    ;;
*) usage ;;
esac
