//! The live terminal view: a latency heat map that fills in as the run goes.
//!
//! Rendering is split from I/O. [`render`] turns a [`Snapshot`] into a [`Frame`]
//! of coloured cells; the frame can be written as ANSI escape codes to a
//! terminal or as an SVG. The terminal is restored on every way out: normal
//! exit, `q`, Ctrl-C, SIGTERM and panic.

use std::io::{self, Write};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute};

use crate::client::Version;
use crate::engine::{Mode, Phase, RunResult, Running, Shared};
use crate::heatmap::{self, Heatmap};
use crate::stats::{Bounded, Outcome};
use crate::units::{fmt_count, fmt_us};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

const BG: Rgb = Rgb(11, 11, 11);
const FG: Rgb = Rgb(216, 216, 216);
const DIM: Rgb = Rgb(112, 112, 112);
const FAINT: Rgb = Rgb(52, 52, 52);
const ACCENT: Rgb = Rgb(125, 220, 111);
const WHITE: Rgb = Rgb(246, 246, 246);
const MID: Rgb = Rgb(150, 150, 150);

fn lerp(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as u8;
    Rgb(f(a.0, b.0), f(a.1, b.1), f(a.2, b.2))
}

/// Colour of a heat cell with relative density `t` in (0, 1].
fn heat_color(t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 { lerp(Rgb(17, 30, 17), Rgb(46, 100, 44), t * 2.0) } else { lerp(Rgb(46, 100, 44), ACCENT, (t - 0.5) * 2.0) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Rgb,
    pub bg: Rgb,
    pub bold: bool,
}

const BLANK: Cell = Cell { ch: ' ', fg: FG, bg: BG, bold: false };

/// A grid of coloured characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub w: usize,
    pub h: usize,
    pub cells: Vec<Cell>,
}

impl Frame {
    #[must_use]
    pub fn new(w: usize, h: usize) -> Self {
        Self { w, h, cells: vec![BLANK; w * h] }
    }

    fn set(&mut self, x: usize, y: usize, cell: Cell) {
        if x < self.w
            && y < self.h
            && let Some(c) = self.cells.get_mut(y * self.w + x)
        {
            *c = cell;
        }
    }

    fn get(&self, x: usize, y: usize) -> Cell {
        self.cells.get(y * self.w + x).copied().unwrap_or(BLANK)
    }

    fn text(&mut self, x: usize, y: usize, s: &str, fg: Rgb, bold: bool) -> usize {
        let mut n = 0;
        for (i, ch) in s.chars().enumerate() {
            self.set(x + i, y, Cell { ch, fg, bg: BG, bold });
            n += 1;
        }
        x + n
    }

    /// Text that ends at column `right` (exclusive).
    fn text_right(&mut self, right: usize, y: usize, s: &str, fg: Rgb) {
        let n = s.chars().count();
        self.text(right.saturating_sub(n), y, s, fg, false);
    }

    /// The text of one row, without colour. Used by tests.
    #[must_use]
    pub fn row_text(&self, y: usize) -> String {
        (0..self.w).map(|x| self.get(x, y).ch).collect()
    }

    /// Escape codes that draw the rows that differ from `prev` (all rows if `None`).
    #[must_use]
    pub fn to_ansi(&self, prev: Option<&Frame>) -> String {
        let mut out = String::new();
        for y in 0..self.h {
            let same = prev.is_some_and(|p| p.w == self.w && p.h == self.h && (0..self.w).all(|x| p.get(x, y) == self.get(x, y)));
            if same {
                continue;
            }
            out.push_str(&format!("\x1b[{};1H", y + 1));
            let mut cur: Option<(Rgb, Rgb, bool)> = None;
            for x in 0..self.w {
                let c = self.get(x, y);
                if cur != Some((c.fg, c.bg, c.bold)) {
                    out.push_str(&format!(
                        "\x1b[0;{}38;2;{};{};{};48;2;{};{};{}m",
                        if c.bold { "1;" } else { "" },
                        c.fg.0,
                        c.fg.1,
                        c.fg.2,
                        c.bg.0,
                        c.bg.1,
                        c.bg.2
                    ));
                    cur = Some((c.fg, c.bg, c.bold));
                }
                out.push(c.ch);
            }
        }
        out.push_str("\x1b[0m");
        out
    }

