//! Error types.
//!
//! Invariant: no error value ever contains an unmasked addon URL. Addon URLs
//! routinely carry a configuration secret in a path segment
//! (`https://host/<config>/manifest.json`), so URLs appear here only in the
//! masked `scheme://host/…` form produced by [`crate::MaskedUrl`], and
//! transport/schema errors are reduced to a kind plus position so a server
//! echoing the request URL back cannot leak it through an error message.

use std::fmt;
use std::time::Duration;

use crate::protocol::{ResourceKind, UnsupportedReason};
use crate::ssrf::SsrfReason;
use crate::transport::TransportErrorKind;
use crate::url::MaskedUrl;

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The user-supplied addon URL could not be parsed. The input is never
    /// echoed back (it may contain a secret); `reason` says what was wrong.
    InvalidUrl { reason: &'static str },
    /// Client configuration is unusable (zero timeout, zero size limit, …).
    InvalidConfig { reason: &'static str },
    /// The manifest does not declare this resource/type/id combination.
    /// Raised before any network traffic.
    Unsupported {
        resource: ResourceKind,
        media_type: String,
        reason: UnsupportedReason,
    },
    /// A catalog request omitted an extra the manifest marks required.
    MissingExtra { catalog_id: String, extra: String },
    /// The target host is blocked by the SSRF policy. Carries the host only,
    /// never the path.
    BlockedBySsrf { host: String, reason: SsrfReason },
    /// Hostname resolution failed or returned no addresses.
    Dns { host: String },
    /// Transport-level failure (connect, TLS, timeout, …), reduced to a kind.
    Transport {
        url: MaskedUrl,
        kind: TransportErrorKind,
    },
    /// Non-2xx, non-redirect HTTP status. The body is discarded unread: it
    /// may echo the secret-bearing request URL.
    HttpStatus { url: MaskedUrl, status: u16 },
    /// Response body exceeded the configured size limit.
    TooLarge { url: MaskedUrl, limit: usize },
    /// Redirect chain exceeded the configured hop limit.
    TooManyRedirects { url: MaskedUrl },
    /// Redirect without a usable `Location`, or a forbidden downgrade.
    InvalidRedirect {
        url: MaskedUrl,
        reason: &'static str,
    },
    /// The circuit breaker is open; retry after the given duration.
    CircuitOpen { retry_after: Duration },
    /// The response was not valid protocol JSON. Only the position is kept:
    /// parser messages can embed the offending value.
    Schema {
        resource: &'static str,
        line: usize,
        column: usize,
    },
}

impl Error {
    /// Whether this failure counts against the addon in the circuit breaker.
    ///
    /// Client-side mistakes (unsupported resource, missing extra, a base URL
    /// the SSRF policy rejects, a plain 4xx) say nothing about addon health
    /// and are neutral. Everything that indicates a dead, broken or hostile
    /// addon counts.
    pub(crate) fn counts_toward_breaker(&self) -> bool {
        match self {
            Error::InvalidUrl { .. }
            | Error::InvalidConfig { .. }
            | Error::Unsupported { .. }
            | Error::MissingExtra { .. }
            | Error::CircuitOpen { .. } => false,
            // The client rewrites a redirect-hop SSRF block into
            // `InvalidRedirect` before recording, so a bare block here is the
            // configured base URL: a configuration problem, not addon health.
            Error::BlockedBySsrf { .. } => false,
            Error::HttpStatus { status, .. } => *status == 429 || *status >= 500,
            Error::Dns { .. }
            | Error::Transport { .. }
            | Error::TooLarge { .. }
            | Error::TooManyRedirects { .. }
            | Error::InvalidRedirect { .. }
            | Error::Schema { .. } => true,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidUrl { reason } => write!(f, "invalid addon URL: {reason}"),
            Error::InvalidConfig { reason } => write!(f, "invalid client config: {reason}"),
            Error::Unsupported {
                resource,
                media_type,
                reason,
            } => write!(
                f,
                "addon does not support {} for type {media_type:?}: {reason}",
                resource.as_str()
            ),
            Error::MissingExtra { catalog_id, extra } => {
                write!(f, "catalog {catalog_id:?} requires extra {extra:?}")
            }
            Error::BlockedBySsrf { host, reason } => {
                write!(f, "blocked by SSRF policy: host {host} is {reason}")
            }
            Error::Dns { host } => write!(f, "could not resolve host {host}"),
            Error::Transport { url, kind } => write!(f, "request to {url} failed: {kind}"),
            Error::HttpStatus { url, status } => {
                write!(f, "request to {url} returned HTTP {status}")
            }
            Error::TooLarge { url, limit } => {
                write!(f, "response from {url} exceeded {limit} byte limit")
            }
            Error::TooManyRedirects { url } => write!(f, "too many redirects from {url}"),
            Error::InvalidRedirect { url, reason } => {
                write!(f, "invalid redirect from {url}: {reason}")
            }
            Error::CircuitOpen { retry_after } => {
                write!(f, "circuit breaker open, retry after {retry_after:?}")
            }
            Error::Schema {
                resource,
                line,
                column,
            } => write!(
                f,
                "invalid {resource} response at line {line} column {column}"
            ),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
