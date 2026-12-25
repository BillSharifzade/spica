//! The load generator.
//!
//! **Open loop.** A pacer thread releases one semaphore permit for every
//! request that has become due, according to the [`Shape`]. Each worker (one per
//! connection, or per HTTP/2 stream slot) takes a permit, then claims the next
//! sequence number `n` and sends it. The due time of request `n` is a pure
//! function of `n`, so latency is measured from `start + shape.due_time(n)`
//! whenever the request really left: if the server stalls and every worker is
//! stuck, the requests that fell due meanwhile keep their original due times and
//! show the stall in full. Nothing is queued per request; the backlog is two
//! counters.
//!
//! **Closed loop.** Each worker sends the next request as soon as the previous
//! one ends and measures from the send. It cannot see a stall that it takes part
//! in.
//!
//! The engine also watches itself: how late requests start when a worker was
//! idle, and how late a 1 ms timer fires on the runtime. See [`Health`].

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Semaphore, TryAcquireError, watch};
use tokio::task::JoinSet;

use crate::client::{Connector, H2Group, OneShot, Proto, Slot, Version};
use crate::hist::Histogram;
use crate::shape::Shape;
use crate::stats::{Outcome, Sample, StartKind, Timeline};
use crate::sys;
use crate::workload::{RequestContext, SetupClient, Workload, WorkloadError};

const BATCH: usize = 64;
const MAX_WORKERS: usize = 8192;

/// How requests are scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Requests leave on a schedule; latency counts from when each was due.
    Open,
    /// Each connection sends the next request when the last one ends.
    Closed,
}

impl Mode {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Mode::Open => "open-loop",
            Mode::Closed => "closed-loop",
        }
    }
}

/// Settings for one run.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub mode: Mode,
    /// The schedule. In closed-loop mode only its duration is used.
    pub shape: Shape,
    /// TCP connections.
    pub connections: usize,
    /// Concurrent requests per connection (HTTP/2 only; HTTP/1.1 always uses 1).
    pub streams: usize,
    pub proto: Proto,
    /// Per-request limit, from the moment the request is sent.
    pub timeout: Duration,
    pub connect_timeout: Duration,
    /// How long to keep working off a backlog after the schedule ends.
    pub drain: Duration,
    /// Generator lag above this (99th percentile) marks the result unreliable.
    pub lag_limit: Duration,
}

impl RunConfig {
    pub fn validate(&self) -> Result<(), RunError> {
        let bad = |m: &str| Err(RunError::Config(m.to_string()));
        if self.connections == 0 {
            return bad("connections must be at least 1");
        }
        if self.streams == 0 {
            return bad("streams must be at least 1");
        }
        if self.connections.saturating_mul(self.streams) > MAX_WORKERS {
            return bad("connections times streams may not exceed 8192");
        }
        if self.timeout.is_zero() || self.connect_timeout.is_zero() {
            return bad("timeouts must be above zero");
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("{0}")]
    Config(String),
    #[error("workload setup failed: {0}")]
    Setup(#[from] WorkloadError),
}

/// Where a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Running = 0,
    /// The schedule has ended; leftover and in-flight requests are finishing.
    Draining = 1,
    Finished = 2,
}

/// State shared between the workers, the pacer and whatever is watching the run.
#[derive(Debug)]
pub struct Shared {
    pub mode: Mode,
    pub shape: Shape,
    pub total: u64,
    pub version: Version,
    pub connections: usize,
    pub streams: usize,
    pub lag_limit: Duration,
    pub t0: Instant,
    /// Width of one timeline interval.
    pub width: Duration,
    intervals: usize,
    pub timeline: Mutex<Timeline>,
    pub in_flight: AtomicU64,
    /// Requests that have fallen due.
    pub released: AtomicU64,
    /// Requests a worker has taken.
    pub claimed: AtomicU64,
    pub max_backlog: AtomicU64,
    phase: AtomicU8,
    stop: AtomicBool,
    cancel: watch::Sender<bool>,
    canary: Mutex<Histogram>,
}

impl Shared {
    #[must_use]
    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Relaxed) {
            0 => Phase::Running,
            1 => Phase::Draining,
            _ => Phase::Finished,
        }
    }

    fn set_phase(&self, p: Phase) {
        self.phase.store(p as u8, Ordering::Relaxed);
    }

    /// Ask the run to stop as soon as possible. Requests in flight are abandoned.
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    #[must_use]
    pub fn cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    fn flush(&self, local: &mut Vec<Sample>) {
        if local.is_empty() {
            return;
        }
        if let Ok(mut t) = self.timeline.lock() {
            for s in local.iter() {
                t.record(s);
            }
        }
        local.clear();
    }

    /// Interval index of the moment `at`.
    fn interval_at(&self, at: Instant) -> u32 {
        let i = at.saturating_duration_since(self.t0).as_millis() / self.width.as_millis().max(1);
        u32::try_from(i.min(self.intervals.saturating_sub(1) as u128)).unwrap_or(0)
    }
}

