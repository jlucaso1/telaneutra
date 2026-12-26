//! librqbit adapter: the real engine behind [`TorrentSession`].
//!
//! Flow per `add`:
//! 1. `list_only` add of the magnet — metadata (and the peers that
//!    served it) without downloading file data, bounded by
//!    `metadata_timeout`;
//! 2. file selection over that metadata (pure, see [`crate::select`]);
//! 3. real add from the fetched torrent bytes with
//!    `only_files = [selected]`, `output_folder = <cache>/<info-hash>`,
//!    `overwrite` (resume), and the metadata peers as `initial_peers`
//!    so discovery is not repeated.
//!
//! Priorities: librqbit's public API has no per-piece deadline hook —
//! download is sequential and *stream positions* are prioritised
//! internally (each stream queues a sequential window from its position,
//! interleaved across streams). The adapter therefore translates the
//! picker's zones into anchor streams positioned at the first head,
//! tail, critical and lookahead pieces. That yields exactly the
//! head/tail-first + sequential-from-playhead behaviour streaming
//! needs; rarest-first background and critical duplication from the
//! picker are *not* honourable through this API and are dropped, not
//! faked (see docs/ttff-benchmark.md §4.2).
//!
//! Verified pieces: a `FileStream` read only completes for pieces the
//! chunk tracker has hash-verified, so `wait_piece` reads the piece
//! through a stream and caches it; `take_verified_piece` serves only
//! that cache. Bytes of a piece outside the selected file (shared with
//! a neighbour file) are zero padding and are never exposed by the
//! sparse reader, which slices strictly inside the file.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::SeekFrom;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use librqbit::ListenerOptions;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent, Session, SessionOptions,
    TorrentStatsState, ValidatedTorrentMetaV1Info,
};
use telaneutra_source::TorrentMetadata as SourceMetadata;
use telaneutra_source::{InfoHash, PieceRequest, SparseConfig, TorrentEngine, TorrentFile, Zone};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use crate::error::{Result, TorrentError};
use crate::input::TorrentInput;
use crate::select::{FileSelection, select_file};
use crate::session::{TorrentConfig, TorrentHandle, TorrentSession, TorrentState, TorrentStats};

pub struct RqbitSession {
    config: TorrentConfig,
    runtime: Arc<Runtime>,
    session: Arc<Session>,
}

impl RqbitSession {
    /// Starts the engine (DHT with persistence, trackers, LSD, fastresume
    /// inside the cache dir). No torrent is added yet.
    ///
    /// Must be called from a non-async thread: the adapter owns a tokio
    /// runtime and blocks on it.
    pub fn new(config: TorrentConfig) -> Result<Self> {
        config.cache.ensure_dir()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(TorrentError::Cache)?;
        let options = SessionOptions {
            fastresume: true,
            // Incoming peer connections: without a listener the
            // session announces librqbit's fallback port (4240)
            // where nothing listens, so inbound reachability is
            // silently broken (found by the TTFF harness). Default
            // options bind an ephemeral dual-stack TCP port and
            // announce the real bound port; UPnP forwarding asks
            // the router to map it.
            listen: Some(ListenerOptions {
                enable_upnp_port_forwarding: true,
                ..ListenerOptions::default()
            }),
            peer_limit: config.peer_limit,
            ratelimits: LimitsConfig {
                download_bps: config.download_bps.and_then(NonZeroU32::new),
                upload_bps: config.upload_bps.and_then(NonZeroU32::new),
            },
            ..SessionOptions::default()
        };
        let session = runtime
            .block_on(Session::new_with_opts(config.cache.dir.clone(), options))
            .map_err(TorrentError::engine)?;
        Ok(Self {
            config,
            runtime: Arc::new(runtime),
            session,
        })
    }
}

impl TorrentSession for RqbitSession {
    fn config(&self) -> &TorrentConfig {
        &self.config
    }

