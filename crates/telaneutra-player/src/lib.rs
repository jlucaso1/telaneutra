//! Playback pipeline glue for telaneutra.
//!
//! ```text
//! telaneutra-source RangeReader          (HTTP ranges / torrent pieces)
//!   -> SourceReader adapter        (fault classification, byte count)
//!   -> telaneutra-video MatroskaDemuxer  (blocks as byte ranges, cues)
//!   -> VideoDecoder trait          (telaneutra-decode FFmpeg adapter, fakes)
//!   -> telaneutra-video VsyncScheduler   (hold early, drop late disposable)
//!   -> PresentTicket / Presenter   (feedback closes the loop)
//!        ^ audio-master clock (telaneutra-video AudioMasterClock)
//! ```
//!
//! Design rules, in order:
//!
//! * **Typestate playback.** [`Player`] states are types
//!   (`Idle`/`Buffering`/`Playing`/`Paused`/`Seeking`); transitions
//!   consume the player, so illegal sequences do not compile:
//!
//!   ```compile_fail
//!   # use telaneutra_player::{Idle, Player};
//!   # fn check<F: telaneutra_player::DecoderFactory>(player: Player<Idle, F>) {
//!   player.seek(telaneutra_video::time::Timestamp::ZERO,
//!               telaneutra_video::time::MonotonicInstant::from_nanos(0));
//!   # }
//!   ```
//!
//!   [`AnyPlayer`] is the dynamic facade for UI code, a thin match
//!   over the same core.
//! * **Generations invalidate stale work.** Open, seek, stop, and
//!   hardware-fallback recovery bump the [`Generation`]; present
//!   tickets and encoded packets carry theirs, so late feedback is
//!   recognised as stale and counted, never credited.
//! * **Buffer is seconds, thresholds are separate.** Startup (TTFF),
//!   stall-resume, and seek thresholds differ on purpose
//!   ([`BufferPolicy`]); the pump fills to a target ahead of the
//!   playhead and reports `would_block` when the source starves
//!   instead of erroring — starvation is the stall state machine's
//!   input, not a failure.
//! * **Hardware fallback is explicit.** Preferring a hwaccel that
//!   cannot open, opens in software anyway, or dies mid-stream always
//!   produces a `HwFallback` event and a metric increment; requiring
//!   one fails typed. Mid-stream failure reopens in software and
//!   re-seeks to the playhead under a new generation.
//! * **Host-driven and deterministic.** No threads or hidden timers:
//!   the host passes monotonic instants to `pump`/`on_vsync`/
//!   `complete_present`, so TTFF, seek latency, and stall duration
//!   are exact and fake-testable. Every pump is step-budgeted.
//! * **Subtitles are selected, not assumed.** [`SubtitlePolicy`]
//!   picks by preferred language, then forced, then container
//!   default; runtime selection validates against the container and
//!   clears the old track's cues.
//! * **Audio is selected, demuxed, and handed over.**
//!   [`AudioPolicy`] picks one track (decodable first, then
//!   preferred language, then container default); its packets
//!   queue bounded for the host (`take_audio_packets`), other
//!   audio tracks are skipped unread, and audio failures are
//!   counted/evented without ever stopping video. Decoding and
//!   output belong to the host, which feeds rendered position
//!   back through `observe_audio` so video follows the
//!   audio-master clock.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod audio;
pub mod config;
pub mod decoder;
pub mod error;
pub mod metrics;
pub mod player;
pub mod source;
pub mod subtitle;

pub use audio::{AudioPacket, SelectedAudio, select_audio_track};
pub use config::{AudioPolicy, BufferPolicy, PlayerConfig, SubtitlePolicy};
pub use decoder::{
    DecodeBackend, DecodeFailure, DecodedFrame, DecoderFactory, DecoderRequest, EncodedPacket,
    FfmpegDecoderFactory, FfmpegVideoDecoder, HwPolicy, HwRequest, ReceiveStep, SendStep,
    VideoDecoder,
};
pub use error::PlayerError;
pub use metrics::{BufferReason, Generation, Metrics, PlayerEvent};
pub use player::{
    AnyPlayer, Buffering, BufferingPump, Idle, Paused, PlayTransition, Player, Playing,
    PlayingPump, PresentCompletion, PresentNextOutcome, PresentTicket, Presenter, PumpOutcome,
    Seeking, SeekingPump, StateKind, VsyncOutcome,
};
pub use source::{NoReader, SourceFault, SourceReader};
pub use subtitle::{
    MediaInfo, SubtitleCue, TrackSummary, VideoTrackSummary, select_subtitle_track,
};
/// Audio codec identity, re-exported so hosts need one import
/// for selection results.
pub use telaneutra_audio::AudioCodec;
