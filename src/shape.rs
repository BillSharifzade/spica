//! Load shapes: how the request rate changes over the run.
//!
//! A shape is a list of segments, each a straight line from one rate to another
//! over some time. Constant, ramp, step and spike are all built from segments.
//! Because the rate is piecewise linear, the expected number of requests by time
//! `t` has a closed form, and so does its inverse: the time at which the n-th
//! request is due. The schedule is therefore a pure function of `n`; no queue of
//! future requests exists, and memory stays constant for any rate or duration.

use std::time::Duration;

use crate::units::{MAX_DURATION, parse_duration};

/// Highest rate a shape may ask for, in requests per second.
pub const MAX_RATE: f64 = 5_000_000.0;
const MAX_SEGMENTS: usize = 256;

/// One straight line of the rate over time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    pub duration: Duration,
    /// Requests per second at the start of the segment.
    pub from: f64,
    /// Requests per second at the end of the segment.
    pub to: f64,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct ShapeError(pub String);

fn err<T>(msg: impl Into<String>) -> Result<T, ShapeError> {
    Err(ShapeError(msg.into()))
}

/// A validated load shape.
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    segments: Vec<Segment>,
    /// End time of each segment, seconds.
    ends: Vec<f64>,
    /// Expected requests at the end of each segment.
    cumulative: Vec<f64>,
}

impl Shape {
    /// Build a shape from segments, validating every rate and duration.
    pub fn new(segments: Vec<Segment>) -> Result<Self, ShapeError> {
        if segments.is_empty() {
            return err("a shape needs at least one segment");
        }
        if segments.len() > MAX_SEGMENTS {
            return err(format!("a shape may have at most {MAX_SEGMENTS} segments"));
        }
        let mut ends = Vec::with_capacity(segments.len());
        let mut cumulative = Vec::with_capacity(segments.len());
        let (mut t, mut n) = (0.0f64, 0.0f64);
        for s in &segments {
            for rate in [s.from, s.to] {
                if !rate.is_finite() || !(0.0..=MAX_RATE).contains(&rate) {
                    return err(format!("rate {rate} is outside 0 to {MAX_RATE} requests/s"));
                }
            }
            if s.duration.is_zero() {
                return err("a segment cannot last zero time");
            }
            t += s.duration.as_secs_f64();
            n += (s.from + s.to) / 2.0 * s.duration.as_secs_f64();
            ends.push(t);
            cumulative.push(n);
        }
        if t > MAX_DURATION.as_secs_f64() {
            return err("a shape may last at most 24h");
        }
        if n < 1.0 {
            return err("the shape produces no requests");
        }
        Ok(Self { segments, ends, cumulative })
    }

    pub fn constant(rate: f64, duration: Duration) -> Result<Self, ShapeError> {
        Self::new(vec![Segment { duration, from: rate, to: rate }])
    }

    pub fn ramp(from: f64, to: f64, duration: Duration) -> Result<Self, ShapeError> {
        Self::new(vec![Segment { duration, from, to }])
    }

    /// Equal-length plateaus, one per rate, with no ramp between them.
    pub fn step(rates: &[f64], duration: Duration) -> Result<Self, ShapeError> {
        if rates.is_empty() {
            return err("step needs at least one rate");
        }
        let each = duration / u32::try_from(rates.len()).map_err(|_| ShapeError("too many steps".into()))?;
        Self::new(rates.iter().map(|&r| Segment { duration: each, from: r, to: r }).collect())
    }

    /// `base` rate, then `peak` for `width` starting at `at`, then `base` again until `total`.
    pub fn spike(base: f64, peak: f64, at: Duration, width: Duration, total: Duration) -> Result<Self, ShapeError> {
        if at + width > total {
            return err("the spike must end before the run does");
        }
        let mut segs = Vec::new();
        let mut push = |d: Duration, r: f64| {
            if !d.is_zero() {
                segs.push(Segment { duration: d, from: r, to: r });
            }
        };
        push(at, base);
        push(width, peak);
        push(total - at - width, base);
        Self::new(segs)
    }

