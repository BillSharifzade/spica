//! The extension point: a [`Workload`] decides what each request is and whether
//! the response was acceptable.

use std::future::Future;

use bytes::Bytes;
use http::uri::PathAndQuery;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};

/// A failure inside a workload's own code (for example a login that was refused).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct WorkloadError(pub String);

/// One request to send. The scheme, host and port always come from the target.
#[derive(Debug, Clone)]
pub struct RequestSpec {
    pub method: Method,
    pub path: PathAndQuery,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl RequestSpec {
    /// A request with no headers and no body. `path` must be a valid path and query, such as `/items?page=2`.
    pub fn new(method: Method, path: &str) -> Result<Self, WorkloadError> {
        let path = path.parse::<PathAndQuery>().map_err(|e| WorkloadError(format!("invalid path {path:?}: {e}")))?;
        Ok(Self { method, path, headers: HeaderMap::new(), body: Bytes::new() })
    }

    /// `GET /`, which cannot fail. Useful as a fallback.
    #[must_use]
    pub fn root() -> Self {
        Self { method: Method::GET, path: PathAndQuery::from_static("/"), headers: HeaderMap::new(), body: Bytes::new() }
    }

    pub fn get(path: &str) -> Result<Self, WorkloadError> {
        Self::new(Method::GET, path)
    }

    /// Add or replace a header.
    pub fn header(mut self, name: &str, value: &str) -> Result<Self, WorkloadError> {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|e| WorkloadError(format!("invalid header name {name:?}: {e}")))?;
        let value = HeaderValue::from_str(value).map_err(|e| WorkloadError(format!("invalid value for header {name}: {e}")))?;
        self.headers.insert(name, value);
        Ok(self)
    }

    #[must_use]
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }
}

/// Which request is being built.
#[derive(Debug, Clone, Copy)]
pub struct RequestContext {
    /// Position in the schedule, counting from 0.
    pub seq: u64,
    /// The worker (connection slot) that will send it.
    pub worker: usize,
}

/// A complete response, as seen by [`Workload::check`].
#[derive(Debug)]
pub struct ResponseView<'a> {
    pub status: StatusCode,
    pub headers: &'a HeaderMap,
    /// The body, only when [`Workload::needs_body`] returned true (at most 1 MiB), otherwise empty.
    pub body: &'a [u8],
}

/// Whether a complete response counts as a success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    Reject,
}

/// Sends one request during [`Workload::setup`], on its own connection.
#[derive(Debug)]
pub struct SetupClient {
    pub(crate) inner: crate::client::OneShot,
}

/// The reply to a setup request.
#[derive(Debug)]
pub struct SetupResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl SetupClient {
    pub async fn send(&self, spec: RequestSpec) -> Result<SetupResponse, WorkloadError> {
        self.inner.send(spec).await.map_err(|e| WorkloadError(format!("setup request failed: {e}")))
    }
}

/// What to send and how to judge the answer.
///
/// `request` and `check` run on the hot path, once per request and from many
/// tasks at once, so they take `&self` and should not block or allocate more
/// than they must. Keep shared state in atomics, `OnceLock` or a lock held only
/// for an instant.
pub trait Workload: Send + Sync + 'static {
    /// Runs once before the schedule starts. Use it to log in, create fixtures
    /// or fetch a token. If it fails, the run does not start.
    fn setup(&self, client: &SetupClient) -> impl Future<Output = Result<(), WorkloadError>> + Send {
        let _ = client;
        async { Ok(()) }
    }

    /// Build the request for `ctx.seq`.
    fn request(&self, ctx: &RequestContext) -> RequestSpec;

    /// Return true if [`Workload::check`] needs to read the response body.
    fn needs_body(&self) -> bool {
        false
    }

    /// Judge a complete response. The default accepts any status below 400.
    /// A rejected response counts as an error, never as a success.
    fn check(&self, response: &ResponseView<'_>) -> Verdict {
        if response.status.as_u16() < 400 { Verdict::Accept } else { Verdict::Reject }
    }
}

/// The same request every time: what the command line and scenario files describe.
#[derive(Debug, Clone)]
pub struct Static {
    spec: RequestSpec,
}

impl Static {
    #[must_use]
    pub fn new(spec: RequestSpec) -> Self {
        Self { spec }
    }
}

impl Workload for Static {
    fn request(&self, _ctx: &RequestContext) -> RequestSpec {
        self.spec.clone()
    }
}
