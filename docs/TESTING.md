# Muxterm 测试与开发规范

配套文档：[AGENTS.md](../AGENTS.md)、[ARCHITECTURE.md](../ARCHITECTURE.md)、
[WORKSPACE.md](WORKSPACE.md)、[RUNTIME.md](RUNTIME.md)、
[HERDR-RUNTIME-STABILITY.md](HERDR-RUNTIME-STABILITY.md)、
[HERDR-TESTING.md](HERDR-TESTING.md)、
[CATALOG.md](CATALOG.md)、[SURFACE.md](SURFACE.md)、[FRONTEND.md](FRONTEND.md)、
[PROJECT-STRUCTURE.md](PROJECT-STRUCTURE.md)、[TASKS.md](../TASKS.md)。

## 0. 结构门禁

用 `scripts/check-architecture.sh`（grep）守模块边界；单一 crate，不靠 workspace 成员隔离。

```text
禁止根 src/main.rs 声明 Core modules
禁止 src/bin/ 出现 muxterm 以外的第二个 frontend binary
禁止 core 引用 frontend/platform
禁止 frontend/bin 引用 core 内部模块
禁止 frontend 出现 TmuxRuntime/HerdrRuntime/ShellRuntime
禁止 RuntimeMode 复合 variant
禁止 WorkspaceSpec::build_runtime 作为产品路径
禁止 Catalog builtin concrete constructors
禁止 visible_ansi dump 进入 Surface frontend
禁止 RuntimeDriver / TargetTransportProvider / ByteTransport 旧命名
禁止 frontend 散装 ffi_bridge（统一 `frontend/utils/corebridge`）
禁止 frontend 构造 / 引用 WorkspaceSpec（只见 Candidate / OpenRequest）
禁止 core::config 引用 runtime / workspace / projects 领域类型
禁止 runtime / transport 读取 config
禁止 runtime/ 出现 ActivityRecord；禁止 workspace/ 出现 wire 词（%output / terminal.frame / $N）
禁止 anyhow 出现在 core 库层 trait 签名
禁止 bridgeLock / backgroundPollQueue / WarmConnectionSlot / ForegroundAuthority（macOS 前端）
```

本地和 CI 的结构门禁入口：`bash scripts/check-architecture.sh`。测试入口
`scripts/test.sh run core|gpui|gpui-cross|platform|linux|macos` 会先自动执行同一检查。

矩阵（隔离 socket / named Herdr session）：

```text
shell × local
shell × SSH
tmux × local
tmux × SSH
herdr × local
herdr × SSH
```

前端验收（[`FRONTEND.md`](FRONTEND.md) §7；像素 [`SURFACE.md`](SURFACE.md) §5）：

- 切 workspace / tab 的点击路径零 FFI、零锁；首帧 ≤ 1 帧
- 快速连点只发最后一个目标
- 隐藏 workspace 的 Control / Activity 常流
- 隐藏 chatty pane 三档策略；回看先显示最后已知帧，不白屏

tmux / Herdr 安全红线见 §3.3 与 [`HERDR-TESTING.md`](HERDR-TESTING.md)。
连接复用在 Core `ConnectionRegistry`；前端是常驻 Scene + EventPump，见 [`FRONTEND.md`](FRONTEND.md)。

## 1. 四条硬性要求（验收红线）

1. **单元测试一定要有**：所有新增纯逻辑（协议解析、模型、状态机、样式解析等）必须带 `#[cfg(test)]` 单测，覆盖主要分支与边界。
2. **GUI e2e 测试一定要有**：所有用户可见的 Linux GTK 功能必须有 GTK 集成/e2e 用例；纯模型或 FFI 测试通过**不等于**功能完成。
3. **真实 tmux 数据都要在测试里通过**：抓到的真实 tmux 输出（htop / codex / git lg / OSC 查询等）必须落成 fixture 并断言，不能只留在本地日志里。
4. **功能在页面上可明确使用，e2e 覆盖大部分功能**：每个功能要能通过真实 UI 路径操作（键盘/面板/状态栏），且大部分功能有对应 e2e 用例。

## 2. 测试分层与现有资产

| 层 | 载体 | 说明 |
|---|---|---|
| 单元测试 | `src/**` 内 `#[cfg(test)]` | 纯逻辑；当前 75 个源文件含测试，`quickconnect/` 59 个用例 |
| 协议解析 | `src/core/protocol/`、`src/core/runtime/tmux/` | 用 `include_str!` 直接喂 `tests/samples/*.txt` 真实数据 |
| 核心集成 | `tests/cli_integration.rs`、`tmux_backend_integration.rs`、`sendkeys_regression.rs`、`split_regression.rs` | 真实 tmux（隔离 socket）或 CLI 行为 |
| TUI 集成 | `tests/tui_integration.rs`、`streaming_output_integration.rs` | TUI 渲染捕获、时间行为（持续/高频/长行输出） |
| FFI 回归 | `tests/tui_split_ffi_regression.rs`、`tui_wizard_ffi_regression.rs`、`tui_wizard_ssh_ffi_regression.rs` | UI 按键最终走的 FFI 路径 |
| SSH e2e | `tests/ssh_streaming_integration.rs`、`ssh_transport_unit.rs`、`ssh_no_fallback.rs` | loopback sshd，`--ignored` 运行 |
| GUI e2e | `tests/linux_gtk_integration.rs`、`tests/linux_quickconnect_e2e.rs` | Xvfb 下真实 GTK4 窗口 + 隔离 tmux |
| 真实数据 | `tests/samples/*.txt`（进 git）、`tests/logs/*.log`（本地素材，不进 git） | 前者被 core 单测引用；后者用于本地复现 |

## 3. 硬性规则

### 3.1 功能与测试同步

- 新 `pub fn` / 状态机 / 解析逻辑：先写单测（RED），再实现（GREEN）。
- 新用户可见功能：必须同时有 GTK e2e（或先有明确理由说明为什么无法自动化，并人工验收）。
- 修复 bug：先落一个能复现的最小测试（真实数据 fixture 优先），再修。

### 3.2 真实 tmux 数据

- 抓取：`tmux -L muxterm-test-<唯一后缀> -CC new-session -x 100 -y 30`，参考 `tests/samples/grab.sh`。
- 落地：小而可断言的场景进 `tests/samples/*.txt` 并提交；大体积原始日志放 `tests/logs/`（`*.log` 已被 `.gitignore` 排除，不提交）。
- 使用：core 侧用 `include_str!` 喂 parser/client/mirror 单测；GUI 侧复放进 pane 后断言 VTE 可见文本。
- 记录：fixture 文件头注明 tmux 版本（`tmux -V`）、窗口尺寸、复现步骤。

### 3.3 tmux 会话安全（最高优先级）

- 状态变更测试一律用独立 socket：`tmux -L muxterm-test-<唯一后缀>`，清理也带同一个 `-L`。
- 默认 server（不带 `-L`）只允许只读命令：`ls / list-sessions / list-windows / list-panes / has-session`。
- 本机有 `cat=bat` alias：检测 pane 前台命令用 `/bin/cat` + `tmux display-message -p -t %N '#{pane_current_command}'`，不要只看输入回显。
- 复用 `tests/support/tmux_test_support.rs`：`unique_socket` / `create_session` / `kill_server` / `wait_for` / `run_with_timeout`。

### 3.4 SSH 测试

