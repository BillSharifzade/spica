//! Parsing and formatting of durations and latencies.

use std::time::Duration;

/// Longest duration accepted anywhere on the command line or in a scenario.
pub const MAX_DURATION: Duration = Duration::from_secs(24 * 3600);

/// Parse `250us`, `1.5ms`, `2s`, `3m`, `1h`. A bare number is an error: the unit is required.
pub fn parse_duration(input: &str) -> Result<Duration, String> {
    let s = input.trim();
    let split =
        s.find(|c: char| !(c.is_ascii_digit() || c == '.')).ok_or_else(|| format!("duration {input:?} needs a unit (us, ms, s, m, h)"))?;
    let (num, unit) = s.split_at(split);
    let value: f64 = num.parse().map_err(|_| format!("bad number in duration {input:?}"))?;
    let secs = match unit.trim() {
        "us" | "µs" => value / 1e6,
        "ms" => value / 1e3,
        "s" => value,
        "m" => value * 60.0,
        "h" => value * 3600.0,
        other => return Err(format!("unknown duration unit {other:?} in {input:?}")),
    };
    if !secs.is_finite() || !(0.0..=MAX_DURATION.as_secs_f64()).contains(&secs) {
        return Err(format!("duration {input:?} is out of range (0 to 24h)"));
    }
    Ok(Duration::from_secs_f64(secs))
}

/// Format microseconds with three significant digits: `87us`, `1.23ms`, `4.50s`.
#[must_use]
pub fn fmt_us(us: u64) -> String {
    let f = us as f64;
    if us < 1_000 {
        format!("{us}µs")
    } else if us < 1_000_000 {
        format!("{}ms", sig3(f / 1e3))
    } else {
        format!("{}s", sig3(f / 1e6))
    }
}

fn sig3(v: f64) -> String {
    if v >= 100.0 {
        format!("{v:.0}")
    } else if v >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

/// Format a count with thousands separators.
#[must_use]
pub fn fmt_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_units() {
        assert_eq!(parse_duration("250us").unwrap(), Duration::from_micros(250));
        assert_eq!(parse_duration("1.5ms").unwrap(), Duration::from_micros(1500));
        assert_eq!(parse_duration("2s").unwrap(), Duration::from_secs(2));
        assert_eq!(parse_duration(" 3m ").unwrap(), Duration::from_secs(180));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
    }

    #[test]
    fn rejects_bad_input() {
        for bad in ["", "5", "ms", "-1s", "1x", "1..2s", "25h", "1e3s", "NaNs"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn formats() {
        assert_eq!(fmt_us(87), "87µs");
        assert_eq!(fmt_us(1_234), "1.23ms");
        assert_eq!(fmt_us(45_600), "45.6ms");
        assert_eq!(fmt_us(2_500_000), "2.50s");
        assert_eq!(fmt_count(1_234_567), "1,234,567");
        assert_eq!(fmt_count(12), "12");
    }

    proptest! {
        #[test]
        fn never_panics(s in ".{0,24}") {
            let _ = parse_duration(&s);
        }
    }
}
