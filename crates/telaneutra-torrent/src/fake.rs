//! Deterministic in-memory session: no network, no disk, no clock.
//!
//! This is both the test double for everything above the trait and the
//! proof that the trait is sufficient — the fake implements the same
//! contract as the librqbit adapter (metadata, file selection, verified
//! pieces only, stats, streaming reader) with pieces "arriving" when
//! requested, or only when the test releases them.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use telaneutra_source::{
    InfoHash, PieceRequest, SparseConfig, TorrentEngine, TorrentFile, TorrentMetadata,
};

use crate::error::{Result, TorrentError};
use crate::input::TorrentInput;
use crate::select::{FileSelection, select_file};
use crate::session::{TorrentConfig, TorrentHandle, TorrentSession, TorrentState, TorrentStats};

/// One fake torrent's content: files concatenated in order, cut into
/// `piece_len` pieces exactly like a real torrent.
#[derive(Debug, Clone)]
pub struct FakeTorrent {
    pub piece_len: u32,
    pub files: Vec<(String, Vec<u8>)>,
    /// When false, requested pieces stay missing until `release`d
    /// through the handle (slow-swarm simulation).
    pub auto_release: bool,
    /// Simulate a cache hole: the first piece reads back as zeros
    /// (hash mismatch) until the session purges the torrent.
    pub hole_until_purge: bool,
    pub peers_connected: usize,
    pub download_bps: u64,
}

impl FakeTorrent {
    pub fn new(piece_len: u32, files: Vec<(String, Vec<u8>)>) -> Self {
        Self {
            piece_len,
            files,
            auto_release: true,
            hole_until_purge: false,
            peers_connected: 0,
            download_bps: 0,
        }
    }
}

pub struct FakeSession {
    config: TorrentConfig,
    torrents: Mutex<HashMap<InfoHash, FakeTorrent>>,
    /// Lifecycle accounting: the fake is where teardown is proven,
    /// so adds/removes and the still-active set are observable.
    lifecycle: Mutex<FakeLifecycle>,
}

#[derive(Default)]
struct FakeLifecycle {
    adds: u64,
    removes: u64,
    purges: u64,
    purged: HashSet<InfoHash>,
    active: HashMap<InfoHash, u64>,
}

impl FakeSession {
    pub fn new(config: TorrentConfig) -> Self {
        Self {
            config,
            torrents: Mutex::new(HashMap::new()),
            lifecycle: Mutex::new(FakeLifecycle::default()),
        }
    }

    pub fn register(&self, info_hash: InfoHash, torrent: FakeTorrent) {
        self.lock().insert(info_hash, torrent);
    }

    /// Successful `add` calls so far.
    pub fn add_count(&self) -> u64 {
        self.lifecycle().adds
    }

    /// `remove` calls so far (including no-op removes of absent
    /// hashes, so a double teardown is visible, not hidden).
    pub fn remove_count(&self) -> u64 {
        self.lifecycle().removes
    }

    pub fn purge_count(&self) -> u64 {
        self.lifecycle().purges
    }

