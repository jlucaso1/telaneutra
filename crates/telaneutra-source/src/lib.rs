//! Source resolution and streaming readers for telaneutra.
//!
//! Pipeline: addon candidates → [`resolver::resolve`] → either an
//! [`http::HttpRangeReader`] (direct/debrid link, with retry and
//! re-unrestrict on expiry) or a [`sparse::SparseReader`] over a
//! [`torrent::TorrentEngine`]. Both present the same [`RangeReader`]
//! contract to the demuxer.
//!
//! The torrent engine itself is behind a trait on purpose: no engine
//! dependency (librqbit is the planned adapter) leaks into picking,
//! deadlines, caching or reads, and all of that logic is deterministically
//! testable against a fake engine.
//!
//! Piece scheduling is a pure function ([`picker::pick`]): head/tail
//! pinned zones, a critical window and sequential lookahead around the
//! playhead with bitrate-derived deadlines, rarest-first background, and
//! duplication only for aged critical pieces.

pub mod bitmap;
pub mod cache;
pub mod error;
pub mod http;
pub mod picker;
pub mod range;
pub mod resolver;
pub mod sha1;
pub mod sparse;
pub mod torrent;

pub use bitmap::PieceBitmap;
pub use cache::{InsertOutcome, PieceCache};
pub use error::{Result, SourceError};
pub use http::{HttpConfig, HttpRangeReader, Reunrestrict};
pub use picker::{InFlight, PickerConfig, PickerInput, PieceRequest, Zone};
pub use range::{MemoryReader, RangeReader};
pub use resolver::{
    CandidateKind, InfoHash, Magnet, Ranking, ResolvedSource, ResolverPolicy, SourceCandidate,
    parse_magnet, rank, resolve,
};
pub use sha1::sha1;
pub use sparse::{Clock, SparseConfig, SparseReader, SparseStats, monotonic_clock};
pub use torrent::{TorrentEngine, TorrentFile, TorrentMetadata, is_legacy_padding_path};