- 需要 loopback sshd：`scripts/ci/setup-sshd.sh` 或 `tests/support/sshd_test_support.rs`。
- SSH 集成测试默认 `--ignored`，有 sshd 时用 `--ignored --test-threads=1` 跑。
- 密钥需求通过 `MUXTERM_TEST_SSH_KEY` 或测试环境已有授权 key 提供；没有授权 key 时不能宣称 SSH 用例通过。
- 上述 legacy 默认不适用于 Herdr 稳定化 required matrix：tmux/herdr × loopback SSH
  必须由 fixture 自启 sshd，不能 `#[ignore]`、skip 或因缺环境变绿。见
  [`HERDR-TESTING.md`](HERDR-TESTING.md) §2.4、§6。

### 3.5 时间行为测试

- 用硬超时 + `wait_for` 轮询，禁止用更长的 `sleep` “修”失败。
- `--all-features` 并发失败时，先 `--test-threads=1` + 独立日志 + 唯一 socket 复现，定位共享资源/时序问题，再修。

### 3.6 验证门（提交前自检）

```bash
cargo fmt --all -- --check
cargo check --features gtk
cargo clippy --all-targets -- -D warnings
cargo test --no-default-features --features tui,test-harness
cargo test --features gtk --lib quickconnect -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_gtk_integration -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_quickconnect_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_gtk_support -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_panel_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_attention_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_prefs_e2e -- --test-threads=1
# Phase C 新增（落地后必须进门禁）：
xvfb-run -a cargo test --features gtk --test linux_chrome_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_render_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_live_e2e -- --test-threads=1
# W13 attach 保真（先建 2tab/3pane 再 attach；禁止用空 session echo 冒充）
cargo test --test tmux_attach_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_workspace_attach_e2e -- --test-threads=1
# W14 功能保真（搜索/Done/mock-codex/tail-f；依赖 W13 播种）
cargo test --test tmux_feature_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_feature_e2e -- --test-threads=1
# SSH 有 sshd 才跑：eval "$(./scripts/ci/setup-sshd.sh)" 后
# cargo test --test tmux_ssh_feature_contract -- --ignored --test-threads=1
# xvfb-run -a cargo test --features gtk --test linux_ssh_e2e -- --ignored --test-threads=1
# W15 dogfood UX + 通知 peek/回复
cargo test --lib format:: -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_chrome_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_search_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_search_jump_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_panel_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_feature_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_connect_timeout_e2e -- --test-threads=1
# W16 愿景缺口（W15 绿了再跑）
cargo test --lib runtime::tmux::command::tests::capture_pane_with_history -- --exact
xvfb-run -a cargo test --features gtk --test linux_attach_history_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_disconnect_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_attention_semantics_e2e -- --test-threads=1
# W18 SSH loopback + 搜索范围 / 上次看到这里 / 命令刻度 / 回底 +N
cargo test --test tmux_ssh_feature_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_ssh_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_ssh_history_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_ssh_reconnect_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_jump_count_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_search_scope_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_last_seen_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_command_marks_e2e -- --test-threads=1
# Herdr Runtime（隔离 named session；见 docs/HERDR-TESTING.md）
cargo test --test herdr_session_contract -- --test-threads=1
cargo test --test herdr_feature_contract -- --test-threads=1
cargo test --test herdr_multi_workspace_contract -- --test-threads=1
cargo test --test herdr_worktree_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_herdr_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_herdr_switch_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_herdr_worktree_e2e -- --test-threads=1
# W19 模拟器 lockstep + GTK 不可崩溃
cargo test --lib --features gtk resize_then_decstbm_lf_does_not_panic -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_fault_e2e -- --test-threads=1
# W21 滚轮（主屏 VTE 历史 / alt-screen 方向键）
xvfb-run -a cargo test --features gtk --test linux_scroll_wheel_e2e -- --test-threads=1
# W20 已有的连接 + Herdr runtime 卡
cargo test --test existing_ssh_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_existing_e2e -- --test-threads=1
# Attach 后继续操作事故回归：已 populated Herdr workspace（约 223KB）→
# Existing attach → Alt+S/Alt+V/+ → VTE echo；另有 colored prompt wire reattach。
G_DEBUG=fatal-criticals xvfb-run -a env MUXTERM_TEST_CHILD=1 \
  MUXTERM_TEST_RUNTIME=herdr MUXTERM_TEST_TRANSPORT=local \
  MUXTERM_TEST_SCENARIO=herdr_attach_split_incident \
  cargo test --features gtk --test linux_runtime_transport_matrix_e2e -- \
  --exact isolated_matrix_child --test-threads=1
cargo test --features gtk --test herdr_direct_reattach -- --test-threads=1
# macOS FFI palette discovery 必须把显式隔离 socket 传到 Core；Swift e2e
# 还验证异步列表更新与选中后的成功/失败诊断。
cargo test --no-default-features --features ffi --test ffi_tmux_discovery -- --test-threads=1
# Catalog（内置 Driver 落地后必须绿）
cargo test --lib catalog:: -- --test-threads=1
# C7/C8：SSH Host local 列出 + 缩放热路径
cargo test --lib discovery -- --test-threads=1
cargo test --test existing_ssh_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_catalog_ssh_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_zoom_input_e2e -- --test-threads=1
cargo test --all-features
```

- 默认 `cargo test` 通过只是烟雾信号；最终门是 `--all-features` + 上面两条 GTK e2e。
- 每次汇报必须区分：默认套件 / GTK e2e / SSH / all-features 各自的真实退出码与失败项。

## 3.7 macOS 测试（镜像 Linux e2e 契约）

macOS 客户端复用同一套 core 契约，测试分三层：

| 层 | 载体 | 说明 |
|---|---|---|
| FFI e2e | `tests/macos_e2e.rs` | 镜像 `tmux_attach_contract` / `tmux_feature_contract` / `linux_disconnect_e2e` / `linux_attach_history_e2e`：attach 2tab/3pane、搜索、BEL→blocked、OSC 133 D→done、断线保留末帧、离屏历史 + viewport 回底 |
| Swift 单测 | `frontend/macos` ChromeTests | 注意力快照解析/过滤/排序、搜索命中解析/过滤、通知 JSON 解析 |
| XCUITest | `src/frontend/macos/MuxtermAppUITests/…` | 搜索命中跳转、BEL 红点、断线水印、历史回底（需 GUI 会话，CI macos runner 跑） |

跑：

```bash
cargo test --no-default-features --features ffi --test macos_e2e -- --test-threads=1
cargo test --no-default-features --features ffi --test macos_integration -- --test-threads=1
cd src/frontend/macos && swift test --disable-swift-testing
# XCUITest（GUI 会话）：
cd src/frontend/macos && xcodegen generate
xcodebuild test -project Muxterm.xcodeproj -scheme MuxtermApp -destination 'platform=macOS'
```

FFI 新增导出（`muxterm.h`）：`muxterm_search_all` / `muxterm_attention_snapshot` /
`muxterm_attention_take_notifications` / `muxterm_attention_on_became_visible` /
`muxterm_attention_set_process_name` / `muxterm_attention_mute` /
`muxterm_pane_history_max_offset` / `muxterm_pane_viewport` /
`muxterm_set_pane_viewport` / `muxterm_pane_last_n_lines`。

## 4. 开发流程（TDD 优先）

1. 读文档：`docs/WORKSPACE.md` → `docs/RUNTIME.md` → `PRODUCT.md` → `AGENTS.md` →
   `docs/SURFACE.md` → 本文档。动 Herdr 还要读 `docs/HERDR-RUNTIME-STABILITY.md` 与
   `docs/HERDR-TESTING.md`。动 frontend 还要读 `docs/FRONTEND.md`。
   施工顺序见 [`../TASKS.md`](../TASKS.md)。Surface e2e 是回归门。