/// Measurements of the generator itself, and the verdict on them.
#[derive(Debug, Clone)]
pub struct Health {
    /// Start delay of requests that found an idle worker (microseconds).
    pub lag_idle: Histogram,
    /// Start delay of requests that found every worker busy (microseconds).
    pub lag_busy: Histogram,
    /// How far a 1 ms runtime timer overshot, weighted by time (microseconds).
    pub timer_overshoot: Histogram,
    pub max_backlog: u64,
    pub cpu_seconds: Option<f64>,
    pub peak_rss_kib: Option<u64>,
    pub worker_threads: usize,
    /// False when the generator could not keep its own schedule.
    pub reliable: bool,
    /// Why the result is unreliable.
    pub reasons: Vec<String>,
    /// Conditions worth knowing about that do not invalidate the result.
    pub notes: Vec<String>,
}

/// Everything a finished run produced.
#[derive(Debug)]
pub struct RunResult {
    pub mode: Mode,
    pub version: Version,
    pub connections: usize,
    pub streams: usize,
    pub shape: Shape,
    pub timeline: Timeline,
    pub health: Health,
    /// Seconds from the start of the schedule to the last response.
    pub elapsed: Duration,
    pub interrupted: bool,
}

/// A run in progress.
#[derive(Debug)]
pub struct Running {
    pub shared: Arc<Shared>,
    handle: tokio::task::JoinHandle<RunResult>,
}

