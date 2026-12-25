//! What the run records: one outcome per request, latency histograms per time
//! interval, and the generator's own lag.

use std::time::Duration;

use serde::Serialize;

use crate::hist::Histogram;

/// How a request ended. Only [`Outcome::Ok`] counts as success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// A complete response that the workload accepted (status below 400 by default).
    Ok,
    /// A complete response with a 4xx status.
    Status4xx,
    /// A complete response with a 5xx status.
    Status5xx,
    /// A complete response with a status below 400 that the workload rejected.
    CheckFailed,
    /// The connection attempt was refused.
    ConnectRefused,
    /// The connection attempt did not finish in time.
    ConnectTimeout,
    /// The connection attempt failed some other way (no route, too many open files).
    ConnectError,
    /// The TLS handshake failed.
    Tls,
    /// The peer reset the connection.
    Reset,
    /// The peer closed the connection before a complete response arrived.
    EarlyClose,
    /// The peer sent bytes that are not valid HTTP.
    Malformed,
    /// No response head arrived before the request timeout.
    Timeout,
    /// The head arrived but the body did not finish before the request timeout.
    SlowBody,
    /// An HTTP/2 stream or connection error (RST_STREAM, GOAWAY, protocol error).
    Http2,
    /// The request was due but never sent because the run ended first.
    Unsent,
    /// Any other failure.
    Other,
}

impl Outcome {
    pub const ALL: [Outcome; 16] = [
        Outcome::Ok,
        Outcome::Status4xx,
        Outcome::Status5xx,
        Outcome::CheckFailed,
        Outcome::ConnectRefused,
        Outcome::ConnectTimeout,
        Outcome::ConnectError,
        Outcome::Tls,
        Outcome::Reset,
        Outcome::EarlyClose,
        Outcome::Malformed,
        Outcome::Timeout,
        Outcome::SlowBody,
        Outcome::Http2,
        Outcome::Unsent,
        Outcome::Other,
    ];
    pub const COUNT: usize = Self::ALL.len();

    #[must_use]
    pub fn index(self) -> usize {
        self as usize
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Status4xx => "status_4xx",
            Outcome::Status5xx => "status_5xx",
            Outcome::CheckFailed => "check_failed",
            Outcome::ConnectRefused => "connect_refused",
            Outcome::ConnectTimeout => "connect_timeout",
            Outcome::ConnectError => "connect_error",
            Outcome::Tls => "tls_error",
            Outcome::Reset => "reset",
            Outcome::EarlyClose => "early_close",
            Outcome::Malformed => "malformed",
            Outcome::Timeout => "timeout",
            Outcome::SlowBody => "slow_body",
            Outcome::Http2 => "http2_error",
            Outcome::Unsent => "unsent",
            Outcome::Other => "other",
        }
    }

    /// One line saying what the class means, for the report.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Outcome::Ok => "complete response, accepted",
            Outcome::Status4xx => "complete response, status 4xx",
            Outcome::Status5xx => "complete response, status 5xx",
            Outcome::CheckFailed => "complete response rejected by the workload check",
            Outcome::ConnectRefused => "connection refused",
            Outcome::ConnectTimeout => "connection attempt timed out",
            Outcome::ConnectError => "connection attempt failed",
            Outcome::Tls => "TLS handshake failed",
            Outcome::Reset => "connection reset by peer",
            Outcome::EarlyClose => "connection closed before the response was complete",
            Outcome::Malformed => "response was not valid HTTP",
            Outcome::Timeout => "no response head before the request timeout",
            Outcome::SlowBody => "response body not finished before the request timeout",
            Outcome::Http2 => "HTTP/2 stream or connection error",
            Outcome::Unsent => "due, but the run ended before it could be sent",
            Outcome::Other => "other failure",
        }
    }

    #[must_use]
    pub fn is_ok(self) -> bool {
        self == Outcome::Ok
    }

    /// True when a complete response was received, so a latency exists.
    #[must_use]
    pub fn has_response(self) -> bool {
        matches!(self, Outcome::Ok | Outcome::Status4xx | Outcome::Status5xx | Outcome::CheckFailed)
    }

    /// True when the request was given up on while the server had not answered. Its true latency is
    /// unknown but at least the time it waited, so it is recorded as a lower bound rather than dropped.
    #[must_use]
    pub fn gives_up(self) -> bool {
        matches!(self, Outcome::Timeout | Outcome::SlowBody | Outcome::ConnectTimeout | Outcome::Unsent)
    }
}