2. RED：写最小单测或 e2e，先看到失败（真实数据 fixture 优先）。
3. GREEN：写最小实现，只改本功能相关文件。
4. 补测试：增加边界、错误路径、真实 tmux 数据复放。
5. 跑验证门（第 3.6 节），全绿后：
6. 独立 commit：英文 subject `type(scope): description`，body 英文逐条列改动；不加 `Co-authored-by`。
7. 不 push，除非用户明确要求；汇报 commit hash、工作树、测试结果。

共享 GTK 文件（`window.rs`、`layout_host.rs`、`pane_view.rs`、`status_bar.rs`）同一时刻只允许一个 agent 写；并行只用于叶子任务（键位、i18n、隔离集成测试）。

## 5. GUI e2e 编写指南（硬性：不许自创更弱测试）

Phase F 的场景、函数名、断言（`linux_render_e2e` / `linux_live_e2e`）是 **回归门**：W 轮必须保持绿，**不要重写这些用例来迁就 dump**。
新功能按 §5.1 的四层断言写测试；Herdr 稳定化场景再遵守
[`HERDR-TESTING.md`](HERDR-TESTING.md) §3–§5（两工作区切回、viewport、带 tab 的搜索）。
C8 ASCII 几何 / E 的 `visible_ansi` 单测可留作 Index，**不算** Surface 完成，也 **不是** live 显示路径。
`present_from_replica` 当直播、CUP 风暴 `resets==1`、只 `contains(TOKEN)` 不数次数 **不算**完成。

### 5.1 四层断言（缺一层就没做完）

| 层 | 对象 | 例子 |
|---|---|---|
| A core | `ReplicaStore` / `RenderPolicy` / `TerminalState` | `last_n_lines` 含 token；CUP 风暴只留末帧 |
| B widget | `widget_name` | `find_by_name(..., "muxterm-new-tab")`，禁止靠 Label 英文 |
| C VTE | `PaneView::visible_text()` | 含 `frame-19`，**不含** `frame-0`；底行 prompt 必须在**最后一行** |
| D 真 tmux | `tmux -L muxterm-test-… capture-pane` | 含 `echo` 的 token；清理必须同一 `-L` |

SSH 场景：测试自己拉起隔离 sshd（`LoopbackSshd`，随机端口），远端 tmux 也必须 `-L muxterm-test-*`。**禁止**连用户 22 端口。无 sshd 二进制才 skip。不许把 W18 SSH 测试标 `#[ignore]`。

### 5.4 Attach 保真套件（跨平台契约，W13）

`linux_live_e2e` 的空 session + echo **不能**代替 attach。1820.log 是 SSH attach 到已有多 pane / Codex TUI 的 session：白屏、布局错、CPU 打满、零 `%pause`。

**夹具顺序（所有平台相同）：**

1. `tmux -L muxterm-test-<unique> new-session -d` 用 `/bin/cat`（不要默认 shell）。
2. split 成 **3 pane**，再 `new-window` 成 **2 tab**。
3. 每个 pane `send-keys -l` 涂独立 token，`capture-pane -p` 等到 token 出现。
4. **然后** Muxterm attach（Linux：`AppWindow` + `cfg.tmux.socket`；core：`TmuxRuntime::new_with_attach`）。
5. 断言 Surface / core 缓冲，不是只断言 tmux 侧还在。

**文件：**

- `tests/support/workspace_attach_contract.rs` — 无 GUI，macOS/Windows 复用同一套 token/布局/洪水上限。
- `tests/tmux_attach_contract.rs` — core 集成（无 DISPLAY）。
- `tests/linux_workspace_attach_e2e.rs` — GTK VTE + 控件几何。

**硬断言（改实现，不许改阈值来「绿」）：**

- attach 后 8s 内：2 个 tab；当前 tab 3 个 layout leaf。
- 每个已涂 token 的 pane：core `pane_output` **和** Surface 可见文本都含该 token（恰好能搜到，允许 ANSI 包裹）。
- 每个可见 pane 控件宽、高 ≥ 40px（0 尺寸 = 白屏）。
- 切到 tab 2 再切回：tab 1 的 token 还在 Surface（像素缓存）。
- CUP 洪水（`ESC[H ESC[2J` 循环）后 Surface 非空、停在末帧附近；`resets` 增量 ≤ 1。
- 洪水 1s 内 core `PaneOutput` 事件数 ≤ `MAX_OUTPUT_EVENTS_PER_SEC`（400），否则必须已向 tmux 发 pause。对照 1820.log：单 pane 约 1000 事件/秒且 0 pause。

禁止：用 `new-session` 之后立刻 echo 冒充 attach；只 `contains(TOKEN)` 不查 pane 几何；把洪水测试标 `#[ignore]`。

### 5.5 功能保真套件（W14）

`linux_search_e2e`（Mock PaneBuf）和 `linux_render_e2e`（静态 sample）**保留作回归，不算本套件**。

| crate | 层 | 必须抓住 |
|---|---|---|
| `tmux_feature_contract` | A core | 搜索播种 token；OSC 133 D + BEL 信号；mock-codex 末帧进 PaneBuf；tail -f 追加进 PaneBuf；tracing target 存在；禁止每条 `%output` `debug!` |
| `linux_feature_e2e` | B+C GTK | **一个** AppWindow：Search tab 命中并跳转 VTE；后台 Done 通知；mock-codex VTE 含 HEADER/PROMPT；tail -f 新行在 VTE |
| `tmux_ssh_feature_contract` | D SSH | 自启 loopback sshd；远端 `/bin/cat` **先**涂 token 再 `new_ssh_attach`；PaneBuf 能搜到。禁止 MockRuntime |

```bash
cargo test --test tmux_feature_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_feature_e2e -- --test-threads=1
cargo test --test tmux_ssh_feature_contract -- --test-threads=1
```

禁止：把 Search/Done/flood 标 `#[ignore]`；用 `test_feed_replica` 冒充 `%output`；SSH 测试另建 Mock Workspace 喂字节。

### 5.6 W15 dogfood UX + Attention 跳转



| crate | 必须抓住 |
|---|---|
| `format` / `transport::ssh::probe` 单测 | `1536 → 1.5 KB`；probe args 含 BatchMode + ConnectTimeout=2 |
| `linux_chrome_e2e` | popover 人类可读累计 **和** `/s` 速率；禁止 `1234B/s` 这种把累计当速率 |
| `linux_search_e2e` | 超长命中行时 `muxterm-panel` 宽 ≤ 窗口 |
| `linux_search_jump_e2e` | 命中在 tab 2：激活后当前 tab 是 2，VTE 含 token，面板关闭 |
| `linux_panel_e2e` | Attention 只含 running 与未读 done；黄色 running / 绿色 done；已读 agent 隐藏；宽度 ≤ 640 且切 tab 不抖；无预览控件；SSH 行 `muxterm-ssh-dot-ok/err` |
| `linux_feature_e2e` | 真 BEL → blocked 通知；原有 search/Done/mock-TUI/tail 契约 |
| `linux_attention_e2e` | Attention 行直接含后台摘要和黄色状态点，且无预览控件 |
| `linux_titlebar_sidebar_e2e` | token-free fake `pi` 常驻 Agents；非 agent 进入 Commands；三段可折叠/拖拽；Attention 选择 + Enter 跳 pane；面板关闭并把焦点交回 terminal |
| `linux_connect_timeout_e2e` | `test_connect_target` 到 192.0.2.1 不得堵 GTK 线程；失败进 notification_log |

禁止：用 replica 注入冒充 live BEL；只断言跳转回调却不检查 pane/关闭/焦点；为了绿把连接改回 `block_on` 主线程。

### 5.7 W16（断线水印 / 注意力语义）

