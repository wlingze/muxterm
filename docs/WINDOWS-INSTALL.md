# Windows 安装与无控制台启动

本文记录 Windows 发布形态的两个决定：Inno Setup 安装包，以及 GUI 子系统 +
`CREATE_NO_WINDOW` 的启动方式。对应的实现与验证命令都在仓库内。

## 产物

| 文件 | 内容 |
|------|------|
| `muxterm-windows-x86_64.zip` | 便携包：`muxterm.exe` + 图标 PNG |
| `muxterm-windows-x86_64-setup.exe` | Inno Setup 安装包 |

两个产物都由 `.github/workflows/release.yml` 的 `build-windows` job 生成；
安装包同时出现在 `ci-gpui-frontend` 的 Windows artifact 里，PR 阶段就会编译。

## 为什么选 Inno Setup

- 单文件 `setup.exe`，用户双击即可安装；不需要 MSI 的 WiX 工具链。
- 原生支持 `DisableDirPage=no`（向导里自选安装目录）和
  `PrivilegesRequired=lowest`（默认按用户安装，不弹 UAC）。
- 卸载器自动删除安装的文件、快捷方式和注册表中的卸载项；`[Code]` 可以
  额外询问是否删除用户配置/缓存。
- `windows-latest` runner 预装 Inno Setup（当前镜像为 6.7.1），CI 不需要
  额外下载；本地可用 `winget install JRSoftware.InnoSetup`。简体中文语言文件
  `installer/windows/ChineseSimplified.isl` 随仓库提供，不依赖 runner 自带的
  语言包。

MSI/WiX 的优点是组策略分发和更严格的组件引用计数，但需要额外维护 WiX
工程与 ICE 校验；当前只有一个 exe，收益不足。NSIS 也能做同样的事，但
Inno 的向导、语言文件和卸载生命周期钩子更直接。

## 安装行为

脚本：`installer/windows/muxterm.iss`

- 默认目录：`{autopf}\Muxterm`。`PrivilegesRequired=lowest` 下
  `{autopf}` = `%LOCALAPPDATA%\Programs`；在向导里选择管理员模式后 =
  `Program Files`。
- `DisableDirPage=no`：始终显示目录页。`UsePreviousAppDir=yes`：升级时
  预填上次目录，仍可修改。
- 安装内容全部写在所选目录：`muxterm.exe`、`README.txt`、图标 PNG。
- 开始菜单项始终创建；桌面快捷方式是可选项（默认不勾）。
- `MinVersion=10.0.17763`（Windows 10 1809，ConPTY 下限）。
- 安装完成后可直接启动（`postinstall`，静默安装跳过）。

卸载：

- 删除安装器写入的文件、快捷方式和卸载注册项。
- 额外删除自更新留下的 `muxterm.muxterm-backup` / `muxterm.muxterm-new`。
- 卸载结束时询问是否删除 `%APPDATA%\muxterm` 与 `%LOCALAPPDATA%\muxterm`；
  默认 No，静默卸载不询问也不删除。
- 不会递归删除用户自选的整个安装目录（例如用户装到 `C:\Tools`），
  只删除安装器自己写入的文件。

## 无控制台启动

### 1. GUI 子系统

`src/main.rs`：

```rust
#![cfg_attr(windows, windows_subsystem = "windows")]
```

发布版 exe 不再由系统分配控制台，双击不会出现黑色窗口。

### 2. 从终端运行时连接父控制台

GUI 子系统进程从 cmd/PowerShell 启动时没有标准句柄，`--version`、CLI
子命令和 TUI 会丢输出/输入。`muxterm::os::attach_console()` 在 `main`
开头执行：

- 已经连着控制台：直接返回。
- stdout/stderr 是管道或文件（重定向、CI、Git Bash）：直接返回，不破坏
  重定向。
- 否则调用 `AttachConsole(ATTACH_PARENT_PROCESS)`；成功后才用
  `CONIN$` / `CONOUT$` 补齐缺失的标准句柄。双击启动没有父控制台，
  `AttachConsole` 失败，保持无窗口。

