//! spica: an HTTP load tester that measures latency from the moment each request was due.
//!
//! The binary is a thin shell over this library. To plug in your own requests and
//! checks, implement [`workload::Workload`] and call [`engine::launch`]; see
//! `examples/login_flow.rs`.

pub mod assertion;
pub mod client;
pub mod demo;
pub mod engine;
pub mod heatmap;
pub mod hist;
pub mod html;
pub mod report;
pub mod scenario;
pub mod shape;
pub mod stats;
pub mod sys;
pub mod target;
pub mod tui;
pub mod units;
pub mod workload;

/// Completes when the process is asked to stop (Ctrl-C, or SIGTERM on Unix).
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