| crate | 必须抓住 |
|---|---|
| `runtime::tmux::command` `capture_pane_with_history` | `10000` → `capture-pane -e -p -S -10000 -t %3` |
| `runtime::tmux::backend` | `query_capture_pane` 走 `capture_pane_with_history`，禁止可见屏-only `format!` |
| `linux_attach_history_e2e` | 离屏 token：`search_all` 命中；滚到顶 VTE 含 token；`muxterm-jump-latest` 点完回到尾标 |
| `linux_disconnect_e2e` | 隔离 `-L` `kill-server` 后窗口仍在、VTE 仍有 token、`muxterm-disconnect-overlay` 可见、无模态框 |
| `linux_attention_semantics_e2e` | 真 BEL 红点；看见不熄；输入才熄；TOML 正则 `NEED_INPUT` 再点亮 |

禁止：用 `test_feed_replica` 冒充 W16c BEL；为了绿把历史断言改成只查可见屏；断线靠关窗或 `vte.reset` 混过去。

### 5.8 W17 Linux tmux 1.0 测试门禁

**这是 1.0 测试完成的定义。**

| crate | 必须抓住 |
|---|---|
| `linux_reconnect_e2e` | `detach-client -s` 后 session 还在；15s 内水印消失；搜到断线期间 `GAP_*`；BEL 进 blocked；`resets <= 1` |
| `linux_scroll_lock_e2e` | 滚到顶后新 `LOCK_NEW_*` 进索引、不进可见区；回底按钮仍在 |
| `linux_search_highlight_e2e` | 离屏命中：跳转后 VTE 含 token + `muxterm-search-highlight` 可见 |
| `linux_attention_1_0_e2e` | 前台 D 无 notify；后台 D 看见即熄；`mute-1h` 后再 BEL 不亮 |
| `gio_sink_without_app` | `GioSink::new(None)` 不 panic |

禁止：用 `osc133_done.py` 冒充无 BEL 的 Done；重连靠新建 Workspace 丢掉 PaneBuf；搜索跳转只切 pane 不滚。

### 5.9 W18 SSH loopback + 地标（范围搜索 / 上次看到这里 / 命令刻度 / 回底 +N）

对照只读克隆：`/home/wlz/Developer/terminal/`。

| crate | 必须抓住 |
|---|---|
| `tmux_ssh_feature_contract` | 自启 sshd；远端先涂 `SSH_LIVE_*`；PaneBuf 能搜到 |
| `linux_ssh_e2e` | GTK SSH attach：VTE + `search_all` 含 token；replica id 含 ssh |
| `linux_ssh_history_e2e` | 与本地 history 同断言：离屏 token / 滚到顶 / 回底 |
| `linux_ssh_reconnect_e2e` | 远端 detach-client；15s 重连；`GAP_*`；BEL；`resets <= 1` |
| `linux_jump_count_e2e` | `muxterm-jump-latest` label 含 `+` 和数字 |
| `linux_search_scope_e2e` | `muxterm-search-scope-{pane,workspace,all}` + `muxterm-pane-find` |
| `linux_last_seen_e2e` | 切走再切回：`muxterm-last-seen`；点击含 `LEFT_HERE_*` |
| `linux_command_marks_e2e` | `muxterm-cmd-mark-ok/fail`；tooltip 命令；点击跳转 |
| `osc133_records_command_marks_with_exit_and_text` | 两条刻度，exit 0 然后 1，带命令文本 |
| `command_mark_uses_the_rendered_line_not_the_raw_redraw_bytes` | B..C 的 SGR/光标移动不进命令文本；C 光标是右开边界 |
| `ffi_command_mark_redraw_supplies_the_running_command_name` | Commands 运行中的名字来自重绘后的屏幕（含回退覆盖编辑） |

禁止：`#[ignore]` SSH 测试；连用户 22；SSH 重连用本地 `tmux -L` 查远端 bell；用 MockRuntime 冒充 SSH；削弱 +N / last-seen / 刻度断言。

### 5.10 Herdr Runtime 接入

公共契约：[`RUNTIME.md`](RUNTIME.md)。稳定性与本轮 required 场景以
[`HERDR-RUNTIME-STABILITY.md`](HERDR-RUNTIME-STABILITY.md) 和
[`HERDR-TESTING.md`](HERDR-TESTING.md) 为准。

测试自己拉起 **named session**（`herdr --session muxterm-test-* server`）。socket 在 `~/.config/herdr/sessions/<name>/herdr.sock`。清理：`herdr session stop <name>` 然后 `herdr session delete <name>`。**禁止** `herdr server stop`，禁止连用户默认 `/home/wlz/.config/herdr/herdr.sock`。夹具每条 CLI 必须带 `--session`（本环境常有 `HERDR_ENV=1`，不带就会打到用户 session）。

旧的非 required 开发者便利用例只有在文档明确标成 optional 时，才可因无 `herdr` 二进制
skip；Herdr 稳定化 required matrix/CI 必须在 doctor/setup 阶段直接失败，不能 skip 变绿。
不许新增 `#[ignore]`。生产代码走 socket JSON，不许 `Command::new("herdr")`。worktree
fixture 只许系统 temp 下的 `muxterm-test-herdr-*` 临时 git 仓库。

| crate | 必须抓住 |
|---|---|
| `support()` 单测 | Tmux/Shell **不含** `Worktree*`；无能力时 create 被拒 |
| `herdr_session_contract` | 隔离 session；snapshot 含刚 create 的 workspace |
| `herdr_feature_contract` | 先涂 `HERDR_LIVE_*` 再 attach；local 逐字 `WriteRaw` + Enter 真执行 `echo` |
| `herdr_feature_contract` agent lifecycle | 真实 pi；完整 metadata/session/tokens；working→blocked→release 进入通用 `PaneAgentChanged` |
| `existing_ssh_contract::ssh_herdr_forward_attach_contract` | SSH 双 socket forward；逐字输入后远端 `echo` 真执行 |
| 同一 SSH contract 的 agent lifecycle | agent working/blocked/release 与完整 metadata 也必须经双 socket forward 到 Workspace |
| `linux_herdr_e2e` | GTK local：真实 VTE commit 后 VTE + `search_all` 含执行输出 |
| `linux_herdr_agent_e2e` | GTK 只认通用事件；hook→detector handoff 不伪造 Done；真实后台 pi blocked/done 各通知一次；release 清状态 |
| `linux_herdr_ssh_e2e` | GTK SSH：真实 VTE commit 经远端 Herdr 执行并 observe 回来 |
| `herdr_multi_workspace_contract` / `linux_herdr_switch_e2e` | 同一 socket 两格，切过去 token 还在 |
| `herdr_worktree_contract` / `linux_herdr_worktree_e2e` | list/create/open；`muxterm-worktree-create` 仅 Herdr 格出现 |
| Herdr session/events 单测 + FFI 单测 | 协议 19 agent 全字段、全部 event dot/snake、unknown 保留；FFI 输出通用 agent JSON |

```bash
cargo test --test herdr_feature_contract -- --test-threads=1
cargo test --test existing_ssh_contract ssh_herdr_forward_attach_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_herdr_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_herdr_ssh_e2e -- --test-threads=1
```

禁止：MockRuntime 喂 `terminal.frame`；在本仓库 `git worktree add`；为绿把 token 断言改成「非空」。

### 5.11 终端模拟器不可 panic（W19）

用户日志 `test_2026-0817-1902.log` / `1903.log`：`emulate.rs:718` `insertion index > len`，随后 glib trampoline abort。

