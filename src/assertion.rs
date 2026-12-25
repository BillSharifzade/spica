//! Pass/fail conditions on the result, such as `p99 < 50ms` or `errors < 0.1%`.

use std::fmt;

use crate::hist::Histogram;
use crate::stats::bounded_quantile;
use crate::units::{fmt_us, parse_duration};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Metric {
    /// A latency percentile, 0 < q <= 100.
    Percentile(f64),
    Min,
    Mean,
    Max,
    /// Share of requests that did not succeed, as a fraction (the threshold is written in percent).
    ErrorRate,
    /// Number of requests that did not succeed.
    Errors,
    /// Successful requests per second over the run.
    Rps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Lt,
    Le,
    Gt,
    Ge,
}

impl Op {
    fn holds(self, actual: f64, threshold: f64) -> bool {
        match self {
            Op::Lt => actual < threshold,
            Op::Le => actual <= threshold,
            Op::Gt => actual > threshold,
            Op::Ge => actual >= threshold,
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
        }
    }
}

/// One parsed condition.
#[derive(Debug, Clone, PartialEq)]
pub struct Assertion {
    text: String,
    metric: Metric,
    op: Op,
    /// Microseconds for latency metrics, a fraction for the error rate, otherwise a plain number.
    threshold: f64,
}

/// What the assertions are checked against.
#[derive(Debug)]
pub struct Measured<'a> {
    /// Latencies in microseconds: complete responses, plus the waiting time of requests that were given up on.
    pub latency: &'a Histogram,
    /// The requests given up on (timed out, never sent). Their values are also in `latency`, as lower bounds.
    pub given_up: &'a Histogram,
    pub requests: u64,
    pub errors: u64,
    pub ok_per_second: f64,
}

/// The outcome of checking one assertion.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub text: String,
    pub passed: bool,
    /// The measured value, formatted, or the reason it could not be measured.
    pub actual: String,
}

impl fmt::Display for Assertion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Assertion {
    pub fn parse(input: &str) -> Result<Self, String> {
        let text = input.trim().to_string();
        if text.is_empty() || text.len() > 80 {
            return Err("an assertion must be 1 to 80 characters".into());
        }
        let at = text.find(['<', '>']).ok_or_else(|| format!("{text:?}: expected <, <=, > or >= (for example \"p99 < 50ms\")"))?;
        let rest = text.get(at..).unwrap_or_default();
        let (op, op_len) = if rest.starts_with("<=") {
            (Op::Le, 2)
        } else if rest.starts_with(">=") {
            (Op::Ge, 2)
        } else if rest.starts_with('<') {
            (Op::Lt, 1)
        } else {
            (Op::Gt, 1)
        };
        let name = text.get(..at).unwrap_or_default().trim().to_ascii_lowercase();
        let value = rest.get(op_len..).unwrap_or_default().trim();
        let bad = |m: &str| Err(format!("{text:?}: {m}"));
        let latency = |value: &str| parse_duration(value).map(|d| d.as_secs_f64() * 1e6).map_err(|e| format!("{text:?}: {e}"));
        let (metric, threshold) = match name.as_str() {
            "min" => (Metric::Min, latency(value)?),
            "mean" | "avg" => (Metric::Mean, latency(value)?),
            "max" => (Metric::Max, latency(value)?),
            "errors" | "error_rate" => match value.strip_suffix('%') {
                Some(p) => {
                    let pct: f64 = p.trim().parse().map_err(|_| format!("{text:?}: bad percentage"))?;
                    if !(0.0..=100.0).contains(&pct) {
                        return bad("a percentage must be between 0 and 100");
                    }
                    (Metric::ErrorRate, pct / 100.0)
                }
                None if name == "errors" => {
                    let n: u64 = value.parse().map_err(|_| format!("{text:?}: errors needs a count or a percentage like 0.1%"))?;
                    (Metric::Errors, n as f64)
                }
                None => return bad("error_rate needs a percentage like 0.1%"),
            },
            "rps" => {
                let v: f64 = value.parse().map_err(|_| format!("{text:?}: bad number"))?;
                if !v.is_finite() || v < 0.0 {
                    return bad("rps must be a non-negative number");
                }
                (Metric::Rps, v)
            }
            other => match other.strip_prefix('p').and_then(|q| q.parse::<f64>().ok()) {
                Some(q) if q > 0.0 && q <= 100.0 => (Metric::Percentile(q), latency(value)?),
                _ => return bad("unknown metric; use pNN (p50, p99.9), min, mean, max, errors, rps"),
            },
        };
        Ok(Self { text, metric, op, threshold })
    }

