//! Accuracy against a known truth.
//!
//! The demo server delays response `n` by a programmed amount, so the latency
//! distribution a load tester should report is known. Each test prints a table
//! of the truth, the measurement and the error; run with `--nocapture` to see it.
//!
//! Stated error: a reported percentile is never below the programmed value (the
//! server's timer never fires early) and at most 1.6% plus 5 ms above it. The 5 ms
//! covers the server's 1 ms timer granularity, request handling on a debug build,
//! and scheduler noise on a shared machine; the 1.6% is twice the histogram's
//! own 0.78% bound.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::time::Duration;

use common::{config, run};
use spica::demo::{Delay, Demo, DemoConfig, Stall};
use spica::engine::{Mode, RunResult};
use tokio::net::TcpListener;

const SLACK_US: f64 = 5_000.0;
const REL: f64 = 0.016;

/// The two tests measure timing, so they must not run at the same time as each other.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn demo(cfg: DemoConfig) -> Demo {
    Demo::start(TcpListener::bind("127.0.0.1:0").await.unwrap(), cfg)
}

/// Run against a fresh server until the generator reports that it kept its schedule.
/// The accuracy claim is about reliable runs: on a machine that is too busy the tool says
/// so, and such a run proves nothing about accuracy, so it is repeated.
///
/// The only thing that can discard an attempt is `health.reliable`, which the generator computes from its own
/// timers (start lag and a timer canary) and never from the latencies it measured. A run whose percentiles
/// are wrong but whose generator was healthy is returned and fails the test. Every discarded attempt is printed
/// with the numbers it produced, so a discarded run cannot hide a wrong answer.
async fn measure(server: &DemoConfig, mut cfg: spica::engine::RunConfig) -> RunResult {
    cfg.lag_limit = Duration::from_millis(5);
    for attempt in 1..=4 {
        let demo = demo(server.clone()).await;
        let r = run(demo.addr, cfg.clone()).await;
        if r.health.reliable {
            return r;
        }
        println!(
            "attempt {attempt} DISCARDED: the generator reported itself unreliable ({}). Its measurement, not used: p50 {} p99 {} max {}",
            r.health.reasons.join("; "),
            spica::units::fmt_us(r.timeline.latency.quantile(0.5)),
            spica::units::fmt_us(r.timeline.latency.quantile(0.99)),
            spica::units::fmt_us(r.timeline.latency.max()),
        );
    }
    panic!("the machine was too busy for a reliable measurement in 4 attempts");
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn truth_quantile(sorted_us: &[f64], q: f64) -> f64 {
    let rank = ((q * sorted_us.len() as f64).ceil() as usize).clamp(1, sorted_us.len());
    sorted_us[rank - 1]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn percentiles_match_the_programmed_distribution() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let delay = Delay::parse("pattern:10ms*90,50ms*9,200ms*1").unwrap();
    let (rate, secs) = (250.0, 8);
    let r = measure(&DemoConfig { delay: delay.clone(), ..DemoConfig::default() }, config(rate, secs)).await;
    let n = r.timeline.total_requests();
    assert_eq!(n, 2000);
    assert_eq!(r.timeline.total_errors(), 0);

    let mut truth: Vec<f64> = (0..n).map(|i| delay.for_index(i).as_micros() as f64).collect();
    truth.sort_by(f64::total_cmp);
    println!("\n| percentile | programmed | measured | error |\n|---|---|---|---|");
    for (label, q) in [("p50", 0.50), ("p90.5", 0.905), ("p95", 0.95), ("p99.5", 0.995), ("max", 1.0)] {
        let want = truth_quantile(&truth, q);
        let got = r.timeline.latency.quantile(q) as f64;
        println!("| {label} | {:.1} ms | {:.1} ms | {:+.2} ms |", want / 1e3, got / 1e3, (got - want) / 1e3);
        assert!(got >= want, "{label}: measured {got} is below the programmed {want}");
        assert!(got <= want * (1.0 + REL) + SLACK_US, "{label}: measured {got}, programmed {want}");
    }
}

fn describe(label: &str, r: &RunResult) {
    let h = &r.timeline.latency;
    let slow = h.buckets().filter(|&(lo, _, _)| lo >= 500_000).map(|(_, _, c)| c).sum::<u64>();
    println!(
        "| {label} | {} | {:.1} ms | {:.1} ms | {:.1} ms | {} ({:.2}%) |",
        h.count(),
        h.quantile(0.5) as f64 / 1e3,
        h.quantile(0.99) as f64 / 1e3,
        h.max() as f64 / 1e3,
        slow,
        slow as f64 * 100.0 / h.count().max(1) as f64
    );
}

/// The same server and the same stall, measured both ways.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_loop_hides_a_stall_that_open_loop_shows() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let stall = Stall { at: ms(2000), length: ms(1000) };
    let cfg = DemoConfig { delay: Delay::Fixed(ms(2)), stall: Some(stall), ..DemoConfig::default() };

    let mut oc = config(400.0, 6);
    oc.connections = 32;
    let open = measure(&cfg, oc).await;

    let closed_server = demo(cfg).await;
    let mut cc = config(1.0, 6);
    cc.mode = Mode::Closed;
    cc.connections = 32;
    let closed = run(closed_server.addr, cc).await;

    println!("\n| measurement | responses | p50 | p99 | max | responses over 500 ms |\n|---|---|---|---|---|---|");
    describe("open loop, from due time", &open);
    describe("closed loop, from send", &closed);

    // Truth for open loop: 400/s for 6 s, and a response held until the stall ends
    // for everything that falls due in the 1 s window. Latency of a request due at t
    // in the window is (end of stall - t) + the 2 ms delay.
    let n = open.timeline.total_requests();
    assert_eq!(n, 2400);
    let mut truth: Vec<f64> = (0..n)
        .map(|i| {
            let due = i as f64 / 400.0;
            let held = if (2.0..3.0).contains(&due) { 3.0 - due } else { 0.0 };
            (held + 0.002) * 1e6
        })
        .collect();
    truth.sort_by(f64::total_cmp);
    // The stall starts at the server's first request, a few ms after the schedule did, and
    // the catch-up burst after it takes a moment: allow 60 ms on top of the stated error.
    for q in [0.95, 0.99, 0.995] {
        let want = truth_quantile(&truth, q);
        let got = open.timeline.latency.quantile(q) as f64;
        assert!((got - want).abs() <= want * REL + SLACK_US + 60_000.0, "open q{q}: measured {got}, truth {want}");
    }
    let open_slow: u64 = open.timeline.latency.buckets().filter(|&(lo, _, _)| lo >= 500_000).map(|(_, _, c)| c).sum();
    assert!((150..=250).contains(&open_slow), "about 200 of 2400 requests were due in the last half of the stall, got {open_slow}");

    // Closed loop: only the requests already in flight when the stall began (one per connection) see it.
    let closed_slow: u64 = closed.timeline.latency.buckets().filter(|&(lo, _, _)| lo >= 500_000).map(|(_, _, c)| c).sum();
    assert!(closed_slow <= 32, "closed loop can only be delayed on its {} connections, saw {closed_slow}", 32);
    assert!(closed.timeline.latency.quantile(0.99) < 100_000, "closed-loop p99 should look healthy");
    assert!(closed.timeline.latency.max() >= 900_000, "the stall is visible only as the maximum");
    assert!(open.timeline.latency.quantile(0.99) > 800_000, "open-loop p99 should show the stall");
}