    /// Render as a self-contained SVG. Block characters are drawn as rectangles so that
    /// the picture does not depend on a font having them.
    #[must_use]
    pub fn to_svg(&self) -> String {
        const CW: f64 = 9.0;
        const CH: f64 = 19.0;
        #[derive(PartialEq, Clone, Copy)]
        enum Paint {
            Solid(Rgb),
            Split(Rgb, Rgb),
            Frac(Rgb, Rgb, u8),
            Line(char, Rgb),
            Text,
        }
        let hex = |c: Rgb| format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2);
        let paint = |c: Cell| match c.ch {
            ' ' => Paint::Solid(c.bg),
            '█' => Paint::Solid(c.fg),
            '▀' => Paint::Split(c.fg, c.bg),
            '▄' => Paint::Split(c.bg, c.fg),
            '▁'..='▇' => Paint::Frac(c.fg, c.bg, (c.ch as u32 - '▁' as u32 + 1) as u8),
            '─' | '━' | '┤' | '┬' => Paint::Line(c.ch, c.fg),
            _ => Paint::Text,
        };
        let (width, height) = (self.w as f64 * CW, self.h as f64 * CH);
        let mut s = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {width} {height}\" width=\"{width}\" height=\"{height}\" font-family=\"JetBrains Mono, DejaVu Sans Mono, Menlo, Consolas, monospace\" font-size=\"14.5\">\n<rect width=\"100%\" height=\"100%\" fill=\"{}\"/>\n",
            hex(BG)
        );
        for y in 0..self.h {
            let top = y as f64 * CH;
            let mut x = 0;
            while x < self.w {
                let c = self.get(x, y);
                let p = paint(c);
                let mut run = 1;
                if matches!(p, Paint::Solid(_) | Paint::Split(..)) {
                    while x + run < self.w && paint(self.get(x + run, y)) == p {
                        run += 1;
                    }
                }
                let (px, pw) = (x as f64 * CW, run as f64 * CW);
                let rect = |s: &mut String, color: Rgb, dy: f64, hh: f64| {
                    if color != BG {
                        s.push_str(&format!(
                            "<rect x=\"{px}\" y=\"{}\" width=\"{pw}\" height=\"{hh}\" fill=\"{}\"/>\n",
                            top + dy,
                            hex(color)
                        ));
                    }
                };
                match p {
                    Paint::Solid(color) => rect(&mut s, color, 0.0, CH),
                    Paint::Split(t, b) => {
                        rect(&mut s, t, 0.0, CH / 2.0);
                        rect(&mut s, b, CH / 2.0, CH / 2.0);
                    }
                    Paint::Frac(fg, bg, eighths) => {
                        rect(&mut s, bg, 0.0, CH);
                        let hh = CH * f64::from(eighths) / 8.0;
                        rect(&mut s, fg, CH - hh, hh);
                    }
                    Paint::Line(ch, color) => {
                        let (mid, thick) = (CH / 2.0, if ch == '━' { 2.5 } else { 1.0 });
                        let center = px + CW / 2.0;
                        let mut line = |x: f64, y: f64, w: f64, h: f64| {
                            s.push_str(&format!(
                                "<rect x=\"{x}\" y=\"{}\" width=\"{w}\" height=\"{h}\" fill=\"{}\"/>\n",
                                top + y,
                                hex(color)
                            ));
                        };
                        match ch {
                            '┤' => {
                                line(center - 0.5, 0.0, 1.0, CH);
                                line(px, mid - 0.5, CW / 2.0, 1.0);
                            }
                            '┬' => {
                                line(px, mid - 0.5, CW, 1.0);
                                line(center - 0.5, mid, 1.0, CH / 2.0);
                            }
                            _ => line(px, mid - thick / 2.0, CW, thick),
                        }
                    }
                    Paint::Text => {}
                }
                x += run;
            }
            // Text runs: consecutive text cells with the same colour and weight.
            let mut x = 0;
            while x < self.w {
                let c = self.get(x, y);
                if paint(c) != Paint::Text {
                    x += 1;
                    continue;
                }
                let mut run = String::new();
                let mut n = 0;
                while x + n < self.w {
                    let d = self.get(x + n, y);
                    if paint(d) != Paint::Text || d.fg != c.fg || d.bold != c.bold {
                        break;
                    }
                    run.push(d.ch);
                    n += 1;
                }
                let escaped = run.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                let weight = if c.bold { " font-weight=\"700\"" } else { "" };
                s.push_str(&format!(
                    "<text x=\"{}\" y=\"{}\" fill=\"{}\" textLength=\"{}\" lengthAdjust=\"spacingAndGlyphs\" xml:space=\"preserve\"{weight}>{escaped}</text>\n",
                    x as f64 * CW,
                    top + CH * 0.74,
                    hex(c.fg),
                    n as f64 * CW
                ));
                x += n;
            }
        }
        s.push_str("</svg>\n");
        s
    }
}

