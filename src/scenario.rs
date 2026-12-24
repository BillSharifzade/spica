//! Scenario files and the merge of file, command line and defaults into a plan.

use std::path::{Path, PathBuf};
use std::time::Duration;

use http::Method;
use serde::Deserialize;

use crate::assertion::Assertion;
use crate::client::Proto;
use crate::engine::{Mode, RunConfig};
use crate::shape::{Segment, Shape};
use crate::units::parse_duration;
use crate::workload::RequestSpec;

const MAX_SCENARIO_BYTES: u64 = 1024 * 1024;

/// One stage of a custom shape in a scenario file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    /// Constant rate for the stage.
    pub rate: Option<f64>,
    /// Starting rate of a ramp (with `to`).
    pub from: Option<f64>,
    pub to: Option<f64>,
    /// How long the stage lasts, such as `10s`.
    #[serde(rename = "for")]
    pub length: String,
}

/// A scenario file, as written in TOML.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub name: Option<String>,
    pub target: Option<String>,
    pub method: Option<String>,
    /// `"name: value"` lines.
    #[serde(default)]
    pub headers: Vec<String>,
    pub body: Option<String>,
    pub duration: Option<String>,
    pub rate: Option<f64>,
    /// `ramp:100..1000`, `step:100,500`, `spike:base=100,peak=900,at=5s,for=2s`.
    pub shape: Option<String>,
    #[serde(default)]
    pub stage: Vec<Stage>,
    /// `open` or `closed`.
    pub mode: Option<String>,
    pub connections: Option<usize>,
    pub streams: Option<usize>,
    /// `auto`, `1` or `2`.
    pub http: Option<String>,
    pub timeout: Option<String>,
    #[serde(default)]
    pub assert: Vec<String>,
    pub ca_file: Option<PathBuf>,
}

impl Scenario {
    pub fn load(path: &Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("cannot read scenario {}: {e}", path.display()))?;
        if meta.len() > MAX_SCENARIO_BYTES {
            return Err(format!("scenario {} is larger than 1 MiB", path.display()));
        }
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read scenario {}: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }
}

/// Settings given on the command line. Anything set here overrides the scenario file.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub target: Option<String>,
    pub method: Option<String>,
    pub headers: Vec<String>,
    pub body: Option<String>,
    pub duration: Option<String>,
    pub rate: Option<f64>,
    pub shape: Option<String>,
    pub closed: bool,
    pub connections: Option<usize>,
    pub streams: Option<usize>,
    pub http: Option<String>,
    pub timeout: Option<String>,
    pub connect_timeout: Option<String>,
    pub drain: Option<String>,
    pub lag_limit: Option<String>,
    pub assertions: Vec<String>,
    pub ca_file: Option<PathBuf>,
}

/// Everything needed to run, before the target is resolved.
#[derive(Debug, Clone)]
pub struct Plan {
    pub name: Option<String>,
    pub url: String,
    pub spec: RequestSpec,
    pub run: RunConfig,
    pub assertions: Vec<Assertion>,
    pub ca_file: Option<PathBuf>,
}

fn parse_header(line: &str) -> Result<(&str, &str), String> {
    let (k, v) = line.split_once(':').ok_or_else(|| format!("header {line:?} must look like \"name: value\""))?;
    Ok((k.trim(), v.trim()))
}

fn stage_segment(s: &Stage) -> Result<Segment, String> {
    let duration = parse_duration(&s.length)?;
    match (s.rate, s.from, s.to) {
        (Some(r), None, None) => Ok(Segment { duration, from: r, to: r }),
        (None, Some(a), Some(b)) => Ok(Segment { duration, from: a, to: b }),
        _ => Err("each stage needs either rate, or both from and to".into()),
    }
}

impl Plan {
    pub fn build(scenario: Scenario, o: Overrides) -> Result<Self, String> {
        let url = o.target.or(scenario.target).ok_or("no target URL: give one on the command line or in the scenario")?;
        let method = o.method.or(scenario.method).unwrap_or_else(|| "GET".into());
        let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes()).map_err(|_| format!("invalid method {method:?}"))?;
        let (_, _, _, _, path) = crate::target::parse_url(&url).map_err(|e| e.to_string())?;
        let mut spec = RequestSpec::new(method, path.as_str()).map_err(|e| e.to_string())?;
        spec = spec.header("user-agent", concat!("spica/", env!("CARGO_PKG_VERSION"))).map_err(|e| e.to_string())?;
        // Command-line headers come after the file's and replace same-named ones.
        for line in scenario.headers.iter().chain(o.headers.iter()) {
            let (k, v) = parse_header(line)?;
            spec = spec.header(k, v).map_err(|e| e.to_string())?;
        }
        if let Some(body) = o.body.or(scenario.body) {
            spec = spec.body(body.into_bytes());
        }

