//! Real named-session compatibility checks for Herdr client-socket formats.
//! Set MUXTERM_TEST_HERDR_V20_BINARY and MUXTERM_TEST_HERDR_V22_BINARY
//! to the matching official binaries to exercise newer formats.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use muxterm::test_support::core::catalog::Catalog;
use muxterm::test_support::core::muxterm::Muxterm;
use muxterm::test_support::core::protocol::task::{Task, TaskOutcome};
use muxterm::test_support::core::protocol::{PaneId, TabId};
use muxterm::test_support::core::runtime::herdr::observe::{
    channel, ObserveStream, PaneStreamEvent, StreamMode,
};
use muxterm::test_support::core::runtime::herdr::session::HerdrSession;
use muxterm::test_support::core::transport::registry::ConnectionRegistry;
use muxterm::test_support::core::workspace::{WorkspacePool, WorkspaceSpec};
use support::herdr_test_support::IsolatedHerdr;

#[test]
fn v20_named_session_streams_real_pane_frames() -> Result<()> {
    let Some(binary) = std::env::var_os("MUXTERM_TEST_HERDR_V20_BINARY") else {
        return Ok(());
    };
    let binary = PathBuf::from(binary);
    let herdr = IsolatedHerdr::start_with_binary("protocol-v20", &binary);
    let (_workspace, _tab, target) = herdr.create_workspace("/tmp", "protocol-v20");
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let snapshot = session.snapshot()?;
    ensure!(
        snapshot.protocol == 20,
        "expected protocol 20, got {}",
        snapshot.protocol
    );
    let (tx, rx) = channel();
    let _stream = ObserveStream::start_with_session(
        session,
        &target,
        PaneId(1),
        1,
        StreamMode::Control,
        false,
        80,
        24,
        tx,
    )
    .context("connect v20 control stream")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(PaneStreamEvent::Frame { full: true, .. }) =
            rx.recv_timeout(Duration::from_millis(100))
        {
            return Ok(());
        }
    }
    anyhow::bail!("v20 pane did not deliver a full frame")
}

#[test]
fn v22_named_session_streams_real_pane_frames() -> Result<()> {
    let Some(binary) = std::env::var_os("MUXTERM_TEST_HERDR_V22_BINARY") else {
        return Ok(());
    };
    let binary = PathBuf::from(binary);
    let herdr = IsolatedHerdr::start_with_binary("protocol-v22", &binary);
    let (_workspace, _tab, target) = herdr.create_workspace("/tmp", "protocol-v22");
    herdr.wait_for_pane_process(&target);
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let snapshot = session.snapshot()?;
    ensure!(
        snapshot.protocol == 22,
        "expected protocol 22, got {}",
        snapshot.protocol
    );
    let (tx, rx) = channel();
    let mut stream = ObserveStream::start_with_session(
        session,
        &target,
        PaneId(1),
        1,
        StreamMode::Control,
        false,
        80,
        24,
        tx,
    )
    .context("connect v22 control stream")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_full = false;
    while Instant::now() < deadline {
        if let Ok(PaneStreamEvent::Frame { full: true, .. }) =
            rx.recv_timeout(Duration::from_millis(100))
        {
            saw_full = true;
            break;
        }
    }
    ensure!(saw_full, "v22 pane did not deliver a full frame");

    // A real child requests mouse reporting, then checks press, hover and
    // wheel bytes. The server must publish mode changes to this direct client.
    let script = herdr.socket_path().with_file_name("muxterm-mouse-probe.py");
    std::fs::write(
        &script,
        r#"import os, select, sys, termios, time
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
mode = termios.tcgetattr(fd)
mode[3] &= ~(termios.ECHO | termios.ICANON)
termios.tcsetattr(fd, termios.TCSANOW, mode)
try:
    os.write(1, b'\x1b[?1003h\x1b[?1006hMOUSE_READY\r\n')
    received = bytearray()
    deadline = time.monotonic() + 8
    expected = (b'\x1b[<0;4;10M', b'\x1b[<35;5;11M', b'\x1b[<64;38;13M')
    while time.monotonic() < deadline:
        if select.select([fd], [], [], 0.1)[0]:
            received.extend(os.read(fd, 128))
            if all(item in received for item in expected):
                os.write(1, b'MOUSE_OK\r\n')
                break
finally:
    os.write(1, b'\x1b[?1003l\x1b[?1006l')
    termios.tcsetattr(fd, termios.TCSANOW, old)
"#,
    )?;
    let command = format!("python3 {}\r", script.display());
    stream.send_input(command.as_bytes())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut captured = false;
    while Instant::now() < deadline {
        if let Ok(PaneStreamEvent::MouseCapture { enabled: true, .. }) =
            rx.recv_timeout(Duration::from_millis(100))
        {
            captured = true;
            break;
        }
    }
    ensure!(captured, "v22 direct attach did not publish mouse capture");
    stream.send_input(b"\x1b[<0;4;10M\x1b[<35;5;11M")?;
    stream.scroll_at(1, Some((37, 12)), 0)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(PaneStreamEvent::Frame { bytes, .. }) =
            rx.recv_timeout(Duration::from_millis(100))
        {
            if bytes
                .windows(b"MOUSE_OK".len())
                .any(|part| part == b"MOUSE_OK")
            {
                return Ok(());
            }
        }
    }
    anyhow::bail!("v22 child did not receive click, hover and wheel")
}