| 测试 | 必须抓住 |
|---|---|
| `resize_keeps_soft_wrapped_len_in_lockstep` | `resize` 后 `grid.len() == grid_soft_wrapped.len()` |
| `resize_then_decstbm_lf_does_not_panic` | 24→38 行 + DECSTBM + LF，进程还在 |
| `resize_50_to_59_partial_region_lf_does_not_panic` | 复现 insert 58 vs 50 |
| `insert_delete_lines_keep_soft_wrapped_lockstep` | IL/DL 后仍等长 |
| `fault_report_captures_message_without_aborting` | catch_unwind + 日志含 token |
| `linux_fault_e2e` | `muxterm-fault-dialog`；`test_inject_fault`；进程不退出 |

禁止：用 `#[should_panic]` 当完成；只 catch_unwind 不修 lockstep；fault hook 里再 panic。

### 5.12 滚轮（W21）

tmux 镜像把 `enable-fallback-scrolling` 关掉，又关掉鼠标报告，shell 和 agent 的滚轮都没人收。旧测试只 `vadjustment.set_value`，抓不住。

| 测试 | 必须抓住 |
|---|---|
| `wheel_action` | 主屏 `ScrollHistory`；alt-screen `SendToApp` 含 `CSI A/B` |
| `test_emit_scroll`（PaneView） | 200 行后滚轮见到 `line-0`，**禁止**测试里 `adj.set_value` |
| alt-screen `test_emit_scroll` | `input_cb` 收到 `\x1b[A` |
| `linux_scroll_wheel_e2e` | 真 tmux attach + 生产滚轮路径 |
| `linux_scroll_lock_e2e` | 回归：不得打开 `scroll_on_output` |

禁止：replica dump 冒充滚动；打开 `scroll_on_output` 来「修」滚轮。

### 5.13 已有的连接 + 新建 Herdr（W20）

规格见 [`CATALOG.md`](CATALOG.md) §1.4 / §6（扁平 Existing 列表）。一级仍是预设项目；最上固定「已有的连接」；点进去就是可 attach 行，不要本地 / SSH 目录。

| 测试 | 必须抓住 |
|---|---|
| `TargetRuntime::Herdr` 单测 | `from_str("herdr")`；subtitle `herdr @` |
| `build_root_items` | 第 0 项 `muxterm-existing-connections` 对应 Folder |
| IsolatedHerdr discover | 含测试 workspace；**不含**用户默认 `w2` |
| `existing_ssh_contract` | LoopbackSshd：远端 tmux **和** Herdr 都能列出 |
| `linux_panel_e2e` | click 已有的连接 → **没有** local/ssh 目录；Back 回根 |
| `linux_existing_e2e` | 只驱动 GLib 主循环出现 `muxterm-existing-row-herdr-local-<ws>`；面板 click 后 VTE 含 token |
| `muxterm-runtime-herdr` | 新建项目有 Herdr 卡 |

禁止：测试连 `/home/wlz/.config/herdr/herdr.sock`；`herdr server stop`；生产 Runtime 走 `Command::new("herdr")`；GTK 线程同步 ssh；没有 tmux/Herdr 的 SSH host 仍占满列表。

### 5.14 Catalog（providers / inventory / resolver）

规格：[`CATALOG.md`](CATALOG.md)。`trait Runtime` 不负责 `ls`。插件表是**有序数组**，`runtime_list()` 就是登记顺序。
产品路径不走 `WorkspaceSpec::build_runtime()`。provider 名是 RuntimeProvider / TargetConnection。

| 测试 | 必须抓住 |
|---|---|
| `list_order_follows_registration` | 先登记 shell 再 tmux → 列表就是这个顺序，不要按名字重排 |
| `with_builtins_runtime_list_is_tmux_herdr_shell` | `["tmux","herdr","shell"]`，无 `daemon` |
| `with_builtins_transport_list_is_local_ssh` | `["local","ssh"]` |
| `with_builtins_herdr_reports_worktree_caps` | Herdr 卡带 `WorktreeList` / `WorktreeCreate` |
| `with_builtins_shell_accepts_local_and_ssh` | shell 的 accepted transports 为 `local, ssh`；它的两格只算兼容覆盖，不能替代 Herdr/tmux required 四格 |
| `discover_sessions_fans_out_and_skips_driver_error` | 一个 Driver `Err` 其它仍列出 |
| `connect_reuses_arc_for_same_target` | 同一 `(ssh, alias)` `Arc::ptr_eq` |
| `open_rejects_unknown_runtime` | 禁止悄悄变成 shell |
| `open_uses_driver_not_build_runtime` | mock id 走 Driver.open |
| `refresh_inventory_marks_unreachable_without_opening` | `Reach::Err` 且 `pool.len()==0` |
| `pool_must_not_special_case_herdr_runtime_string` | 禁止 `if spec.runtime == "herdr"` |
| `pool_must_not_hold_herdr_sessions_sidecar` | 禁止 `herdr_sessions` 字段 |

禁止：改断言来绿；测试连用户默认 herdr.sock；为探活 attach Runtime / 开 `-CC`；发明 `TransportDriver`。

### 5.15 Catalog SSH Host `local` + 缩放热路径（C7 / C8）

规格：[`CATALOG.md`](CATALOG.md) §1.2–1.3（三个 `local`、列出 SSH 不要 `-tt`）。素材：`test_2026-0818-0133.log`（只 `rg`，禁止 `include_str!`）。

三个都叫 `local`：Transport `"local"`（单例 target `""`）、SSH Host alias `local`（LoopbackSshd 连 127.0.0.1）、`runtime_list()` 的 `"tmux"|"herdr"|"shell"`。测试用 **`Host local`**，走 `discover_sessions("ssh", "local")`。

| 测试 | 必须抓住 |
|---|---|
| `discovery_ssh_command_is_batch_short_timeout_no_forced_tty` | 列出用 `ConnectTimeout=2` + BatchMode，**无** `-tt`/`-t` |
| `list_ssh_tmux_sessions_must_not_use_attach_transport` | 列出禁止 `SshProcessTransport` / attach 用的 `build_ssh_command` |
| `tmux_driver_list_honors_test_remote_socket_env` | `MUXTERM_TEST_REMOTE_TMUX_SOCKET` → `tmux -L` |
| `catalog_ssh_host_named_local_lists_isolated_tmux_and_runtime_list` | Host `local` 列出隔离 session；`runtime_list` 仍是三插件；`discover_sessions("local","")` 不是 SSH |
| `ssh_hosts_empty_after_probe_must_not_stay_loading` | `ExistingPanelState.probe_inflight`：探测完空表是 Empty，不是永远 Loading |
| `spawn_existing_ssh_probe_must_fan_out` | 最多 4 路并发，禁止串行 map |
| `open_panel_must_not_discover_sessions_on_caller` | GTK/`open_panel` 禁止同步 `discover_sessions` |
| `linux_catalog_ssh_e2e` | 不调用 `test_poll_once()`，只靠生产 timer 出现 `muxterm-existing-row-tmux-local-mux-dup` **和** `muxterm-existing-row-tmux-self-mux-dup` |
| `adjust_font_must_not_persist_config_synchronously` | `fn adjust_font` 禁止同步 `persist_config` |
| `linux_zoom_input_e2e` | attach 后 `test_increase_font` / Enter 立刻把控制权还给 GTK |

夹具：C7 仍用 `LoopbackSshd::start_with_alias(..., "local")`。C9 双份用 Host `self`，见 §5.16。隔离 `-L muxterm-test-*`；`apply_ssh_config_env`。无 sshd eprintln skip，禁止 `#[ignore]`。

禁止：列出走 `-tt` / `ConnectTimeout=10`；测用户默认 tmux/herdr.sock；把 Host `local` 当成 Local Transport；改断言把 Loading 算成功；缩放热路径同步写 `config.toml`。

### 5.16 扁平已有的连接 + connect name `all`（C9）

规格：[`CATALOG.md`](CATALOG.md) §1.4 / §6。W20 多层目录作废。

