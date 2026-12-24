//! Connections and the exchange of one request for one response.
//!
//! Every way an exchange can go wrong is mapped to an [`Outcome`] here. Nothing
//! is retried except one case: a request that was never written because a
//! reused keep-alive connection turned out to be closed.

use std::error::Error as StdError;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{HeaderValue, Request, Response, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use tokio::net::TcpStream;
use tokio::time::{timeout, timeout_at};
use tokio_rustls::TlsConnector;

use crate::stats::Outcome;
use crate::target::{Scheme, Target};
use crate::workload::{RequestSpec, ResponseView, SetupResponse, Verdict, Workload};

/// Largest response head the client accepts.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Largest body kept for a workload check or a setup request.
pub const MAX_CAPTURED_BODY: usize = 1024 * 1024;

/// Which HTTP version to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    /// HTTP/2 if the server offers it through ALPN, otherwise HTTP/1.1. Plain `http://` is HTTP/1.1.
    Auto,
    Http1,
    /// HTTP/2 over TLS, or over plain TCP with prior knowledge.
    Http2,
}

/// The version actually in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    Http1,
    Http2,
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot read CA file {0}: {1}")]
    CaFile(String, String),
    #[error("invalid TLS server name {0:?}")]
    ServerName(String),
    #[error("TLS setup failed: {0}")]
    Tls(String),
}

/// Makes connections to one target.
pub struct Connector {
    target: Arc<Target>,
    tls: Option<rustls::ClientConfig>,
    server_name: Option<ServerName<'static>>,
    connect_timeout: Duration,
}

impl std::fmt::Debug for Connector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connector").field("target", &self.target.authority.as_str()).finish()
    }
}

/// A connection ready to carry requests.
#[derive(Debug)]
pub enum Conn {
    H1(http1::SendRequest<Full<Bytes>>),
    H2(http2::SendRequest<Full<Bytes>>),
}

impl Conn {
    fn is_closed(&self) -> bool {
        match self {
            Conn::H1(s) => s.is_closed(),
            Conn::H2(s) => s.is_closed(),
        }
    }

    #[must_use]
    pub fn version(&self) -> Version {
        match self {
            Conn::H1(_) => Version::Http1,
            Conn::H2(_) => Version::Http2,
        }
    }

    /// Send a request. On failure, also say whether the request was never written.
    async fn send(&mut self, req: Request<Full<Bytes>>) -> Result<Response<Incoming>, (hyper::Error, bool)> {
        match self {
            Conn::H1(s) => s.try_send_request(req).await.map_err(|e| {
                let unsent = e.message().is_some();
                (e.into_error(), unsent)
            }),
            Conn::H2(s) => s.try_send_request(req).await.map_err(|e| {
                let unsent = e.message().is_some();
                (e.into_error(), unsent)
            }),
        }
    }
}

impl Connector {
    /// Prepare to connect to `target`. `ca_file` adds trust anchors to the built-in web roots.
    pub fn new(target: Arc<Target>, ca_file: Option<&Path>, connect_timeout: Duration) -> Result<Self, ClientError> {
        let (tls, server_name) = if target.scheme == Scheme::Https {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            if let Some(path) = ca_file {
                let display = path.display().to_string();
                for cert in CertificateDer::pem_file_iter(path).map_err(|e| ClientError::CaFile(display.clone(), e.to_string()))? {
                    let cert = cert.map_err(|e| ClientError::CaFile(display.clone(), e.to_string()))?;
                    roots.add(cert).map_err(|e| ClientError::CaFile(display.clone(), e.to_string()))?;
                }
            }
            // The ring provider has no post-quantum key exchange; that is fine for a load tester.
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| ClientError::Tls(e.to_string()))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let name = ServerName::try_from(target.host.clone()).map_err(|_| ClientError::ServerName(target.host.clone()))?;
            (Some(config), Some(name))
        } else {
            (None, None)
        };
        Ok(Self { target, tls, server_name, connect_timeout })
    }

    #[must_use]
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Decide which version to use. For `Auto` over TLS this makes one real
    /// connection and reads the ALPN result; a failed probe falls back to HTTP/1.1.
    pub async fn choose_version(&self, proto: Proto) -> (Version, Option<Conn>) {
        match proto {
            Proto::Http1 => (Version::Http1, None),
            Proto::Http2 => (Version::Http2, None),
            Proto::Auto if self.tls.is_none() => (Version::Http1, None),
            Proto::Auto => match self.connect_with(&[b"h2", b"http/1.1"], None).await {
                Ok(conn) => (conn.version(), Some(conn)),
                Err(_) => (Version::Http1, None),
            },
        }
    }

    /// Open one connection speaking `version`.
    pub async fn connect(&self, version: Version) -> Result<Conn, Outcome> {
        let alpn: &[&[u8]] = match version {
            Version::Http1 => &[b"http/1.1"],
            Version::Http2 => &[b"h2"],
        };
        self.connect_with(alpn, Some(version)).await
    }

    async fn connect_with(&self, alpn: &[&[u8]], force: Option<Version>) -> Result<Conn, Outcome> {
        let tcp = match timeout(self.connect_timeout, TcpStream::connect(self.target.addr)).await {
            Err(_) => return Err(Outcome::ConnectTimeout),
            Ok(Err(e)) => return Err(classify_connect(&e)),
            Ok(Ok(s)) => s,
        };
        // Disabling Nagle only fails on a socket that is already gone; the next write reports that.
        let _ = tcp.set_nodelay(true);
        match (&self.tls, &self.server_name) {
            (Some(config), Some(name)) => {
                let mut config = config.clone();
                config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
                let connector = TlsConnector::from(Arc::new(config));
                let tls = match timeout(self.connect_timeout, connector.connect(name.clone(), tcp)).await {
                    Err(_) => return Err(Outcome::ConnectTimeout),
                    Ok(Err(e)) => return Err(classify_tls(&e)),
                    Ok(Ok(s)) => s,
                };
                let h2 = match tls.get_ref().1.alpn_protocol() {
                    Some(b"h2") => true,
                    Some(b"http/1.1") | None => false,
                    Some(_) => return Err(Outcome::Tls),
                };
                if let Some(want) = force
                    && (want == Version::Http2) != h2
                {
                    return Err(Outcome::Tls);
                }
                handshake(TokioIo::new(tls), h2).await
            }
            _ => handshake(TokioIo::new(tcp), force == Some(Version::Http2)).await,
        }
    }
}

