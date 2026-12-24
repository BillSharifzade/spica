#![allow(dead_code, unreachable_pub, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use spica::client::{Connector, Proto};
use spica::engine::{self, Mode, RunConfig, RunResult};
use spica::shape::Shape;
use spica::target::{Scheme, Target};
use spica::workload::{RequestSpec, Static, Workload};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub fn config(rate: f64, secs: u64) -> RunConfig {
    RunConfig {
        mode: Mode::Open,
        shape: Shape::constant(rate, Duration::from_secs(secs)).unwrap(),
        connections: 16,
        streams: 4,
        proto: Proto::Auto,
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(2),
        drain: Duration::from_secs(3),
        lag_limit: Duration::from_millis(50),
    }
}

pub fn target(addr: SocketAddr, scheme: Scheme) -> Arc<Target> {
    Arc::new(Target::from_addr(scheme, addr, "/"))
}

pub async fn run_with<W: Workload>(addr: SocketAddr, cfg: RunConfig, workload: W) -> RunResult {
    let connector = Arc::new(Connector::new(target(addr, Scheme::Http), None, cfg.connect_timeout).unwrap());
    engine::launch(cfg, connector, Arc::new(workload)).await.unwrap().finish().await
}

pub async fn run(addr: SocketAddr, cfg: RunConfig) -> RunResult {
    run_with(addr, cfg, Static::new(RequestSpec::get("/").unwrap())).await
}

pub fn outcomes(r: &RunResult) -> BTreeMap<&'static str, u64> {
    spica::stats::Outcome::ALL
        .iter()
        .filter_map(|o| r.timeline.outcomes.get(o.index()).copied().filter(|&n| n > 0).map(|n| (o.name(), n)))
        .collect()
}

/// A server that hands every accepted connection to `handler`, one task per connection.
pub async fn raw_server<F, Fut>(handler: F) -> SocketAddr
where
    F: Fn(TcpStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            tokio::spawn(handler(stream));
        }
    });
    addr
}

/// Read one request head (or what arrives first).
pub async fn read_request(s: &mut TcpStream) -> bool {
    let mut buf = [0u8; 4096];
    matches!(s.read(&mut buf).await, Ok(n) if n > 0)
}

pub async fn write_all(s: &mut TcpStream, bytes: &[u8]) {
    let _ = s.write_all(bytes).await;
}
