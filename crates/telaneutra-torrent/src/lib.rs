//! Torrent streaming for telaneutra, engine behind a trait.
//!
//! ```text
//! magnet / info-hash ─► TorrentSession::add ─► TorrentHandle
//!                                                  │ stats() peers/speed
//!                                                  ▼
//!                              TorrentReader: RangeReader over the
//!                              partial selected file (head/tail pinned,
//!                              sequential window at the playhead)
//! ```
//!
//! - [`TorrentSession`] / [`TorrentHandle`] are the contract; everything
//!   above them is engine-independent and testable against [`FakeSession`].
//! - [`RqbitSession`] (feature `librqbit`, default) is the real adapter:
//!   metadata via `list_only`, selection narrowed to stream-only so the
//!   whole file is never queued, picker zones translated to at most two
//!   librqbit anchor streams (its public API has no per-piece deadlines
//!   — see `rqbit` module docs for exactly what is and is not
//!   honourable).
//! - Piece scheduling, sparse reads and the RAM piece cache live in
//!   telaneutra-source; this crate owns input parsing, file selection, the
//!   on-disk cache cap, stats, and the engine boundary.
//!
//! ```no_run
//! #[cfg(feature = "librqbit")]
//! fn main() {
//!     use telaneutra_source::RangeReader;
//!     use telaneutra_torrent::{
//!         CacheConfig, FileSelection, RqbitSession, TorrentConfig, TorrentInput,
//!         TorrentSession,
//!     };
//!
//!     let config = TorrentConfig::new(CacheConfig::new("/tmp/telaneutra-cache"));
//!     let session = RqbitSession::new(config).expect("engine starts");
//!     let input =
//!         TorrentInput::parse("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")
//!             .expect("magnet parses");
//!     let handle = session.add(&input, &FileSelection::LargestVideo).expect("metadata");
//!     let reader = handle.open_reader().expect("reader");
//!     let mut head = [0u8; 4096];
//!     reader.read_exact_at(0, &mut head).expect("head piece");
//!     println!(
//!         "peers={} down={} B/s",
//!         handle.stats().peers_connected,
//!         handle.stats().download_bps
//!     );
//! }
//! #[cfg(not(feature = "librqbit"))]
//! fn main() {}
//! ```

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
pub mod cache;
pub mod error;
pub mod fake;
pub mod input;
pub mod priority;
#[cfg(feature = "librqbit")]
pub mod rqbit;
pub mod select;
pub mod session;

pub use cache::{CacheConfig, DEFAULT_CACHE_CAP_BYTES, EvictionReport};
pub use error::{Result, TorrentError};
pub use fake::{FakeEngine, FakeHandle, FakeSession, FakeTorrent};
pub use input::TorrentInput;
pub use priority::PriorityPlan;
#[cfg(feature = "librqbit")]
pub use rqbit::{RqbitEngine, RqbitHandle, RqbitSession};
pub use select::{FileSelection, select_file};
pub use session::{
    TorrentConfig, TorrentHandle, TorrentReader, TorrentSession, TorrentState, TorrentStats,
};
