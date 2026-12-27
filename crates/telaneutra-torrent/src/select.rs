//! Which file inside the torrent to stream.
//!
//! Addons usually know the exact `fileIdx`; when they do not, the sane
//! default for a movie/episode pack is the largest video file, skipping
//! samples/trailers that would otherwise win on a single-file torrent's
//! neighbour. Selection is a pure function of the file list so it is
//! testable without metadata from a swarm.

use telaneutra_source::TorrentFile;

use crate::error::{Result, TorrentError};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FileSelection {
    /// Exact index into the metadata file list (addon `fileIdx`).
    /// An index landing on padding (BEP 47 or legacy
    /// `_____padding_file_`) means the addon's numbering does not
    /// count padding the way this list does, so it falls back to
    /// the largest video instead of streaming zeros.
    Index(usize),
    /// Addon hint pair: `fileIdx` plus the expected file name
    /// (`behaviorHints.filename`). The name wins when it matches a
    /// file, because addon index numbering may or may not count
    /// BEP 47 padding files; an index landing on padding (zero
    /// bytes) or a non-video file falls back to the largest video
    /// instead of streaming zeros into the demuxer.
    Preferred {
        index: Option<usize>,
        filename: Option<String>,
    },
    /// Largest file with a video extension, samples/trailers deprioritised.
    #[default]
    LargestVideo,
    /// Largest file regardless of extension.
    Largest,
    /// First file whose path contains this (case-insensitive) substring.
    NameContains(String),
}

const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "wmv", "flv", "mpg", "mpeg",
];