    /// Torrents added and not yet removed: the fake's stand-in for
    /// live swarms. Zero is the only acceptable idle state.
    pub fn active_count(&self) -> u64 {
        self.lifecycle().active.values().sum()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<InfoHash, FakeTorrent>> {
        self.torrents.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn lifecycle(&self) -> std::sync::MutexGuard<'_, FakeLifecycle> {
        self.lifecycle.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl TorrentSession for FakeSession {
    fn config(&self) -> &TorrentConfig {
        &self.config
    }

    fn add(
        &self,
        input: &TorrentInput,
        selection: &FileSelection,
    ) -> Result<Arc<dyn TorrentHandle>> {
        let torrent = self.lock().get(&input.info_hash).cloned().ok_or_else(|| {
            TorrentError::MetadataTimeout {
                info_hash: input.info_hash.to_hex(),
            }
        })?;
        if torrent.piece_len == 0 {
            return Err(TorrentError::InvalidInput("fake piece_len is 0".into()));
        }
        let mut offset = 0u64;
        let mut data = Vec::new();
        let mut files = Vec::new();
        for (path, bytes) in &torrent.files {
            files.push(TorrentFile {
                path: path.clone(),
                len: bytes.len() as u64,
                offset,
                padding: path.starts_with(".pad/")
                    || path.contains("/.pad/")
                    || telaneutra_source::is_legacy_padding_path(path),
            });
            offset += bytes.len() as u64;
            data.extend_from_slice(bytes);
        }
        let piece_hashes = data
            .chunks(torrent.piece_len as usize)
            .map(telaneutra_source::sha1)
            .collect();
        let metadata = TorrentMetadata {
            piece_len: torrent.piece_len,
            total_len: data.len() as u64,
            piece_count: (data.len() as u64).div_ceil(torrent.piece_len as u64) as u32,
            files,
            piece_hashes,
        };
        let selected = select_file(&metadata.files, selection, input.file_index_hint)?;
        {
            let mut lifecycle = self.lifecycle();
            lifecycle.adds += 1;
            *lifecycle.active.entry(input.info_hash).or_default() += 1;
        }
        let mut served = data;
        if torrent.hole_until_purge && !self.lifecycle().purged.contains(&input.info_hash) {
            let hole = (torrent.piece_len as usize).min(served.len());
            served[..hole].fill(0);
        }
        let engine = Arc::new(FakeEngine {
            metadata: metadata.clone(),
            data: Arc::from(served.into_boxed_slice()),
            auto_release: torrent.auto_release,
            inner: Mutex::new(FakeInner::default()),
            changed: Condvar::new(),
        });
        Ok(Arc::new(FakeHandle {
            info_hash: input.info_hash,
            metadata,
            selected,
            engine,
            sparse: self.config.sparse,
            peers_connected: torrent.peers_connected,
            download_bps: torrent.download_bps,
        }))
    }

    fn purge(&self, info_hash: InfoHash) -> Result<()> {
        let mut lifecycle = self.lifecycle();
        lifecycle.purges += 1;
        lifecycle.purged.insert(info_hash);
        if let Some(active) = lifecycle.active.get_mut(&info_hash) {
            *active = active.saturating_sub(1);
            if *active == 0 {
                lifecycle.active.remove(&info_hash);
            }
        }
        Ok(())
    }

    fn remove(&self, info_hash: InfoHash) -> Result<()> {
        let mut lifecycle = self.lifecycle();
        lifecycle.removes += 1;
        if let Some(active) = lifecycle.active.get_mut(&info_hash) {
            *active = active.saturating_sub(1);
            if *active == 0 {
                lifecycle.active.remove(&info_hash);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct FakeInner {
    released: HashSet<u32>,
    requests: Vec<(u64, Vec<PieceRequest>)>,
    cancels: Vec<u64>,
}

pub struct FakeEngine {
    metadata: TorrentMetadata,
    data: Arc<[u8]>,
    auto_release: bool,
    inner: Mutex<FakeInner>,
    changed: Condvar,
}

impl FakeEngine {
    fn lock(&self) -> std::sync::MutexGuard<'_, FakeInner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Makes a piece takeable (manual mode) and wakes waiters.
    pub fn release(&self, piece: u32) {
        self.lock().released.insert(piece);
        self.changed.notify_all();
    }

    pub fn release_all(&self) {
        let mut inner = self.lock();
        inner.released.extend(0..self.metadata.piece_count);
        drop(inner);
        self.changed.notify_all();
    }

    /// Every request batch the reader issued, oldest first.
    pub fn requests(&self) -> Vec<(u64, Vec<PieceRequest>)> {
        self.lock().requests.clone()
    }

    pub fn cancels(&self) -> Vec<u64> {
        self.lock().cancels.clone()
    }

    pub fn released_count(&self) -> u32 {
        self.lock().released.len() as u32
    }
}

impl TorrentEngine for FakeEngine {
    fn metadata(&self) -> TorrentMetadata {
        self.metadata.clone()
    }

    fn request(&self, requests: &[PieceRequest], generation: u64) -> telaneutra_source::Result<()> {
        let mut inner = self.lock();
        inner.requests.push((generation, requests.to_vec()));
        if self.auto_release {
            inner.released.extend(requests.iter().map(|r| r.piece));
        }
        drop(inner);
        self.changed.notify_all();
        Ok(())
    }

    fn cancel_generation(&self, generation: u64) {
        self.lock().cancels.push(generation);
    }

    fn take_verified_piece(&self, piece: u32) -> Option<Arc<[u8]>> {
        if !self.lock().released.contains(&piece) {
            return None;
        }
        let size = self.metadata.piece_size(piece)?;
        let start = piece as usize * self.metadata.piece_len as usize;
        Some(Arc::from(&self.data[start..start + size]))
    }

    fn wait_piece(&self, piece: u32, timeout: Duration) -> bool {
        let inner = self.lock();
        if inner.released.contains(&piece) {
            return true;
        }
        match self.changed.wait_timeout(inner, timeout) {
            Ok((inner, _)) => inner.released.contains(&piece),
            Err(err) => err.into_inner().0.released.contains(&piece),
        }
    }
}

pub struct FakeHandle {
    info_hash: InfoHash,
    metadata: TorrentMetadata,
    selected: usize,
    engine: Arc<FakeEngine>,
    sparse: SparseConfig,
    peers_connected: usize,
    download_bps: u64,
}

impl FakeHandle {
    /// The concrete fake engine, for tests that release pieces manually
    /// or assert on issued requests. Production code uses `engine()`.
    pub fn fake_engine(&self) -> Arc<FakeEngine> {
        self.engine.clone()
    }
}

impl TorrentHandle for FakeHandle {
    fn info_hash(&self) -> InfoHash {
        self.info_hash
    }

    fn metadata(&self) -> TorrentMetadata {
        self.metadata.clone()
    }

    fn selected_file(&self) -> usize {
        self.selected
    }

    fn stats(&self) -> TorrentStats {
        let file = self.metadata.files.get(self.selected);
        let (total_bytes, progress_bytes) = match file {
            Some(file) => {
                let first = (file.offset / self.metadata.piece_len as u64) as u32;
                let released = self.engine.lock().released.clone();
                let have = released.iter().filter(|piece| **piece >= first).count() as u64;
                (
                    file.len,
                    (have * self.metadata.piece_len as u64).min(file.len),
                )
            }
            None => (0, 0),
        };
        TorrentStats {
            state: if self.engine.released_count() >= self.metadata.piece_count {
                TorrentState::Seeding
            } else {
                TorrentState::Downloading
            },
            peers_connected: self.peers_connected,
            peers_seeders: None,
            download_bps: self.download_bps,
            upload_bps: 0,
            downloaded_bytes: progress_bytes,
            uploaded_bytes: 0,
            progress_bytes,
            total_bytes,
            pieces_have: self.engine.released_count(),
            pieces_total: self.metadata.piece_count,
        }
    }

    fn engine(&self) -> Arc<dyn TorrentEngine> {
        self.engine.clone()
    }

    fn reader_config(&self) -> SparseConfig {
        self.sparse
    }
}