        let closed = o.closed || o.rate.is_none() && o.shape.is_none() && scenario.mode.as_deref() == Some("closed");
        let mode = if closed { Mode::Closed } else { Mode::Open };
        let duration = match o.duration.or(scenario.duration) {
            Some(d) => Some(parse_duration(&d)?),
            None => None,
        };
        let shape = if mode == Mode::Closed {
            Shape::constant(1000.0, duration.unwrap_or(Duration::from_secs(10))).map_err(|e| e.to_string())?
        } else if let Some(r) = o.rate {
            Shape::constant(r, duration.unwrap_or(Duration::from_secs(10))).map_err(|e| e.to_string())?
        } else if let Some(spec) = o.shape.or(scenario.shape.clone()) {
            Shape::parse(&spec, duration.unwrap_or(Duration::from_secs(10))).map_err(|e| e.to_string())?
        } else if !scenario.stage.is_empty() {
            let segs = scenario.stage.iter().map(stage_segment).collect::<Result<Vec<_>, _>>()?;
            Shape::new(segs).map_err(|e| e.to_string())?
        } else if let Some(r) = scenario.rate {
            Shape::constant(r, duration.unwrap_or(Duration::from_secs(10))).map_err(|e| e.to_string())?
        } else {
            return Err("open-loop needs a load: use --rate, --shape or --closed (or set rate, shape or stage in the scenario)".into());
        };

        let proto = match o.http.or(scenario.http).as_deref() {
            None | Some("auto") => Proto::Auto,
            Some("1" | "1.1") => Proto::Http1,
            Some("2") => Proto::Http2,
            Some(other) => return Err(format!("unknown --http value {other:?}; use auto, 1 or 2")),
        };
        let dur = |v: Option<String>, d: Duration| -> Result<Duration, String> { v.map_or(Ok(d), |s| parse_duration(&s)) };
        let run = RunConfig {
            mode,
            shape,
            connections: o.connections.or(scenario.connections).unwrap_or(64),
            streams: o.streams.or(scenario.streams).unwrap_or(8),
            proto,
            timeout: dur(o.timeout.or(scenario.timeout), Duration::from_secs(10))?,
            connect_timeout: dur(o.connect_timeout, Duration::from_secs(5))?,
            drain: dur(o.drain, Duration::from_secs(5))?,
            lag_limit: dur(o.lag_limit, Duration::from_millis(5))?,
        };
        run.validate().map_err(|e| e.to_string())?;
        let assertions = scenario.assert.iter().chain(o.assertions.iter()).map(|a| Assertion::parse(a)).collect::<Result<Vec<_>, _>>()?;
        Ok(Self { name: scenario.name, url, spec, run, assertions, ca_file: o.ca_file.or(scenario.ca_file) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(toml: &str, o: Overrides) -> Result<Plan, String> {
        Plan::build(Scenario::parse(toml)?, o)
    }

    #[test]
    fn minimal_cli_plan() {
        let o = Overrides {
            target: Some("http://127.0.0.1:9/x?y=1".into()),
            rate: Some(200.0),
            duration: Some("5s".into()),
            ..Overrides::default()
        };
        let p = plan("", o).unwrap();
        assert_eq!(p.run.shape.total_requests(), 1000);
        assert_eq!(p.spec.path.as_str(), "/x?y=1");
        assert_eq!(p.run.mode, Mode::Open);
    }

    #[test]
    fn scenario_file_with_stages_and_assertions() {
        let t = r#"
            name = "checkout"
            target = "http://127.0.0.1:9/"
            headers = ["accept: application/json"]
            assert = ["p99 < 50ms", "errors < 0.1%"]
            [[stage]]
            from = 0
            to = 100
            for = "4s"
            [[stage]]
            rate = 100
            for = "6s"
        "#;
        let p = plan(t, Overrides::default()).unwrap();
        assert_eq!(p.run.shape.segments().len(), 2);
        assert_eq!(p.run.shape.total_requests(), 200 + 600);
        assert_eq!(p.assertions.len(), 2);
        assert_eq!(p.name.as_deref(), Some("checkout"));
        assert_eq!(p.spec.headers.get("accept").unwrap(), "application/json");
    }

    #[test]
    fn command_line_wins_over_the_file() {
        let t = "target = \"http://127.0.0.1:9/\"\nrate = 10\nconnections = 3\n";
        let o = Overrides { rate: Some(50.0), connections: Some(7), duration: Some("2s".into()), ..Overrides::default() };
        let p = plan(t, o).unwrap();
        assert_eq!(p.run.connections, 7);
        assert_eq!(p.run.shape.total_requests(), 100);
    }

    #[test]
    fn closed_mode_needs_no_rate() {
        let o = Overrides { target: Some("http://127.0.0.1:9/".into()), closed: true, ..Overrides::default() };
        assert_eq!(plan("", o).unwrap().run.mode, Mode::Closed);
    }

    #[test]
    fn rejects_bad_input() {
        let ok = || Overrides { target: Some("http://127.0.0.1:9/".into()), rate: Some(1.0), ..Overrides::default() };
        assert!(plan("", Overrides::default()).is_err(), "no target");
        assert!(plan("", Overrides { rate: None, ..ok() }).is_err(), "no load");
        assert!(plan("surprise = 1", ok()).is_err(), "unknown key");
        assert!(plan("[[stage]]\nrate = 1\nfrom = 2\nfor = \"1s\"", Overrides { rate: None, ..ok() }).is_err());
        assert!(plan("", Overrides { method: Some("NOT A METHOD".into()), ..ok() }).is_err());
        assert!(plan("", Overrides { headers: vec!["nocolon".into()], ..ok() }).is_err());
        assert!(plan("", Overrides { http: Some("3".into()), ..ok() }).is_err());
        assert!(plan("", Overrides { assertions: vec!["p99 ~ 3".into()], ..ok() }).is_err());
        assert!(plan("", Overrides { connections: Some(0), ..ok() }).is_err());
        assert!(plan("", Overrides { target: Some("ftp://x".into()), ..ok() }).is_err());
    }
}