/// Whether a request started late because the generator was slow, or because
/// every connection was busy waiting for the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartKind {
    /// A worker was idle and had to be woken: any delay is the generator's own.
    Idle,
    /// No worker was idle: the request queued behind in-flight ones.
    Busy,
    /// Closed-loop: there is no schedule to be late for.
    None,
}

/// One finished request, as handed to the shared timeline.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    /// Interval of the moment the request was due.
    pub interval: u32,
    /// Interval in which the request finished.
    pub done_interval: u32,
    pub outcome: Outcome,
    /// Microseconds from due (open loop) or send (closed loop) to the end of the
    /// body, or to the moment the request was given up on. Meaningful when
    /// `outcome.has_response()` or `outcome.gives_up()`.
    pub latency_us: u64,
    pub start_delay_us: u64,
    pub start_kind: StartKind,
    pub bytes: u64,
}

/// Everything recorded for one time interval.
#[derive(Clone, Debug)]
pub struct Interval {
    /// Latencies of requests due in this interval that got a complete response, plus the waiting time of
    /// those given up on (each is "at least this long").
    pub latency: Histogram,
    /// Requests due in this interval, by outcome.
    pub outcomes: [u64; Outcome::COUNT],
}

impl Interval {
    fn new() -> Self {
        Self { latency: Histogram::new(), outcomes: [0; Outcome::COUNT] }
    }

    #[must_use]
    pub fn total(&self) -> u64 {
        self.outcomes.iter().sum()
    }

    #[must_use]
    pub fn errors(&self) -> u64 {
        self.total() - self.outcomes.first().copied().unwrap_or(0)
    }

    pub fn merge(&mut self, other: &Interval) {
        self.latency.merge(&other.latency);
        for (a, b) in self.outcomes.iter_mut().zip(other.outcomes.iter()) {
            *a += *b;
        }
    }
}

/// Maximum number of intervals kept, however long the run is.
pub const MAX_INTERVALS: usize = 120;

/// Pick the interval width so that a run of `duration` has at most
/// [`MAX_INTERVALS`] intervals, using round numbers.
#[must_use]
pub fn interval_width(duration: Duration) -> Duration {
    const NICE_MS: [u64; 17] =
        [50, 100, 200, 250, 500, 1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000, 300_000, 600_000, 1_800_000, 3_600_000];
    let needed = duration.as_millis() as u64 / MAX_INTERVALS as u64 + 1;
    let ms = NICE_MS.iter().copied().find(|&w| w >= needed).unwrap_or(3_600_000);
    Duration::from_millis(ms)
}

/// A latency that may be only a lower bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounded {
    pub us: u64,
    /// True when requests that were given up on could push the true value higher.
    pub lower_bound: bool,
}

/// The quantile of `latency` (which includes the values of `given_up`), flagged as a lower bound when
/// a request given up on lies at or below it: that request's true latency is larger than recorded, so
/// the true quantile may be larger too.
#[must_use]
pub fn bounded_quantile(latency: &Histogram, given_up: &Histogram, q: f64) -> Bounded {
    let us = latency.quantile(q);
    Bounded { us, lower_bound: given_up.count_up_to(us) > 0 }
}

/// All recorded data of a run. Memory is bounded by [`MAX_INTERVALS`] and the
/// fixed histogram size, not by the number of requests.
#[derive(Debug)]
pub struct Timeline {
    width: Duration,
    intervals: Vec<Option<Box<Interval>>>,
    /// Responses finished per interval (by finish time), for achieved throughput.
    finished: Vec<u64>,
    /// Complete responses, plus requests given up on at the time they were given up (lower bounds).
    pub latency: Histogram,
    /// Only the requests given up on. Their values are also in `latency`.
    pub given_up: Histogram,
    pub outcomes: [u64; Outcome::COUNT],
    /// Start delay of requests that found an idle worker: the generator's lag.
    pub lag_idle: Histogram,
    /// Start delay of requests that found every worker busy.
    pub lag_busy: Histogram,
    pub bytes: u64,
}

