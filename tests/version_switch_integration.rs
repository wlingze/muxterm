//! 版本切换完整链路（本地 mock HTTP，不发真实网络）：
//! 列版本 → 选版本 → 下载 → .sha256 校验 → 安装 → 重启命令。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use muxterm::update::versions::HttpVersionTransport;
use muxterm::update::{
    ReleaseError, RestartCommand, RestartLauncher, VersionPhase, VersionService,
};

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn tar_gz(binary: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let encoder = flate2::write::GzEncoder::new(&mut bytes, flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, "muxterm", binary).unwrap();
        let mut readme = tar::Header::new_gnu();
        readme.set_size(5);
        readme.set_mode(0o644);
        readme.set_cksum();
        builder
            .append_data(&mut readme, "README.txt", &b"hello"[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
    }
    bytes
}

struct MockServer {
    base_url: String,
}

impl MockServer {
    fn start(archive: Vec<u8>, checksum: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock server bind");
        let port = listener.local_addr().unwrap().port();
        let archive = Arc::new(archive);
        let checksum = Arc::new(checksum);
        let requests = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = [0u8; 8192];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                requests.fetch_add(1, Ordering::Relaxed);
                let (status, body): (u16, Vec<u8>) = match path {
                    "/releases" => (200, releases_json(port).into_bytes()),
                    "/muxterm-linux-x86_64-v2.0.0.tar.gz" => (200, archive.as_ref().clone()),
                    "/muxterm-linux-x86_64-v2.0.0.tar.gz.sha256" => (
                        200,
                        format!(
                            "{}  muxterm-linux-x86_64-v2.0.0.tar.gz\n",
                            checksum.as_str()
                        )
                        .into_bytes(),
                    ),
                    _ => (404, b"not found".to_vec()),
                };
                let reason = if status == 200 { "OK" } else { "Not Found" };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
        }
    }

    fn start_rate_limited() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock server bind");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer);
                let body = br#"{"message":"API rate limit exceeded"}"#;
                let header = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 1767225600\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
        }
    }
}

fn releases_json(port: u16) -> String {
    format!(
        r#"[
          {{
            "tag_name": "v2.0.0",
            "draft": false,
            "prerelease": false,
            "published_at": "2026-12-01T10:00:00Z",
            "assets": [
              {{"name":"muxterm-linux-x86_64-v2.0.0.tar.gz","browser_download_url":"http://127.0.0.1:{port}/muxterm-linux-x86_64-v2.0.0.tar.gz","size":123}},
              {{"name":"muxterm-linux-x86_64-v2.0.0.tar.gz.sha256","browser_download_url":"http://127.0.0.1:{port}/muxterm-linux-x86_64-v2.0.0.tar.gz.sha256","size":90}}
            ]
          }},
          {{
            "tag_name": "v1.0.0",
            "draft": false,
            "prerelease": false,
            "published_at": "2026-11-01T10:00:00Z",
            "assets": []
          }}
        ]"#
    )
}

struct RecordingLauncher {
    commands: Mutex<Vec<String>>,
}

