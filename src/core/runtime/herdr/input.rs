//! 交互输入按提交时的 pane 排队。等待 Herdr API 应答时不占用事件泵线程。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use anyhow::Result;

use super::registry::INPUT_MAX_WRITES;
use super::runtime::{chunk_text, TEXT_CHUNK_BYTES};
use super::session::HerdrSession;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ApiInput {
    Keys(Vec<String>),
    Text(String),
}

impl ApiInput {
    pub(super) fn send(&self, session: &HerdrSession, pane: &str) -> Result<()> {
        match self {
            Self::Keys(keys) => session.pane_send_keys(pane, keys),
            Self::Text(text) => {
                for chunk in chunk_text(text, TEXT_CHUNK_BYTES) {
                    session.pane_send_text(pane, chunk)?;
                }
                Ok(())
            }
        }
    }
}

struct Request {
    pane: String,
    input: ApiInput,
    hover: bool,
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Request>,
    writing: bool,
    closed: bool,
}

pub(super) struct InputWriter(Arc<(Mutex<Queue>, Condvar)>);

impl InputWriter {
    pub(super) fn new(session: Arc<HerdrSession>) -> Result<Self> {
        Self::start(move |pane, input| input.send(&session, pane))
    }

    pub(super) fn start(
        send: impl Fn(&str, &ApiInput) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let worker = Arc::clone(&shared);
        std::thread::Builder::new().name("muxterm-input".into()).spawn(move || {
            let (lock, wake) = &*worker;
            let mut q = lock.lock().unwrap();
            loop {
                q = wake.wait_while(q, |q| q.pending.is_empty() && !q.closed).unwrap();
                if q.closed { return; }
                let request = q.pending.pop_front().expect("pending input");
                q.writing = true;
                drop(q);
                // 锁内只操作队列；请求、应答以及日志均不持锁。
                let failed = send(&request.pane, &request.input).is_err();
                q = lock.lock().unwrap();
                q.writing = false;
                if failed {
                    // 未确认的文本不得重试，也不能单独补发排在它后面的 Enter。
                    let before = q.pending.len();
                    q.pending.retain(|r| r.pane != request.pane);
                    let discarded = before - q.pending.len();
                    drop(q);
                    tracing::warn!(target: "muxterm::input", pane = %request.pane, discarded,
                        "Herdr input delivery not confirmed; pending input for this pane discarded");
                    q = lock.lock().unwrap();
                }
            }
        })?;
        Ok(Self(shared))
    }

    /// false 表示未接收。调用方保留原命令，不丢字节。
    pub(super) fn try_push(&self, pane: &str, input: ApiInput, hover: bool) -> bool {
        let (lock, wake) = &*self.0;
        let mut q = lock.lock().unwrap();
        if let Some(last) = q.pending.back_mut().filter(|r| r.pane == pane) {
            if hover && last.hover {
                last.input = input;
                return true;
            }
            if !hover && !last.hover {
                if let (ApiInput::Text(prev), ApiInput::Text(next)) = (&mut last.input, &input) {
                    if prev.len().saturating_add(next.len()) <= TEXT_CHUNK_BYTES {
                        prev.push_str(next);
                        return true;
                    }
                }
            }
        }
        if q.pending.len() >= INPUT_MAX_WRITES {
            return false;
        }
        q.pending.push_back(Request {
            pane: pane.to_owned(),
            input,
            hover,
        });
        wake.notify_one();
        true
    }

    pub(super) fn idle(&self) -> bool {
        let (lock, _) = &*self.0;
        let q = lock.lock().unwrap();
        !q.writing && q.pending.is_empty()
    }
}

impl Drop for InputWriter {
    fn drop(&mut self) {
        let (lock, wake) = &*self.0;
        let mut q = lock.lock().unwrap();
        q.closed = true;
        q.pending.clear();
        wake.notify_one(); // detach 不等在途 RPC，也不向下次连接补发未发的旧输入。
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn stalled_input_preserves_pane_order_and_only_replaces_adjacent_hover() {
        let (tx, rx) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let writer = InputWriter::start(move |pane, input| {
            tx.send((pane.to_owned(), format!("{input:?}"))).unwrap();
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(())
        })
        .unwrap();
        let text = |s: &str| ApiInput::Text(s.to_owned());
        assert!(writer.try_push("pane1", text("a"), false));
        let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first.0, "pane1");
        assert!(!writer.idle());
        assert!(writer.try_push("pane1", text("b"), false));
        assert!(writer.try_push("pane1", text("c"), false));
        assert!(writer.try_push("pane1", ApiInput::Keys(vec!["enter".into()]), false));
        assert!(writer.try_push("pane2", text("old-pos"), true));
        assert!(writer.try_push("pane2", text("new-pos"), true));
        for (pane, input) in [
            ("pane1", text("bc")),
            ("pane1", ApiInput::Keys(vec!["enter".into()])),
            ("pane2", text("new-pos")),
        ] {
            release.send(()).unwrap();
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                (pane.to_owned(), format!("{input:?}"))
            );
        }
        release.send(()).unwrap();
    }
}
