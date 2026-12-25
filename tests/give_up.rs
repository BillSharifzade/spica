//! A request that never finishes is part of the percentiles, as "at least this long".
//!
//! Leaving timeouts out of the latency figures would let a server that hangs on some requests report a good
//! p99, which is the omission this tool exists to avoid.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use common::{config, outcomes, raw_server, read_request, run, write_all};
use spica::assertion::Assertion;
use spica::demo::{Delay, Demo, DemoConfig, Stall};
use spica::report::{Report, Style, render_text};
use tokio::net::TcpListener;

fn report(r: &spica::engine::RunResult, assertions: &[&str]) -> Report {
    let parsed: Vec<Assertion> = assertions.iter().map(|a| Assertion::parse(a).unwrap()).collect();
    Report::new(r, "http://test/", None, &parsed)
}

/// Every 20th request is never answered: 5% of the requests hang until the client gives up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_never_answers_five_percent_of_requests_fails_p99() {
    let counter = Arc::new(AtomicU64::new(0));
    let addr = raw_server(move |mut s| {
        let counter = counter.clone();
        async move {
            while read_request(&mut s).await {
                if counter.fetch_add(1, Ordering::Relaxed) % 20 == 19 {
                    std::future::pending::<()>().await;
                }
                write_all(&mut s, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
            }
        }
    })
    .await;
    let mut cfg = config(100.0, 2);
    cfg.timeout = Duration::from_millis(300);
    let result = run(addr, cfg).await;

    let o = outcomes(&result);
    let timeouts = o.get("timeout").copied().unwrap_or(0);
    assert!((5..=15).contains(&timeouts), "about 10 of 200 requests should time out: {o:?}");

    let report = report(&result, &["p99 < 50ms", "p50 < 250ms", "errors < 10%"]);
    let l = report.latency_us.as_ref().unwrap();
    assert!(l.p99 >= 290_000, "p99 must reflect the 300 ms the hung requests waited, got {} us", l.p99);
    assert!(l.lower_bounds.contains(&"p99") && !l.lower_bounds.contains(&"p50"), "{:?}", l.lower_bounds);
    assert_eq!(l.given_up, timeouts);
    assert!(l.notes.iter().any(|n| n.contains("did not finish")), "{:?}", l.notes);

    let verdicts: Vec<(&str, bool)> = report.assertions.iter().map(|a| (a.expression.as_str(), a.passed)).collect();
    assert_eq!(verdicts, [("p99 < 50ms", false), ("p50 < 250ms", true), ("errors < 10%", true)]);
    assert!(report.assertions[0].actual.starts_with('>'), "{}", report.assertions[0].actual);

    let text = render_text(&report, &result, Style { color: false });
    let line = text.lines().find(|l| l.trim_start().starts_with("p95")).unwrap();
    assert!(line.contains(">3") || line.contains(">2") || line.contains(">1"), "the p99 in the text summary is marked: {line}");
    let first = text.lines().find(|l| l.trim_start().starts_with("min")).unwrap();
    assert!(!first.contains('>'), "min, p50, p75 and p90 are real responses: {first}");
    assert!(text.contains("note:") && text.contains("did not finish"), "{text}");
    assert!(report.to_json().unwrap().contains("\"lower_bounds\""));
}

/// The server stops answering for far longer than the timeout. Almost every request after the first second
/// times out or is never sent, so almost nothing complete is left to show it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stall_longer_than_the_timeout_shows_in_p99() {
    let stall = Stall { at: Duration::from_millis(1000), length: Duration::from_secs(30) };
    let demo = Demo::start(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        DemoConfig { delay: Delay::Fixed(Duration::from_millis(2)), stall: Some(stall), ..DemoConfig::default() },
    );
    let mut cfg = config(100.0, 3);
    cfg.connections = 8;
    cfg.timeout = Duration::from_millis(300);
    cfg.drain = Duration::from_millis(200);
    let result = run(demo.addr, cfg).await;

    let o = outcomes(&result);
    assert!(result.timeline.responses() > 0, "the first second was healthy: {o:?}");
    assert!(o.get("timeout").copied().unwrap_or(0) > 0, "{o:?}");
    assert!(o.get("unsent").copied().unwrap_or(0) > 0, "the backlog was never sent: {o:?}");

    let report = report(&result, &["p99 < 100ms", "p99 > 250ms"]);
    let l = report.latency_us.as_ref().unwrap();
    assert!(l.p99 >= 290_000, "p99 {} us", l.p99);
    assert!(l.lower_bounds.contains(&"p99") && l.lower_bounds.contains(&"max"), "{:?}", l.lower_bounds);
    assert!(!report.assertions[0].passed, "an upper limit cannot hold when most requests never finished");
    assert!(report.assertions[1].passed, "the lower bound is enough to show p99 above 250 ms");
}
