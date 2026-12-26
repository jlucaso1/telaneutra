//! Pure hybrid piece picker: priority zones + per-piece deadlines.
//!
//! The picker is a pure function of its input (including an explicit
//! `now_ms`); it owns no clock, no RNG and no engine handle, so every
//! decision is deterministically testable and replayable from a log.
//!
//! Zones, highest priority first:
//! 1. **Head** — first `head_pieces` pieces (container header / index).
//! 2. **Tail** — last `tail_pieces` pieces (e.g. `moov` at end of file).
//!    Head+tail are a small bounded count, so putting them first cannot
//!    starve playback, and demux cannot start without them.
//! 3. **Critical** — pieces overlapping `[playhead, playhead+critical)`;
//!    a miss here stalls playback. Only critical pieces may be duplicated
//!    (requested from a second peer) when the first request ages out.
//! 4. **Lookahead** — sequential window after the critical zone; fills the
//!    buffer in playback order.
//! 5. **Background** — everything else, rarest-first (availability
//!    ascending, zero-availability last, piece index as tie-break).
//!    Background is picked only once every window piece (head, tail,
//!    critical, lookahead) is already *have*: while any deadline piece
//!    is missing, background bytes are bandwidth stolen from playback
//!    (dilution), so the picker never spends a slot on them. Streaming
//!    therefore does not download the whole file; background fills only
//!    true surplus (fully buffered / paused / near EOF).
//!
//! Deadlines: head/tail are due now; critical/lookahead pieces are due
//! when the playhead reaches them at the current bitrate
//! (`now + (piece_start - playhead) / bitrate`); background pieces carry
//! [`NO_DEADLINE`]. Window sizes derive from bitrate × seconds, falling
//! back to fixed byte windows while the bitrate is unknown (0).

use serde::{Deserialize, Serialize};

use crate::bitmap::PieceBitmap;

/// Deadline value meaning "no deadline" (background zone).
pub const NO_DEADLINE: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Zone {
    Head,
    Tail,
    Critical,
    Lookahead,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickerConfig {
    pub head_pieces: u32,
    pub tail_pieces: u32,
    pub critical_secs: u32,
    pub lookahead_secs: u32,
    /// Critical window used while bitrate is unknown.
    pub fallback_critical_bytes: u64,
    /// Lookahead window used while bitrate is unknown.
    pub fallback_lookahead_bytes: u64,
    /// Max distinct pieces in flight at once (duplicates excluded).
    pub max_inflight: usize,
    /// A critical request older than this may be duplicated...
    pub duplicate_after_ms: u64,
    /// ...when its deadline is at most this far away (or the buffer is
    /// about to run dry).
    pub duplicate_slack_ms: u64,
    /// Max total copies of one piece (1 = never duplicate).
    pub max_copies: u32,
    /// Max duplicate requests issued by a single `pick` call.
    pub max_duplicates_per_pick: usize,
}

impl Default for PickerConfig {
    fn default() -> Self {
        Self {
            head_pieces: 2,
            tail_pieces: 2,
            critical_secs: 10,
            lookahead_secs: 60,
            fallback_critical_bytes: 8 * 1024 * 1024,
            fallback_lookahead_bytes: 32 * 1024 * 1024,
            max_inflight: 32,
            duplicate_after_ms: 3_000,
            duplicate_slack_ms: 5_000,
            max_copies: 2,
            max_duplicates_per_pick: 4,
        }
    }
}

/// A piece already requested from the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlight {
    pub piece: u32,
    /// How many copies have been requested (1 + duplicates issued).
    pub copies: u32,
    /// When the most recent copy was requested.
    pub requested_at_ms: u64,
    pub deadline_ms: u64,
}

