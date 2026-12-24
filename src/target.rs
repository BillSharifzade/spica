//! The address under test, and the rules about which addresses may be tested.
//!
//! Loopback targets are always allowed. Anything else needs an explicit
//! `allow_remote`, is capped at a default rate, and must be open loop. The host
//! is resolved once, here, and every connection goes to the address that passed
//! the check.

use std::net::{IpAddr, SocketAddr};

use http::Uri;
use http::uri::PathAndQuery;
use tokio::net::lookup_host;

/// Rate ceiling applied to non-loopback targets unless raised on the command line.
pub const DEFAULT_REMOTE_RATE_CEILING: f64 = 500.0;
/// Connection ceiling applied to non-loopback targets.
pub const REMOTE_MAX_CONNECTIONS: usize = 64;
/// HTTP/2 streams per connection allowed for non-loopback targets.
pub const REMOTE_MAX_STREAMS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

#[derive(Debug, thiserror::Error)]
pub enum TargetError {
    #[error("invalid target URL {0:?}: {1}")]
    Url(String, String),
    #[error("could not resolve {0}: {1}")]
    Resolve(String, String),
    #[error(
        "{host} resolves to {addr}, which is not a loopback address. Refusing to send load to it. \
         Only test services you own or have written permission to test; if that applies, pass --allow-remote"
    )]
    RemoteNotAllowed { host: String, addr: IpAddr },
}

/// A resolved, checked target.
#[derive(Debug, Clone)]
pub struct Target {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
    /// Address every connection goes to.
    pub addr: SocketAddr,
    /// `host` or `host:port`, as it goes in the Host header and `:authority`.
    pub authority: http::uri::Authority,
    pub path: PathAndQuery,
    /// True when every resolved address is loopback.
    pub loopback: bool,
}

/// True for 127.0.0.0/8, ::1, and IPv4-mapped forms of them.
#[must_use]
pub fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// Split and validate a URL without touching the network.
pub fn parse_url(url: &str) -> Result<(Scheme, String, u16, http::uri::Authority, PathAndQuery), TargetError> {
    let bad = |m: &str| TargetError::Url(url.to_string(), m.to_string());
    if url.len() > 2048 {
        return Err(bad("longer than 2048 bytes"));
    }
    let uri: Uri = url.parse().map_err(|e: http::uri::InvalidUri| bad(&e.to_string()))?;
    let scheme = match uri.scheme_str() {
        Some("http") => Scheme::Http,
        Some("https") => Scheme::Https,
        _ => return Err(bad("the scheme must be http or https")),
    };
    let authority = uri.authority().cloned().ok_or_else(|| bad("missing host"))?;
    if authority.as_str().contains('@') {
        return Err(bad("credentials in the URL are not supported; use a header"));
    }
    let host = authority.host().trim_start_matches('[').trim_end_matches(']').to_string();
    if host.is_empty() {
        return Err(bad("missing host"));
    }
    let port = authority.port_u16().unwrap_or(match scheme {
        Scheme::Http => 80,
        Scheme::Https => 443,
    });
    let path = uri.path_and_query().cloned().unwrap_or_else(|| PathAndQuery::from_static("/"));
    Ok((scheme, host, port, authority, path))
}

impl Target {
    /// Parse and resolve `url`. Fails if it is not loopback and `allow_remote` is false.
    pub async fn resolve(url: &str, allow_remote: bool) -> Result<Self, TargetError> {
        let (scheme, host, port, authority, path) = parse_url(url)?;
        let addrs: Vec<SocketAddr> =
            lookup_host((host.as_str(), port)).await.map_err(|e| TargetError::Resolve(host.clone(), e.to_string()))?.collect();
        let first = addrs.first().copied().ok_or_else(|| TargetError::Resolve(host.clone(), "no addresses".into()))?;
        let loopback = addrs.iter().all(|a| is_loopback(a.ip()));
        if !loopback && !allow_remote {
            let offender = addrs.iter().find(|a| !is_loopback(a.ip())).copied().unwrap_or(first);
            return Err(TargetError::RemoteNotAllowed { host, addr: offender.ip() });
        }
        // Connect to a loopback address when the name has both kinds, so the
        // connection goes where the check said it would.
        let addr = if loopback { first } else { addrs.iter().copied().find(|a| !is_loopback(a.ip())).unwrap_or(first) };
        Ok(Self { scheme, host, port, addr, authority, path, loopback })
    }

