//! HTTP transport: a trait so the account client is testable without a
//! network, and a ureq implementation with the containment defaults baked
//! in.
//!
//! Contract for implementations:
//! - account traffic is TLS-only to the fixed account hosts; the client
//!   builds every URL, implementations must not rewrite it;
//! - never follow redirects (a redirect could carry the request — which
//!   contains the `authKey` — to another host);
//! - cap the body at `max_bytes` and report
//!   [`TransportErrorKind::TooLarge`] instead of returning an oversized body;
//! - never log the URL or body: the body carries the `authKey` (and, for
//!   login, the password), the link-read URL carries the link code;
//! - errors are a kind only, never a message that could echo either.

use std::fmt;
use std::time::Duration;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// One HTTP request. `Debug` is redacted: the body carries credentials and
/// the URL may carry a link code, so neither is ever printed.
pub struct Request {
    pub method: Method,
    pub url: String,
    pub body: Option<Value>,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &"<redacted>")
            .field("body", &self.body.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// One raw HTTP response. The body is capped by the transport; error-status
/// bodies are still returned (the API envelope may ride on a 4xx) but the
/// client never surfaces them raw.
#[derive(Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportErrorKind {
    Timeout,
    Dns,
    Connect,
    Tls,
    Protocol,
    TooLarge,
    Other,
}

impl fmt::Display for TransportErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            TransportErrorKind::Timeout => "timed out",
            TransportErrorKind::Dns => "DNS resolution failed",
            TransportErrorKind::Connect => "connection failed",
            TransportErrorKind::Tls => "TLS failed",
            TransportErrorKind::Protocol => "HTTP protocol error",
            TransportErrorKind::TooLarge => "response too large",
            TransportErrorKind::Other => "transport error",
        };
        f.write_str(text)
    }
}

/// Transport failure reduced to a kind — see the module invariant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportError {
    pub kind: TransportErrorKind,
}

impl TransportError {
    pub fn new(kind: TransportErrorKind) -> Self {
        TransportError { kind }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.kind)
    }
}

impl std::error::Error for TransportError {}

pub trait Transport: Send + Sync {
    /// Send `request`, giving up after `timeout` and refusing bodies larger
    /// than `max_bytes`.
    fn send(
        &self,
        request: &Request,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Response, TransportError>;
}

/// ureq-backed transport. Redirects are off, HTTP error statuses are
/// returned as responses, and the proxy is explicitly disabled: ureq
/// otherwise reads proxy settings from the environment, which would route
/// credential-bearing requests through an unvetted intermediary.
#[derive(Debug)]
pub struct UreqTransport {
    agent: ureq::Agent,
    connect_timeout: Duration,
    https_only: bool,
}

impl UreqTransport {
    pub fn new(user_agent: &str, connect_timeout: Duration) -> Self {
        Self::with_https_only(user_agent, connect_timeout, true)
    }

    /// Plain-HTTP variant for the in-crate fake-server tests only. It does
    /// not exist in release builds, and even in tests `send` refuses any
    /// non-loopback URL, so a test can never send credentials off-box.
    #[cfg(test)]
    pub(crate) fn new_loopback_test(user_agent: &str, connect_timeout: Duration) -> Self {
        Self::with_https_only(user_agent, connect_timeout, false)
    }

    fn with_https_only(user_agent: &str, connect_timeout: Duration, https_only: bool) -> Self {
        let config = ureq::Agent::config_builder()
            .tls_config(tls_config())
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .https_only(https_only)
            .user_agent(user_agent)
            .build();
        UreqTransport {
            agent: ureq::Agent::new_with_config(config),
            connect_timeout,
            https_only,
        }
    }
}

impl Transport for UreqTransport {
    fn send(
        &self,
        request: &Request,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Response, TransportError> {
        if !self.https_only && !is_loopback_http(&request.url) {
            return Err(TransportError::new(TransportErrorKind::Protocol));
        }
        let connect = self.connect_timeout.min(timeout);
        let mut response = match (request.method, &request.body) {
            (Method::Get, _) => self
                .agent
                .get(&request.url)
                .header("Accept", "application/json")
                .config()
                .timeout_global(Some(timeout))
                .timeout_connect(Some(connect))
                .build()
                .call(),
            (Method::Post, Some(body)) => {
                // Serialized here instead of ureq's `json` feature (one
                // less dependency); the byte copy carries the password /
                // authKey, so it is zeroed as soon as the send returns.
                let mut bytes = serde_json::to_vec(body)
                    .map_err(|_| TransportError::new(TransportErrorKind::Protocol))?;
                let sent = self
                    .agent
                    .post(&request.url)
                    .header("Accept", "application/json")
                    .header("Content-Type", "application/json")
                    .config()
                    .timeout_global(Some(timeout))
                    .timeout_connect(Some(connect))
                    .build()
                    .send(&bytes);
                bytes.fill(0);
                sent
            }
            (Method::Post, None) => self
                .agent
                .post(&request.url)
                .header("Accept", "application/json")
                .config()
                .timeout_global(Some(timeout))
                .timeout_connect(Some(connect))
                .build()
                .send_empty(),
        }
        .map_err(map_ureq_error)?;

        let status = response.status().as_u16();
        // Read one byte past the limit so an exactly-at-limit body is
        // accepted and anything larger is detected, not truncated.
        let limit = (max_bytes as u64).saturating_add(1);
        let body = response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(map_ureq_error)?;
        if body.len() > max_bytes {
            return Err(TransportError::new(TransportErrorKind::TooLarge));
        }
        Ok(Response { status, body })
    }
}

/// TLS config with the ring crypto provider. ureq's bundled `rustls`
/// feature would pull aws-lc-rs (aws-lc-sys: the slowest, largest C
/// build in the tree); the workspace enables `rustls-no-provider`
/// instead and every transport supplies ring explicitly. Root certs
/// stay the bundled WebPKI set (`rustls-webpki-roots`).
// ring has no post-quantum key exchange (rustls deprecates the
// provider for that reason); classical X25519 is what addon, account
// and debrid servers negotiate today.
#[allow(deprecated)]
fn tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .build()
}

fn map_ureq_error(err: ureq::Error) -> TransportError {
    use TransportErrorKind as Kind;
    // Matched by variant only: several ureq error payloads embed the request
    // URI, so Display/Debug of the error must never reach our errors/logs.
    let kind = match err {
        ureq::Error::Timeout(_) => Kind::Timeout,
        ureq::Error::HostNotFound => Kind::Dns,
        ureq::Error::Tls(_) => Kind::Tls,
        ureq::Error::Rustls(_) | ureq::Error::Pem(_) => Kind::Tls,
        ureq::Error::BodyExceedsLimit(_) => Kind::TooLarge,
        ureq::Error::Io(io) => match io.kind() {
            std::io::ErrorKind::TimedOut => Kind::Timeout,
            std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::AddrNotAvailable => Kind::Connect,
            _ => Kind::Other,
        },
        ureq::Error::Protocol(_) | ureq::Error::LargeResponseHeader(_, _) => Kind::Protocol,
        ureq::Error::ConnectionFailed => Kind::Connect,
        _ => Kind::Other,
    };
    TransportError::new(kind)
}

fn is_loopback_http(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:") || url.starts_with("http://[::1]:")
}