/// Everything the view shows, copied out of the running engine.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub mode: Mode,
    pub version: Version,
    pub target: String,
    pub elapsed: Duration,
    pub duration: Duration,
    pub phase: Phase,
    pub target_rate: f64,
    pub achieved_rate: f64,
    pub in_flight: u64,
    pub backlog: u64,
    pub total: u64,
    pub ok: u64,
    pub not_ok: u64,
    pub top_error: Option<(Outcome, u64)>,
    /// p50, p90, p99, p99.9 and max, each with whether it is only a lower bound.
    pub percentiles: Option<[Bounded; 5]>,
    /// Requests given up on so far (timed out, or never sent).
    pub gave_up: u64,
    pub lag_p99_us: u64,
    pub lag_limit_us: u64,
    pub threads: usize,
    pub heat: Heatmap,
    pub interrupted: bool,
}

/// Where things go in a frame of a given size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub label_w: usize,
    pub map_x: usize,
    pub map_y: usize,
    pub map_w: usize,
    /// Terminal rows of heat map; each holds two heat rows.
    pub map_h: usize,
}

pub const MIN_W: usize = 64;
pub const MIN_H: usize = 18;

impl Layout {
    #[must_use]
    pub fn new(w: usize, h: usize) -> Option<Self> {
        if w < MIN_W || h < MIN_H {
            return None;
        }
        let label_w = 8;
        Some(Self { label_w, map_x: label_w + 1, map_y: 7, map_w: w - label_w - 2, map_h: h - 7 - 5 })
    }
}

fn percentile_strip(t: &crate::stats::Timeline) -> [Bounded; 5] {
    [t.quantile(0.5), t.quantile(0.9), t.quantile(0.99), t.quantile(0.999), t.max_latency()]
}

/// Copy what the view needs out of the engine, and build the heat map for `layout`.
#[must_use]
pub fn snapshot(shared: &Shared, layout: &Layout, target: &str, history_rate: f64) -> Snapshot {
    let elapsed = shared.t0.elapsed().min(shared.shape.duration() + Duration::from_secs(3600 * 24));
    let (heat, total, ok, not_ok, top_error, percentiles, lag, gave_up) = match shared.timeline.lock() {
        Ok(t) => {
            let total = t.total_requests();
            let ok = t.outcomes.first().copied().unwrap_or(0);
            let top = Outcome::ALL
                .iter()
                .skip(1)
                .filter_map(|o| t.outcomes.get(o.index()).map(|&n| (*o, n)))
                .filter(|&(_, n)| n > 0)
                .max_by_key(|&(_, n)| n);
            let p = (!t.latency.is_empty()).then(|| percentile_strip(&t));
            let lag = if t.lag_idle.is_empty() { 0 } else { t.lag_idle.quantile(0.99) };
            (heatmap::build(&t, layout.map_w, layout.map_h * 2, None), total, ok, total - ok, top, p, lag, t.gave_up())
        }
        Err(_) => (heatmap::build(&crate::stats::Timeline::new(Duration::from_secs(1)), 1, 1, None), 0, 0, 0, None, None, 0, 0),
    };
    let released = shared.released.load(Ordering::Relaxed);
    let claimed = shared.claimed.load(Ordering::Relaxed);
    Snapshot {
        mode: shared.mode,
        version: shared.version,
        target: target.to_string(),
        elapsed,
        duration: shared.shape.duration(),
        phase: shared.phase(),
        target_rate: if shared.mode == Mode::Open { shared.shape.rate_at(elapsed) } else { 0.0 },
        achieved_rate: history_rate,
        in_flight: shared.in_flight.load(Ordering::Relaxed),
        backlog: if shared.mode == Mode::Open { released.saturating_sub(claimed) } else { 0 },
        total,
        ok,
        not_ok,
        top_error,
        percentiles,
        gave_up,
        lag_p99_us: lag,
        lag_limit_us: u64::try_from(shared.lag_limit.as_micros()).unwrap_or(u64::MAX),
        threads: tokio::runtime::Handle::try_current().map_or(0, |h| h.metrics().num_workers()),
        heat,
        interrupted: shared.cancelled(),
    }
}