impl Timeline {
    #[must_use]
    pub fn new(duration: Duration) -> Self {
        let width = interval_width(duration);
        let n = (duration.as_millis() / width.as_millis().max(1)) as usize + 1;
        Self {
            width,
            intervals: (0..n.min(MAX_INTERVALS + 1)).map(|_| None).collect(),
            finished: vec![0; n.min(MAX_INTERVALS + 1)],
            latency: Histogram::new(),
            given_up: Histogram::new(),
            outcomes: [0; Outcome::COUNT],
            lag_idle: Histogram::new(),
            lag_busy: Histogram::new(),
            bytes: 0,
        }
    }

    #[must_use]
    pub fn width(&self) -> Duration {
        self.width
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.intervals.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.intervals.is_empty()
    }

    pub fn record(&mut self, s: &Sample) {
        let last = self.intervals.len().saturating_sub(1);
        let idx = (s.interval as usize).min(last);
        if let Some(slot) = self.intervals.get_mut(idx) {
            let iv = slot.get_or_insert_with(|| Box::new(Interval::new()));
            if let Some(c) = iv.outcomes.get_mut(s.outcome.index()) {
                *c += 1;
            }
            if s.outcome.has_response() || s.outcome.gives_up() {
                iv.latency.record(s.latency_us);
            }
        }
        if let Some(f) = self.finished.get_mut((s.done_interval as usize).min(last)) {
            *f += 1;
        }
        if let Some(c) = self.outcomes.get_mut(s.outcome.index()) {
            *c += 1;
        }
        if s.outcome.has_response() {
            self.latency.record(s.latency_us);
            self.bytes = self.bytes.saturating_add(s.bytes);
        } else if s.outcome.gives_up() {
            self.latency.record(s.latency_us);
            self.given_up.record(s.latency_us);
        }
        match s.start_kind {
            StartKind::Idle => self.lag_idle.record(s.start_delay_us),
            StartKind::Busy => self.lag_busy.record(s.start_delay_us),
            StartKind::None => {}
        }
    }

    /// Record `n` requests that were due in interval `interval` but never sent, each having waited at
    /// least `waited_us` when the run ended.
    pub fn record_unsent(&mut self, interval: usize, n: u64, waited_us: u64) {
        if n == 0 {
            return;
        }
        let last = self.intervals.len().saturating_sub(1);
        if let Some(slot) = self.intervals.get_mut(interval.min(last)) {
            let iv = slot.get_or_insert_with(|| Box::new(Interval::new()));
            if let Some(c) = iv.outcomes.get_mut(Outcome::Unsent.index()) {
                *c += n;
            }
            iv.latency.record_n(waited_us, n);
        }
        if let Some(c) = self.outcomes.get_mut(Outcome::Unsent.index()) {
            *c += n;
        }
        self.latency.record_n(waited_us, n);
        self.given_up.record_n(waited_us, n);
    }

    #[must_use]
    pub fn interval(&self, i: usize) -> Option<&Interval> {
        self.intervals.get(i).and_then(|s| s.as_deref())
    }

    #[must_use]
    pub fn finished(&self, i: usize) -> u64 {
        self.finished.get(i).copied().unwrap_or(0)
    }

    #[must_use]
    pub fn total_requests(&self) -> u64 {
        self.outcomes.iter().sum()
    }

    #[must_use]
    pub fn total_errors(&self) -> u64 {
        self.total_requests() - self.outcomes.first().copied().unwrap_or(0)
    }

    /// Requests that got a complete response.
    #[must_use]
    pub fn responses(&self) -> u64 {
        self.latency.count() - self.given_up.count()
    }

    /// Requests that were given up on (timed out, or never sent before the run ended).
    #[must_use]
    pub fn gave_up(&self) -> u64 {
        self.given_up.count()
    }

