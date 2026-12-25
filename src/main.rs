#![forbid(unsafe_code)]

mod cli;

use std::io::IsTerminal;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;

use cli::{Cli, Command, RunArgs, ServeArgs};
use spica::client::Connector;
use spica::demo::{Delay, Demo, DemoConfig, Stall};
use spica::engine::{self, Mode, Phase, RunResult, Running};
use spica::report::{self, Report, Style};
use spica::scenario::{Overrides, Plan, Scenario};
use spica::target::{Limits, Target};
use spica::units::{fmt_count, fmt_us};
use spica::workload::Static;
use spica::{html, tui};

const EXIT_ASSERTION: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_UNRELIABLE: u8 = 3;
const EXIT_INTERRUPTED: u8 = 130;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Run(args) => run(*args),
        Command::Serve(args) => serve(&args),
    }
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("spica: {msg}");
    ExitCode::from(EXIT_USAGE)
}

fn runtime(threads: usize) -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads.clamp(1, 64))
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the async runtime: {e}"))
}

fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 8))
}

fn serve(args: &ServeArgs) -> ExitCode {
    let addr: std::net::SocketAddr = match args.addr.parse() {
        Ok(a) => a,
        Err(e) => return fail(&format!("bad --addr {:?}: {e}", args.addr)),
    };
    if !spica::target::is_loopback(addr.ip()) {
        return fail("the demo server only binds to loopback addresses");
    }
    let delay = match args.delay.as_deref().map(Delay::parse).transpose() {
        Ok(d) => d.unwrap_or(Delay::Fixed(Duration::ZERO)),
        Err(e) => return fail(&e),
    };
    let stall = match args.stall.as_deref().map(Stall::parse).transpose() {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    if args.body_bytes > 16 * 1024 * 1024 {
        return fail("--body-bytes may be at most 16777216");
    }
    let rt = match runtime(2) {
        Ok(rt) => rt,
        Err(e) => return fail(&e),
    };
    rt.block_on(async {
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => return fail(&format!("cannot listen on {addr}: {e}")),
        };
        let cfg = DemoConfig { delay, stall, body_bytes: args.body_bytes, http2: args.http2 };
        let mut server = Demo::start(listener, cfg);
        println!("spica demo server listening on http://{}", server.addr);
        tokio::select! {
            () = spica::shutdown_signal() => {}
            () = server.run_forever() => {}
        }
        ExitCode::SUCCESS
    })
}

fn run(args: RunArgs) -> ExitCode {
    let scenario = match &args.scenario {
        Some(path) => match Scenario::load(path) {
            Ok(s) => s,
            Err(e) => return fail(&e),
        },
        None => Scenario::default(),
    };
    let overrides = Overrides {
        target: args.url.clone(),
        method: args.method.clone(),
        headers: args.header.clone(),
        body: args.body.clone(),
        duration: args.duration.clone(),
        rate: args.rate,
        shape: args.shape.clone(),
        closed: args.closed,
        connections: args.connections,
        streams: args.streams,
        http: args.http.clone(),
        timeout: args.timeout.clone(),
        connect_timeout: args.connect_timeout.clone(),
        drain: args.drain.clone(),
        lag_limit: args.lag_limit.clone(),
        assertions: args.assert.clone(),
        ca_file: args.ca_file.clone(),
    };
    let plan = match Plan::build(scenario, overrides) {
        Ok(p) => p,
        Err(e) => return fail(&e),
    };
    let rt = match runtime(args.threads.unwrap_or_else(default_threads)) {
        Ok(rt) => rt,
        Err(e) => return fail(&e),
    };
    rt.block_on(run_plan(plan, &args))
}

