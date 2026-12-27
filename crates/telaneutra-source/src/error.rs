use std::fmt;
use std::io;

/// Errors surfaced by source resolution and the streaming readers.
///
/// Variants are typed (no `#[error(transparent)]`-style catch-all) so callers
/// can decide retry / re-resolve / give-up from the variant alone.
#[derive(Debug)]
pub enum SourceError {
    /// Candidate string (magnet, URL, info-hash) could not be parsed or is
    /// not a source this crate can open.
    InvalidSource(String),
    /// Every candidate was invalid or filtered out by policy.
    NoCandidate,
    /// Terminal HTTP status (after retries / re-unrestrict attempts).
    Http {
        status: u16,
    },
    /// Server does not honour `Range` and the requested offset is beyond
    /// the configured skip budget.
    RangeUnsupported,
    /// Peer violated the protocol contract (bad `Content-Range`, length
    /// changed mid-stream, malformed headers, ...). Never retryable as-is.
    Protocol(String),
    /// Transport-level failure (DNS, connect, TLS, timeout) as text; the
    /// underlying client error type is not part of the public API.
    Transport(String),
    /// The re-unrestrict hook failed to produce a fresh URL.
    Reunrestrict {
        status: u16,
        message: String,
    },
    /// `read_exact_at` hit end-of-file before filling the buffer.
    UnexpectedEof {
        offset: u64,
        wanted: usize,
        got: usize,
    },
    /// A piece did not arrive within the read timeout.
    PieceUnavailable {
        piece: u32,
    },
    /// Engine handed over a piece whose length does not match the torrent
    /// geometry. Treated as corruption: the piece is never exposed.
    PieceLength {
        piece: u32,
        expected: usize,
        got: usize,
    },
    /// Engine handed over a piece whose SHA-1 does not match the
    /// torrent metadata: a hole/corruption in the on-disk cache
    /// (zero bytes where data should be). Never exposed; the
    /// caller heals by purging the cached torrent and retrying.
    PieceCorrupt {
        piece: u32,
    },
    /// A seek superseded the generation this read belonged to.
    Cancelled {
        generation: u64,
    },
    Io(io::Error),
}

impl SourceError {
    /// Whether retrying the same operation unchanged may succeed.
    pub fn is_retryable(&self) -> bool {
        match self {
            SourceError::Http { status } => is_retryable_status(*status),
            SourceError::Transport(_) | SourceError::Io(_) => true,
            _ => false,
        }
    }
}

/// Statuses worth retrying with backoff: request timeout, rate limiting and
/// transient server / gateway failures.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceError::InvalidSource(msg) => write!(f, "invalid source: {msg}"),
            SourceError::NoCandidate => write!(f, "no usable source candidate"),
            SourceError::Http { status } => write!(f, "http status {status}"),
            SourceError::RangeUnsupported => write!(f, "server does not honour range requests"),
            SourceError::Protocol(msg) => write!(f, "protocol error: {msg}"),
            SourceError::Transport(msg) => write!(f, "transport error: {msg}"),
            SourceError::Reunrestrict { status, message } => {
                write!(f, "re-unrestrict after http {status} failed: {message}")
            }
            SourceError::UnexpectedEof {
                offset,
                wanted,
                got,
            } => write!(
                f,
                "unexpected eof at {offset}: wanted {wanted} bytes, got {got}"
            ),
            SourceError::PieceUnavailable { piece } => {
                write!(f, "piece {piece} did not arrive in time")
            }
            SourceError::PieceLength {
                piece,
                expected,
                got,
            } => write!(f, "piece {piece} has length {got}, expected {expected}"),
            SourceError::PieceCorrupt { piece } => {
                write!(f, "piece {piece} failed hash verification (cache hole)")
            }
            SourceError::Cancelled { generation } => {
                write!(f, "read cancelled by seek (generation {generation})")
            }
            SourceError::Io(err) => write!(f, "io error: {err}"),
        }
    }
}

impl std::error::Error for SourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SourceError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SourceError {
    fn from(err: io::Error) -> Self {
        SourceError::Io(err)
    }
}

pub type Result<T> = std::result::Result<T, SourceError>;
