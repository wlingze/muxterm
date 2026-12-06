//! SSH UnixSocket 转发的子进程与临时目录所有权。
//!
//! 每条转发是 `ssh -nNT -L <local.sock>:<remote.sock> <alias>`。子进程必须
//! 绑定到持有它的 `Arc`：最后一个 channel 释放时同步终止进程并删除目录。
//! 进程独立成 session/进程组，避免父进程被终端关闭时 ssh 收到 SIGHUP 后
//! 脱离，也便于按组清理 ssh 可能派生的子进程。

use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};

use super::{register_forward_process, unregister_forward_process};

/// 临时目录前缀。目录名同时编码所有者 pid 和随机 token。
pub(crate) const FORWARD_DIR_PREFIX: &str = "mt-fwd-";
/// 新转发的 argv[0] 标记；`ps` 用它识别 muxterm 拉起的 ssh。
pub(crate) const FORWARD_PROCESS_TAG: &str = "muxterm-sshd";
/// 等待 ssh 建立本地 socket 的上限。
const READY_TIMEOUT: Duration = Duration::from_secs(5);
/// Drop 时先 SIGTERM，超过这个时间再 SIGKILL。
const TERMINATE_GRACE: Duration = Duration::from_millis(300);

/// 一条转发独占的临时目录。
#[derive(Debug)]
pub(crate) struct SshForwardDirectory {
    path: PathBuf,
}

impl SshForwardDirectory {
    /// 在 `/tmp` 下创建 0700 私有目录。
    pub(crate) fn create() -> io::Result<Self> {
        Self::create_in(Path::new("/tmp"))
    }