fn is_video(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    // Extension must be the last path component's suffix, not a directory's.
    if ext.contains(['/', '\\']) {
        return false;
    }
    VIDEO_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

fn looks_like_sample(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    name.contains("sample") || name.contains("trailer") || name.starts_with("rarbg")
}

/// Resolves `selection` against `files`. `hint` is the magnet's BEP 53
/// `so=` index: it applies only to the automatic selections
/// ([`FileSelection::LargestVideo`] / [`FileSelection::Largest`]) and only
/// when it points at a real file — an explicit caller choice always wins.
pub fn select_file(
    files: &[TorrentFile],
    selection: &FileSelection,
    hint: Option<usize>,
) -> Result<usize> {
    if files.is_empty() {
        return Err(TorrentError::NoFileSelected(
            "torrent metadata lists no files".into(),
        ));
    }
    match selection {
        FileSelection::Preferred { index, filename } => {
            if let Some(name) = filename.as_deref().map(basename).filter(|n| !n.is_empty())
                && let Some(found) = files
                    .iter()
                    .position(|f| !f.is_padding() && basename(&f.path).eq_ignore_ascii_case(name))
            {
                return Ok(found);
            }
            if let Some(index) = index
                && let Some(file) = files.get(*index)
                && !file.is_padding()
                && is_video(&file.path)
            {
                return Ok(*index);
            }
            largest(files, true)
        }
        FileSelection::Index(index) => match files.get(*index) {
            Some(file) if !file.is_padding() => Ok(*index),
            Some(_) => largest(files, true),
            None => Err(TorrentError::NoFileSelected(format!(
                "file index {index} out of range ({} files)",
                files.len()
            ))),
        },
        FileSelection::NameContains(needle) => {
            let needle = needle.to_ascii_lowercase();
            files
                .iter()
                .position(|f| !f.is_padding() && f.path.to_ascii_lowercase().contains(&needle))
                .ok_or_else(|| {
                    TorrentError::NoFileSelected(format!("no file path contains {needle:?}"))
                })
        }
        FileSelection::LargestVideo | FileSelection::Largest => {
            // A hint landing on padding is numbering drift, same as
            // an explicit index: ignore it, never stream zeros.
            if let Some(index) = hint.filter(|i| files.get(*i).is_some_and(|f| !f.is_padding())) {
                return Ok(index);
            }
            largest(files, matches!(selection, FileSelection::LargestVideo))
        }
    }
}

/// One-line description of a resolved selection for the session
/// log: which file won, and how much padding (legacy included) the
/// numbering had to step over. Pure so the log line is testable
/// without a swarm; the caller adds info-hash and reopen context.
pub(crate) fn selection_summary(files: &[TorrentFile], selected: usize) -> String {
    let padding = files.iter().filter(|f| f.is_padding()).count();
    // Counted by name alone: metadata conversion folds legacy
    // padding into the flag, so gating on `!padding` would report
    // zero on exactly the torrents this line exists to expose.
    let legacy = files
        .iter()
        .filter(|f| telaneutra_source::is_legacy_padding_path(&f.path))
        .count();
    match files.get(selected) {
        Some(file) => format!(
            "file_index={selected} path={:?} len={} files={} padding_files={padding} \
             legacy_padding_files={legacy}",
            file.path,
            file.len,
            files.len()
        ),
        None => format!(
            "file_index={selected} path=<out of range> files={} padding_files={padding} \
             legacy_padding_files={legacy}",
            files.len()
        ),
    }
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn largest(files: &[TorrentFile], video_only: bool) -> Result<usize> {
    // Rank: real content before samples, then size. Ties keep the earlier
    // index so the choice is deterministic for a given file list.
    let mut best: Option<(bool, u64, usize)> = None;
    for (index, file) in files.iter().enumerate() {
        if video_only && !is_video(&file.path) {
            continue;
        }
        if file.is_padding() {
            continue;
        }
        let candidate = (!looks_like_sample(&file.path), file.len, index);
        let better = match best {
            None => true,
            Some((best_real, best_len, _)) => (candidate.0, candidate.1) > (best_real, best_len),
        };
        if better {
            best = Some(candidate);
        }
    }
    match best {
        Some((_, _, index)) => Ok(index),
        None if video_only => Err(TorrentError::NoFileSelected(
            "no video file in torrent (use Largest or an explicit index)".into(),
        )),
        None => Err(TorrentError::NoFileSelected("no files".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(specs: &[(&str, u64)]) -> Vec<TorrentFile> {
        let mut offset = 0;
        specs
            .iter()
            .map(|(path, len)| {
                let file = TorrentFile {
                    path: (*path).to_string(),
                    len: *len,
                    offset,
                    padding: path.starts_with(".pad/") || path.contains("/.pad/"),
                };
                offset += len;
                file
            })
            .collect()
    }

    #[test]
    fn explicit_index_wins_and_is_bounds_checked() {
        let list = files(&[("a.mkv", 10), ("b.mkv", 999)]);
        assert_eq!(
            select_file(&list, &FileSelection::Index(0), Some(1)).unwrap(),
            0
        );
        assert!(matches!(
            select_file(&list, &FileSelection::Index(2), None),
            Err(TorrentError::NoFileSelected(_))
        ));
    }

    #[test]
    fn largest_video_skips_subtitles_and_samples() {
        let list = files(&[
            ("Movie/sample.mkv", 50_000_000),
            ("Movie/movie.srt", 90_000_000),
            ("Movie/movie.mkv", 2_000_000_000),
            ("Movie/poster.jpg", 5_000_000),
            ("Movie/trailer.mp4", 80_000_000),
        ]);
        assert_eq!(
            select_file(&list, &FileSelection::LargestVideo, None).unwrap(),
            2
        );
        // Largest ignores extensions entirely.
        assert_eq!(
            select_file(&list, &FileSelection::Largest, None).unwrap(),
            2
        );
    }

    #[test]
    fn sample_only_torrent_still_selects_the_sample() {
        let list = files(&[("sample.mkv", 10), ("readme.txt", 999)]);
        assert_eq!(
            select_file(&list, &FileSelection::LargestVideo, None).unwrap(),
            0
        );
    }

    #[test]
    fn no_video_is_an_error_not_a_guess() {
        let list = files(&[("album.flac", 10), ("cover.jpg", 5)]);
        assert!(matches!(
            select_file(&list, &FileSelection::LargestVideo, None),
            Err(TorrentError::NoFileSelected(_))
        ));
        assert_eq!(
            select_file(&list, &FileSelection::Largest, None).unwrap(),
            0
        );
    }

    #[test]
    fn hint_applies_to_automatic_selection_only_when_valid() {
        let list = files(&[("ep1.mkv", 100), ("ep2.mkv", 200)]);
        assert_eq!(
            select_file(&list, &FileSelection::LargestVideo, Some(0)).unwrap(),
            0
        );
        // Out-of-range hint is ignored, not an error.
        assert_eq!(
            select_file(&list, &FileSelection::LargestVideo, Some(9)).unwrap(),
            1
        );
    }

    #[test]
    fn name_contains_is_case_insensitive() {
        let list = files(&[("Show/S01E01.mkv", 100), ("Show/S01E02.MKV", 100)]);
        assert_eq!(
            select_file(&list, &FileSelection::NameContains("s01e02".into()), None).unwrap(),
            1
        );
        assert!(select_file(&list, &FileSelection::NameContains("s02".into()), None).is_err());
    }

    #[test]
    fn preferred_filename_wins_over_padding_shifted_index() {
        // Hybrid torrent: padding before the movie. Addon numbering
        // that counts padding puts the movie at 1; numbering that
        // does not puts it at 0, which here is the padding file
        // itself (zero bytes). The filename disambiguates both.
        let list = files(&[
            (".pad/1048576", 1_048_576),
            ("Movie/The Movie 2004.mkv", 25_000_000_000),
            ("Movie/subs.srt", 100_000),
        ]);
        for index in [Some(0), Some(1), None] {
            assert_eq!(
                select_file(
                    &list,
                    &FileSelection::Preferred {
                        index,
                        filename: Some("The Movie 2004.mkv".into()),
                    },
                    None,
                )
                .unwrap(),
                1,
                "index {index:?}"
            );
        }
        // No filename: an index on padding must not stream zeros.
        assert_eq!(
            select_file(
                &list,
                &FileSelection::Preferred {
                    index: Some(0),
                    filename: None,
                },
                None,
            )
            .unwrap(),
            1
        );
        // Index on a subtitle likewise falls back to the movie.
        assert_eq!(
            select_file(
                &list,
                &FileSelection::Preferred {
                    index: Some(2),
                    filename: None,
                },
                None,
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn legacy_padding_without_attr_is_never_selected() {
        // Old BitComet padding: no attr=p, so `padding` is false
        // (the test helper only flags `.pad/`), and the entry is
        // larger than the movie. Every selection path must step
        // over it instead of streaming its zeros.
        let list = files(&[
            (
                "Movie/_____padding_file_0_if you see this file____",
                4_000_000_000,
            ),
            ("Movie/movie.mkv", 2_000_000_000),
            (
                "Movie/_____padding_file_1_if you see this file____",
                1_048_576,
            ),
        ]);
        assert!(!list[0].padding && list[0].is_padding());
        for selection in [
            FileSelection::LargestVideo,
            FileSelection::Largest,
            FileSelection::Index(0),
            FileSelection::Index(2),
            FileSelection::Preferred {
                index: Some(0),
                filename: None,
            },
            FileSelection::NameContains("padding_file".into()),
        ] {
            let picked = select_file(&list, &selection, None);
            if matches!(selection, FileSelection::NameContains(_)) {
                assert!(picked.is_err(), "{selection:?} matched only padding");
            } else {
                assert_eq!(picked.unwrap(), 1, "{selection:?}");
            }
        }
        // A BEP 53 hint landing on legacy padding is ignored too.
        assert_eq!(
            select_file(&list, &FileSelection::LargestVideo, Some(0)).unwrap(),
            1
        );
        let summary = selection_summary(&list, 1);
        assert!(summary.contains("file_index=1"), "{summary}");
        assert!(summary.contains("path=\"Movie/movie.mkv\""), "{summary}");
        assert!(summary.contains("padding_files=2"), "{summary}");
        assert!(summary.contains("legacy_padding_files=2"), "{summary}");
    }

    #[test]
    fn empty_file_list_is_an_error() {
        assert!(select_file(&[], &FileSelection::Largest, None).is_err());
    }
}