/// 真实 herdr pane：`pane.process_info` 的 `shell_pid` 加上本机进程树，
/// 能把 pane 里起的 web 服务端口归到这个 pane。
///
/// 这条覆盖端口面板最关键的一环：herdr 不给 pid 快照，pid 只能另开一次
/// `pane.process_info`；归属也不解析 pane 输出，只走 ppid 链。
#[test]
#[cfg(unix)]
fn installed_pane_process_info_attributes_a_local_port() -> Result<()> {
    use muxterm::test_support::core::ports::attribute_ports;

    let python = std::process::Command::new("python3")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !matches!(python, Ok(status) if status.success()) {
        return Ok(());
    }

    let herdr = IsolatedHerdr::start("ports-probe");
    let (_workspace, _tab, target) = herdr.create_workspace("/tmp", "ports-probe");
    herdr.wait_for_pane_process(&target);
    let session = Arc::new(HerdrSession::new(herdr.name(), herdr.socket_path()));
    let info = session
        .call(
            "pane.process_info",
            serde_json::json!({ "pane_id": target }),
        )
        .context("pane.process_info")?;
    let shell_pid = info["process_info"]["shell_pid"]
        .as_u64()
        .context("process_info.shell_pid missing")? as u32;
    ensure!(shell_pid > 0, "herdr returned shell_pid 0");

    let port = 45_600 + (std::process::id() % 1_000) as u16;
    session
        .call(
            "pane.send_text",
            serde_json::json!({
                "pane_id": target,
                "text": format!("python3 -m http.server {port} --bind 127.0.0.1\n"),
            }),
        )
        .context("start the local web server")?;

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(300));
        let Ok(snapshot) = muxterm::test_support::core::os::local_port_snapshot() else {
            continue;
        };
        let owned = attribute_ports(
            &snapshot.listeners,
            &snapshot.parents,
            &[(PaneId(1), TabId(1), shell_pid)],
        );
        if let Some(found) = owned.iter().find(|found| found.port == port) {
            ensure!(found.pane == PaneId(1), "port attributed to the wrong pane");
            return Ok(());
        }
    }
    anyhow::bail!("herdr pane shell {shell_pid} never owned port {port}")
}

#[test]
fn installed_tab_switch_accepts_input_before_control_stream_is_ready() -> Result<()> {
    // required CI 安装 GitHub latest，协议号随版本变；这里只要 Muxterm 认识。
    tab_switch_accepts_immediate_input(IsolatedHerdr::start("switch-input-installed"), None)
}

#[test]
fn v20_tab_switch_accepts_input_before_control_stream_is_ready() -> Result<()> {
    let Some(binary) = std::env::var_os("MUXTERM_TEST_HERDR_V20_BINARY") else {
        return Ok(());
    };
    tab_switch_accepts_immediate_input(
        IsolatedHerdr::start_with_binary("switch-input-v20", &PathBuf::from(binary)),
        Some(20),
    )
}

#[test]
fn v22_tab_switch_accepts_input_before_control_stream_is_ready() -> Result<()> {
    let Some(binary) = std::env::var_os("MUXTERM_TEST_HERDR_V22_BINARY") else {
        return Ok(());
    };
    tab_switch_accepts_immediate_input(
        IsolatedHerdr::start_with_binary("switch-input-v22", &PathBuf::from(binary)),
        Some(22),
    )
}

