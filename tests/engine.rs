//! The engine against the demo server: schedule adherence, protocols, cancellation and self-monitoring.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::time::Duration;

use common::{config, outcomes, run};
use spica::client::{Proto, Version};
use spica::demo::{Demo, DemoConfig};
use spica::engine::Mode;
use spica::shape::Shape;
use tokio::net::TcpListener;

async fn demo(cfg: DemoConfig) -> Demo {
    Demo::start(TcpListener::bind("127.0.0.1:0").await.unwrap(), cfg)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open_loop_sends_exactly_the_scheduled_requests() {
    let server = demo(DemoConfig::default()).await;
    let r = run(server.addr, config(200.0, 2)).await;
    assert_eq!(r.timeline.total_requests(), 400);
    assert_eq!(outcomes(&r).get("ok").copied(), Some(400), "{:?}", outcomes(&r));
    assert!(r.health.reliable, "{:?}", r.health.reasons);
    assert_eq!(r.version, Version::Http1);
    assert!(r.elapsed >= Duration::from_millis(1900) && r.elapsed < Duration::from_secs(5), "{:?}", r.elapsed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ramp_schedules_the_integral_of_the_rate() {
    let server = demo(DemoConfig::default()).await;
    let mut c = config(1.0, 1);
    c.shape = Shape::ramp(0.0, 200.0, Duration::from_secs(2)).unwrap();
    let r = run(server.addr, c).await;
    assert_eq!(r.timeline.total_requests(), 200);
    assert_eq!(r.timeline.total_errors(), 0);
    // A ramp from zero is slow at first: the second half of the run holds three quarters of the requests.
    let half = r.timeline.len() / 2;
    let late: u64 = (half..r.timeline.len()).filter_map(|i| r.timeline.interval(i)).map(|iv| iv.total()).sum();
    assert!((140..=160).contains(&late), "late half had {late} of 200");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_over_plain_tcp() {
    let server = demo(DemoConfig { http2: true, ..DemoConfig::default() }).await;
    let mut c = config(200.0, 1);
    c.proto = Proto::Http2;
    let r = run(server.addr, c).await;
    assert_eq!(r.version, Version::Http2);
    assert_eq!(outcomes(&r).get("ok").copied(), Some(200), "{:?}", outcomes(&r));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_loop_is_labelled_and_has_no_schedule() {
    let server = demo(DemoConfig::default()).await;
    let mut c = config(1.0, 1);
    c.mode = Mode::Closed;
    c.connections = 4;
    let r = run(server.addr, c).await;
    assert_eq!(r.mode, Mode::Closed);
    assert!(r.timeline.total_requests() > 20, "closed loop should send as fast as it can");
    assert!(r.timeline.lag_idle.is_empty() && r.timeline.lag_busy.is_empty());
    assert_eq!(outcomes(&r).get("unsent"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_stops_the_run_promptly() {
    let server = demo(DemoConfig::default()).await;
    let connector = std::sync::Arc::new(
        spica::client::Connector::new(common::target(server.addr, spica::target::Scheme::Http), None, Duration::from_secs(1)).unwrap(),
    );
    let workload = std::sync::Arc::new(spica::workload::Static::new(spica::workload::RequestSpec::get("/").unwrap()));
    let running = spica::engine::launch(config(100.0, 30), connector, workload).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let started = std::time::Instant::now();
    running.shared.cancel();
    let r = running.finish().await;
    assert!(r.interrupted);
    assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
    assert!(r.timeline.total_requests() < 300);
}

/// A generator that stops running for a while must say so. Here the single thread that
/// runs every connection is blocked for 400 ms in the middle of the run.
#[test]
fn a_starved_generator_marks_the_result_unreliable() {
    let server_rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let server = server_rt.block_on(demo(DemoConfig::default()));
    let addr = server.addr;
    let client_rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let r = client_rt.block_on(async move {
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(800)).await;
            std::thread::sleep(Duration::from_millis(400));
        });
        let mut c = config(200.0, 3);
        c.lag_limit = Duration::from_millis(5);
        run(addr, c).await
    });
    assert!(!r.health.reliable, "a 400 ms stall of the generator went unnoticed");
    assert!(r.health.reasons.iter().any(|m| m.contains("starved")), "{:?}", r.health.reasons);
    drop(server);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_healthy_generator_is_reported_reliable() {
    let server = demo(DemoConfig::default()).await;
    let mut c = config(100.0, 2);
    c.lag_limit = Duration::from_millis(1000);
    let r = run(server.addr, c).await;
    assert!(r.health.reliable, "{:?}", r.health.reasons);
    assert!(r.health.lag_idle.count() > 50);
}
