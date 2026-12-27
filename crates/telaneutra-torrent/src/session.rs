//! The session trait: everything above the engine talks to this.
//!
//! ```text
//! TorrentInput (magnet / info-hash) + FileSelection
//!     └─ TorrentSession::add ──► Arc<dyn TorrentHandle>
//!            ├─ metadata() / selected_file() / stats()
//!            ├─ engine() ──► Arc<dyn telaneutra_source::TorrentEngine>
//!            └─ open_reader() ──► TorrentReader (RangeReader over the
//!                                 partial file, head/tail + sequential
//!                                 priorities via telaneutra-source's picker)
//! ```
//!
//! The trait is synchronous on purpose: the demuxer reads through a sync
//! `RangeReader`, so an async engine (librqbit/tokio) owns its runtime
//! inside the adapter and blocks only on `add` (metadata) and on reads
//! for pieces that have not arrived yet.

use std::sync::Arc;
use std::time::Duration;

use telaneutra_source::{
    InfoHash, PickerConfig, RangeReader, SparseConfig, SparseReader, SparseStats, TorrentEngine,
    TorrentMetadata,
};

use crate::cache::{CacheConfig, EvictionReport};
use crate::error::Result;
use crate::input::TorrentInput;
use crate::priority::PriorityPlan;
use crate::select::FileSelection;

/// Session-wide configuration, engine-independent.
#[derive(Debug, Clone)]
pub struct TorrentConfig {
    pub cache: CacheConfig,
    /// How long `add` waits for metadata before
    /// [`crate::TorrentError::MetadataTimeout`].
    pub metadata_timeout: Duration,
    /// Max connected peers per torrent, when the engine supports
    /// it. `None` is the engine default (librqbit: 128), whose
    /// per-peer buffers/tasks a single streaming file does not
    /// need; [`TorrentConfig::new`] caps it at 64.
    pub peer_limit: Option<usize>,
    /// Rate limits in bytes/sec; `None` = unlimited.
    pub download_bps: Option<u32>,
    pub upload_bps: Option<u32>,
    /// Reader/picker configuration handed to the sparse reader.
    pub sparse: SparseConfig,
}

impl TorrentConfig {
    pub fn new(cache: CacheConfig) -> Self {
        Self {
            cache,
            metadata_timeout: Duration::from_secs(60),
            peer_limit: Some(64),
            download_bps: None,
            upload_bps: None,
            sparse: SparseConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TorrentState {
    /// Metadata / initial check not finished yet.
    Initializing,
    Downloading,
    Seeding,
    Paused,
    Error,
}

/// Point-in-time swarm/transfer statistics for UI and TTFF telemetry.
/// Speeds are the engine's smoothed estimates; `None` where the engine
/// does not expose a value (never a fabricated zero).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TorrentStats {
    pub state: TorrentState,
    pub peers_connected: usize,
    pub peers_seeders: Option<usize>,
    pub download_bps: u64,
    pub upload_bps: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    /// Verified bytes of the selected file / its total length.
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub pieces_have: u32,
    pub pieces_total: u32,
}

impl TorrentStats {
    pub fn progress_fraction(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        self.progress_bytes as f64 / self.total_bytes as f64
    }
}

pub trait TorrentSession: Send + Sync {
    fn config(&self) -> &TorrentConfig;

    /// Adds a torrent by magnet/info-hash, waits for metadata, selects
    /// the file, and starts downloading only that file (plus the pieces
    /// it shares with neighbours). Blocks up to
    /// `config.metadata_timeout`.
    fn add(
        &self,
        input: &TorrentInput,
        selection: &FileSelection,
    ) -> Result<Arc<dyn TorrentHandle>>;

    /// Stops and forgets the torrent: peer tasks end and nothing
    /// downloads or uploads for it again. Cached files stay on disk,
    /// so a later `add` of the same hash resumes instead of
    /// restarting. Dropping the handle alone does *not* do this —
    /// the session owns the swarm — so every terminal path (failed
    /// open, playback failure, stop) must call it. Removing a hash
    /// the session does not hold is a no-op, not an error: teardown
    /// paths stay unconditional.
    fn remove(&self, info_hash: InfoHash) -> Result<()>;

    /// Like [`TorrentSession::remove`], but also deletes the cached
    /// files: the heal for a cache hole (a piece the engine believes
    /// it has reads back as zeros and fails hash verification).
    /// Re-adding after a purge re-downloads from scratch.
    fn purge(&self, info_hash: InfoHash) -> Result<()> {
        self.remove(info_hash)
    }

    /// Enforces the cache cap, protecting the given open torrents.
    fn enforce_cache_cap(&self, protected: &[InfoHash]) -> Result<EvictionReport> {
        self.config().cache.enforce_cap(protected)
    }

    fn cache_usage_bytes(&self) -> Result<u64> {
        self.config().cache.usage_bytes()
    }
}

pub trait TorrentHandle: Send + Sync {
    fn info_hash(&self) -> InfoHash;
    fn metadata(&self) -> TorrentMetadata;
    fn selected_file(&self) -> usize;
    fn stats(&self) -> TorrentStats;

    /// Piece-level engine view (verified pieces only), for composing
    /// with telaneutra-source directly.
    fn engine(&self) -> Arc<dyn TorrentEngine>;

    /// Streaming reader over the selected partial file. Reads block
    /// until the needed piece is verified (bounded by the sparse
    /// config's read timeout); head/tail pieces are pinned and the
    /// sequential window follows the playhead.
    fn open_reader(&self) -> Result<TorrentReader> {
        let sparse =
            SparseReader::for_file(self.engine(), self.selected_file(), self.reader_config())?;
        Ok(TorrentReader {
            sparse: Arc::new(sparse),
            metadata: self.metadata(),
            file_index: self.selected_file(),
            picker: self.reader_config().picker,
        })
    }

    fn reader_config(&self) -> SparseConfig {
        SparseConfig::default()
    }
}

/// `RangeReader` over a partial torrent file, with the playback controls
/// the demuxer/player needs (playhead, seek, bitrate) kept reachable
/// instead of erased behind `dyn RangeReader`.
#[derive(Clone)]
pub struct TorrentReader {
    sparse: Arc<SparseReader>,
    metadata: TorrentMetadata,
    file_index: usize,
    picker: PickerConfig,
}

impl TorrentReader {
    pub fn set_playhead(&self, offset: u64) -> Result<()> {
        self.sparse.set_playhead(offset).map_err(Into::into)
    }

    pub fn seek(&self, offset: u64) -> Result<()> {
        self.sparse.seek(offset).map_err(Into::into)
    }

    pub fn set_read_timeout_ms(&self, ms: u64) {
        self.sparse.set_read_timeout_ms(ms);
    }

    pub fn set_bitrate_bps(&self, bitrate_bps: u64) {
        self.sparse.set_bitrate(bitrate_bps);
    }

    pub fn stats(&self) -> SparseStats {
        self.sparse.stats()
    }

    /// Current priority zones/requests at `playhead`, for telemetry and
    /// for adapters that can honour deadlines directly.
    pub fn priority_plan(&self, playhead: u64, bitrate_bps: u64) -> Result<PriorityPlan> {
        PriorityPlan::for_file(
            &self.metadata,
            self.file_index,
            playhead,
            bitrate_bps,
            &self.sparse.bitmap(),
            &self.picker,
        )
    }
}

impl RangeReader for TorrentReader {
    fn len(&self) -> u64 {
        self.sparse.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> telaneutra_source::Result<usize> {
        self.sparse.read_at(offset, buf)
    }
}
