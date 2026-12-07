//! 真实 GitHub 探针：跑一次更新检查，打印请求地址、状态码与剩余配额。
//!
//! 默认 `#[ignore]`：它真的会打 github.com（一次检查=一个条件请求），
//! 只在人工核对「限流」类报障时显式运行：
//!
//! ```text
//! cargo test --no-default-features --features gpui --test update_live_probe -- --ignored --nocapture
//! ```
//!
//! 第二次运行会带 `If-None-Match`，正常应看到 304 + 缓存命中。

use std::time::{Duration, Instant};

use muxterm::update::service::{UpdatePhase, UpdateService};

#[test]
#[ignore = "会真实访问 github.com；人工核对限流时用 --ignored 运行"]
fn live_github_manifest_check() {
    let mut service = UpdateService::http(false, String::new());
    assert!(service.start_check(), "检查应当被接受");

    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        service.poll();
        if !service.is_busy() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let status = service.status_json();
    println!(
        "url={} status={} rate_remaining={} etag={:?} phase={} hit={}",
        status["manifest_url"].as_str().unwrap_or_default(),
        status["cache"]["last_status"],
        status["cache"]["rate_remaining"],
        status["cache"]["etag"],
        status["phase"],
        status["cache"]["hit"],
    );
    assert!(
        matches!(
            service.phase(),
            UpdatePhase::UpToDate | UpdatePhase::Available { .. }
        ),
        "真实请求必须落到 up_to_date / available，实际 {:?}（{}）",
        service.phase(),
        status
    );

    // 立刻再来一次：连点保护必须拦住，请求数不增加。
    assert!(!service.start_check(), "30 秒内第二次检查必须被合并");
}
