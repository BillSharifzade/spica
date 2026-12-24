//! spica: an HTTP load tester that measures latency from the moment each request was due.

pub mod hist;
pub mod units;
pub mod shape;
pub mod stats;
pub mod heatmap;
pub mod assertion;
pub mod sys;
pub mod target;
pub mod workload;
pub mod client;
pub mod engine;