    /// Build a target for an address that is already known (tests and the demo server).
    #[must_use]
    pub fn from_addr(scheme: Scheme, addr: SocketAddr, path: &str) -> Self {
        let authority: http::uri::Authority = addr.to_string().parse().unwrap_or_else(|_| http::uri::Authority::from_static("127.0.0.1"));
        Self {
            scheme,
            host: addr.ip().to_string(),
            port: addr.port(),
            addr,
            authority,
            path: path.parse().unwrap_or_else(|_| PathAndQuery::from_static("/")),
            loopback: is_loopback(addr.ip()),
        }
    }
}

/// Limits that follow from where the target is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub rate_ceiling: Option<f64>,
    pub max_connections: usize,
    pub max_streams: usize,
    pub open_loop_only: bool,
}

impl Limits {
    /// `override_ceiling` is the user's `--rate-ceiling`, if any.
    #[must_use]
    pub fn for_target(target: &Target, override_ceiling: Option<f64>) -> Self {
        if target.loopback {
            Self { rate_ceiling: override_ceiling, max_connections: 8192, max_streams: 8192, open_loop_only: false }
        } else {
            Self {
                rate_ceiling: Some(override_ceiling.unwrap_or(DEFAULT_REMOTE_RATE_CEILING)),
                max_connections: REMOTE_MAX_CONNECTIONS,
                max_streams: REMOTE_MAX_STREAMS,
                open_loop_only: true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn loopback_detection() {
        for ok in ["127.0.0.1", "127.9.9.9", "::1", "::ffff:127.0.0.1"] {
            assert!(is_loopback(ok.parse().unwrap()), "{ok}");
        }
        for no in ["10.0.0.1", "192.168.1.1", "8.8.8.8", "0.0.0.0", "::", "fe80::1", "::ffff:8.8.8.8"] {
            assert!(!is_loopback(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn url_parsing() {
        let (s, h, p, _, path) = parse_url("https://example.test:8443/a/b?x=1").unwrap();
        assert_eq!((s, h.as_str(), p, path.as_str()), (Scheme::Https, "example.test", 8443, "/a/b?x=1"));
        let (s, h, p, _, path) = parse_url("http://[::1]:9000").unwrap();
        assert_eq!((s, h.as_str(), p, path.as_str()), (Scheme::Http, "::1", 9000, "/"));
        for bad in ["ftp://x/", "http://", "example.com", "http://u:p@x/", "//x/", ""] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
        assert!(parse_url(&format!("http://x/{}", "a".repeat(3000))).is_err());
    }

    #[tokio::test]
    async fn remote_needs_the_flag_and_loopback_does_not() {
        assert!(Target::resolve("http://127.0.0.1:1/", false).await.is_ok());
        let err = Target::resolve("http://192.0.2.1:80/", false).await.unwrap_err();
        assert!(matches!(err, TargetError::RemoteNotAllowed { .. }));
        assert!(err.to_string().contains("--allow-remote"));
        let t = Target::resolve("http://192.0.2.1:80/", true).await.unwrap();
        assert!(!t.loopback);
        let limits = Limits::for_target(&t, None);
        assert_eq!(limits.rate_ceiling, Some(DEFAULT_REMOTE_RATE_CEILING));
        assert!(limits.open_loop_only);
        assert_eq!(Limits::for_target(&t, Some(50.0)).rate_ceiling, Some(50.0));
    }

    #[tokio::test]
    async fn localhost_name_is_loopback() {
        let t = Target::resolve("http://localhost:5/", false).await.unwrap();
        assert!(t.loopback);
        assert!(is_loopback(t.addr.ip()));
        assert_eq!(Limits::for_target(&t, None).rate_ceiling, None);
    }

    proptest! {
        #[test]
        fn url_parse_never_panics(s in ".{0,60}") {
            let _ = parse_url(&s);
        }
    }
}