fn clock(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// Draw a snapshot. `layout` must be the one the snapshot's heat map was built for.
#[must_use]
pub fn render(snap: &Snapshot, w: usize, h: usize) -> Frame {
    let mut f = Frame::new(w, h);
    let Some(layout) = Layout::new(w, h) else {
        f.text(1, 1, "terminal too small", FG, false);
        f.text(1, 2, &format!("need {MIN_W}x{MIN_H}, have {w}x{h}"), DIM, false);
        return f;
    };

    // Title.
    let mut x = f.text(1, 0, "spica", ACCENT, true);
    let proto = match snap.version {
        Version::Http1 => "HTTP/1.1",
        Version::Http2 => "HTTP/2",
    };
    let sub = format!("  {} · {} · {}", snap.mode.name(), proto, snap.target);
    let max_sub = w.saturating_sub(x + 22);
    let sub: String = sub.chars().take(max_sub).collect();
    x = f.text(x, 0, &sub, DIM, false);
    let _ = x;
    let state = match (snap.phase, snap.interrupted) {
        (_, true) => "stopping",
        (Phase::Running, _) => "running",
        (Phase::Draining, _) => "draining",
        (Phase::Finished, _) => "done",
    };
    let shown = snap.elapsed.min(snap.duration);
    f.text_right(w - 1, 0, &format!("{} / {}  {state}", clock(shown), clock(snap.duration)), FG);

    // Progress rule.
    let frac = if snap.duration.is_zero() { 1.0 } else { (shown.as_secs_f64() / snap.duration.as_secs_f64()).clamp(0.0, 1.0) };
    let filled = ((w - 2) as f64 * frac).round() as usize;
    for i in 0..w - 2 {
        let (ch, fg) = if i < filled { ('━', ACCENT) } else { ('─', FAINT) };
        f.set(1 + i, 1, Cell { ch, fg, bg: BG, bold: false });
    }

    // Numbers.
    let label = |f: &mut Frame, x: usize, y: usize, k: &str, v: &str, vc: Rgb| -> usize {
        let x = f.text(x, y, k, DIM, false);
        let x = f.text(x + 1, y, v, vc, false);
        x + 3
    };
    let mut x = 1;
    if snap.mode == Mode::Open {
        x = label(&mut f, x, 2, "target", &format!("{:.0}/s", snap.target_rate), FG);
    }
    x = label(&mut f, x, 2, "achieved", &format!("{:.0} ok/s", snap.achieved_rate), FG);
    x = label(&mut f, x, 2, "in flight", &fmt_count(snap.in_flight), FG);
    if snap.mode == Mode::Open {
        let _ = label(&mut f, x, 2, "backlog", &fmt_count(snap.backlog), if snap.backlog > 0 { WHITE } else { FG });
    }
    let mut x = 1;
    match snap.percentiles {
        Some(p) => {
            for (k, v) in ["p50", "p90", "p99", "p99.9", "max"].iter().zip(p) {
                let shown = format!("{}{}", if v.lower_bound { ">" } else { "" }, fmt_us(v.us));
                x = label(&mut f, x, 3, k, &shown, if *k == "p99" { WHITE } else { FG });
            }
            if snap.gave_up > 0 {
                f.text(x, 3, &format!("> at least: {} did not finish", fmt_count(snap.gave_up)), DIM, false);
            }
        }
        None => {
            f.text(x, 3, "waiting for the first response", DIM, false);
        }
    }
    let mut x = 1;
    x = label(&mut f, x, 4, "requests", &fmt_count(snap.total), FG);
    x = label(&mut f, x, 4, "ok", &fmt_count(snap.ok), FG);
    let pct = if snap.total == 0 { 0.0 } else { snap.not_ok as f64 * 100.0 / snap.total as f64 };
    x = label(&mut f, x, 4, "not ok", &format!("{} ({pct:.2}%)", fmt_count(snap.not_ok)), if snap.not_ok > 0 { WHITE } else { FG });
    if let Some((o, n)) = snap.top_error {
        f.text(x, 4, &format!("{} {}", o.name(), fmt_count(n)), WHITE, false);
    }

    // Heat map.
    let title = match snap.mode {
        Mode::Open => "latency from due time, log scale  ·  brightness: share of each column  ·  white: p99, grey: p50",
        Mode::Closed => "latency from send, log scale  ·  closed loop hides stalls: compare with open loop",
    };
    let title: String = title.chars().take(w.saturating_sub(2)).collect();
    f.text(1, 6, &title, DIM, false);
    draw_heat(&mut f, snap, &layout);

    // Strips under the map.
    let strip_y = layout.map_y + layout.map_h;
    f.text(1, strip_y, "errors", DIM, false);
    f.text(1, strip_y + 1, "done", DIM, false);
    let heat = &snap.heat;
    let max_err = heat.errors.iter().copied().max().unwrap_or(0);
    let max_fin = heat.finished.iter().copied().max().unwrap_or(0);
    for x in 0..layout.map_w {
        let c = x * heat.cols.max(1) / layout.map_w;
        let e = heat.errors.get(c).copied().unwrap_or(0);
        if e > 0 {
            let t = (e as f64).ln_1p() / (max_err as f64).ln_1p().max(1e-9);
            f.set(layout.map_x + x, strip_y, Cell { ch: '█', fg: lerp(MID, WHITE, t), bg: BG, bold: false });
        }
        let fin = heat.finished.get(c).copied().unwrap_or(0);
        if fin > 0 && max_fin > 0 {
            const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
            let i = ((fin as f64 / max_fin as f64) * 7.999) as usize;
            f.set(layout.map_x + x, strip_y + 1, Cell { ch: BARS.get(i).copied().unwrap_or('█'), fg: MID, bg: BG, bold: false });
        }
    }
    // Time axis.
    let axis_y = strip_y + 2;
    let total_s = snap.duration.as_secs_f64().max(1e-9);
    for c in 0..layout.map_w {
        f.set(layout.map_x + c, axis_y, Cell { ch: '─', fg: FAINT, bg: BG, bold: false });
    }
    let ticks = (layout.map_w / 14).clamp(1, 8);
    for i in 0..=ticks {
        let at = i as f64 / ticks as f64;
        let col = ((layout.map_w - 1) as f64 * at).round() as usize;
        let text = format!("{:.0}s", total_s * at);
        let start = (layout.map_x + col).saturating_sub(if i == ticks { text.len().saturating_sub(1) } else { 0 });
        f.set(layout.map_x + col, axis_y, Cell { ch: '┬', fg: DIM, bg: BG, bold: false });
        if axis_y + 1 < h {
            f.text(start, axis_y + 1, &text, DIM, false);
        }
    }
    let now_col = ((layout.map_w - 1) as f64 * frac).round() as usize;
    if snap.phase != Phase::Finished {
        f.set(layout.map_x + now_col, axis_y, Cell { ch: '▲', fg: ACCENT, bg: BG, bold: false });
    }

    // Generator health and footer.
    let lag = fmt_us(snap.lag_p99_us);
    let late = snap.mode == Mode::Open && snap.lag_p99_us > snap.lag_limit_us;
    let mut x = f.text(1, h - 1, "generator ", DIM, false);
    if late {
        x = f.text(x, h - 1, "LATE", WHITE, true);
        x = f.text(
            x,
            h - 1,
            &format!(" start lag p99 {lag} is over the {} limit: results may be unreliable", fmt_us(snap.lag_limit_us)),
            FG,
            false,
        );
    } else if snap.mode == Mode::Open {
        x = f.text(x, h - 1, "on schedule", ACCENT, false);
        x = f.text(x, h - 1, &format!("  start lag p99 {lag}"), DIM, false);
    } else {
        x = f.text(x, h - 1, "closed loop: no schedule to keep", DIM, false);
    }
    let _ = x;
    f.text_right(w - 1, h - 1, "q  stop", DIM);
    f
}

fn draw_heat(f: &mut Frame, snap: &Snapshot, layout: &Layout) {
    let heat = &snap.heat;
    if heat.cols == 0 {
        return;
    }
    // The run's time axis spans the whole map; columns not reached yet stay blank.
    // When there are fewer intervals than screen columns, each interval is drawn wider.
    for ty in 0..layout.map_h {
        let hi_row = heat.rows.saturating_sub(1 + ty * 2);
        let lo_row = heat.rows.saturating_sub(2 + ty * 2);
        for x in 0..layout.map_w {
            let c = x * heat.cols / layout.map_w;
            let max = heat.column_max(c);
            let cell_color = |row: usize, trace: Option<Rgb>| -> Rgb {
                if let Some(t) = trace {
                    return t;
                }
                let n = heat.cell(c, row);
                if n == 0 || max == 0 {
                    return BG;
                }
                heat_color((f64::from(n).ln_1p() / f64::from(max).ln_1p()).max(0.12))
            };
            let trace = |row: usize| -> Option<Rgb> {
                if heat.p99_row.get(c).copied().flatten() == Some(row) {
                    Some(WHITE)
                } else if heat.p50_row.get(c).copied().flatten() == Some(row) {
                    Some(MID)
                } else {
                    None
                }
            };
            let top = cell_color(hi_row, trace(hi_row));
            let bottom = if heat.rows >= 2 + ty * 2 { cell_color(lo_row, trace(lo_row)) } else { BG };
            if top != BG || bottom != BG {
                f.set(layout.map_x + x, layout.map_y + ty, Cell { ch: '▀', fg: top, bg: bottom, bold: false });
            }
        }
    }
    // Latency axis labels.
    let mut last = usize::MAX;
    for tick in heatmap::nice_ticks(heat.lo, heat.hi) {
        let row = heat.row_of(tick);
        let ty = (heat.rows - 1 - row) / 2;
        if ty >= layout.map_h || ty == last {
            continue;
        }
        last = ty;
        let label = fmt_us(tick);
        f.text_right(layout.label_w, layout.map_y + ty, &label, DIM);
        f.set(layout.label_w, layout.map_y + ty, Cell { ch: '┤', fg: FAINT, bg: BG, bold: false });
    }
}

/// Puts the terminal into the alternate screen with raw input, and puts it back on drop.
#[derive(Debug)]
pub struct TermGuard {
    active: bool,
}

fn restore_terminal() {
    let mut out = io::stdout();
    let _ = execute!(out, cursor::Show, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    let _ = out.flush();
}

impl TermGuard {
    pub fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        if let Err(e) = execute!(out, EnterAlternateScreen, cursor::Hide) {
            restore_terminal();
            return Err(e);
        }
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
        Ok(Self { active: true })
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            restore_terminal();
        }
    }
}

