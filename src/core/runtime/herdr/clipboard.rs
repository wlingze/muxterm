//! Herdr 应用剪贴板属于前台 shell 客户端，不属于某个 pane。
//! 只在用户授权且窗口有焦点时连接。所有网络 I/O 在 worker 中执行。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

use super::channel::ChannelIo;
use super::session::HerdrSession;
use super::wire::write_message;
use super::wire_compat::{decode_payload, MAX_V22_FRAME_SIZE};
use crate::protocol::terminal::emulate::decode_clipboard_payload;

const ENDPOINT_CONTROL: u32 = 20;
const CLIPBOARD: u8 = 5;
const SHELL_RESIZE: u32 = 12;
const MAX_CLIPBOARD_BASE64: usize = 1024 * 1024;
const CODECS: [(&str, &str); 4] = [
    ("snapshot", "shell.snapshot.v1"),
    ("surface", "shell.surface.v1"),
    ("input", "shell.input.semantic.v1"),
    ("blob", "shell.blob.v1"),
];

type Size = (u16, u16);

struct State {
    /// None 结束这一代连接。重新聚焦会使用独立的 State，不重放旧文本。
    viewport: Option<Size>,
    /// 系统剪贴板只保留最新值；远端突发写入不会积压在 GUI 线程。
    latest: Option<Result<String>>,
}

pub(super) struct ClipboardEndpoint(Arc<Mutex<State>>);

impl ClipboardEndpoint {
    pub(super) fn start(session: Arc<HerdrSession>, viewport: Size) -> Result<Self> {
        let state = Arc::new(Mutex::new(State {
            viewport: Some(viewport),
            latest: None,
        }));
        let worker = Arc::clone(&state);
        std::thread::Builder::new().name("herdr-clipboard".into()).spawn(move || {
            if let Err(err) = run(&session, &worker) {
                let mut state = worker.lock().unwrap();
                if state.viewport.is_some() {
                    tracing::warn!(target: "muxterm::herdr", error = %err, "session clipboard disconnected");
                    state.latest = Some(Err(err));
                }
            }
        })?;
        Ok(Self(state))
    }

    pub(super) fn poll(&self, viewport: Size) -> Result<Option<String>> {
        let mut state = self.0.lock().unwrap();
        state.viewport = Some(viewport);
        state.latest.take().transpose()
    }
}

impl Drop for ClipboardEndpoint {
    fn drop(&mut self) {
        self.0.lock().unwrap().viewport = None;
    }
}

fn hello((cols, rows): Size) -> String {
    let mut hello = json!({
        "generation": 1, "surface_size": {"cols": cols, "rows": rows},
        "cell_width_px": 0, "cell_height_px": 0, "pixel_mouse": false,
        "direct_graphics": false, "endpoint_keybindings": false, "mouse_capture": false,
        "surface_active": true, "surface_reuse": true, "surface_delta": true, "surface_scroll": true
    });
    for (name, codec) in CODECS {
        hello[format!("{name}_codecs")] = json!([codec]);
    }
    hello.to_string()
}

fn welcome(payload: &[u8]) -> Result<()> {
    ensure!(
        payload.first() == Some(&(ENDPOINT_CONTROL as u8)),
        "Herdr did not negotiate a shell endpoint"
    );
    let (_, kind, data): (u32, String, String) = decode_payload(payload)?;
    ensure!(
        kind == "endpoint.welcome.v1",
        "unexpected Herdr endpoint greeting"
    );
    let v: Value = serde_json::from_str(&data)?;
    ensure!(
        v["generation"] == 1
            && v["error"].is_null()
            && CODECS
                .iter()
                .all(|(name, codec)| v[format!("{name}_codec")] == *codec),
        "Herdr rejected the clipboard endpoint or negotiated incompatible codecs"
    );
    Ok(())
}

