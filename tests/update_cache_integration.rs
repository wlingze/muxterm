//! 版本列表的缓存、ETag 与限流降级（本地 mock HTTP）。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use muxterm::update::releases::{RefreshMode, ReleaseCache};
use muxterm::update::versions::{
    HttpVersionTransport, RestartCommand, RestartLauncher, VersionService, VersionTransport,
};
use muxterm::update::{ReleaseError, VersionPhase};

const BODY: &str = r#"[
  {
    "tag_name": "v2.0.0",
    "published_at": "2026-12-01T10:00:00Z",
    "assets": [
      {
        "name": "muxterm-linux-x86_64-v2.0.0.tar.gz",
        "browser_download_url": "http://127.0.0.1/linux.tar.gz",
        "size": 10
      }
    ]
  }
]"#;

#[derive(Clone, Copy)]
enum Mode {
    /// 200 + ETag；带 `If-None-Match` 时 304。
    Etag,
    /// 第一次 200，之后 403 + Retry-After。
    RateLimited,
    /// 第一次 200，之后直接断开连接。
    Offline,
    /// 200，但延迟 400ms 才响应，用于并发合并测试。
    Slow,
}

struct Mock {
    base_url: String,
    requests: Arc<AtomicUsize>,
    if_none_match: Arc<Mutex<Vec<Option<String>>>>,
}

impl Mock {
    fn start(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock bind");
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(AtomicUsize::new(0));
        let if_none_match = Arc::new(Mutex::new(Vec::new()));
        let request_count = requests.clone();
        let headers = if_none_match.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let mut buffer = [0u8; 8192];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let header = request.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("if-none-match")
                        .then(|| value.trim().to_string())
                });
                let index = request_count.fetch_add(1, Ordering::SeqCst);
                headers.lock().unwrap().push(header.clone());
                let (status, extra, body) = match mode {
                    Mode::Etag => {
                        if header.as_deref() == Some("\"v1\"") {
                            (304, "ETag: \"v1\"\r\n", "")
                        } else {
                            (200, "ETag: \"v1\"\r\n", BODY)
                        }
                    }
                    Mode::RateLimited if index == 0 => (200, "ETag: \"v1\"\r\n", BODY),
                    Mode::RateLimited => (
                        403,
                        "ETag: \"v1\"\r\nx-ratelimit-remaining: 0\r\nretry-after: 120\r\n",
                        r#"{"message":"API rate limit exceeded"}"#,
                    ),
                    Mode::Offline if index == 0 => (200, "ETag: \"v1\"\r\n", BODY),
                    Mode::Offline => {
                        // 直接关闭连接，模拟离线。
                        drop(stream);
                        continue;
                    }
                    Mode::Slow => {
                        std::thread::sleep(Duration::from_millis(400));
                        (200, "ETag: \"v1\"\r\n", BODY)
                    }
                };
                let reason = match status {
                    200 => "OK",
                    304 => "Not Modified",
                    _ => "Forbidden",
                };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\n{extra}Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}/releases"),
            requests,
            if_none_match,
        }
    }
}

fn temp_cache(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "muxterm-releases-cache-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("releases.json")
}

#[test]
fn manual_refresh_uses_etag_and_force_bypasses_it() {
    let server = Mock::start(Mode::Etag);
    let cache = temp_cache("etag");
    let transport = HttpVersionTransport::with_cache_path(&cache);

    let first = transport
        .fetch_releases(&server.base_url, RefreshMode::Manual)
        .expect("第一次必须成功");
    assert_eq!(first.releases[0].version, "v2.0.0");
    assert!(!first.stale);
    let stored = ReleaseCache::load(&cache).expect("第一次成功后必须落盘");
    assert_eq!(stored.etag.as_deref(), Some("\"v1\""));

    // 第二次手动刷新：带 If-None-Match，服务端 304，正文来自本地缓存。
    let second = transport
        .fetch_releases(&server.base_url, RefreshMode::Manual)
        .expect("304 必须复用缓存");
    assert_eq!(second.releases, first.releases);
    assert!(!second.stale);

    // 强制刷新：不带 ETag，重新拿 200。
    transport
        .fetch_releases(&server.base_url, RefreshMode::Force)
        .expect("强制刷新必须成功");

    let headers = server.if_none_match.lock().unwrap().clone();
    assert_eq!(headers.len(), 3, "三次请求都应到达服务端: {headers:?}");
    assert_eq!(headers[0], None);
    assert_eq!(headers[1].as_deref(), Some("\"v1\""));
    assert_eq!(headers[2], None, "强制刷新不能带 If-None-Match");
    assert_eq!(server.requests.load(Ordering::SeqCst), 3);
    let _ = std::fs::remove_dir_all(cache.parent().unwrap());
}

