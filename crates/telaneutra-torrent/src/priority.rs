//! Streaming priorities for one selected file.
//!
//! The policy itself lives in telaneutra-source's pure picker (head/tail pinned,
//! critical window at the playhead, sequential lookahead, rarest-first
//! background — see docs/ttff-benchmark.md §2.3/§5). This module is the
//! translation layer: it turns picker output into the ordered
//! [`PieceRequest`] list an engine adapter must honour as closely as its
//! API allows, and exposes the zone ranges for telemetry/UI.
//!
//! Adapter honesty note: librqbit's public API has no per-piece deadline
//! hook (internal stream prioritisation only), so the librqbit adapter
//! maps this list onto at most two anchor streams (earliest critical +
//! tail) with the file selection narrowed to stream-only, so nothing
//! downloads outside those windows. The list is still the contract: a
//! future engine with deadlines (or an upstream hook) consumes it
//! unchanged.

use std::ops::Range;

use telaneutra_source::picker::{self, PickerInput};
use telaneutra_source::{PickerConfig, PieceBitmap, PieceRequest, TorrentMetadata, Zone};

use crate::error::{Result, TorrentError};

/// Piece ranges (file-local indices) per priority zone, plus the ordered
/// requests for the missing pieces in them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorityPlan {
    pub file_index: usize,
    /// Torrent piece index of file-local piece 0.
    pub first_piece: u32,
    pub local_pieces: u32,
    pub head: Range<u32>,
    pub tail: Range<u32>,
    pub critical: Range<u32>,
    pub lookahead: Range<u32>,
    /// Missing pieces to fetch, highest priority first (head, tail,
    /// critical in playback order, sequential lookahead, background).
    /// `piece` here is the *torrent* piece index, ready for the engine.
    pub requests: Vec<PieceRequest>,
}

impl PriorityPlan {
    /// Plan for `metadata.files[file_index]` at `playhead` (file bytes).
    /// `have` is the file-local verified bitmap; pass an empty bitmap of
    /// the right length when nothing is known yet (cold start: head and
    /// tail come first, which is exactly the demux-probe requirement).
    pub fn for_file(
        metadata: &TorrentMetadata,
        file_index: usize,
        playhead: u64,
        bitrate_bps: u64,
        have: &PieceBitmap,
        config: &PickerConfig,
    ) -> Result<Self> {
        let file = metadata.files.get(file_index).ok_or_else(|| {
            TorrentError::NoFileSelected(format!("no file at index {file_index}"))
        })?;
        if metadata.piece_len == 0 {
            return Err(TorrentError::InvalidInput("torrent piece_len is 0".into()));
        }
        let piece_len = metadata.piece_len as u64;
        let first_piece = (file.offset / piece_len) as u32;
        let shift = file.offset % piece_len;
        let local_pieces = if file.len == 0 {
            0
        } else {
            let last = (file.offset + file.len - 1) / piece_len;
            (last - first_piece as u64 + 1) as u32
        };

        let input = PickerInput {
            piece_count: local_pieces,
            piece_len: metadata.piece_len,
            file_len: file.len + shift,
            have,
            in_flight: &[],
            availability: None,
            playhead: playhead.min(file.len) + shift,
            buffered_ahead: 0,
            bitrate_bps,
            now_ms: 0,
        };
        let mut requests: Vec<PieceRequest> = picker::pick(&input, config)
            .into_iter()
            .map(|r| PieceRequest {
                piece: first_piece + r.piece,
                ..r
            })
            .collect();
        // picker::pick already returns priority order; keep it, but make
        // the zone ordering explicit so adapters can rely on it even if
        // the picker's internals change.
        requests.sort_by_key(|r| (zone_rank(r.zone), r.deadline_ms, r.piece));

        Ok(Self {
            file_index,
            first_piece,
            local_pieces,
            head: 0..config.head_pieces.min(local_pieces),
            tail: local_pieces.saturating_sub(config.tail_pieces)..local_pieces,
            critical: zone_range(&requests, Zone::Critical, first_piece),
            lookahead: zone_range(&requests, Zone::Lookahead, first_piece),
            requests,
        })
    }

