//! Track summaries, subtitle selection, and cues.
//!
//! Selection is a pure function of the container's subtitle tracks
//! and the configured [`SubtitlePolicy`], so the preference order is
//! testable without a player: preferred language first, then forced,
//! then container default, then first enabled.

use telaneutra_video::Codec;
use telaneutra_video::time::Timestamp;

use crate::config::SubtitlePolicy;

/// One audio or subtitle track, as the UI needs it for a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSummary {
    /// Matroska track number.
    pub number: u64,
    /// CodecID string, e.g. `S_TEXT/UTF8`, `A_AAC`.
    pub codec_id: String,
    /// Language tag as stored, e.g. `por`.
    pub language: Option<String>,
    /// Track name, when present.
    pub name: Option<String>,
    /// Enabled flag.
    pub enabled: bool,
    /// Default flag.
    pub default: bool,
    /// Forced flag (forced narrative subtitles).
    pub forced: bool,
    /// Declared sampling frequency in Hz (audio tracks only;
    /// `None` for subtitles and when the container omits it).
    pub sample_rate: Option<u32>,
    /// Declared channel count (audio tracks only).
    pub channels: Option<u32>,
}

/// The selected video track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrackSummary {
    /// Matroska track number.
    pub number: u64,
    /// Decodable codec.
    pub codec: Codec,
    /// CodecID string, e.g. `V_MPEG4/ISO/AVC`.
    pub codec_id: String,
    /// Coded width, when signalled.
    pub width: Option<u32>,
    /// Coded height, when signalled.
    pub height: Option<u32>,
}

/// What the container holds, known once the player opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaInfo {
    /// Stream duration, when signalled.
    pub duration: Option<Timestamp>,
    /// The video track being decoded.
    pub video: VideoTrackSummary,
    /// Audio tracks. The selected one (see
    /// [`crate::Player::selected_audio`]) is demuxed into packets
    /// for the host audio path; the rest are skipped unread.
    pub audio_tracks: Vec<TrackSummary>,
    /// Subtitle tracks available for selection.
    pub subtitle_tracks: Vec<TrackSummary>,
}

/// One subtitle cue from the selected track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCue {
    /// Track the cue came from.
    pub track: u64,
    /// When the cue appears.
    pub pts: Timestamp,
    /// When it disappears, when the container signals a duration.
    /// Without one the cue stays until the next cue.
    pub end: Option<Timestamp>,
    /// Cue text (UTF-8; invalid payloads are dropped and counted).
    pub text: String,
}

impl SubtitleCue {
    /// True when the cue is on screen at `position`, given the next
    /// cue's start as the implicit end when no duration is signalled.
    pub fn is_active_at(&self, position: Timestamp, next_pts: Option<Timestamp>) -> bool {
        if position < self.pts {
            return false;
        }
        match self.end.or(next_pts) {
            Some(end) => position < end,
            None => true,
        }
    }
}

/// Pick the subtitle track for `policy`, or `None` for off / no
/// match. `Track(id)` returns `id` only when it names a subtitle
/// track here; the player turns a configured-but-missing track into
/// a typed open error.
pub fn select_subtitle_track(tracks: &[TrackSummary], policy: &SubtitlePolicy) -> Option<u64> {
    match policy {
        SubtitlePolicy::Off => None,
        SubtitlePolicy::Track(number) => tracks
            .iter()
            .find(|t| t.number == *number)
            .map(|t| t.number),
        SubtitlePolicy::Auto {
            preferred_languages,
        } => {
            let enabled: Vec<&TrackSummary> = tracks.iter().filter(|t| t.enabled).collect();
            for preferred in preferred_languages {
                if let Some(track) = enabled.iter().find(|t| {
                    t.language
                        .as_deref()
                        .is_some_and(|lang| language_matches(lang, preferred))
                }) {
                    return Some(track.number);
                }
            }
            enabled
                .iter()
                .find(|t| t.forced)
                .or_else(|| enabled.iter().find(|t| t.default))
                .or_else(|| enabled.first())
                .map(|t| t.number)
        }
    }
}

fn language_matches(track_language: &str, preferred: &str) -> bool {
    let track = track_language.to_ascii_lowercase();
    let preferred = preferred.to_ascii_lowercase();
    track == preferred
        || track.starts_with(&format!("{preferred}-"))
        || preferred.starts_with(&format!("{track}-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(number: u64, language: &str, default: bool, forced: bool) -> TrackSummary {
        TrackSummary {
            number,
            codec_id: "S_TEXT/UTF8".into(),
            language: Some(language.into()),
            name: None,
            enabled: true,
            default,
            forced,
            sample_rate: None,
            channels: None,
        }
    }

    #[test]
    fn preference_order_language_then_forced_then_default() {
        let tracks = vec![
            track(3, "por", true, false),
            track(4, "eng", false, true),
            track(5, "spa", false, false),
        ];
        // Preferred language beats forced and default.
        let policy = SubtitlePolicy::Auto {
            preferred_languages: vec!["spa".into(), "por".into()],
        };
        assert_eq!(select_subtitle_track(&tracks, &policy), Some(5));
        // No language match: forced beats default.
        let policy = SubtitlePolicy::Auto {
            preferred_languages: vec!["fra".into()],
        };
        assert_eq!(select_subtitle_track(&tracks, &policy), Some(4));
        // Prefix matching in both directions.
        let policy = SubtitlePolicy::Auto {
            preferred_languages: vec!["pt".into()],
        };
        let tracks = vec![track(3, "pt-BR", false, false)];
        assert_eq!(select_subtitle_track(&tracks, &policy), Some(3));
        assert_eq!(select_subtitle_track(&tracks, &SubtitlePolicy::Off), None);
        assert_eq!(
            select_subtitle_track(&tracks, &SubtitlePolicy::Track(99)),
            None
        );
    }
}