    #[must_use]
    pub fn check(&self, m: &Measured<'_>) -> Verdict {
        let latency_metric = matches!(self.metric, Metric::Percentile(_) | Metric::Min | Metric::Mean | Metric::Max);
        if latency_metric && m.latency.is_empty() {
            return Verdict { text: self.text.clone(), passed: false, actual: "no latency was recorded".into() };
        }
        let mut lower_bound = false;
        let (actual, shown) = match self.metric {
            Metric::Percentile(q) => {
                let b = bounded_quantile(m.latency, m.given_up, q / 100.0);
                lower_bound = b.lower_bound;
                (b.us as f64, fmt_us(b.us))
            }
            Metric::Min => (m.latency.min() as f64, fmt_us(m.latency.min())),
            Metric::Max => {
                lower_bound = !m.given_up.is_empty();
                (m.latency.max() as f64, fmt_us(m.latency.max()))
            }
            Metric::Mean => {
                lower_bound = !m.given_up.is_empty();
                (m.latency.mean(), fmt_us(m.latency.mean() as u64))
            }
            Metric::ErrorRate => {
                let r = if m.requests == 0 { 0.0 } else { m.errors as f64 / m.requests as f64 };
                (r, format!("{:.3}%", r * 100.0))
            }
            Metric::Errors => (m.errors as f64, m.errors.to_string()),
            Metric::Rps => (m.ok_per_second, format!("{:.1}", m.ok_per_second)),
        };
        if lower_bound {
            // Requests that never finished make this value a floor. An upper limit cannot be shown to hold,
            // so it fails; a lower limit that the floor already clears still holds.
            let passed = matches!(self.op, Op::Gt | Op::Ge) && self.op.holds(actual, self.threshold);
            return Verdict { text: self.text.clone(), passed, actual: format!(">{shown} (requests did not finish)") };
        }
        Verdict { text: self.text.clone(), passed: self.op.holds(actual, self.threshold), actual: shown }
    }

    #[must_use]
    pub fn describe(&self) -> String {
        format!("{} {}", self.op.symbol(), self.threshold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    static NONE: std::sync::LazyLock<Histogram> = std::sync::LazyLock::new(Histogram::new);

    fn measured(h: &Histogram, requests: u64, errors: u64) -> Measured<'_> {
        Measured { latency: h, given_up: &NONE, requests, errors, ok_per_second: 100.0 }
    }

    fn hist(values: &[u64]) -> Histogram {
        let mut h = Histogram::new();
        values.iter().for_each(|&v| h.record(v));
        h
    }

    #[test]
    fn latency_assertions() {
        let h = hist(&(1..=100).map(|v| v * 1000).collect::<Vec<_>>());
        let m = measured(&h, 100, 0);
        assert!(Assertion::parse("p50 < 60ms").unwrap().check(&m).passed);
        assert!(!Assertion::parse("p99 < 50ms").unwrap().check(&m).passed);
        assert!(Assertion::parse("p99<=100ms").unwrap().check(&m).passed);
        assert!(Assertion::parse("max >= 100ms").unwrap().check(&m).passed);
        assert!(Assertion::parse("p99.9 < 101ms").unwrap().check(&m).passed);
    }

    #[test]
    fn a_percentile_that_includes_unfinished_requests_fails_an_upper_limit() {
        // 94 responses at 5 ms and 6 requests that waited 10 s and never finished.
        let mut all = hist(&[5_000; 94]);
        let mut gave_up = Histogram::new();
        for _ in 0..6 {
            all.record(10_000_000);
            gave_up.record(10_000_000);
        }
        let m = Measured { latency: &all, given_up: &gave_up, requests: 100, errors: 6, ok_per_second: 1.0 };
        let v = Assertion::parse("p99 < 50ms").unwrap().check(&m);
        assert!(!v.passed && v.actual.starts_with(">10"), "{v:?}");
        assert!(!Assertion::parse("p99 < 60s").unwrap().check(&m).passed, "a floor cannot prove an upper limit");
        assert!(Assertion::parse("p99 > 1s").unwrap().check(&m).passed, "but it can prove a lower one");
        assert!(Assertion::parse("p50 < 50ms").unwrap().check(&m).passed, "p50 is a real response");
        assert!(!Assertion::parse("max < 60s").unwrap().check(&m).passed);
    }

    #[test]
    fn error_assertions() {
        let h = hist(&[1000]);
        let m = measured(&h, 1000, 2);
        assert!(!Assertion::parse("errors < 0.1%").unwrap().check(&m).passed);
        assert!(Assertion::parse("errors < 0.5%").unwrap().check(&m).passed);
        assert!(Assertion::parse("errors <= 2").unwrap().check(&m).passed);
        assert!(Assertion::parse("rps >= 100").unwrap().check(&m).passed);
    }

    #[test]
    fn no_responses_fails_every_latency_assertion() {
        let h = Histogram::new();
        let m = measured(&h, 10, 10);
        let v = Assertion::parse("p99 < 1s").unwrap().check(&m);
        assert!(!v.passed, "an empty histogram must not look like a fast server");
        assert!(v.actual.contains("no latency was recorded"));
    }

    #[test]
    fn rejects_malformed_assertions() {
        for bad in [
            "",
            "p99",
            "p99 < ",
            "p0 < 1ms",
            "p101 < 1ms",
            "foo < 1ms",
            "errors < 200%",
            "errors < x",
            "p99 < 5",
            "rps < -1",
            "error_rate < 3",
        ] {
            assert!(Assertion::parse(bad).is_err(), "{bad}");
        }
    }

    proptest! {
        #[test]
        fn parse_never_panics(s in ".{0,100}") {
            let _ = Assertion::parse(&s);
        }
    }
}
