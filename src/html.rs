//! The self-contained HTML report: one file, no network requests.

use serde::Serialize;

use crate::engine::RunResult;
use crate::heatmap;
use crate::report::Report;
use crate::stats::Outcome;

const TEMPLATE: &str = include_str!("report.html");
const COLS: usize = 120;
const ROWS: usize = 80;

#[derive(Serialize)]
struct HeatData {
    cols: usize,
    rows: usize,
    lo: u64,
    hi: u64,
    /// Non-empty cells as `[column, row, count]`.
    cells: Vec<[u64; 3]>,
    p50row: Vec<Option<usize>>,
    p99row: Vec<Option<usize>>,
    p50us: Vec<u64>,
    p99us: Vec<u64>,
    maxus: Vec<u64>,
    /// Requests given up on in each column; its p99 and max are then lower bounds.
    givenup: Vec<u64>,
    errors: Vec<u64>,
    requests: Vec<u64>,
    starts: Vec<u64>,
    colms: u64,
}

#[derive(Serialize)]
struct Data<'a> {
    r: &'a Report,
    heat: HeatData,
    describe: std::collections::BTreeMap<&'static str, &'static str>,
}

/// Render the report page.
pub fn render(report: &Report, result: &RunResult) -> Result<String, serde_json::Error> {
    let t = &result.timeline;
    let map = heatmap::build(t, COLS, ROWS, None);
    let merged = t.merged_columns(map.cols);
    let mut cells = Vec::new();
    for c in 0..map.cols {
        for r in 0..map.rows {
            let n = map.cell(c, r);
            if n > 0 {
                cells.push([c as u64, r as u64, u64::from(n)]);
            }
        }
    }
    let heat = HeatData {
        cols: map.cols,
        rows: map.rows,
        lo: map.lo,
        hi: map.hi,
        cells,
        p50row: map.p50_row.clone(),
        p99row: map.p99_row.clone(),
        p50us: merged.iter().map(|i| i.latency.quantile(0.5)).collect(),
        p99us: merged.iter().map(|i| i.latency.quantile(0.99)).collect(),
        maxus: merged.iter().map(|i| i.latency.max()).collect(),
        givenup: merged.iter().map(crate::report::given_up_in).collect(),
        errors: map.errors.clone(),
        requests: map.requests.clone(),
        starts: map.starts.iter().map(|d| d.as_millis() as u64).collect(),
        colms: map.column_width.as_millis() as u64,
    };
    let describe = Outcome::ALL.iter().map(|o| (o.name(), o.describe())).collect();
    let json = serde_json::to_string(&Data { r: report, heat, describe })?;
    // Nothing in the data may close the script element or start a comment.
    let safe = json.replace('<', "\\u003c");
    Ok(TEMPLATE.replacen("/*DATA*/null", &safe, 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_has_exactly_one_data_slot_and_no_external_requests() {
        assert_eq!(TEMPLATE.matches("/*DATA*/null").count(), 1);
        for banned in ["http://", "https://", "src=\"", "<link", "@import", "url("] {
            assert!(!TEMPLATE.contains(banned), "{banned}");
        }
    }
}