#[test]
fn rate_limit_falls_back_to_cache_and_stops_hammering() {
    let server = Mock::start(Mode::RateLimited);
    let cache = temp_cache("rate");
    let transport = HttpVersionTransport::with_cache_path(&cache);

    transport
        .fetch_releases(&server.base_url, RefreshMode::Manual)
        .expect("第一次必须成功");

    let limited = transport
        .fetch_releases(&server.base_url, RefreshMode::Manual)
        .expect("限流时应回退缓存");
    assert!(limited.stale);
    let notice = limited.notice.clone().expect("必须说明是缓存");
    assert!(notice.contains("限流"), "{notice}");
    assert!(notice.contains("缓存于"), "{notice}");
    assert!(notice.contains("约 2 分钟"), "{notice}");
    assert!(limited
        .cache_label(limited.cache_at.unwrap() + 60)
        .is_some());

    // 退避窗口内：直接读缓存，不再发请求。
    let during_backoff = transport
        .fetch_releases(&server.base_url, RefreshMode::Force)
        .expect("退避期间也应回退缓存");
    assert!(during_backoff.stale);
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        2,
        "退避期间不能再打 GitHub"
    );
    let _ = std::fs::remove_dir_all(cache.parent().unwrap());
}

#[test]
fn offline_falls_back_to_the_last_successful_cache() {
    let server = Mock::start(Mode::Offline);
    let cache = temp_cache("offline");
    let transport = HttpVersionTransport::with_cache_path(&cache);

    transport
        .fetch_releases(&server.base_url, RefreshMode::Manual)
        .expect("第一次必须成功");
    let offline = transport
        .fetch_releases(&server.base_url, RefreshMode::Force)
        .expect("断线时应回退缓存");
    assert!(offline.stale);
    let notice = offline.notice.clone().expect("必须说明是缓存");
    assert!(notice.contains("网络不可用"), "{notice}");
    assert!(notice.contains("缓存于"), "{notice}");
    let _ = std::fs::remove_dir_all(cache.parent().unwrap());
}

struct NoopLauncher;

impl RestartLauncher for NoopLauncher {
    fn launch(&self, _command: &RestartCommand) -> Result<(), ReleaseError> {
        Ok(())
    }
}

fn wait_ready(service: &mut VersionService) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        service.poll();
        if matches!(service.phase(), VersionPhase::Ready) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("service not ready: {}", service.status_json());
}

#[test]
fn concurrent_refreshes_share_one_request() {
    let server = Mock::start(Mode::Slow);
    let cache = temp_cache("concurrent");
    let transport = Arc::new(HttpVersionTransport::with_cache_path(&cache));
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let transport = transport.clone();
        let url = server.base_url.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            transport.fetch_releases(&url, RefreshMode::Manual)
        }));
    }
    barrier.wait();
    for handle in handles {
        handle.join().unwrap().expect("并发刷新必须成功");
    }
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        1,
        "两个并发刷新只应发出一个请求"
    );
    let _ = std::fs::remove_dir_all(cache.parent().unwrap());
}

#[test]
fn service_reports_cache_metadata_after_rate_limit() {
    let server = Mock::start(Mode::RateLimited);
    let cache = temp_cache("service-rate");
    let mut service = VersionService::with_parts(
        Arc::new(HttpVersionTransport::with_cache_path(&cache)),
        Arc::new(NoopLauncher),
        "v1.0.0",
        &server.base_url,
        temp_cache("service-rate-install").with_file_name("install"),
    );

    assert!(service.start_refresh());
    wait_ready(&mut service);
    assert!(!service.status_json()["releases_stale"].as_bool().unwrap());

    assert!(service.start_refresh());
    wait_ready(&mut service);
    let status = service.status_json();
    assert_eq!(status["releases_stale"], true);
    let label = status["cache_label"].as_str().expect("必须显示缓存时间");
    assert!(label.contains("缓存于"), "{label}");
    let notice = status["releases_notice"].as_str().expect("必须说明限流");
    assert!(notice.contains("限流"), "{notice}");
    let _ = std::fs::remove_dir_all(cache.parent().unwrap());
}
