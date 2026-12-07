//! 更新检查的 HTTP 契约：条件请求、304 复用、限流退避、请求计数。
//!
//! 用真实 `HttpTransport` 打本地 mock（`127.0.0.1` 随机端口），断言的是
//! **线上真的发了什么**：请求数、`If-None-Match`、状态码、剩余配额。
//! 这是「GitHub 被限流」类报障的回归测试：一个检查周期最多一个请求，
//! 限流之后一个都不发。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use muxterm::update::service::{HttpTransport, UpdatePhase, UpdateService};

const BODY: &str = r#"{"version":"v2.0.0","tag":"v2.0.0","assets":{}}"#;

/// 服务端行为：按请求序号决定响应。
#[derive(Clone, Copy)]
enum Step {
    /// 200 + ETag
    Fresh,
    /// 304（带 ETag）
    NotModified,
    /// 403 限流，`Retry-After: 1`
    RateLimited,
}

struct Mock {
    base_url: String,
    requests: Arc<AtomicUsize>,
    /// 每次请求带的 `If-None-Match`。
    etags: Arc<Mutex<Vec<Option<String>>>>,
}

impl Mock {
    fn start(steps: Vec<Step>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock bind");
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let etags = Arc::new(Mutex::new(Vec::new()));
        let counter = Arc::clone(&requests);
        let seen = Arc::clone(&etags);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = [0u8; 8192];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let etag = request.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("if-none-match")
                        .then(|| value.trim().to_string())
                });
                let index = counter.fetch_add(1, Ordering::SeqCst);
                seen.lock().unwrap().push(etag.clone());
                let step = steps.get(index).copied().unwrap_or(Step::NotModified);
                let response = match step {
                    Step::Fresh => format!(
                        "HTTP/1.1 200 OK\r\nETag: \"v2\"\r\nX-RateLimit-Remaining: 59\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                        BODY.len()
                    ),
                    Step::NotModified => "HTTP/1.1 304 Not Modified\r\nETag: \"v2\"\r\nX-RateLimit-Remaining: 58\r\nConnection: close\r\n\r\n".to_string(),
                    Step::RateLimited => {
                        let body = r#"{"message":"API rate limit exceeded"}"#;
                        format!(
                            "HTTP/1.1 403 Forbidden\r\nRetry-After: 1\r\nX-RateLimit-Remaining: 0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Self {
            base_url,
            requests,
            etags,
        }
    }

    fn url(&self) -> String {
        format!("{}/latest.json", self.base_url)
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn etags(&self) -> Vec<Option<String>> {
        self.etags.lock().unwrap().clone()
    }
}

fn cache_path(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("muxterm-update-http-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("manifest-cache.json")
}

fn service(mock: &Mock, cache: &PathBuf) -> UpdateService {
    UpdateService::new(Arc::new(HttpTransport), false, mock.url())
        .with_current_version("v1.0.0")
        .with_cache_path(cache)
}

fn wait_until(service: &mut UpdateService, predicate: impl Fn(&UpdateService) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        service.poll();
        if predicate(service) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// 一个检查周期只发一个请求；第二次是同 ETag 的条件请求，304 复用缓存。
#[test]
fn conditional_requests_and_304_cache_reuse() {
    let mock = Mock::start(vec![Step::Fresh, Step::NotModified]);
    let cache = cache_path("etag");
    let mut service = service(&mock, &cache);

    assert!(service.start_check());
    assert!(
        wait_until(&mut service, |service| matches!(
            service.phase(),
            UpdatePhase::Available { .. }
        )),
        "第一个请求应当发现新版本，实际 {:?}",
        service.phase()
    );
    assert_eq!(mock.requests(), 1);
    assert_eq!(mock.etags(), vec![None], "第一次不带 If-None-Match");
    let status = service.status_json();
    assert_eq!(status["cache"]["last_status"], 200);
    assert_eq!(status["cache"]["rate_remaining"], 59);

    // 连点保护：30 秒内第二次点击不发请求。
    assert!(!service.start_check());
    assert_eq!(mock.requests(), 1);

    // 强制刷新：带 ETag；304 直接复用缓存正文，结果仍然是 available。
    assert!(service.start_forced_check());
    assert!(
        wait_until(&mut service, |service| !service.is_busy()),
        "第二次检查必须收敛"
    );
    assert_eq!(mock.requests(), 2, "一个检查周期只能一个请求");
    assert_eq!(
        mock.etags(),
        vec![None, Some("\"v2\"".to_string())],
        "第二次必须是条件请求"
    );
    assert!(
        matches!(service.phase(), UpdatePhase::Available { .. }),
        "304 之后仍然是有可用更新，实际 {:?}",
        service.phase()
    );
    assert_eq!(service.status_json()["cache"]["last_status"], 304);

    let _ = std::fs::remove_dir_all(cache.parent().unwrap());
}

/// 限流：读 `Retry-After` 并落盘；退避期内（含重启进程）一个请求都不发。
#[test]
fn rate_limit_stops_all_requests_until_the_backoff_expires() {
    let mock = Mock::start(vec![Step::RateLimited, Step::Fresh]);
    let cache = cache_path("rate-limit");
    let mut service = service(&mock, &cache);

    assert!(service.start_check());
    assert!(wait_until(&mut service, |service| !service.is_busy()));
    assert_eq!(mock.requests(), 1, "第一个请求被限流");
    assert!(
        matches!(service.phase(), UpdatePhase::Failed { .. }),
        "手动检查失败要可见，实际 {:?}",
        service.phase()
    );
    let message = service.status_json()["message"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(message.contains("限流"), "提示必须说明是限流: {message}");

    // 退避期内：手动点、强制刷新、自动检查都不发请求。
    service.reset_throttle_for_tests();
    assert!(!service.start_check(), "退避期内不能发请求");
    assert!(!service.start_forced_check(), "退避期内强制刷新也不发请求");
    service.reset_throttle_for_tests();
    service.maybe_auto_check();
    assert_eq!(mock.requests(), 1, "退避期内一次请求都不许发");

    // 重启进程：同一份缓存文件，新服务实例也必须尊重退避。
    let mut restarted = service_for_restart(&mock, &cache);
    restarted.maybe_auto_check();
    assert_eq!(mock.requests(), 1, "重启后仍然在退避期内");

    // 退避过期（Retry-After: 1s）后恢复检查。
    std::thread::sleep(Duration::from_millis(1200));
    restarted.reset_throttle_for_tests();
    assert!(restarted.start_check(), "退避过期后必须恢复");
    assert!(wait_until(&mut restarted, |service| !service.is_busy()));
    assert_eq!(mock.requests(), 2);

    let _ = std::fs::remove_dir_all(cache.parent().unwrap());
}

fn service_for_restart(mock: &Mock, cache: &PathBuf) -> UpdateService {
    UpdateService::new(Arc::new(HttpTransport), true, mock.url())
        .with_current_version("v1.0.0")
        .with_cache_path(cache.clone())
        .with_started_at(Instant::now() - Duration::from_secs(10))
}
