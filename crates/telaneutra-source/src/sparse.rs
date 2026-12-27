//! Sparse streaming reader over verified torrent pieces.
//!
//! `SparseReader` presents one file inside a torrent as a [`RangeReader`]
//! while only a window of pieces is present locally:
//! - a bitmap tracks pieces that are verified **and retained** in the
//!   byte-capped LRU cache (eviction clears the bit, so the piece can be
//!   re-requested);
//! - the first and last pieces are pinned in the cache (demux probing
//!   reads them repeatedly and they must never be evicted; pinning
//!   the whole head/tail picker zones would retain 4 pieces forever,
//!   32 MiB on an 8 MiB-piece torrent, for probing that only needs
//!   the container header and the tail index);
//! - the playhead window drives the pure picker: critical/lookahead zones
//!   and deadlines derive from bitrate and buffered-ahead bytes;
//! - a seek bumps the generation and cancels the previous generation's
//!   deadlines at the engine; reads belonging to the old generation fail
//!   with [`SourceError::Cancelled`];
//! - duplication is picker-guaranteed critical-only, and re-checked here
//!   before anything reaches the engine.
//!
//! Piece indices in the bitmap/cache/picker are *file-local* (0 = first
//! piece overlapping the file); translation to torrent piece indices
//! happens only at the engine boundary.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::bitmap::PieceBitmap;
use crate::cache::{InsertOutcome, PieceCache};
use crate::error::{Result, SourceError};
use crate::picker::{self, InFlight, PickerConfig, PickerInput, PieceRequest, Zone};
use crate::range::RangeReader;
use crate::torrent::TorrentEngine;

