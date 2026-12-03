//! 启动时的 SSH 转发孤儿清理。
//!
//! 正常路径由 `SshUnixSocketForward::Drop` 回收；进程被 SIGKILL 或崩溃时
//! Drop 不会运行，于是留下 `/tmp/mt-fwd-<pid>-<token>/` 和 `ssh -nNT ... -L`
//! 子进程。这里在应用启动时做一次有边界的清理：
//!
//! - 只处理当前 uid 拥有、权限为 0700、名字符合 `mt-fwd-<pid>-<16hex>` 的目录；
//! - 所有者的 pid 仍然活着且可执行文件是 `muxterm` 时跳过整个目录；
//! - 只终止当前 uid 的、命令行确实带 `/tmp/mt-fwd-*/s` 的 ssh / muxterm-sshd；
//! - 先 SIGTERM，确认不退再 SIGKILL；进程未死时不删目录。

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::forward::ssh::{directory_mode, FORWARD_DIR_PREFIX, FORWARD_PROCESS_TAG};

const KILL_GRACE: Duration = Duration::from_millis(300);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SweepReport {
    pub removed_dirs: usize,
    pub killed_processes: usize,
    pub kept_live_dirs: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

impl SweepReport {
    pub(crate) fn changed(&self) -> bool {
        self.removed_dirs > 0 || self.killed_processes > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForwardProcess {
    pid: u32,
    ppid: u32,
    state: char,
    local_dir: Option<PathBuf>,
}

/// 生产入口：扫描 `/tmp`，使用真实 `ps` 与进程存活判断。
pub(crate) fn sweep_orphans(root: &Path) -> SweepReport {
    let uid = unsafe { libc::getuid() };
    let ps_output = match std::process::Command::new("ps")
        .args(["-ww", "-axo", "uid=,pid=,ppid=,stat=,comm=,args="])
        .output()
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        Ok(output) => {
            return SweepReport {
                errors: vec![format!(
                    "ps 退出状态 {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                )],
                ..SweepReport::default()
            };
        }
        Err(error) => {
            return SweepReport {
                errors: vec![format!("无法执行 ps: {error}")],
                ..SweepReport::default()
            };
        }
    };
    sweep_in(
        root,
        std::process::id(),
        uid,
        &ps_output,
        process_is_live_muxterm,
    )
}

/// 可测试的清理核心：`ps_output` 与所有者存活判断都可注入。
pub(crate) fn sweep_in(
    root: &Path,
    current_pid: u32,
    uid: u32,
    ps_output: &str,
    owner_is_live: impl Fn(u32) -> bool,
) -> SweepReport {
    let mut report = SweepReport::default();
    let mut dirs: Vec<(PathBuf, u32)> = Vec::new();

    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            report
                .errors
                .push(format!("读取 {} 失败: {error}", root.display()));
            return report;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(owner_pid) = forward_dir_owner(&path) else {
            continue;
        };
        if owner_pid == current_pid {
            report.skipped += 1;
            continue;
        }
        match safe_forward_dir(&path, uid, owner_pid) {
            Ok(true) => dirs.push((path, owner_pid)),
            Ok(false) => report.skipped += 1,
            Err(error) => report
                .errors
                .push(format!("检查 {} 失败: {error}", path.display())),
        }
    }

    let live_dirs: HashSet<PathBuf> = dirs
        .iter()
        .filter(|(_, owner_pid)| owner_is_live(*owner_pid))
        .map(|(path, _)| path.clone())
        .collect();
    report.kept_live_dirs = live_dirs.len();

    let processes = parse_forward_processes(ps_output, uid);
    for process in processes {
        if process.pid == current_pid || process.pid <= 1 {
            continue;
        }
        // 已经是僵尸：kill 不会让它消失，等父进程回收即可；目录仍要清理。
        if matches!(process.state, 'Z' | 'X') {
            continue;
        }
        let belongs_to_live_dir = process
            .local_dir
            .as_ref()
            .is_some_and(|dir| live_dirs.contains(dir));
        // 活跃 Muxterm 的直接子进程保留。ppid 已经变化（被 reparent 到 1 或
        // launchd）说明父进程死过，即使目录名里的 pid 被复用也要清理。
        if belongs_to_live_dir && process.ppid != 1 {
            continue;
        }
        if kill_process(process.pid) {
            report.killed_processes += 1;
        } else {
            report
                .errors
                .push(format!("终止转发 ssh pid={} 失败", process.pid));
        }
    }

    for (path, owner_pid) in dirs {
        if live_dirs.contains(&path) && owner_is_live(owner_pid) {
            continue;
        }
        match remove_forward_dir(&path, uid) {
            Ok(()) => report.removed_dirs += 1,
            Err(error) => report
                .errors
                .push(format!("删除 {} 失败: {error}", path.display())),
        }
    }

    report
}

/// `mt-fwd-<pid>-<16 hex>` 的严格解析。返回目录名里的所有者 pid。
fn forward_dir_owner(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix(FORWARD_DIR_PREFIX)?;
    let (pid, token) = rest.split_once('-')?;
    if token.len() != 16 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    pid.parse().ok()
}

fn safe_forward_dir(path: &Path, uid: u32, owner_pid: u32) -> io::Result<bool> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != uid {
        return Ok(false);
    }
    // 只认我们创建的 0700 目录；别的权限说明不是本机制产生的。
    if directory_mode(path)? & 0o077 != 0 {
        return Ok(false);
    }
    // 新目录有 owner 文件；旧版本没有。有就必须与目录名一致。
    let owner_path = path.join("owner");
    if let Ok(content) = std::fs::read_to_string(&owner_path) {
        match content.trim().parse::<u32>() {
            Ok(pid) if pid == owner_pid => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn remove_forward_dir(path: &Path, uid: u32) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != uid || directory_mode(path)? & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "目录身份或权限在清理期间发生变化",
        ));
    }
    for name in ["s", "stderr", "owner"] {
        let entry = path.join(name);
        if let Ok(metadata) = std::fs::symlink_metadata(&entry) {
            if metadata.file_type().is_file() || metadata.file_type().is_socket() {
                std::fs::remove_file(entry)?;
            }
        }
    }
    std::fs::remove_dir(path)
}

/// 解析 `ps -axo uid=,pid=,ppid=,stat=,comm=,args=` 的固定字段。
fn parse_forward_processes(output: &str, uid: u32) -> Vec<ForwardProcess> {
    let mut processes = Vec::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let Some(row_uid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        if row_uid != uid {
            continue;
        }
        let Some(pid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(_stat) = fields.next() else {
            continue;
        };
        let Some(comm) = fields.next() else {
            continue;
        };
        let state = _stat.chars().next().unwrap_or('?');
        let args: Vec<&str> = fields.collect();
        if args.is_empty() {
            continue;
        }
        let argv0 = args[0].rsplit('/').next().unwrap_or(args[0]);
        let comm_name = comm.rsplit('/').next().unwrap_or(comm);
        let tagged = argv0 == FORWARD_PROCESS_TAG;
        let legacy_ssh = comm_name == "ssh" || argv0 == "ssh";
        if !tagged && !legacy_ssh {
            continue;
        }
        // 必须有指向 mt-fwd 目录的 -L；仅凭 argv[0] 标记不杀无关进程。
        let Some(local_dir) = forward_local_dir(&args) else {
            continue;
        };
        processes.push(ForwardProcess {
            pid,
            ppid,
            state,
            local_dir: Some(local_dir),
        });
    }
    processes
}

/// 从 `-L <local>:<remote>` 提取 `/tmp/mt-fwd-*` 目录。
fn forward_local_dir(args: &[&str]) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = if *arg == "-L" {
            iter.next()?
        } else if let Some(value) = arg.strip_prefix("-L") {
            value
        } else {
            continue;
        };
        let local = value.split(':').next()?;
        let path = Path::new(local);
        if path
            .parent()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with(FORWARD_DIR_PREFIX))
        {
            return path.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn kill_process(pid: u32) -> bool {
    if pid_is_gone(pid) {
        return true;
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + KILL_GRACE;
    while Instant::now() < deadline {
        if pid_is_gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        if pid_is_gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    pid_is_gone(pid)
}

/// `kill(pid, 0)` 对僵尸也返回成功；清理逻辑必须把已退出但未回收的进程
/// 视为已消失，否则父进程不 wait 时会把目录永久留下。
fn pid_is_gone(pid: u32) -> bool {
    if !pid_alive(pid) {
        return true;
    }
    is_zombie(pid)
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // 格式：pid (comm) state ...；comm 可能包含空格和右括号。
    stat.rsplit_once(")")
        .and_then(|(_, rest)| rest.trim_start().chars().next())
        .is_some_and(|state| matches!(state, 'Z' | 'X'))
}

#[cfg(target_os = "macos")]
fn is_zombie(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .is_some_and(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim_start()
                .starts_with('Z')
        })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn is_zombie(_pid: u32) -> bool {
    false
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if result == 0 {
        return true;
    }
    // EPERM 说明进程存在，只是不能向它发信号。
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub(crate) fn process_is_live_muxterm(pid: u32) -> bool {
    if pid_is_gone(pid) {
        return false;
    }
    executable_name(pid).is_some_and(|name| name.eq_ignore_ascii_case("muxterm"))
}

#[cfg(target_os = "macos")]
fn executable_name(pid: u32) -> Option<String> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length = unsafe {
        libc::proc_pidpath(
            pid as libc::pid_t,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if length <= 0 {
        return None;
    }
    let path = String::from_utf8_lossy(&buffer[..length as usize]).into_owned();
    Path::new(&path)
        .file_name()
        .and_then(OsStr::to_str)
        .map(str::to_string)
}

#[cfg(target_os = "linux")]
fn executable_name(pid: u32) -> Option<String> {
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    path.file_name().and_then(OsStr::to_str).map(str::to_string)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn executable_name(_pid: u32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forward::ssh::SshUnixSocketForward;
    use std::os::unix::process::CommandExt;

    fn temp_root(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "muxterm-reaper-test-{label}-{}-{:016x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        path
    }

    fn fake_dir(root: &Path, pid: u32, token: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = root.join(format!("{FORWARD_DIR_PREFIX}{pid}-{token}"));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(path.join("s"), b"").unwrap();
        std::fs::write(path.join("stderr"), b"").unwrap();
        path
    }

    fn ps_row(uid: u32, pid: u32, ppid: u32, comm: &str, args: &str) -> String {
        format!("{uid} {pid} {ppid} S {comm} {args}\n")
    }

    #[test]
    fn parses_tagged_and_legacy_forward_processes() {
        let uid = unsafe { libc::getuid() };
        let output = format!(
            "{} {} {} S sh muxterm-sshd -nNT -L /tmp/mt-fwd-1-0123456789abcdef/s:/remote host\n{} {} {} S ssh ssh -nNT -L /tmp/mt-fwd-2-fedcba9876543210/s:/remote host\n{} {} {} S ssh ssh -nNT -p 22 host\n{} {} {} S zsh zsh -c echo\n",
            uid, 10, 1, uid, 11, 1, uid, 12, 1, uid, 13, 1
        );
        let processes = parse_forward_processes(&output, uid);
        assert_eq!(processes.len(), 2);
        assert_eq!(
            processes[0].local_dir.as_deref(),
            Some(Path::new("/tmp/mt-fwd-1-0123456789abcdef"))
        );
        assert_eq!(
            processes[1].local_dir.as_deref(),
            Some(Path::new("/tmp/mt-fwd-2-fedcba9876543210"))
        );
    }

    #[test]
    fn strict_directory_name_rejects_lookalikes() {
        assert_eq!(
            forward_dir_owner(Path::new("/tmp/mt-fwd-42-0123456789abcdef")),
            Some(42)
        );
        assert_eq!(
            forward_dir_owner(Path::new("/tmp/mt-fwd-42-0123456789abcde")),
            None
        );
        assert_eq!(
            forward_dir_owner(Path::new("/tmp/mt-fwd-42-0123456789abcdeg")),
            None
        );
        assert_eq!(
            forward_dir_owner(Path::new("/tmp/other-42-0123456789abcdef")),
            None
        );
    }

    #[test]
    fn removes_stale_directories_and_skips_live_owner() {
        let root = temp_root("dirs");
        let stale = fake_dir(&root, 9_999_991, "0123456789abcdef");
        let live = fake_dir(&root, 9_999_992, "fedcba9876543210");
        let report = sweep_in(&root, 1, unsafe { libc::getuid() }, "", |pid| {
            pid == 9_999_992
        });
        assert!(!stale.exists(), "死所有者的目录必须删除");
        assert!(live.exists(), "活跃所有者的目录必须保留");
        assert_eq!(report.removed_dirs, 1);
        assert_eq!(report.kept_live_dirs, 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn kills_orphan_forward_and_removes_its_directory() {
        let root = temp_root("kills");
        let dir = fake_dir(&root, 9_999_993, "0123456789abcdef");
        let socket = dir.join("s");
        let mut command = std::process::Command::new("sh");
        command.arg0(FORWARD_PROCESS_TAG);
        command.args([
            "-c",
            "while :; do sleep 1; done",
            "muxterm-sshd",
            "-nNT",
            "-L",
        ]);
        command.arg(format!("{}:/remote", socket.display()));
        command.arg("test-host");
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        let ps = std::process::Command::new("ps")
            .args(["-ww", "-axo", "uid=,pid=,ppid=,stat=,comm=,args="])
            .output()
            .unwrap();
        let ps_output = String::from_utf8_lossy(&ps.stdout);
        let report = sweep_in(&root, 1, unsafe { libc::getuid() }, &ps_output, |_| false);
        assert!(report.killed_processes >= 1, "{report:?}");
        assert!(!dir.exists(), "转发目录必须删除");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !pid_is_gone(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pid_is_gone(pid), "孤儿 ssh 必须被终止");
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn drop_terminates_the_forward_process_group_and_removes_the_directory() {
        let remote = Path::new("/remote/herdr.sock");
        let forward = SshUnixSocketForward::start_test_forward(remote).unwrap();
        let pid = forward.pid();
        let dir = forward.local_path().parent().unwrap().to_path_buf();
        assert!(pid_alive(pid));
        assert!(dir.exists());
        drop(forward);
        assert!(!pid_alive(pid), "Drop 后 ssh 进程必须消失");
        assert!(!dir.exists(), "Drop 后转发目录必须删除");
    }
}
