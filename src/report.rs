//! The result of a run as data (JSON) and as text.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::Serialize;

use crate::assertion::{Assertion, Measured};
use crate::client::Version;
use crate::engine::{Mode, RunResult};
use crate::heatmap;
use crate::hist::Histogram;
use crate::stats::Outcome;
use crate::units::{fmt_count, fmt_us};

/// Why the two modes give different answers.
#[must_use]
pub fn explain(mode: Mode) -> &'static str {
    match mode {
        Mode::Open => {
            "Open loop: requests are sent on a fixed schedule and latency is measured from the moment each request was due. \
             Time spent waiting behind a slow or stalled server counts, as it would for real users who keep arriving."
        }
        Mode::Closed => {
            "Closed loop: each connection sends its next request when the previous one ends, and latency is measured from the send. \
             When the server stalls, the senders stall with it, so the stall is recorded once per connection instead of once per request \
             that should have been sent. Percentiles from this mode understate delays (coordinated omission). Use open loop to measure latency."
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub spica: &'static str,
    pub name: Option<String>,
    pub target: String,
    pub mode: &'static str,
    pub mode_explained: &'static str,
    pub protocol: &'static str,
    pub reliable: bool,
    pub interrupted: bool,
    pub config: ConfigInfo,
    pub requests: RequestsInfo,
    pub latency_us: Option<LatencyInfo>,
    pub throughput: ThroughputInfo,
    pub generator: GeneratorInfo,
    pub assertions: Vec<AssertionInfo>,
    pub intervals: Vec<IntervalInfo>,
}

#[derive(Debug, Serialize)]
pub struct ConfigInfo {
    pub segments: Vec<SegmentInfo>,
    pub duration_s: f64,
    pub connections: usize,
    pub streams: usize,
    pub scheduled_requests: u64,
}

#[derive(Debug, Serialize)]
pub struct SegmentInfo {
    pub seconds: f64,
    pub from_rps: f64,
    pub to_rps: f64,
}

#[derive(Debug, Serialize)]
pub struct RequestsInfo {
    pub total: u64,
    pub ok: u64,
    pub errors: u64,
    pub error_rate: f64,
    /// Only classes that occurred.
    pub outcomes: BTreeMap<&'static str, u64>,
}

#[derive(Debug, Serialize)]
pub struct LatencyInfo {
    /// Requests that have a latency: complete responses plus requests given up on.
    pub count: u64,
    /// Requests that got a complete response.
    pub responses: u64,
    /// Requests that timed out or were never sent. Each counts as at least the time it waited.
    pub given_up: u64,
    /// Which of the figures below are lower bounds because of those requests.
    pub lower_bounds: Vec<&'static str>,
    /// What the percentiles include and leave out, to be shown next to them.
    pub notes: Vec<String>,
    pub min: u64,
    pub mean: f64,
    pub p50: u64,
    pub p75: u64,
    pub p90: u64,
    pub p95: u64,
    pub p99: u64,
    pub p99_9: u64,
    pub p99_99: u64,
    pub max: u64,
}

#[derive(Debug, Serialize)]
pub struct ThroughputInfo {
    pub ok_per_second: f64,
    pub responses_per_second: f64,
    pub elapsed_s: f64,
    pub response_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct Dist {
    pub count: u64,
    pub p50: u64,
    pub p99: u64,
    pub max: u64,
}

#[derive(Debug, Serialize)]
pub struct GeneratorInfo {
    pub reliable: bool,
    pub reasons: Vec<String>,
    pub notes: Vec<String>,
    /// Start delay of requests that found an idle connection: the generator's own lag.
    pub start_lag_idle_us: Dist,
    /// Start delay of requests that found every connection busy.
    pub start_delay_busy_us: Dist,
    pub timer_overshoot_us: Dist,
    pub max_backlog: u64,
    pub cpu_seconds: Option<f64>,
    pub peak_rss_kib: Option<u64>,
    pub worker_threads: usize,
}

#[derive(Debug, Serialize)]
pub struct AssertionInfo {
    pub expression: String,
    pub passed: bool,
    pub actual: String,
}

#[derive(Debug, Serialize)]
pub struct IntervalInfo {
    pub start_ms: u64,
    pub requests: u64,
    pub errors: u64,
    pub responses: u64,
    /// Requests due in this interval that were given up on; the interval's p99 and max are then lower bounds.
    pub given_up: u64,
    pub p50_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

pub(crate) fn given_up_in(iv: &crate::stats::Interval) -> u64 {
    Outcome::ALL.iter().filter(|o| o.gives_up()).filter_map(|o| iv.outcomes.get(o.index())).sum()
}

fn dist(h: &Histogram) -> Dist {
    Dist { count: h.count(), p50: h.quantile(0.5), p99: h.quantile(0.99), max: h.max() }
}

impl Report {
    #[must_use]
    pub fn new(result: &RunResult, target: &str, name: Option<&str>, assertions: &[Assertion]) -> Self {
        let t = &result.timeline;
        let total = t.total_requests();
        let ok = t.outcomes.first().copied().unwrap_or(0);
        let errors = total - ok;
        let elapsed = result.elapsed.as_secs_f64().max(1e-9);
        let latency = &t.latency;
        let measured = Measured { latency, given_up: &t.given_up, requests: total, errors, ok_per_second: ok as f64 / elapsed };
        let outcomes =
            Outcome::ALL.iter().filter_map(|o| t.outcomes.get(o.index()).copied().filter(|&n| n > 0).map(|n| (o.name(), n))).collect();
        let width_ms = t.width().as_millis() as u64;
        let intervals = (0..t.len())
            .map(|i| {
                let iv = t.interval(i);
                let h = iv.map(|v| &v.latency);
                IntervalInfo {
                    start_ms: i as u64 * width_ms,
                    requests: iv.map_or(0, |v| v.total()),
                    errors: iv.map_or(0, |v| v.errors()),
                    responses: h.map_or(0, Histogram::count) - iv.map_or(0, given_up_in),
                    given_up: iv.map_or(0, given_up_in),
                    p50_us: h.map_or(0, |h| h.quantile(0.5)),
                    p99_us: h.map_or(0, |h| h.quantile(0.99)),
                    max_us: h.map_or(0, Histogram::max),
                }
            })
            .collect();
        let g = &result.health;
        Self {
            spica: env!("CARGO_PKG_VERSION"),
            name: name.map(str::to_string),
            target: target.to_string(),
            mode: result.mode.name(),
            mode_explained: explain(result.mode),
            protocol: match result.version {
                Version::Http1 => "HTTP/1.1",
                Version::Http2 => "HTTP/2",
            },
            reliable: g.reliable,
            interrupted: result.interrupted,
            config: ConfigInfo {
                segments: result
                    .shape
                    .segments()
                    .iter()
                    .map(|s| SegmentInfo { seconds: s.duration.as_secs_f64(), from_rps: s.from, to_rps: s.to })
                    .collect(),
                duration_s: result.shape.duration().as_secs_f64(),
                connections: result.connections,
                streams: result.streams,
                scheduled_requests: if result.mode == Mode::Open { result.shape.total_requests() } else { total },
            },
            requests: RequestsInfo { total, ok, errors, error_rate: if total == 0 { 0.0 } else { errors as f64 / total as f64 }, outcomes },
            latency_us: (!latency.is_empty()).then(|| {
                let q = |x: f64| t.quantile(x);
                let (p50, p75, p90, p95, p99, p99_9, p99_99) = (q(0.50), q(0.75), q(0.90), q(0.95), q(0.99), q(0.999), q(0.9999));
                let max = t.max_latency();
                let any = !t.given_up.is_empty();
                let lower_bounds = [
                    ("p50", p50),
                    ("p75", p75),
                    ("p90", p90),
                    ("p95", p95),
                    ("p99", p99),
                    ("p99_9", p99_9),
                    ("p99_99", p99_99),
                    ("max", max),
                ]
                .iter()
                .filter(|(_, b)| b.lower_bound)
                .map(|(k, _)| *k)
                .chain(any.then_some("mean"))
                .collect();
                LatencyInfo {
                    count: latency.count(),
                    responses: t.responses(),
                    given_up: t.gave_up(),
                    lower_bounds,
                    notes: t.latency_notes(),
                    min: latency.min(),
                    mean: latency.mean(),
                    p50: p50.us,
                    p75: p75.us,
                    p90: p90.us,
                    p95: p95.us,
                    p99: p99.us,
                    p99_9: p99_9.us,
                    p99_99: p99_99.us,
                    max: max.us,
                }
            }),
            throughput: ThroughputInfo {
                ok_per_second: ok as f64 / elapsed,
                responses_per_second: t.responses() as f64 / elapsed,
                elapsed_s: elapsed,
                response_bytes: t.bytes,
            },
            generator: GeneratorInfo {
                reliable: g.reliable,
                reasons: g.reasons.clone(),
                notes: g.notes.clone(),
                start_lag_idle_us: dist(&g.lag_idle),
                start_delay_busy_us: dist(&g.lag_busy),
                timer_overshoot_us: dist(&g.timer_overshoot),
                max_backlog: g.max_backlog,
                cpu_seconds: g.cpu_seconds,
                peak_rss_kib: g.peak_rss_kib,
                worker_threads: g.worker_threads,
            },
            assertions: assertions
                .iter()
                .map(|a| {
                    let v = a.check(&measured);
                    AssertionInfo { expression: v.text, passed: v.passed, actual: v.actual }
                })
                .collect(),
            intervals,
        }
    }

    #[must_use]
    pub fn assertions_passed(&self) -> bool {
        self.assertions.iter().all(|a| a.passed)
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

/// Text styling: accent colour only when asked for.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub color: bool,
}

impl Style {
    fn accent(self, s: &str) -> String {
        if self.color { format!("\x1b[38;2;125;220;111m{s}\x1b[0m") } else { s.to_string() }
    }

    fn dim(self, s: &str) -> String {
        if self.color { format!("\x1b[2m{s}\x1b[0m") } else { s.to_string() }
    }

    fn bold(self, s: &str) -> String {
        if self.color { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() }
    }
}

fn rule(style: Style, width: usize) -> String {
    style.dim(&"─".repeat(width))
}

fn shape_line(r: &Report) -> String {
    let segs = &r.config.segments;
    if r.mode == "closed-loop" {
        return format!("as fast as {} connections allow, for {:.0}s", r.config.connections, r.config.duration_s);
    }
    let one = |s: &SegmentInfo| {
        if (s.from_rps - s.to_rps).abs() < 1e-9 {
            format!("{} req/s for {:.0}s", trim_f(s.from_rps), s.seconds)
        } else {
            format!("{} to {} req/s over {:.0}s", trim_f(s.from_rps), trim_f(s.to_rps), s.seconds)
        }
    };
    if segs.len() <= 3 {
        segs.iter().map(one).collect::<Vec<_>>().join(", then ")
    } else {
        format!(
            "{} segments, {:.0}s, peak {} req/s",
            segs.len(),
            r.config.duration_s,
            trim_f(segs.iter().map(|s| s.from_rps.max(s.to_rps)).fold(0.0, f64::max))
        )
    }
}

/// Break `text` into lines of at most `width` characters at spaces.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(last) if last.chars().count() + 1 + word.chars().count() <= width => {
                last.push(' ');
                last.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines
}

fn trim_f(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 { format!("{}", v as u64) } else { format!("{v:.1}") }
}

/// The human-readable summary, with a small heat map.
#[must_use]
pub fn render_text(r: &Report, result: &RunResult, style: Style) -> String {
    let mut o = String::new();
    let w = 72;
    let _ = writeln!(o, "{}  {}  {}  {}", style.accent("spica"), r.mode, r.protocol, style.dim(&r.target));
    let _ = writeln!(o, "{}", rule(style, w));
    if let Some(n) = &r.name {
        let _ = writeln!(o, "{:<11}{n}", "scenario");
    }
    let _ = writeln!(o, "{:<11}{}", "schedule", shape_line(r));
    let q = &r.requests;
    let _ = writeln!(
        o,
        "{:<11}{} sent  {} ok  {} not ok ({:.3}%)",
        "requests",
        fmt_count(q.total),
        fmt_count(q.ok),
        fmt_count(q.errors),
        q.error_rate * 100.0
    );
    let _ = writeln!(o, "{:<11}{:.1} ok/s over {:.1}s", "rate", r.throughput.ok_per_second, r.throughput.elapsed_s);
    if let Some(l) = &r.latency_us {
        let basis = if r.mode == "open-loop" { "from when each request was due" } else { "from when each request was sent" };
        let _ = writeln!(o, "\n{}", style.bold(&format!("latency, {basis}")));
        let bound = |k: &str| l.lower_bounds.contains(&k);
        let row = |o: &mut String, items: &[(&str, &str, u64)]| {
            let line: Vec<String> = items
                .iter()
                .map(|(k, key, v)| {
                    let shown = format!("{}{}", if bound(key) { ">" } else { "" }, fmt_us(*v));
                    format!("{k:<6}{shown:>9}")
                })
                .collect();
            let _ = writeln!(o, "  {}", line.join("   "));
        };
        row(&mut o, &[("min", "min", l.min), ("p50", "p50", l.p50), ("p75", "p75", l.p75), ("p90", "p90", l.p90)]);
        row(&mut o, &[("p95", "p95", l.p95), ("p99", "p99", l.p99), ("p99.9", "p99_9", l.p99_9), ("max", "max", l.max)]);
        let mean = format!("{}{}", if bound("mean") { ">" } else { "" }, fmt_us(l.mean as u64));
        let given_up = if l.given_up > 0 { format!(", {} given up", fmt_count(l.given_up)) } else { String::new() };
        let _ = writeln!(o, "  {}", style.dim(&format!("{} responses{given_up}, mean {mean}", fmt_count(l.responses))));
        for note in &l.notes {
            for (i, line) in wrap(note, 66).iter().enumerate() {
                let _ = writeln!(o, "  {}{line}", if i == 0 { "note: " } else { "      " });
            }
        }
        o.push_str(&text_heatmap(result, style));
    } else {
        let _ = writeln!(o, "\nno request got a response or timed out, so there is no latency to report");
    }
    if !q.outcomes.is_empty() && q.errors > 0 {
        let _ = writeln!(o, "\n{}", style.bold("not ok"));
        for (name, n) in &q.outcomes {
            if *name != "ok" {
                let desc = Outcome::ALL.iter().find(|o| o.name() == *name).map_or("", |o| o.describe());
                let _ = writeln!(o, "  {:<16}{:>9}  {}", name, fmt_count(*n), style.dim(desc));
            }
        }
    }
    let g = &r.generator;
    let _ = writeln!(o, "\n{}", style.bold("generator"));
    if g.reliable {
        let _ = writeln!(o, "  {}  it kept its own schedule", style.accent("reliable"));
    } else {
        let _ = writeln!(o, "  UNRELIABLE  do not trust these latencies");
        for reason in &g.reasons {
            let _ = writeln!(o, "    {reason}");
        }
    }
    if r.mode == "open-loop" {
        let _ = writeln!(
            o,
            "  start lag when a connection was idle  p50 {}  p99 {}  max {}  ({} samples)",
            fmt_us(g.start_lag_idle_us.p50),
            fmt_us(g.start_lag_idle_us.p99),
            fmt_us(g.start_lag_idle_us.max),
            fmt_count(g.start_lag_idle_us.count)
        );
        let _ = writeln!(o, "  largest backlog {} requests", fmt_count(g.max_backlog));
    }
    let mut res = format!("  {} threads", g.worker_threads);
    if let Some(c) = g.cpu_seconds {
        let _ = write!(res, ", {:.2} cpu-s ({:.2} cores)", c, c / r.throughput.elapsed_s.max(1e-9));
    }
    if let Some(m) = g.peak_rss_kib {
        let _ = write!(res, ", peak {:.1} MiB", m as f64 / 1024.0);
    }
    let _ = writeln!(o, "{res}");
    for note in &g.notes {
        let _ = writeln!(o, "  note: {note}");
    }
    if r.interrupted {
        let _ = writeln!(o, "  interrupted: the run was stopped early");
    }
    if !r.assertions.is_empty() {
        let _ = writeln!(o, "\n{}", style.bold("assertions"));
        for a in &r.assertions {
            let mark = if a.passed { style.accent("pass") } else { "FAIL".to_string() };
            let _ = writeln!(o, "  {mark}  {:<22} actual {}", a.expression, a.actual);
        }
    }
    let _ = writeln!(o, "\n{}", style.dim(r.mode_explained));
    o
}

/// A small latency-by-time heat map in block characters.
fn text_heatmap(result: &RunResult, style: Style) -> String {
    const RAMP: [&str; 6] = [" ", "░", "▒", "▓", "█", "█"];
    let t = &result.timeline;
    if t.latency.is_empty() {
        return String::new();
    }
    let map = heatmap::build(t, 64, 8, None);
    let mut o = String::new();
    let _ = writeln!(o);
    for row in (0..map.rows).rev() {
        let label = if row == map.rows - 1 || row == 0 || row == map.rows / 2 { fmt_us(map.row_edge(row) as u64) } else { String::new() };
        let mut line = String::new();
        for col in 0..map.cols {
            let max = map.column_max(col);
            let c = map.cell(col, row);
            let level = if c == 0 || max == 0 { 0 } else { 1 + ((f64::from(c).ln_1p() / f64::from(max).ln_1p()) * 3.999) as usize };
            line.push_str(RAMP.get(level.min(RAMP.len() - 1)).copied().unwrap_or(" "));
        }
        let _ = writeln!(o, "  {:>7} {}", style.dim(&label), style.accent(&line));
    }
    let _ = writeln!(o, "  {:>7} {}", "", style.dim(&format!("└{}┘", "─".repeat(map.cols.saturating_sub(2)))));
    let _ = writeln!(o, "  {:>7} 0{:>w$}", "", format!("{:.0}s", result.shape.duration().as_secs_f64()), w = map.cols.saturating_sub(1));
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explanations_name_the_problem() {
        assert!(explain(Mode::Closed).contains("coordinated omission"));
        assert!(explain(Mode::Open).contains("due"));
    }

    #[test]
    fn wrapping_keeps_words_whole() {
        let lines = wrap("one two three four five", 9);
        assert_eq!(lines, ["one two", "three", "four five"]);
        assert!(wrap("", 9).is_empty());
    }

    #[test]
    fn number_trimming() {
        assert_eq!(trim_f(500.0), "500");
        assert_eq!(trim_f(0.5), "0.5");
    }
}
