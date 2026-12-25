//! Every way a request can fail is counted in its own class, and none counts as a success.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::time::Duration;

use common::{config, outcomes, raw_server, read_request, run, run_with, write_all};
use spica::workload::{RequestContext, RequestSpec, ResponseView, Verdict, Workload};
use tokio::io::AsyncWriteExt;

const REQUESTS: u64 = 40;

fn cfg() -> spica::engine::RunConfig {
    let mut c = config(40.0, 1);
    c.timeout = Duration::from_millis(300);
    c.connections = 8;
    c
}

/// All requests ended in exactly `class`, none were ok, and none were lost.
fn assert_all(r: &spica::engine::RunResult, class: &str) {
    let o = outcomes(r);
    assert_eq!(o.get(class).copied(), Some(REQUESTS), "outcomes: {o:?}");
    assert_eq!(o.len(), 1, "outcomes: {o:?}");
    // A request given up on has no response but does have a lower bound on its latency; the others have neither.
    let gives_up = matches!(class, "timeout" | "slow_body" | "connect_timeout");
    assert_eq!(r.timeline.responses(), 0, "a failure must not produce a response latency");
    assert_eq!(r.timeline.gave_up(), if gives_up { REQUESTS } else { 0 });
    assert_eq!(r.timeline.latency.count(), r.timeline.gave_up());
    if gives_up {
        let p50 = r.timeline.quantile(0.5);
        assert!(p50.lower_bound && p50.us >= 290_000, "waited at least the 300 ms timeout: {p50:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_connections() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    assert_all(&run(addr, cfg()).await, "connect_refused");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connection_reset_by_peer() {
    let addr = raw_server(|mut s| async move {
        read_request(&mut s).await;
        s.set_zero_linger().unwrap();
        drop(s);
    })
    .await;
    assert_all(&run(addr, cfg()).await, "reset");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_without_any_response() {
    let addr = raw_server(|mut s| async move {
        read_request(&mut s).await;
        let _ = s.shutdown().await;
    })
    .await;
    assert_all(&run(addr, cfg()).await, "early_close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_in_the_middle_of_a_body() {
    let addr = raw_server(|mut s| async move {
        read_request(&mut s).await;
        write_all(&mut s, b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n0123456789").await;
        let _ = s.shutdown().await;
    })
    .await;
    assert_all(&run(addr, cfg()).await, "early_close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_response() {
    let addr = raw_server(|mut s| async move {
        read_request(&mut s).await;
        write_all(&mut s, b"this is not http\r\n\r\n").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    })
    .await;
    assert_all(&run(addr, cfg()).await, "malformed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_response_head() {
    let addr = raw_server(|mut s| async move {
        read_request(&mut s).await;
        write_all(&mut s, b"HTTP/1.1 200 OK\r\nX-Big: ").await;
        write_all(&mut s, &vec![b'a'; 200_000]).await;
        write_all(&mut s, b"\r\n\r\n").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    })
    .await;
    assert_all(&run(addr, cfg()).await, "malformed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_response_head_before_the_timeout() {
    let addr = raw_server(|mut s| async move {
        read_request(&mut s).await;
        std::future::pending::<()>().await;
    })
    .await;
    assert_all(&run(addr, cfg()).await, "timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn body_that_never_finishes() {
    let addr = raw_server(|mut s| async move {
        read_request(&mut s).await;
        write_all(&mut s, b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n0123456789").await;
        std::future::pending::<()>().await;
    })
    .await;
    assert_all(&run(addr, cfg()).await, "slow_body");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn error_statuses_are_errors_with_latency() {
    for (status, class) in [(500, "status_5xx"), (404, "status_4xx")] {
        let addr = raw_server(move |mut s| async move {
            loop {
                if !read_request(&mut s).await {
                    break;
                }
                write_all(&mut s, format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n").as_bytes()).await;
            }
        })
        .await;
        let r = run(addr, cfg()).await;
        let o = outcomes(&r);
        assert_eq!(o.get(class).copied(), Some(REQUESTS), "{o:?}");
        assert_eq!(r.timeline.latency.count(), REQUESTS, "a complete error response has a latency");
        assert_eq!(r.timeline.total_errors(), REQUESTS);
    }
}

struct RejectEverything;

impl Workload for RejectEverything {
    fn request(&self, _: &RequestContext) -> RequestSpec {
        RequestSpec::get("/").unwrap()
    }

    fn check(&self, _: &ResponseView<'_>) -> Verdict {
        Verdict::Reject
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejected_200_is_not_a_success() {
    let addr = raw_server(|mut s| async move {
        while read_request(&mut s).await {
            write_all(&mut s, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
        }
    })
    .await;
    let r = run_with(addr, cfg(), RejectEverything).await;
    assert_all_with_latency(&r, "check_failed");
}

fn assert_all_with_latency(r: &spica::engine::RunResult, class: &str) {
    let o = outcomes(r);
    assert_eq!(o.get(class).copied(), Some(REQUESTS), "{o:?}");
    assert_eq!(r.timeline.total_errors(), REQUESTS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_closes_after_every_response_is_fine() {
    let addr = raw_server(|mut s| async move {
        if read_request(&mut s).await {
            write_all(&mut s, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
        }
    })
    .await;
    let r = run(addr, cfg()).await;
    assert_eq!(outcomes(&r).get("ok").copied(), Some(REQUESTS), "{:?}", outcomes(&r));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_due_but_never_sent_are_counted_as_unsent() {
    // Every connection is held by a server that never answers; the run ends with a backlog.
    let addr = raw_server(|mut s| async move {
        read_request(&mut s).await;
        std::future::pending::<()>().await;
    })
    .await;
    let mut c = config(100.0, 1);
    c.connections = 2;
    c.timeout = Duration::from_secs(1);
    c.drain = Duration::from_millis(100);
    let r = run(addr, c).await;
    let o = outcomes(&r);
    assert_eq!(r.timeline.total_requests(), 100, "{o:?}");
    assert!(o.get("unsent").copied().unwrap_or(0) >= 90, "{o:?}");
    assert_eq!(o.get("ok"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_stream_reset_by_the_server() {
    let addr = raw_server(|s| async move {
        let Ok(mut conn) = h2::server::handshake(s).await else { return };
        while let Some(Ok((_request, mut respond))) = conn.accept().await {
            respond.send_reset(h2::Reason::INTERNAL_ERROR);
        }
    })
    .await;
    let mut c = cfg();
    c.proto = spica::client::Proto::Http2;
    assert_all(&run(addr, c).await, "http2_error");
}
