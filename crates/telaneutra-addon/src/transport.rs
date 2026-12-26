//! HTTP transport: a trait so the client is testable without a network,
//! and a ureq implementation with the containment defaults baked in.
//!
//! Contract for implementations:
//! - never follow redirects (the client follows them itself so every hop
//!   passes the SSRF guard);
//! - cap the body at `max_bytes` and report [`TransportErrorKind::TooLarge`]
//!   instead of returning an oversized body;
//! - never log the URL: it may carry a configuration secret in its path;
//! - errors are a kind only, never a message that could echo the URL.

use std::fmt;
use std::time::Duration;

/// One raw HTTP response. `body` is empty for redirects and error statuses
/// in the ureq implementation (error bodies may echo the request URL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawResponse {
    pub status: u16,
    pub location: Option<String>,
    pub body: Vec<u8>,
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
    /// GET `url` (secret-bearing; do not log), giving up after `timeout`
    /// and refusing bodies larger than `max_bytes`.
    fn get(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<RawResponse, TransportError>;
}

/// ureq-backed transport. Redirects are off (client follows them through
/// the SSRF guard), HTTP error statuses are returned as responses, and the
/// proxy is explicitly disabled: ureq otherwise reads proxy settings from
/// the environment, which would route secret-bearing URLs through an
/// unvetted intermediary and bypass the SSRF guard entirely.
#[derive(Debug)]
pub struct UreqTransport {
    agent: ureq::Agent,
    connect_timeout: Duration,
}

impl UreqTransport {
    pub fn new(user_agent: &str, connect_timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .tls_config(tls_config())
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent(user_agent)
            .build();
        UreqTransport {
            agent: ureq::Agent::new_with_config(config),
            connect_timeout,
        }
    }
}

impl Transport for UreqTransport {
    fn get(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<RawResponse, TransportError> {
        let mut response = self
            .agent
            .get(url)
            .header("Accept", "application/json")
            .config()
            .timeout_global(Some(timeout))
            .timeout_connect(Some(self.connect_timeout.min(timeout)))
            .build()
            .call()
            .map_err(map_ureq_error)?;

        let status = response.status().as_u16();
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);

        // Only 2xx bodies are read. Redirect and error bodies are discarded
        // unread: they are useless to the protocol and may echo the secret
        // URL back at us.
        let body = if (200..300).contains(&status) {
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
            body
        } else {
            Vec::new()
        };

        Ok(RawResponse {
            status,
            location,
            body,
        })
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
    // URI (BadUri, RequireHttpsOnly), so Display/Debug of the error must
    // never reach our errors or logs.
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
