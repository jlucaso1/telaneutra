//! Audio track selection and the packets the player hands the host.
//!
//! The player demuxes exactly one audio track — the selected one —
//! and queues its compressed packets for the host audio path
//! (`take_audio_packets`); decoding, output, and the device clock
//! belong to the host, which feeds rendered position back through
//! `observe_audio`. Non-selected audio tracks are skipped without
//! reading payloads, so an unselected track costs nothing.
//!
//! Selection is a pure function of the container's audio tracks and
//! the configured [`AudioPolicy`], like subtitle selection, with
//! one extra input: whether the host decode set
//! ([`telaneutra_audio::AudioCodec`]) can decode the track. An
//! audible track beats a silent one: a preferred-language TrueHD
//! track loses to a decodable default track, because the user
//! asked for sound in their language, not silence in it. The
//! chosen track is still reported with `codec: None` when nothing
//! decodable exists, so the host can say why there is no sound
//! instead of playing mute without a word.

use telaneutra_audio::AudioCodec;
use telaneutra_video::time::{TimeDelta, Timestamp};

use crate::config::AudioPolicy;
use crate::metrics::Generation;
use crate::subtitle::TrackSummary;

/// The audio track the player is demuxing, with everything the
/// host needs to open a decoder for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedAudio {
    /// Track summary (number, CodecID, language, declared
    /// sample rate / channels).
    pub track: TrackSummary,
    /// Decodable codec for the track's CodecID, when the host
    /// decode set covers it. `None` = declared gap (TrueHD,
    /// Vorbis, ...): packets are still demuxed and counted, the
    /// host surfaces the gap instead of decoding.
    pub codec: Option<AudioCodec>,
    /// CodecPrivate payload (AAC AudioSpecificConfig, OpusHead,
    /// FLAC STREAMINFO), read at selection time, when present.
    pub codec_private: Option<Vec<u8>>,
}

/// One compressed packet from the selected audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    /// Track the packet came from.
    pub track: u64,
    /// Presentation timestamp.
    pub pts: Timestamp,
    /// Packet duration, when the container signals it (block
    /// duration or track default).
    pub duration: Option<TimeDelta>,
    /// Generation the packet was demuxed under; a seek/stop bumps
    /// it, so stale packets are recognisable after the fact. The
    /// queue itself is cleared on seek/stop/track switch.
    pub generation: Generation,
    /// Compressed payload, one access unit.
    pub data: Vec<u8>,
}

/// Pick the audio track for `policy`, or `None` for off / no audio
/// tracks. `Track(id)` returns `id` only when it names an audio
/// track here; the player turns a configured-but-missing track
/// into a typed open error.
///
/// `Auto` ranking, best first: decodable by the host decode set,
/// then preferred language (in the order given), then container
/// default, then container order. Decodability first is what
/// makes an audible track beat a silent preferred-language one,
/// while language still decides among decodable tracks.
pub fn select_audio_track(tracks: &[TrackSummary], policy: &AudioPolicy) -> Option<u64> {
    match policy {
        AudioPolicy::Off => None,
        AudioPolicy::Track(number) => tracks
            .iter()
            .find(|t| t.number == *number)
            .map(|t| t.number),
        AudioPolicy::Auto {
            preferred_languages,
        } => tracks
            .iter()
            .enumerate()
            .filter(|(_, track)| track.enabled)
            .min_by_key(|(index, track)| {
                let decodable = AudioCodec::from_matroska_id(&track.codec_id).is_some();
                let language_rank = preferred_languages
                    .iter()
                    .position(|preferred| {
                        track
                            .language
                            .as_deref()
                            .is_some_and(|lang| language_matches(lang, preferred))
                    })
                    .unwrap_or(preferred_languages.len());
                (
                    // Audible beats silent, then language, then
                    // container default, then container order.
                    !decodable,
                    language_rank,
                    !track.default,
                    *index,
                )
            })
            .map(|(_, track)| track.number),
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

    fn track(number: u64, codec_id: &str, language: &str, default: bool) -> TrackSummary {
        TrackSummary {
            number,
            codec_id: codec_id.into(),
            language: Some(language.into()),
            name: None,
            enabled: true,
            default,
            forced: false,
            sample_rate: Some(48_000),
            channels: Some(6),
        }
    }

    #[test]
    fn preference_order_language_then_default() {
        let tracks = vec![
            track(2, "A_EAC3", "eng", true),
            track(3, "A_AC3", "por", false),
            track(4, "A_AAC", "spa", false),
        ];
        let policy = AudioPolicy::Auto {
            preferred_languages: vec!["por".into()],
        };
        assert_eq!(select_audio_track(&tracks, &policy), Some(3));
        // No language match: container default wins.
        let policy = AudioPolicy::Auto {
            preferred_languages: vec!["fra".into()],
        };
        assert_eq!(select_audio_track(&tracks, &policy), Some(2));
        // No preference at all: default wins.
        assert_eq!(
            select_audio_track(&tracks, &AudioPolicy::default()),
            Some(2)
        );
        // Prefix matching in both directions.
        let tracks = vec![track(2, "A_AC3", "pt-BR", false)];
        let policy = AudioPolicy::Auto {
            preferred_languages: vec!["pt".into()],
        };
        assert_eq!(select_audio_track(&tracks, &policy), Some(2));
    }

    #[test]
    fn audible_beats_silent_but_language_beats_default() {
        // Preferred language is TrueHD-only; the default track is
        // decodable. Sound in another language beats silence.
        let tracks = vec![
            track(2, "A_TRUEHD", "por", false),
            track(3, "A_EAC3", "eng", true),
        ];
        let policy = AudioPolicy::Auto {
            preferred_languages: vec!["por".into()],
        };
        assert_eq!(select_audio_track(&tracks, &policy), Some(3));
        // Both decodable: preferred language beats the default.
        let tracks = vec![
            track(2, "A_DTS", "por", false),
            track(3, "A_EAC3", "eng", true),
        ];
        assert_eq!(select_audio_track(&tracks, &policy), Some(2));
        // Nothing decodable: still select (host reports the gap),
        // by language then default.
        let tracks = vec![
            track(2, "A_TRUEHD", "eng", true),
            track(3, "A_TRUEHD", "por", false),
        ];
        assert_eq!(select_audio_track(&tracks, &policy), Some(3));
    }

    #[test]
    fn off_track_and_disabled() {
        let tracks = vec![track(2, "A_AC3", "por", true)];
        assert_eq!(select_audio_track(&tracks, &AudioPolicy::Off), None);
        assert_eq!(select_audio_track(&tracks, &AudioPolicy::Track(2)), Some(2));
        assert_eq!(select_audio_track(&tracks, &AudioPolicy::Track(9)), None);
        assert_eq!(select_audio_track(&[], &AudioPolicy::default()), None);
        let mut disabled = track(2, "A_AC3", "por", true);
        disabled.enabled = false;
        assert_eq!(
            select_audio_track(&[disabled], &AudioPolicy::default()),
            None
        );
    }
}