/// Everything the picker needs; geometry is in *file* coordinates (the
/// caller maps torrent pieces to the selected file — see `SparseReader`,
/// which shifts by the file's offset inside the torrent).
#[derive(Debug, Clone, Copy)]
pub struct PickerInput<'a> {
    pub piece_count: u32,
    pub piece_len: u32,
    pub file_len: u64,
    pub have: &'a PieceBitmap,
    pub in_flight: &'a [InFlight],
    /// Per-piece peer counts, if the engine knows them.
    pub availability: Option<&'a [u32]>,
    pub playhead: u64,
    /// Contiguous bytes already available starting at the playhead.
    pub buffered_ahead: u64,
    /// Stream bitrate; 0 = unknown (fallback windows apply).
    pub bitrate_bps: u64,
    pub now_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PieceRequest {
    pub piece: u32,
    pub zone: Zone,
    pub deadline_ms: u64,
    /// True when this asks for an extra copy of an in-flight critical piece.
    pub duplicate: bool,
}

fn window_bytes(bitrate_bps: u64, secs: u32, fallback: u64) -> u64 {
    if bitrate_bps == 0 {
        fallback
    } else {
        (bitrate_bps / 8).saturating_mul(secs as u64)
    }
}

impl PickerConfig {
    pub fn critical_bytes(&self, bitrate_bps: u64) -> u64 {
        window_bytes(
            bitrate_bps,
            self.critical_secs,
            self.fallback_critical_bytes,
        )
    }

    pub fn lookahead_bytes(&self, bitrate_bps: u64) -> u64 {
        window_bytes(
            bitrate_bps,
            self.lookahead_secs,
            self.fallback_lookahead_bytes,
        )
        .max(self.critical_bytes(bitrate_bps))
    }
}

fn piece_start(input: &PickerInput<'_>, piece: u32) -> u64 {
    piece as u64 * input.piece_len as u64
}

fn piece_end(input: &PickerInput<'_>, piece: u32) -> u64 {
    piece_start(input, piece)
        .saturating_add(input.piece_len as u64)
        .min(input.file_len)
}

/// Zone of a piece under the current playhead/window. Head wins over tail
/// when a tiny file makes them overlap.
pub fn classify(piece: u32, input: &PickerInput<'_>, config: &PickerConfig) -> Zone {
    if piece < config.head_pieces {
        return Zone::Head;
    }
    if piece >= input.piece_count.saturating_sub(config.tail_pieces) {
        return Zone::Tail;
    }
    let start = piece_start(input, piece);
    let end = piece_end(input, piece);
    if end <= input.playhead {
        return Zone::Background;
    }
    if start
        < input
            .playhead
            .saturating_add(config.critical_bytes(input.bitrate_bps))
    {
        return Zone::Critical;
    }
    if start
        < input
            .playhead
            .saturating_add(config.lookahead_bytes(input.bitrate_bps))
    {
        return Zone::Lookahead;
    }
    Zone::Background
}

/// When the piece must be present to avoid a stall, in the same clock as
/// `input.now_ms`.
pub fn deadline_ms(piece: u32, input: &PickerInput<'_>, config: &PickerConfig) -> u64 {
    match classify(piece, input, config) {
        Zone::Head | Zone::Tail => input.now_ms,
        Zone::Background => NO_DEADLINE,
        Zone::Critical | Zone::Lookahead => {
            let start = piece_start(input, piece);
            if start <= input.playhead || input.bitrate_bps == 0 {
                // Already at/behind the playhead, or no bitrate to project
                // with: due now rather than guessing a relaxed deadline.
                return input.now_ms;
            }
            // ms for the playhead to travel from `playhead` to `start`.
            // Buffered bytes sit between the two, so they are already
            // accounted for: the playhead reaches `start` after consuming
            // them at bitrate speed.
            let travel_ms = ((start - input.playhead) as u128 * 8_000) / input.bitrate_bps as u128;
            input
                .now_ms
                .saturating_add(travel_ms.min(u64::MAX as u128) as u64)
        }
    }
}

fn availability_of(input: &PickerInput<'_>, piece: u32) -> u32 {
    input
        .availability
        .and_then(|a| a.get(piece as usize).copied())
        .unwrap_or(0)
}

