use std::fmt;
use std::io;

use telaneutra_source::SourceError;

/// Errors from the torrent session layer.
///
/// Typed variants (no catch-all) so callers can tell "bad magnet" from
/// "no peers yet" from "cache dir unusable" without string matching.
/// Engine-internal errors cross the boundary as text in
/// [`TorrentError::Engine`]: the engine's error type is not public API.
#[derive(Debug)]
pub enum TorrentError {
    /// Magnet / info-hash / selection could not be parsed or is not
    /// something this crate can open (e.g. a v2-only magnet).
    InvalidInput(String),
    /// Metadata lists no file matching the selection.
    NoFileSelected(String),
    /// Metadata did not arrive within the configured timeout. Usually
    /// "no peer with metadata yet", not a permanent failure.
    MetadataTimeout { info_hash: String },
    /// The engine (librqbit today) failed; message is for logs/UI only.
    Engine(String),
    /// Cache directory could not be created, measured or evicted.
    Cache(io::Error),
    /// Failure from the telaneutra-source layer (reader, picker, resolver).
    Source(SourceError),
}

impl TorrentError {
    #[cfg(feature = "librqbit")]
    pub(crate) fn engine(err: impl fmt::Display) -> Self {
        TorrentError::Engine(err.to_string())
    }
}

impl fmt::Display for TorrentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TorrentError::InvalidInput(msg) => write!(f, "invalid torrent input: {msg}"),
            TorrentError::NoFileSelected(msg) => write!(f, "no file selected: {msg}"),
            TorrentError::MetadataTimeout { info_hash } => {
                write!(f, "metadata for {info_hash} did not arrive in time")
            }
            TorrentError::Engine(msg) => write!(f, "torrent engine error: {msg}"),
            TorrentError::Cache(err) => write!(f, "torrent cache error: {err}"),
            TorrentError::Source(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for TorrentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TorrentError::Cache(err) => Some(err),
            TorrentError::Source(err) => Some(err),
            _ => None,
        }
    }
}

impl From<SourceError> for TorrentError {
    fn from(err: SourceError) -> Self {
        TorrentError::Source(err)
    }
}

impl From<io::Error> for TorrentError {
    fn from(err: io::Error) -> Self {
        TorrentError::Cache(err)
    }
}

pub type Result<T> = std::result::Result<T, TorrentError>;
