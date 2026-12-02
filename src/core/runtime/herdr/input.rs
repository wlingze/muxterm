//! 交互输入按提交时的 pane 排队。等待 Herdr API 应答时不占用事件泵线程。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::registry::INPUT_MAX_WRITES;
use super::runtime::{chunk_text, TEXT_CHUNK_BYTES};
use super::session::HerdrSession;

/// 一次 `pane.send_keys` 最多带多少个键。
///
/// 每次调用是一次同步 JSON-RPC 往返。按住退格时每个键原来各发一次，
/// 队列越排越长：松开后还要继续删好几秒（用户报障）。合批后一次调用
/// 就能把已经排队的重复键发完。
const KEYS_PER_CALL: usize = 64;

/// 排队超过这个时长还没发出去的重复退格直接丢掉。
///
/// 用户早就松手了，这些键已经不代表当前输入；再逐条补发只会显得
/// 「松开了还一直删除」。其它键（回车、Ctrl 组合、文本）一律不丢。
const STALE_REPEAT: Duration = Duration::from_millis(750);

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
    created: Instant,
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
        Self::start_with(move |pane, input| input.send(&session, pane), STALE_REPEAT)
    }

    pub(super) fn start(
        send: impl Fn(&str, &ApiInput) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        Self::start_with(send, STALE_REPEAT)
    }

    fn start_with(
        send: impl Fn(&str, &ApiInput) -> Result<()> + Send + 'static,
        stale_repeat: Duration,
    ) -> Result<Self> {
        let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("muxterm-input".into())
            .spawn(move || {
                let (lock, wake) = &*worker;
                let mut q = lock.lock().unwrap();
                loop {
                    q = wake.wait_while(q, |q| q.pending.is_empty() && !q.closed).unwrap();
                    if q.closed {
                        return;
                    }
                    let Some(request) = take_next(&mut q) else {
                        continue;
                    };
                    if request.created.elapsed() > stale_repeat && drops_as_stale_repeat(&request) {
                        let keys = match &request.input {
                            ApiInput::Keys(keys) => keys.len(),
                            ApiInput::Text(_) => 0,
                        };
                        drop(q);
                        tracing::debug!(target: "muxterm::input", pane = %request.pane, keys,
                            waited_ms = request.created.elapsed().as_millis() as u64,
                            "stale repeated keys dropped");
                        q = lock.lock().unwrap();
                        continue;
                    }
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
            if !hover && !last.hover && append_input(&mut last.input, &input) {
                return true;
            }
        }
        if q.pending.len() >= INPUT_MAX_WRITES {
            return false;
        }
        q.pending.push_back(Request {
            pane: pane.to_owned(),
            input,
            hover,
            created: Instant::now(),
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

/// 同一 pane 的相邻请求能否合成一次发送。
///
/// 文本合批受 `TEXT_CHUNK_BYTES` 限制，按键合批受 `KEYS_PER_CALL` 限制；
/// 文本与按键之间、不同 pane 之间、悬停与按下之间一律不合。
fn append_input(prev: &mut ApiInput, next: &ApiInput) -> bool {
    match (prev, next) {
        (ApiInput::Text(prev), ApiInput::Text(next)) => {
            if prev.len().saturating_add(next.len()) > TEXT_CHUNK_BYTES {
                return false;
            }
            prev.push_str(next);
            true
        }
        (ApiInput::Keys(prev), ApiInput::Keys(next)) => {
            if prev.len().saturating_add(next.len()) > KEYS_PER_CALL {
                return false;
            }
            prev.extend(next.iter().cloned());
            true
        }
        _ => false,
    }
}

/// 取队首，并把同 pane 相邻的按键合进同一次 `pane.send_keys`。
///
/// 合批只影响一次 RPC 里装多少个键，不改变顺序；按住退格产生的重复键
/// 因此不再每个占一次往返（那就是「松手还一直在删」的来源）。
fn take_next(q: &mut Queue) -> Option<Request> {
    let mut request = q.pending.pop_front()?;
    if request.hover {
        return Some(request);
    }
    while matches!(request.input, ApiInput::Keys(_)) {
        let Some(next) = q.pending.front() else {
            break;
        };
        if next.pane != request.pane || next.hover {
            break;
        }
        let ApiInput::Keys(more) = &next.input else {
            break;
        };
        let more = ApiInput::Keys(more.clone());
        if !append_input(&mut request.input, &more) {
            break;
        }
        q.pending.pop_front();
    }
    Some(request)
}

/// 排太久的纯退格 / 删除键可以丢：用户已经松手，再补发就是「一直删」。
/// 回车、Ctrl 组合和文本都不在此列。
fn drops_as_stale_repeat(request: &Request) -> bool {
    match &request.input {
        ApiInput::Keys(keys) => {
            !keys.is_empty() && keys.iter().all(|key| key == "backspace" || key == "delete")
        }
        ApiInput::Text(_) => false,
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

    // 用户报障：按住退格，松开后还在删。每个键一次 RPC，队列排到好几秒。
    #[test]
    fn held_backspace_batches_into_one_call() {
        let (tx, rx) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let writer = InputWriter::start(move |pane, input| {
            tx.send((pane.to_owned(), format!("{input:?}"))).unwrap();
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(())
        })
        .unwrap();
        let backspace = || ApiInput::Keys(vec!["backspace".into()]);
        assert!(writer.try_push("pane", backspace(), false));
        let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first.1, format!("{:?}", backspace()));
        for _ in 0..5 {
            assert!(writer.try_push("pane", backspace(), false));
        }
        release.send(()).unwrap();
        let merged = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            merged.1,
            format!("{:?}", ApiInput::Keys(vec!["backspace".into(); 5])),
            "同 pane 相邻的重复键必须合进一次 send_keys"
        );
        release.send(()).unwrap();
    }

    // 排太久的重复退格不能再补发：用户已经松手。
    #[test]
    fn stale_repeated_backspace_is_dropped_instead_of_deleting_forever() {
        let (tx, rx) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let writer = InputWriter::start_with(
            move |pane, input| {
                tx.send((pane.to_owned(), format!("{input:?}"))).unwrap();
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok(())
            },
            Duration::from_millis(60),
        )
        .unwrap();
        let backspace = || ApiInput::Keys(vec!["backspace".into()]);
        assert!(writer.try_push("pane", backspace(), false));
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for _ in 0..4 {
            assert!(writer.try_push("pane", backspace(), false));
        }
        std::thread::sleep(Duration::from_millis(120));
        release.send(()).unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "过期的重复退格不能继续发出去"
        );
        release.send(()).unwrap();
    }

    #[test]
    fn only_repeated_deletion_keys_are_stale_droppable() {
        let request = |input| Request {
            pane: "pane".into(),
            input,
            hover: false,
            created: Instant::now(),
        };
        assert!(drops_as_stale_repeat(&request(ApiInput::Keys(vec![
            "backspace".into(),
            "delete".into()
        ]))));
        assert!(!drops_as_stale_repeat(&request(ApiInput::Keys(vec![
            "backspace".into(),
            "enter".into()
        ]))));
        assert!(!drops_as_stale_repeat(&request(ApiInput::Text(
            "rm -rf".into()
        ))));
    }
}