fn tab_switch_accepts_immediate_input(
    herdr: IsolatedHerdr,
    expected_protocol: Option<u64>,
) -> Result<()> {
    let executor = tokio::runtime::Runtime::new()?;
    let _entered = executor.enter();
    let (workspace_id, _first_tab, first_wire) = herdr.create_workspace("/tmp", "switch-input");
    let session = HerdrSession::new(herdr.name(), herdr.socket_path());
    let protocol = session.snapshot()?.protocol;
    match expected_protocol {
        Some(expected) => ensure!(
            protocol == expected,
            "unexpected Herdr protocol {protocol}, expected {expected}"
        ),
        // 19 / 20 / 22 是 Muxterm 现有编码器；其它协议要显式失败。
        None => ensure!(
            matches!(protocol, 19 | 20 | 22),
            "unsupported Herdr protocol {protocol}"
        ),
    }
    let created = herdr
        .cli()
        .args([
            "tab",
            "create",
            "--workspace",
            &workspace_id,
            "--label",
            "second",
        ])
        .output()?;
    ensure!(
        created.status.success(),
        "tab create: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    herdr.wait_for_pane_process(&first_wire);

    let spec = WorkspaceSpec::herdr(
        herdr.name(),
        &workspace_id,
        herdr.socket_path().to_string_lossy(),
    );
    let catalog = Catalog::with_builtins();
    let mut connections = ConnectionRegistry::new();
    let mut pool = WorkspacePool::default();
    let runtime = Muxterm::new_runtime(&catalog, &mut connections, &spec)?;
    let workspace = executor.block_on(pool.open_spec_with_runtime(&spec, runtime))?;
    ensure!(workspace.state().tabs().len() == 2, "expected two tabs");
    let target_tab = workspace
        .state()
        .tabs()
        .iter()
        .find(|tab| !tab.active)
        .context("missing hidden tab")?
        .id;
    let target_pane = workspace
        .state()
        .panes(&target_tab)
        .first()
        .context("missing target pane")?
        .id;
    ensure!(
        workspace.execute(Task::ResizeClient {
            cols: 100,
            rows: 30
        })? == TaskOutcome::Done,
        "client resize failed"
    );
    ensure!(
        workspace.execute(Task::ResizePane {
            target: target_pane,
            cols: 100,
            rows: 30
        })? == TaskOutcome::Done,
        "pane resize failed"
    );
    ensure!(
        workspace.execute(Task::SwitchTab { target: target_tab })? == TaskOutcome::Done,
        "tab switch failed"
    );
    let output_path =
        std::env::temp_dir().join(format!("muxterm-test-herdr-switch-input-{}", herdr.name()));
    let command = format!("printf EARLY_OK > {}\r", output_path.display());
    ensure!(
        workspace.execute(Task::WriteRaw {
            target: target_pane,
            data: command.into_bytes()
        })? == TaskOutcome::Done,
        "immediate input failed"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let _ = workspace.refresh();
        if std::fs::read_to_string(&output_path).is_ok_and(|text| text == "EARLY_OK") {
            let _ = std::fs::remove_file(&output_path);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!(
        "input sent directly after protocol {protocol} tab switch never reached the shell"
    )
}

/// 分离的「文本」与「Enter」两次 WriteRaw 必须按点击顺序执行。
///
/// 回归：产品把文本走 `pane.send_text`、编辑键走 `pane.send_keys`，两者是
/// 同一条 API socket 上的串行调用；一旦有人把其中一条改回 control stream
/// 的 `Input`，两条通道就没有顺序保证，远端会先执行 Enter 再收到文本。
#[test]
fn installed_text_and_enter_keep_their_order() -> Result<()> {
    let herdr = IsolatedHerdr::start("write-raw-order");
    let executor = tokio::runtime::Runtime::new()?;
    let _entered = executor.enter();
    let (workspace_id, _tab, pane) = herdr.create_workspace("/tmp", "write-raw-order");
    herdr.wait_for_pane_process(&pane);
    let spec = WorkspaceSpec::herdr(
        herdr.name(),
        &workspace_id,
        herdr.socket_path().to_string_lossy(),
    );
    let catalog = Catalog::with_builtins();
    let mut connections = ConnectionRegistry::new();
    let mut pool = WorkspacePool::default();
    let runtime = Muxterm::new_runtime(&catalog, &mut connections, &spec)?;
    let workspace = executor.block_on(pool.open_spec_with_runtime(&spec, runtime))?;
    let target = workspace.state().panes(&workspace.state().tabs()[0].id)[0].id;
    let output_path =
        std::env::temp_dir().join(format!("muxterm-test-herdr-order-{}", herdr.name()));
    let command = format!("printf ORDER_OK > {}", output_path.display());
    // 两次独立调用：文本一次，Enter 一次。跨通道会让 Enter 抢先。
    ensure!(
        workspace.execute(Task::WriteRaw {
            target,
            data: command.into_bytes()
        })? == TaskOutcome::Done
    );
    ensure!(
        workspace.execute(Task::WriteRaw {
            target,
            data: vec![0x0d]
        })? == TaskOutcome::Done
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let _ = workspace.refresh();
        if std::fs::read_to_string(&output_path).is_ok_and(|text| text == "ORDER_OK") {
            let _ = std::fs::remove_file(&output_path);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    anyhow::bail!("text and Enter lost their order: {output_path:?} never appeared")
}

/// kitty 键盘协议下，产品按键必须与 Herdr 自己的语义编码一致。
///
/// 真实回归：pane 里的程序请求 kitty 协议后，裸 `0x01` / `ESC f` 只会被回显
/// （`^A` / `^[f`），行编辑不认。产品必须走 `pane.send_keys`，由 Herdr 按
/// pane 的协议编码（这里应为 CSI-u）。断言用「产品输出 == herdr CLI 输出」，
/// 不硬编码具体序列，跨协议版本都成立。
#[test]
fn installed_keys_match_herdr_semantic_encoding_in_a_kitty_pane() -> Result<()> {
    let herdr = IsolatedHerdr::start("kitty-keys");
    let executor = tokio::runtime::Runtime::new()?;
    let _entered = executor.enter();
    let (workspace_id, _tab, pane) = herdr.create_workspace("/tmp", "kitty-keys");
    herdr.wait_for_pane_process(&pane);
    let session = HerdrSession::new(herdr.name(), herdr.socket_path());
    let spec = WorkspaceSpec::herdr(
        herdr.name(),
        &workspace_id,
        herdr.socket_path().to_string_lossy(),
    );
    let catalog = Catalog::with_builtins();
    let mut connections = ConnectionRegistry::new();
    let mut pool = WorkspacePool::default();
    let runtime = Muxterm::new_runtime(&catalog, &mut connections, &spec)?;
    let workspace = executor.block_on(pool.open_spec_with_runtime(&spec, runtime))?;
    let target = workspace.state().panes(&workspace.state().tabs()[0].id)[0].id;

    let script = std::env::temp_dir().join(format!("muxterm-kitty-probe-{}", herdr.name()));
    // `$1` = 十六进制输出文件，`$2` = 就绪标记。先请求 kitty，再读一个键。
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         stty raw -echo\n\
         printf '\\033[>1u'\n\
         printf 'READY_%s\\n' \"$2\"\n\
         perl -e 'alarm 2; binmode STDIN; my $b; sysread(STDIN,$b,8); open(my $f, \">\", $ARGV[0]) or die; print $f unpack(\"H*\", $b // \"\"); close $f;' \"$1\"\n\
         stty sane\n",
    )?;

    let mut capture = |label: &str, cli_keys: &str, payload: Vec<u8>| -> Result<String> {
        let hex_path = std::env::temp_dir().join(format!("muxterm-kitty-{}-{label}", herdr.name()));
        let _ = std::fs::remove_file(&hex_path);
        let run = herdr
            .cli()
            .args([
                "pane",
                "run",
                &pane,
                "sh",
                script.to_str().context("script path")?,
                hex_path.to_str().context("hex path")?,
                label,
            ])
            .output()?;
        ensure!(
            run.status.success(),
            "pane run failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let marker = format!("READY_{label}");
        let ready_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < ready_deadline {
            if session
                .pane_read_ansi(&pane)
                .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(&marker))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if cli_keys.is_empty() {
            ensure!(
                workspace.execute(Task::WriteRaw {
                    target,
                    data: payload
                })? == TaskOutcome::Done
            );
        } else {
            let out = herdr
                .cli()
                .args(["pane", "send-keys", &pane, cli_keys])
                .output()?;
            ensure!(
                out.status.success(),
                "pane send-keys failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let _ = workspace.refresh();
            if let Ok(hex) = std::fs::read_to_string(&hex_path) {
                if !hex.trim().is_empty() {
                    let _ = std::fs::remove_file(&hex_path);
                    return Ok(hex.trim().to_string());
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        anyhow::bail!("{label}: kitty pane never received the key")
    };

    let cli_ctrl_a = capture("ctrl-a-cli", "ctrl+a", Vec::new())?;
    let product_ctrl_a = capture("ctrl-a-product", "", vec![0x01])?;
    ensure!(
        product_ctrl_a == cli_ctrl_a,
        "Ctrl-A 与 herdr 语义编码不一致: product={product_ctrl_a} cli={cli_ctrl_a}"
    );
    ensure!(
        cli_ctrl_a != "01",
        "kitty pane 里 Ctrl-A 仍是裸字节，herdr 自己的编码也不对: {cli_ctrl_a}"
    );

    let cli_alt_f = capture("alt-f-cli", "alt+f", Vec::new())?;
    let product_alt_f = capture("alt-f-product", "", vec![0x1b, b'f'])?;
    ensure!(
        product_alt_f == cli_alt_f,
        "Alt-F 与 herdr 语义编码不一致: product={product_alt_f} cli={cli_alt_f}"
    );

    let _ = std::fs::remove_file(&script);
    Ok(())
}