/// Show the run live until it ends or the user stops it. Returns the result.
pub async fn drive(running: Running, target: &str) -> io::Result<RunResult> {
    let shared = running.shared.clone();
    let guard = TermGuard::enter()?;
    let mut join = tokio::spawn(running.finish());
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut prev: Option<Frame> = None;
    let mut window: std::collections::VecDeque<(Instant, u64)> = std::collections::VecDeque::new();
    let mut stop = Box::pin(crate::shutdown_signal());
    let mut stopping = false;
    let result = loop {
        tokio::select! {
            r = &mut join => break r,
            () = &mut stop, if !stopping => {
                stopping = true;
                shared.cancel();
            }
            _ = tick.tick() => {
                while event::poll(Duration::ZERO).unwrap_or(false) {
                    match event::read() {
                        Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => {
                            let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                            if ctrl_c || matches!(k.code, KeyCode::Char('q' | 'Q') | KeyCode::Esc) {
                                shared.cancel();
                            }
                        }
                        Ok(Event::Resize(..)) => prev = None,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                let ok = shared.timeline.lock().map_or(0, |t| t.outcomes.first().copied().unwrap_or(0));
                let now = Instant::now();
                window.push_back((now, ok));
                while window.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(2)) {
                    window.pop_front();
                }
                let rate = match (window.front(), window.back()) {
                    (Some((t0, n0)), Some((t1, n1))) if t1 > t0 => (n1 - n0) as f64 / t1.duration_since(*t0).as_secs_f64(),
                    _ => 0.0,
                };
                let (w, h) = terminal::size().map_or((80, 24), |(w, h)| (usize::from(w), usize::from(h)));
                let layout = Layout::new(w, h).unwrap_or(Layout { label_w: 8, map_x: 9, map_y: 7, map_w: 1, map_h: 1 });
                let frame = render(&snapshot(&shared, &layout, target, rate), w, h);
                let mut out = io::stdout().lock();
                let _ = out.write_all(frame.to_ansi(prev.as_ref()).as_bytes());
                let _ = out.flush();
                prev = Some(frame);
            }
        }
    };
    drop(guard);
    result.map_err(|e| io::Error::other(e.to_string()))
}

/// Render the final state of a finished run as a frame of the given size.
#[must_use]
pub fn final_frame(result: &RunResult, target: &str, lag_limit: Duration, w: usize, h: usize) -> Frame {
    let layout = Layout::new(w, h).unwrap_or(Layout { label_w: 8, map_x: 9, map_y: 7, map_w: 1, map_h: 1 });
    let t = &result.timeline;
    let ok = t.outcomes.first().copied().unwrap_or(0);
    let total = t.total_requests();
    let snap = Snapshot {
        mode: result.mode,
        version: result.version,
        target: target.to_string(),
        elapsed: result.shape.duration(),
        duration: result.shape.duration(),
        phase: Phase::Finished,
        target_rate: if result.mode == Mode::Open {
            result.shape.rate_at(result.shape.duration().saturating_sub(Duration::from_millis(1)))
        } else {
            0.0
        },
        achieved_rate: ok as f64 / result.elapsed.as_secs_f64().max(1e-9),
        in_flight: 0,
        backlog: 0,
        total,
        ok,
        not_ok: total - ok,
        top_error: Outcome::ALL
            .iter()
            .skip(1)
            .filter_map(|o| t.outcomes.get(o.index()).map(|&n| (*o, n)))
            .filter(|&(_, n)| n > 0)
            .max_by_key(|&(_, n)| n),
        percentiles: (!t.latency.is_empty()).then(|| percentile_strip(t)),
        gave_up: t.gave_up(),
        lag_p99_us: if t.lag_idle.is_empty() { 0 } else { t.lag_idle.quantile(0.99) },
        lag_limit_us: u64::try_from(lag_limit.as_micros()).unwrap_or(u64::MAX),
        threads: result.health.worker_threads,
        heat: heatmap::build(t, layout.map_w, layout.map_h * 2, None),
        interrupted: result.interrupted,
    };
    render(&snap, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{Sample, StartKind, Timeline};

    fn snap_with(samples: &[(u32, u64)], layout: &Layout) -> Snapshot {
        let mut t = Timeline::new(Duration::from_secs(10));
        for &(i, l) in samples {
            t.record(&Sample {
                interval: i,
                done_interval: i,
                outcome: Outcome::Ok,
                latency_us: l,
                start_delay_us: 0,
                start_kind: StartKind::None,
                bytes: 0,
            });
        }
        Snapshot {
            mode: Mode::Open,
            version: Version::Http1,
            target: "http://127.0.0.1:1/".into(),
            elapsed: Duration::from_secs(5),
            duration: Duration::from_secs(10),
            phase: Phase::Running,
            target_rate: 500.0,
            achieved_rate: 499.0,
            in_flight: 3,
            backlog: 0,
            total: t.total_requests(),
            ok: t.total_requests(),
            not_ok: 0,
            top_error: None,
            percentiles: Some([1000, 2000, 3000, 4000, 5000].map(|us| Bounded { us, lower_bound: false })),
            gave_up: 0,
            lag_p99_us: 120,
            lag_limit_us: 5000,
            threads: 4,
            heat: heatmap::build(&t, layout.map_w, layout.map_h * 2, None),
            interrupted: false,
        }
    }

    #[test]
    fn renders_at_many_sizes_without_panicking() {
        for (w, h) in [(0, 0), (1, 1), (10, 5), (63, 30), (64, 18), (80, 24), (120, 40), (300, 100)] {
            let layout = Layout::new(w, h).unwrap_or(Layout { label_w: 8, map_x: 9, map_y: 7, map_w: 1, map_h: 1 });
            let samples: Vec<(u32, u64)> = (0..100).map(|i| (i, 500 + u64::from(i) * 37)).collect();
            let frame = render(&snap_with(&samples, &layout), w, h);
            assert_eq!((frame.w, frame.h), (w, h));
            let _ = frame.to_ansi(None);
            let _ = frame.to_svg();
        }
    }

    #[test]
    fn small_terminal_gets_a_message() {
        let layout = Layout { label_w: 8, map_x: 9, map_y: 7, map_w: 1, map_h: 1 };
        let frame = render(&snap_with(&[], &layout), 40, 10);
        assert!(frame.row_text(1).contains("too small"));
    }

    #[test]
    fn frame_shows_the_numbers() {
        let layout = Layout::new(100, 30).unwrap();
        let samples: Vec<(u32, u64)> = (0..100).map(|i| (i, 1000)).collect();
        let frame = render(&snap_with(&samples, &layout), 100, 30);
        assert!(frame.row_text(0).contains("spica"));
        assert!(frame.row_text(0).contains("open-loop"));
        assert!(frame.row_text(2).contains("achieved"));
        assert!(frame.row_text(3).contains("p99"));
        assert!(frame.row_text(29).contains("on schedule"));
    }

    #[test]
    fn lower_bound_percentiles_are_marked_in_the_view() {
        let layout = Layout::new(120, 30).unwrap();
        let mut snap = snap_with(&[(0, 1000)], &layout);
        snap.percentiles = Some([
            Bounded { us: 1000, lower_bound: false },
            Bounded { us: 2000, lower_bound: false },
            Bounded { us: 10_000_000, lower_bound: true },
            Bounded { us: 10_000_000, lower_bound: true },
            Bounded { us: 10_000_000, lower_bound: true },
        ]);
        snap.gave_up = 12;
        let row = render(&snap, 120, 30).row_text(3);
        assert!(row.contains("p99 >10.0s"), "{row}");
        assert!(row.contains("p50 1.00ms"), "{row}");
        assert!(row.contains("12 did not finish"), "{row}");
    }

    #[test]
    fn unchanged_rows_are_not_resent() {
        let layout = Layout::new(80, 24).unwrap();
        let a = render(&snap_with(&[(0, 1000)], &layout), 80, 24);
        assert!(a.to_ansi(Some(&a)).len() < 10);
        assert!(a.to_ansi(None).len() > 1000);
    }

    #[test]
    fn svg_is_well_formed_enough() {
        let layout = Layout::new(80, 24).unwrap();
        let svg = render(&snap_with(&[(0, 1000), (50, 90_000)], &layout), 80, 24).to_svg();
        assert!(svg.starts_with("<svg") && svg.trim_end().ends_with("</svg>"));
        assert_eq!(svg.matches("<svg").count(), 1);
        assert!(!svg.contains("&&"));
    }
}