    fn add(
        &self,
        input: &TorrentInput,
        selection: &FileSelection,
    ) -> Result<Arc<dyn TorrentHandle>> {
        let magnet = input.to_magnet_uri();
        let timeout = self.config.metadata_timeout;
        let session = self.session.clone();

        // Phase 1: metadata only.
        let listed = self.runtime.block_on(async {
            tokio::time::timeout(
                timeout,
                session.add_torrent(
                    AddTorrent::from_url(magnet.as_str()),
                    Some(AddTorrentOptions {
                        list_only: true,
                        ..Default::default()
                    }),
                ),
            )
            .await
        });
        let listed = match listed {
            Err(_elapsed) => {
                return Err(TorrentError::MetadataTimeout {
                    info_hash: input.info_hash.to_hex(),
                });
            }
            Ok(Err(err)) => return Err(TorrentError::engine(err)),
            Ok(Ok(AddTorrentResponse::ListOnly(listed))) => listed,
            Ok(Ok(other)) => {
                // Already managed (same info-hash added before): reuse it
                // and re-apply file selection below.
                let handle = other.into_handle().ok_or_else(|| {
                    TorrentError::engine("list_only add returned no handle and no listing")
                })?;
                return self.finish_add(input, selection, handle, None);
            }
        };

        let metadata = convert_metadata(&listed.info);
        let selected = select_file(&metadata.files, selection, input.file_index_hint)?;
        let output_folder = self.config.cache.torrent_dir(&input.info_hash);
        std::fs::create_dir_all(&output_folder)?;
        let output_folder = output_folder
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| TorrentError::InvalidInput("cache dir is not valid UTF-8".into()))?;

        // Phase 2: download only the selected file.
        let added = self
            .runtime
            .block_on(self.session.add_torrent(
                AddTorrent::TorrentFileBytes(listed.torrent_bytes),
                Some(AddTorrentOptions {
                    only_files: Some(vec![selected]),
                    output_folder: Some(output_folder),
                    overwrite: true,
                    initial_peers: Some(listed.seen_peers),
                    peer_limit: self.config.peer_limit,
                    ..Default::default()
                }),
            ))
            .map_err(TorrentError::engine)?;
        let handle = added
            .into_handle()
            .ok_or_else(|| TorrentError::engine("add returned a listing instead of a torrent"))?;
        self.finish_add(input, selection, handle, Some((metadata, selected)))
    }
}

impl RqbitSession {
    fn finish_add(
        &self,
        input: &TorrentInput,
        selection: &FileSelection,
        managed: Arc<ManagedTorrent>,
        known: Option<(SourceMetadata, usize)>,
    ) -> Result<Arc<dyn TorrentHandle>> {
        let (metadata, selected) = match known {
            Some(pair) => pair,
            None => {
                let metadata = managed
                    .with_metadata(|m| convert_metadata(&m.info))
                    .map_err(TorrentError::engine)?;
                let selected = select_file(&metadata.files, selection, input.file_index_hint)?;
                // Re-adding an existing torrent with a new selection:
                // narrow the download set to the newly selected file.
                let only: HashSet<usize> = [selected].into_iter().collect();
                self.runtime
                    .block_on(self.session.update_only_files(&managed, &only))
                    .map_err(TorrentError::engine)?;
                (metadata, selected)
            }
        };
        let engine = Arc::new(RqbitEngine::new(
            self.runtime.clone(),
            managed.clone(),
            metadata.clone(),
            selected,
            self.config.sparse.cache_cap_bytes,
        ));
        Ok(Arc::new(RqbitHandle {
            info_hash: input.info_hash,
            metadata,
            selected,
            managed,
            engine,
            sparse: self.config.sparse,
        }))
    }
}

fn convert_metadata<Buf: AsRef<[u8]>>(info: &ValidatedTorrentMetaV1Info<Buf>) -> SourceMetadata {
    let lengths = info.lengths();
    let files = info
        .iter_file_details_ext()
        .map(|fd| TorrentFile {
            path: fd.details.filename.to_string(),
            len: fd.details.len,
            offset: fd.offset,
        })
        .collect();
    SourceMetadata {
        piece_len: lengths.default_piece_length(),
        total_len: lengths.total_length(),
        piece_count: lengths.total_pieces(),
        files,
    }
}

pub struct RqbitHandle {
    info_hash: InfoHash,
    metadata: SourceMetadata,
    selected: usize,
    managed: Arc<ManagedTorrent>,
    engine: Arc<RqbitEngine>,
    sparse: SparseConfig,
}

impl TorrentHandle for RqbitHandle {
    fn info_hash(&self) -> InfoHash {
        self.info_hash
    }

    fn metadata(&self) -> SourceMetadata {
        self.metadata.clone()
    }

    fn selected_file(&self) -> usize {
        self.selected
    }