async fn handshake<T>(io: TokioIo<T>, h2: bool) -> Result<Conn, Outcome>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    if h2 {
        let (sender, conn) = http2::Builder::new(TokioExecutor::new())
            .max_header_list_size(MAX_HEAD_BYTES as u32)
            .handshake::<_, Full<Bytes>>(io)
            .await
            .map_err(|e| classify(&e))?;
        tokio::spawn(async move {
            // The connection ends when the peer closes it; each request reports its own failure.
            let _ = conn.await;
        });
        Ok(Conn::H2(sender))
    } else {
        let (sender, conn) =
            http1::Builder::new().max_buf_size(MAX_HEAD_BYTES).handshake::<_, Full<Bytes>>(io).await.map_err(|e| classify(&e))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Conn::H1(sender))
    }
}

fn classify_connect(e: &io::Error) -> Outcome {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => Outcome::ConnectRefused,
        io::ErrorKind::TimedOut => Outcome::ConnectTimeout,
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => Outcome::Reset,
        _ => Outcome::ConnectError,
    }
}

fn classify_tls(e: &io::Error) -> Outcome {
    match e.kind() {
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::BrokenPipe => Outcome::Reset,
        io::ErrorKind::UnexpectedEof => Outcome::EarlyClose,
        _ => Outcome::Tls,
    }
}

fn classify_io(e: &io::Error) -> Option<Outcome> {
    match e.kind() {
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::BrokenPipe => Some(Outcome::Reset),
        io::ErrorKind::UnexpectedEof => Some(Outcome::EarlyClose),
        io::ErrorKind::TimedOut => Some(Outcome::Timeout),
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => Some(Outcome::Malformed),
        _ => None,
    }
}

/// Map a hyper error, or anything in its source chain, to an outcome.
#[must_use]
pub fn classify(err: &(dyn StdError + 'static)) -> Outcome {
    let mut closed = false;
    let mut cur: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(h) = e.downcast_ref::<hyper::Error>() {
            if h.is_parse() || h.is_parse_status() || h.is_parse_too_large() {
                return Outcome::Malformed;
            }
            if h.is_incomplete_message() {
                return Outcome::EarlyClose;
            }
            if h.is_timeout() {
                return Outcome::Timeout;
            }
            closed |= h.is_closed() || h.is_canceled();
        }
        if let Some(h2e) = e.downcast_ref::<h2::Error>() {
            if let Some(io) = h2e.get_io()
                && let Some(o) = classify_io(io)
            {
                return o;
            }
            return Outcome::Http2;
        }
        if let Some(io) = e.downcast_ref::<io::Error>()
            && let Some(o) = classify_io(io)
        {
            return o;
        }
        cur = e.source();
    }
    if closed { Outcome::EarlyClose } else { Outcome::Other }
}

/// The result of one exchange.
#[derive(Debug, Clone, Copy)]
pub struct Exchange {
    pub outcome: Outcome,
    pub bytes: u64,
}

impl Exchange {
    fn fail(outcome: Outcome) -> Self {
        Self { outcome, bytes: 0 }
    }
}