fn run(session: &HerdrSession, state: &Mutex<State>) -> Result<()> {
    let channel = session.open_socket_channel(session.client_socket_path())?;
    let mut io = ChannelIo::new(channel.clone());
    let Some(mut size) = state.lock().unwrap().viewport else {
        return Ok(());
    };
    write_message(
        &mut io,
        &(ENDPOINT_CONTROL, "endpoint.hello.v1", hello(size)),
    )?;
    let mut ready = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut pending = Vec::new();
    loop {
        let Some(new_size) = state.lock().unwrap().viewport else {
            return Ok(());
        };
        if !ready && Instant::now() >= deadline {
            bail!("clipboard endpoint handshake timed out");
        }
        if ready && new_size != size {
            write_message(&mut io, &(SHELL_RESIZE, 0u32, 0u32, new_size, false))?;
            size = new_size;
        }
        let chunk = channel.lock().unwrap().read()?;
        let Some(chunk) = chunk.filter(|b| !b.is_empty()) else {
            std::thread::sleep(Duration::from_millis(15));
            continue;
        };
        pending.extend_from_slice(&chunk);
        let mut offset = 0;
        while pending.len() - offset >= 4 {
            let len = u32::from_le_bytes(pending[offset..offset + 4].try_into().unwrap()) as usize;
            ensure!(
                (1..=MAX_V22_FRAME_SIZE).contains(&len),
                "invalid clipboard endpoint frame size"
            );
            let end = offset + 4 + len;
            let Some(payload) = pending.get(offset + 4..end) else {
                break;
            };
            if !ready {
                welcome(payload).context("clipboard handshake")?;
                ready = true;
                tracing::info!(target: "muxterm::herdr", "session clipboard connected");
            } else if payload[0] == CLIPBOARD && len <= MAX_CLIPBOARD_BASE64 + 8 {
                let (_, data): (u32, String) = decode_payload(payload)?;
                if let Some(text) = decode_clipboard_payload(data.as_bytes()) {
                    state.lock().unwrap().latest = Some(Ok(text));
                }
            } else if payload[0] == 3 {
                bail!("Herdr closed the clipboard endpoint");
            }
            // 画面由已有 pane 流负责。按帧跳过其它消息，不反序列化重复的画面。
            offset = end;
        }
        pending.drain(..offset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::herdr::HerdrRuntime;
    use crate::runtime::Runtime;
    use crate::transport::Connect;

    #[test]
    fn permission_follows_the_target_and_named_socket_not_the_pane_or_hostname_alone() {
        let name = "muxterm-test-clipboard-scope";
        let make = |alias, socket, workspace| {
            HerdrRuntime::new(
                HerdrSession::shared_with_connection(Connect::new("ssh", alias), name, socket),
                workspace,
            )
        };
        let mut a = make("host-a", "/a", "w1");
        let mut sibling = make("host-a", "/a", "w2");
        let mut other_host = make("host-b", "/a", "w1");
        let mut other_socket = make("host-a", "/b", "w1");
        assert!(!a.session_clipboard_permission(None));
        assert!(a.session_clipboard_permission(Some(true)));
        assert!(sibling.session_clipboard_permission(None));
        assert!(!other_host.session_clipboard_permission(None));
        assert!(!other_socket.session_clipboard_permission(None));
        assert!(!sibling.session_clipboard_permission(Some(false)));
        assert!(!a.session_clipboard_permission(None));
    }

    #[test]
    fn welcome_is_required_before_accepting_clipboard_records() {
        let encode = |v: &Value| {
            bincode::serde::encode_to_vec(
                (ENDPOINT_CONTROL, "endpoint.welcome.v1", v.to_string()),
                bincode::config::standard(),
            )
            .unwrap()
        };
        let mut response = json!({"generation": 1});
        for (name, codec) in CODECS {
            response[format!("{name}_codec")] = json!(codec);
        }
        assert!(welcome(&encode(&response)).is_ok());
        response["error"] = json!({"code":"unsupported_generation"});
        assert!(welcome(&encode(&response)).is_err());
        assert!(welcome(&[CLIPBOARD, 0]).is_err());
        assert!(welcome(&[]).is_err());
    }
}