/// Millisecond clock, injectable for deterministic tests.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn monotonic_clock() -> Clock {
    let start = Instant::now();
    Arc::new(move || start.elapsed().as_millis() as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparseConfig {
    pub picker: PickerConfig,
    /// LRU cap in bytes. Must hold at least one piece; the effective
    /// cap is raised to four pieces when pieces are large (pinned
    /// first/last plus the current and next sequential piece —
    /// below that, every packet read re-fetches a whole piece
    /// through the engine). The cache duplicates bytes the engine
    /// already holds on disk, so it is sized for re-reads (demux
    /// probing, seek-back), not as a download buffer: the picker
    /// window and the engine's disk cache are the buffer.
    pub cache_cap_bytes: u64,
    /// How long a blocking read waits for a missing piece.
    pub read_timeout_ms: u64,
    /// Initial stream bitrate; 0 = unknown. Update via `set_bitrate`.
    pub bitrate_bps: u64,
}

impl Default for SparseConfig {
    fn default() -> Self {
        Self {
            picker: PickerConfig::default(),
            cache_cap_bytes: 32 * 1024 * 1024,
            read_timeout_ms: 30_000,
            bitrate_bps: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparseStats {
    pub generation: u64,
    pub playhead: u64,
    pub buffered_ahead: u64,
    pub have_pieces: u32,
    pub local_pieces: u32,
    pub in_flight: usize,
    pub cached_bytes: u64,
    pub cache_cap_bytes: u64,
}

struct State {
    cache: PieceCache,
    bitmap: PieceBitmap,
    in_flight: HashMap<u32, InFlight>,
    playhead: u64,
    expected_next: u64,
    generation: u64,
    bitrate_bps: u64,
    last_drive_piece: Option<u32>,
    /// Last desired set sent to the engine (file-local pieces), so an
    /// unchanged window is not re-sent on every drive.
    last_desired: Vec<PieceRequest>,
}

pub struct SparseReader {
    engine: Arc<dyn TorrentEngine>,
    piece_len: u32,
    total_len: u64,
    file_offset: u64,
    file_len: u64,
    first_piece: u32,
    local_pieces: u32,
    /// `file_offset % piece_len`: shifts file coordinates into
    /// piece-aligned coordinates for the picker.
    shift: u64,
    piece_hashes: Vec<[u8; 20]>,
    config: SparseConfig,
    /// Live read timeout: open/probe waits long for head/tail,
    /// pump reads stay short so a stall surfaces fast.
    read_timeout_ms: std::sync::atomic::AtomicU64,
    clock: Clock,
    state: Mutex<State>,
}

impl SparseReader {
    pub fn new(
        engine: Arc<dyn TorrentEngine>,
        file_offset: u64,
        file_len: u64,
        config: SparseConfig,
    ) -> Result<Self> {
        Self::with_clock(engine, file_offset, file_len, config, monotonic_clock())
    }

    /// Reader for `metadata.files[file_index]`.
    pub fn for_file(
        engine: Arc<dyn TorrentEngine>,
        file_index: usize,
        config: SparseConfig,
    ) -> Result<Self> {
        let meta = engine.metadata();
        let file = meta
            .files
            .get(file_index)
            .ok_or_else(|| SourceError::InvalidSource(format!("no file at index {file_index}")))?;
        Self::new(engine, file.offset, file.len, config)
    }

    pub fn with_clock(
        engine: Arc<dyn TorrentEngine>,
        file_offset: u64,
        file_len: u64,
        config: SparseConfig,
        clock: Clock,
    ) -> Result<Self> {
        let meta = engine.metadata();
        if meta.piece_len == 0 {
            return Err(SourceError::InvalidSource("torrent piece_len is 0".into()));
        }
        if file_offset.saturating_add(file_len) > meta.total_len {
            return Err(SourceError::InvalidSource(
                "file range exceeds torrent length".into(),
            ));
        }
        if config.cache_cap_bytes < meta.piece_len as u64 {
            return Err(SourceError::InvalidSource(
                "cache cap smaller than one piece".into(),
            ));
        }
        let piece_len = meta.piece_len;
        let first_piece = (file_offset / piece_len as u64) as u32;
        let local_pieces = if file_len == 0 {
            0
        } else {
            let last = (file_offset + file_len - 1) / piece_len as u64;
            (last - first_piece as u64 + 1) as u32
        };
        Ok(Self {
            piece_hashes: meta.piece_hashes.clone(),
            engine,
            piece_len,
            total_len: meta.total_len,
            file_offset,
            file_len,
            first_piece,
            local_pieces,
            shift: file_offset % piece_len as u64,
            read_timeout_ms: std::sync::atomic::AtomicU64::new(config.read_timeout_ms),
            config,
            clock,
            state: Mutex::new(State {
                // Floor of four pieces (see `cache_cap_bytes`):
                // proportional to piece size, so a large-piece
                // torrent retains its working set and no more.
                cache: PieceCache::new(config.cache_cap_bytes.max(4 * u64::from(piece_len))),
                bitmap: PieceBitmap::new(local_pieces),
                in_flight: HashMap::new(),
                playhead: 0,
                expected_next: 0,
                generation: 0,
                bitrate_bps: config.bitrate_bps,
                last_drive_piece: None,
                last_desired: Vec::new(),
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned lock means another thread panicked mid-update; the
        // state is still structurally usable, and reads must not cascade.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_pinned_piece(&self, local: u32) -> bool {
        // First/last only, narrower than the picker's head/tail
        // download zones: priority is cheap, pinning is retention.
        local == 0 || local + 1 == self.local_pieces
    }

    fn expected_piece_len(&self, local: u32) -> usize {
        let torrent_piece = self.first_piece + local;
        let start = torrent_piece as u64 * self.piece_len as u64;
        self.total_len
            .saturating_sub(start)
            .min(self.piece_len as u64) as usize
    }

    fn buffered_ahead_locked(&self, st: &State) -> u64 {
        if self.file_len == 0 || st.playhead >= self.file_len {
            return 0;
        }
        let local = self.local_piece_of(st.playhead);
        let contiguous = st.bitmap.contiguous_from(local) as u64;
        if contiguous == 0 {
            return 0;
        }
        // End of the contiguous run in file coordinates.
        let run_end_piece = local as u64 + contiguous;
        let run_end = (run_end_piece * self.piece_len as u64)
            .saturating_sub(self.shift)
            .min(self.file_len);
        run_end.saturating_sub(st.playhead)
    }

    fn local_piece_of(&self, file_pos: u64) -> u32 {
        ((self.file_offset + file_pos) / self.piece_len as u64) as u32 - self.first_piece
    }

    /// Length + hash check for one piece. Pure over `&self` (the
    /// hashes are immutable after construction), so callers run it
    /// *without* the state lock: hashing an 8 MiB piece must not
    /// stall playhead updates, stats or cache-hit reads behind it.
    fn verify_piece(&self, local: u32, data: Arc<[u8]>) -> Result<Arc<[u8]>> {
        let expected = self.expected_piece_len(local);
        if data.len() != expected {
            return Err(SourceError::PieceLength {
                piece: self.first_piece + local,
                expected,
                got: data.len(),
            });
        }
        // Never expose unverified bytes: a cache hole reads back as
        // zeros through the engine, and the demuxer would report a
        // bogus container error at offset 0 instead of the truth.
        if let Some(expected_hash) = self.piece_hashes.get((self.first_piece + local) as usize)
            && crate::sha1::sha1(&data) != *expected_hash
        {
            return Err(SourceError::PieceCorrupt {
                piece: self.first_piece + local,
            });
        }
        Ok(data)
    }

    /// Verifies a piece outside the lock, then commits the outcome
    /// under it. `generation` is the generation the piece was
    /// requested under: if a seek moved on while verification ran,
    /// the new generation owns `in_flight`/bitmap bookkeeping, so a
    /// stale outcome must not remove its entries or clear its bits.
    /// Verified bytes are still cached — they are valid regardless
    /// of generation — and the bitmap updates that follow from the
    /// cache contents stay truthful under the lock.
    /// Returns the bytes regardless of whether the cache retained
    /// them.
    fn ingest(&self, local: u32, data: Arc<[u8]>, generation: u64) -> Result<Arc<[u8]>> {
        match self.verify_piece(local, data) {
            Ok(data) => {
                let pinned = self.is_pinned_piece(local);
                let mut st = self.lock();
                match st.cache.insert(local, data.clone(), pinned) {
                    InsertOutcome::Stored { evicted } => {
                        st.bitmap.set(local);
                        for e in evicted {
                            st.bitmap.clear(e);
                        }
                    }
                    InsertOutcome::RejectedOversize | InsertOutcome::RejectedNoRoom => {
                        // Usable for this read, just not retained.
                        // Only clear the bit if the cache truly does
                        // not hold the piece: a concurrent ingest may
                        // have stored a copy in the meantime.
                        if !st.cache.contains(local) {
                            st.bitmap.clear(local);
                        }
                    }
                }
                if st.generation == generation {
                    st.in_flight.remove(&local);
                }
                Ok(data)
            }
            Err(err) => {
                let mut st = self.lock();
                if st.generation == generation {
                    st.in_flight.remove(&local);
                    if matches!(err, SourceError::PieceCorrupt { .. }) && !st.cache.contains(local)
                    {
                        st.bitmap.clear(local);
                    }
                }
                Err(err)
            }
        }
    }

    /// Collects any in-flight pieces the engine now has verified.
    /// Returns how many arrived. The engine call and the hash
    /// verification run without the state lock (see
    /// [`SparseReader::ingest`]); only the snapshot and each commit
    /// take it, briefly.
    pub fn poll(&self) -> Result<usize> {
        let (pending, generation) = {
            let st = self.lock();
            (
                st.in_flight.keys().copied().collect::<Vec<u32>>(),
                st.generation,
            )
        };
        let mut arrived = 0;
        for local in pending {
            if let Some(data) = self.engine.take_verified_piece(self.first_piece + local) {
                self.ingest(local, data, generation)?;
                arrived += 1;
            }
        }
        Ok(arrived)
    }

    /// Runs the picker once and sends the engine the *full* desired
    /// set for this generation: fresh picks, critical-only duplicates
    /// and every in-flight window piece with its current deadline.
    /// The set replaces the previous one (see
    /// [`TorrentEngine::request`]), so adapters always see the whole
    /// deadline window — never an incremental batch from which a
    /// still-missing head/tail/critical piece has silently vanished.
    /// An unchanged set is not re-sent. Returns how many requests
    /// were sent (0 when unchanged).
    pub fn drive(&self) -> Result<usize> {
        self.poll()?;
        let availability = self.engine.availability();
        let (requests, generation, previously_in_flight, unchanged) = {
            let mut st = self.lock();
            let now = (self.clock)();
            let buffered = self.buffered_ahead_locked(&st);
            let local_availability: Option<&[u32]> = availability.as_deref().and_then(|a| {
                let start = self.first_piece as usize;
                a.get(start..start + self.local_pieces as usize)
            });
            let in_flight: Vec<InFlight> = st.in_flight.values().copied().collect();
            let input = PickerInput {
                piece_count: self.local_pieces,
                piece_len: self.piece_len,
                file_len: self.file_len + self.shift,
                have: &st.bitmap,
                in_flight: &in_flight,
                availability: local_availability,
                playhead: st.playhead + self.shift,
                buffered_ahead: buffered,
                bitrate_bps: st.bitrate_bps,
                now_ms: now,
            };
            let picks = picker::pick(&input, &self.config.picker);
            // In-flight window pieces carried into the desired set with
            // recomputed zone/deadline, computed while `input` borrows
            // the bitmap, applied below. Background in-flight pieces
            // (picked in a surplus moment, window since moved) are
            // dropped from the set: they must not keep competing.
            let picked: std::collections::HashSet<u32> = picks.iter().map(|p| p.piece).collect();
            let carry: Vec<PieceRequest> = in_flight
                .iter()
                .filter(|flight| !picked.contains(&flight.piece))
                .filter_map(|flight| {
                    let zone = picker::classify(flight.piece, &input, &self.config.picker);
                    if zone == Zone::Background {
                        return None;
                    }
                    Some(PieceRequest {
                        piece: flight.piece,
                        zone,
                        deadline_ms: picker::deadline_ms(flight.piece, &input, &self.config.picker),
                        duplicate: false,
                    })
                })
                .collect();
            // `input` borrow ends here; mutation below is exclusive.
            let mut requests: Vec<PieceRequest> = Vec::new();
            for pick in picks {
                // Belt and braces: duplication is critical-only even if
                // the picker contract ever changes.
                if pick.duplicate && pick.zone != Zone::Critical {
                    continue;
                }
                match st.in_flight.get_mut(&pick.piece) {
                    Some(existing) if pick.duplicate => {
                        existing.copies = existing.copies.saturating_add(1);
                        existing.requested_at_ms = now;
                        existing.deadline_ms = pick.deadline_ms;
                    }
                    Some(_) => continue,
                    None => {
                        st.in_flight.insert(
                            pick.piece,
                            InFlight {
                                piece: pick.piece,
                                copies: 1,
                                requested_at_ms: now,
                                deadline_ms: pick.deadline_ms,
                            },
                        );
                    }
                }
                requests.push(pick);
            }
            for request in carry {
                if let Some(existing) = st.in_flight.get_mut(&request.piece) {
                    existing.deadline_ms = request.deadline_ms;
                }
                requests.push(request);
            }
            // Priority order for deadline engines: zone, then earliest
            // deadline, then piece; duplicates ahead of the plain
            // request for the same piece.
            requests.sort_by_key(|r| (r.zone, r.deadline_ms, r.piece, !r.duplicate));
            st.last_drive_piece = Some(self.local_piece_of(st.playhead.min(self.file_len)));
            let previously: std::collections::HashSet<u32> =
                in_flight.iter().map(|f| f.piece).collect();
            let unchanged = requests == st.last_desired;
            if !unchanged {
                st.last_desired = requests.clone();
            }
            (requests, st.generation, previously, unchanged)
        };
        if unchanged {
            return Ok(0);
        }
        let translated: Vec<PieceRequest> = requests
            .iter()
            .map(|r| PieceRequest {
                piece: self.first_piece + r.piece,
                ..*r
            })
            .collect();
        let count = translated.len();
        if let Err(err) = self.engine.request(&translated, generation) {
            // Roll back bookkeeping so the next drive re-issues these
            // instead of believing they are in flight forever.
            let mut st = self.lock();
            if st.generation == generation {
                st.last_desired.clear();
                for request in &requests {
                    if request.duplicate {
                        if let Some(existing) = st.in_flight.get_mut(&request.piece) {
                            existing.copies = existing.copies.saturating_sub(1).max(1);
                        }
                    } else if !previously_in_flight.contains(&request.piece) {
                        st.in_flight.remove(&request.piece);
                    }
                }
            }
            return Err(err);
        }
        Ok(count)
    }

    /// Playback position update (continuous): moves the window without
    /// cancelling deadlines. Use [`SparseReader::seek`] for jumps.
    pub fn set_playhead(&self, offset: u64) -> Result<()> {
        let crossed = {
            let mut st = self.lock();
            st.playhead = offset.min(self.file_len);
            let piece = self.local_piece_of(st.playhead);
            st.last_drive_piece != Some(piece)
        };
        if crossed {
            self.drive()?;
        }
        Ok(())
    }

    /// Jump to `offset`: new generation, previous deadlines cancelled at
    /// the engine, window re-picked around the new playhead. Head/tail
    /// pieces stay pinned; missing ones are re-requested under the new
    /// generation.
    pub fn seek(&self, offset: u64) -> Result<()> {
        let old_generation = {
            let mut st = self.lock();
            let old = st.generation;
            st.generation = st.generation.wrapping_add(1);
            st.playhead = offset.min(self.file_len);
            st.expected_next = st.playhead;
            st.in_flight.clear();
            st.last_drive_piece = None;
            st.last_desired.clear();
            old
        };
        self.engine.cancel_generation(old_generation);
        self.drive()?;
        Ok(())
    }

    pub fn set_read_timeout_ms(&self, ms: u64) {
        self.read_timeout_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn set_bitrate(&self, bitrate_bps: u64) {
        self.lock().bitrate_bps = bitrate_bps;
    }

    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub fn playhead(&self) -> u64 {
        self.lock().playhead
    }

    pub fn bitmap(&self) -> PieceBitmap {
        self.lock().bitmap.clone()
    }

    pub fn stats(&self) -> SparseStats {
        let st = self.lock();
        SparseStats {
            generation: st.generation,
            playhead: st.playhead,
            buffered_ahead: self.buffered_ahead_locked(&st),
            have_pieces: st.bitmap.count_set(),
            local_pieces: self.local_pieces,
            in_flight: st.in_flight.len(),
            cached_bytes: st.cache.bytes(),
            cache_cap_bytes: st.cache.cap_bytes(),
        }
    }

    fn ensure_piece(&self, local: u32, generation: u64, deadline: Instant) -> Result<Arc<[u8]>> {
        loop {
            {
                let mut st = self.lock();
                if st.generation != generation {
                    return Err(SourceError::Cancelled { generation });
                }
                if let Some(data) = st.cache.get(local) {
                    return Ok(data);
                }
            }
            // Engine may already hold it (evicted earlier, or arrived
            // without being in flight).
            if let Some(data) = self.engine.take_verified_piece(self.first_piece + local) {
                return self.ingest(local, data, generation);
            }
            self.drive()?;
            let now = Instant::now();
            if now >= deadline {
                return Err(SourceError::PieceUnavailable {
                    piece: self.first_piece + local,
                });
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            self.engine.wait_piece(self.first_piece + local, wait);
        }
    }
}

impl RangeReader for SparseReader {
    fn len(&self) -> u64 {
        self.file_len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() || offset >= self.file_len {
            return Ok(0);
        }
        // Sequential reads advance the window; jumps are seeks (new
        // generation, old deadlines cancelled).
        let generation = {
            let st = self.lock();
            let sequential = offset == st.expected_next;
            let in_window = offset >= st.playhead
                && offset
                    < st.playhead
                        .saturating_add(self.config.picker.lookahead_bytes(st.bitrate_bps));
            if sequential || in_window {
                st.generation
            } else {
                drop(st);
                self.seek(offset)?;
                self.generation()
            }
        };
        if offset == self.lock().expected_next {
            // Keep the window centred on the read position without
            // cancelling anything.
            let _ = self.set_playhead(offset);
        }
        let want = buf.len().min((self.file_len - offset) as usize);
        let deadline = Instant::now()
            + Duration::from_millis(
                self.read_timeout_ms
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
        let mut filled = 0usize;
        while filled < want {
            let pos = offset + filled as u64;
            let local = self.local_piece_of(pos);
            let data = self.ensure_piece(local, generation, deadline)?;
            let within = ((self.file_offset + pos) % self.piece_len as u64) as usize;
            let n = (want - filled).min(data.len().saturating_sub(within));
            if n == 0 {
                return Err(SourceError::Protocol(format!(
                    "piece {} shorter than file mapping",
                    self.first_piece + local
                )));
            }
            buf[filled..filled + n].copy_from_slice(&data[within..within + n]);
            filled += n;
        }
        let mut st = self.lock();
        if st.generation == generation {
            st.expected_next = offset + filled as u64;
        }
        Ok(filled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent::TorrentMetadata;
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Deterministic fake engine: pieces become takeable only when the
    /// test releases them (or all at once with `release_all`).
    struct FakeEngine {
        data: Vec<u8>,
        piece_len: u32,
        files: Vec<crate::torrent::TorrentFile>,
        inner: Mutex<FakeInner>,
        changed: Condvar,
        wrong_len_piece: Option<u32>,
        piece_hashes: Vec<[u8; 20]>,
        zero_piece: Option<u32>,
        /// When set, `take_verified_piece` calls back into this
        /// reader (stats) before returning: it only completes if
        /// the caller is not holding the reader's state lock.
        probe: Mutex<Option<std::sync::Weak<SparseReader>>>,
    }

    #[derive(Default)]
    struct FakeInner {
        released: std::collections::HashSet<u32>,
        requests: Vec<(u64, Vec<PieceRequest>)>,
        cancels: Vec<u64>,
        waiting: bool,
        fail_next_request: bool,
    }

    impl FakeEngine {
        fn new(data: Vec<u8>, piece_len: u32) -> Arc<Self> {
            Arc::new(Self {
                data,
                piece_len,
                files: vec![],
                inner: Mutex::new(FakeInner::default()),
                changed: Condvar::new(),
                wrong_len_piece: None,
                piece_hashes: vec![],
                zero_piece: None,
                probe: Mutex::new(None),
            })
        }

        fn piece_count(&self) -> u32 {
            (self.data.len() as u64).div_ceil(self.piece_len as u64) as u32
        }

        fn release(&self, piece: u32) {
            self.inner.lock().unwrap().released.insert(piece);
            self.changed.notify_all();
        }

        fn release_all(&self) {
            let mut inner = self.inner.lock().unwrap();
            for p in 0..self.piece_count() {
                inner.released.insert(p);
            }
            drop(inner);
            self.changed.notify_all();
        }

        fn fail_next_request(&self) {
            self.inner.lock().unwrap().fail_next_request = true;
        }

        fn requests(&self) -> Vec<(u64, Vec<PieceRequest>)> {
            self.inner.lock().unwrap().requests.clone()
        }

        fn cancels(&self) -> Vec<u64> {
            self.inner.lock().unwrap().cancels.clone()
        }

        fn wait_until_waiting(&self) {
            let mut inner = self.inner.lock().unwrap();
            while !inner.waiting {
                inner = self.changed.wait(inner).unwrap();
            }
        }
    }

    impl TorrentEngine for FakeEngine {
        fn metadata(&self) -> TorrentMetadata {
            TorrentMetadata {
                piece_len: self.piece_len,
                total_len: self.data.len() as u64,
                piece_count: self.piece_count(),
                files: self.files.clone(),
                piece_hashes: self.piece_hashes.clone(),
            }
        }

        fn request(&self, requests: &[PieceRequest], generation: u64) -> Result<()> {
            let mut inner = self.inner.lock().unwrap();
            if inner.fail_next_request {
                inner.fail_next_request = false;
                return Err(SourceError::Transport("engine down".into()));
            }
            inner.requests.push((generation, requests.to_vec()));
            Ok(())
        }

        fn cancel_generation(&self, generation: u64) {
            self.inner.lock().unwrap().cancels.push(generation);
        }

        fn take_verified_piece(&self, piece: u32) -> Option<Arc<[u8]>> {
            if let Some(reader) = self
                .probe
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|w| w.upgrade())
            {
                // Re-entrant read of reader state from inside the
                // engine call: deadlocks if poll/ensure_piece hold
                // the state lock across take + hash verification.
                let _ = reader.stats();
            }
            if !self.inner.lock().unwrap().released.contains(&piece) {
                return None;
            }
            let start = piece as usize * self.piece_len as usize;
            if start >= self.data.len() {
                return None;
            }
            let end = (start + self.piece_len as usize).min(self.data.len());
            let mut bytes = self.data[start..end].to_vec();
            if self.zero_piece == Some(piece) {
                bytes.fill(0);
            }
            if self.wrong_len_piece == Some(piece) {
                bytes.truncate(bytes.len() / 2);
            }
            Some(Arc::from(bytes))
        }

        fn wait_piece(&self, piece: u32, timeout: Duration) -> bool {
            let mut inner = self.inner.lock().unwrap();
            inner.waiting = true;
            self.changed.notify_all();
            let deadline = Instant::now() + timeout;
            while !inner.released.contains(&piece) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (guard, _) = self.changed.wait_timeout(inner, remaining).unwrap();
                inner = guard;
            }
            inner.waiting = false;
            inner.released.contains(&piece)
        }
    }

    fn config() -> SparseConfig {
        SparseConfig {
            picker: PickerConfig {
                head_pieces: 1,
                tail_pieces: 1,
                critical_secs: 5,
                lookahead_secs: 20,
                max_inflight: 8,
                ..PickerConfig::default()
            },
            cache_cap_bytes: 10_000,
            read_timeout_ms: 2_000,
            bitrate_bps: 8_000, // 1_000 B/s == 1 piece/s
        }
    }

    // 20 pieces x 1_000 B.
    fn data() -> Vec<u8> {
        (0..20_000u32).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn reads_across_pieces_and_short_at_eof() {
        let engine = FakeEngine::new(data(), 1_000);
        engine.release_all();
        let reader = SparseReader::new(engine, 0, 20_000, config()).unwrap();
        let mut buf = [0u8; 2_500];
        assert_eq!(reader.read_at(500, &mut buf).unwrap(), 2_500);
        assert_eq!(&buf[..], &data()[500..3_000]);
        let mut tail = [0u8; 100];
        assert_eq!(reader.read_at(19_950, &mut tail).unwrap(), 50);
        assert_eq!(&tail[..50], &data()[19_950..20_000]);
        assert_eq!(reader.read_at(20_000, &mut tail).unwrap(), 0);
        assert_eq!(reader.len(), 20_000);
    }

    #[test]
    fn file_starting_mid_piece_maps_correctly() {
        let engine = FakeEngine::new(data(), 1_000);
        engine.release_all();
        // File occupies torrent bytes [1_500, 5_500): pieces 1..=5.
        let reader = SparseReader::new(engine, 1_500, 4_000, config()).unwrap();
        assert_eq!(reader.stats().local_pieces, 5);
        let mut buf = [0u8; 4_000];
        assert_eq!(reader.read_at(0, &mut buf).unwrap(), 4_000);
        assert_eq!(&buf[..], &data()[1_500..5_500]);
        // Requests reaching the engine use torrent piece indices.
        let reader2_engine = FakeEngine::new(data(), 1_000);
        let reader2 = SparseReader::new(reader2_engine.clone(), 1_500, 4_000, config()).unwrap();
        reader2.drive().unwrap();
        let requested: Vec<u32> = reader2_engine
            .requests()
            .into_iter()
            .flat_map(|(_, rs)| rs.into_iter().map(|r| r.piece))
            .collect();
        assert!(
            requested.contains(&1),
            "head = torrent piece 1: {requested:?}"
        );
        assert!(
            requested.contains(&5),
            "tail = torrent piece 5: {requested:?}"
        );
        assert!(requested.iter().all(|p| (1..=5).contains(p)));
    }

    #[test]
    fn drive_requests_head_tail_then_window_with_deadlines() {
        let engine = FakeEngine::new(data(), 1_000);
        let now = Arc::new(AtomicU64::new(10_000));
        let clock_now = now.clone();
        let reader = SparseReader::with_clock(
            engine.clone(),
            0,
            20_000,
            config(),
            Arc::new(move || clock_now.load(Ordering::SeqCst)),
        )
        .unwrap();
        reader.seek(10_000).unwrap();
        let requests = engine.requests();
        let (generation, picks) = requests.last().unwrap();
        assert_eq!(*generation, 1, "seek bumped generation");
        assert_eq!(engine.cancels(), vec![0]);
        let pieces: Vec<u32> = picks.iter().map(|r| r.piece).collect();
        // head 0, tail 19, critical 10..14 (5s window), then lookahead.
        assert_eq!(&pieces[..7], &[0, 19, 10, 11, 12, 13, 14]);
        let by_piece = |p: u32| picks.iter().find(|r| r.piece == p).unwrap();
        assert_eq!(by_piece(0).zone, Zone::Head);
        assert_eq!(by_piece(19).zone, Zone::Tail);
        assert_eq!(by_piece(10).deadline_ms, 10_000);
        assert_eq!(by_piece(13).deadline_ms, 13_000);
    }

    #[test]
    fn drive_sends_full_desired_set_and_skips_unchanged() {
        let engine = FakeEngine::new(data(), 1_000);
        let reader = SparseReader::new(engine.clone(), 0, 20_000, config()).unwrap();
        let first = reader.drive().unwrap();
        assert!(first > 0);
        // Unchanged window: nothing re-sent.
        assert_eq!(reader.drive().unwrap(), 0);
        assert_eq!(engine.requests().len(), 1);
        // Head arrives; next set still carries every other missing
        // window piece (tail + critical), not just fresh picks.
        engine.release(0);
        reader.drive().unwrap();
        let (_, set) = engine.requests().pop().unwrap();
        let pieces: Vec<u32> = set.iter().map(|r| r.piece).collect();
        assert!(!pieces.contains(&0), "have piece leaves the set");
        assert!(pieces.contains(&19), "tail carried: {pieces:?}");
        assert!(pieces.contains(&1), "critical carried: {pieces:?}");
        assert!(
            set.iter().all(|r| r.zone != Zone::Background),
            "no background while window missing: {set:?}"
        );
    }

    #[test]
    fn seek_cancels_old_generation_and_rerequests() {
        let engine = FakeEngine::new(data(), 1_000);
        let reader = SparseReader::new(engine.clone(), 0, 20_000, config()).unwrap();
        reader.drive().unwrap();
        assert_eq!(reader.generation(), 0);
        reader.seek(15_000).unwrap();
        assert_eq!(reader.generation(), 1);
        assert_eq!(engine.cancels(), vec![0]);
        let last = engine.requests().pop().unwrap();
        assert_eq!(last.0, 1);
        assert!(
            last.1
                .iter()
                .any(|r| r.piece == 15 && r.zone == Zone::Critical)
        );
        // Head/tail still missing -> re-requested under the new generation.
        assert!(last.1.iter().any(|r| r.piece == 0 && r.zone == Zone::Head));
        assert!(last.1.iter().any(|r| r.piece == 19 && r.zone == Zone::Tail));
    }

    #[test]
    fn read_blocked_on_missing_piece_is_cancelled_by_seek() {
        let engine = FakeEngine::new(data(), 1_000);
        let mut cfg = config();
        cfg.read_timeout_ms = 10_000;
        let reader = Arc::new(SparseReader::new(engine.clone(), 0, 20_000, cfg).unwrap());
        let reading = {
            let reader = reader.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 10];
                reader.read_at(0, &mut buf)
            })
        };
        engine.wait_until_waiting();
        reader.seek(10_000).unwrap();
        // Even if the piece now arrives, the old-generation read must fail.
        engine.release(0);
        match reading.join().unwrap() {
            Err(SourceError::Cancelled { generation: 0 }) => {}
            other => panic!("expected Cancelled, got {other:?}"),
        }
    }

    #[test]
    fn read_times_out_when_piece_never_arrives() {
        let engine = FakeEngine::new(data(), 1_000);
        let mut cfg = config();
        cfg.read_timeout_ms = 60;
        let reader = SparseReader::new(engine, 0, 20_000, cfg).unwrap();
        let mut buf = [0u8; 10];
        match reader.read_at(0, &mut buf) {
            Err(SourceError::PieceUnavailable { piece: 0 }) => {}
            other => panic!("expected PieceUnavailable, got {other:?}"),
        }
    }

    #[test]
    fn head_and_tail_stay_pinned_under_cache_pressure() {
        let engine = FakeEngine::new(data(), 1_000);
        engine.release_all();
        let mut cfg = config();
        cfg.cache_cap_bytes = 4_000; // room for 4 pieces
        let reader = SparseReader::new(engine, 0, 20_000, cfg).unwrap();
        let mut buf = [0u8; 1_000];
        // Probe head + tail, then stream through the middle.
        reader.read_at(0, &mut buf).unwrap();
        reader.read_at(19_000, &mut buf).unwrap();
        for piece in 5..15 {
            reader.read_at(piece * 1_000, &mut buf).unwrap();
            let stats = reader.stats();
            assert!(stats.cached_bytes <= 4_000, "cap holds: {stats:?}");
        }
        let bitmap = reader.bitmap();
        assert!(bitmap.get(0), "head pinned");
        assert!(bitmap.get(19), "tail pinned");
        // Evicted middle pieces had their bits cleared.
        assert!(!bitmap.get(5));
        assert!(bitmap.get(14));
    }

    #[test]
    fn duplication_only_critical_after_ageing() {
        let engine = FakeEngine::new(data(), 1_000);
        let now = Arc::new(AtomicU64::new(0));
        let clock_now = now.clone();
        let reader = SparseReader::with_clock(
            engine.clone(),
            0,
            20_000,
            config(),
            Arc::new(move || clock_now.load(Ordering::SeqCst)),
        )
        .unwrap();
        reader.seek(10_000).unwrap();
        engine.requests().clear();
        // Age everything past duplicate_after (3s); buffer is dry.
        now.store(4_000, Ordering::SeqCst);
        reader.drive().unwrap();
        let dups: Vec<PieceRequest> = engine
            .requests()
            .into_iter()
            .flat_map(|(_, rs)| rs)
            .filter(|r| r.duplicate)
            .collect();
        assert!(!dups.is_empty(), "aged critical pieces duplicated");
        assert!(
            dups.iter().all(|r| r.zone == Zone::Critical),
            "duplication is critical-only: {dups:?}"
        );
        assert!(dups.iter().all(|r| (10..15).contains(&r.piece)));
    }

    #[test]
    fn wrong_length_piece_is_rejected_as_corruption() {
        let mut engine = FakeEngine::new(data(), 1_000);
        Arc::get_mut(&mut engine).unwrap().wrong_len_piece = Some(0);
        engine.release_all();
        let reader = SparseReader::new(engine, 0, 20_000, config()).unwrap();
        let mut buf = [0u8; 10];
        match reader.read_at(0, &mut buf) {
            Err(SourceError::PieceLength {
                piece: 0,
                expected: 1_000,
                got: 500,
            }) => {}
            other => panic!("expected PieceLength, got {other:?}"),
        }
        assert!(!reader.bitmap().get(0), "corrupt piece never marked have");
    }

    #[test]
    fn buffered_ahead_counts_contiguous_run_from_playhead() {
        let engine = FakeEngine::new(data(), 1_000);
        for p in [10, 11, 12, 14] {
            engine.release(p);
        }
        let reader = SparseReader::new(engine, 0, 20_000, config()).unwrap();
        reader.seek(10_500).unwrap();
        reader.poll().unwrap();
        // Pieces 10,11,12 contiguous; gap at 13. From 10_500 to 13_000.
        assert_eq!(reader.stats().buffered_ahead, 2_500);
        assert_eq!(
            reader.stats().have_pieces,
            4,
            "10,11,12 and 14 (past the gap)"
        );
    }

    #[test]
    fn engine_request_failure_rolls_back_in_flight() {
        let engine = FakeEngine::new(data(), 1_000);
        let reader = SparseReader::new(engine.clone(), 0, 20_000, config()).unwrap();
        engine.fail_next_request();
        assert!(reader.drive().is_err());
        assert_eq!(reader.stats().in_flight, 0, "nothing believed in flight");
        // Next drive re-issues the same window.
        assert!(reader.drive().unwrap() > 0);
        assert!(reader.stats().in_flight > 0);
    }

    #[test]
    fn sequential_reads_do_not_bump_generation_jumps_do() {
        let engine = FakeEngine::new(data(), 1_000);
        engine.release_all();
        let reader = SparseReader::new(engine.clone(), 0, 20_000, config()).unwrap();
        let mut buf = [0u8; 1_000];
        reader.read_at(0, &mut buf).unwrap();
        reader.read_at(1_000, &mut buf).unwrap();
        reader.read_at(2_000, &mut buf).unwrap();
        assert_eq!(reader.generation(), 0);
        assert!(engine.cancels().is_empty());
        // Jump backwards outside the window: seek semantics.
        reader.read_at(0, &mut buf).unwrap();
        assert_eq!(reader.generation(), 1);
        assert_eq!(engine.cancels(), vec![0]);
    }

    #[test]
    fn cache_cap_floors_at_four_pieces() {
        // A cap below the working set (pinned first/last + current
        // + next) would re-fetch a whole piece per packet read.
        let engine = FakeEngine::new(data(), 1_000);
        let mut cfg = config();
        cfg.cache_cap_bytes = 1_000;
        let reader = SparseReader::new(engine, 0, 20_000, cfg).unwrap();
        assert_eq!(reader.stats().cache_cap_bytes, 4_000);
    }

    #[test]
    fn zero_hole_piece_is_rejected_by_hash_not_delivered() {
        // Regression: a hole in the on-disk cache reads back as a
        // full piece of zeros; the demuxer saw 0x00 at offset 0.
        // With piece hashes present the reader must refuse it as
        // corruption instead of delivering the zeros.
        let mut engine = FakeEngine::new(data(), 1_000);
        {
            let engine = Arc::get_mut(&mut engine).unwrap();
            engine.piece_hashes = (0..20)
                .map(|piece| crate::sha1::sha1(&data()[piece * 1_000..(piece + 1) * 1_000]))
                .collect();
            engine.zero_piece = Some(0);
        }
        engine.release_all();
        let reader = SparseReader::new(engine, 0, 20_000, config()).unwrap();
        let mut buf = [0u8; 10];
        match reader.read_at(0, &mut buf) {
            Err(SourceError::PieceCorrupt { piece: 0 }) => {}
            other => panic!("expected PieceCorrupt, got {other:?}"),
        }
        assert!(!reader.bitmap().get(0), "hole piece never marked have");
        // A genuine piece still verifies and reads.
        assert_eq!(reader.read_at(1_000, &mut buf).unwrap(), 10);
        assert_eq!(&buf[..], &data()[1_000..1_010]);
    }

    #[test]
    fn poll_does_not_hold_state_lock_across_engine_take_and_verify() {
        // Regression: poll held the state lock while taking pieces
        // from the engine and hashing them (tens of ms per 8 MiB
        // piece), stalling playhead/stats/cache-hit reads behind
        // verification. The fake engine probes reader state
        // re-entrantly from inside take_verified_piece; that only
        // completes when the lock is free. Run poll on a thread
        // with a timeout so a regression fails instead of hanging.
        let mut engine = FakeEngine::new(data(), 1_000);
        {
            let engine = Arc::get_mut(&mut engine).unwrap();
            engine.piece_hashes = (0..20)
                .map(|piece| crate::sha1::sha1(&data()[piece * 1_000..(piece + 1) * 1_000]))
                .collect();
        }
        let reader = Arc::new(SparseReader::new(engine.clone(), 0, 20_000, config()).unwrap());
        // Populate in_flight first (nothing released yet), then arm
        // the probe and release everything for the poll under test.
        assert!(reader.drive().unwrap() > 0);
        assert!(reader.stats().in_flight > 0);
        *engine.probe.lock().unwrap() = Some(Arc::downgrade(&reader));
        engine.release_all();
        let (tx, rx) = std::sync::mpsc::channel();
        let poller = {
            let reader = reader.clone();
            std::thread::spawn(move || {
                let _ = tx.send(reader.poll());
            })
        };
        let arrived = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("poll deadlocked: state lock held across engine take/verify")
            .unwrap();
        poller.join().unwrap();
        assert!(arrived > 0);
        assert_eq!(reader.stats().in_flight, 0);
        assert!(reader.stats().have_pieces > 0);
    }

    #[test]
    fn invalid_geometry_rejected() {
        let engine = FakeEngine::new(data(), 1_000);
        assert!(SparseReader::new(engine.clone(), 19_000, 2_000, config()).is_err());
        let mut cfg = config();
        cfg.cache_cap_bytes = 500;
        assert!(SparseReader::new(engine, 0, 20_000, cfg).is_err());
    }
}
