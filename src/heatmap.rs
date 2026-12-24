//! A latency-by-time density grid, shared by the terminal view and the HTML report.

use std::time::Duration;

use crate::stats::Timeline;

/// Counts per (time column, latency row). Row 0 is the lowest latency; rows are
/// spaced evenly on a log scale between `lo` and `hi` microseconds.
#[derive(Debug, Clone)]
pub struct Heatmap {
    pub cols: usize,
    pub rows: usize,
    pub lo: u64,
    pub hi: u64,
    /// `cols * rows` counts, column-major: `cells[col * rows + row]`.
    pub cells: Vec<u32>,
    /// Responses per column.
    pub responses: Vec<u64>,
    /// Requests that did not succeed, per column.
    pub errors: Vec<u64>,
    /// Requests due, per column.
    pub requests: Vec<u64>,
    /// Row of the median latency of each column, if it has responses.
    pub p50_row: Vec<Option<usize>>,
    /// Row of the 99th percentile latency of each column, if it has responses.
    pub p99_row: Vec<Option<usize>>,
    /// Responses finished per column (by finish time).
    pub finished: Vec<u64>,
    /// Start of each column, offset from the beginning of the run.
    pub starts: Vec<Duration>,
    pub column_width: Duration,
}

impl Heatmap {
    /// Row of a latency value.
    #[must_use]
    pub fn row_of(&self, us: u64) -> usize {
        row_for(us, self.lo, self.hi, self.rows)
    }

    /// Lower edge of a row, in microseconds.
    #[must_use]
    pub fn row_edge(&self, row: usize) -> f64 {
        let span = (self.hi as f64 / self.lo as f64).ln();
        self.lo as f64 * (span * row as f64 / self.rows as f64).exp()
    }

    #[must_use]
    pub fn cell(&self, col: usize, row: usize) -> u32 {
        self.cells.get(col * self.rows + row).copied().unwrap_or(0)
    }

    /// Largest count in a column.
    #[must_use]
    pub fn column_max(&self, col: usize) -> u32 {
        (0..self.rows).map(|r| self.cell(col, r)).max().unwrap_or(0)
    }
}

fn row_for(us: u64, lo: u64, hi: u64, rows: usize) -> usize {
    let span = (hi as f64 / lo as f64).ln();
    if span <= 0.0 || rows == 0 {
        return 0;
    }
    let pos = ((us.max(lo) as f64 / lo as f64).ln() / span * rows as f64).floor();
    (pos.max(0.0) as usize).min(rows - 1)
}

/// Build a grid of `cols` by `rows` from a timeline. `range` fixes the latency
/// axis; otherwise it spans the recorded minimum to maximum.
#[must_use]
pub fn build(timeline: &Timeline, cols: usize, rows: usize, range: Option<(u64, u64)>) -> Heatmap {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let (lo, hi) = range.unwrap_or_else(|| (timeline.latency.min(), timeline.latency.max()));
    let lo = lo.max(1);
    let hi = hi.max(lo.saturating_mul(2));
    let merged = timeline.merged_columns(cols);
    let n = timeline.len().max(1);
    let mut map = Heatmap {
        cols: merged.len(),
        rows,
        lo,
        hi,
        cells: vec![0; merged.len() * rows],
        responses: Vec::with_capacity(merged.len()),
        errors: Vec::with_capacity(merged.len()),
        requests: Vec::with_capacity(merged.len()),
        starts: Vec::with_capacity(merged.len()),
        p50_row: Vec::with_capacity(merged.len()),
        p99_row: Vec::with_capacity(merged.len()),
        finished: timeline.finished_columns(merged.len()),
        column_width: timeline.width() * u32::try_from(n).unwrap_or(u32::MAX) / u32::try_from(merged.len().max(1)).unwrap_or(1),
    };
    for (c, iv) in merged.iter().enumerate() {
        for (blo, bhi, count) in iv.latency.buckets() {
            let r = row_for((blo + bhi) / 2, lo, hi, rows);
            if let Some(cell) = map.cells.get_mut(c * rows + r) {
                *cell = cell.saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
            }
        }
        map.responses.push(iv.latency.count());
        map.errors.push(iv.errors());
        map.requests.push(iv.total());
        let row = |q: f64| (!iv.latency.is_empty()).then(|| row_for(iv.latency.quantile(q), lo, hi, rows));
        map.p50_row.push(row(0.5));
        map.p99_row.push(row(0.99));
        map.starts.push(timeline.width() * u32::try_from(c * n / merged.len().max(1)).unwrap_or(0));
    }
    map
}

/// Round a latency in microseconds to a tick worth printing (1, 2 or 5 times a power of ten).
#[must_use]
pub fn nice_ticks(lo: u64, hi: u64) -> Vec<u64> {
    let mut out = Vec::new();
    let mut decade = 1u64;
    while decade <= hi {
        for m in [1u64, 2, 5] {
            let v = decade.saturating_mul(m);
            if v >= lo && v <= hi {
                out.push(v);
            }
        }
        match decade.checked_mul(10) {
            Some(d) => decade = d,
            None => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{Outcome, Sample, StartKind};
    use proptest::prelude::*;

    fn sample(interval: u32, outcome: Outcome, latency_us: u64) -> Sample {
        Sample { interval, done_interval: interval, outcome, latency_us, start_delay_us: 0, start_kind: StartKind::None, bytes: 0 }
    }

    #[test]
    fn rows_are_log_spaced_and_clamped() {
        assert_eq!(row_for(1, 1, 1000, 3), 0);
        assert_eq!(row_for(10, 1, 1000, 3), 1);
        assert_eq!(row_for(100, 1, 1000, 3), 2);
        assert_eq!(row_for(1000, 1, 1000, 3), 2);
        assert_eq!(row_for(1_000_000, 1, 1000, 3), 2);
        assert_eq!(row_for(0, 1, 1000, 3), 0);
    }

    #[test]
    fn ticks_are_one_two_five() {
        assert_eq!(nice_ticks(300, 6000), vec![500, 1000, 2000, 5000]);
        assert!(nice_ticks(5, 5).is_empty() || nice_ticks(5, 5) == vec![5]);
    }

    #[test]
    fn a_stall_shows_up_in_its_column() {
        let mut t = Timeline::new(Duration::from_secs(10));
        for i in 0..200 {
            t.record(&sample(i, Outcome::Ok, 1000));
        }
        t.record(&sample(100, Outcome::Ok, 900_000));
        let map = build(&t, 10, 20, None);
        let col = 5;
        assert!(map.cell(col, map.row_of(900_000)) > 0);
        assert!(map.cell(2, map.row_of(900_000)) == 0);
    }

    proptest! {
        #[test]
        fn every_response_lands_in_exactly_one_cell(
            samples in prop::collection::vec((0u32..50, 1u64..10_000_000), 1..200),
            cols in 1usize..30,
            rows in 1usize..30,
        ) {
            let mut t = Timeline::new(Duration::from_secs(10));
            for (i, l) in &samples {
                t.record(&sample(*i, Outcome::Ok, *l));
            }
            let map = build(&t, cols, rows, None);
            let total: u64 = map.cells.iter().map(|&c| u64::from(c)).sum();
            prop_assert_eq!(total, samples.len() as u64);
            prop_assert_eq!(map.responses.iter().sum::<u64>(), samples.len() as u64);
        }
    }
}
