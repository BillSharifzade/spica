//! A local test server with programmed behaviour, for trying the tool and for
//! checking its accuracy against a known truth.
//!
//! The response time of the n-th request is a function of n, so the distribution
//! a load tester should report is known exactly. A stall holds back every
//! response that would otherwise finish inside a window, as a paused process
//! would.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Response, header};
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::units::parse_duration;

/// How long each response is delayed.
#[derive(Debug, Clone, PartialEq)]
pub enum Delay {
    Fixed(Duration),
    /// A repeating table, visited in a scrambled but fixed order, so that every cycle of
    /// `len` requests has exactly the stated distribution.
    Pattern {
        table: Vec<Duration>,
        stride: usize,
    },
    /// Evenly spread between two bounds, by a fixed hash of `n`.
    Uniform(Duration, Duration),
}

impl Delay {
    /// Parse `fixed:5ms`, `uniform:1ms..10ms` or `pattern:2ms*90,20ms*9,100ms*1`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let (kind, args) = spec.split_once(':').ok_or("delay looks like fixed:5ms, uniform:1ms..9ms or pattern:2ms*90,20ms*10")?;
        match kind.trim() {
            "fixed" => Ok(Delay::Fixed(parse_duration(args)?)),
            "uniform" => {
                let (a, b) = args.split_once("..").ok_or("uniform looks like uniform:1ms..9ms")?;
                let (a, b) = (parse_duration(a)?, parse_duration(b)?);
                if a > b {
                    return Err("uniform lower bound is above the upper bound".into());
                }
                Ok(Delay::Uniform(a, b))
            }
            "pattern" => {
                let mut table = Vec::new();
                for part in args.split(',') {
                    let (d, n) = part.split_once('*').ok_or("pattern entries look like 2ms*90")?;
                    let n: usize = n.trim().parse().map_err(|_| "bad repeat count in pattern")?;
                    if n == 0 || table.len() + n > 100_000 {
                        return Err("pattern repeat counts must be 1 or more and sum to at most 100000".into());
                    }
                    let d = parse_duration(d)?;
                    table.extend(std::iter::repeat_n(d, n));
                }
                let stride = scramble_stride(table.len());
                Ok(Delay::Pattern { table, stride })
            }
            other => Err(format!("unknown delay kind {other:?}")),
        }
    }

    /// The delay of request number `n`.
    #[must_use]
    pub fn for_index(&self, n: u64) -> Duration {
        match self {
            Delay::Fixed(d) => *d,
            Delay::Pattern { table, stride } => {
                let len = table.len().max(1) as u64;
                table.get(((n % len) * *stride as u64 % len) as usize).copied().unwrap_or_default()
            }
            Delay::Uniform(a, b) => {
                let frac = (splitmix(n) >> 11) as f64 / (1u64 << 53) as f64;
                *a + b.saturating_sub(*a).mul_f64(frac)
            }
        }
    }
}

/// A step coprime to `len`, near 0.618 of it, so that `i * stride % len` visits every slot once.
fn scramble_stride(len: usize) -> usize {
    let mut s = (len * 618 / 1000).max(1);
    while gcd(s, len) != 1 {
        s += 1;
    }
    s
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// A window, measured from the first request, in which no response completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stall {
    pub at: Duration,
    pub length: Duration,
}

impl Stall {
    /// Parse `at=2s,for=1s`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let (mut at, mut length) = (None, None);
        for part in spec.split(',') {
            let (k, v) = part.split_once('=').ok_or("stall looks like at=2s,for=1s")?;
            match k.trim() {
                "at" => at = Some(parse_duration(v)?),
                "for" => length = Some(parse_duration(v)?),
                other => return Err(format!("unknown stall argument {other:?}")),
            }
        }
        Ok(Self { at: at.ok_or("stall needs at=")?, length: length.ok_or("stall needs for=")? })
    }
}

/// Behaviour of the demo server.
#[derive(Debug, Clone)]
pub struct DemoConfig {
    pub delay: Delay,
    pub stall: Option<Stall>,
    pub body_bytes: usize,
    /// Speak HTTP/2 over plain TCP (prior knowledge) instead of HTTP/1.1.
    pub http2: bool,
}

impl Default for DemoConfig {
    fn default() -> Self {
        Self { delay: Delay::Fixed(Duration::ZERO), stall: None, body_bytes: 2, http2: false }
    }
}