connect name = `local` + SSH Host alias。`discover_sessions("all","")` 扇出。同一隔离 tmux 经 local 和 Host `self` 必须**两行**。不要求 `archmini` / `cd`。

| 测试 | 必须抓住 |
|---|---|
| `discover_sessions_all_fans_out_local_and_ssh_targets` | mock：`all` 返回 local 行 + ssh/`self` 行，同名 |
| `tmux_driver_list_honors_test_local_socket_env` | `MUXTERM_TEST_LOCAL_TMUX_SOCKET` → 本地 `tmux -L` |
| `catalog_all_lists_local_and_ssh_self_duplicates` | LoopbackSshd Host `self`；两 env 同一 `-L`；`mux-dup` 两份 |
| `ffi_discover_sessions_json_includes_target_and_all` | JSON 有 `target`；源码接受 `all` |
| `existing_items_home_is_flat_local_and_ssh_self` | Home = Back + 两行 Existing，禁止 local/ssh Folder、禁止 Host 行 |
| `existing_row_widget_includes_connect_name` | `muxterm-existing-row-tmux-local-mux-dup` / `…-tmux-self-mux-dup` |
| `connect_pick_items_lists_local_then_ssh_aliases` | 命令面板机器表：`local` 然后 `self` |
| `linux_panel_e2e` `existing_connections_navigation` | 无 `muxterm-existing-local` / `muxterm-existing-ssh` |
| `linux_catalog_ssh_e2e` | 点已有的连接后两行都在；只驱动 GLib 主循环；Host `slow`→192.0.2.1 时 local 行 1s 内出现；结束时 Loading 清除 |
| `spawn_local_existing_probe_must_stream_local_then_parallel_ssh` | 先 send local，SSH `chunks(4)`；禁止等 `all` |
| `production_poll_must_drain_existing_probe_results` | 生产 16ms poll 必须收 channel；只有测试钩子会收不算 |
| `discover_sessions_all_must_fan_out_in_parallel` | 慢 Driver 的并发计数必须大于 1，不能只检查源码出现 `thread::scope` |
| `linux_existing_e2e` | 只靠生产 timer 出现 `muxterm-existing-row-herdr-local-<ws>`，不要先点本地目录 |

门禁：

```
cargo test --lib catalog:: -- --test-threads=1
cargo test --test existing_ssh_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_catalog_ssh_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_existing_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_panel_e2e -- --test-threads=1
```

禁止：去重掉 ssh-self；测用户默认 tmux/herdr.sock；强求 archmini/cd；恢复多层目录把测试改回去。

门禁（C7/C8 之后）：

```
cargo test --lib catalog:: -- --test-threads=1
cargo test --lib discovery -- --test-threads=1
cargo test --test existing_ssh_contract -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_catalog_ssh_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_zoom_input_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_existing_e2e -- --test-threads=1
xvfb-run -a cargo test --features gtk --test linux_prefs_e2e -- --test-threads=1
```

### 5.2 手段（沿用现有 helper）

- 环境：无 DISPLAY 用 `xvfb-run -a`；`gtk4::test_synced`。只有文档明确标成 optional 的旧
  developer test 才可在无显示时 skip，且不得做空 assert；Herdr required child/matrix 缺
  DISPLAY/Xvfb 必须在 doctor/setup 阶段失败。
- **同进程至多一个 `AppWindow`**。status bar / PaneView / prefs 用普通 `gtk4::Window`。
- 隔离 tmux：**复用** `tests/support/tmux_test_support.rs`，禁止再复制 `struct IsolatedTmux`。
- 按键：`EventControllerKey` + `simulate_key_press`。
- 等待：`pump_main_loop` / `wait_until` / `wait_until_widget`，禁止裸 `sleep` 当同步。
- 控件：每个可点的生产控件必须有稳定 `widget_name`；测试只 `find_by_name`。

### 5.3 怎么跑（Phase F / Surface）

继续用已有 crate：`linux_render_e2e`、`linux_live_e2e`。
动手前必读 `docs/SURFACE.md` 与 `tests/samples/dogfood-2026-0815-2105.txt`；
原 `.log` 只许 `rg`，禁止 `include_str!`。Codex TUI fixture **raw feed**，禁止经 `visible_ansi`。

### 5.5 检查单

- [ ] 入口（快捷键 / 状态栏按钮 / 真实 attach）有断言
- [ ] core 状态变化有断言
- [ ] widget_name + VTE 文本有断言
- [ ] 持久化写的是 `config.toml`（不是 `preferences.toml`）
- [ ] 真 tmux 用隔离 `-L`；Drop 带同一 `-L` 的 `kill-server`
- [ ] 场景函数名与 [`SURFACE.md`](SURFACE.md) §5 / Herdr 专项契约一致；打字 token
      **恰好一次**；CUP seed 后 `resets` 不涨
- [ ] 几何用例比行号，不只 `contains(TOKEN)`
- [ ] 状态点走 `clicked`，没有 `popover.popup()` 冒充
- [ ] 已读 `dogfood-2026-0815-2105.txt` 与 `codex-tui-sanitized.txt`

## 6. 真实 tmux 数据规范

已纳入测试的真实样例（`tests/samples/`）：

- `real-htop.txt` / `real-git_lg.txt` / `real-ls_la.txt`：core parser/client 单测
- `real-codex.txt` 目前是空文件，**不要**当 fixture；CUP 刷屏用计划里的合成帧
- `real-gitlg-osc-query.txt`：镜像模式查询应答不转发（`src/core/protocol/terminal/mirror.rs`）
- `osc-attention-tmux3.7b.txt`：OSC 133 / BEL 透传
- `dogfood-2026-0815-1326.txt`：2026-08-15 13:26 SSH attach 摘录（session `$4` / 点 tab；Phase C 已修）
- `dogfood-2026-0815-1540.txt`：2026-08-15 15:40（backend 有 capture/%output；切 tab）
- `dogfood-2026-0815-1854.txt`：2026-08-15 18:54 再测（切 tab/状态点好；Codex 仍无画面；log 无 payload）
- `dogfood-2026-0815-2105.txt`：2026-08-15 21:05（闪烁/白屏/越写越长；298k `%output`；`%64` WARN）
- `codex-tui-sanitized.txt`：合成 Codex 风格 TUI；Surface 测试必须 **raw feed**，禁止 `visible_ansi`

新增要求：

1. 每次遇到新的真实输出/复现素材，先抓取落盘（`grab.sh` 参考），确认可稳定复现。
2. 小样本进 `tests/samples/` 并接入断言；大日志进 `tests/logs/` 仅本地使用。
3. 修 bug 时，修复 commit 必须包含该 fixture 的断言，防止回归。

## 7. 功能验收矩阵（当前基线）

> ✅ = 已有自动化用例；⚠️ = 部分覆盖；❌ = 待补。完成声明必须以实际运行结果为准，不以“有代码”为准。