    /// Requests in one zone, in fetch order.
    pub fn zone_requests(&self, zone: Zone) -> impl Iterator<Item = &PieceRequest> {
        self.requests.iter().filter(move |r| r.zone == zone)
    }
}

fn zone_rank(zone: Zone) -> u8 {
    match zone {
        Zone::Head => 0,
        Zone::Tail => 1,
        Zone::Critical => 2,
        Zone::Lookahead => 3,
        Zone::Background => 4,
    }
}

fn zone_range(requests: &[PieceRequest], zone: Zone, first_piece: u32) -> Range<u32> {
    let mut range: Option<Range<u32>> = None;
    for request in requests.iter().filter(|r| r.zone == zone) {
        let local = request.piece - first_piece;
        range = Some(match range {
            None => local..local + 1,
            Some(r) => r.start.min(local)..r.end.max(local + 1),
        });
    }
    range.unwrap_or(0..0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use telaneutra_source::TorrentFile;

    fn metadata() -> TorrentMetadata {
        // 100 pieces of 1 MiB; file starts mid-piece (offset 512 KiB)
        // like a movie inside a pack, to exercise the shift.
        TorrentMetadata {
            piece_len: 1024 * 1024,
            total_len: 100 * 1024 * 1024,
            piece_count: 100,
            files: vec![
                TorrentFile {
                    path: "readme.txt".into(),
                    len: 512 * 1024,
                    offset: 0,
                    padding: false,
                },
                TorrentFile {
                    path: "movie.mkv".into(),
                    len: 40 * 1024 * 1024,
                    offset: 512 * 1024,
                    padding: false,
                },
            ],
            piece_hashes: vec![],
        }
    }

    #[test]
    fn cold_start_orders_head_tail_then_sequential() {
        let md = metadata();
        let have = PieceBitmap::new(41);
        let plan = PriorityPlan::for_file(&md, 1, 0, 0, &have, &PickerConfig::default()).unwrap();
        assert_eq!(plan.first_piece, 0);
        assert_eq!(plan.local_pieces, 41);
        assert_eq!(plan.head, 0..2);
        assert_eq!(plan.tail, 39..41);

        let zones: Vec<Zone> = plan.requests.iter().map(|r| r.zone).collect();
        // Head first, tail second: demux probe before playback window.
        assert_eq!(
            &zones[..4],
            &[Zone::Head, Zone::Head, Zone::Tail, Zone::Tail]
        );
        // Critical+lookahead are sequential (ascending piece order).
        let sequential: Vec<u32> = plan
            .requests
            .iter()
            .filter(|r| matches!(r.zone, Zone::Critical | Zone::Lookahead))
            .map(|r| r.piece)
            .collect();
        let mut sorted = sequential.clone();
        sorted.sort_unstable();
        assert_eq!(sequential, sorted);
        assert!(!sequential.is_empty());
    }

    #[test]
    fn have_pieces_are_not_requested_again() {
        let md = metadata();
        let mut have = PieceBitmap::new(41);
        have.set(0);
        have.set(1);
        have.set(40);
        let plan = PriorityPlan::for_file(&md, 1, 0, 0, &have, &PickerConfig::default()).unwrap();
        assert!(
            plan.requests
                .iter()
                .all(|r| r.piece != 0 && r.piece != 1 && r.piece != 40)
        );
        // Remaining tail piece is still prioritised right after head zone.
        assert_eq!(plan.requests.first().map(|r| r.zone), Some(Zone::Tail));
    }

    #[test]
    fn seek_moves_critical_window() {
        let md = metadata();
        let have = PieceBitmap::new(41);
        let plan = PriorityPlan::for_file(
            &md,
            1,
            20 * 1024 * 1024,
            8_000_000,
            &have,
            &PickerConfig::default(),
        )
        .unwrap();
        assert!(plan.critical.contains(&20), "critical {:?}", plan.critical);
        assert!(plan.lookahead.start >= plan.critical.end);
    }

    #[test]
    fn bad_file_index_is_an_error() {
        let md = metadata();
        let have = PieceBitmap::new(0);
        assert!(PriorityPlan::for_file(&md, 9, 0, 0, &have, &PickerConfig::default()).is_err());
    }
}
