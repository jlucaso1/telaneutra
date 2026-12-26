//! Error types.
//!
//! Invariant: no error value ever contains a password, an `authKey`, a link
//! code, a full transport URL, or a raw response body. Server error
//! messages are dropped (only the numeric code is kept) because a server
//! echoing request data back must not be able to leak it through an error.

use std::fmt;

use crate::transport::TransportErrorKind;

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Caller input is unusable (empty email/password/code, bad descriptor).
    /// The input itself is never echoed.
    InvalidInput { reason: &'static str },
    /// Transport-level failure (connect, TLS, timeout, …), reduced to a kind.
    Transport { kind: TransportErrorKind },
    /// Non-2xx HTTP status without a parseable API envelope. The body is
    /// never surfaced.
    Http { status: u16 },
    /// The API returned an error envelope. `code` is the server's numeric
    /// code when present; codes are undocumented, so unknown codes stay
    /// generic instead of being guessed at.
    Api { code: Option<i64> },
    /// The stored/presented session is no longer valid (community-observed
    /// code 1). Callers should drop to a re-login state; local data is kept.
    SessionInvalid,
    /// Email/password login was rejected (community-observed codes 2/3).
    InvalidCredentials,
    /// The response was not valid JSON of the expected shape. Only the
    /// position/kind is kept: parser messages can embed the offending value.
    Schema {
        what: &'static str,
        line: usize,
        column: usize,
    },
    /// A write was refused because the corresponding pull has not succeeded
    /// in this session (the `addons_locked` pattern). Nothing was sent.
    Locked { what: &'static str },
    /// A push that would replace a non-empty addon collection with an empty
    /// one was refused; it needs an explicit confirmation from the caller.
    EmptyCollectionRefused,
    /// Link-code polling was cancelled by the caller.
    Cancelled,
    /// Link-code polling exceeded its deadline without an `authKey`.
    LinkTimeout,
    /// Local credential storage failed. Reduced to the io error kind.
    Storage { kind: std::io::ErrorKind },
    /// Stored credential data exists but is not parseable.
    StorageCorrupt,
}

impl Error {
    pub(crate) fn from_api_code(code: Option<i64>) -> Error {
        match code {
            Some(1) => Error::SessionInvalid,
            Some(2 | 3) => Error::InvalidCredentials,
            other => Error::Api { code: other },
        }
    }

    /// Whether retrying the same call could plausibly succeed (network
    /// blip, server 5xx). Auth/schema/guard errors never retry.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Transport { kind } => *kind != TransportErrorKind::TooLarge,
            Error::Http { status } => *status == 429 || *status >= 500,
            _ => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidInput { reason } => write!(f, "invalid input: {reason}"),
            Error::Transport { kind } => write!(f, "account request failed: {kind}"),
            Error::Http { status } => write!(f, "account request returned HTTP {status}"),
            Error::Api { code: Some(code) } => write!(f, "account API error (code {code})"),
            Error::Api { code: None } => f.write_str("account API error"),
            Error::SessionInvalid => f.write_str("session is no longer valid; sign in again"),
            Error::InvalidCredentials => f.write_str("email or password was rejected"),
            Error::Schema { what, line, column } => {
                write!(f, "invalid {what} response at line {line} column {column}")
            }
            Error::Locked { what } => {
                write!(f, "{what} writes are locked until a successful pull")
            }
            Error::EmptyCollectionRefused => {
                f.write_str("refusing to replace a non-empty addon collection with an empty one")
            }
            Error::Cancelled => f.write_str("cancelled"),
            Error::LinkTimeout => f.write_str("link sign-in timed out"),
            Error::Storage { kind } => write!(f, "credential storage failed: {kind:?}"),
            Error::StorageCorrupt => f.write_str("stored credential data is corrupt"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