impl Running {
    /// Wait for the run to end.
    pub async fn finish(self) -> RunResult {
        match self.handle.await {
            Ok(r) => r,
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }
}

struct Ctx<W> {
    shared: Arc<Shared>,
    workload: Arc<W>,
    permits: Semaphore,
    timeout: Duration,
    schedule_end: Instant,
}

/// Connect, run the workload's setup and start the schedule.
pub async fn launch<W: Workload>(cfg: RunConfig, connector: Arc<Connector>, workload: Arc<W>) -> Result<Running, RunError> {
    cfg.validate()?;
    let (version, probe) = connector.choose_version(cfg.proto).await;
    let setup = SetupClient { inner: OneShot { connector: connector.clone(), version, timeout: cfg.timeout } };
    workload.setup(&setup).await?;

    let streams = if version == Version::Http2 { cfg.streams } else { 1 };
    let slots = open_slots(&connector, version, cfg.connections, streams, probe).await;
    let workers = slots.len();

    let total = cfg.shape.total_requests();
    let t0 = Instant::now();
    let (cancel, _) = watch::channel(false);
    let timeline = Timeline::new(cfg.shape.duration());
    let shared = Arc::new(Shared {
        mode: cfg.mode,
        shape: cfg.shape.clone(),
        total,
        version,
        connections: cfg.connections,
        streams,
        lag_limit: cfg.lag_limit,
        t0,
        width: timeline.width(),
        intervals: timeline.len(),
        timeline: Mutex::new(timeline),
        in_flight: AtomicU64::new(0),
        released: AtomicU64::new(0),
        claimed: AtomicU64::new(0),
        max_backlog: AtomicU64::new(0),
        phase: AtomicU8::new(Phase::Running as u8),
        stop: AtomicBool::new(false),
        cancel,
        canary: Mutex::new(Histogram::new()),
    });
    let ctx = Arc::new(Ctx {
        shared: shared.clone(),
        workload,
        permits: Semaphore::new(0),
        timeout: cfg.timeout,
        schedule_end: t0 + cfg.shape.duration(),
    });
    let handle = tokio::spawn(supervise(cfg, ctx, slots, workers, sys::cpu_time()));
    Ok(Running { shared, handle })
}

async fn open_slots(
    connector: &Arc<Connector>,
    version: Version,
    connections: usize,
    streams: usize,
    mut probe: Option<crate::client::Conn>,
) -> Vec<Slot> {
    // Connect in parallel but in bounded waves, so a large run does not look like a SYN flood.
    const WAVE: usize = 128;
    let mut conns: Vec<Option<crate::client::Conn>> = Vec::with_capacity(connections);
    let mut remaining = connections;
    while remaining > 0 {
        let wave = remaining.min(WAVE);
        let mut set = JoinSet::new();
        for i in 0..wave {
            let c = connector.clone();
            let pre = if conns.is_empty() && i == 0 { probe.take() } else { None };
            set.spawn(async move {
                match pre {
                    Some(conn) => (i, Some(conn)),
                    None => (i, c.connect(version).await.ok()),
                }
            });
        }
        let mut got: Vec<(usize, Option<crate::client::Conn>)> = Vec::with_capacity(wave);
        while let Some(Ok(r)) = set.join_next().await {
            got.push(r);
        }
        got.sort_by_key(|(i, _)| *i);
        let before = conns.len();
        conns.extend(got.into_iter().map(|(_, c)| c));
        // A task that panicked would leave a gap; fill it so the count stays right.
        conns.resize_with(before + wave, || None);
        remaining -= wave;
    }
    let mut slots = Vec::with_capacity(connections * streams);
    for conn in conns {
        match version {
            Version::Http1 => slots.push(Slot::http1(connector.clone(), conn)),
            Version::Http2 => {
                let group = H2Group::new(conn);
                for _ in 0..streams {
                    slots.push(Slot::http2(connector.clone(), group.clone()));
                }
            }
        }
    }
    slots
}

async fn supervise<W: Workload>(
    cfg: RunConfig,
    ctx: Arc<Ctx<W>>,
    slots: Vec<Slot>,
    workers: usize,
    cpu_start: Option<Duration>,
) -> RunResult {
    let shared = ctx.shared.clone();
    let canary = tokio::spawn(canary(shared.clone()));
    let mut set = JoinSet::new();
    let mut pacer = None;
    match cfg.mode {
        Mode::Open => {
            let (c, s) = (ctx.clone(), shared.clone());
            let poison = workers;
            pacer = std::thread::Builder::new().name("spica-pacer".into()).spawn(move || pace(&s, &c.permits, poison)).ok();
            for (id, slot) in slots.into_iter().enumerate() {
                set.spawn(open_worker(id, ctx.clone(), slot));
            }
        }
        Mode::Closed => {
            for (id, slot) in slots.into_iter().enumerate() {
                set.spawn(closed_worker(id, ctx.clone(), slot));
            }
        }
    }

    let mut cancel_rx = shared.cancel.subscribe();
    let drain_at = ctx.schedule_end + cfg.drain;
    let mut interrupted = false;
    let mut forced = false;
    loop {
        tokio::select! {
            joined = set.join_next() => {
                if joined.is_none() { break; }
            }
            _ = tokio::time::sleep_until(ctx.schedule_end.into()), if shared.phase() == Phase::Running => {
                shared.set_phase(Phase::Draining);
            }
            _ = tokio::time::sleep_until(drain_at.into()), if !forced && cfg.mode == Mode::Open => {
                forced = true;
                shared.stop.store(true, Ordering::Relaxed);
                ctx.permits.add_permits(workers);
            }
            _ = cancel_rx.wait_for(|c| *c), if !interrupted => {
                interrupted = true;
                shared.stop.store(true, Ordering::Relaxed);
                ctx.permits.add_permits(workers);
            }
        }
    }
    let end = Instant::now();
    shared.stop.store(true, Ordering::Relaxed);
    ctx.permits.add_permits(workers);
    if let Some(p) = pacer {
        // The pacer has already returned or sees `stop` within a moment; a join error only means it panicked.
        let _ = tokio::task::spawn_blocking(move || p.join()).await;
    }
    canary.abort();
    shared.set_phase(Phase::Finished);

    let mut timeline = match shared.timeline.lock() {
        Ok(mut t) => std::mem::replace(&mut *t, Timeline::new(Duration::from_secs(1))),
        Err(poisoned) => std::mem::replace(&mut *poisoned.into_inner(), Timeline::new(Duration::from_secs(1))),
    };
    if cfg.mode == Mode::Open {
        let claimed = shared.claimed.load(Ordering::Relaxed).min(shared.total);
        // After an interrupt, only requests that had fallen due by then count as unsent.
        let due = if interrupted {
            ((shared.shape.cumulative_at(end.saturating_duration_since(shared.t0)) - 1e-9).ceil().max(0.0) as u64).min(shared.total)
        } else {
            shared.total
        };
        record_unsent(&mut timeline, &shared.shape, claimed, due, end.saturating_duration_since(shared.t0));
    }
    let elapsed = end.saturating_duration_since(shared.t0);
    let overshoot = shared.canary.lock().map(|h| h.clone()).unwrap_or_default();
    let cpu = match (cpu_start, sys::cpu_time()) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a).as_secs_f64()),
        _ => None,
    };
    let threads = tokio::runtime::Handle::current().metrics().num_workers();
    let health = assess(&cfg, &timeline, overshoot, shared.max_backlog.load(Ordering::Relaxed), cpu, threads, elapsed);
    RunResult {
        mode: cfg.mode,
        version: shared.version,
        connections: shared.connections,
        streams: shared.streams,
        shape: shared.shape.clone(),
        timeline,
        health,
        elapsed,
        interrupted,
    }
}

