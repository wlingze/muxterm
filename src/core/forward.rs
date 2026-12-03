//! 手动端口转发：在指定地址上开 listener，把 TCP 流量转到 `127.0.0.1:<port>`。
//!
//! 端口面板自动发现的端口只能看；用户还经常遇到两种情况：
//!
//! 1. 服务只监听 `127.0.0.1`，想让同一局域网的手机/别的机器访问 —— 需要把
//!    它暴露到 `0.0.0.0`；
//! 2. 服务没有可归属的父进程（被 daemonize、父进程已退出），面板里看不到 ——
//!    用户自己填端口号，照样要能点开。
//!
//! 两种都用同一套：开一个本地 listener（`127.0.0.1` 或 `0.0.0.0`），把连接
//! 代理到本机目标端口。listener **永远**绑临时端口，面板显示真实监听端口 ——
//! 用户点开的是转发出来的那一个。

use std::io;
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering as AtomicOrdering};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Once;
use std::time::Duration;

#[cfg(unix)]
#[path = "forward/reaper.rs"]
pub(crate) mod reaper;
#[cfg(unix)]
#[path = "forward/ssh.rs"]
pub(crate) mod ssh;

/// 新拉起的转发子进程 pid。固定槽位是为了让信号 handler 不做内存分配和加锁。
#[cfg(unix)]
const FORWARD_SLOTS: usize = 256;
#[cfg(unix)]
static FORWARD_PIDS: [AtomicI32; FORWARD_SLOTS] = [const { AtomicI32::new(0) }; FORWARD_SLOTS];
#[cfg(unix)]
static FORWARD_SIGNAL_HOOK: Once = Once::new();
#[cfg(unix)]
static FORWARD_SWEEP: Once = Once::new();

