//! librqbit adapter: the real engine behind [`TorrentSession`].
//!
//! Flow per `add`:
//! 1. `list_only` add of the magnet — metadata (and the peers that
//!    served it) without downloading file data, bounded by
//!    `metadata_timeout`;
//! 2. file selection over that metadata (pure, see [`crate::select`]);
//! 3. real add from the fetched torrent bytes with
//!    `only_files = [selected]` (so the file is created/resumed),
//!    `output_folder = <cache>/<info-hash>`, `overwrite` (resume),
//!    and the metadata peers as `initial_peers` so discovery is not
//!    repeated;
//!    Re-adding a torrent the session already manages (same
//!    info-hash) skips both phases and librqbit ignores the new
//!    add's options, so the selection is re-applied explicitly with
//!    `update_only_files([selected])` — otherwise the previous
//!    playback's narrowed `only_files = []` (or a different file
//!    from the same pack) stays in force. Every resolved selection
//!    is logged with its padding counts, legacy
//!    `_____padding_file_` entries included;
//! 4. on the first piece request, the selection is narrowed to
//!    `only_files = []`: librqbit then queues *no* pieces by itself
//!    (its selected set is empty) and only stream windows download.
//!    Without this, the sequential queue downloads the whole selected
//!    file and every peer slot not serving a deadline piece dilutes
//!    bandwidth into pieces playback may never reach.
//!
//! Priorities: librqbit's public API has no per-piece deadline hook —
//! *stream positions* are prioritised internally: each `FileStream`
//! queues a 32 MiB sequential window from its position and the piece
//! tracker interleaves those windows round-robin (shuffled) across
//! streams. Every extra anchor stream therefore takes an equal share
//! of peer slots. The adapter keeps at most two anchors: the earliest
//! critical piece (head at cold start, lookahead only when nothing
//! closer is missing) and, while it is still missing, the tail piece
//! demux probing needs. Lookahead/background get no anchor — the
//! primary stream's window already covers lookahead, and background
//! is gated in the picker until the window is have. Critical
//! duplication is *not* honourable through this API and is dropped,
//! not faked (see docs/ttff-benchmark.md §4.2).
//!
//! Verified pieces: a `FileStream` read only completes for pieces the
//! chunk tracker has hash-verified, so `wait_piece` reads the piece
//! through a stream and caches it; `take_verified_piece` serves only
//! that cache. Pieces are read whole, across neighbour files, so the
//! sparse reader can verify the piece hash; it slices strictly
//! inside the selected file before exposing bytes.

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
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::error::{Result, TorrentError};
use crate::input::TorrentInput;
use crate::select::{FileSelection, select_file, selection_summary};
use crate::session::{TorrentConfig, TorrentHandle, TorrentSession, TorrentState, TorrentStats};

pub struct RqbitSession {
    config: TorrentConfig,
    runtime: Arc<Runtime>,
    session: Arc<Session>,
}