    /// Parse a command-line shape: `constant:500`, `ramp:100..1000`,
    /// `step:100,500,1000`, or `spike:base=100,peak=2000,at=10s,for=2s`.
    /// `total` is the run length that the shape spreads over.
    pub fn parse(spec: &str, total: Duration) -> Result<Self, ShapeError> {
        let (kind, args) = spec
            .split_once(':')
            .ok_or_else(|| ShapeError(format!("shape {spec:?} must look like kind:arguments, for example ramp:100..1000")))?;
        let rate = |s: &str| -> Result<f64, ShapeError> { s.trim().parse::<f64>().map_err(|_| ShapeError(format!("bad rate {s:?}"))) };
        match kind.trim() {
            "constant" | "const" => Self::constant(rate(args)?, total),
            "ramp" => {
                let (a, b) = args.split_once("..").ok_or_else(|| ShapeError("ramp looks like ramp:100..1000".into()))?;
                Self::ramp(rate(a)?, rate(b)?, total)
            }
            "step" => {
                let rates = args.split(',').map(rate).collect::<Result<Vec<_>, _>>()?;
                Self::step(&rates, total)
            }
            "spike" => {
                let (mut base, mut peak, mut at, mut width) = (None, None, None, None);
                for part in args.split(',') {
                    let (k, v) = part.split_once('=').ok_or_else(|| ShapeError(format!("spike argument {part:?} must be name=value")))?;
                    let dur = |v: &str| parse_duration(v).map_err(ShapeError);
                    match k.trim() {
                        "base" => base = Some(rate(v)?),
                        "peak" => peak = Some(rate(v)?),
                        "at" => at = Some(dur(v)?),
                        "for" => width = Some(dur(v)?),
                        other => return err(format!("unknown spike argument {other:?}")),
                    }
                }
                match (base, peak, at, width) {
                    (Some(b), Some(p), Some(a), Some(w)) => Self::spike(b, p, a, w, total),
                    _ => err("spike needs base, peak, at and for"),
                }
            }
            other => err(format!("unknown shape {other:?}; use constant, ramp, step or spike")),
        }
    }