打开 GPUI 窗口前 `os::detach_console()` 断开连接，避免窗口旁边一直挂着
控制台。

已知取舍：cmd.exe 和 PowerShell 启动 GUI 子系统程序后立即返回提示符，
不会等待进程退出；输出仍会打印。TUI 交互建议用 Git Bash 或 Windows
Terminal（它们等待子进程）。

### 3. 所有子进程 `CREATE_NO_WINDOW`

统一入口在 `src/core/os.rs`：

```rust
pub fn command(program: impl AsRef<OsStr>) -> std::process::Command;
pub fn tokio_command(program: impl AsRef<OsStr>) -> tokio::process::Command;
```

Windows 分支调用 `creation_flags(CREATE_NO_WINDOW)`；Unix 分支原样构造。
生产代码不再直接 `Command::new`。覆盖的调用点：

| 文件 | 子进程 |
|------|--------|
| `src/core/os.rs` | `taskkill`、`netstat`、`tasklist`、`powershell`、`lsof`、`ss`、`ps` |
| `src/core/forward/ssh.rs` | `ssh` 转发、测试用 `sh` |
| `src/core/forward/reaper.rs` | `ps` 孤儿扫描 |
| `src/core/discovery/mod.rs` | 本地 `tmux`、SSH discovery |
| `src/core/discovery/existing.rs` | `herdr session list`、`ssh` |
| `src/core/transport/connection.rs` | `ssh`、target command |
| `src/core/transport/ssh/address.rs` | `ssh -G` |
| `src/core/transport/temporary_file.rs` | 异步 `ssh` 文件传输 |
| `src/core/runtime/tmux/client.rs` | 异步 `tmux` client |
| `src/core/runtime/tmux/status.rs` | `ssh` / `tmux` status 查询 |
| `src/core/runtime/herdr/forward.rs` | Herdr SSH 转发 |
| `src/core/runtime/herdr/provider.rs` | `herdr status --json` |
| `src/core/update/versions.rs` | 更新后重启新版本 |
| `src/core/update/install.rs` | macOS `hdiutil` |
| `src/core/protocol/terminal/process.rs` | `ps` |
| `src/core/performance.rs` | macOS `sample` |
| `src/frontend/linux/app/window_discovery.rs` | `ssh` |
| `src/frontend/linux/ui/target_config_window_ui.rs` | `ssh` |
| `src/frontend/macos.rs` | `open` 与 app 启动 |

`portable-pty` 的本地 shell 走 ConPTY（伪控制台），不会额外开窗口；
它内部不使用本仓库的 `Command`。

`tests/**`、`build.rs` 仍直接使用 `Command::new`：测试运行在控制台测试
进程里，build.rs 在编译期执行，都不属于发布程序的子进程。

## 构建与验证

Linux 上能做的：

```bash
cargo fmt --all -- --check
cargo check --no-default-features --features ffi
cargo test --no-default-features --features ffi,test-harness --lib
bash -n scripts/build-installer-windows.sh
bash -n scripts/release-package.sh
```

Windows 上（Git Bash）：

```bash
./scripts/build-gpui-windows.sh --release
./scripts/build-installer-windows.sh
# 安装包：build/windows/muxterm-windows-x86_64-setup-<version>.exe
```

手工验收：

1. 双击 `build/windows/muxterm.exe`：只出现应用窗口，没有控制台。
2. `cmd /c build\windows\muxterm.exe --version`：有版本输出，无新窗口。
3. 在 Git Bash 运行 `./build/windows/muxterm.exe --version`：输出可被管道捕获。
4. 安装到自定义目录（例如 `D:\Apps\Muxterm`），确认 exe/README 都在该目录。
5. 卸载，确认安装目录清空；在提示框选 Yes 时配置/缓存也被删除。

CI 验证：`ci-gpui-frontend` 的 Windows job 与 `release` 的 `build-windows`
都会执行 `scripts/build-installer-windows.sh`；发布 job 还会断言
`muxterm-windows-x86_64-setup-${FS_VERSION}.exe` 存在。