    fn create_in(root: &Path) -> io::Result<Self> {
        let mut random = [0u8; 8];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let token = u64::from_ne_bytes(random);
        let path = root.join(format!(
            "{FORWARD_DIR_PREFIX}{}-{token:016x}",
            std::process::id()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn socket_path(&self) -> PathBuf {
        self.path.join("s")
    }

    fn stderr_path(&self) -> PathBuf {
        self.path.join("stderr")
    }

    fn owner_path(&self) -> PathBuf {
        self.path.join("owner")
    }

    fn write_owner(&self) -> io::Result<()> {
        std::fs::write(self.owner_path(), format!("{}\n", std::process::id()))
    }

    /// 删除已知文件后移除目录。目录是本进程以 0700 新建的，不跟随符号链接。
    fn cleanup(&mut self) {
        for name in ["s", "stderr", "owner"] {
            let path = self.path.join(name);
            if let Ok(metadata) = std::fs::symlink_metadata(&path) {
                if metadata.file_type().is_file() || metadata.file_type().is_socket() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let _ = std::fs::remove_dir(&self.path);
    }
}

impl Drop for SshForwardDirectory {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// 一条由本进程持有的 SSH UnixSocket 转发。
#[derive(Debug)]
pub(crate) struct SshUnixSocketForward {
    child: Child,
    pid: u32,
    local_path: PathBuf,
    directory: SshForwardDirectory,
}

impl SshUnixSocketForward {
    pub(crate) fn start(alias: &str, remote_path: &Path) -> Result<Self> {
        Self::start_command(alias, remote_path, crate::os::command("ssh"))
    }

    /// 测试入口：允许注入假的 ssh 命令。参数仍按真实 ssh 的参数拼装。
    pub(crate) fn start_command(
        alias: &str,
        remote_path: &Path,
        mut command: Command,
    ) -> Result<Self> {
        let remote = remote_path
            .to_str()
            .ok_or_else(|| anyhow!("SSH UnixSocket path 不是 UTF-8"))?
            .to_string();
        Self::spawn_with(alias, remote_path, move |local_path| {
            command.arg0(super::ssh::FORWARD_PROCESS_TAG);
            command.args([
                "-nNT",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ConnectTimeout=2",
                // Unix socket 转发是长连接；不要复用用户的 control master，
                // 避免 master 切换 / 失效时第一次 ping 直接失败。
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
            ]);
            if let Some(config) = std::env::var_os("MUXTERM_SSH_CONFIG_PATH") {
                command.arg("-F").arg(config);
            }
            command
                .arg("-L")
                .arg(format!("{}:{}", local_path.display(), remote))
                .arg(alias);
            command
        })
    }

    /// 测试入口：用 sh 模拟 ssh，创建完 socket 后保持运行。
    #[cfg(test)]
    pub(crate) fn start_test_forward(remote_path: &Path) -> Result<Self> {
        Self::spawn_with("test-alias", remote_path, |local_path| {
            let mut command = crate::os::command("sh");
            command.arg0(FORWARD_PROCESS_TAG);
            command.args(["-c", "printf ready > \"$1\"; exec sleep 60", "muxterm-sshd"]);
            command.arg(local_path);
            command
        })
    }

    /// 创建目录、拉起子进程、等待本地 socket 出现。
    ///
    /// `build` 拿到本地 socket 路径后构造命令；参数、stdout/stderr、进程组
    /// 和错误诊断统一在这里处理。
    fn spawn_with(
        alias: &str,
        remote_path: &Path,
        build: impl FnOnce(&Path) -> Command,
    ) -> Result<Self> {
        let directory = SshForwardDirectory::create().context("创建 SSH 转发临时目录失败")?;
        directory
            .write_owner()
            .context("写 SSH 转发所有者标记失败")?;
        let local_path = directory.socket_path();
        // 文件位于 0700 私有目录；避免管道写满让 ssh 卡住，失败时仅读取有限诊断。
        let stderr_path = directory.stderr_path();
        let stderr = std::fs::File::create(&stderr_path).context("创建 SSH 转发 stderr 失败")?;

        let mut command = build(&local_path);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr));
        // 独立 session：ssh 不会因为 muxterm 的终端关闭而收到 SIGHUP；
        // 同时 pid == pgid，Drop 可以按进程组终止。
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = command.spawn().map_err(|error| {
            anyhow!("spawn SSH UnixSocket forwarding 失败（alias={alias}）: {error}")
        })?;
        let pid = child.id();
        register_forward_process(pid);

        let deadline = Instant::now() + READY_TIMEOUT;
        let mut exit_status = None;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_status = Some(status);
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    terminate_child_group(&mut child, pid, Duration::ZERO);
                    unregister_forward_process(pid);
                    return Err(anyhow!(
                        "等待 SSH UnixSocket forwarding 失败（alias={alias}）: {error}"
                    ));
                }
            }
            if local_path.exists() {
                return Ok(Self {
                    child,
                    pid,
                    local_path,
                    directory,
                });
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        terminate_child_group(
            &mut child,
            pid,
            if exit_status.is_some() {
                Duration::ZERO
            } else {
                TERMINATE_GRACE
            },
        );
        unregister_forward_process(pid);
        let mut diagnostic = Vec::new();
        if let Ok(file) = std::fs::File::open(&stderr_path) {
            let _ = file.take(4096).read_to_end(&mut diagnostic);
        }
        let reason =
            exit_status.map_or_else(|| "等待超时".to_string(), |status| status.to_string());
        Err(anyhow!(
            "SSH UnixSocket forwarding 未就绪（alias={alias}, remote={}, {reason}）: {}",
            remote_path.display(),
            String::from_utf8_lossy(&diagnostic).trim()
        ))
    }

    pub(crate) fn local_path(&self) -> &Path {
        &self.local_path
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for SshUnixSocketForward {
    fn drop(&mut self) {
        terminate_child_group(&mut self.child, self.pid, TERMINATE_GRACE);
        unregister_forward_process(self.pid);
        // 字段随后 drop：先停止 ssh，再移除该转发独占的临时目录。
    }
}

/// 按进程组终止转发子进程：SIGTERM → 宽限 → SIGKILL。
pub(crate) fn terminate_child_group(child: &mut Child, pid: u32, grace: Duration) {
    if pid == 0 {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pgid = -(pid as libc::pid_t);
    unsafe {
        libc::kill(pgid, libc::SIGTERM);
    }
    if grace.is_zero() {
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    } else {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    }
    let _ = child.wait();
}

/// 读取目录权限，供启动清理校验 0700。
pub(crate) fn directory_mode(path: &Path) -> io::Result<u32> {
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    #[test]
    fn forward_directories_are_private_unique_and_removed() {
        // macOS 的 TMPDIR 太长，Unix socket 会超过 SUN_LEN；生产也固定用 /tmp。
        let root = std::path::Path::new("/tmp").join(format!(
            "muxterm-forward-dir-test-{}-{:016x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let first = SshForwardDirectory::create_in(&root).unwrap();
        let second = SshForwardDirectory::create_in(&root).unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(
            std::fs::metadata(first.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let socket = first.socket_path();
        let _listener = UnixListener::bind(&socket).expect("SSH socket path must be bindable");
        let first_path = first.path().to_path_buf();
        drop(first);
        assert!(!first_path.exists());
        assert!(
            second.path().exists(),
            "cleanup must not remove another forward"
        );
        drop(second);
        let _ = std::fs::remove_dir(root);
    }
}
