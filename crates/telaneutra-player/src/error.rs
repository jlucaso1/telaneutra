//! Typed player failures. Transient source unavailability (a torrent
//! piece that has not arrived yet) is *not* an error here: it surfaces
//! as `would_block` in the pump outcome and drives the stall state
//! machine instead of tearing playback down.

use std::fmt;

use telaneutra_video::frame::FrameError;
use telaneutra_video::matroska::DemuxError;
use telaneutra_video::time::Timestamp;

use crate::decoder::DecodeFailure;

/// Everything that can refuse or fail in the player pipeline.
#[derive(Debug)]
#[non_exhaustive]
pub enum PlayerError {
    /// Configuration that cannot describe a working player (buffer
    /// thresholds out of order, pool smaller than the scheduler queue,
    /// zero pump budget, ...). The message names the violated rule.
    InvalidConfig(String),
    /// The Matroska demuxer refused the byte stream.
    Demux(DemuxError),
    /// The source could not serve bytes needed to *open* the stream
    /// (piece not yet available, read cancelled by a seek). Retry the
    /// open once the source can serve the head of the file. During
    /// playback the same condition is a stall, not this error.
    SourceUnavailable {
        /// Torrent piece index, when the source named one.
        piece: Option<u32>,
    },
    /// A piece needed to open failed hash verification (cache
    /// hole). The caller heals by purging the cached torrent and
    /// retrying the open once.
    SourceCorrupt {
        /// Torrent piece index that failed verification.
        piece: u32,
    },
    /// No enabled video track in the container.
    NoVideoTrack,
    /// A video track exists but its codec is outside the decode set.
    UnsupportedVideoCodec {
        /// Matroska CodecID, e.g. `V_MPEG2`.
        codec_id: String,
    },
    /// The container has tracks but no cluster to start from.
    NoCluster,
    /// Decoder open/decode failure (see [`DecodeFailure`]).
    Decode(DecodeFailure),
    /// Seek target outside the stream.
    SeekOutOfRange {
        /// Requested target.
        target: Timestamp,
        /// Stream duration, when known.
        duration: Option<Timestamp>,
    },
    /// Subtitle selection named a track that is not a subtitle track
    /// in this container.
    UnknownSubtitleTrack(u64),
    /// Audio selection named a track that is not an audio track in
    /// this container.
    UnknownAudioTrack(u64),
    /// Frame pool / lease failure.
    Frame(FrameError),
    /// Present feedback was structurally invalid (presented with no
    /// presentation time). The ticket is handed back with this error.
    InvalidFeedback,
    /// Completion attempted before the presenter signaled the
    /// ticket's fence. The ticket is handed back with this error.
    FenceNotSignaled,
    /// The dynamic [`crate::AnyPlayer`] facade was asked for a
    /// transition its current state does not allow (the typestate API
    /// makes this a compile error instead).
    WrongState {
        /// Operation attempted.
        operation: &'static str,
        /// State the player was in.
        state: &'static str,
    },
}

impl fmt::Display for PlayerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid player config: {msg}"),
            Self::Demux(err) => write!(f, "demux error: {err}"),
            Self::SourceUnavailable { piece } => match piece {
                Some(piece) => write!(f, "source piece {piece} not available yet"),
                None => write!(f, "source not available yet"),
            },
            Self::SourceCorrupt { piece } => {
                write!(
                    f,
                    "source piece {piece} failed hash verification (cache hole)"
                )
            }
            Self::NoVideoTrack => write!(f, "container has no enabled video track"),
            Self::UnsupportedVideoCodec { codec_id } => {
                write!(f, "video codec {codec_id} is not in the decode set")
            }
            Self::NoCluster => write!(f, "container has no cluster"),
            Self::Decode(err) => write!(f, "decode error: {err}"),
            Self::SeekOutOfRange { target, duration } => match duration {
                Some(duration) => {
                    write!(f, "seek target {target} outside stream of {duration}")
                }
                None => write!(f, "seek target {target} outside stream"),
            },
            Self::UnknownSubtitleTrack(track) => {
                write!(f, "track {track} is not a subtitle track")
            }
            Self::UnknownAudioTrack(track) => {
                write!(f, "track {track} is not an audio track")
            }
            Self::Frame(err) => write!(f, "frame error: {err}"),
            Self::InvalidFeedback => write!(f, "invalid present feedback"),
            Self::FenceNotSignaled => write!(f, "present fence not signaled"),
            Self::WrongState { operation, state } => {
                write!(f, "cannot {operation} while player is {state}")
            }
        }
    }
}

impl std::error::Error for PlayerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Demux(err) => Some(err),
            Self::Decode(err) => Some(err),
            Self::Frame(err) => Some(err),
            _ => None,
        }
    }
}

impl From<DemuxError> for PlayerError {
    fn from(err: DemuxError) -> Self {
        Self::Demux(err)
    }
}

impl From<DecodeFailure> for PlayerError {
    fn from(err: DecodeFailure) -> Self {
        Self::Decode(err)
    }
}

impl From<FrameError> for PlayerError {
    fn from(err: FrameError) -> Self {
        Self::Frame(err)
    }
}