/// Count requests that were due but never claimed, per interval, as `unsent`. Each had waited at least from
/// the due time of the last request of its interval until `ended_at`, and is recorded with that wait.
fn record_unsent(timeline: &mut Timeline, shape: &Shape, claimed: u64, total: u64, ended_at: Duration) {
    if claimed >= total {
        return;
    }
    let width = timeline.width();
    let len = timeline.len();
    let due_before = |i: usize| -> u64 {
        if i >= len {
            return total;
        }
        let t = width * u32::try_from(i).unwrap_or(u32::MAX);
        (shape.cumulative_at(t) - 1e-9).ceil().max(0.0).min(total as f64) as u64
    };
    for i in 0..len {
        let lo = due_before(i).max(claimed);
        let hi = if i + 1 == len { total } else { due_before(i + 1) };
        let n = hi.saturating_sub(lo);
        let waited = ended_at.saturating_sub(shape.due_time(hi.saturating_sub(1)));
        timeline.record_unsent(i, n, micros(waited));
    }
}

/// Releases a permit for every request that falls due. Runs on its own thread so
/// that async scheduling delays cannot delay the schedule itself.
fn pace(shared: &Shared, permits: &Semaphore, poison: usize) {
    let total = shared.total;
    let mut released = 0u64;
    while released < total && !shared.stop.load(Ordering::Relaxed) {
        let now = shared.t0.elapsed();
        let due = ((shared.shape.cumulative_at(now) + 1e-9).floor() as u64 + 1).min(total);
        if due > released {
            permits.add_permits(usize::try_from(due - released).unwrap_or(usize::MAX >> 4));
            released = due;
            shared.released.store(released, Ordering::Relaxed);
        }
        let backlog = released.saturating_sub(shared.claimed.load(Ordering::Relaxed));
        shared.max_backlog.fetch_max(backlog, Ordering::Relaxed);
        if released >= total {
            break;
        }
        let next = shared.t0 + shared.shape.due_time(released);
        let wait = next.saturating_duration_since(Instant::now());
        if wait > Duration::from_micros(400) {
            std::thread::sleep((wait - Duration::from_micros(250)).min(Duration::from_millis(20)));
        } else {
            std::thread::yield_now();
        }
    }
    // Wake every parked worker so it can see that nothing more is coming.
    permits.add_permits(poison);
}

async fn open_worker<W: Workload>(id: usize, ctx: Arc<Ctx<W>>, mut slot: Slot) {
    let shared = &ctx.shared;
    let mut cancel = shared.cancel.subscribe();
    let mut local: Vec<Sample> = Vec::with_capacity(BATCH);
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        let kind = match ctx.permits.try_acquire() {
            Ok(p) => {
                p.forget();
                StartKind::Busy
            }
            Err(TryAcquireError::NoPermits) => {
                shared.flush(&mut local);
                tokio::select! {
                    p = ctx.permits.acquire() => match p {
                        Ok(p) => { p.forget(); StartKind::Idle }
                        Err(_) => break,
                    },
                    _ = cancel.wait_for(|c| *c) => break,
                }
            }
            Err(TryAcquireError::Closed) => break,
        };
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        let n = shared.claimed.fetch_add(1, Ordering::Relaxed);
        if n >= shared.total {
            break;
        }
        let due = shared.t0 + shared.shape.due_time(n);
        let spec = ctx.workload.request(&RequestContext { seq: n, worker: id });
        let started = Instant::now();
        shared.in_flight.fetch_add(1, Ordering::Relaxed);
        let exchange = tokio::select! {
            ex = slot.exchange(&*ctx.workload, &spec, started + ctx.timeout) => Some(ex),
            _ = cancel.wait_for(|c| *c) => None,
        };
        shared.in_flight.fetch_sub(1, Ordering::Relaxed);
        let Some(ex) = exchange else { break };
        let end = Instant::now();
        local.push(Sample {
            interval: shared.interval_at(due),
            done_interval: shared.interval_at(end),
            outcome: ex.outcome,
            latency_us: micros(end.saturating_duration_since(due)),
            start_delay_us: micros(started.saturating_duration_since(due)),
            start_kind: kind,
            bytes: ex.bytes,
        });
        if local.len() >= BATCH {
            shared.flush(&mut local);
        }
    }
    shared.flush(&mut local);
}

