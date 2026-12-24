//! Command-line arguments.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

/// An HTTP load tester that tells the truth about latency.
///
/// Open-loop by default: requests leave on a schedule and latency counts from the moment each was due.
#[derive(Debug, Parser)]
#[command(name = "spica", version, about, max_term_width = 100)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Send load to a target and report latency.
    Run(Box<RunArgs>),
    /// Start a local test server with programmed delays and stalls.
    Serve(ServeArgs),
}

#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
  spica run http://127.0.0.1:8080/ --rate 500 --duration 30s
  spica run http://127.0.0.1:8080/ --shape ramp:100..2000 --assert 'p99 < 50ms' --assert 'errors < 0.1%'
  spica run --scenario checkout.toml --html report.html --json report.json

Exit codes: 0 pass, 1 an assertion failed, 2 bad usage or configuration,
3 the generator could not keep its schedule (result unreliable), 130 interrupted.")]
pub(crate) struct RunArgs {
    /// Target URL (http or https). Loopback targets run directly; anything else needs --allow-remote.
    pub url: Option<String>,

    /// Scenario file (TOML). Command-line options override it.
    #[arg(short, long, value_name = "FILE")]
    pub scenario: Option<PathBuf>,

    /// Constant request rate per second (open loop).
    #[arg(short, long, value_name = "N")]
    pub rate: Option<f64>,

    /// Load shape over the duration: constant:N, ramp:A..B, step:A,B,C or spike:base=N,peak=N,at=10s,for=2s.
    #[arg(long, value_name = "SPEC")]
    pub shape: Option<String>,

    /// Closed loop: each connection sends as fast as it can. Hides stalls; for comparison and peak throughput.
    #[arg(long)]
    pub closed: bool,

    /// How long the schedule lasts, such as 30s or 5m. Default 10s.
    #[arg(short, long, value_name = "TIME")]
    pub duration: Option<String>,

    /// TCP connections (the most requests in flight, for HTTP/1.1). Default 64.
    #[arg(short, long, value_name = "N")]
    pub connections: Option<usize>,

    /// Concurrent requests per connection for HTTP/2. Default 8.
    #[arg(long, value_name = "N")]
    pub streams: Option<usize>,

    /// HTTP version: auto (ALPN, else 1.1), 1 or 2. Plain http:// with 2 uses prior knowledge.
    #[arg(long, value_name = "VERSION")]
    pub http: Option<String>,

    /// Request method. Default GET.
    #[arg(short = 'X', long, value_name = "METHOD")]
    pub method: Option<String>,

    /// Add a request header, "name: value". Repeatable.
    #[arg(short = 'H', long, value_name = "LINE")]
    pub header: Vec<String>,

    /// Request body.
    #[arg(long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Per-request timeout, counted from the send. Default 10s.
    #[arg(long, value_name = "TIME")]
    pub timeout: Option<String>,

    /// Connection timeout. Default 5s.
    #[arg(long, value_name = "TIME")]
    pub connect_timeout: Option<String>,

    /// How long to keep working off a backlog after the schedule ends. Default 5s.
    #[arg(long, value_name = "TIME")]
    pub drain: Option<String>,

    /// Mark the run unreliable if generator lag at p99 exceeds this. Default 5ms.
    #[arg(long, value_name = "TIME")]
    pub lag_limit: Option<String>,

    /// Pass/fail condition, such as "p99 < 50ms", "errors < 0.1%", "rps >= 900". Repeatable.
    #[arg(short, long = "assert", value_name = "EXPR")]
    pub assert: Vec<String>,

    /// Write the full result as JSON.
    #[arg(long, value_name = "FILE")]
    pub json: Option<PathBuf>,

    /// Write a self-contained HTML report with the heat map.
    #[arg(long, value_name = "FILE")]
    pub html: Option<PathBuf>,

    /// Write the final terminal frame as an SVG.
    #[arg(long, value_name = "FILE")]
    pub svg: Option<PathBuf>,

    /// Never use the live terminal view; print plain progress lines.
    #[arg(long)]
    pub no_tui: bool,

    /// No progress lines in plain mode.
    #[arg(short, long)]
    pub quiet: bool,

    /// Allow a target that is not loopback. By passing this you state that you own the target or have permission to test it.
    #[arg(long)]
    pub allow_remote: bool,

    /// Highest request rate allowed. Non-loopback targets default to 500/s.
    #[arg(long, value_name = "N")]
    pub rate_ceiling: Option<f64>,

    /// Extra CA certificate (PEM) to trust for https targets.
    #[arg(long, value_name = "FILE")]
    pub ca_file: Option<PathBuf>,

    /// Worker threads for the generator. Default: half the cores, at most 8.
    #[arg(long, value_name = "N")]
    pub threads: Option<usize>,
}

#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
  spica serve --addr 127.0.0.1:8080 --delay fixed:5ms
  spica serve --delay pattern:2ms*90,20ms*9,100ms*1 --stall at=3s,for=1s")]
pub(crate) struct ServeArgs {
    /// Address to listen on. Only loopback addresses are accepted.
    #[arg(long, default_value = "127.0.0.1:8080")]
    pub addr: String,

    /// Response delay: fixed:5ms, uniform:1ms..9ms or pattern:2ms*90,20ms*9,100ms*1 (a repeating table).
    #[arg(long, value_name = "SPEC")]
    pub delay: Option<String>,

    /// A window, counted from the first request, in which no response completes: at=3s,for=1s.
    #[arg(long, value_name = "SPEC")]
    pub stall: Option<String>,

    /// Response body size in bytes.
    #[arg(long, default_value_t = 2)]
    pub body_bytes: usize,

    /// Speak HTTP/2 over plain TCP instead of HTTP/1.1.
    #[arg(long)]
    pub http2: bool,
}