/// Picks the next requests to issue, in priority order (zone, then
/// sequential / rarest-first within the zone). Fully deterministic for a
/// given input.
pub fn pick(input: &PickerInput<'_>, config: &PickerConfig) -> Vec<PieceRequest> {
    if input.piece_count == 0 || input.piece_len == 0 {
        return Vec::new();
    }
    let in_flight_pieces: std::collections::HashSet<u32> =
        input.in_flight.iter().map(|f| f.piece).collect();
    let active = input
        .in_flight
        .iter()
        .filter(|f| !input.have.get(f.piece))
        .count();
    let slots = config.max_inflight.saturating_sub(active);

    // --- duplicates: critical zone only, aged, deadline close or buffer dry
    let buffered_ms = if input.bitrate_bps == 0 {
        u64::MAX
    } else {
        ((input.buffered_ahead as u128 * 8_000) / input.bitrate_bps as u128).min(u64::MAX as u128)
            as u64
    };
    let buffer_dry = buffered_ms <= (config.critical_secs as u64 * 1_000) / 2;
    let mut duplicates: Vec<PieceRequest> = input
        .in_flight
        .iter()
        .filter(|f| !input.have.get(f.piece))
        .filter(|f| f.copies < config.max_copies.max(1))
        .filter(|f| classify(f.piece, input, config) == Zone::Critical)
        .filter(|f| input.now_ms.saturating_sub(f.requested_at_ms) >= config.duplicate_after_ms)
        .filter(|f| {
            buffer_dry || f.deadline_ms.saturating_sub(input.now_ms) <= config.duplicate_slack_ms
        })
        .map(|f| PieceRequest {
            piece: f.piece,
            zone: Zone::Critical,
            deadline_ms: f.deadline_ms,
            duplicate: true,
        })
        .collect();
    duplicates.sort_by_key(|r| (r.deadline_ms, r.piece));
    duplicates.truncate(config.max_duplicates_per_pick);

    // --- fresh picks, zone order, rarest-first only in background
    // Anti-dilution gate: background waits until the whole deadline
    // window is have (in-flight does not count; those bytes have not
    // arrived yet and still compete for the same bandwidth).
    let window_missing = input
        .have
        .iter_missing()
        .any(|piece| classify(piece, input, config) != Zone::Background);
    let mut candidates: Vec<(Zone, u64, u32)> = Vec::new(); // (zone, sort key, piece)
    for piece in input.have.iter_missing() {
        if in_flight_pieces.contains(&piece) {
            continue;
        }
        let zone = classify(piece, input, config);
        if window_missing && zone == Zone::Background {
            continue;
        }
        let key = match zone {
            // Sequential within head/tail/critical/lookahead.
            Zone::Head | Zone::Tail | Zone::Critical | Zone::Lookahead => piece as u64,
            // Rarest first; zero availability (nobody has it) goes last so
            // slots are not burned on pieces that cannot arrive yet.
            Zone::Background => {
                let avail = availability_of(input, piece);
                let rank = if avail == 0 { u32::MAX } else { avail };
                ((rank as u64) << 32) | piece as u64
            }
        };
        candidates.push((zone, key, piece));
    }
    candidates.sort();
    let fresh: Vec<PieceRequest> = candidates
        .into_iter()
        .take(slots)
        .map(|(zone, _, piece)| PieceRequest {
            piece,
            zone,
            deadline_ms: deadline_ms(piece, input, config),
            duplicate: false,
        })
        .collect();
    // Priority order: zone first; within a zone the pick order above is
    // the priority (sequential, or rarest-first in background), with
    // duplicates ahead of fresh picks in the critical zone. A stable sort
    // by zone alone preserves exactly that.
    let mut out = duplicates;
    out.extend(fresh);
    out.sort_by_key(|r| r.zone);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Geometry: 100 pieces x 1_000 B = 100_000 B file.
    // Bitrate 8_000 bps = 1_000 B/s, so 1 piece == 1 second of playback.
    fn input<'a>(
        have: &'a PieceBitmap,
        in_flight: &'a [InFlight],
        playhead: u64,
    ) -> PickerInput<'a> {
        PickerInput {
            piece_count: 100,
            piece_len: 1_000,
            file_len: 100_000,
            have,
            in_flight,
            availability: None,
            playhead,
            buffered_ahead: 0,
            bitrate_bps: 8_000,
            now_ms: 10_000,
        }
    }

    fn config() -> PickerConfig {
        PickerConfig {
            head_pieces: 2,
            tail_pieces: 2,
            critical_secs: 5,   // 5_000 B window
            lookahead_secs: 20, // 20_000 B window
            max_inflight: 8,
            ..PickerConfig::default()
        }
    }

    #[test]
    fn zone_classification_boundaries() {
        let have = PieceBitmap::new(100);
        let cfg = config();
        let inp = input(&have, &[], 50_000);
        assert_eq!(classify(0, &inp, &cfg), Zone::Head);
        assert_eq!(classify(1, &inp, &cfg), Zone::Head);
        assert_eq!(classify(98, &inp, &cfg), Zone::Tail);
        assert_eq!(classify(99, &inp, &cfg), Zone::Tail);
        assert_eq!(classify(50, &inp, &cfg), Zone::Critical);
        assert_eq!(classify(54, &inp, &cfg), Zone::Critical);
        // Critical window is [50_000, 55_000): piece 55 starts at its edge.
        assert_eq!(classify(55, &inp, &cfg), Zone::Lookahead);
        assert_eq!(classify(69, &inp, &cfg), Zone::Lookahead);
        assert_eq!(classify(70, &inp, &cfg), Zone::Background);
        // Behind the playhead (and not head): background.
        assert_eq!(classify(49, &inp, &cfg), Zone::Background);
        assert_eq!(classify(2, &inp, &cfg), Zone::Background);
    }

    #[test]
    fn tiny_file_head_wins_over_tail() {
        let have = PieceBitmap::new(3);
        let cfg = config();
        let mut inp = input(&have, &[], 0);
        inp.piece_count = 3;
        inp.file_len = 3_000;
        assert_eq!(classify(0, &inp, &cfg), Zone::Head);
        assert_eq!(classify(1, &inp, &cfg), Zone::Head);
        assert_eq!(classify(2, &inp, &cfg), Zone::Tail);
    }

    #[test]
    fn deadlines_follow_bitrate_and_buffer_position() {
        let have = PieceBitmap::new(100);
        let cfg = config();
        let inp = input(&have, &[], 50_000);
        assert_eq!(deadline_ms(0, &inp, &cfg), 10_000, "head due now");
        assert_eq!(deadline_ms(99, &inp, &cfg), 10_000, "tail due now");
        assert_eq!(deadline_ms(50, &inp, &cfg), 10_000, "at playhead");
        // Piece 53 starts 3_000 B ahead = 3 s at 1_000 B/s.
        assert_eq!(deadline_ms(53, &inp, &cfg), 13_000);
        assert_eq!(deadline_ms(60, &inp, &cfg), 20_000, "lookahead");
        assert_eq!(deadline_ms(80, &inp, &cfg), NO_DEADLINE, "background");
        // Unknown bitrate: no projection, critical due now.
        let mut no_rate = inp;
        no_rate.bitrate_bps = 0;
        assert_eq!(deadline_ms(53, &no_rate, &cfg), 10_000);
    }

    #[test]
    fn pick_orders_head_tail_critical_lookahead() {
        let have = PieceBitmap::new(100);
        let cfg = config();
        let inp = input(&have, &[], 50_000);
        let picks = pick(&inp, &cfg);
        let pieces: Vec<u32> = picks.iter().map(|r| r.piece).collect();
        // 8 slots: head 0,1 tail 98,99 critical 50..54 -> first 4 critical.
        assert_eq!(pieces, vec![0, 1, 98, 99, 50, 51, 52, 53]);
        assert!(picks.iter().all(|r| !r.duplicate));
        assert_eq!(picks[4].zone, Zone::Critical);
        assert_eq!(picks[4].deadline_ms, 10_000);
        assert_eq!(picks[7].deadline_ms, 13_000);
    }

    #[test]
    fn pick_respects_slots_have_and_inflight() {
        let mut have = PieceBitmap::new(100);
        have.set(0);
        have.set(50);
        let cfg = config();
        let flying = [InFlight {
            piece: 51,
            copies: 1,
            requested_at_ms: 10_000,
            deadline_ms: 11_000,
        }];
        let inp = input(&have, &flying, 50_000);
        let picks = pick(&inp, &cfg);
        // 8 slots - 1 in flight = 7 fresh; 0 and 50 have, 51 in flight.
        assert_eq!(picks.len(), 7);
        let pieces: Vec<u32> = picks.iter().map(|r| r.piece).collect();
        assert_eq!(pieces, vec![1, 98, 99, 52, 53, 54, 55]);
        // max_inflight already saturated -> no fresh picks.
        let saturated: Vec<InFlight> = (51..59)
            .map(|piece| InFlight {
                piece,
                copies: 1,
                requested_at_ms: 10_000,
                deadline_ms: 10_000,
            })
            .collect();
        let inp2 = input(&have, &saturated, 50_000);
        assert!(pick(&inp2, &cfg).iter().all(|r| r.duplicate));
    }

    #[test]
    fn background_is_rarest_first_zero_availability_last() {
        let mut have = PieceBitmap::new(100);
        // Everything except background pieces present.
        for p in 0..100 {
            have.set(p);
        }
        for p in [70, 71, 72, 73] {
            have.clear(p);
        }
        let mut avail = vec![9u32; 100];
        avail[70] = 5;
        avail[71] = 1;
        avail[72] = 0;
        avail[73] = 1;
        let cfg = config();
        let mut inp = input(&have, &[], 50_000);
        inp.availability = Some(&avail);
        let pieces: Vec<u32> = pick(&inp, &cfg).iter().map(|r| r.piece).collect();
        // Rarest (1): 71,73 by index; then 5: 70; zero-availability 72 last.
        assert_eq!(pieces, vec![71, 73, 70, 72]);
    }

    #[test]
    fn duplication_only_for_aged_critical_with_close_deadline() {
        let have = PieceBitmap::new(100);
        let cfg = config(); // duplicate_after 3s, slack 5s, max_copies 2
        let flying = [
            // Critical, aged 4s, deadline in 1s -> duplicate.
            InFlight {
                piece: 51,
                copies: 1,
                requested_at_ms: 6_000,
                deadline_ms: 11_000,
            },
            // Critical but fresh -> no.
            InFlight {
                piece: 52,
                copies: 1,
                requested_at_ms: 9_500,
                deadline_ms: 12_000,
            },
            // Lookahead, aged, close deadline -> never duplicated.
            InFlight {
                piece: 60,
                copies: 1,
                requested_at_ms: 0,
                deadline_ms: 10_500,
            },
            // Head, aged -> never duplicated (only critical).
            InFlight {
                piece: 0,
                copies: 1,
                requested_at_ms: 0,
                deadline_ms: 10_000,
            },
            // Critical, aged, but already at max copies -> no.
            InFlight {
                piece: 53,
                copies: 2,
                requested_at_ms: 0,
                deadline_ms: 10_500,
            },
            // Critical, aged, deadline far away and buffer healthy -> no.
            InFlight {
                piece: 54,
                copies: 1,
                requested_at_ms: 0,
                deadline_ms: 60_000,
            },
        ];
        let mut inp = input(&have, &flying, 50_000);
        inp.buffered_ahead = 20_000; // 20 s buffered: not dry
        let picks = pick(&inp, &cfg);
        let dups: Vec<u32> = picks
            .iter()
            .filter(|r| r.duplicate)
            .map(|r| r.piece)
            .collect();
        assert_eq!(dups, vec![51]);

        // Same, but buffer nearly dry -> far-deadline critical also dup'd.
        inp.buffered_ahead = 1_000; // 1 s <= critical_secs/2
        let picks = pick(&inp, &cfg);
        let mut dups: Vec<u32> = picks
            .iter()
            .filter(|r| r.duplicate)
            .map(|r| r.piece)
            .collect();
        dups.sort_unstable();
        assert_eq!(dups, vec![51, 54]);
    }

    #[test]
    fn duplicate_cap_per_pick() {
        let have = PieceBitmap::new(100);
        let mut cfg = config();
        cfg.max_duplicates_per_pick = 2;
        cfg.max_inflight = 0; // isolate duplicates from fresh picks
        let flying: Vec<InFlight> = (50..55)
            .map(|piece| InFlight {
                piece,
                copies: 1,
                requested_at_ms: 0,
                deadline_ms: 10_000 + piece as u64,
            })
            .collect();
        let inp = input(&have, &flying, 50_000);
        let picks = pick(&inp, &cfg);
        assert_eq!(picks.len(), 2);
        // Earliest deadlines first.
        assert_eq!(picks[0].piece, 50);
        assert_eq!(picks[1].piece, 51);
    }

    #[test]
    fn unknown_bitrate_uses_fallback_windows() {
        let have = PieceBitmap::new(100);
        let mut cfg = config();
        cfg.fallback_critical_bytes = 3_000;
        cfg.fallback_lookahead_bytes = 6_000;
        let mut inp = input(&have, &[], 50_000);
        inp.bitrate_bps = 0;
        assert_eq!(classify(52, &inp, &cfg), Zone::Critical);
        assert_eq!(classify(53, &inp, &cfg), Zone::Lookahead);
        assert_eq!(classify(56, &inp, &cfg), Zone::Background);
    }

    #[test]
    fn pick_is_deterministic_and_window_only_when_nothing_have() {
        let have = PieceBitmap::new(100);
        let mut cfg = config();
        cfg.max_inflight = 200;
        let inp = input(&have, &[], 0);
        let a = pick(&inp, &cfg);
        let b = pick(&inp, &cfg);
        assert_eq!(a, b);
        // Head 0,1 + tail 98,99 + critical/lookahead up to piece 19
        // (20 s lookahead at 1 piece/s); background 20..98 is gated
        // until the window is have, so streaming never dilutes
        // bandwidth into the rest of the file.
        assert!(a.iter().all(|r| r.zone != Zone::Background));
        let mut seen: Vec<u32> = a.iter().map(|r| r.piece).collect();
        seen.sort_unstable();
        seen.dedup();
        let mut expected: Vec<u32> = (0..20).collect();
        expected.extend([98, 99]);
        assert_eq!(seen, expected);
    }

    #[test]
    fn background_waits_for_window_have_not_just_inflight() {
        // Window pieces all in flight but not have: still no background.
        let have = PieceBitmap::new(100);
        let cfg = config();
        let flying: Vec<InFlight> = (0..20)
            .chain([98, 99])
            .map(|piece| InFlight {
                piece,
                copies: 1,
                requested_at_ms: 10_000,
                deadline_ms: 10_000,
            })
            .collect();
        let mut wide = cfg;
        wide.max_inflight = 200;
        let inp = input(&have, &flying, 0);
        assert!(
            pick(&inp, &wide)
                .iter()
                .all(|r| r.zone != Zone::Background),
            "in-flight window pieces still compete for bandwidth"
        );
        // Once the window is have, background fills surplus slots.
        let mut have = PieceBitmap::new(100);
        for piece in (0..20).chain([98, 99]) {
            have.set(piece);
        }
        let inp = input(&have, &[], 0);
        let picks = pick(&inp, &wide);
        assert!(!picks.is_empty());
        assert!(picks.iter().all(|r| r.zone == Zone::Background));
    }

    #[test]
    fn empty_geometry_picks_nothing() {
        let have = PieceBitmap::new(0);
        let cfg = config();
        let mut inp = input(&have, &[], 0);
        inp.piece_count = 0;
        assert!(pick(&inp, &cfg).is_empty());
    }
}