fn build_request(target: &Target, spec: &RequestSpec, h2: bool) -> Option<Request<Full<Bytes>>> {
    let uri = if h2 {
        let scheme = match target.scheme {
            Scheme::Http => http::uri::Scheme::HTTP,
            Scheme::Https => http::uri::Scheme::HTTPS,
        };
        Uri::builder().scheme(scheme).authority(target.authority.clone()).path_and_query(spec.path.clone()).build().ok()?
    } else {
        Uri::from(spec.path.clone())
    };
    let mut req = Request::new(Full::new(spec.body.clone()));
    *req.method_mut() = spec.method.clone();
    *req.uri_mut() = uri;
    *req.headers_mut() = spec.headers.clone();
    if !h2 && !req.headers().contains_key(header::HOST) {
        let host = HeaderValue::from_str(target.authority.as_str()).ok()?;
        req.headers_mut().insert(header::HOST, host);
    }
    Some(req)
}

/// Read a response body to its end. Keeps at most `keep` bytes.
async fn read_body(mut body: Incoming, deadline: Instant, keep: usize) -> Result<(u64, Vec<u8>), Outcome> {
    let mut total = 0u64;
    let mut kept = Vec::new();
    loop {
        match timeout_at(deadline.into(), body.frame()).await {
            Err(_) => return Err(Outcome::SlowBody),
            Ok(None) => return Ok((total, kept)),
            Ok(Some(Err(e))) => return Err(classify(&e)),
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    total += data.len() as u64;
                    if kept.len() < keep {
                        let room = keep - kept.len();
                        kept.extend_from_slice(data.get(..room.min(data.len())).unwrap_or_default());
                    }
                }
            }
        }
    }
}

/// HTTP/2 connection shared by several worker slots.
#[derive(Debug)]
pub struct H2Group {
    state: tokio::sync::Mutex<GroupState>,
}

#[derive(Debug)]
struct GroupState {
    generation: u64,
    sender: Option<http2::SendRequest<Full<Bytes>>>,
}

impl H2Group {
    #[must_use]
    pub fn new(initial: Option<Conn>) -> Arc<Self> {
        let sender = match initial {
            Some(Conn::H2(s)) => Some(s),
            _ => None,
        };
        Arc::new(Self { state: tokio::sync::Mutex::new(GroupState { generation: 0, sender }) })
    }

    /// Return a usable sender. `stale` is the generation the caller found broken; a newer one is reused.
    async fn get(&self, connector: &Connector, stale: Option<u64>) -> Result<(u64, http2::SendRequest<Full<Bytes>>), Outcome> {
        let mut st = self.state.lock().await;
        if let Some(s) = &st.sender
            && !s.is_closed()
            && stale != Some(st.generation)
        {
            return Ok((st.generation, s.clone()));
        }
        st.sender = None;
        match connector.connect(Version::Http2).await? {
            Conn::H2(s) => {
                st.generation += 1;
                st.sender = Some(s.clone());
                Ok((st.generation, s))
            }
            Conn::H1(_) => Err(Outcome::Other),
        }
    }
}

/// One worker's connection (HTTP/1.1) or its view of a shared one (HTTP/2).
#[derive(Debug)]
pub struct Slot {
    connector: Arc<Connector>,
    kind: SlotKind,
}

#[derive(Debug)]
enum SlotKind {
    H1(Option<Conn>),
    H2 { group: Arc<H2Group>, cached: Option<(u64, Conn)> },
}

impl Slot {
    #[must_use]
    pub fn http1(connector: Arc<Connector>, conn: Option<Conn>) -> Self {
        Self { connector, kind: SlotKind::H1(conn) }
    }

    #[must_use]
    pub fn http2(connector: Arc<Connector>, group: Arc<H2Group>) -> Self {
        Self { connector, kind: SlotKind::H2 { group, cached: None } }
    }

    async fn ensure(&mut self) -> Result<(), Outcome> {
        match &mut self.kind {
            SlotKind::H1(conn) => {
                if conn.as_ref().is_none_or(Conn::is_closed) {
                    *conn = Some(self.connector.connect(Version::Http1).await?);
                }
            }
            SlotKind::H2 { group, cached } => {
                if cached.as_ref().is_none_or(|(_, c)| c.is_closed()) {
                    let stale = cached.as_ref().map(|(g, _)| *g);
                    let (generation, sender) = group.get(&self.connector, stale).await?;
                    *cached = Some((generation, Conn::H2(sender)));
                }
            }
        }
        Ok(())
    }

    fn conn(&mut self) -> Option<&mut Conn> {
        match &mut self.kind {
            SlotKind::H1(c) => c.as_mut(),
            SlotKind::H2 { cached, .. } => cached.as_mut().map(|(_, c)| c),
        }
    }

