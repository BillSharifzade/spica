//! A worked `Workload`: log in once, then send requests that carry the token.
//!
//! `setup` runs before the schedule starts and fetches the token. `request`
//! builds each request from it. `check` reads the body and rejects a response
//! that is a 200 but does not hold what the endpoint should return, which a
//! status-only check would count as a success.
//!
//! The example starts its own small server on 127.0.0.1, so it runs on its own:
//!
//! ```text
//! cargo run --release --example login_flow
//! ```

use std::convert::Infallible;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderValue, Method, Response, StatusCode, header};
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use spica::client::{Connector, Proto};
use spica::engine::{self, Mode, RunConfig};
use spica::report::{self, Report, Style};
use spica::shape::Shape;
use spica::target::{Scheme, Target};
use spica::workload::{RequestContext, RequestSpec, ResponseView, SetupClient, Verdict, Workload, WorkloadError};

const TOKEN: &str = "t-8f3a91";

#[derive(Default)]
struct LoginFlow {
    auth: OnceLock<HeaderValue>,
}

impl Workload for LoginFlow {
    async fn setup(&self, client: &SetupClient) -> Result<(), WorkloadError> {
        let login = RequestSpec::new(Method::POST, "/login")?
            .header("content-type", "application/json")?
            .body(r#"{"user":"demo","password":"demo"}"#);
        let reply = client.send(login).await?;
        if reply.status != StatusCode::OK {
            return Err(WorkloadError(format!("login answered {}", reply.status)));
        }
        let text = String::from_utf8_lossy(&reply.body);
        let token = text
            .split("\"token\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .ok_or_else(|| WorkloadError("login reply holds no token".into()))?;
        let value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|e| WorkloadError(e.to_string()))?;
        let _ = self.auth.set(value);
        Ok(())
    }

    fn request(&self, ctx: &RequestContext) -> RequestSpec {
        let mut spec = RequestSpec::get(&format!("/items?page={}", ctx.seq % 10)).unwrap_or_else(|_| RequestSpec::root());
        if let Some(auth) = self.auth.get() {
            spec.headers.insert(header::AUTHORIZATION, auth.clone());
        }
        spec
    }

    fn needs_body(&self) -> bool {
        true
    }

    fn check(&self, response: &ResponseView<'_>) -> Verdict {
        let has_items = String::from_utf8_lossy(response.body).contains("\"items\"");
        if response.status == StatusCode::OK && has_items { Verdict::Accept } else { Verdict::Reject }
    }
}

/// POST /login returns a token; GET /items needs it.
async fn serve(listener: tokio::net::TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else { return };
        tokio::spawn(async move {
            let svc = service_fn(|req: http::Request<hyper::body::Incoming>| async move {
                let authorized =
                    req.headers().get(header::AUTHORIZATION).is_some_and(|v| v.as_bytes() == format!("Bearer {TOKEN}").as_bytes());
                let (status, body) = match (req.method(), req.uri().path()) {
                    (&Method::POST, "/login") => (StatusCode::OK, format!("{{\"token\":\"{TOKEN}\"}}")),
                    (&Method::GET, "/items") if authorized => (StatusCode::OK, "{\"items\":[1,2,3]}".to_string()),
                    (&Method::GET, "/items") => (StatusCode::UNAUTHORIZED, "{}".to_string()),
                    _ => (StatusCode::NOT_FOUND, "{}".to_string()),
                };
                let mut resp = Response::new(Full::new(Bytes::from(body)));
                *resp.status_mut() = status;
                Ok::<_, Infallible>(resp)
            });
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
        });
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(serve(listener));

    let config = RunConfig {
        mode: Mode::Open,
        shape: Shape::constant(300.0, Duration::from_secs(3))?,
        connections: 16,
        streams: 1,
        proto: Proto::Http1,
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(2),
        drain: Duration::from_secs(2),
        lag_limit: Duration::from_millis(5),
    };
    let target = Arc::new(Target::from_addr(Scheme::Http, addr, "/"));
    let connector = Arc::new(Connector::new(target, None, config.connect_timeout)?);
    let result = engine::launch(config, connector, Arc::new(LoginFlow::default())).await?.finish().await;

    let report = Report::new(&result, &format!("http://{addr}/items"), Some("login then items"), &[]);
    print!("{}", report::render_text(&report, &result, Style { color: false }));
    Ok(())
}
