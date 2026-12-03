#![cfg(unix)]

//! Real-SSH lifecycle probe. Ignored by default: it needs an SSH alias.
//!
//! On macOS run:
//!   MUXTERM_FORWARD_PROBE_SSH=ryzen \
//!     cargo test --no-default-features --features tui \
//!       --test ssh_forward_reap_contract -- --ignored --nocapture
//!
//! The test opens a real `ssh -L` UnixSocket channel, records the forward
//! process, closes the channel, and requires both the process and the
//! `/tmp/mt-fwd-*` directory to disappear without restarting anything.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use muxterm::transport::{ChannelRequest, Connect, TargetConnection};

fn forward_pids() -> BTreeSet<u32> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
        .expect("run ps");
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let args = fields.collect::<Vec<_>>().join(" ");
            if args.contains("-L") && args.contains("/tmp/mt-fwd-") {
                Some(pid)
            } else {
                None
            }
        })
        .collect()
}

fn forward_dirs() -> BTreeSet<PathBuf> {
    std::fs::read_dir("/tmp")
        .expect("read /tmp")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("mt-fwd-"))
        })
        .collect()
}

fn wait_until(deadline: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + deadline;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    predicate()
}

#[test]
#[ignore = "requires a real SSH alias; run scripts/verify-ssh-forward-reaping.sh"]
fn ssh_unix_forward_is_reaped_when_the_last_channel_closes() {
    let alias = std::env::var("MUXTERM_FORWARD_PROBE_SSH").unwrap_or_else(|_| "ryzen".into());
    let remote = PathBuf::from(
        std::env::var("MUXTERM_FORWARD_PROBE_REMOTE")
            .unwrap_or_else(|_| "/tmp/muxterm-forward-probe.sock".into()),
    );
    let pids_before = forward_pids();
    let dirs_before = forward_dirs();

    let connection = Connect::new("ssh", &alias);
    let mut channel = connection
        .open_channel(ChannelRequest::UnixSocket { path: remote })
        .unwrap_or_else(|error| panic!("open SSH UnixSocket channel to {alias} failed: {error:#}"));

    let new_pids: Vec<u32> = forward_pids().difference(&pids_before).copied().collect();
    assert_eq!(
        new_pids.len(),
        1,
        "opening one channel must start exactly one forward; before={pids_before:?} after={:?}",
        forward_pids()
    );
    let pid = new_pids[0];
    assert!(
        (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0,
        "forward pid {pid} must be alive while the channel is open"
    );

    channel.shutdown().expect("shutdown channel");
    drop(channel);
    drop(connection);

    assert!(
        wait_until(Duration::from_secs(5), || {
            (unsafe { libc::kill(pid as libc::pid_t, 0) }) != 0
        }),
        "forward pid {pid} survived the last channel close"
    );
    assert!(
        wait_until(Duration::from_secs(5), || forward_dirs() == dirs_before),
        "forward directory set changed after the channel closed: before={dirs_before:?}, after={:?}",
        forward_dirs()
    );
}