    fn discard(&mut self) {
        match &mut self.kind {
            SlotKind::H1(c) => *c = None,
            // The shared HTTP/2 connection is replaced only when it is found closed.
            SlotKind::H2 { .. } => {}
        }
    }

    /// Send `spec` and read the whole response, giving up at `deadline`.
    pub async fn exchange<W: Workload>(&mut self, workload: &W, spec: &RequestSpec, deadline: Instant) -> Exchange {
        let mut retried = false;
        loop {
            let reused = self.conn().is_some_and(|c| !c.is_closed());
            if let Err(o) = self.ensure().await {
                return Exchange::fail(o);
            }
            let connector = self.connector.clone();
            let Some(conn) = self.conn() else { return Exchange::fail(Outcome::Other) };
            let h2 = conn.version() == Version::Http2;
            let Some(req) = build_request(&connector.target, spec, h2) else {
                return Exchange::fail(Outcome::Other);
            };
            let sent = timeout_at(deadline.into(), conn.send(req)).await;
            let resp = match sent {
                Err(_) => {
                    self.discard();
                    return Exchange::fail(Outcome::Timeout);
                }
                Ok(Err((e, unsent))) => {
                    self.discard();
                    if unsent && reused && !retried {
                        retried = true;
                        continue;
                    }
                    return Exchange::fail(classify(&e));
                }
                Ok(Ok(r)) => r,
            };
            let (parts, body) = resp.into_parts();
            let want = if workload.needs_body() { MAX_CAPTURED_BODY } else { 0 };
            return match read_body(body, deadline, want).await {
                Err(outcome) => {
                    self.discard();
                    Exchange::fail(outcome)
                }
                Ok((bytes, kept)) => {
                    let view = ResponseView { status: parts.status, headers: &parts.headers, body: &kept };
                    Exchange { outcome: judge(workload.check(&view), parts.status.as_u16()), bytes }
                }
            };
        }
    }
}

fn judge(verdict: Verdict, status: u16) -> Outcome {
    match (verdict, status) {
        (Verdict::Accept, _) => Outcome::Ok,
        (Verdict::Reject, 500..) => Outcome::Status5xx,
        (Verdict::Reject, 400..=499) => Outcome::Status4xx,
        (Verdict::Reject, _) => Outcome::CheckFailed,
    }
}

/// Sends single requests on fresh connections, for workload setup.
#[derive(Debug)]
pub struct OneShot {
    pub(crate) connector: Arc<Connector>,
    pub(crate) version: Version,
    pub(crate) timeout: Duration,
}

impl OneShot {
    pub(crate) async fn send(&self, spec: RequestSpec) -> Result<SetupResponse, String> {
        let deadline = Instant::now() + self.timeout;
        let mut conn = self.connector.connect(self.version).await.map_err(|o| o.describe().to_string())?;
        let req =
            build_request(&self.connector.target, &spec, conn.version() == Version::Http2).ok_or_else(|| "invalid request".to_string())?;
        let resp = timeout_at(deadline.into(), conn.send(req))
            .await
            .map_err(|_| "timed out".to_string())?
            .map_err(|(e, _)| classify(&e).describe().to_string())?;
        let (parts, body) = resp.into_parts();
        let (_, kept) = read_body(body, deadline, MAX_CAPTURED_BODY).await.map_err(|o| o.describe().to_string())?;
        Ok(SetupResponse { status: parts.status, headers: parts.headers, body: Bytes::from(kept) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_kinds_map_to_classes() {
        let k = |kind| classify_io(&io::Error::from(kind));
        assert_eq!(k(io::ErrorKind::ConnectionReset), Some(Outcome::Reset));
        assert_eq!(k(io::ErrorKind::BrokenPipe), Some(Outcome::Reset));
        assert_eq!(k(io::ErrorKind::UnexpectedEof), Some(Outcome::EarlyClose));
        assert_eq!(k(io::ErrorKind::InvalidData), Some(Outcome::Malformed));
        assert_eq!(k(io::ErrorKind::NotFound), None);
        assert_eq!(classify_connect(&io::Error::from(io::ErrorKind::ConnectionRefused)), Outcome::ConnectRefused);
        assert_eq!(classify_connect(&io::Error::from(io::ErrorKind::HostUnreachable)), Outcome::ConnectError);
    }

    #[test]
    fn rejected_responses_are_never_ok() {
        assert_eq!(judge(Verdict::Reject, 200), Outcome::CheckFailed);
        assert_eq!(judge(Verdict::Reject, 404), Outcome::Status4xx);
        assert_eq!(judge(Verdict::Reject, 503), Outcome::Status5xx);
        assert_eq!(judge(Verdict::Accept, 404), Outcome::Ok);
    }
}