impl RestartLauncher for RecordingLauncher {
    fn launch(&self, command: &RestartCommand) -> Result<(), ReleaseError> {
        self.commands.lock().unwrap().push(command.display());
        Ok(())
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("muxterm-version-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn wait_until(
    service: &mut VersionService,
    timeout: Duration,
    predicate: impl Fn(&VersionService) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        service.poll();
        if predicate(service) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn service(
    api_base: &str,
    install_root: &Path,
    launcher: Arc<RecordingLauncher>,
) -> VersionService {
    VersionService::with_parts(
        Arc::new(HttpVersionTransport::new()),
        launcher,
        "v1.0.0",
        format!("{api_base}/releases"),
        install_root,
    )
}

#[test]
fn lists_installs_and_restarts_from_a_local_http_feed() {
    let archive = tar_gz(b"new-binary-v2");
    let checksum = sha256(&archive);
    let server = MockServer::start(archive, checksum);
    let root = temp_root("happy");
    std::fs::write(root.join("muxterm"), b"old-binary-v1").unwrap();
    std::fs::write(root.join("VERSION"), b"v1.0.0\n").unwrap();
    let launcher = Arc::new(RecordingLauncher {
        commands: Mutex::new(Vec::new()),
    });
    let mut service = service(&server.base_url, &root, launcher.clone());

    assert!(service.start_refresh());
    assert!(
        wait_until(&mut service, Duration::from_secs(10), |service| {
            matches!(service.phase(), VersionPhase::Ready)
        }),
        "phase={:?}",
        service.phase()
    );
    let status = service.status_json();
    assert_eq!(status["latest_version"], "v2.0.0");
    assert_eq!(status["releases"][0]["has_asset"], true);
    assert_eq!(status["releases"][1]["has_asset"], false);

    // 选择列表里的 v2.0.0 并安装。
    assert!(service.start_install("v2.0.0").unwrap());
    assert!(
        wait_until(&mut service, Duration::from_secs(15), |service| {
            matches!(service.phase(), VersionPhase::Installed { .. })
        }),
        "phase={:?} status={}",
        service.phase(),
        service.status_json()
    );
    assert_eq!(
        std::fs::read(root.join("muxterm")).unwrap(),
        b"new-binary-v2"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("VERSION"))
            .unwrap()
            .trim(),
        "v2.0.0"
    );
    let status = service.status_json();
    assert_eq!(status["phase"], "installed");
    assert_eq!(status["progress"]["percent"], 100);
    assert!(status["restart_command"]
        .as_str()
        .unwrap()
        .contains("muxterm"));

    let command = service.restart().unwrap();
    assert_eq!(command.program, root.join("muxterm"));
    let launched = launcher.commands.lock().unwrap();
    assert_eq!(launched.len(), 1);
    assert!(launched[0].contains("muxterm"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tampered_checksum_fails_without_touching_the_install() {
    let archive = tar_gz(b"new-binary-v2");
    // 故意给错误的摘要。
    let server = MockServer::start(archive, "00".repeat(32));
    let root = temp_root("tampered");
    std::fs::write(root.join("muxterm"), b"old-binary-v1").unwrap();
    std::fs::write(root.join("VERSION"), b"v1.0.0\n").unwrap();
    let launcher = Arc::new(RecordingLauncher {
        commands: Mutex::new(Vec::new()),
    });
    let mut service = service(&server.base_url, &root, launcher);

    assert!(service.start_refresh());
    assert!(wait_until(
        &mut service,
        Duration::from_secs(10),
        |service| { matches!(service.phase(), VersionPhase::Ready) }
    ));
    assert!(service.start_install("v2.0.0").unwrap());
    assert!(
        wait_until(&mut service, Duration::from_secs(10), |service| {
            matches!(service.phase(), VersionPhase::Failed { .. })
        }),
        "phase={:?}",
        service.phase()
    );
    assert_eq!(
        std::fs::read(root.join("muxterm")).unwrap(),
        b"old-binary-v1"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("VERSION"))
            .unwrap()
            .trim(),
        "v1.0.0"
    );
    assert!(service.status_json()["message"]
        .as_str()
        .unwrap()
        .contains("校验失败"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn github_rate_limit_is_a_readable_error() {
    let server = MockServer::start_rate_limited();
    let root = temp_root("rate");
    let launcher = Arc::new(RecordingLauncher {
        commands: Mutex::new(Vec::new()),
    });
    let mut service = service(&server.base_url, &root, launcher);
    // 该 mock 对任何路径都返回 403；把 URL 指到 /releases 即可。
    assert!(service.start_refresh());
    assert!(
        wait_until(&mut service, Duration::from_secs(10), |service| {
            matches!(service.phase(), VersionPhase::Failed { .. })
        }),
        "phase={:?}",
        service.phase()
    );
    let message = service.status_json()["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(message.contains("限流"), "{message}");
    assert!(message.contains("约"), "{message}");
    assert!(!message.contains("UTC"), "{message}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn network_failure_is_a_readable_error() {
    let root = temp_root("offline");
    let launcher = Arc::new(RecordingLauncher {
        commands: Mutex::new(Vec::new()),
    });
    // 端口 9 通常没有服务；连接立即被拒绝，不需要等完整超时。
    let mut service = VersionService::with_parts(
        Arc::new(HttpVersionTransport::new()),
        launcher,
        "v1.0.0",
        "http://127.0.0.1:9/releases",
        &root,
    );
    assert!(service.start_refresh());
    assert!(
        wait_until(&mut service, Duration::from_secs(15), |service| {
            matches!(service.phase(), VersionPhase::Failed { .. })
        }),
        "phase={:?}",
        service.phase()
    );
    let message = service.status_json()["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(message.contains("网络请求失败"), "{message}");
    let _ = std::fs::remove_dir_all(&root);
}