    fn stats(&self) -> TorrentStats {
        let stats = self.managed.stats();
        let file_len = self
            .metadata
            .files
            .get(self.selected)
            .map(|f| f.len)
            .unwrap_or(0);
        let progress_bytes = stats
            .file_progress
            .get(self.selected)
            .copied()
            .unwrap_or(0)
            .min(file_len);
        let (peers_connected, peers_seeders, download_bps, upload_bps, pieces_have) =
            match &stats.live {
                Some(live) => (
                    live.snapshot.peer_stats.live as usize,
                    Some(live.snapshot.peer_stats.live_seeders as usize),
                    live.download_speed.as_bytes(),
                    live.upload_speed.as_bytes(),
                    live.snapshot.downloaded_and_checked_pieces as u32,
                ),
                None => (0, None, 0, 0, 0),
            };
        let state = match stats.state {
            TorrentStatsState::Initializing { .. } => TorrentState::Initializing,
            TorrentStatsState::Live => {
                if stats.finished {
                    TorrentState::Seeding
                } else {
                    TorrentState::Downloading
                }
            }
            TorrentStatsState::Paused => TorrentState::Paused,
            TorrentStatsState::Error => TorrentState::Error,
        };
        TorrentStats {
            state,
            peers_connected,
            peers_seeders,
            download_bps,
            upload_bps,
            downloaded_bytes: stats.progress_bytes,
            uploaded_bytes: stats.uploaded_bytes,
            progress_bytes,
            total_bytes: file_len,
            pieces_have,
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

/// Anchor-stream positions (file byte offsets) for one request batch:
/// earliest piece of each zone, in zone order, deduplicated.
fn anchor_positions(
    requests: &[PieceRequest],
    metadata: &SourceMetadata,
    file: &TorrentFile,
) -> Vec<u64> {
    let mut anchors = Vec::new();
    for zone in [Zone::Head, Zone::Tail, Zone::Critical, Zone::Lookahead] {
        let earliest = requests
            .iter()
            .filter(|r| r.zone == zone)
            .map(|r| r.piece)
            .min();
        if let Some(piece) = earliest {
            let piece_start = piece as u64 * metadata.piece_len as u64;
            let pos = piece_start.saturating_sub(file.offset).min(file.len);
            if !anchors.contains(&pos) {
                anchors.push(pos);
            }
        }
    }
    anchors
}

struct EngineInner {
    generation: u64,
    anchors: Vec<u64>,
    /// Verified pieces read through streams, awaiting `take`.
    ready: HashMap<u32, Arc<[u8]>>,
    ready_order: VecDeque<u32>,
    ready_bytes: u64,
}

pub struct RqbitEngine {
    runtime: Arc<Runtime>,
    managed: Arc<ManagedTorrent>,
    metadata: SourceMetadata,
    file_index: usize,
    ready_cap_bytes: u64,
    inner: Mutex<EngineInner>,
    anchor_tx: mpsc::UnboundedSender<Vec<u64>>,
}

impl RqbitEngine {
    fn new(
        runtime: Arc<Runtime>,
        managed: Arc<ManagedTorrent>,
        metadata: SourceMetadata,
        file_index: usize,
        ready_cap_bytes: u64,
    ) -> Self {
        let (anchor_tx, mut anchor_rx) = mpsc::unbounded_channel::<Vec<u64>>();
        // Anchor task owns the FileStreams (their type is not nameable
        // outside librqbit) and keeps them positioned at the zone
        // anchors; dropping a stream withdraws its priority window.
        let anchor_managed = managed.clone();
        runtime.spawn(async move {
            let mut streams = Vec::new();
            while let Some(positions) = anchor_rx.recv().await {
                while streams.len() > positions.len() {
                    streams.pop();
                }
                for (index, pos) in positions.iter().enumerate() {
                    if index == streams.len() {
                        match anchor_managed.clone().stream(file_index).await {
                            Ok(stream) => streams.push(stream),
                            Err(_) => break,
                        }
                    }
                    if let Some(stream) = streams.get_mut(index)
                        && stream.position() != *pos
                    {
                        let _ = stream.seek(SeekFrom::Start(*pos)).await;
                    }
                }
            }
        });
        Self {
            runtime,
            managed,
            metadata,
            file_index,
            ready_cap_bytes,
            inner: Mutex::new(EngineInner {
                generation: 0,
                anchors: Vec::new(),
                ready: HashMap::new(),
                ready_order: VecDeque::new(),
                ready_bytes: 0,
            }),
            anchor_tx,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, EngineInner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn file(&self) -> Option<&TorrentFile> {
        self.metadata.files.get(self.file_index)
    }

    /// Reads one verified piece through a fresh stream. Blocks (async)
    /// until librqbit has the piece; the stream position also
    /// prioritises it. Only the overlap with the selected file is real
    /// data; the rest is padding (see module docs).
    async fn read_piece(&self, piece: u32) -> Option<Arc<[u8]>> {
        let file = self.file()?;
        let size = self.metadata.piece_size(piece)?;
        let piece_start = piece as u64 * self.metadata.piece_len as u64;
        let piece_end = piece_start + size as u64;
        let overlap_start = piece_start.max(file.offset);
        let overlap_end = piece_end.min(file.offset + file.len);
        if overlap_start >= overlap_end {
            return None;
        }
        let mut stream = self.managed.clone().stream(self.file_index).await.ok()?;
        stream
            .seek(SeekFrom::Start(overlap_start - file.offset))
            .await
            .ok()?;
        let mut buf = vec![0u8; size];
        let dst_start = (overlap_start - piece_start) as usize;
        let dst_end = dst_start + (overlap_end - overlap_start) as usize;
        stream.read_exact(&mut buf[dst_start..dst_end]).await.ok()?;
        Some(Arc::from(buf.into_boxed_slice()))
    }

    fn stash(&self, piece: u32, data: Arc<[u8]>) {
        let mut inner = self.lock();
        if inner.ready.insert(piece, data.clone()).is_none() {
            inner.ready_order.push_back(piece);
            inner.ready_bytes += data.len() as u64;
        }
        while inner.ready_bytes > self.ready_cap_bytes {
            let Some(oldest) = inner.ready_order.pop_front() else {
                break;
            };
            if let Some(evicted) = inner.ready.remove(&oldest) {
                inner.ready_bytes = inner.ready_bytes.saturating_sub(evicted.len() as u64);
            }
        }
    }
}

impl TorrentEngine for RqbitEngine {
    fn metadata(&self) -> SourceMetadata {
        self.metadata.clone()
    }

    // availability(): librqbit does not expose per-piece peer counts
    // publicly; the picker treats None as "unknown" (background order
    // falls back to piece order). Not fabricated.

    fn request(&self, requests: &[PieceRequest], generation: u64) -> telaneutra_source::Result<()> {
        let Some(file) = self.file() else {
            return Ok(());
        };
        let anchors = anchor_positions(requests, &self.metadata, file);
        let mut inner = self.lock();
        inner.generation = generation;
        if anchors != inner.anchors {
            inner.anchors = anchors.clone();
            drop(inner);
            let _ = self.anchor_tx.send(anchors);
        }
        Ok(())
    }

    fn cancel_generation(&self, generation: u64) {
        let mut inner = self.lock();
        if inner.generation == generation && !inner.anchors.is_empty() {
            inner.anchors.clear();
            drop(inner);
            let _ = self.anchor_tx.send(Vec::new());
        }
    }

    fn take_verified_piece(&self, piece: u32) -> Option<Arc<[u8]>> {
        let mut inner = self.lock();
        let data = inner.ready.remove(&piece)?;
        inner.ready_bytes = inner.ready_bytes.saturating_sub(data.len() as u64);
        Some(data)
    }

    fn wait_piece(&self, piece: u32, timeout: Duration) -> bool {
        if self.lock().ready.contains_key(&piece) {
            return true;
        }
        // The read itself is the wait: it completes exactly when the
        // piece is verified, and its stream position prioritises it.
        let read = self.read_piece(piece);
        match self
            .runtime
            .block_on(async { tokio::time::timeout(timeout, read).await })
        {
            Ok(Some(data)) => {
                self.stash(piece, data);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> (SourceMetadata, TorrentFile) {
        let file = TorrentFile {
            path: "movie.mkv".into(),
            len: 40 * 1024 * 1024,
            offset: 512 * 1024,
        };
        let metadata = SourceMetadata {
            piece_len: 1024 * 1024,
            total_len: 100 * 1024 * 1024,
            piece_count: 100,
            files: vec![file.clone()],
        };
        (metadata, file)
    }

    fn request(piece: u32, zone: Zone) -> PieceRequest {
        PieceRequest {
            piece,
            zone,
            deadline_ms: 0,
            duplicate: false,
        }
    }

    #[test]
    fn anchors_are_earliest_piece_per_zone_in_order() {
        let (metadata, file) = metadata();
        let requests = vec![
            request(21, Zone::Lookahead),
            request(20, Zone::Critical),
            request(1, Zone::Head),
            request(0, Zone::Head),
            request(40, Zone::Tail),
            request(22, Zone::Critical),
            request(60, Zone::Background),
        ];
        // Head piece 0 starts before the file: clamped to file start.
        // Background gets no anchor (not honourable via stream priority).
        assert_eq!(
            anchor_positions(&requests, &metadata, &file),
            vec![
                0,
                40 * 1024 * 1024 - 512 * 1024,
                20 * 1024 * 1024 - 512 * 1024,
                21 * 1024 * 1024 - 512 * 1024,
            ]
        );
    }

    #[test]
    fn anchors_deduplicate_overlapping_zones() {
        let (metadata, file) = metadata();
        let requests = vec![request(0, Zone::Head), request(0, Zone::Critical)];
        assert_eq!(anchor_positions(&requests, &metadata, &file), vec![0]);
    }
}