| # | 功能 | 单测 | GUI e2e | 真实 tmux 数据 |
|---|---|---|---|---|
| 1 | QuickConnect 面板 | ✅ model/store/panel 构建 | ❌ 待补（打开/搜索/高亮/回车连接） | ⚠️ 连接流程在 e2e 覆盖 |
| 2 | TargetConfig 窗口 | ✅ options/directory/debounce | ⚠️ SSH toggle debounce 已覆盖；完整窗口流程待补 | ✅ 隔离 tmux 目录发现 |
| 3 | Project 连接流程 | ✅ project_flow | ✅ attach→create→attach | ✅ e2e 真实 tmux |
| 4 | 常驻 Scene / EventPump / WorkspacePool | 连接复用与切换 | 切 workspace 零 FFI、detach 保留 session | 隔离 tmux |
| 5 | 统一 status bar（左中右 + 最右三按钮） | ✅ lifecycle / status_bar | ✅ linux_chrome_e2e S5/S6 | — |
| 5b | 鼠标点 tab 切窗口 | ✅ attach session id（C7.0） | ✅ S13a；live S13b | ✅ dogfood-1326 + 1540（1540 已无「忽略其它 session」） |
| 6 | 主题切换 + 重报色 | ✅ theme/font | ⚠️ 偏好持久化已覆盖；即时切换/颜色重报待补 | ⚠️ 部分 |
| 7 | 状态栏模式切换 | ✅ set_mode | ❌ 待补 | ❌ 待补 |
| 8 | 字体缩放 Ctrl+=/-/0 → config.toml | ✅ keymap/config | ✅ linux_prefs_e2e S10 | — |
| 9 | Pane 全屏 | ✅ layout 状态 | ✅ zoom e2e；本地布局切换待补 | ✅ e2e 真实 tmux |
| 10 | Tab 门禁 + 事件策略 | ✅ tab_gate/event_policy | ❌ 待补 | ❌ 待补 |
| 11 | resize→feed + 输出合并 | ✅ pane_view 25ms | ⚠️ replica 播种在，几何仍有损（C8） | ✅ core 单测有真实样本 |
| 11b | 终端层末帧渲染 | ✅ render_policy | ⚠️ S3/S4/S9 只 contains 末帧 token，不比行号 | ⚠️ 合成 CUP；勿用空的 real-codex.txt |
| 12 | 镜像模式丢弃应答 | ✅ mirror + 真实 OSC 样本 | ✅ mirror e2e | ✅ 真实样本 |
| 13 | 键位扩展 | ✅ keymap defaults | ⚠️ Alt+S/V/1/2 与 Ctrl+Alt+1..5 workspace 已覆盖；Quit/字体/全屏按键待补 | — |
| 14 | i18n 补齐 | ✅ en/zh parity | ✅ 面板 tab/占位文案在 panel e2e 断言 | — |
| 15 | scrollback 上限/seq/search | ✅ emulate C1.* | — | — |
| 16 | 粘贴安全 | ✅ mirror sanitize | — | — |
| 17 | ReplicaStore + 后台 feed | ✅ replica/pool | — | — |
| 18 | OSC/BEL 注意力信号 | ✅ emulate + E1 fixture | — | ✅ osc-attention-tmux3.7b.txt |
| 19 | 状态机/聚合/静音 | ✅ attention::* | — | — |
| 20 | 三 tab 面板 | ✅ panel_model | ✅ linux_panel_e2e | — |
| 21 | peek/一行答复 | ✅ panel 钩子 | ✅ linux_panel_e2e / linux_attention_e2e | ✅ attention e2e 真实 tmux |
| 22 | 红点/标题 | ✅ attention_ui 字符串 | ✅ linux_attention_e2e | ✅ 注入 BEL + printf |
| 23 | 配置页 widget_name | ✅ config | ✅ linux_prefs_e2e | — |
| 24 | pane-cmd 订阅 | ✅ protocol/backend | — | ✅ tmux_backend scenario5 |
| 25 | URL 点击 | ✅ url_detect | ✅ linux_render_e2e S11 | — |
| 26 | RenderPolicy 末帧 | ✅ render_policy | ✅ linux_render_e2e S3/S4 | ✅ live CUP 脚本 S9 |
| 27 | 独立 TabBar | — | ✅ Phase C 已删第二条带子 | — |
| 28 | 状态 popover 真点击 + 颜色 | ✅ CSS 三色 | ✅ C8.4 clicked；⚠️ 无 SSH 上下行（E4） | — |
| 29 | 几何 visible_ansi ASCII 底行 | ✅ C8.1 snapshot | ✅ C8.2/C8.5 ASCII PROMPT | ⚠️ 不够测 Codex |
| 30 | Surface/VTE 原生滚动历史 | ✅ Index `scroll_history` 只供搜索 | ⚠️ 既有 C8.3 必须迁移为 VTE scrollback 证据，不能由 replica dump 驱动 | — |
| 31 | 真隔离 tmux echo | ✅ replica | ⚠️ S8 contains TOKEN | ✅ capture-pane |
| 32 | loopback SSH 远端 tmux | ✅ TmuxRuntime SSH | ✅ linux_ssh_e2e（W18，自启 sshd） | ✅ 远端 -L |
| 33 | Codex TUI UTF-8+真彩播种 | ❌ `ch as u8`（E1） | ❌ 待 E2 | ✅ codex-tui-sanitized.txt |
| 34 | CUP 半帧不打烂 VTE | ❌ 仍 feed last_visible_frame（E3） | ❌ 待 E3 | 1854 len 1365/2730 |
| 35 | SSH popover 上下行 | ❌ 无计数 | ❌ 待 E4 | — |
| 36 | Search tab 搜 PaneBuf | ✅ `search_all` | ✅ linux_feature_e2e / linux_search_jump_e2e | ✅ 真 attach token |
| 37 | 前台 ls 不进 attention | ✅ Done+BecameVisible | ⚠️ feature e2e 后台 Done；前台路径靠 apply 后 on_became_visible | ✅ OSC 133 |
| 38 | Agents/Commands 分类 + Attention 生命周期 + Enter 跳转 | ✅ running/done/read + agent identity | ✅ linux_panel_e2e；linux_titlebar_sidebar_e2e | ✅ 隔离 tmux fake process（无模型调用） |
| 39 | attach 离屏历史 | ✅ `capture_pane_with_history` | ✅ linux_attach_history_e2e | ✅ 夹具 `-S -` vs `-p` |
| 40 | 回底按钮 | — | ✅ muxterm-jump-latest + linux_jump_count_e2e | — |
| 41 | 断线水印 | — | ✅ linux_disconnect_e2e | ✅ 隔离 kill-server |
| 42 | blocked 看见不熄 / 正则 live | ✅ state 穷举表 | ✅ linux_attention_semantics_e2e | ✅ 真 BEL + NEED_INPUT |
| 43 | 自动重连 + 断线不漏 | — | ✅ linux_reconnect_e2e + linux_ssh_reconnect_e2e | ✅ detach-client 保 session |
| 44 | scroll lock | — | ✅ linux_scroll_lock_e2e | ✅ 离屏历史夹具 |
| 45 | 搜索滚到命中 + 高亮 | — | ✅ linux_search_highlight_e2e | ✅ 离屏 token |
| 46 | 前台 Done 静默 / 看见即熄 / 静音 | ✅ 转移表 | ✅ linux_attention_1_0_e2e | ✅ osc133_d_only.py |
| 47 | 搜索范围 pane/ws/all + pane 查找 | ✅ search_pane/workspace/all | ✅ linux_search_scope_e2e | ✅ 两工作区 token |
| 48 | 上次看到这里 | — | ✅ linux_last_seen_e2e | ✅ 切 pane |
| 49 | 命令刻度红绿跳转 | ✅ osc133_records_command_marks | ✅ linux_command_marks_e2e | ✅ osc133_rounds.py |

## 8. 新增功能验收矩阵模板

| 功能 | 单测用例 | GTK e2e 用例 | 真实 tmux fixture | 页面可用性 |
|---|---|---|---|---|
| （名称） | 覆盖：…… | 覆盖：…… | 文件：…… | 入口：…… |

新功能合入前，表格不允许留空列。

## 9. 页面手动验收清单

自动化无法覆盖的视觉/交互检查，启动 `./build/linux/muxterm` 后逐项确认：

