//! HTTPS through rustls, with HTTP/1.1 and HTTP/2 chosen by ALPN.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, deprecated)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::{config, outcomes};
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use spica::client::{Connector, Proto, Version};
use spica::engine;
use spica::target::Scheme;
use spica::workload::{RequestSpec, Static};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

struct Pki {
    cert_der: rustls::pki_types::CertificateDer<'static>,
    key_der: Vec<u8>,
    ca_file: std::path::PathBuf,
}

fn pki(name: &str) -> Pki {
    let ck = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let ca_file = dir.join(format!("{name}.pem"));
    std::fs::write(&ca_file, ck.cert.pem()).unwrap();
    Pki { cert_der: ck.cert.der().clone(), key_der: ck.signing_key.serialize_der(), ca_file }
}

async fn tls_server(pki: &Pki, alpn: &[&[u8]]) -> SocketAddr {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let key = rustls::pki_types::PrivateKeyDer::try_from(pki.key_der.clone()).unwrap();
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![pki.cert_der.clone()], key)
        .unwrap();
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let acceptor = TlsAcceptor::from(Arc::new(cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else { break };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else { return };
                let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
                let io = TokioIo::new(tls);
                let svc = service_fn(|_req| async {
                    Ok::<_, std::convert::Infallible>(http::Response::new(Full::new(Bytes::from_static(b"secure"))))
                });
                if h2 {
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(io, svc).await;
                } else {
                    let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).await;
                }
            });
        }
    });
    addr
}

async fn run_tls(addr: SocketAddr, ca: Option<&std::path::Path>, proto: Proto) -> engine::RunResult {
    let mut cfg = config(100.0, 1);
    cfg.proto = proto;
    cfg.connections = 4;
    let connector = Arc::new(Connector::new(common::target(addr, Scheme::Https), ca, Duration::from_secs(2)).unwrap());
    let workload = Arc::new(Static::new(RequestSpec::get("/").unwrap()));
    engine::launch(cfg, connector, workload).await.unwrap().finish().await
}

/// Every request that was attempted failed in the TLS class and none succeeded. Requests the generator never got to
/// before the run ended (`unsent`) are allowed, because each failed attempt costs a handshake.
fn only_tls_errors(r: &engine::RunResult) {
    let o = outcomes(r);
    assert!(o.get("tls_error").copied().unwrap_or(0) > 0, "{o:?}");
    assert!(o.keys().all(|k| *k == "tls_error" || *k == "unsent"), "{o:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn https_with_http1() {
    let p = pki("h1");
    let addr = tls_server(&p, &[b"http/1.1"]).await;
    let r = run_tls(addr, Some(&p.ca_file), Proto::Auto).await;
    assert_eq!(r.version, Version::Http1);
    assert_eq!(outcomes(&r).get("ok").copied(), Some(100), "{:?}", outcomes(&r));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn alpn_selects_http2() {
    let p = pki("h2");
    let addr = tls_server(&p, &[b"h2", b"http/1.1"]).await;
    let r = run_tls(addr, Some(&p.ca_file), Proto::Auto).await;
    assert_eq!(r.version, Version::Http2);
    assert_eq!(outcomes(&r).get("ok").copied(), Some(100), "{:?}", outcomes(&r));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forcing_http2_against_an_http1_server_fails_cleanly() {
    let p = pki("force");
    let addr = tls_server(&p, &[b"http/1.1"]).await;
    let r = run_tls(addr, Some(&p.ca_file), Proto::Http2).await;
    only_tls_errors(&r);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untrusted_certificate_is_a_tls_error_never_a_success() {
    let p = pki("untrusted");
    let addr = tls_server(&p, &[b"http/1.1"]).await;
    let r = run_tls(addr, None, Proto::Auto).await;
    only_tls_errors(&r);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_ca_file_is_reported() {
    let target = common::target("127.0.0.1:1".parse().unwrap(), Scheme::Https);
    let err = Connector::new(target, Some(std::path::Path::new("/nonexistent/ca.pem")), Duration::from_secs(1)).unwrap_err();
    assert!(err.to_string().contains("cannot read CA file"));
}
