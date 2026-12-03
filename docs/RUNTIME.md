# RUNTIME.md — Runtime 是什么

产品树：[`WORKSPACE.md`](WORKSPACE.md)。Catalog：[`CATALOG.md`](CATALOG.md)。
tmux 适配：[`LAYER-MAPPING.md`](LAYER-MAPPING.md)。
像素：[`SURFACE.md`](SURFACE.md)。Herdr 流/身份：[`HERDR-RUNTIME-STABILITY.md`](HERDR-RUNTIME-STABILITY.md)。
专项门禁：[`HERDR-TESTING.md`](HERDR-TESTING.md)。
待接的 Herdr 侧信道：[`PROTOCOL-BACKLOG.md`](PROTOCOL-BACKLOG.md)。
OSC 7501 program status 已在 VT 内实现，来源优先级见
[`ACTIVITY-DETECTION.md`](ACTIVITY-DETECTION.md)。

Herdr adapter 以官方 [Concepts](https://herdr.dev/docs/concepts/)、
[Socket API](https://herdr.dev/docs/socket-api/)、[CLI](https://herdr.dev/docs/cli-reference/)
为准；产品层不出现 Herdr wire 名。

**一句话：** Runtime 是给一个 Muxterm Workspace **填** Tab/Pane、收字节、执行 Task 的接口。
tmux、shell、Herdr 都是实现。SSH 不是 Runtime，是 Transport。GUI 不许按实现名字写
`if herdr`，只许问 `support()`。

---

## 1. 词

| 词 | 是什么 | 不是什么 |
|---|---|---|
| **Runtime** | `trait Runtime`。connect / execute / drain_events / shutdown，外加 `support()` | 池；Catalog；GUI Window |
| **RuntimeProvider** | 自注册插件。`new_instance(Arc<dyn TargetConnection>, spec)` | 已经 attach 的实例 |
| **Transport** | 字节怎么到对端：local / `ssh <alias>` | 会不会 split、有没有 worktree |
| **TargetConnection** | 可复用的 target 级连接；`open_channel` 产出 `ByteChannel` | Workspace |
| **Muxterm Workspace** | `Runtime(Transport) + path`。用户切换的单位 | tmux `$N`；Herdr named session；git worktree |
| **Tab / Pane** | Workspace 内部结构。所有 Runtime 都必须给出 | tmux window/pane 本体；Herdr `w2:t1` 本体 |
| **Herdr session** | Herdr **server 命名空间**（默认 socket，或 `--session work`） | 产品层 Session（已删） |
| **Herdr workspace** | Herdr 里一个项目容器（`w2`） | git worktree |
| **git worktree** | 同一仓库的第二份 checkout | Muxterm Workspace |
| **Herdr worktree** | 一份 git checkout **打开成** Herdr workspace，并带 provenance | 产品新层级 |

Worktree 就叫 worktree，不要再发明「工作树」当类型名。

### 1.1 和 tmux 怎么对齐

Herdr 的 socket 就是 tmux 的 `-L`：一条 server，上面挂很多可切换的格子。格子里是 tab → pane。

**Herdr 没有 window 这一层。** tmux 的 window 直接等于 Herdr 的 tab，等于 Muxterm 的 Tab。

| 口头 | Herdr 官方 | tmux | Muxterm |
|---|---|---|---|
| socket | named session / `herdr.sock` | `-L` 那个 server | `TargetConnection`（herdr 通道） |
| 能 `ls` 出来的 space | **workspace** `w2` | `tmux ls` 的 session | 池里一格 Workspace |
| tab | tab `w2:t1` | window `@N` | Tab |
| pane | pane `w2:p1` | pane `%N` | Pane |
| workspace / 缩进 / new worktree | **worktree** | 没有原生 | Projects 层；Herdr 走 native 能力 |

**Herdr 的 workspace 就是那个 space，不是 worktree 功能。** `worktree.create` 之后仍是单独一格 space。

---

## 2. Runtime × Transport

删除复合 mode：

```text
不要：LocalShell / LocalTmux / SshShell / SshTmux / RuntimeMode
要：  RuntimeId × TransportId + target data
```

兼容矩阵自动计算，不手写：

```text
compatible(runtime, transport) :=
    runtime.channel_requirements() ⊆ transport.supported_channels()
```

| Runtime | 需要的通道 | 数量 / 时机 |
|---|---|---|
| tmux | `Exec { argv: tmux -L <sock> -CC attach|new, pty: true }` | 1 条，connect 时 |
| shell | `Exec { argv: $SHELL, cwd: path, pty: true }` | **每个 pane 1 条**，NewTab / Split 时按需 |
| herdr | `UnixSocket { path: herdr.sock }`（SSH 侧由 transport 转发） | 1 条，同一 server 的多个实例共享 |

`new_instance` 只构造、不连接；`connect()` 才开通道。Runtime 看不见 local/ssh。

local 支持 `Exec` + `UnixSocket`；ssh 支持 `Exec`（远端命令）+ `UnixSocket`（转发）。
新增 Transport 只要声明 `supported_channels`，所有 Runtime 自动可组合。

具体类型不对外导出。生产构建里 `runtime/{tmux,herdr,shell}` 是 `mod` 不是
`pub mod`。组合根只在 `RuntimeRegistry::with_builtins` 点名 Driver。
Catalog / Workspace / FFI 只调 `RuntimeProvider` / `dyn Runtime`。
集成测试若仍要构造具体类型，打开 `test-harness` feature（`scripts/test.sh` 已加）。

禁止 Catalog 实现 `TmuxRuntime::new()`。可见性细则见 [`MODULE-SURFACE.md`](MODULE-SURFACE.md)。

---

## 3. `trait Runtime`

需要 `Box<dyn Runtime>`，因此 async 方法用 `#[async_trait]`。
（Rust 1.75 起 trait 内 `async fn` 脱糖为 `impl Future`，不可 dyn 分发：
[Rust 1.75.0 blog](https://blog.rust-lang.org/2023/12/28/Rust-1.75.0/)。）

```rust
#[async_trait]
pub trait Runtime: Send {
    fn id(&self) -> RuntimeId;
    fn name(&self) -> &'static str;
    fn support(&self) -> RuntimeCapabilitySet;
    async fn connect(&mut self) -> Result<(), RuntimeError>;
    fn execute(&mut self, task: &Task) -> Result<TaskOutcome, RuntimeError>;
    fn drain_events(&mut self, out: &mut RuntimeBatch);
    async fn shutdown(&mut self) -> Result<(), RuntimeError>;
}

pub struct RuntimeBatch {
    pub control: Vec<ControlEvent>,
    pub render:  Vec<RenderEvent>,
    pub signals: Vec<RuntimeSignal>,
}
```

`RuntimeSignal` 不是 `ActivityRecord`：Runtime 只报告 wire 上看到的事实
（`PaneAgentChanged`、进程名、退出码），不知道 Workspace 名 / Project / Template。

错误类型是 `thiserror` 枚举（`RuntimeError`），不是 `anyhow`。

Runtime 不负责：枚举所有 target、管理其他 Workspace、决定 Project 列表、创建另一个 Workspace、
向 frontend 暴露 concrete type。

`execute` 碰到没有的能力：返回 `TaskOutcome::Rejected`，不要 panic，不要悄悄 no-op。

异步 mutation：有界入队返回 `Accepted { operation_id }`，最终通过 `MutationSettled` 恰好一次
报告 Completed 或 Failed。同步操作仍返回 `Done`。frontend 不得把 Accepted 当完成。

Surface 增量丢失时，产品 Task 是 `RequestPaneSnapshot`。Tmux 产出 `PaneSnapshot`；Herdr 换
generation 等新的 full `PaneFrame`；Shell 无 Runtime 侧网格则 `Rejected`，frontend 保留已有
baseline，不能重放任意 byte suffix。

### 3.1 `RuntimeProvider`

```rust
pub trait RuntimeProvider: Send + Sync {
    fn id(&self) -> RuntimeId;
    fn name(&self) -> &'static str;
    fn support(&self) -> RuntimeCapabilitySet;
    fn channel_requirements(&self) -> &'static [ChannelKind];
    fn discover(&self, conn: &dyn TargetConnection) -> Result<Vec<ExistingCandidate>, RuntimeError>;
    fn new_instance(
        &self,
        conn: Arc<dyn TargetConnection>,
        spec: &WorkspaceSpec,
    ) -> Result<Box<dyn Runtime>, RuntimeError>;
}
```

`discover` 只在有 `Discover` 能力时有意义（tmux list-sessions / herdr workspace.list）。

### 3.2 `RuntimeCapability`

枚举标 `#[non_exhaustive]`，以后只加变体。GUI / Pool / CLI **只根据这个切片**决定画不画入口。

| 变体 | 意思 | Tmux | Shell | Herdr |
|---|---|---|---|---|
| `PersistDetach` | shutdown/关窗后远端还在，能再 attach | 是 | 否 | 是 |
| `Discover` | 连接前能列出可 open 的候选 | 是 | 否 | 是 |
| `MultiTab` | `NewTab` / `SwitchTab` 有意义 | 是 | 是 | 是 |
| `SplitPane` | `SplitPane` 有意义 | 是 | 是 | 是 |
| `SharedClientResize` | 一条控制通道上的 client 尺寸 | 是 | 否 | 视协议 |
| `SplitResize` | 后端维护 split 树，分隔条拖动要提交绝对轴向尺寸 | 是 | 否 | 是 |
| `WorktreeList` | **runtime 原生**列出 checkout | 否 | 否 | 是 |
| `WorktreeCreate` | **runtime 原生**建 checkout 并打开 | 否 | 否 | 是 |
| `WorktreeOpen` | **runtime 原生**打开已有 checkout | 否 | 否 | 是 |
| `WorktreeRemove` | **runtime 原生** `git worktree remove`（不删分支） | 否 | 否 | 是 |

`SplitResize` 是 `Task::ResizePaneAxis { target, dir, size }` 的准入条件：前端拖动时只改本地
预览（`pane_ratio_overrides`），松手才提交 `size`（首子树的字符格）。后端必须把比例落到自己的
布局里——Herdr 走 `layout.export` 定位分隔条（方向 + first 边缘叶子）再 `layout.set_split_ratio`，
tmux 走 `resize-pane`。不写回的话前端预览一丢（切 tab、下一次布局刷新）用户就看到「又变回去」。
`size → ratio` 的换算在 Core：Herdr 的 ratio 是 `first = round(extent * ratio)`（不额外扣分隔列），
所以 `extent` 取该节点所有叶子 rect 的包围盒。

`Worktree*` 收窄为「runtime 原生」。tmux / shell 不报这些能力，**不等于**用户没有 worktree：
Projects service 用 generic 策略（git over TargetConnection）补齐，见 [`WORKSPACE.md`](WORKSPACE.md) §3。
`TmuxRuntime::support()` 仍然不含 `Worktree*`。

禁止：

```text
if spec.runtime == "herdr" { show_worktree_ui() }
```

### 3.2.1 pane 进程根（端口归属用）

```rust
fn pane_process_roots(&self) -> Vec<(PaneId, TabId, u32)>;
```

默认空实现。Runtime 回答「这个 pane 里跑的东西，进程号从哪开始」：

| Runtime | 来源 | 说明 |
|---|---|---|
| `Shell` | `LocalPane.pid` | SSH 工作区返回空：远端 pid 在本机没有意义 |
| `Tmux` | `#{pane_pid}` 订阅值 | 只存本机 pid |
| `Herdr` | `pane.process_info` → `shell_pid` | 后台线程 5s 节流，前台 workspace 才探 |

它只用于**归属**：`core::ports` 把监听端口的 pid 沿 ppid 链往上走（最多 64 层），
撞到哪个 pane 根就归给哪个 pane。这样不解析 pane 输出、不猜 cwd，服务不打印 URL
也能定位。Runtime 仍然不暴露 concrete type；`(pane, tab, pid)` 是产品层的三元组。

`core::os::local_port_snapshot()` 采集本机事实（unix：`lsof -nP -iTCP -sTCP:LISTEN`，
缺 `lsof` 时退 `ss -ltnpH` + `ps -eo pid=,ppid=`；Windows：`netstat -ano` + `tasklist`
+ `Win32_Process`）。`Muxterm::refresh_workspace_ports()` 2s 节流、后台线程扫描，
SSH 工作区的 `pane_process_roots` 是空（远端 pid 在本机没有意义）。

`ports::scan_ports()` 一次扫描出两份数据：`attributed`（撞到 pane 根的端口）和
`machine`（其余本机监听）。**pane 根为空也照扫**：归属断链（服务被 daemonize、
父进程退出）时前端仍然要列得出端口，否则面板就是一句「没有服务」而机器上跑着一堆。

`core::forward::ManualForward` 是手动转发：在 `127.0.0.1` / `0.0.0.0` 上起 listener，
TCP 代理到 `127.0.0.1:<port>`。listener **永远**绑临时端口，不用目标端口号：目标是服务
自己占着时根本绑不上；目标还空着时绑上会让转发连回自己（一个连接就能把线程和 fd 打满）。
转发是会话级（`Muxterm::manual_port_forwards`），`close_workspace` 一并丢弃。

### 3.3 Runtime 权威 agent 状态

Agent lifecycle 不是 Herdr 专属产品类型，也不新增 `RuntimeCapability`。能提供结构化状态的
Runtime 产出 `RuntimeSignal` / 产品事件 `PaneAgentChanged { pane, agent, initial }`。

`PaneAgentInfo` 保存通用 status、显示名、标题、tokens、cwd、revision 等；不得含 Herdr
public pane id 或 event 名。`initial=true` 只播种现状，不制造 blocked/done 通知；
`agent=None` 释放权威来源，Workspace 恢复 OSC/BEL/正则启发式。Activity 领域消费通用模型。

---

## 4. Transport 三层

| 层 | 职责 |
|---|---|
| **TransportProvider** | `list_targets`、`supported_channels`、`connect(target) → Arc<dyn TargetConnection>`、探活 |
| **TargetConnection** | 可复用。`open_channel(ChannelRequest) → ByteChannel`、`probe` |
| **ByteChannel** | read / write / resize / shutdown / EOF |

`ConnectionRegistry`（`TargetId → Arc<dyn TargetConnection>`）属 transport 领域，由 Muxterm 持有。
不叫 pool，不拥有 Workspace。同一 SSH host / 同一 Herdr socket 一份 `Arc`。

Runtime 不判断 SSH，不直接拼接 `tmux -CC` 或 Herdr socket 路径以外的 wire（路径来自 spec）。

列出 SSH 不是 attach SSH：列出 / 探活用 `ssh -o BatchMode=yes -o ConnectTimeout=2`，
**不要 `-tt`**。`-tt` 会灌 MOTD，把 `list-sessions` 解析成空。

---

## 5. daemon

daemon **不是**独立 Runtime target，也**不**进入 `RuntimeId × TransportId` 矩阵。

它是 **shell runtime 的 daemon 化执行形态**：PTY/进程组放进独立进程，frontend 经 unix socket
连回来。产品语义不变：从池里扔掉 = 会话结束，没有 PersistDetach。

IPC 必须传输三条 lane 的事件流（原始 render 字节 + control + signal），不能再是
`DumpState` JSON 快照 + 本地 diff。wire contract 落在 `runtime/shell/`，CLI 只负责启动宿主。
Core 不得 `use crate::frontend::cli`。

---

## 6. 对照表

### 6.1 tmux（细节 [`LAYER-MAPPING.md`](LAYER-MAPPING.md)）

| tmux | Muxterm |
|---|---|
| 一条 session（按**名字**） | 一个 Workspace + 一个 TmuxRuntime 实例 |
| window `@N` | Tab |
| pane `%N` | Pane；字节 → `PaneOutput` |
| 控制 client detach | `Task::Detach`；session 还在 |

`$N` / `%output` / `send-keys` **只允许出现在** `runtime/tmux`。

### 6.2 Herdr

| Herdr | Muxterm |
|---|---|
| named session / 默认 `herdr.sock` | TargetConnection（UnixSocket 通道） |
| workspace `w2` | 一个 Workspace + 一个 HerdrRuntime 实例 |
| tab `w2:t1` | Tab |
| pane `w2:p1` | Pane |
| `terminal.frame` full/diff | `PaneFrame` / `PaneOutput` |
| `worktree.*` | Projects native 策略；provenance 同步回 Project |
| `pane.agent_status_changed` | `RuntimeSignal` → Activity |

同一 `TargetConnection` 可被多个 HerdrRuntime 共享。不要每个 Workspace 再开一条 socket。

协议 19 的 headless workspace 可能给出零尺寸 layout rect。这是 Herdr wire sentinel：
adapter 必须保留上一份有效 geometry；`PaneInfo` 不得看到 0×0。细节见
[`HERDR-RUNTIME-STABILITY.md`](HERDR-RUNTIME-STABILITY.md)。

**pane 上 tmux 与 Herdr 互斥。** 接 Herdr 不是把身份租出去。tmux 路径上的 OSC/BEL 必须继续自己活。

远程 Herdr：Transport `ssh` + Runtime `herdr`。AttachOnly 只连接已运行的 namespace。
用户明确选择 CreateIfMissing 时，如果指定 namespace 尚未运行，Core 通过 SSH 启动
headless `herdr --session <name> server`，等待 socket 就绪后再发现或创建 workspace；没有
指定 namespace 且远端没有任何 Herdr session 时使用 default。不要使用 `herdr --remote`，
它负责远端安装/更新流程，不属于 Muxterm 的 SSH attach 路径。命令细节见
[Herdr CLI reference](https://herdr.dev/docs/cli-reference/)（核对时间：2026-09-24 10:49:09 +08:00）。
SSH Unix socket 转发使用独立的 SSH 连接（`ControlMaster=no`），创建 workspace 前
的 `ping` 会短重试，覆盖转发刚建立或 Herdr socket handoff 的瞬时窗口。

转发子进程由 `core::forward::ssh::SshUnixSocketForward` 独占持有：`Connect` 只缓存
`Weak`，活动 channel 才持有强引用。最后一个 channel 关闭时同步终止 ssh 进程组并
删除 `/tmp/mt-fwd-<pid>-<token>/`；缓存本身不能延长子进程生命周期。新转发以
`muxterm-sshd` 作为 argv[0]，并放进独立 session。应用启动时
`core::forward::reaper` 扫描 `/tmp/mt-fwd-*`：所有者为存活的 muxterm 进程时跳过，
否则只清理当前 uid、0700、名字严格匹配的目录，并终止命令行确实指向该目录的
ssh / muxterm-sshd。SIGTERM/SIGINT 与 panic hook 也会先杀已登记的转发；SIGKILL
留下的孤儿由下一次启动清理。

Herdr workspace id 不再复用项目 `path`。生成五段 `WorkspaceId` 时第五段优先 `workspace_id`。

#### Workspace 中更新 Runtime

GUI 根据 `support(RuntimeUpdate)` 在 workspace 侧栏与快速面板的已打开 workspace 行显示
更新图标，经 C FFI 启动 Core 后台任务并读取阶段、版本和错误。更新期间显示进度并禁用
重复点击，失败后可重试。安装与连接状态由 Runtime 持有；前端只负责按钮和提示。
快速面板的更新/关闭按钮固定在行尾，和侧栏一样：关闭贴右，更新紧挨在关闭左侧。
隐藏更新按钮不移动关闭按钮。名称从编号右侧开始，不为左侧操作栏留空。窗口缩放
不改变按钮到右边缘的距离。
macOS 行操作先把展示用 replica/attention id 映射到 Scene 的 Core WorkspaceId，再进入
CommandQueue；状态也按 Core WorkspaceId 读取并投影回行。排队期间立即显示等待状态，
启动请求被拒绝时在原行显示错误，不只提示被快速面板遮住的主窗口状态栏。

Herdr 的流程：检查所选 server 的 `live_handoff` 能力 → 在同一 TargetConnection 独立运行
`herdr update`（清除 `HERDR_ENV`/`HERDR_SESSION`，stdin 为 `/dev/null`）→ 读取新二进制的
`--version` 和 `api schema --json`。plain `herdr update` 只替换磁盘上的客户端；正在运行的
server 仍是更新前启动的旧进程。ping 的 `version` 或 `protocol` 与这份新二进制不同时，对所选
namespace 调用 `server.live_handoff`，传入 `import_exe`、`expected_version`、
`expected_protocol`。这是更新按钮的主要路径：把旧进程换成新二进制，pane 进程继续跑。
只有 ping 已经同时报出安装后的版本和 protocol，才说明这个进程就是那份二进制，此时不交接、
不重开流。交接后的 snapshot 必须仍包含 workspace；空列表或缺少当前 workspace 时不发布关闭，
pane/tab 保持原 id。重连前钉住用户当前 tab/pane，避免快照焦点跳到第一个 tab。同一 server
的已打开 Workspace 一起重连，保留 tab/pane id、shell 进程和旧 Surface；所有已启动 pane 都
收到新 full baseline 后才报告完成。新打开的 Workspace 使用 connect 时的新快照，不重放历史
更新快照。同一 target 同时只允许一个安装任务。

接管连接提前断开时以新 server 的 snapshot 验证结果。安装失败、缺少热交接能力、包管理器
安装或新二进制的 wire 格式尚不支持时报告原因，保留原 server；不调用 stop，不向 pane
注入更新命令。直接安装使用 Herdr 当前配置的更新频道；Homebrew/mise/Nix 由官方 CLI 返回
对应更新指引。本功能不改变已有 shell 的环境，UTF-8 初始化只作用于新创建的 pane。

核对来源：[Herdr installation/update](https://herdr.dev/docs/install/#update)、
[CLI reference](https://herdr.dev/docs/cli-reference/)、
[Session state](https://herdr.dev/docs/session-state/)（plain `herdr update` 保留
endpoint-generation-1 server；`--handoff` 才替换正在运行的 server）、
[v0.9.1 API schema command](https://github.com/herdrdev/herdr/blob/v0.9.1/src/cli/api.rs)、
[v0.9.1 live handoff parameters](https://github.com/herdrdev/herdr/blob/v0.9.1/src/api/schema/server.rs)。
文档核对时间：`2026-09-30T10:53:30+08:00`；源码核对时间：`2026-09-30T10:58:52+08:00`。
旧进程与新二进制的交接依据复核时间：`2026-10-09T15:23:47+08:00`
（[Session state](https://herdr.dev/docs/session-state/)：plain `herdr update` 保留正在运行的
server；`--handoff` / `server.live_handoff` 才在不结束 pane 进程的前提下替换它。本机
`herdr 0.8.0` 的 `herdr status --json` 把 client 与 server 分开，并带 `restart_needed`）。
隔离 named session 的 local/loopback SSH 回归见 `tests/herdr_runtime_update.rs`；下载步骤
使用测试通道，真实执行 socket handoff/重连，绝不替换开发机 Herdr 安装。
指定 `MUXTERM_TEST_HERDR_UPDATE_BINARY=/absolute/path/herdr` 可运行跨版本交接。
本机已验证官方 [v0.9.1](https://github.com/herdrdev/herdr/releases/tag/v0.9.1) 从
0.8.0/protocol 19 到 0.9.1/protocol 22 的 local/loopback SSH 交接；二进制 SHA-256 与
官方 asset digest 一致。发布元数据核对时间：`2026-09-30T11:33:50+08:00`。

### 6.3 Shell

自己分配 Tab/Pane id。支持 local/SSH Transport，但没有 Discover、没有 PersistDetach、没有
原生 Worktree。从池里扔掉 = 进程结束。

---

## 7. 字节与 Surface

Live 路径不因 Runtime 而改：

- 进入 `(WorkspaceId, PaneId)` 常驻 Surface 的是 **原始字节**
- 禁止 live `visible_ansi` → `vte.reset`
- Index 消费经过 generation 过滤的 frame/output；Surface 只消费原始 `PaneFrame`/`PaneOutput`
- Herdr `pane.read` 只生成 Index 快照，永不 feed Surface
- gap 后 live 必须先 fenced；只有权威 `PaneSnapshot` / full `PaneFrame` 后才能恢复

输入：tmux `send-keys`（字节通道用 `-H`）。Herdr 的键盘输入全部走同一个 API
socket，保证顺序：Ctrl / Tab / Enter / Esc / Backspace / Alt+字符 走
`pane.send_keys`，由 Herdr 按 pane 当前键盘协议编码（kitty / modifyOtherKeys
下是 CSI-u，普通 shell 是控制字节）；普通文本与 CSI 走 `pane.send_text`
（原样写 PTY，不要逐键 `pane.send_input`，那会自动加 bracketed-paste）。
把 `0x05` 或 `ESC f` 原样写进已被协商成 kitty 协议的 pane，shell 只会回显
`^E` / `^[f`，行编辑不认。两条 RPC 同 socket 串行，所以文本+Enter 不会
跨通道抢先。

Herdr 同一终端同时只有一个 controller 的约束是 **adapter 内部**的 wire 事实，不是 frontend
的「前台校准」或 `set_foreground` 产品 API。frontend 不再维护 foreground/background slot。
旧 generation 的 Frame/Closed/Error 不能改变当前流或像素。

---

## 8. Discovery 与打开

列出发生在 **RuntimeProvider::discover**，不在活 Runtime 实例上。门面是 Catalog，见
[`CATALOG.md`](CATALOG.md)。产品打开入口是 `OpenRequest`，不是 `WorkspaceSpec`。

| Runtime | 连接前能列出什么 | 打开 |
|---|---|---|
| tmux | 本机或 ssh 上的 session **名** | resolver → Pool.open |
| herdr | Connect 上 `workspace.list` | 同一 TargetConnection 上新实例 |
| shell | 无 Discover；目录来自 Project / 文件系统 | create 语义 |

`discover_targets(transport)` = 怎么到那儿。Existing 行 = 该 target 上各 provider 的可 attach 格子。

Project / Recent / Existing 不能把 `TargetConfig` 直接压成裸 `WorkspaceSpec`。
`AttachOnly` 是普通重连；只有用户本次明确新建才允许 `CreateIfMissing`。

同一 target 的异步列表请求带单调 request generation，旧 completion 不能覆盖新 target。

---

## 9. Attach 后生命周期

Create、Attach、Reattach 只是 bootstrap 来源；完成后都必须进入同一个
`Connected/task-capable` 状态。不得依据 bootstrap 来源改变 `NewTab` / split / `WriteRaw` /
`PaneOutput` 语义。

```text
Create | Attach | Reattach
    -> Connected + initial Surface ready
    -> Accepted(operation_id)
    -> authoritative topology/focus/layout + pane baseline
    -> MutationSettled(Completed | Failed)
    -> Connected（或 Detached）
```

contract 测试矩阵由 registry 的 runtime×transport 枚举生成。tmux 用 `-L muxterm-test-*`；
Herdr 用 named session `muxterm-test-*`。

---

## 10. 明确不做

- 产品层 Session、虚拟 Window、把 GUI 窗一对一映射成 tmux window 或 Herdr workspace
- frontend 里 git worktree / herdr CLI 拼命令
- 为 Herdr 单独做侧边栏、agent 列表、插件市场
- 用 Herdr 的 agent 状态当 Muxterm 的身份
- 把 `DaemonRuntime` 注册成第四种用户可选 Runtime
- 复合 `RuntimeMode`；`WorkspaceSpec::build_runtime()` 字符串工厂作为产品路径
- 改 live 像素契约；`visible_ansi` 进 Surface
- 对用户默认 tmux `kill-server`；对 Herdr `herdr server stop`

## 11. 终端环境与 attach

Muxterm 在目标机器探测实际安装的 UTF-8 locale，不假定 SSH 目标有 `en_US.UTF-8`。
Shell 的 PTY 与 tmux 控制客户端同时设置终端能力；Herdr 的新 workspace/tab/split 显式
传入 locale。tmux 的 new-session 使用 `-e` 保证第一个 pane 正确；attach 后经同一条
命令队列设置所选 session 的 `LANG/LC_CTYPE/LC_ALL` 和 `COLORTERM`，让后续 pane
继承。不会修改 tmux 全局环境，也不会覆盖 tmux 自己管理的 pane `TERM`。

attach 不能修改已经运行的 shell 的环境。恢复旧 shell 需要用户在 shell 提示符内调整
locale 或新建 pane；客户端不以发送 `export` 文本的方式假装设置进程环境。

Herdr 还有一层：server 重启时恢复的 pane 继承 **server 启动时的环境**，不是创建 pane
时传入的 `env`。server 若由不带 UTF-8 locale 的 shell 拉起，它恢复的旧 pane 会一直是
C locale（zsh 把中文输入显示成 `<00ad>`，提示符里的 `⇣` 变成 `\M-b\M-^G\M-#`）；
muxterm 新开的 workspace/tab/split 仍带 locale。修法：让 muxterm 重新拉起 server
（它会探测目标 locale 并写进 server 环境），或在那个 pane 里
`export LANG=C.utf8 LC_CTYPE=C.utf8; exec zsh -l`。已在运行的 shell 不会被改写。
`tests/tmux_locale_contract.rs` 验证本地/隔离 SSH attach、后续 pane、新 session 首个 pane，
以及其他 session 和全局环境不变；Herdr 的六条创建路径见 `herdr_locale_contract.rs`。

依据：tmux 官方 [GLOBAL AND SESSION ENVIRONMENT](https://github.com/tmux/tmux/blob/master/tmux.1)
和 Herdr [pane API schema](https://github.com/herdrdev/herdr/blob/v0.9.1/src/api/schema/panes.rs)。
核验时间：2026-09-29 17:04:15 +08:00。