- 默认窗口有一个 tab / 一个 pane，焦点在终端
- Alt+T 新 tab；Alt+S / Alt+V 水平/垂直分割（Alt+D / Alt+Shift+D 为兼容别名）；Alt+1/2/0
  切 tab；Ctrl+Alt+1..5 按侧栏固定编号切 workspace；Alt+[ / Alt+] 切 pane
- Alt+P 命令面板可用；Alt+Q QuickConnect 面板打开、搜索、连接
- TargetConfig 窗口可编辑保存；目录补全不竞态
- 状态栏显示正确、点击窗口可切 tab；状态栏模式可切换
- 字体 Ctrl+= / Ctrl+- / Ctrl+0 即时生效且写入 `config.toml`；主题切换即时生效
- 只有一条 status bar：左/中/右同步 tmux，最右状态/通知/新建；没有第二条 tab 带
- 进入已有大量输出的 pane（或 Codex 刷屏）时画面落在当前帧且几何正确（提示符在底部），不从历史重放
- 滚轮向上能看到唯一 Surface/VTE 自己累积的 scrollback，滚回底部恢复直播；Index/replica
  只供搜索，不能为滚轮重播 ANSI
- 点状态点弹出连接摘要；SSH 显示 connecting/connected 颜色，以及 down=/up= 流量
- 前台自己跑完的命令（如 ls）不要出现在 attention；后台等待/完成才提醒
- 侧栏 Agents 常驻全部 agent，Commands 收集其它命令/shell；黄色 running、绿色 done、已读 agent 无点
- Attention 只显示全部 running 命令与未读 done 命令；已读后消失；不创建预览终端，选择后 Enter 跳转
- 搜索能搜到 pane 文本并跳转
- Codex/htop 全屏 TUI 头栏和底栏同时在，不要空白或挤成一团
- Pane 全屏进入/恢复；attach / new / ssh 向导三种路径可用；退出干净

### 视觉验收（截图 + 看图模型）

- 需要看像素的验收（主题、字体、布局观感）用截图交给 `gpt-5.6-luna` 看图，再由开发模型（当前 `deepseek-v4-flash`）修改。
- 截图验收只是补充，**不替代**第 3.6 节的断言测试；模型目录声明支持图片不等于实测可用，首次使用前先拿一张截图冒烟。

## 10. 完成定义（DoD）

- [ ] 单测存在且通过（含真实 fixture 断言）
- [ ] GUI e2e 存在且通过（Xvfb + 隔离 tmux）
- [ ] 真实 tmux 数据在测试中通过
- [ ] 功能在页面上按第 9 节可用
- [ ] `fmt` / `check` / `clippy -D warnings` / `all-features` 全绿
- [ ] 独立英文 commit，无 `Co-authored-by`，未 push（除非明确要求）
- [ ] 汇报中明确区分默认 / GTK / SSH / all-features 的验证证据

## 11. 常见坑（务必先查）

- `cat` 是 bat alias → 一律 `/bin/cat`。
- 用裸 `sleep` “修”时序失败 → 换成硬超时轮询。
- `--all-features` 并发 streaming 失败 → 先 `--test-threads=1` 复现，不掩盖。
- 镜像模式查询应答泄漏 → 查 `should_forward_replies` / `real-gitlg-osc-query.txt`。
- GTK 首帧：一次 `capture-pane` 的原始字节 `vte.feed`，**禁止** live 路径 `visible_ansi` dump，也禁止 `get_pane_output` 当滚动历史重放。
- `visible_ansi` 只给 Index（搜索）；禁止 skip 空行当 Index 单测。
- 状态点禁止 `GestureClick` + 测试里直接 `popover.popup()`；必须 `connect_clicked`。
- 镜像 VTE **不要**强制 `scrollback_lines=0`；滚动走 VTE，禁止 replica dump 冒充滚轮。
- CUP 风暴禁止 `vte.reset` 追帧；1365/2730 是前后半，都要 feed。
- dogfood：`dogfood-2026-0815-*.txt` 都要读（含 2105）；原 `test_2026-0815-*.log` 只许 `rg`。
- GTK 首帧尺寸错误 → 按 pane 的 cols/rows resize，不要用 client 尺寸代替 pane 尺寸。
- GTK 与 tmux 行列差一 → 用 pane 的 `WxH`，不是 `refresh-client -C` 的 client 尺寸。
- 测试 server 没清理 → 创建与清理必须带同一个 `-L`。
- `*.log` 不许提交；`tests/samples/*.txt` 必须提交。

---

## 12. Attach fidelity：attach 后必须可继续使用（2026-08-24）

Attach 的验收不是“列表可见”或“topology 恢复”，而是以下完整行为：

1. Existing Connections 生产 row click 能 attach 已有 2 tabs/3 panes；
2. Attach 后立即执行水平 split、垂直 split、NewTab；
3. 等待每个 mutation 的唯一 Completed；
4. 切换 tabs/panes，通过真实 VTE commit 发送 echo；
5. server、Core、GTK layout、Surface geometry、VTE 文本和搜索归属一致。

当前 required runtime matrix 是 tmux/Herdr × local/loopback SSH；每格使用隔离 tmux `-L`
或 named Herdr session。GTK 场景必须由生产 GLib timer 列出 Existing rows，不能只调用
`test_poll_once()`。

最小回归入口：

- `runtime_transport_matrix_contract`：真实 Runtime attach 后 H/V split、NewTab、switch、
  echo、detach/reattach；
- `linux_runtime_transport_matrix_e2e::attach_then_mutate_existing`：真实 Existing row、
  Alt+S、Alt+V、`+`、VTE echo、非零 geometry；
- Herdr-local incident：固定大 baseline 下 attach→split→NewTab→echo，并在
  `G_DEBUG=fatal-criticals` 下要求正常退出。

测试停止规则：每个生命周期转换一个单元契约，每个 registry cell 一个 canonical workflow，
只为新的 ordering/generation/payload invariant 增加定向 regression，不扩展成全笛卡尔积。

## 13. SSH 端口弹层（2026-09-30）

- `transport::ssh::address::tests`：真实 `ssh -G -F` 的 Include / Match、HostName、IPv4/IPv6、
  AddressFamily、DNS 选择及解析失败。只解析测试配置，不连接用户机器。
- `protocol::ffi::functions::ssh_ports::tests`：地址先于慢端口扫描返回、两类错误独立、
  Workspace 地址隔离和关闭清理；**手动转发不再要求端口先被发现**（`FixedForward`
  固定本地端口），停止后记录清空；使用 MockRuntime，不操作用户服务器。
- `gpui_chrome::ssh_workspace_ports_show_remote_rows_and_forward_actions`：SSH 面板
  的远端行 / 转发中 / 失败 / 已转发行与徽标；`model::ports` 验证 SSH 快照与本机快照
  不会串台。
- macOS `SSHPortPickerE2ETests`：真实弹层的 Forward / Stop 与 Open 列位置，远端 IP + 远端端口，
  IPv6、切换目标、地址未就绪、原有转发操作及明暗外观。浏览器入口注入回调，测试不启动浏览器。

核对依据：2026-09-30T15:29:19+08:00 核对
[OpenSSH ssh(1)](https://github.com/openssh/openssh-portable/blob/master/ssh.1) 的 `-G`、
[ssh_config(5)](https://github.com/openssh/openssh-portable/blob/master/ssh_config.5) 的 HostName / AddressFamily，
及 [Rust ToSocketAddrs](https://doc.rust-lang.org/std/net/trait.ToSocketAddrs.html) 的 DNS 阻塞行为。
2026-09-30T15:31:39+08:00 核对
[AppKit alignmentRect(forFrame:)](https://developer.apple.com/documentation/appkit/nsview/alignmentrect(forframe:))：
布局断言以内容对齐矩形为准，按钮 frame 还包含阴影等装饰。