async fn closed_worker<W: Workload>(id: usize, ctx: Arc<Ctx<W>>, mut slot: Slot) {
    let shared = &ctx.shared;
    let mut cancel = shared.cancel.subscribe();
    let mut local: Vec<Sample> = Vec::with_capacity(BATCH);
    loop {
        let started = Instant::now();
        if started >= ctx.schedule_end || shared.stop.load(Ordering::Relaxed) {
            break;
        }
        let n = shared.claimed.fetch_add(1, Ordering::Relaxed);
        let spec = ctx.workload.request(&RequestContext { seq: n, worker: id });
        shared.in_flight.fetch_add(1, Ordering::Relaxed);
        let exchange = tokio::select! {
            ex = slot.exchange(&*ctx.workload, &spec, started + ctx.timeout) => Some(ex),
            _ = cancel.wait_for(|c| *c) => None,
        };
        shared.in_flight.fetch_sub(1, Ordering::Relaxed);
        let Some(ex) = exchange else { break };
        let end = Instant::now();
        local.push(Sample {
            interval: shared.interval_at(started),
            done_interval: shared.interval_at(end),
            outcome: ex.outcome,
            latency_us: micros(end.saturating_duration_since(started)),
            start_delay_us: 0,
            start_kind: StartKind::None,
            bytes: ex.bytes,
        });
        if local.len() >= BATCH || end.saturating_duration_since(started) > Duration::from_millis(50) {
            shared.flush(&mut local);
        }
    }
    shared.flush(&mut local);
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// Measures how late the runtime fires a 1 ms timer. Each sample is weighted by
/// the number of 1 ms ticks it stood for, so one long stall counts for the time
/// it lasted, not as a single sample.
async fn canary(shared: Arc<Shared>) {
    const TICK: Duration = Duration::from_millis(1);
    loop {
        let t = Instant::now();
        tokio::time::sleep(TICK).await;
        let elapsed = t.elapsed();
        let over = elapsed.saturating_sub(TICK);
        let weight = (elapsed.as_millis() as u64).max(1);
        if let Ok(mut h) = shared.canary.lock() {
            h.record_n(micros(over), weight);
        }
    }
}

fn assess(
    cfg: &RunConfig,
    timeline: &Timeline,
    overshoot: Histogram,
    max_backlog: u64,
    cpu: Option<f64>,
    threads: usize,
    elapsed: Duration,
) -> Health {
    let limit_us = micros(cfg.lag_limit);
    let mut reasons = Vec::new();
    let mut notes = Vec::new();
    if cfg.mode == Mode::Open {
        if timeline.lag_idle.count() >= 20 && timeline.lag_idle.quantile(0.99) > limit_us {
            reasons.push(format!(
                "requests that found an idle connection still started {} late at p99 (limit {}): the generator could not keep its schedule",
                crate::units::fmt_us(timeline.lag_idle.quantile(0.99)),
                crate::units::fmt_us(limit_us),
            ));
        }
        if !overshoot.is_empty() && overshoot.quantile(0.99) > limit_us {
            reasons.push(format!(
                "the async runtime fired a 1ms timer {} late at p99 by time (limit {}): the generator was starved of CPU",
                crate::units::fmt_us(overshoot.quantile(0.99)),
                crate::units::fmt_us(limit_us),
            ));
        }
        let total = timeline.total_requests().max(1);
        let busy = timeline.lag_busy.count();
        if busy * 2 > total && timeline.lag_busy.quantile(0.5) > 1_000 {
            notes.push(format!(
                "half the requests started over {} after they were due because every connection was busy; the server, or --connections, is the limit",
                crate::units::fmt_us(timeline.lag_busy.quantile(0.5)),
            ));
        }
        let unsent = timeline.outcomes.get(Outcome::Unsent.index()).copied().unwrap_or(0);
        if unsent > 0 {
            notes.push(format!("{unsent} requests were due but never sent before the run ended"));
        }
    }
    if let Some(cpu) = cpu
        && elapsed.as_secs_f64() > 1.0
        && threads > 0
        && cpu / (elapsed.as_secs_f64() * threads as f64) > 0.9
    {
        notes.push("generator CPU use is close to its thread count; add --threads or lower the rate".to_string());
    }
    Health {
        lag_idle: timeline.lag_idle.clone(),
        lag_busy: timeline.lag_busy.clone(),
        timer_overshoot: overshoot,
        max_backlog,
        cpu_seconds: cpu,
        peak_rss_kib: sys::peak_rss_kib(),
        worker_threads: threads,
        reliable: reasons.is_empty(),
        reasons,
        notes,
    }
}