struct State {
    cfg: DemoConfig,
    body: Bytes,
    counter: AtomicU64,
    first: std::sync::OnceLock<Instant>,
}

impl State {
    /// The moment this request's response should complete.
    fn finish_time(&self, arrival: Instant) -> Instant {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        let start = *self.first.get_or_init(|| arrival);
        let mut finish = arrival + self.cfg.delay.for_index(n);
        if let Some(st) = self.cfg.stall {
            let (from, to) = (start + st.at, start + st.at + st.length);
            if finish >= from && finish < to {
                finish = to;
            }
        }
        finish
    }
}

/// A running demo server. Dropping it stops the server and closes its connections.
#[derive(Debug)]
pub struct Demo {
    pub addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Demo {
    /// Serve on `listener` until dropped.
    #[must_use]
    pub fn start(listener: TcpListener, cfg: DemoConfig) -> Self {
        let addr = listener.local_addr().unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)));
        let task = tokio::spawn(accept_loop(listener, cfg));
        Self { addr, task }
    }

    /// Wait until the server stops (it only stops if the listener fails or the task is cancelled).
    pub async fn run_forever(&mut self) {
        let _ = (&mut self.task).await;
    }
}

impl Drop for Demo {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn accept_loop(listener: TcpListener, cfg: DemoConfig) {
    let state = Arc::new(State {
        body: Bytes::from(vec![b'x'; cfg.body_bytes]),
        cfg,
        counter: AtomicU64::new(0),
        first: std::sync::OnceLock::new(),
    });
    let mut conns = JoinSet::new();
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        let _ = stream.set_nodelay(true);
        let state = state.clone();
        conns.spawn(async move {
            let io = TokioIo::new(stream);
            let http2 = state.cfg.http2;
            let svc = service_fn(move |_req| {
                let state = state.clone();
                async move {
                    let finish = state.finish_time(Instant::now());
                    if finish > Instant::now() {
                        tokio::time::sleep_until(finish.into()).await;
                    }
                    let resp = Response::builder()
                        .header(header::CONTENT_TYPE, "text/plain")
                        .body(Full::new(state.body.clone()))
                        .unwrap_or_default();
                    Ok::<_, Infallible>(resp)
                }
            });
            if http2 {
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(io, svc).await;
            } else {
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).await;
            }
        });
        while conns.try_join_next().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_has_the_stated_distribution() {
        let d = Delay::parse("pattern:2ms*90,20ms*9,100ms*1").unwrap();
        let mut counts = std::collections::HashMap::new();
        for n in 0..1000 {
            *counts.entry(d.for_index(n)).or_insert(0u32) += 1;
        }
        assert_eq!(counts[&Duration::from_millis(2)], 900);
        assert_eq!(counts[&Duration::from_millis(20)], 90);
        assert_eq!(counts[&Duration::from_millis(100)], 10);
    }

    #[test]
    fn parses_and_rejects() {
        assert_eq!(Delay::parse("fixed:5ms").unwrap(), Delay::Fixed(Duration::from_millis(5)));
        let u = Delay::parse("uniform:1ms..3ms").unwrap();
        for n in 0..1000 {
            let d = u.for_index(n);
            assert!(d >= Duration::from_millis(1) && d <= Duration::from_millis(3));
        }
        for bad in ["", "fixed", "fixed:5", "uniform:3ms..1ms", "pattern:2ms", "pattern:2ms*0", "wobble:1ms"] {
            assert!(Delay::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(Stall::parse("at=2s,for=500ms").unwrap(), Stall { at: Duration::from_secs(2), length: Duration::from_millis(500) });
        assert!(Stall::parse("at=2s").is_err());
    }

    #[test]
    fn stall_holds_back_responses_that_would_finish_inside_it() {
        let state = State {
            cfg: DemoConfig { stall: Some(Stall { at: Duration::from_secs(1), length: Duration::from_secs(2) }), ..DemoConfig::default() },
            body: Bytes::new(),
            counter: AtomicU64::new(0),
            first: std::sync::OnceLock::new(),
        };
        let t0 = Instant::now();
        assert_eq!(state.finish_time(t0), t0);
        let inside = t0 + Duration::from_millis(1500);
        assert_eq!(state.finish_time(inside), t0 + Duration::from_secs(3));
        let after = t0 + Duration::from_secs(4);
        assert_eq!(state.finish_time(after), after);
    }
}