    #[must_use]
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    #[must_use]
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.ends.last().copied().unwrap_or(0.0))
    }

    /// Number of requests the shape schedules.
    #[must_use]
    pub fn total_requests(&self) -> u64 {
        self.cumulative.last().map_or(0, |n| (n - 1e-9).ceil().max(0.0) as u64)
    }

    #[must_use]
    pub fn peak_rate(&self) -> f64 {
        self.segments.iter().fold(0.0, |m, s| m.max(s.from).max(s.to))
    }

    /// Target rate at time `t`, requests per second.
    #[must_use]
    pub fn rate_at(&self, t: Duration) -> f64 {
        let t = t.as_secs_f64();
        let i = self.ends.partition_point(|&e| e <= t);
        let Some(seg) = self.segments.get(i) else { return 0.0 };
        let start = if i == 0 { 0.0 } else { self.ends.get(i - 1).copied().unwrap_or(0.0) };
        let frac = (t - start) / seg.duration.as_secs_f64();
        seg.from + (seg.to - seg.from) * frac
    }

    /// Expected number of requests due by time `t`.
    #[must_use]
    pub fn cumulative_at(&self, t: Duration) -> f64 {
        let t = t.as_secs_f64();
        let i = self.ends.partition_point(|&e| e <= t);
        let Some(seg) = self.segments.get(i) else {
            return self.cumulative.last().copied().unwrap_or(0.0);
        };
        let (start, before) = if i == 0 {
            (0.0, 0.0)
        } else {
            (self.ends.get(i - 1).copied().unwrap_or(0.0), self.cumulative.get(i - 1).copied().unwrap_or(0.0))
        };
        let local = t - start;
        let d = seg.duration.as_secs_f64();
        before + seg.from * local + (seg.to - seg.from) * local * local / (2.0 * d)
    }

    /// Time at which request `n` (counting from 0) is due: the moment the
    /// expected request count reaches `n`. Requests at or beyond
    /// [`Shape::total_requests`] are not part of the schedule.
    #[must_use]
    pub fn due_time(&self, n: u64) -> Duration {
        let x = n as f64;
        let i = self.cumulative.partition_point(|&c| c <= x).min(self.segments.len() - 1);
        let Some(seg) = self.segments.get(i) else { return Duration::ZERO };
        let (start, before) = if i == 0 {
            (0.0, 0.0)
        } else {
            (self.ends.get(i - 1).copied().unwrap_or(0.0), self.cumulative.get(i - 1).copied().unwrap_or(0.0))
        };
        let x = (x - before).max(0.0);
        let d = seg.duration.as_secs_f64();
        let t = if x == 0.0 {
            0.0
        } else if (seg.to - seg.from).abs() < f64::EPSILON * seg.from.max(1.0) {
            x / seg.from
        } else {
            let disc = (seg.from * seg.from + 2.0 * (seg.to - seg.from) * x / d).max(0.0);
            2.0 * x / (seg.from + disc.sqrt())
        };
        Duration::from_secs_f64((start + t.min(d)).max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn constant_rate_is_evenly_spaced() {
        let s = Shape::constant(100.0, 10 * S).unwrap();
        assert_eq!(s.total_requests(), 1000);
        assert_eq!(s.due_time(0), Duration::ZERO);
        assert!((s.due_time(250).as_secs_f64() - 2.5).abs() < 1e-9);
        assert!((s.due_time(999).as_secs_f64() - 9.99).abs() < 1e-9);
    }

    #[test]
    fn ramp_starts_slow_and_ends_fast() {
        let s = Shape::ramp(0.0, 200.0, 10 * S).unwrap();
        assert_eq!(s.total_requests(), 1000);
        let first_gap = s.due_time(1) - s.due_time(0);
        let last_gap = s.due_time(999) - s.due_time(998);
        assert!(first_gap > 50 * last_gap, "{first_gap:?} {last_gap:?}");
        assert!((s.rate_at(5 * S) - 100.0).abs() < 1e-9);
    }

    #[test]
    fn step_has_plateaus() {
        let s = Shape::step(&[10.0, 20.0, 40.0], 30 * S).unwrap();
        assert_eq!(s.total_requests(), 700);
        assert_eq!(s.rate_at(5 * S), 10.0);
        assert_eq!(s.rate_at(15 * S), 20.0);
        assert_eq!(s.rate_at(25 * S), 40.0);
    }

    #[test]
    fn spike_raises_the_rate_only_inside_its_window() {
        let s = Shape::spike(100.0, 1000.0, 4 * S, 2 * S, 10 * S).unwrap();
        assert_eq!(s.rate_at(S), 100.0);
        assert_eq!(s.rate_at(5 * S), 1000.0);
        assert_eq!(s.rate_at(8 * S), 100.0);
        assert_eq!(s.total_requests(), 100 * 8 + 1000 * 2);
        assert!(Shape::spike(1.0, 2.0, 9 * S, 2 * S, 10 * S).is_err());
    }

    #[test]
    fn parses_command_line_specs() {
        let t = 10 * S;
        assert_eq!(Shape::parse("constant:50", t).unwrap(), Shape::constant(50.0, t).unwrap());
        assert_eq!(Shape::parse("ramp:10..90", t).unwrap(), Shape::ramp(10.0, 90.0, t).unwrap());
        assert_eq!(Shape::parse("step:1,2,3", t).unwrap().segments().len(), 3);
        let sp = Shape::parse("spike:base=10,peak=100,at=2s,for=500ms", t).unwrap();
        assert_eq!(sp.peak_rate(), 100.0);
        for bad in ["", "ramp", "ramp:1", "wave:3", "spike:base=1", "constant:-5", "constant:nan", "constant:1e12"] {
            assert!(Shape::parse(bad, t).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_empty_and_huge_shapes() {
        assert!(Shape::new(vec![]).is_err());
        assert!(Shape::constant(0.0, S).is_err());
        assert!(Shape::constant(10.0, Duration::ZERO).is_err());
        assert!(Shape::constant(10.0, Duration::from_secs(25 * 3600)).is_err());
    }

    fn arb_shape() -> impl Strategy<Value = Shape> {
        prop::collection::vec((1u64..5000, 0.0f64..5000.0, 0.0f64..5000.0), 1..6).prop_filter_map("valid shape", |parts| {
            Shape::new(parts.into_iter().map(|(ms, from, to)| Segment { duration: Duration::from_millis(ms), from, to }).collect()).ok()
        })
    }

    proptest! {
        #[test]
        fn due_times_never_decrease_and_stay_inside_the_run(shape in arb_shape()) {
            let total = shape.total_requests();
            let step = (total / 200).max(1);
            let mut prev = Duration::ZERO;
            let mut n = 0;
            while n < total {
                let t = shape.due_time(n);
                prop_assert!(t >= prev, "n={n} {t:?} < {prev:?}");
                prop_assert!(t <= shape.duration());
                prev = t;
                n += step;
            }
        }

        #[test]
        fn due_time_inverts_the_cumulative_count(shape in arb_shape(), frac in 0.0f64..1.0) {
            let total = shape.total_requests();
            let n = ((total as f64 - 1.0).max(0.0) * frac) as u64;
            let back = shape.cumulative_at(shape.due_time(n));
            prop_assert!((back - n as f64).abs() < 1e-3 + n as f64 * 1e-9, "n={n} back={back}");
        }

        #[test]
        fn parse_never_panics(s in ".{0,40}") {
            let _ = Shape::parse(&s, Duration::from_secs(10));
        }
    }
}