#[cfg(unix)]
pub(crate) fn register_forward_process(pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    let pid = pid as i32;
    for slot in &FORWARD_PIDS {
        if slot
            .compare_exchange(0, pid, AtomicOrdering::AcqRel, AtomicOrdering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
    tracing::warn!(target: "muxterm::forward", pid, "转发进程槽位已满，SIGTERM 时可能漏杀");
}

#[cfg(unix)]
pub(crate) fn unregister_forward_process(pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    let pid = pid as i32;
    for slot in &FORWARD_PIDS {
        let _ = slot.compare_exchange(pid, 0, AtomicOrdering::AcqRel, AtomicOrdering::Relaxed);
    }
}

/// panic / SIGTERM 路径使用：不等待，直接对进程组发 SIGKILL。
#[cfg(unix)]
pub(crate) fn terminate_all_forwards() {
    for slot in &FORWARD_PIDS {
        let pid = slot.swap(0, AtomicOrdering::AcqRel);
        if pid > 0 {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(unix)]
extern "C" fn forward_signal_handler(signal: libc::c_int) {
    terminate_all_forwards();
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// 应用启动时调用一次：清理上次崩溃留下的孤儿，并安装信号清理。
///
/// `MUXTERM_DISABLE_FORWARD_SWEEP=1` 只用于测试隔离，生产不设置。
#[cfg(unix)]
pub(crate) fn prepare_process() {
    FORWARD_SIGNAL_HOOK.call_once(|| unsafe {
        libc::signal(
            libc::SIGTERM,
            forward_signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            forward_signal_handler as *const () as libc::sighandler_t,
        );
    });
    FORWARD_SWEEP.call_once(|| {
        if std::env::var_os("MUXTERM_DISABLE_FORWARD_SWEEP").is_some() {
            return;
        }
        let root = std::env::var_os("MUXTERM_FORWARD_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
        let report = reaper::sweep_orphans(&root);
        if report.changed() || !report.errors.is_empty() {
            tracing::info!(
                target: "muxterm::forward",
                removed_dirs = report.removed_dirs,
                killed_processes = report.killed_processes,
                kept_live_dirs = report.kept_live_dirs,
                skipped = report.skipped,
                errors = ?report.errors,
                "SSH 转发孤儿清理完成"
            );
        }
    });
}

#[cfg(not(unix))]
pub(crate) fn terminate_all_forwards() {}

#[cfg(not(unix))]
pub(crate) fn prepare_process() {}

#[cfg(unix)]
pub(crate) use ssh::SshUnixSocketForward;

/// listener 的绑定范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindScope {
    /// 只有本机能访问。
    Loopback,
    /// 局域网可见（`0.0.0.0`）。等于把服务暴露到网络，默认不用。
    Lan,
}

impl BindScope {
    pub fn from_lan(lan: bool) -> Self {
        if lan {
            Self::Lan
        } else {
            Self::Loopback
        }
    }

    /// 绑定地址。IPv4 足够：`0.0.0.0` 在 macOS/Linux 上同时覆盖 IPv6 的
    /// 双栈 listener 语义由内核决定，这里不额外开 `::`。
    pub fn addr(self) -> IpAddr {
        match self {
            Self::Loopback => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Self::Lan => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        }
    }

    /// 展示用的绑定地址（`muxterm_workspace_ports_json` 的 `bind` 字段）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "127.0.0.1",
            Self::Lan => "0.0.0.0",
        }
    }

    fn listen(self, port: u16) -> io::Result<TcpListener> {
        TcpListener::bind((self.addr(), port))
    }
}

/// 一条手动转发：listener + 后台 accept 线程。
pub struct ManualForward {
    target_port: u16,
    local_port: u16,
    scope: BindScope,
    stop: Arc<AtomicBool>,
}

impl ManualForward {
    /// 在 `scope` 上监听一个临时端口，转发到 `127.0.0.1:target_port`。
    ///
    /// 用户要的是「能访问到这个服务」，端口号换成别的照样点得开，面板里会
    /// 把真实端口显示出来。
    ///
    /// **永远不用目标端口号**，两种情况下都必须换：
    ///
    /// 1. 目标端口已经被服务自己占着（最常见）：`0.0.0.0:port` 在 Linux 上
    ///    直接 `EADDRINUSE`；macOS 因为 `SO_REUSEADDR` 能和 `127.0.0.1:port`
    ///    同时绑上，但那样本机连接落到旧服务、局域网连接落到我们的 listener，
    ///    语义不是用户要的。
    /// 2. 目标端口还空着（服务没起来或用户填错）：绑上去等于让 listener 占用
    ///    目标端口，`pipe` 就会连回自己 —— 一个连接进来会无限自连，几毫秒内
    ///    耗尽线程和 fd，还会把端口从真正的服务手里抢走。
    ///
    /// 临时端口两种情况都正确：服务没起来时连接被拒绝（快速失败），服务起来
    /// 后转发自动可用。
    pub fn start(target_port: u16, scope: BindScope) -> io::Result<Self> {
        let listener = scope.listen(0)?;
        listener.set_nonblocking(true)?;
        let local_port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::Builder::new()
            .name(format!("muxterm-forward-{local_port}"))
            .spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = std::thread::Builder::new()
                                .name("muxterm-forward-conn".into())
                                .spawn(move || pipe(stream, target_port));
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        // listener 坏了（fd 被关、系统资源不足）：线程退出，
                        // 面板下一次快照会看到 forwarding 不再报 true。
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            target_port,
            local_port,
            scope,
            stop,
        })
    }

    pub fn target_port(&self) -> u16 {
        self.target_port
    }

    /// 真实监听端口（临时端口，转发到 `target_port`）。
    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub fn scope(&self) -> BindScope {
        self.scope
    }

    /// 浏览器地址：走本地 listener，所以永远是 loopback。
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_port)
    }
}

