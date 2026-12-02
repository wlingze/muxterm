//! Herdr pane stream：连 client socket，Hello 后取得终端流；同一 socket 发送
//! 原始输入/resize，并把 `terminal.frame` ANSI 送进 channel。
//!
//! 生产代码**不** `Command::new("herdr")`；这里直接实现 herdr 0.8.0
//! （协议 19）的 bincode 线协议（参考 `~/Developer/terminal/herdr`）。
//!
//! 流有两种模式：
//! - [`StreamMode::Observe`]：只读，可有多个 observer，不拥有输入/resize/takeover 权；
//! - [`StreamMode::Control`]：可写，一个终端同时只有一个 controller。
//!
//! 所有权纪律：reader 事件的每个事件都带 `(pane, generation, event_ordinal)`，
//! Frame 保留 Herdr wire `seq`；runtime 只接受 current generation 且 ordinal
//! 严格递增的事件。start/handshake 由 generation-tagged worker 完成，调用线程
//! 只登记 `Starting`，不能同步等 socket。

use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::protocol::PaneId;

use super::channel::{shutdown, ChannelIo, SharedChannel};
use super::session::HerdrSession;
use super::wire::{ClientMessage, RenderEncoding};
use super::wire_compat::{
    read_stream_message, write_client_message, write_hello, StreamMessage, WireProtocol,
};

/// 一条 pane 流的模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamMode {
    /// 只读 observer（可有多个；不拥有输入/resize/takeover 权）。
    Observe,
    /// 可写 controller（一个终端同时只有一个）。
    Control,
}

impl StreamMode {
    pub fn is_control(&self) -> bool {
        matches!(self, StreamMode::Control)
    }
}

/// observe/control 流事件（reader 线程 → runtime）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneStreamEvent {
    /// 一帧 ANSI 字节（full=true 是全量重绘，否则是增量 diff）。
    Frame {
        pane: PaneId,
        generation: u64,
        /// reader 线程从 1 开始的单调序号（不跨 generation 比较）。
        event_ordinal: u64,
        /// Herdr wire 帧序号（原样取自 TerminalFrame.seq；随新流重置）。
        wire_seq: u64,
        bytes: Vec<u8>,
        width: u16,
        height: u16,
        full: bool,
    },
    /// server 关闭流。
    Closed {
        pane: PaneId,
        generation: u64,
        event_ordinal: u64,
        reason: Option<String>,
    },
    /// 读流出错。
    Error {
        pane: PaneId,
        generation: u64,
        event_ordinal: u64,
        message: String,
    },
    /// Herdr 通知 client：pane 应用打开/关闭了鼠标协议。
    ///
    /// 0.8.0 的直连 pane 流通常收不到该消息；滚轮应通过 AttachScroll
    /// 交给服务端按真实子进程模式分流，不能依赖前端 VT 的 mouseMode。
    MouseCapture {
        pane: PaneId,
        generation: u64,
        event_ordinal: u64,
        enabled: bool,
        sgr_pixels: bool,
    },
    /// 应用写的 OSC 52：Herdr 已 base64 编码好，原样交给剪贴板。
    Clipboard {
        pane: PaneId,
        generation: u64,
        event_ordinal: u64,
        data: String,
    },
    /// pane 协商到的键盘协议；`(0, 0)` = 普通终端字节。
    KeyboardMode {
        pane: PaneId,
        generation: u64,
        event_ordinal: u64,
        flags: u16,
        modify_other_keys_level: u8,
    },
}

/// 把 Herdr `MouseCapture` 转成 DECSET/DECRST，喂进 Surface 的 VT。
pub fn mouse_capture_decset(enabled: bool, sgr_pixels: bool) -> Vec<u8> {
    if enabled {
        if sgr_pixels {
            b"\x1b[?1003h\x1b[?1016h".to_vec()
        } else {
            b"\x1b[?1003h\x1b[?1006h".to_vec()
        }
    } else {
        b"\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1006l\x1b[?1016l".to_vec()
    }
}