async fn run_plan(plan: Plan, args: &RunArgs) -> ExitCode {
    let target = match Target::resolve(&plan.url, args.allow_remote).await {
        Ok(t) => t,
        Err(e) => return fail(&e.to_string()),
    };
    let limits = Limits::for_target(&target, args.rate_ceiling);
    if limits.open_loop_only && plan.run.mode == Mode::Closed {
        return fail("closed-loop mode has no rate limit, so it only runs against loopback targets");
    }
    if plan.run.connections > limits.max_connections || plan.run.streams > limits.max_streams {
        return fail(&format!(
            "this target allows at most {} connections and {} streams per connection",
            limits.max_connections, limits.max_streams
        ));
    }
    if let Some(ceiling) = limits.rate_ceiling
        && plan.run.mode == Mode::Open
        && plan.run.shape.peak_rate() > ceiling
    {
        return fail(&format!(
            "the load peaks at {} req/s, above the ceiling of {ceiling} req/s for this target; pass --rate-ceiling to raise it only if you are sure the target can take it",
            plan.run.shape.peak_rate()
        ));
    }
    if !target.loopback {
        eprintln!(
            "spica: {} is not a loopback address. --allow-remote means you state that you own it or have permission to load test it.",
            target.addr.ip()
        );
    }
    let target = Arc::new(target);
    let connector = match Connector::new(target.clone(), plan.ca_file.as_deref(), plan.run.connect_timeout) {
        Ok(c) => Arc::new(c),
        Err(e) => return fail(&e.to_string()),
    };
    let workload = Arc::new(Static::new(plan.spec.clone()));
    let lag_limit = plan.run.lag_limit;
    let running = match engine::launch(plan.run.clone(), connector, workload).await {
        Ok(r) => r,
        Err(e) => return fail(&e.to_string()),
    };

    let stdout_tty = std::io::stdout().is_terminal();
    let use_tui = !args.no_tui && stdout_tty && std::env::var("TERM").map_or(true, |t| t != "dumb");
    let label = plan.url.clone();
    let result = if use_tui {
        match tui::drive(running, &label).await {
            Ok(r) => r,
            Err(e) => return fail(&format!("terminal error: {e}")),
        }
    } else {
        plain(running, args.quiet).await
    };

    let report = Report::new(&result, &label, plan.name.as_deref(), &plan.assertions);
    let color = stdout_tty && std::env::var_os("NO_COLOR").is_none();
    print!("{}", report::render_text(&report, &result, Style { color }));
    if let Err(e) = write_outputs(args, &report, &result, &label, lag_limit) {
        return fail(&e);
    }
    if result.interrupted {
        return ExitCode::from(EXIT_INTERRUPTED);
    }
    if !report.reliable {
        eprintln!("spica: the generator could not keep its schedule, so this result is not reliable (exit {EXIT_UNRELIABLE})");
        return ExitCode::from(EXIT_UNRELIABLE);
    }
    if !report.assertions_passed() {
        return ExitCode::from(EXIT_ASSERTION);
    }
    ExitCode::SUCCESS
}

fn write_outputs(args: &RunArgs, report: &Report, result: &RunResult, label: &str, lag_limit: Duration) -> Result<(), String> {
    if let Some(path) = &args.json {
        let json = report.to_json().map_err(|e| e.to_string())?;
        std::fs::write(path, json).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    if let Some(path) = &args.html {
        let page = html::render(report, result).map_err(|e| e.to_string())?;
        std::fs::write(path, page).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    if let Some(path) = &args.svg {
        let svg = tui::final_frame(result, label, lag_limit, 104, 34).to_svg();
        std::fs::write(path, svg).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Progress as plain lines on stderr, for pipes and CI logs.
async fn plain(running: Running, quiet: bool) -> RunResult {
    let shared = running.shared.clone();
    let progress = tokio::spawn({
        let shared = shared.clone();
        async move {
            if quiet {
                return;
            }
            let every = if shared.shape.duration() > Duration::from_secs(300) { 10 } else { 1 };
            let mut tick = tokio::time::interval(Duration::from_secs(every));
            tick.tick().await;
            while shared.phase() != Phase::Finished {
                tick.tick().await;
                let line = match shared.timeline.lock() {
                    Ok(t) => {
                        let total = t.total_requests();
                        let ok = t.outcomes.first().copied().unwrap_or(0);
                        let shown = |q: f64| {
                            if t.latency.is_empty() {
                                return fmt_us(0);
                            }
                            let b = t.quantile(q);
                            format!("{}{}", if b.lower_bound { ">" } else { "" }, fmt_us(b.us))
                        };
                        format!(
                            "{:>6.0}s  sent {:>9}  not ok {:>7}  p50 {:>8}  p99 {:>8}  in flight {}",
                            shared.t0.elapsed().as_secs_f64(),
                            fmt_count(total),
                            fmt_count(total - ok),
                            shown(0.5),
                            shown(0.99),
                            shared.in_flight.load(std::sync::atomic::Ordering::Relaxed)
                        )
                    }
                    Err(_) => continue,
                };
                eprintln!("{line}");
            }
        }
    });
    let mut finish = Box::pin(running.finish());
    let result = tokio::select! {
        r = &mut finish => r,
        () = spica::shutdown_signal() => {
            shared.cancel();
            finish.await
        }
    };
    progress.abort();
    result
}
