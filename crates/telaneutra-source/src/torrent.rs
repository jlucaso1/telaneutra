//! Torrent engine boundary.
//!
//! This crate deliberately does **not** depend on a torrent engine yet
//! (librqbit is the planned adapter). Everything above the engine —
//! picking, deadlines, sparse reads, caching — is written against this
//! trait, and the adapter's only job is to honour the contract below.
//!
//! Contract for implementors:
//! - Only **hash-verified** pieces are ever exposed via
//!   [`TorrentEngine::take_verified_piece`]. Unverified bytes must not
//!   leak to readers under any circumstance.
//! - Deadlines in [`PieceRequest`] are advisory priorities: earlier
//!   deadline = fetch sooner; [`crate::picker::NO_DEADLINE`] = background.
//! - `duplicate: true` asks for an extra copy of an already-requested
//!   piece (endgame-style duplication, critical zone only — the picker
//!   guarantees this; adapters may still ignore duplicates they cannot
//!   service).
//! - Cancellation is best-effort: after `cancel_generation`, requests from
//!   that generation should be dropped/deprioritised, but a piece that
//!   arrives anyway is harmless (it is verified and may be cached).

use std::sync::Arc;
use std::time::Duration;

use crate::error::Result;
use crate::picker::PieceRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFile {
    pub path: String,
    pub len: u64,
    /// Byte offset of this file inside the torrent's concatenated stream.
    pub offset: u64,
    /// BEP 47 padding file (`attr=p`): synthetic zero bytes aligning
    /// the next file to a piece boundary. Never playable content, and
    /// addon `fileIdx` numbering may or may not count it. Legacy
    /// padding without the attribute is recognised by name instead;
    /// see [`TorrentFile::is_padding`].
    pub padding: bool,
}

/// Legacy (pre-BEP 47) padding file name, as written by old BitComet:
/// `_____padding_file_0_if you see this file, ...____`. These entries
/// carry no `attr=p`, so an engine that only honours the attribute
/// reports them as real files and selection can land on zeros. The
/// match is on the basename prefix only, so a real file merely
/// containing the marker later in its name is not padding.
pub fn is_legacy_padding_path(path: &str) -> bool {
    let basename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    basename
        .get(.."_____padding_file_".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("_____padding_file_"))
}

impl TorrentFile {
    /// Padding by attribute or by legacy name. Every consumer that
    /// must never expose padding as content (selection, piece reads)
    /// goes through here so the two spellings cannot drift apart.
    pub fn is_padding(&self) -> bool {
        self.padding || is_legacy_padding_path(&self.path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMetadata {
    pub piece_len: u32,
    pub total_len: u64,
    pub piece_count: u32,
    pub files: Vec<TorrentFile>,
    /// SHA-1 of every piece, in order. Empty when the engine does
    /// not expose hashes (fakes); when present, `SparseReader`
    /// verifies every piece before exposing it, so a hole in the
    /// on-disk cache can never reach the demuxer as zero bytes.
    pub piece_hashes: Vec<[u8; 20]>,
}

impl TorrentMetadata {
    /// Exact byte length of a piece (the last piece may be short).
    /// `None` for an out-of-range piece.
    pub fn piece_size(&self, piece: u32) -> Option<usize> {
        if piece >= self.piece_count || self.piece_len == 0 {
            return None;
        }
        let start = piece as u64 * self.piece_len as u64;
        let remaining = self.total_len.saturating_sub(start);
        Some(remaining.min(self.piece_len as u64) as usize)
    }
}

pub trait TorrentEngine: Send + Sync {
    fn metadata(&self) -> TorrentMetadata;

    /// Per-piece peer counts for rarest-first background picking, if known.
    fn availability(&self) -> Option<Vec<u32>> {
        None
    }

    /// Replace the desired piece set under `generation` with
    /// `requests`, in priority order (zone, earliest deadline first).
    /// This is the *full* current window, not a delta: a piece absent
    /// from the set is no longer wanted and must be deprioritised, and
    /// an empty set withdraws all priority. A seek bumps the
    /// generation; see `cancel_generation`.
    fn request(&self, requests: &[PieceRequest], generation: u64) -> Result<()>;

    /// Drop/deprioritise everything requested under `generation`.
    fn cancel_generation(&self, generation: u64);

    /// Take a verified piece if present. Must return the full piece
    /// (length per [`TorrentMetadata::piece_size`]); `SparseReader`
    /// re-validates the length and rejects mismatches as corruption.
    fn take_verified_piece(&self, piece: u32) -> Option<Arc<[u8]>>;

    /// Block up to `timeout` waiting for `piece` to become available.
    /// Returns true if it *may* now be takeable (spurious wakeups allowed).
    fn wait_piece(&self, piece: u32, timeout: Duration) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_padding_detected_by_basename_prefix_without_attr() {
        for path in [
            "_____padding_file_0_if you see this file, please update____",
            "Movie/_____padding_file_1____",
            "Movie\\_____PADDING_FILE_2____",
        ] {
            assert!(is_legacy_padding_path(path), "{path}");
            let file = TorrentFile {
                path: path.into(),
                len: 1_048_576,
                offset: 0,
                padding: false, // no attr=p: the legacy case
            };
            assert!(file.is_padding(), "{path}");
        }
        for path in [
            "Movie/movie.mkv",
            "Movie/my_____padding_file_movie.mkv",
            "_____padding_file.mkv",
            ".pad/1048576",
        ] {
            assert!(!is_legacy_padding_path(path), "{path}");
        }
        // The attribute alone still counts, whatever the name.
        let attributed = TorrentFile {
            path: ".pad/1048576".into(),
            len: 1_048_576,
            offset: 0,
            padding: true,
        };
        assert!(attributed.is_padding());
    }

    #[test]
    fn piece_size_last_piece_short() {
        let md = TorrentMetadata {
            piece_len: 1_000,
            total_len: 2_500,
            piece_count: 3,
            files: vec![],
            piece_hashes: vec![],
        };
        assert_eq!(md.piece_size(0), Some(1_000));
        assert_eq!(md.piece_size(2), Some(500));
        assert_eq!(md.piece_size(3), None);
    }
}