    /// The latency at quantile `q` over every request that has one, with the lower-bound flag.
    #[must_use]
    pub fn quantile(&self, q: f64) -> Bounded {
        bounded_quantile(&self.latency, &self.given_up, q)
    }

    /// The largest latency. A lower bound when any request was given up on.
    #[must_use]
    pub fn max_latency(&self) -> Bounded {
        Bounded { us: self.latency.max(), lower_bound: !self.given_up.is_empty() }
    }

    /// Notes that belong next to the percentiles: who is in them and who is not.
    #[must_use]
    pub fn latency_notes(&self) -> Vec<String> {
        let total = self.total_requests();
        if total == 0 {
            return Vec::new();
        }
        let share = |n: u64| format!("{:.1}%", n as f64 * 100.0 / total as f64);
        let list = |keep: &dyn Fn(Outcome) -> bool| {
            Outcome::ALL
                .iter()
                .filter(|o| keep(**o))
                .filter_map(|o| self.outcomes.get(o.index()).map(|&n| (o.name(), n)))
                .filter(|&(_, n)| n > 0)
                .map(|(name, n)| format!("{name} {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut notes = Vec::new();
        let gave_up = self.gave_up();
        if gave_up > 0 {
            notes.push(format!(
                "{} of {} requests ({}) did not finish ({}). Each counts as at least the time it waited, so percentiles marked > are lower bounds.",
                gave_up,
                total,
                share(gave_up),
                list(&Outcome::gives_up)
            ));
        }
        let quick: u64 =
            Outcome::ALL.iter().filter(|o| !o.has_response() && !o.gives_up()).filter_map(|o| self.outcomes.get(o.index())).sum();
        if quick * 100 > total {
            notes.push(format!(
                "{} of {} requests ({}) failed without a response ({}). They have no latency and are not in the percentiles.",
                quick,
                total,
                share(quick),
                list(&|o| !o.has_response() && !o.gives_up())
            ));
        }
        notes
    }

    /// Responses finished per column when the run is drawn in `columns` columns.
    #[must_use]
    pub fn finished_columns(&self, columns: usize) -> Vec<u64> {
        let n = self.finished.len();
        let columns = columns.clamp(1, n.max(1));
        (0..columns)
            .map(|c| {
                let lo = c * n / columns;
                let hi = ((c + 1) * n / columns).max(lo + 1).min(n);
                (lo..hi).map(|i| self.finished(i)).sum()
            })
            .collect()
    }

    /// Merge groups of `factor` adjacent intervals into one, for drawing.
    #[must_use]
    pub fn merged_columns(&self, columns: usize) -> Vec<Interval> {
        let n = self.intervals.len();
        let columns = columns.clamp(1, n.max(1));
        (0..columns)
            .map(|c| {
                let lo = c * n / columns;
                let hi = ((c + 1) * n / columns).max(lo + 1).min(n);
                let mut out = Interval::new();
                for i in lo..hi {
                    if let Some(iv) = self.interval(i) {
                        out.merge(iv);
                    }
                }
                out
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sample(interval: u32, outcome: Outcome, latency_us: u64) -> Sample {
        Sample { interval, done_interval: interval, outcome, latency_us, start_delay_us: 0, start_kind: StartKind::None, bytes: 10 }
    }

    #[test]
    fn only_ok_is_success_and_failures_have_no_latency() {
        let mut t = Timeline::new(Duration::from_secs(10));
        t.record(&sample(0, Outcome::Ok, 100));
        t.record(&sample(0, Outcome::Reset, 5));
        t.record(&sample(1, Outcome::Status5xx, 200));
        assert_eq!(t.total_requests(), 3);
        assert_eq!(t.total_errors(), 2);
        assert_eq!(t.latency.count(), 2, "reset has no response, so no latency");
        assert_eq!(t.interval(0).map(Interval::errors), Some(1));
    }

    #[test]
    fn unsent_requests_are_errors() {
        let mut t = Timeline::new(Duration::from_secs(10));
        t.record(&sample(0, Outcome::Ok, 1));
        t.record_unsent(3, 7, 2_000_000);
        assert_eq!(t.total_requests(), 8);
        assert_eq!(t.total_errors(), 7);
    }

    #[test]
    fn requests_given_up_on_count_as_at_least_their_wait() {
        let mut t = Timeline::new(Duration::from_secs(10));
        for _ in 0..95 {
            t.record(&sample(0, Outcome::Ok, 10_000));
        }
        for _ in 0..5 {
            t.record(&sample(0, Outcome::Timeout, 10_000_000));
        }
        assert_eq!(t.responses(), 95);
        assert_eq!(t.gave_up(), 5);
        let p50 = t.quantile(0.5);
        assert!(!p50.lower_bound && p50.us < 11_000, "{p50:?}");
        let p99 = t.quantile(0.99);
        assert!(p99.lower_bound && p99.us >= 10_000_000, "{p99:?}");
        assert!(t.max_latency().lower_bound);
        assert!(t.latency_notes().iter().any(|n| n.contains("5 of 100") && n.contains("timeout 5")), "{:?}", t.latency_notes());
    }

    #[test]
    fn a_quantile_below_every_give_up_is_exact() {
        let mut t = Timeline::new(Duration::from_secs(10));
        for _ in 0..995 {
            t.record(&sample(0, Outcome::Ok, 5_000));
        }
        for _ in 0..5 {
            t.record(&sample(0, Outcome::Timeout, 3_000_000));
        }
        let p99 = t.quantile(0.99);
        assert!(!p99.lower_bound && p99.us < 6_000, "0.5% gave up, so p99 is a real response: {p99:?}");
        assert!(t.quantile(0.999).lower_bound);
    }

    #[test]
    fn unsent_requests_are_lower_bounds_too() {
        let mut t = Timeline::new(Duration::from_secs(10));
        t.record(&sample(0, Outcome::Ok, 1_000));
        t.record_unsent(5, 9, 4_000_000);
        assert_eq!(t.gave_up(), 9);
        assert!(t.quantile(0.5).lower_bound);
        assert!(t.quantile(0.5).us >= 4_000_000);
    }

    #[test]
    fn quick_failures_are_noted_once_they_are_more_than_one_percent() {
        let mut t = Timeline::new(Duration::from_secs(10));
        for _ in 0..990 {
            t.record(&sample(0, Outcome::Ok, 1_000));
        }
        for _ in 0..10 {
            t.record(&sample(0, Outcome::Reset, 50));
        }
        assert!(t.latency_notes().is_empty(), "exactly 1% is not worth a note");
        t.record(&sample(0, Outcome::Reset, 50));
        let notes = t.latency_notes();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("reset 11") && notes[0].contains("not in the percentiles"), "{notes:?}");
    }

    #[test]
    fn interval_count_is_bounded_for_any_duration() {
        for secs in [1u64, 60, 3600, 86_400] {
            let t = Timeline::new(Duration::from_secs(secs));
            assert!(t.len() <= MAX_INTERVALS + 1, "{secs}s -> {}", t.len());
        }
    }

    #[test]
    fn out_of_range_intervals_are_clamped() {
        let mut t = Timeline::new(Duration::from_secs(1));
        t.record(&sample(u32::MAX, Outcome::Ok, 5));
        assert_eq!(t.total_requests(), 1);
    }

    proptest! {
        #[test]
        fn merged_columns_preserve_totals(
            samples in prop::collection::vec((0u32..30, 0usize..16, 0u64..1_000_000), 0..300),
            columns in 1usize..40,
        ) {
            let mut t = Timeline::new(Duration::from_secs(30));
            for (i, o, l) in samples {
                t.record(&sample(i, Outcome::ALL[o], l));
            }
            let merged = t.merged_columns(columns);
            prop_assert_eq!(merged.iter().map(Interval::total).sum::<u64>(), t.total_requests());
            let mut all = Histogram::new();
            merged.iter().for_each(|c| all.merge(&c.latency));
            prop_assert_eq!(all, t.latency.clone());
        }
    }
}