impl Drop for ManualForward {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 把一条进来的连接接到目标端口，双向 cp。
fn pipe(mut inbound: TcpStream, target_port: u16) {
    let Ok(mut outbound) = TcpStream::connect((Ipv4Addr::LOCALHOST, target_port)) else {
        let _ = inbound.shutdown(Shutdown::Both);
        return;
    };
    let Ok(mut inbound_reader) = inbound.try_clone() else {
        return;
    };
    let Ok(mut outbound_writer) = outbound.try_clone() else {
        return;
    };
    // 两个方向各一条线程：`io::copy` 是阻塞的，先回程跑到底再说。
    let upstream = std::thread::spawn(move || {
        let _ = io::copy(&mut inbound_reader, &mut outbound_writer);
        let _ = outbound_writer.shutdown(Shutdown::Both);
    });
    let _ = io::copy(&mut outbound, &mut inbound);
    let _ = inbound.shutdown(Shutdown::Both);
    let _ = upstream.join();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// 起一个 echo 服务当「目标端口」，通过转发连接它并跑一轮往返。
    fn echo_server() -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("echo bind");
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 4];
                if stream.read_exact(&mut buffer).is_ok() {
                    let _ = stream.write_all(&buffer);
                }
            }
        });
        (port, handle)
    }

    #[test]
    fn forwards_traffic_to_the_target_port() {
        let (target_port, server) = echo_server();
        let forward = ManualForward::start(target_port, BindScope::Loopback).expect("forward");
        assert_eq!(forward.target_port(), target_port);
        assert_eq!(forward.scope(), BindScope::Loopback);
        assert_eq!(
            forward.url(),
            format!("http://127.0.0.1:{}", forward.local_port())
        );

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, forward.local_port()))
            .expect("connect to forward");
        client.write_all(b"ping").expect("write");
        let mut buffer = [0u8; 4];
        client.read_exact(&mut buffer).expect("read echo");
        assert_eq!(&buffer, b"ping");
        drop(client);
        let _ = server.join();
    }

    /// 目标端口被服务自己占着时（监听 `127.0.0.1:port`），`0.0.0.0:port`
    /// 是绑不上的；转发必须退到临时端口而不是报错。
    #[test]
    fn falls_back_to_an_ephemeral_port_when_the_target_is_taken() {
        let (target_port, server) = echo_server();
        let forward = ManualForward::start(target_port, BindScope::Lan).expect("forward");
        assert_ne!(
            forward.local_port(),
            target_port,
            "目标端口被占用时必须换一个端口"
        );
        assert_eq!(forward.scope(), BindScope::Lan);
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, forward.local_port()))
            .expect("connect to forward");
        client.write_all(b"pong").expect("write");
        let mut buffer = [0u8; 4];
        client.read_exact(&mut buffer).expect("read echo");
        assert_eq!(&buffer, b"pong");
        drop(client);
        let _ = server.join();
    }

    /// 目标端口还空着（服务没起来 / 用户填错）时绝不能绑目标端口：绑上去
    /// `pipe` 就连回自己，一个连接能在一瞬间自连出上千条线程。目标端口必须
    /// 留给服务，转发只占临时端口；服务起来后转发自动通路。
    #[test]
    fn a_forward_never_binds_the_free_target_port() {
        // 拿一个当前空闲的端口当「服务还没起来」的目标。
        let target_port = {
            let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("probe bind");
            probe.local_addr().expect("probe addr").port()
        };
        let forward = ManualForward::start(target_port, BindScope::Loopback).expect("forward");
        assert_ne!(
            forward.local_port(),
            target_port,
            "转发不能占用目标端口，否则会自连接成环"
        );
        // 目标端口仍然能由服务自己绑上（绑不上就说明被转发抢走了）。
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, target_port))
            .expect("目标端口必须留给真正的服务");
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 4];
                if stream.read_exact(&mut buffer).is_ok() {
                    let _ = stream.write_all(&buffer);
                }
            }
        });
        // 服务起来之后，转发照样能把流量送到它。
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, forward.local_port()))
            .expect("connect to forward");
        client.write_all(b"late").expect("write");
        let mut buffer = [0u8; 4];
        client.read_exact(&mut buffer).expect("read echo");
        assert_eq!(&buffer, b"late");
        drop(client);
        let _ = server.join();
    }

    /// 转发列表是会话级的：drop 之后端口必须释放，否则再添加同一个端口会
    /// 一路退到临时端口，用户看到的端口号莫名其妙。
    #[test]
    fn dropping_a_forward_releases_its_listener() {
        let (target_port, _server) = echo_server();
        let port = {
            let forward = ManualForward::start(target_port, BindScope::Loopback).expect("forward");
            forward.local_port()
        };
        // 端口释放可能晚一拍（accept 线程 50ms 轮询），重试几次。
        for _ in 0..20 {
            match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
                Ok(listener) => {
                    drop(listener);
                    return;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        panic!("drop 之后端口 {port} 仍然被占着");
    }
}