impl RqbitSession {
    /// Starts the engine (DHT with persistence, trackers, LSD).
    /// No torrent is added yet. Session persistence stays off: with
    /// it, librqbit's fastresume validation accepts a have-bitfield
    /// whose sampled pieces fail their hash (`check_piece` returns
    /// `Ok(false)`, the validator only treats `Err` as broken), so a
    /// sparse cache hole would be served as verified zeros. Without
    /// persistence every cold add runs the full initial check; the
    /// sparse reader's own piece-hash verification covers the warm
    /// path. Revisit when upstream fixes the validator.
    ///
    /// Must be called from a non-async thread: the adapter owns a tokio
    /// runtime and blocks on it.
    pub fn new(config: TorrentConfig) -> Result<Self> {
        config.cache.ensure_dir()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            // librqbit offloads DNS/disk to the blocking pool;
            // the tokio default cap (512) lets thread count and
            // malloc arenas balloon. Four is plenty for one
            // streaming torrent.
            .max_blocking_threads(4)
            .thread_stack_size(512 * 1024)
            .enable_all()
            .build()
            .map_err(TorrentError::Cache)?;
        let options = SessionOptions {
            // Inert without persistence (see above); kept false so
            // nobody reads this as a working fastresume.
            fastresume: false,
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
                // Already managed (same info-hash added before): the
                // add options were ignored, so finish_add re-applies
                // the file selection explicitly.
                let handle = other.into_handle().ok_or_else(|| {
                    TorrentError::engine("list_only add returned no handle and no listing")
                })?;
                return self.finish_add(input, selection, handle, None, true);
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
        // A same-hash add racing phase 1 lands here as
        // AlreadyManaged with our `only_files` ignored; a fresh add
        // already carries it and must not wait for initialisation
        // just to re-apply the same set.
        let (handle, reopened) = match added {
            AddTorrentResponse::Added(_, handle) => (handle, false),
            AddTorrentResponse::AlreadyManaged(_, handle) => (handle, true),
            AddTorrentResponse::ListOnly(_) => {
                return Err(TorrentError::engine(
                    "add returned a listing instead of a torrent",
                ));
            }
        };
        self.finish_add(
            input,
            selection,
            handle,
            Some((metadata, selected)),
            reopened,
        )
    }

    fn remove(&self, info_hash: InfoHash) -> Result<()> {
        // `delete_files = false`: the cached files survive, only
        // the swarm stops. Absent hash is a no-op per the trait
        // contract, so check before deleting instead of matching
        // librqbit's error text.
        let id = librqbit::api::TorrentIdOrHash::Hash(librqbit::dht::Id20::new(info_hash.0));
        if self.session.get(id).is_none() {
            return Ok(());
        }
        self.runtime
            .block_on(self.session.delete(id, false))
            .map_err(TorrentError::engine)
    }

    fn purge(&self, info_hash: InfoHash) -> Result<()> {
        let id = librqbit::api::TorrentIdOrHash::Hash(librqbit::dht::Id20::new(info_hash.0));
        if self.session.get(id).is_some() {
            self.runtime
                .block_on(self.session.delete(id, true))
                .map_err(TorrentError::engine)?;
        }
        // Whatever the engine left (or never held), the cached
        // directory goes: a hole must not survive into the retry.
        let dir = self.config.cache.torrent_dir(&info_hash);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }
}

impl RqbitSession {
    fn finish_add(
        &self,
        input: &TorrentInput,
        selection: &FileSelection,
        managed: Arc<ManagedTorrent>,
        known: Option<(SourceMetadata, usize)>,
        reopened: bool,
    ) -> Result<Arc<dyn TorrentHandle>> {
        let (metadata, selected) = match known {
            Some(pair) => pair,
            None => {
                let metadata = managed
                    .with_metadata(|m| convert_metadata(&m.info))
                    .map_err(TorrentError::engine)?;
                let selected = select_file(&metadata.files, selection, input.file_index_hint)?;
                (metadata, selected)
            }
        };
        if reopened {
            // The session already held this info-hash, so librqbit
            // ignored the new add's options and the previous
            // playback's selection is still in force: narrowed to
            // stream-only (`only_files = []`, reads as finished and
            // disconnects seeders) or pointing at another file from
            // the same pack. Re-apply `[selected]` so the file is
            // created/resumed and queued like a fresh add; the new
            // engine narrows back to stream-only on first request.
            // `update_only_files` is rejected while initialising,
            // hence the wait — on a reopen the torrent is normally
            // already live, so this does not gate the common path.
            let session = self.session.clone();
            let managed = managed.clone();
            let only_files = HashSet::from([selected]);
            self.runtime
                .block_on(async move {
                    managed.wait_until_initialized().await?;
                    session.update_only_files(&managed, &only_files).await
                })
                .map_err(|err| {
                    TorrentError::engine(format!(
                        "re-applying only_files=[{selected}] on reopen: {err:#}"
                    ))
                })?;
        }
        eprintln!(
            "telaneutra: torrent selection info_hash={} reopened={reopened} {}",
            input.info_hash.to_hex(),
            selection_summary(&metadata.files, selected)
        );
        let engine = Arc::new(RqbitEngine::new(
            self.runtime.clone(),
            self.session.clone(),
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
        .map(|fd| {
            let path = fd.details.filename.to_string();
            TorrentFile {
                // Legacy padding carries no attr=p; fold the name
                // check in here so the flag alone is truthful for
                // every downstream consumer.
                padding: fd.details.attrs().padding
                    || telaneutra_source::is_legacy_padding_path(&path),
                path,
                len: fd.details.len,
                offset: fd.offset,
            }
        })
        .collect();
    let piece_hashes: Vec<[u8; 20]> = (0..lengths.total_pieces())
        .map(|piece| {
            info.info()
                .get_hash(piece)
                .and_then(|hash| <[u8; 20]>::try_from(hash).ok())
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    SourceMetadata {
        piece_len: lengths.default_piece_length(),
        total_len: lengths.total_length(),
        piece_count: lengths.total_pieces(),
        files,
        piece_hashes,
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
                // Stream-only selection (only_files = []) is
                // "finished" to librqbit even mid-playback; only a
                // complete selected file is seeding.
                if stats.finished && progress_bytes >= file_len {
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

/// Anchor-stream positions (file byte offsets) for one desired set:
/// at most two. Primary is the earliest critical piece (head at cold
/// start when no critical piece is missing, lookahead only as a last
/// resort); secondary is the tail while it is still missing and ahead
/// of the primary. Each librqbit stream queues a 32 MiB window and
/// windows interleave round-robin, so a third anchor would take a
/// third of peer slots away from the deadline window.
fn anchor_positions(
    requests: &[PieceRequest],
    metadata: &SourceMetadata,
    file: &TorrentFile,
) -> Vec<u64> {
    let pos_of = |piece: u32| {
        let piece_start = piece as u64 * metadata.piece_len as u64;
        piece_start.saturating_sub(file.offset).min(file.len)
    };
    let earliest = |zone: Zone| {
        requests
            .iter()
            .filter(|r| r.zone == zone)
            .min_by_key(|r| (r.deadline_ms, r.piece))
            .map(|r| r.piece)
    };
    // At cold start demux blocks on the head piece, so it owns
    // the primary window, not the critical piece behind it. A
    // head piece missing mid-playback (evicted) must not steal
    // the window from the playhead, hence the adjacency bound.
    let head = earliest(Zone::Head);
    let critical = earliest(Zone::Critical);
    let primary = match (head, critical) {
        (Some(head), Some(critical)) if critical <= head + 4 => Some(head),
        (_, Some(critical)) => Some(critical),
        (head, None) => head.or_else(|| earliest(Zone::Lookahead)),
    };
    let mut anchors = Vec::new();
    if let Some(piece) = primary {
        anchors.push(pos_of(piece));
    }
    if let Some(tail) = earliest(Zone::Tail)
        && primary.is_none_or(|piece| tail > piece)
    {
        let pos = pos_of(tail);
        if !anchors.contains(&pos) {
            anchors.push(pos);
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
    /// Persistent per-piece read tasks. A wait that times out must
    /// not drop its FileStream: dropping withdraws the 32 MiB
    /// priority window, and the sparse reader retries every
    /// 100 ms, so stream churn kept resetting the very queue the
    /// head piece needed (peers connected, download ~0).
    pending: HashMap<u32, JoinHandle<()>>,
    pending_order: VecDeque<u32>,
}

pub struct RqbitEngine {
    runtime: Arc<Runtime>,
    session: Arc<Session>,
    /// Selection narrowed to stream-only (`only_files = []`).
    narrowed: std::sync::atomic::AtomicBool,
    managed: Arc<ManagedTorrent>,
    metadata: SourceMetadata,
    file_index: usize,
    ready_cap_bytes: u64,
    inner: Arc<Mutex<EngineInner>>,
    ready_notify: Arc<Notify>,
    /// Latest anchor set only: a watch channel, not a queue, so a
    /// burst of seeks cannot backlog stale anchor sets (and the
    /// streams they would position) behind the anchor task.
    anchor_tx: watch::Sender<Vec<u64>>,
}

impl RqbitEngine {
    fn new(
        runtime: Arc<Runtime>,
        session: Arc<Session>,
        managed: Arc<ManagedTorrent>,
        metadata: SourceMetadata,
        file_index: usize,
        ready_cap_bytes: u64,
    ) -> Self {
        // The ready stash is a hand-off, not a cache: `wait_piece`
        // stashes one piece and the sparse reader takes it into
        // its own capped cache. Two pieces cover concurrent
        // waiters; inheriting the sparse cap here would retain a
        // second full cache of pieces nobody has taken.
        let piece_len = u64::from(metadata.piece_len).max(1);
        let ready_cap_bytes = ready_cap_bytes.min(2 * piece_len).max(piece_len);
        let (anchor_tx, mut anchor_rx) = watch::channel::<Vec<u64>>(Vec::new());
        // Anchor task owns the FileStreams (their type is not nameable
        // outside librqbit) and keeps them positioned at the zone
        // anchors; dropping a stream withdraws its priority window.
        // It always keeps at least one stream, parked at EOF (empty
        // queue, no dilution) when no anchor is wanted: with the
        // selection narrowed to stream-only the torrent reads as
        // "finished" to librqbit, and with no active stream it
        // disconnects seeders, forcing a reconnect on the next seek.
        let file_len = metadata
            .files
            .get(file_index)
            .map(|file| file.len)
            .unwrap_or(0);
        let anchor_managed = managed.clone();
        runtime.spawn(async move {
            let mut streams = Vec::new();
            // Park the keepalive stream before any narrowing can
            // make the torrent look finished.
            if let Ok(mut stream) = anchor_managed.clone().stream(file_index).await {
                let _ = stream.seek(SeekFrom::Start(file_len)).await;
                streams.push(stream);
            }
            while anchor_rx.changed().await.is_ok() {
                let positions = anchor_rx.borrow_and_update().clone();
                let positions = if positions.is_empty() {
                    vec![file_len]
                } else {
                    positions
                };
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
            session,
            narrowed: std::sync::atomic::AtomicBool::new(false),
            managed,
            metadata,
            file_index,
            ready_cap_bytes,
            inner: Arc::new(Mutex::new(EngineInner {
                generation: 0,
                anchors: Vec::new(),
                ready: HashMap::new(),
                ready_order: VecDeque::new(),
                ready_bytes: 0,
                pending: HashMap::new(),
                pending_order: VecDeque::new(),
            })),
            ready_notify: Arc::new(Notify::new()),
            anchor_tx,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, EngineInner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Narrow librqbit's selection to nothing, once, so its
    /// sequential queue stops downloading the whole selected file
    /// and only anchor/wait stream windows fetch pieces. Runs on the
    /// first request (the torrent must be initialized before
    /// `update_only_files` is accepted); failure is reported, never
    /// silently left downloading everything.
    fn ensure_stream_only(&self) -> telaneutra_source::Result<()> {
        use std::sync::atomic::Ordering;
        if self.narrowed.load(Ordering::Acquire) {
            return Ok(());
        }
        let session = self.session.clone();
        let managed = self.managed.clone();
        self.runtime
            .block_on(async move {
                managed.wait_until_initialized().await?;
                session.update_only_files(&managed, &HashSet::new()).await
            })
            .map_err(|err| {
                telaneutra_source::SourceError::Transport(format!(
                    "narrowing torrent to stream-only: {err:#}"
                ))
            })?;
        self.narrowed.store(true, Ordering::Release);
        Ok(())
    }

    fn file(&self) -> Option<&TorrentFile> {
        self.metadata.files.get(self.file_index)
    }

    /// Reads one verified piece through fresh streams. Blocks (async)
    /// until librqbit has the piece; the stream position also
    /// prioritises it. The whole piece is read, across every file it
    /// overlaps (padding segments are zero by definition), so the
    /// sparse reader can verify the piece hash before exposing any
    /// of it: a cache hole must surface as corruption, never as
    /// zero bytes reaching the demuxer.
    async fn read_piece(
        managed: Arc<ManagedTorrent>,
        metadata: SourceMetadata,
        file_index: usize,
        piece: u32,
    ) -> Option<Arc<[u8]>> {
        metadata.files.get(file_index)?;
        let size = metadata.piece_size(piece)?;
        let piece_start = piece as u64 * metadata.piece_len as u64;
        let piece_end = piece_start + size as u64;
        let mut buf = vec![0u8; size];
        for (index, file) in metadata.files.iter().enumerate() {
            let overlap_start = piece_start.max(file.offset);
            let overlap_end = piece_end.min(file.offset + file.len);
            if overlap_start >= overlap_end || file.is_padding() {
                continue;
            }
            let mut stream = managed.clone().stream(index).await.ok()?;
            stream
                .seek(SeekFrom::Start(overlap_start - file.offset))
                .await
                .ok()?;
            let dst_start = (overlap_start - piece_start) as usize;
            let dst_end = dst_start + (overlap_end - overlap_start) as usize;
            stream.read_exact(&mut buf[dst_start..dst_end]).await.ok()?;
        }
        Some(Arc::from(buf.into_boxed_slice()))
    }

    fn stash(inner: &Mutex<EngineInner>, cap: u64, piece: u32, data: Arc<[u8]>) {
        let mut inner = inner.lock().unwrap_or_else(|err| err.into_inner());
        if inner.ready.insert(piece, data.clone()).is_none() {
            inner.ready_order.push_back(piece);
            inner.ready_bytes += data.len() as u64;
        }
        while inner.ready_bytes > cap {
            let Some(oldest) = inner.ready_order.pop_front() else {
                break;
            };
            if let Some(evicted) = inner.ready.remove(&oldest) {
                inner.ready_bytes = inner.ready_bytes.saturating_sub(evicted.len() as u64);
            }
        }
    }
}

impl Drop for RqbitEngine {
    fn drop(&mut self) {
        // Pending reads hold the managed torrent; without this a
        // dropped engine keeps downloading behind the next stream.
        let mut inner = self.lock();
        for (_, task) in inner.pending.drain() {
            task.abort();
        }
        inner.pending_order.clear();
        inner.anchors.clear();
        drop(inner);
        self.anchor_tx.send_replace(Vec::new());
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
        self.ensure_stream_only()?;
        let Some(file) = self.file() else {
            return Ok(());
        };
        let anchors = anchor_positions(requests, &self.metadata, file);
        let mut inner = self.lock();
        if inner.generation != generation {
            // Seek: stale pending reads withdraw their windows.
            for (_, task) in inner.pending.drain() {
                task.abort();
            }
            inner.pending_order.clear();
        }
        inner.generation = generation;
        if anchors != inner.anchors {
            inner.anchors = anchors.clone();
            drop(inner);
            self.anchor_tx.send_replace(anchors);
        }
        Ok(())
    }

    fn cancel_generation(&self, generation: u64) {
        let mut inner = self.lock();
        if inner.generation == generation {
            for (_, task) in inner.pending.drain() {
                task.abort();
            }
            inner.pending_order.clear();
            if !inner.anchors.is_empty() {
                inner.anchors.clear();
                drop(inner);
                self.anchor_tx.send_replace(Vec::new());
            }
        }
    }

    fn take_verified_piece(&self, piece: u32) -> Option<Arc<[u8]>> {
        let mut inner = self.lock();
        let data = inner.ready.remove(&piece)?;
        inner.ready_bytes = inner.ready_bytes.saturating_sub(data.len() as u64);
        // Taken pieces leave their id in `ready_order`; without
        // compaction it grows one entry per piece read for the
        // whole session. Rebuild amortized, only when stale ids
        // dominate.
        if inner.ready_order.len() > 64 && inner.ready_order.len() > inner.ready.len() * 4 {
            let mut order = std::mem::take(&mut inner.ready_order);
            order.retain(|id| inner.ready.contains_key(id));
            inner.ready_order = order;
        }
        Some(data)
    }

    fn wait_piece(&self, piece: u32, timeout: Duration) -> bool {
        if self.ensure_stream_only().is_err() {
            return false;
        }
        {
            let mut inner = self.lock();
            if inner.ready.contains_key(&piece) {
                return true;
            }
            // Cap concurrent pending streams: each queues a 32 MiB
            // window, so unbounded stale waits dilute peer slots.
            // Sequential demux + audio need at most a few.
            const MAX_PENDING: usize = 4;
            if !inner.pending.contains_key(&piece) {
                // Evict the oldest stale wait rather than refusing
                // the piece the reader is blocked on now.
                while inner.pending.len() >= MAX_PENDING {
                    let Some(oldest) = inner.pending_order.pop_front() else {
                        break;
                    };
                    if let Some(task) = inner.pending.remove(&oldest) {
                        task.abort();
                    }
                }
                let managed = self.managed.clone();
                let metadata = self.metadata.clone();
                let file_index = self.file_index;
                let inner_arc = self.inner.clone();
                let notify = self.ready_notify.clone();
                let cap = self.ready_cap_bytes;
                let task = self.runtime.spawn(async move {
                    let data = Self::read_piece(managed, metadata, file_index, piece).await;
                    if let Some(data) = data {
                        Self::stash(&inner_arc, cap, piece, data);
                    }
                    let mut inner = inner_arc.lock().unwrap_or_else(|err| err.into_inner());
                    inner.pending.remove(&piece);
                    inner.pending_order.retain(|p| *p != piece);
                    notify.notify_waiters();
                });
                inner.pending_order.push_back(piece);
                inner.pending.insert(piece, task);
            }
        }
        // Wait without owning the stream: a timeout here leaves
        // the pending read (and its priority window) alive for
        // the next retry instead of churning it every 100 ms.
        let notify = self.ready_notify.clone();
        let inner = self.inner.clone();
        self.runtime.block_on(async move {
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                if inner
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .ready
                    .contains_key(&piece)
                {
                    return true;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                let notified = notify.notified();
                tokio::pin!(notified);
                // Register before re-checking via the loop head on
                // wake; a notify between check and wait is held by
                // Notify's permit only for notify_one, so bound the
                // sleep as a backstop.
                let _ =
                    tokio::time::timeout(remaining.min(Duration::from_millis(50)), notified).await;
            }
        })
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
            padding: false,
        };
        let metadata = SourceMetadata {
            piece_len: 1024 * 1024,
            total_len: 100 * 1024 * 1024,
            piece_count: 100,
            files: vec![file.clone()],
            piece_hashes: vec![],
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
    fn anchors_are_primary_plus_tail_never_lookahead_or_background() {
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
        // Two anchors only: earliest critical, then tail. The head
        // here is far behind the playhead (evicted), so it must
        // not steal the primary window; lookahead is inside the
        // primary stream's 32 MiB window; background never anchors.
        assert_eq!(
            anchor_positions(&requests, &metadata, &file),
            vec![20 * 1024 * 1024 - 512 * 1024, 40 * 1024 * 1024 - 512 * 1024,]
        );
    }

    #[test]
    fn anchors_cold_start_head_plus_tail_then_tail_drops() {
        let (metadata, file) = metadata();
        // Cold start: head missing with critical right behind it;
        // demux blocks on head, so head owns the primary window.
        let cold = vec![
            request(0, Zone::Head),
            request(1, Zone::Head),
            request(2, Zone::Critical),
            request(40, Zone::Tail),
        ];
        assert_eq!(
            anchor_positions(&cold, &metadata, &file),
            vec![0, 40 * 1024 * 1024 - 512 * 1024]
        );
        // Tail have (absent from the desired set): single anchor.
        let warm = vec![request(20, Zone::Critical), request(21, Zone::Lookahead)];
        assert_eq!(
            anchor_positions(&warm, &metadata, &file),
            vec![20 * 1024 * 1024 - 512 * 1024]
        );
        // Background-only and empty sets withdraw all anchors.
        assert!(anchor_positions(&[request(60, Zone::Background)], &metadata, &file).is_empty());
        assert!(anchor_positions(&[], &metadata, &file).is_empty());
        // Playhead inside the tail: primary covers it, no duplicate.
        let at_tail = vec![request(40, Zone::Critical), request(40, Zone::Tail)];
        assert_eq!(anchor_positions(&at_tail, &metadata, &file).len(), 1);
    }
}