fn attach_scroll_message(
    lines: i32,
    column: Option<u16>,
    row: Option<u16>,
    modifiers: u8,
) -> ClientMessage {
    use super::wire::{AttachScrollDirection, AttachScrollSource};
    ClientMessage::AttachScroll {
        source: AttachScrollSource::Wheel,
        direction: if lines > 0 {
            AttachScrollDirection::Up
        } else {
            AttachScrollDirection::Down
        },
        lines: lines.unsigned_abs().min(u16::MAX as u32) as u16,
        column,
        row,
        modifiers,
    }
}

/// start worker 的完成结果（generation-tagged）。
pub enum StreamStartResult {
    Started {
        pane: PaneId,
        generation: u64,
        stream: ObserveStream,
    },
    Failed {
        pane: PaneId,
        generation: u64,
        message: String,
    },
}

/// 一条 pane 的流：持有 reader 线程 + 共享 channel。
pub struct ObserveStream {
    pane: PaneId,
    generation: u64,
    mode: StreamMode,
    wire_protocol: WireProtocol,
    command_stream: Option<ChannelIo>,
    shutdown_channel: Option<SharedChannel>,
    handle: Option<JoinHandle<()>>,
    /// Drop/replace 时置位：reader 据此把「主动关闭造成的 EOF/Error」静默
    /// 掉，不向 Runtime 误报流死亡（否则 replace 替换流会残留一个假的
    /// Error/Closed，把刚重建的新流也一起删掉）。
    dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ObserveStream {
    /// 连接 client socket、握手、按 mode 发 `ObserveTerminal`/`ControlTerminal`，
    /// 然后起 reader 线程。**阻塞**：只允许在 start worker 线程里调用。
    ///
    /// `takeover` 只对 Control 有意义：只有新的本地 focus edge 或真实 input
    /// 建立的 intent 首次 promote 才允许 true；open/reattach/activate 的首个
    /// handshake 必须 false。
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        socket_path: &Path,
        target: &str,
        pane: PaneId,
        generation: u64,
        mode: StreamMode,
        takeover: bool,
        cols: u16,
        rows: u16,
        tx: Sender<PaneStreamEvent>,
    ) -> Result<Self> {
        Self::start_with_session(
            Arc::new({
                let session = HerdrSession::new(
                    "default",
                    super::session::api_socket_path_from_client_or_api(socket_path),
                );
                // 直连测试没有产品侧的 snapshot 步骤；先协商 Server 的 wire
                // 协议号，否则 Hello 固定 19，新版 Server 的
                // `check_client_version` 会直接断开（读到 EOF）。协商失败时
                // 保留默认 19，让紧随其后的握手自己报错。
                let _ = session.snapshot();
                session
            }),
            target,
            pane,
            generation,
            mode,
            takeover,
            cols,
            rows,
            tx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_session(
        session: Arc<HerdrSession>,
        target: &str,
        pane: PaneId,
        generation: u64,
        mode: StreamMode,
        takeover: bool,
        cols: u16,
        rows: u16,
        tx: Sender<PaneStreamEvent>,
    ) -> Result<Self> {
        let channel = session.open_socket_channel(session.client_socket_path())?;
        let mut stream = ChannelIo::with_read_timeout(channel.clone(), Duration::from_secs(30));

        let wire_protocol = WireProtocol::from_number(session.wire_protocol())?;
        write_hello(&mut stream, wire_protocol, cols, rows).context("写 Herdr Hello 失败")?;
        let welcome =
            read_stream_message(&mut stream, wire_protocol).context("读 Herdr Welcome 失败")?;
        match welcome {
            StreamMessage::Welcome {
                version,
                encoding,
                error,
            } => {
                if let Some(e) = error {
                    bail!("Herdr 拒绝握手（version={version}）: {e}");
                }
                if encoding != RenderEncoding::TerminalAnsi {
                    bail!("Herdr 协商了非 ANSI 编码: {encoding:?}");
                }
                if version != wire_protocol.number() {
                    bail!(
                        "Herdr 协议版本不匹配: client {}, server {version}",
                        wire_protocol.number()
                    );
                }
            }
            other => bail!("Herdr 握手响应不是 Welcome: {other:?}"),
        }
        // Welcome 之后去掉握手超时：空闲 Observe 不应每 30s 假死（dogfood 帧长度失败）。
        stream.clear_read_timeout();

        let message = match mode {
            StreamMode::Observe => ClientMessage::ObserveTerminal {
                target: target.to_string(),
            },
            StreamMode::Control => ClientMessage::ControlTerminal {
                target: target.to_string(),
                takeover,
            },
        };
        write_client_message(&mut stream, wire_protocol, &message)
            .context("写 Herdr terminal 请求失败")?;
        let command_stream = ChannelIo::new(channel.clone());

        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_dropped = std::sync::Arc::clone(&dropped);
        let handle = std::thread::spawn(move || {
            let mut stream = stream;
            let mut event_ordinal: u64 = 0;
            loop {
                // 主动 shutdown 期间的 EOF/Error 不发，避免误报流死亡。
                let alive = !reader_dropped.load(std::sync::atomic::Ordering::Acquire);
                match read_stream_message(&mut stream, wire_protocol) {
                    Ok(StreamMessage::Terminal(frame)) => {
                        event_ordinal = event_ordinal.saturating_add(1);
                        if tx
                            .send(PaneStreamEvent::Frame {
                                pane,
                                generation,
                                event_ordinal,
                                wire_seq: frame.seq,
                                bytes: frame.bytes,
                                width: frame.width,
                                height: frame.height,
                                full: frame.full,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(StreamMessage::Shutdown(reason)) => {
                        if alive {
                            event_ordinal = event_ordinal.saturating_add(1);
                            let _ = tx.send(PaneStreamEvent::Closed {
                                pane,
                                generation,
                                event_ordinal,
                                reason,
                            });
                        }
                        return;
                    }
                    Ok(StreamMessage::MouseCapture {
                        enabled,
                        sgr_pixels,
                    }) => {
                        event_ordinal = event_ordinal.saturating_add(1);
                        if tx
                            .send(PaneStreamEvent::MouseCapture {
                                pane,
                                generation,
                                event_ordinal,
                                enabled,
                                sgr_pixels,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(StreamMessage::Clipboard(data)) => {
                        event_ordinal = event_ordinal.saturating_add(1);
                        if tx
                            .send(PaneStreamEvent::Clipboard {
                                pane,
                                generation,
                                event_ordinal,
                                data,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(StreamMessage::KeyboardMode {
                        flags,
                        modify_other_keys_level,
                    }) => {
                        event_ordinal = event_ordinal.saturating_add(1);
                        if tx
                            .send(PaneStreamEvent::KeyboardMode {
                                pane,
                                generation,
                                event_ordinal,
                                flags,
                                modify_other_keys_level,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        if alive {
                            event_ordinal = event_ordinal.saturating_add(1);
                            let _ = tx.send(PaneStreamEvent::Error {
                                pane,
                                generation,
                                event_ordinal,
                                message: err.to_string(),
                            });
                        }
                        return;
                    }
                }
            }
        });

        Ok(Self {
            pane,
            generation,
            mode,
            wire_protocol,
            command_stream: Some(command_stream),
            shutdown_channel: Some(channel),
            handle: Some(handle),
            dropped,
        })
    }

    /// 在 worker 线程里完成 connect+handshake；结果经 `start_tx` 送回调用线程。
    /// 调用线程只登记 `Starting`，不能同步等 socket。
    #[allow(clippy::too_many_arguments)]
    pub fn start_async(
        session: Arc<HerdrSession>,
        target: String,
        pane: PaneId,
        generation: u64,
        mode: StreamMode,
        takeover: bool,
        cols: u16,
        rows: u16,
        event_tx: Sender<PaneStreamEvent>,
        start_tx: Sender<StreamStartResult>,
    ) {
        std::thread::spawn(move || {
            let result = Self::start_with_session(
                session, &target, pane, generation, mode, takeover, cols, rows, event_tx,
            );
            match result {
                Ok(stream) => {
                    let _ = start_tx.send(StreamStartResult::Started {
                        pane,
                        generation,
                        stream,
                    });
                }
                Err(err) => {
                    let _ = start_tx.send(StreamStartResult::Failed {
                        pane,
                        generation,
                        message: err.to_string(),
                    });
                }
            }
        });
    }

    pub fn pane(&self) -> PaneId {
        self.pane
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn mode(&self) -> StreamMode {
        self.mode
    }

    pub fn send_input(&mut self, data: &[u8]) -> Result<()> {
        let stream = self
            .command_stream
            .as_mut()
            .context("Herdr control stream 已关闭")?;
        write_client_message(
            stream,
            self.wire_protocol,
            &ClientMessage::Input {
                data: data.to_vec(),
            },
        )
        .context("写 Herdr terminal input 失败")
    }

    pub fn scroll(&mut self, lines: i32) -> Result<()> {
        self.scroll_at(lines, None, 0)
    }

    pub fn scroll_at(
        &mut self,
        lines: i32,
        position: Option<(u16, u16)>,
        modifiers: u8,
    ) -> Result<()> {
        if lines == 0 {
            return Ok(());
        }
        let stream = self
            .command_stream
            .as_mut()
            .context("Herdr control stream 已关闭")?;
        write_client_message(
            stream,
            self.wire_protocol,
            &attach_scroll_message(
                lines,
                position.map(|(column, _)| column),
                position.map(|(_, row)| row),
                modifiers,
            ),
        )
        .context("写 Herdr terminal scroll 失败")
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let stream = self
            .command_stream
            .as_mut()
            .context("Herdr control stream 已关闭")?;
        write_client_message(
            stream,
            self.wire_protocol,
            &ClientMessage::Resize {
                cols: cols.max(2),
                rows: rows.max(1),
                cell_width_px: 0,
                cell_height_px: 0,
            },
        )
        .context("写 Herdr terminal resize 失败")
    }
}

impl Drop for ObserveStream {
    fn drop(&mut self) {
        // 先置位：reader 不再上报 EOF/Error，避免 replace 残留事件误删新流。
        self.dropped
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(mut stream) = self.command_stream.take() {
            let _ = write_client_message(&mut stream, self.wire_protocol, &ClientMessage::Detach);
        }
        // 主线程持有同一 socket 的 clone；shutdown 会打断 reader 的阻塞读，
        // 这样 resize 时替换 observer 不会留下重复流。仍不 join，避免 Drop
        // 因平台 socket 行为阻塞 GTK 线程。
        if let Some(channel) = self.shutdown_channel.take() {
            let _ = shutdown(&channel);
        }
        self.handle.take();
    }
}

/// 空 channel 工厂（测试用）。
pub fn channel() -> (Sender<PaneStreamEvent>, Receiver<PaneStreamEvent>) {
    mpsc::channel()
}

#[cfg(test)]
mod tests {
    use super::{attach_scroll_message, mouse_capture_decset};
    use crate::runtime::herdr::wire::{AttachScrollDirection, AttachScrollSource, ClientMessage};

    #[test]
    fn attach_scroll_preserves_mouse_position_and_modifiers() {
        assert_eq!(
            attach_scroll_message(4, Some(37), Some(12), 0b101),
            ClientMessage::AttachScroll {
                source: AttachScrollSource::Wheel,
                direction: AttachScrollDirection::Up,
                lines: 4,
                column: Some(37),
                row: Some(12),
                modifiers: 0b101,
            }
        );
    }

    #[test]
    fn mouse_capture_enable_uses_sgr_cell_mode() {
        assert_eq!(mouse_capture_decset(true, false), b"\x1b[?1003h\x1b[?1006h");
    }

    #[test]
    fn mouse_capture_enable_pixels_uses_sgr_pixels() {
        assert_eq!(mouse_capture_decset(true, true), b"\x1b[?1003h\x1b[?1016h");
    }

    #[test]
    fn mouse_capture_disable_resets_all_mouse_modes() {
        let bytes = mouse_capture_decset(false, false);
        assert!(bytes.windows(8).any(|w| w == b"\x1b[?1003l"));
        assert!(bytes.windows(8).any(|w| w == b"\x1b[?1006l"));
    }
}
