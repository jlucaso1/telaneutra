//! The player: typestate playback over a synchronous, host-driven
//! pump.
//!
//! ```text
//! Idle --open--> Buffering --pump: buffered >= threshold--> Playing
//!                   ^  ^                                    |  |
//!                   |  +---- stall (source starved) --------+  |
//!                   |                                          v
//! Seeking --pump: first frame--> Buffering(Seek)            Paused
//!    ^                                                         |
//!    +-------------- seek (from Buffering/Playing/Paused) -----+
//! any state --stop / end of stream--> Idle
//! ```
//!
//! States are types: `Player<Idle, ..>` has no `seek`, `Player<Playing,
//! ..>` has no `open`, and every transition consumes the player, so
//! illegal sequences do not compile. [`AnyPlayer`] is the dynamic
//! facade for UI code that holds the player across state changes; it
//! is a thin match over the same typestate core, not a second
//! implementation.
//!
//! The host drives everything with an injected monotonic clock:
//! call `pump(now)` to demux/decode ahead of the playhead (bounded by
//! the buffer target in seconds and a step budget), `on_vsync(now)`
//! per display refresh to get a [`PresentTicket`], present it, and
//! close the loop with `complete_present`. No threads, no hidden
//! timers: TTFF, seek latency, and stall duration are exact functions
//! of the instants the host passes in, which is what makes the fake
//! tests deterministic.
//!
//! Audio is the master clock ([`telaneutra_video::AudioMasterClock`]): the
//! host audio path reports rendered position through
//! `observe_audio`, and video scheduling follows it. The selected
//! audio track (see [`crate::AudioPolicy`]) is demuxed here into a
//! bounded packet queue the host drains with `take_audio_packets`;
//! decoding and output are the host's domain, and an audio failure
//! never stops video — it is counted and evented
//! ([`PlayerEvent::AudioUnavailable`]).

use std::collections::VecDeque;
use std::marker::PhantomData;

use telaneutra_source::RangeReader as SourceRangeReader;
use telaneutra_video::VsyncScheduler;
use telaneutra_video::clock::{AudioMasterClock, SyncAction, SyncReport};
use telaneutra_video::color::ColorDescription;
use telaneutra_video::frame::{
    Acquired, FenceSignal, FrameDescriptor, FrameLease, FramePool, ReferenceKind, ReleaseReceipt,
    Submitted,
};
use telaneutra_video::matroska::{Cluster, MatroskaDemuxer, TrackType};
use telaneutra_video::present::{PresentFeedback, PresentOutcome, PresentRequest};
use telaneutra_video::reader::RangeReader as DemuxRangeReader;
use telaneutra_video::scheduler::VsyncAction;
use telaneutra_video::time::{MonotonicInstant, TimeDelta, Timestamp};

use crate::audio::{AudioPacket, SelectedAudio, select_audio_track};
use crate::config::{AudioPolicy, PlayerConfig, SubtitlePolicy};
use crate::decoder::{
    DecodeBackend, DecodeFailure, DecodedFrame, DecoderFactory, DecoderRequest, EncodedPacket,
    HwPolicy, HwRequest, ReceiveStep, SendStep, VideoDecoder,
};
use crate::error::PlayerError;
use crate::metrics::{BufferReason, Generation, Metrics, PlayerEvent};
use crate::source::{NoReader, SourceFault, SourceReader};
use crate::subtitle::{
    MediaInfo, SubtitleCue, TrackSummary, VideoTrackSummary, select_subtitle_track,
};

/// Typestate: nothing open.
#[derive(Debug)]
pub struct Idle;
/// Typestate: filling the buffer before (re)starting playback.
#[derive(Debug)]
pub struct Buffering;
/// Typestate: presenting frames against the audio-master clock.
#[derive(Debug)]
pub struct Playing;
/// Typestate: playhead frozen, buffer may still fill.
#[derive(Debug)]
pub struct Paused;
/// Typestate: seek issued under a new generation, waiting for the
/// first frame at or after the target.
#[derive(Debug)]
pub struct Seeking;

/// Runtime mirror of the typestate, for UI and metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StateKind {
    /// Nothing open.
    Idle,
    /// Filling the buffer.
    Buffering,
    /// Presenting.
    Playing,
    /// Frozen playhead.
    Paused,
    /// Seeking.
    Seeking,
}

impl StateKind {
    /// Short name for logs and UI.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Buffering => "buffering",
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Seeking => "seeking",
        }
    }
}

/// The presenter seam: hand a submitted frame to the compositor /
/// swapchain and report what actually happened. Closures qualify.
pub trait Presenter {
    /// Present `frame` per `request`; return the feedback closing
    /// the loop.
    fn present(
        &mut self,
        frame: &FrameLease<Submitted>,
        request: PresentRequest,
    ) -> PresentFeedback;
}

impl<F> Presenter for F
where
    F: FnMut(&FrameLease<Submitted>, PresentRequest) -> PresentFeedback,
{
    fn present(
        &mut self,
        frame: &FrameLease<Submitted>,
        request: PresentRequest,
    ) -> PresentFeedback {
        self(frame, request)
    }
}

/// A frame handed to the presenter, tagged with its generation.
/// Complete it with `complete_present`; if a seek/stop/recovery has
/// bumped the generation in between, completion reports stale
/// instead of crediting the new playback.
#[derive(Debug)]
pub struct PresentTicket {
    generation: Generation,
    frame: FrameLease<Submitted>,
    fence: FenceSignal,
    request: PresentRequest,
}

impl PresentTicket {
    /// Generation this frame belongs to.
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Media time of the frame.
    pub fn pts(&self) -> Timestamp {
        self.frame.pts()
    }

    /// The present request attached to the frame.
    pub const fn request(&self) -> PresentRequest {
        self.request
    }

    /// The submitted frame (CPU planes for clear frames, protected
    /// handle otherwise).
    pub fn frame(&self) -> &FrameLease<Submitted> {
        &self.frame
    }

    /// Signal that the presenter is done reading this frame.
    /// `complete_present` refuses to release the lease (or recycle
    /// its buffer) before this is called; an async presenter signals
    /// from its completion callback, a synchronous one right after
    /// copying/uploading the planes.
    pub fn signal_fence(&self) {
        self.fence.signal();
    }

    /// True once the fence was signaled.
    pub fn fence_signaled(&self) -> bool {
        self.fence.is_signaled()
    }
}

/// What one vsync should do.
#[derive(Debug)]
#[non_exhaustive]
pub enum VsyncOutcome {
    /// Present this frame now, then complete the ticket.
    Present(PresentTicket),
    /// Head frame is early; repeat the previous frame until `until`.
    Hold {
        /// Pts of the held frame.
        until: Timestamp,
    },
    /// Nothing queued (buffering, paused, or starved). `buffered`
    /// says how much media is ahead of the playhead.
    Idle {
        /// Buffered media ahead of the playhead.
        buffered: TimeDelta,
    },
}

/// Result of closing the present loop for one ticket.
#[derive(Debug)]
#[non_exhaustive]
pub enum PresentCompletion {
    /// Frame reached the display.
    Presented {
        /// Lease receipt.
        receipt: ReleaseReceipt,
        /// Set when this was the stream's first presented frame.
        ttff: Option<TimeDelta>,
        /// Set when this was a seek's first presented frame.
        seek_latency: Option<TimeDelta>,
    },
    /// Presenter dropped the frame.
    Dropped {
        /// Lease receipt.
        receipt: ReleaseReceipt,
    },
    /// A newer frame replaced it (mailbox).
    Replaced {
        /// Lease receipt.
        receipt: ReleaseReceipt,
    },
    /// Feedback arrived for a generation that a seek/stop/recovery
    /// superseded. Counted, never credited to current playback.
    Stale {
        /// The ticket's stale generation.
        generation: Generation,
    },
}

/// Result of the synchronous `present_next` convenience.
#[derive(Debug)]
#[non_exhaustive]
pub enum PresentNextOutcome {
    /// A frame was presented and the loop closed.
    Completed(PresentCompletion),
    /// Head frame is early; nothing presented.
    Hold {
        /// Pts of the held frame.
        until: Timestamp,
    },
    /// Nothing queued.
    Idle {
        /// Buffered media ahead of the playhead.
        buffered: TimeDelta,
    },
    /// The presenter returned structurally invalid feedback; the
    /// ticket is handed back so the host can complete it correctly.
    InvalidFeedback {
        /// The uncompleted ticket.
        ticket: PresentTicket,
    },
}

/// What one pump call did. `would_block` is the transient-source
/// signal (piece not arrived): not an error, the host pumps again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PumpOutcome {
    /// Media buffered ahead of the playhead after the pump.
    pub buffered: TimeDelta,
    /// Frames waiting in the scheduler queue.
    pub queued_frames: usize,
    /// Frames queued by this pump.
    pub frames_queued: usize,
    /// Source could not serve bytes yet; retry on a later pump.
    pub would_block: bool,
    /// Scheduler queue / frame pool full; present frames to proceed.
    pub backpressure: bool,
    /// Buffer target reached; nothing more to demux for now.
    pub buffer_full: bool,
    /// Step budget exhausted with work remaining; pump again.
    pub budget_exhausted: bool,
    /// Decoder drained at end of stream.
    pub eos: bool,
    /// Hardware decode failed and playback recovered in software
    /// during this pump (see the `HwFallback` event).
    pub recovered_from_hw: bool,
}

/// Result of pumping a buffering player.
#[derive(Debug)]
pub enum BufferingPump<F: DecoderFactory, R: SourceRangeReader> {
    /// Still filling.
    Buffering(Player<Buffering, F, R>, PumpOutcome),
    /// Threshold reached; playback started.
    Playing(Player<Playing, F, R>, PumpOutcome),
    /// Stream ended before playback (re)started.
    Ended(Player<Idle, F, NoReader>, PumpOutcome),
}

/// Result of pumping a playing player.
#[derive(Debug)]
pub enum PlayingPump<F: DecoderFactory, R: SourceRangeReader> {
    /// Still playing.
    Playing(Player<Playing, F, R>, PumpOutcome),
    /// Source starved (or hardware fell back): rebuffering.
    Buffering(Player<Buffering, F, R>, PumpOutcome),
    /// Stream ended; back to idle.
    Ended(Player<Idle, F, NoReader>, PumpOutcome),
}

/// Result of pumping a seeking player.
#[derive(Debug)]
pub enum SeekingPump<F: DecoderFactory, R: SourceRangeReader> {
    /// First target frame not decoded yet.
    Seeking(Player<Seeking, F, R>, PumpOutcome),
    /// First target frame queued; filling to the seek threshold.
    Buffering(Player<Buffering, F, R>, PumpOutcome),
    /// Seek landed past the last frame; stream ended.
    Ended(Player<Idle, F, NoReader>, PumpOutcome),
}

/// Result of asking a paused player to play.
#[derive(Debug)]
pub enum PlayTransition<F: DecoderFactory, R: SourceRangeReader> {
    /// Enough buffered; presenting.
    Playing(Player<Playing, F, R>),
    /// Too little buffered; filling first.
    Buffering(Player<Buffering, F, R>),
}

struct SentMeta {
    pts: Timestamp,
    duration: Option<TimeDelta>,
    keyframe: bool,
}

enum PendingInput {
    Packet(EncodedPacket),
    Drain,
}

enum PendingFrame {
    Decoded(Box<DecodedFrame>),
    Lease(FrameLease<Acquired>),
}

enum NextPacket {
    Packet(EncodedPacket),
    Eos,
    WouldBlock,
    /// One cluster of audio catch-up demuxed (track switch);
    /// no video packet was produced.
    AudioCatchup,
}

enum QueueResult {
    Queued,
    Dropped,
    Backpressure,
}

/// Build the selected-audio record for `summary`, reading its
/// CodecPrivate from the source. Failure is a reason string, not
/// a player error: audio preparation must not stop video.
fn selected_audio_for<R: SourceRangeReader>(
    demuxer: &MatroskaDemuxer<SourceReader<R>>,
    summary: TrackSummary,
) -> Result<SelectedAudio, String> {
    let codec = telaneutra_audio::AudioCodec::from_matroska_id(&summary.codec_id);
    let range = demuxer
        .tracks()
        .iter()
        .find(|track| track.number == summary.number)
        .and_then(|track| track.codec_private);
    // CodecPrivate for audio is a config record (tens of bytes);
    // 64 KiB is generous headroom, not a payload channel.
    let codec_private = match range {
        Some(range) => Some(
            demuxer
                .reader()
                .read_range(range, 64 * 1024)
                .map_err(|err| format!("audio CodecPrivate unreadable: {err}"))?,
        ),
        None => None,
    };
    Ok(SelectedAudio {
        track: summary,
        codec,
        codec_private,
    })
}

/// A track's declared default frame duration, when sane.
fn track_frame_duration<R: SourceRangeReader>(
    demuxer: &MatroskaDemuxer<SourceReader<R>>,
    number: u64,
) -> Option<TimeDelta> {
    demuxer
        .tracks()
        .iter()
        .find(|track| track.number == number)
        .and_then(|track| track.default_duration_ns)
        .filter(|&ns| ns > 0 && ns <= i64::MAX as u64)
        .map(|ns| TimeDelta::from_nanos(ns as i64))
}

/// Bound on compressed audio queued for the host. The pump only
/// demuxes as far ahead as the video buffer target (seconds), so
/// a host draining every tick never approaches this; the cap is
/// what keeps a host that never drains (or a hostile stream)
/// from growing the queue without bound. Overflow drops packets
/// counted, never blocks video.
const MAX_AUDIO_QUEUE_BYTES: usize = 8 * 1024 * 1024;

/// Frames the scheduler byte budget never takes away. The
/// scheduler's own floor is four frames regardless of size, which
/// at 4K P010 (24,883,200 bytes a frame) retains ~94.9 MiB
/// against a 64 MiB budget: the budget never binds. Two frames
/// (one to present, one behind it for decode jitter) is the
/// smallest queue that does not starve the presenter, and at 4K
/// P010 it retains ~47.5 MiB, inside the budget. Below this floor
/// the queue admits regardless of bytes; above it the budget is a
/// ceiling the next frame must fit under, not a threshold crossed
/// by the frame that overshoots it.
const BYTE_BUDGET_FLOOR_FRAMES: usize = 2;

/// Whether one more clear frame of `next_bytes` may join a queue
/// holding `queued` frames / `queued_bytes` under `budget`
/// (zero budget disables the bound; zero `next_bytes` is a
/// protected frame, bounded by the count cap only). The single
/// decision point for the byte-aware floor: the pump's
/// decode-ahead stop, buffering satisfaction, and the push into
/// the scheduler all consult it, so a queue the budget caps at
/// two huge frames still counts as full for startup instead of
/// deadlocking in Buffering below the seconds threshold.
fn queue_admits(queued: usize, queued_bytes: usize, next_bytes: usize, budget: usize) -> bool {
    budget == 0
        || next_bytes == 0
        || queued < BYTE_BUDGET_FLOOR_FRAMES
        || queued_bytes.saturating_add(next_bytes) <= budget
}

/// Audio catch-up after a runtime track switch.
///
/// The demux cursor runs seconds ahead of the playhead (the
/// video buffer target), so a newly selected track's packets
/// would otherwise start that far in the future and render
/// ahead of the video. Instead the cursor rewinds to the
/// cluster containing the playhead and demuxes only the new
/// track's packets, skipping everything else unread, until it
/// reaches the saved demux point — which is then restored
/// exactly (cluster, block/frame indices, cursor), so video
/// and subtitle demux never re-reads or duplicates a block.
struct AudioCatchup {
    /// Playhead at switch time; packets entirely before it are
    /// preroll-dropped.
    from: Timestamp,
    /// Cluster offset of the saved demux point.
    stop_offset: u64,
    /// Block/frame index within that cluster where normal
    /// demux resumes; catch-up stops before re-reading them.
    stop_block: usize,
    stop_frame: usize,
    resume_cursor: Option<u64>,
    resume_cluster: Option<Cluster>,
    resume_eos_demux: bool,
}

struct Session<R: SourceRangeReader, D> {
    demuxer: MatroskaDemuxer<SourceReader<R>>,
    decoder: D,
    backend: DecodeBackend,
    media: MediaInfo,
    video_track: u64,
    codec: telaneutra_video::Codec,
    codec_private: Option<Vec<u8>>,
    color: ColorDescription,
    frame_duration: Option<TimeDelta>,
    selected_subtitle: Option<u64>,
    selected_audio: Option<SelectedAudio>,
    audio_frame_duration: Option<TimeDelta>,
    audio_queue: VecDeque<AudioPacket>,
    audio_queue_bytes: usize,
    /// `AudioUnavailable` already emitted for this selection/seek;
    /// packet read failures after the first are only counted.
    audio_error_reported: bool,
    audio_catchup: Option<AudioCatchup>,
    scheduler: VsyncScheduler,
    pool: FramePool,
    clock: AudioMasterClock,
    frozen_position: Timestamp,
    initial_start_pending: bool,
    buffer_reason: BufferReason,
    stall_started_at: Option<MonotonicInstant>,
    opened_at: MonotonicInstant,
    first_presented: bool,
    seek_started_at: Option<MonotonicInstant>,
    seek_first_frame: bool,
    preroll_until: Option<Timestamp>,
    cursor: Option<u64>,
    current_cluster: Option<Cluster>,
    block_index: usize,
    frame_index: usize,
    clusters_seen: u64,
    eos_demux: bool,
    draining: bool,
    decoder_eos: bool,
    pending_input: Option<PendingInput>,
    pending_frame: Option<PendingFrame>,
    /// CPU bytes of the most recent decoded clear frame (zero
    /// before the first frame, or for protected frames). The pump
    /// sizes the next frame with it, so it can stop before
    /// decoding a frame the byte budget cannot admit instead of
    /// parking that frame as pending against a full queue.
    frame_bytes: usize,
    /// Recycled frame buffer handed to the decoder on receive;
    /// refilled from the pool's free list (released leases).
    spare_frame: Vec<u8>,
    /// Recycled compressed-payload buffer: demux reads into it,
    /// the accepted packet's allocation returns here, so steady
    /// state allocates no payload vec per packet.
    spare_packet: Vec<u8>,
    sent_meta: VecDeque<SentMeta>,
    buffered_until: Option<Timestamp>,
    last_queued_pts: Option<Timestamp>,
    cues: VecDeque<SubtitleCue>,
}

struct Core<F: DecoderFactory, R: SourceRangeReader> {
    config: PlayerConfig,
    factory: F,
    generation: Generation,
    metrics: Metrics,
    events: Vec<PlayerEvent>,
    state: StateKind,
    session: Option<Session<R, F::Decoder>>,
}

impl<F: DecoderFactory, R: SourceRangeReader> Core<F, R> {
    fn new(config: PlayerConfig, factory: F) -> Self {
        Self {
            config,
            factory,
            generation: Generation::ZERO,
            metrics: Metrics::default(),
            events: Vec::new(),
            state: StateKind::Idle,
            session: None,
        }
    }

    /// Re-type the core for a different reader. Only called with no
    /// live session (open from idle, stop/ended to idle); a live
    /// session is dropped, which is exactly stop semantics.
    fn into_core<R2: SourceRangeReader>(self) -> Core<F, R2> {
        Core {
            config: self.config,
            factory: self.factory,
            generation: self.generation,
            metrics: self.metrics,
            events: self.events,
            state: self.state,
            session: None,
        }
    }

    fn position_at(&self, now: MonotonicInstant) -> Timestamp {
        match &self.session {
            None => Timestamp::ZERO,
            Some(session) => match self.state {
                StateKind::Playing => session.clock.media_time_at(now),
                _ => session.frozen_position,
            },
        }
    }

    fn buffered_at(&self, now: MonotonicInstant) -> TimeDelta {
        let Some(session) = &self.session else {
            return TimeDelta::ZERO;
        };
        match session.buffered_until {
            Some(until) => {
                let ahead = until - self.position_at(now);
                if ahead.is_negative() {
                    TimeDelta::ZERO
                } else {
                    ahead
                }
            }
            None => TimeDelta::ZERO,
        }
    }

    fn metrics(&self, now: MonotonicInstant) -> Metrics {
        let mut metrics = self.metrics.clone();
        metrics.generation = self.generation;
        metrics.buffered = self.buffered_at(now);
        metrics.position = self.position_at(now);
        if let Some(session) = &self.session {
            metrics.queued_frames = session.scheduler.queued();
            metrics.bytes_read = session.demuxer.reader().bytes_read();
            // Live backend: a mid-stream hw->software fallback
            // inside the decoder must show in metrics/HUD, not
            // the backend cached at open.
            let live = session.decoder.backend();
            metrics.backend = Some(if session.backend.is_hardware() && !live.is_hardware() {
                live
            } else {
                session.backend
            });
            metrics.hw_device = session.decoder.hw_device_label();
        } else {
            metrics.queued_frames = 0;
            metrics.backend = None;
            metrics.hw_device = None;
        }
        metrics
    }

    fn threshold(&self, reason: BufferReason) -> TimeDelta {
        match reason {
            BufferReason::Initial => self.config.buffer.startup(),
            BufferReason::Stall | BufferReason::Resume => self.config.buffer.resume(),
            BufferReason::Seek => self.config.buffer.seek(),
        }
    }

    fn record_fallback(
        &mut self,
        from: telaneutra_decode::HwAccel,
        reason: String,
        recovery: bool,
    ) {
        self.metrics.hw_fallbacks += 1;
        if recovery {
            self.metrics.hw_recoveries += 1;
        }
        self.events.push(PlayerEvent::HwFallback { from, reason });
    }

    fn open_decoder(
        &mut self,
        codec: telaneutra_video::Codec,
        codec_private: &Option<Vec<u8>>,
    ) -> Result<(F::Decoder, DecodeBackend), PlayerError> {
        let request = |hw: HwRequest| DecoderRequest {
            codec,
            codec_private: codec_private.clone(),
            hw,
        };
        match self.config.hw {
            HwPolicy::Software => {
                let decoder = self.factory.open(&request(HwRequest::Software))?;
                let backend = decoder.backend();
                Ok((decoder, backend))
            }
            HwPolicy::Prefer(accel) => {
                match self.factory.open(&request(HwRequest::Prefer(accel))) {
                    Ok(decoder) => {
                        let backend = if let Some(from) = decoder.backend().fallback_from() {
                            self.record_fallback(from, "decoder opened in software".into(), false);
                            decoder.backend()
                        } else if !decoder.backend().is_hardware() {
                            self.record_fallback(
                                accel,
                                "decoder opened in software without declaring fallback".into(),
                                false,
                            );
                            DecodeBackend::Software {
                                fallback_from: Some(accel),
                            }
                        } else {
                            decoder.backend()
                        };
                        Ok((decoder, backend))
                    }
                    Err(failure) if failure.is_hardware() => {
                        self.record_fallback(accel, failure.to_string(), false);
                        let decoder = self.factory.open(&request(HwRequest::Software))?;
                        Ok((
                            decoder,
                            DecodeBackend::Software {
                                fallback_from: Some(accel),
                            },
                        ))
                    }
                    Err(failure) => Err(failure.into()),
                }
            }
            HwPolicy::Require(accel) => {
                let decoder = self.factory.open(&request(HwRequest::Require(accel)))?;
                if decoder.backend() != DecodeBackend::Hardware(accel) {
                    return Err(DecodeFailure::HardwareUnavailable {
                        accel,
                        message: "factory returned a non-hardware decoder for a \
                                  required hwaccel"
                            .into(),
                    }
                    .into());
                }
                let backend = decoder.backend();
                Ok((decoder, backend))
            }
        }
    }

    fn open(&mut self, reader: R, now: MonotonicInstant) -> Result<(), PlayerError> {
        self.generation.bump();
        let generation = self.generation;
        let source = SourceReader::new(reader);
        // The clone shares fault state, so a transient failure
        // (head piece not arrived) is still classifiable after the
        // demuxer consumed the adapter.
        let fault_probe = source.clone();
        let demuxer = match MatroskaDemuxer::open(source) {
            Ok(demuxer) => demuxer,
            Err(err) => {
                return Err(match fault_probe.take_fault() {
                    Some(SourceFault::PieceUnavailable { piece }) => {
                        PlayerError::SourceUnavailable { piece: Some(piece) }
                    }
                    Some(SourceFault::Cancelled { .. }) => {
                        PlayerError::SourceUnavailable { piece: None }
                    }
                    Some(SourceFault::PieceCorrupt { piece }) => {
                        PlayerError::SourceCorrupt { piece }
                    }
                    _ => PlayerError::Demux(err),
                });
            }
        };

        let tracks = demuxer.tracks();
        let video_track = tracks
            .iter()
            .find(|t| t.track_type == TrackType::Video && t.enabled);
        let Some(video_track) = video_track else {
            return Err(PlayerError::NoVideoTrack);
        };
        let Some(codec) = video_track.codec() else {
            return Err(PlayerError::UnsupportedVideoCodec {
                codec_id: video_track.codec_id.clone(),
            });
        };
        let summarize = |track: &telaneutra_video::matroska::Track| TrackSummary {
            number: track.number,
            codec_id: track.codec_id.clone(),
            language: track.language.clone(),
            name: track.name.clone(),
            enabled: track.enabled,
            default: track.default,
            forced: track.forced,
            sample_rate: track
                .audio
                .and_then(|a| a.sampling_frequency)
                .filter(|rate| *rate > 0.0 && *rate <= u32::MAX as f64)
                .map(|rate| rate.round() as u32),
            channels: track.audio.and_then(|a| a.channels),
        };
        let media = MediaInfo {
            duration: demuxer.duration(),
            video: VideoTrackSummary {
                number: video_track.number,
                codec,
                codec_id: video_track.codec_id.clone(),
                width: video_track.video.and_then(|v| v.pixel_width),
                height: video_track.video.and_then(|v| v.pixel_height),
            },
            audio_tracks: tracks
                .iter()
                .filter(|t| t.track_type == TrackType::Audio)
                .map(summarize)
                .collect(),
            subtitle_tracks: tracks
                .iter()
                .filter(|t| t.track_type == TrackType::Subtitle)
                .map(summarize)
                .collect(),
        };
        if let SubtitlePolicy::Track(number) = self.config.subtitles
            && !media.subtitle_tracks.iter().any(|t| t.number == number)
        {
            return Err(PlayerError::UnknownSubtitleTrack(number));
        }
        let selected_subtitle =
            select_subtitle_track(&media.subtitle_tracks, &self.config.subtitles);
        if let AudioPolicy::Track(number) = self.config.audio
            && !media.audio_tracks.iter().any(|t| t.number == number)
        {
            return Err(PlayerError::UnknownAudioTrack(number));
        }
        // Audio preparation failure (unreadable CodecPrivate) does
        // not fail the open: video plays, the host gets
        // AudioUnavailable and shows a notice.
        let mut audio_unavailable: Option<String> = None;
        let (selected_audio, audio_frame_duration) =
            match select_audio_track(&media.audio_tracks, &self.config.audio) {
                Some(number) => {
                    let summary = media
                        .audio_tracks
                        .iter()
                        .find(|t| t.number == number)
                        .cloned();
                    match summary.map(|summary| selected_audio_for(&demuxer, summary)) {
                        Some(Ok(selected)) => {
                            let duration = track_frame_duration(&demuxer, number);
                            (Some(selected), duration)
                        }
                        Some(Err(reason)) => {
                            audio_unavailable = Some(reason);
                            (None, None)
                        }
                        None => (None, None),
                    }
                }
                None => (None, None),
            };
        let color = video_track
            .video
            .and_then(|v| v.colour)
            .map(|c| c.to_color_description())
            .unwrap_or(ColorDescription::BT709_SDR);
        let frame_duration = video_track
            .default_duration_ns
            .filter(|&ns| ns > 0 && ns <= i64::MAX as u64)
            .map(|ns| TimeDelta::from_nanos(ns as i64));
        let video_track_number = video_track.number;
        let codec_private = match video_track.codec_private {
            Some(range) => match demuxer.reader().read_range(range, 16 * 1024 * 1024) {
                Ok(bytes) => Some(bytes),
                Err(err) => {
                    return Err(match demuxer.reader().take_fault() {
                        Some(SourceFault::PieceUnavailable { piece }) => {
                            PlayerError::SourceUnavailable { piece: Some(piece) }
                        }
                        Some(SourceFault::Cancelled { .. }) => {
                            PlayerError::SourceUnavailable { piece: None }
                        }
                        Some(SourceFault::PieceCorrupt { piece }) => {
                            PlayerError::SourceCorrupt { piece }
                        }
                        _ => PlayerError::Demux(err.into()),
                    });
                }
            },
            None => None,
        };
        let Some(first_cluster) = demuxer.first_cluster_offset() else {
            return Err(PlayerError::NoCluster);
        };
        let (decoder, backend) = self.open_decoder(codec, &codec_private)?;

        self.metrics.ttff = None;
        self.state = StateKind::Buffering;
        self.session = Some(Session {
            demuxer,
            decoder,
            backend,
            media,
            video_track: video_track_number,
            codec,
            codec_private,
            color,
            frame_duration,
            selected_subtitle,
            selected_audio,
            audio_frame_duration,
            audio_queue: VecDeque::new(),
            audio_queue_bytes: 0,
            audio_error_reported: false,
            audio_catchup: None,
            scheduler: VsyncScheduler::new(self.config.scheduler),
            pool: FramePool::new(self.config.frame_pool_capacity),
            clock: AudioMasterClock::new(self.config.sample_rate, Timestamp::ZERO, now),
            frozen_position: Timestamp::ZERO,
            initial_start_pending: true,
            buffer_reason: BufferReason::Initial,
            stall_started_at: None,
            opened_at: now,
            first_presented: false,
            seek_started_at: None,
            seek_first_frame: false,
            preroll_until: None,
            cursor: Some(first_cluster),
            current_cluster: None,
            block_index: 0,
            frame_index: 0,
            clusters_seen: 0,
            eos_demux: false,
            draining: false,
            decoder_eos: false,
            pending_input: None,
            pending_frame: None,
            frame_bytes: 0,
            spare_frame: Vec::new(),
            spare_packet: Vec::new(),
            sent_meta: VecDeque::new(),
            buffered_until: None,
            last_queued_pts: None,
            cues: VecDeque::new(),
        });
        let duration = self.session.as_ref().and_then(|s| s.media.duration);
        self.events.push(PlayerEvent::Opened {
            generation,
            duration,
        });
        self.events.push(PlayerEvent::BackendSelected { backend });
        if selected_subtitle.is_some() {
            self.events.push(PlayerEvent::SubtitleSelected {
                track: selected_subtitle,
            });
        }
        if let Some(session) = &self.session
            && !session.media.audio_tracks.is_empty()
        {
            self.events.push(PlayerEvent::AudioSelected {
                track: session.selected_audio.as_ref().map(|a| a.track.number),
                codec: session.selected_audio.as_ref().and_then(|a| a.codec),
            });
        }
        if let Some(reason) = audio_unavailable {
            self.events.push(PlayerEvent::AudioUnavailable { reason });
            if let Some(session) = &mut self.session {
                session.audio_error_reported = true;
            }
        }
        self.events.push(PlayerEvent::BufferingStarted {
            reason: BufferReason::Initial,
            buffered: TimeDelta::ZERO,
        });
        Ok(())
    }

    fn stop_session(&mut self) {
        if let Some(mut session) = self.session.take() {
            let _ = session.scheduler.flush();
            self.metrics.bytes_read = session.demuxer.reader().bytes_read();
        }
        self.state = StateKind::Idle;
        self.generation.bump();
    }

    fn reset_for_seek(&mut self, target: Timestamp) -> bool {
        let Some(session) = &mut self.session else {
            return false;
        };
        let _ = session.scheduler.flush();
        session.decoder.flush();
        session.pending_input = None;
        session.pending_frame = None;
        session.sent_meta.clear();
        session.cues.clear();
        session.audio_queue.clear();
        session.audio_queue_bytes = 0;
        session.audio_error_reported = false;
        // A seek supersedes any switch catch-up; its saved
        // demux point belongs to the pre-seek position.
        session.audio_catchup = None;
        session.buffered_until = None;
        session.last_queued_pts = None;
        session.current_cluster = None;
        session.block_index = 0;
        session.frame_index = 0;
        session.eos_demux = false;
        session.draining = false;
        session.decoder_eos = false;
        session.preroll_until = Some(target);
        session.seek_first_frame = false;
        session.initial_start_pending = false;
        session.frozen_position = target;
        let via_cues = match session.demuxer.seek(target, Some(session.video_track)) {
            Some(seek_target) => {
                session.cursor = Some(seek_target.cluster_offset);
                true
            }
            None => {
                session.cursor = session.demuxer.first_cluster_offset();
                false
            }
        };
        self.generation.bump();
        via_cues
    }

    fn seek(&mut self, target: Timestamp, now: MonotonicInstant) -> Result<(), PlayerError> {
        let Some(session) = &self.session else {
            return Err(PlayerError::WrongState {
                operation: "seek",
                state: self.state.name(),
            });
        };
        if target < Timestamp::ZERO {
            return Err(PlayerError::SeekOutOfRange {
                target,
                duration: session.media.duration,
            });
        }
        if let Some(duration) = session.media.duration
            && target > duration
        {
            return Err(PlayerError::SeekOutOfRange {
                target,
                duration: Some(duration),
            });
        }
        let via_cues = self.reset_for_seek(target);
        self.metrics.seek_count += 1;
        self.state = StateKind::Seeking;
        if let Some(session) = &mut self.session {
            session.seek_started_at = Some(now);
            session.stall_started_at = None;
        }
        self.events.push(PlayerEvent::SeekStarted {
            generation: self.generation,
            target,
            via_cues,
        });
        Ok(())
    }

    fn enter_playing(&mut self, now: MonotonicInstant) {
        let buffered = self.buffered_at(now);
        let Some(session) = &mut self.session else {
            return;
        };
        session.clock.reanchor(session.frozen_position, now);
        if session.buffer_reason == BufferReason::Stall
            && let Some(started) = session.stall_started_at.take()
        {
            let duration = now - started;
            self.metrics.stall_duration = self.metrics.stall_duration + duration;
            self.events.push(PlayerEvent::StallEnded { duration });
        }
        let position = session.frozen_position;
        self.state = StateKind::Playing;
        self.events
            .push(PlayerEvent::PlayingStarted { position, buffered });
    }

    fn enter_buffering(&mut self, reason: BufferReason, now: MonotonicInstant) {
        // Freeze the playhead where playback actually stopped: never
        // past the last buffered frame on a stall.
        let position = self.position_at(now);
        let buffered = self.buffered_at(now);
        if let Some(session) = &mut self.session {
            session.frozen_position = match (reason, session.buffered_until) {
                (BufferReason::Stall, Some(until)) if until < position => until,
                _ => position,
            };
            session.buffer_reason = reason;
            if reason == BufferReason::Stall {
                session.stall_started_at = Some(now);
                self.metrics.stalls += 1;
            }
        }
        self.state = StateKind::Buffering;
        self.events
            .push(PlayerEvent::BufferingStarted { reason, buffered });
    }

    fn buffer_satisfied(&self, now: MonotonicInstant) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        if session.scheduler.queued() == 0 {
            return false;
        }
        // A full scheduler queue also satisfies buffering: buffered
        // media is the decoded queue's span, so when the queue holds
        // fewer seconds than the threshold (12 frames at 25 fps is
        // 480 ms against a 750 ms startup threshold) waiting cannot
        // add media — only presenting drains the queue and lets the
        // pump demux ahead. Without this, such configs deadlock in
        // Buffering forever.
        self.buffered_at(now) >= self.threshold(session.buffer_reason)
            || session.decoder_eos
            || self.queue_full(session)
    }

    /// True when presenting is the only way to make room: the
    /// scheduler's count cap, or the byte budget refusing the
    /// next frame at the session's frame size.
    fn queue_full(&self, session: &Session<R, F::Decoder>) -> bool {
        session.scheduler.is_full()
            || !queue_admits(
                session.scheduler.queued(),
                session.scheduler.queued_bytes(),
                session.frame_bytes,
                self.config.scheduler.max_queued_bytes,
            )
    }

    fn stream_ended(&self, now: MonotonicInstant) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        session.decoder_eos
            && session.scheduler.queued() == 0
            && session.pending_frame.is_none()
            && self.position_at(now) >= session.buffered_until.unwrap_or(session.frozen_position)
    }

    fn finish_ended(&mut self) {
        self.stop_session();
        self.events.push(PlayerEvent::Ended);
    }

    /// Hardware failure mid-stream: reopen in software and re-seek
    /// to the playhead. Returns true when recovered.
    fn recover_hw(
        &mut self,
        failure: &DecodeFailure,
        now: MonotonicInstant,
    ) -> Result<bool, PlayerError> {
        if !failure.is_hardware() || !self.config.hw.allows_fallback() {
            return Ok(false);
        }
        let Some(session) = &self.session else {
            return Ok(false);
        };
        if !session.decoder.backend().is_hardware() {
            return Ok(false);
        }
        let accel = failure.accel().unwrap_or(telaneutra_decode::HwAccel::Vaapi);
        let position = self.position_at(now);
        let request = DecoderRequest {
            codec: session.codec,
            codec_private: session.codec_private.clone(),
            hw: HwRequest::Software,
        };
        let decoder = self.factory.open(&request)?;
        if let Some(session) = &mut self.session {
            session.decoder = decoder;
            session.backend = DecodeBackend::Software {
                fallback_from: Some(accel),
            };
            session.seek_started_at = None;
        }
        self.record_fallback(accel, failure.to_string(), true);
        self.reset_for_seek(position);
        // Playing degrades to rebuffering; other states keep their
        // typestate (paused stays paused, seeking keeps seeking).
        match self.state {
            StateKind::Playing | StateKind::Buffering => {
                if let Some(session) = &mut self.session {
                    session.buffer_reason = BufferReason::Seek;
                }
                self.state = StateKind::Buffering;
                self.events.push(PlayerEvent::BufferingStarted {
                    reason: BufferReason::Seek,
                    buffered: TimeDelta::ZERO,
                });
            }
            _ => {}
        }
        Ok(true)
    }

    fn pump(&mut self, now: MonotonicInstant) -> Result<PumpOutcome, PlayerError> {
        let mut outcome = PumpOutcome::default();
        if self.session.is_none() {
            return Ok(outcome);
        }
        let mut steps = 0usize;
        loop {
            if steps >= self.config.max_pump_steps {
                outcome.budget_exhausted = true;
                break;
            }
            let (
                has_pending_frame,
                decoder_eos,
                draining,
                has_pending_input,
                queued,
                audio_catchup,
            ) = match &self.session {
                Some(session) => (
                    session.pending_frame.is_some(),
                    session.decoder_eos,
                    session.draining,
                    session.pending_input.is_some(),
                    session.scheduler.queued(),
                    session.audio_catchup.is_some(),
                ),
                None => break,
            };
            if has_pending_frame {
                steps += 1;
                match self.queue_pending_frame()? {
                    QueueResult::Queued => {
                        outcome.frames_queued += 1;
                        continue;
                    }
                    QueueResult::Dropped => continue,
                    QueueResult::Backpressure => {
                        outcome.backpressure = true;
                        break;
                    }
                }
            }
            if audio_catchup {
                // Track-switch catch-up outranks the buffer-full
                // and decoder-EOS exits: the video buffer being
                // full is exactly why the cursor is ahead. One
                // cluster per step keeps the pump budget honest.
                steps += 1;
                match self.demux_next_packet()? {
                    NextPacket::AudioCatchup => continue,
                    NextPacket::WouldBlock => {
                        outcome.would_block = true;
                        break;
                    }
                    // Catch-up demux produces no video packet.
                    NextPacket::Packet(_) | NextPacket::Eos => continue,
                }
            }
            if decoder_eos {
                break;
            }
            if queued > 0 && self.buffered_at(now) >= self.config.buffer.target() {
                outcome.buffer_full = true;
                break;
            }
            // A full queue (count or byte budget) is also settled:
            // demuxing/decoding one more frame only parks it as
            // pending against the queue, retaining a decoded frame
            // the presenter cannot take yet. Presenting drains the
            // queue and the next pump resumes. Draining at EOS is
            // exempt: those frames must still be received.
            if !draining
                && self
                    .session
                    .as_ref()
                    .is_some_and(|session| self.queue_full(session))
            {
                outcome.buffer_full = true;
                break;
            }
            if draining && !has_pending_input {
                steps += 1;
                self.receive_one(&mut outcome, now)?;
                continue;
            }
            if !has_pending_input {
                steps += 1;
                match self.demux_next_packet()? {
                    NextPacket::Packet(packet) => {
                        if let Some(session) = &mut self.session {
                            session.pending_input = Some(PendingInput::Packet(packet));
                        }
                    }
                    NextPacket::Eos => {
                        if let Some(session) = &mut self.session {
                            session.pending_input = Some(PendingInput::Drain);
                        }
                    }
                    NextPacket::WouldBlock => {
                        outcome.would_block = true;
                        break;
                    }
                    NextPacket::AudioCatchup => {}
                }
                continue;
            }
            steps += 1;
            let send_result = match &mut self.session {
                Some(session) => match &session.pending_input {
                    Some(PendingInput::Packet(packet)) => session.decoder.send(Some(packet)),
                    Some(PendingInput::Drain) => session.decoder.send(None),
                    // Checked above; a missing pending input is a
                    // no-op send rather than a panic path.
                    None => Ok(SendStep::NeedReceiveFirst),
                },
                None => break,
            };
            match send_result {
                Ok(SendStep::Accepted) => {
                    if let Some(session) = &mut self.session {
                        match session.pending_input.take() {
                            Some(PendingInput::Packet(packet)) => {
                                self.metrics.packets_decoded += 1;
                                session.sent_meta.push_back(SentMeta {
                                    pts: packet.pts,
                                    duration: packet.duration,
                                    keyframe: packet.keyframe,
                                });
                                // The decoder copied/refcounted the
                                // payload; recycle its allocation.
                                if packet.data.capacity() > session.spare_packet.capacity() {
                                    session.spare_packet = packet.data;
                                }
                            }
                            Some(PendingInput::Drain) => session.draining = true,
                            None => {}
                        }
                    }
                    self.receive_one(&mut outcome, now)?;
                }
                Ok(SendStep::NeedReceiveFirst) => {
                    self.receive_one(&mut outcome, now)?;
                    let progressed = self.session.as_ref().is_some_and(|session| {
                        session.pending_frame.is_some() || session.decoder_eos
                    });
                    if !progressed && !outcome.recovered_from_hw {
                        return Err(DecodeFailure::Failed {
                            message: "decoder asked to receive first but produced \
                                      no frame"
                                .into(),
                        }
                        .into());
                    }
                }
                Err(failure) => {
                    if self.recover_hw(&failure, now)? {
                        outcome.recovered_from_hw = true;
                        continue;
                    }
                    return Err(failure.into());
                }
            }
        }
        self.prune_cues(now);
        outcome.buffered = self.buffered_at(now);
        if let Some(session) = &self.session {
            outcome.queued_frames = session.scheduler.queued();
            outcome.eos = session.decoder_eos && session.pending_frame.is_none();
        }
        Ok(outcome)
    }

    fn receive_one(
        &mut self,
        outcome: &mut PumpOutcome,
        now: MonotonicInstant,
    ) -> Result<(), PlayerError> {
        let result = match &mut self.session {
            Some(session) => {
                if session.spare_frame.capacity() == 0
                    && let Some(buffer) = session.pool.take_buffer()
                {
                    session.spare_frame = buffer;
                }
                let mut spare = std::mem::take(&mut session.spare_frame);
                let result = session.decoder.receive_into(&mut spare);
                session.spare_frame = spare;
                result
            }
            None => return Ok(()),
        };
        match result {
            Ok(ReceiveStep::Frame(frame)) => {
                self.metrics.frames_decoded += 1;
                // Decoder fell back hw->software internally
                // (Prefer): record it once, typed, so metrics,
                // events and HUD stop claiming hardware.
                let fell_back = match &self.session {
                    Some(session)
                        if session.backend.is_hardware()
                            && !session.decoder.backend().is_hardware() =>
                    {
                        match session.backend {
                            DecodeBackend::Hardware(accel) => {
                                Some((accel, session.decoder.backend()))
                            }
                            DecodeBackend::Software { .. } => None,
                        }
                    }
                    _ => None,
                };
                if let Some((accel, live)) = fell_back {
                    if let Some(session) = &mut self.session {
                        session.backend = live;
                    }
                    self.record_fallback(
                        accel,
                        "decoder fell back to software mid-stream".into(),
                        false,
                    );
                }
                if let Some(session) = &mut self.session {
                    session.pending_frame = Some(PendingFrame::Decoded(frame));
                }
                Ok(())
            }
            Ok(ReceiveStep::NeedMoreInput) => Ok(()),
            Ok(ReceiveStep::EndOfStream) => {
                if let Some(session) = &mut self.session {
                    session.decoder_eos = true;
                }
                Ok(())
            }
            Err(failure) => {
                if self.recover_hw(&failure, now)? {
                    outcome.recovered_from_hw = true;
                    Ok(())
                } else {
                    Err(failure.into())
                }
            }
        }
    }

    /// End audio catch-up, restoring the saved demux point
    /// exactly. No-op when no catch-up is active.
    fn finish_audio_catchup(session: &mut Session<R, F::Decoder>) {
        if let Some(catchup) = session.audio_catchup.take() {
            session.cursor = catchup.resume_cursor;
            session.current_cluster = catchup.resume_cluster;
            session.block_index = catchup.stop_block;
            session.frame_index = catchup.stop_frame;
            session.eos_demux = catchup.resume_eos_demux;
        }
    }

    fn demux_next_packet(&mut self) -> Result<NextPacket, PlayerError> {
        loop {
            let Some(session) = &mut self.session else {
                return Ok(NextPacket::Eos);
            };
            if session.current_cluster.is_none() {
                if session.audio_catchup.is_some() {
                    // Catch-up cluster load: reaching the saved
                    // demux point (or the tail) restores it; a
                    // demux failure abandons catch-up typed and
                    // never stops video.
                    let stop = session
                        .audio_catchup
                        .as_ref()
                        .map(|c| (c.stop_offset, c.stop_block, c.stop_frame));
                    match (session.eos_demux, session.cursor, stop) {
                        (true, _, _) | (_, None, _) => {
                            Self::finish_audio_catchup(session);
                            return Ok(NextPacket::AudioCatchup);
                        }
                        (_, Some(cursor), Some((stop_offset, 0, 0))) if cursor >= stop_offset => {
                            Self::finish_audio_catchup(session);
                            return Ok(NextPacket::AudioCatchup);
                        }
                        (_, Some(cursor), _) => match session.demuxer.cluster_at(cursor) {
                            Ok(cluster) => {
                                session.cursor = cluster.next_offset;
                                session.current_cluster = Some(cluster);
                                session.block_index = 0;
                                session.frame_index = 0;
                            }
                            Err(err) => {
                                if let Some(fault) = session.demuxer.reader().take_fault()
                                    && fault.is_transient()
                                {
                                    return Ok(NextPacket::WouldBlock);
                                }
                                Self::finish_audio_catchup(session);
                                if !session.audio_error_reported {
                                    session.audio_error_reported = true;
                                    self.events.push(PlayerEvent::AudioUnavailable {
                                        reason: format!("audio catch-up demux failed: {err}"),
                                    });
                                }
                                return Ok(NextPacket::AudioCatchup);
                            }
                        },
                    }
                    continue;
                }
                if session.eos_demux {
                    return Ok(NextPacket::Eos);
                }
                let Some(cursor) = session.cursor else {
                    session.eos_demux = true;
                    return Ok(NextPacket::Eos);
                };
                match session.demuxer.cluster_at(cursor) {
                    Ok(cluster) => {
                        session.clusters_seen += 1;
                        session.cursor = cluster.next_offset;
                        session.current_cluster = Some(cluster);
                        session.block_index = 0;
                        session.frame_index = 0;
                    }
                    Err(err) => {
                        if let Some(fault) = session.demuxer.reader().take_fault()
                            && fault.is_transient()
                        {
                            return Ok(NextPacket::WouldBlock);
                        }
                        // A non-cluster element after the last cluster
                        // (Cues/Tags tail) is end of stream, not
                        // corruption. Before any cluster it is an error.
                        if session.clusters_seen > 0
                            && matches!(
                                err,
                                telaneutra_video::matroska::DemuxError::InvalidBlock { .. }
                            )
                        {
                            session.eos_demux = true;
                            session.cursor = None;
                            return Ok(NextPacket::Eos);
                        }
                        return Err(err.into());
                    }
                }
                continue;
            }
            let Some(cluster) = session.current_cluster.as_ref() else {
                continue;
            };
            if session.block_index >= cluster.blocks.len() {
                session.current_cluster = None;
                if session.audio_catchup.is_some() {
                    // One cluster per pump step.
                    return Ok(NextPacket::AudioCatchup);
                }
                continue;
            }
            // Copy the block's scalar fields and frame range out:
            // cloning the Block would allocate its frames vec on
            // every packet, audio skips included.
            let block = &cluster.blocks[session.block_index];
            if session.frame_index >= block.frames.len() {
                session.block_index += 1;
                session.frame_index = 0;
                continue;
            }
            let frame_index = session.frame_index;
            let (block_track, block_keyframe, block_frames, frame_range, cluster_offset) = (
                block.track,
                block.keyframe,
                block.frames.len(),
                block.frames[frame_index],
                cluster.range.offset,
            );
            let frame_duration = block
                .duration
                .map(|d| TimeDelta::from_nanos(d.as_nanos() / block_frames.max(1) as i64))
                .or_else(|| {
                    // Laced-frame pts offsets use the block track's
                    // own default duration, never the video track's.
                    if block_track == session.video_track {
                        session.frame_duration
                    } else if session
                        .selected_audio
                        .as_ref()
                        .is_some_and(|a| a.track.number == block_track)
                    {
                        session.audio_frame_duration
                    } else {
                        None
                    }
                });
            let pts = block.pts
                + TimeDelta::from_nanos(
                    frame_duration.map(|d| d.as_nanos()).unwrap_or(0) * frame_index as i64,
                );

            if let Some(catchup) = &session.audio_catchup {
                // Catch-up demuxes only the newly selected
                // track; reaching the saved demux point restores
                // it before anything is re-read.
                let at_stop = cluster_offset > catchup.stop_offset
                    || (cluster_offset == catchup.stop_offset
                        && (session.block_index > catchup.stop_block
                            || (session.block_index == catchup.stop_block
                                && frame_index >= catchup.stop_frame)));
                if at_stop {
                    Self::finish_audio_catchup(session);
                    return Ok(NextPacket::AudioCatchup);
                }
                let selected = session
                    .selected_audio
                    .as_ref()
                    .map(|audio| audio.track.number);
                if selected != Some(block_track) {
                    session.block_index += 1;
                    session.frame_index = 0;
                    continue;
                }
            }

            if block_track != session.video_track {
                // Non-video: the selected audio track is demuxed
                // into the host queue; other audio is counted and
                // skipped without reading payloads; the selected
                // subtitle track is read into cues; everything
                // else is skipped.
                let is_selected_audio = session
                    .selected_audio
                    .as_ref()
                    .is_some_and(|a| a.track.number == block_track);
                if is_selected_audio {
                    // Preroll: packets entirely before the seek
                    // target are dropped unread (audio frames need
                    // no prediction warm-up, unlike video).
                    let before_target = [
                        session.preroll_until,
                        session.audio_catchup.as_ref().map(|c| c.from),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|target| match frame_duration {
                        Some(duration) => pts + duration <= target,
                        // Unknown duration: a packet starting at
                        // the target is the first audible one.
                        None => pts < target,
                    });
                    let queue_full = session.audio_queue_bytes
                        + usize::try_from(frame_range.len).unwrap_or(usize::MAX)
                        > MAX_AUDIO_QUEUE_BYTES;
                    if before_target || queue_full {
                        self.metrics.audio_packets_dropped += 1;
                        session.frame_index += 1;
                        continue;
                    }
                    match session.demuxer.read_frame_range(frame_range) {
                        Ok(data) => {
                            session.frame_index += 1;
                            self.metrics.audio_packets_demuxed += 1;
                            session.audio_queue_bytes += data.len();
                            session.audio_queue.push_back(AudioPacket {
                                track: block_track,
                                pts,
                                duration: frame_duration,
                                generation: self.generation,
                                data,
                            });
                            continue;
                        }
                        Err(err) => {
                            if let Some(fault) = session.demuxer.reader().take_fault()
                                && fault.is_transient()
                            {
                                return Ok(NextPacket::WouldBlock);
                            }
                            // An unreadable audio packet drops
                            // counted and evented once; video
                            // playback continues.
                            session.frame_index += 1;
                            self.metrics.audio_packets_dropped += 1;
                            if !session.audio_error_reported {
                                session.audio_error_reported = true;
                                self.events.push(PlayerEvent::AudioUnavailable {
                                    reason: format!("audio packet unreadable: {err}"),
                                });
                            }
                            continue;
                        }
                    }
                }
                let is_audio = session
                    .media
                    .audio_tracks
                    .iter()
                    .any(|t| t.number == block_track);
                let is_selected_subtitle = session.selected_subtitle == Some(block_track);
                if is_audio {
                    if frame_index == 0 {
                        self.metrics.audio_packets_skipped += 1;
                    }
                    session.frame_index += 1;
                    continue;
                }
                if !is_selected_subtitle {
                    session.frame_index += 1;
                    continue;
                }
                match session.demuxer.read_frame_range(frame_range) {
                    Ok(payload) => {
                        session.frame_index += 1;
                        match String::from_utf8(payload) {
                            Ok(text) => {
                                self.metrics.subtitle_cues_received += 1;
                                session.cues.push_back(SubtitleCue {
                                    track: block_track,
                                    pts,
                                    end: frame_duration.map(|d| pts + d),
                                    text,
                                });
                            }
                            Err(_) => {
                                self.metrics.subtitle_cues_dropped += 1;
                            }
                        }
                        continue;
                    }
                    Err(err) => {
                        if let Some(fault) = session.demuxer.reader().take_fault()
                            && fault.is_transient()
                        {
                            return Ok(NextPacket::WouldBlock);
                        }
                        return Err(err.into());
                    }
                }
            }

            let mut data = std::mem::take(&mut session.spare_packet);
            match session
                .demuxer
                .read_frame_range_into(frame_range, &mut data)
            {
                Ok(()) => {
                    session.frame_index += 1;
                    if session.frame_index >= block_frames {
                        session.block_index += 1;
                        session.frame_index = 0;
                    }
                    self.metrics.packets_demuxed += 1;
                    return Ok(NextPacket::Packet(EncodedPacket {
                        pts,
                        duration: frame_duration,
                        keyframe: block_keyframe,
                        generation: self.generation,
                        data,
                    }));
                }
                Err(err) => {
                    session.spare_packet = data;
                    if let Some(fault) = session.demuxer.reader().take_fault()
                        && fault.is_transient()
                    {
                        return Ok(NextPacket::WouldBlock);
                    }
                    return Err(err.into());
                }
            }
        }
    }

    fn queue_pending_frame(&mut self) -> Result<QueueResult, PlayerError> {
        let Some(session) = &mut self.session else {
            return Ok(QueueResult::Dropped);
        };
        let Some(pending) = session.pending_frame.take() else {
            return Ok(QueueResult::Dropped);
        };
        let lease = match pending {
            PendingFrame::Lease(lease) => lease,
            PendingFrame::Decoded(frame) => {
                let meta = match frame.pts {
                    Some(pts) => session
                        .sent_meta
                        .iter()
                        .position(|m| m.pts == pts)
                        .and_then(|index| session.sent_meta.remove(index)),
                    None => session.sent_meta.pop_front(),
                };
                let pts = frame
                    .pts
                    .or_else(|| meta.as_ref().map(|m| m.pts))
                    .unwrap_or(session.frozen_position);
                let duration = frame
                    .duration
                    .or_else(|| meta.as_ref().and_then(|m| m.duration))
                    .or(session.frame_duration);
                let reference = if meta.as_ref().is_some_and(|m| m.keyframe) {
                    ReferenceKind::Reference
                } else {
                    frame.reference
                };
                let end = pts + duration.unwrap_or(TimeDelta::ZERO);
                // Preroll: frames entirely before the seek target
                // were decoded only to warm the prediction chain.
                if let Some(target) = session.preroll_until
                    && end <= target
                {
                    self.metrics.frames_dropped_preroll += 1;
                    return Ok(QueueResult::Dropped);
                }
                if let Some(last) = session.last_queued_pts
                    && pts < last
                {
                    self.metrics.frames_dropped_preroll += 1;
                    return Ok(QueueResult::Dropped);
                }
                if frame.data.len() < frame.layout.total_len() {
                    return Err(DecodeFailure::Failed {
                        message: format!(
                            "decoded frame has {} bytes for a {}-byte layout",
                            frame.data.len(),
                            frame.layout.total_len()
                        ),
                    }
                    .into());
                }
                let mut descriptor = FrameDescriptor::clear(frame.layout, pts, session.color);
                descriptor.duration = duration;
                descriptor.reference = reference;
                // Zero-copy: move the decoder's buffer into the lease
                // instead of allocating a pool buffer and copying the
                // planes into it. `frame_bytes_copied` stays 0.
                let mut frame = frame;
                frame.data.truncate(frame.layout.total_len());
                let data = std::mem::take(&mut frame.data);
                match session.pool.adopt(descriptor, data) {
                    Ok(lease) => lease,
                    Err((data, telaneutra_video::frame::FrameError::PoolExhausted { .. })) => {
                        frame.data = data;
                        session.pending_frame = Some(PendingFrame::Decoded(frame));
                        return Ok(QueueResult::Backpressure);
                    }
                    Err((_, err)) => return Err(err.into()),
                }
            }
        };
        let pts = lease.pts();
        let end = lease.end_pts().unwrap_or(pts);
        session.frame_bytes = lease.cpu_bytes();
        if !queue_admits(
            session.scheduler.queued(),
            session.scheduler.queued_bytes(),
            lease.cpu_bytes(),
            self.config.scheduler.max_queued_bytes,
        ) {
            session.pending_frame = Some(PendingFrame::Lease(lease));
            return Ok(QueueResult::Backpressure);
        }
        match session.scheduler.push(lease) {
            Ok(()) => {
                session.buffered_until = Some(match session.buffered_until {
                    Some(until) if until > end => until,
                    _ => end,
                });
                session.last_queued_pts = Some(pts);
                if session.preroll_until.is_some() {
                    session.preroll_until = None;
                    session.seek_first_frame = true;
                }
                if session.initial_start_pending {
                    session.initial_start_pending = false;
                    session.frozen_position = pts;
                }
                Ok(QueueResult::Queued)
            }
            Err(err) => match err.kind {
                telaneutra_video::scheduler::PushErrorKind::Backpressure => {
                    session.pending_frame = Some(PendingFrame::Lease(err.lease));
                    Ok(QueueResult::Backpressure)
                }
                telaneutra_video::scheduler::PushErrorKind::OutOfOrder => {
                    let _ = err.lease.discard().into_receipt();
                    self.metrics.frames_dropped_preroll += 1;
                    Ok(QueueResult::Dropped)
                }
                _ => {
                    let _ = err.lease.discard().into_receipt();
                    self.metrics.frames_dropped_preroll += 1;
                    Ok(QueueResult::Dropped)
                }
            },
        }
    }

    fn on_vsync(&mut self, now: MonotonicInstant) -> VsyncOutcome {
        let position = self.position_at(now);
        let buffered = self.buffered_at(now);
        let Some(session) = &mut self.session else {
            return VsyncOutcome::Idle { buffered };
        };
        let decision = session.scheduler.on_vsync(position);
        for receipt in &decision.dropped {
            self.metrics.frames_dropped_late += 1;
            self.events
                .push(PlayerEvent::FrameDropped { pts: receipt.pts });
        }
        match decision.action {
            VsyncAction::Present(lease) => {
                let request = PresentRequest::new(lease.pts(), self.config.output);
                let (frame, fence) = lease.submit(request);
                VsyncOutcome::Present(PresentTicket {
                    generation: self.generation,
                    frame,
                    fence,
                    request,
                })
            }
            VsyncAction::Hold { until } => VsyncOutcome::Hold { until },
            VsyncAction::Idle => VsyncOutcome::Idle { buffered },
            _ => VsyncOutcome::Idle { buffered },
        }
    }

    fn complete_present(
        &mut self,
        ticket: PresentTicket,
        feedback: PresentFeedback,
        now: MonotonicInstant,
    ) -> Result<PresentCompletion, (PresentTicket, PlayerError)> {
        if ticket.generation != self.generation {
            self.metrics.stale_feedback += 1;
            let generation = ticket.generation;
            let _ = ticket.frame.complete(feedback);
            return Ok(PresentCompletion::Stale { generation });
        }
        if !feedback.is_valid() {
            return Err((ticket, PlayerError::InvalidFeedback));
        }
        let outcome = feedback.outcome;
        let receipt = match ticket.frame.complete(feedback) {
            Ok(released) => released.into_receipt(),
            Err((frame, err)) => {
                let error = match err {
                    telaneutra_video::frame::FrameError::FenceNotSignaled { .. } => {
                        PlayerError::FenceNotSignaled
                    }
                    _ => PlayerError::InvalidFeedback,
                };
                return Err((
                    PresentTicket {
                        generation: ticket.generation,
                        frame,
                        fence: ticket.fence,
                        request: ticket.request,
                    },
                    error,
                ));
            }
        };
        match outcome {
            PresentOutcome::Presented => {
                self.metrics.frames_presented += 1;
                let mut ttff = None;
                let mut seek_latency = None;
                if let Some(session) = &mut self.session {
                    if !session.first_presented {
                        session.first_presented = true;
                        let value = now - session.opened_at;
                        self.metrics.ttff = Some(value);
                        ttff = Some(value);
                        self.events
                            .push(PlayerEvent::FirstFramePresented { ttff: value });
                    }
                    if let Some(started) = session.seek_started_at.take() {
                        let latency = now - started;
                        self.metrics.last_seek_latency = Some(latency);
                        self.metrics.max_seek_latency = Some(match self.metrics.max_seek_latency {
                            Some(max) if max > latency => max,
                            _ => latency,
                        });
                        seek_latency = Some(latency);
                        self.events.push(PlayerEvent::SeekCompleted {
                            generation: self.generation,
                            latency,
                        });
                    }
                }
                Ok(PresentCompletion::Presented {
                    receipt,
                    ttff,
                    seek_latency,
                })
            }
            PresentOutcome::Dropped => {
                self.metrics.frames_dropped_by_presenter += 1;
                Ok(PresentCompletion::Dropped { receipt })
            }
            PresentOutcome::Replaced => {
                self.metrics.frames_replaced += 1;
                Ok(PresentCompletion::Replaced { receipt })
            }
            _ => {
                self.metrics.frames_dropped_by_presenter += 1;
                Ok(PresentCompletion::Dropped { receipt })
            }
        }
    }

    fn select_subtitle(&mut self, track: Option<u64>) -> Result<(), PlayerError> {
        let Some(session) = &mut self.session else {
            return Err(PlayerError::WrongState {
                operation: "select subtitles",
                state: self.state.name(),
            });
        };
        if let Some(number) = track
            && !session
                .media
                .subtitle_tracks
                .iter()
                .any(|t| t.number == number)
        {
            return Err(PlayerError::UnknownSubtitleTrack(number));
        }
        if session.selected_subtitle != track {
            session.selected_subtitle = track;
            // Cues already demuxed belong to the old track; the new
            // track's cues arrive from the current cluster onward.
            session.cues.clear();
            self.events.push(PlayerEvent::SubtitleSelected { track });
        }
        Ok(())
    }

    fn select_audio(
        &mut self,
        track: Option<u64>,
        now: MonotonicInstant,
    ) -> Result<(), PlayerError> {
        let position = self.position_at(now);
        let Some(session) = &mut self.session else {
            return Err(PlayerError::WrongState {
                operation: "select audio",
                state: self.state.name(),
            });
        };
        if let Some(number) = track
            && !session
                .media
                .audio_tracks
                .iter()
                .any(|t| t.number == number)
        {
            return Err(PlayerError::UnknownAudioTrack(number));
        }
        let current = session.selected_audio.as_ref().map(|a| a.track.number);
        if current == track {
            return Ok(());
        }
        // Queued packets belong to the old track. The generation
        // is not bumped: present tickets stay valid, and packets
        // carry their track number for the host. Catch-up below
        // rewinds demux to the playhead for the new track.
        session.audio_queue.clear();
        session.audio_queue_bytes = 0;
        session.audio_error_reported = false;
        let (selected, duration, unavailable) = match track {
            Some(number) => {
                let summary = session
                    .media
                    .audio_tracks
                    .iter()
                    .find(|t| t.number == number)
                    .cloned();
                match summary.map(|summary| selected_audio_for(&session.demuxer, summary)) {
                    Some(Ok(selected)) => {
                        let duration = track_frame_duration(&session.demuxer, number);
                        (Some(selected), duration, None)
                    }
                    Some(Err(reason)) => (None, None, Some(reason)),
                    None => (None, None, None),
                }
            }
            None => (None, None, None),
        };
        session.selected_audio = selected;
        session.audio_frame_duration = duration;
        // Rewind demux to the playhead cluster for the new
        // track (see AudioCatchup). Without this its first
        // packets would start at the demux cursor, seconds
        // ahead of the video. Undecodable/off selections need
        // no packets, so any catch-up in flight just restores.
        let decodable = session
            .selected_audio
            .as_ref()
            .is_some_and(|audio| audio.codec.is_some());
        if decodable {
            let rewind = session
                .demuxer
                .seek(position, Some(session.video_track))
                .map(|target| target.cluster_offset)
                .or_else(|| session.demuxer.first_cluster_offset());
            if let Some(rewind) = rewind {
                if let Some(catchup) = &mut session.audio_catchup {
                    // Switch during catch-up: keep the original
                    // saved demux point, restart from the
                    // current playhead.
                    catchup.from = position;
                    session.cursor = Some(rewind);
                    session.current_cluster = None;
                    session.block_index = 0;
                    session.frame_index = 0;
                    session.eos_demux = false;
                } else {
                    let (stop_offset, stop_block, stop_frame) = match &session.current_cluster {
                        Some(cluster) => (
                            cluster.range.offset,
                            session.block_index,
                            session.frame_index,
                        ),
                        None => (session.cursor.unwrap_or(u64::MAX), 0, 0),
                    };
                    if rewind < stop_offset
                        || (rewind == stop_offset && (stop_block > 0 || stop_frame > 0))
                    {
                        session.audio_catchup = Some(AudioCatchup {
                            from: position,
                            stop_offset,
                            stop_block,
                            stop_frame,
                            resume_cursor: session.cursor,
                            resume_cluster: session.current_cluster.take(),
                            resume_eos_demux: session.eos_demux,
                        });
                        session.cursor = Some(rewind);
                        session.block_index = 0;
                        session.frame_index = 0;
                        session.eos_demux = false;
                    }
                }
            }
        } else {
            Self::finish_audio_catchup(session);
        }
        let event = PlayerEvent::AudioSelected {
            track: session.selected_audio.as_ref().map(|a| a.track.number),
            codec: session.selected_audio.as_ref().and_then(|a| a.codec),
        };
        self.events.push(event);
        if let Some(reason) = unavailable {
            if let Some(session) = &mut self.session {
                session.audio_error_reported = true;
            }
            self.events.push(PlayerEvent::AudioUnavailable { reason });
        }
        Ok(())
    }

    fn take_audio_packets(&mut self) -> Vec<AudioPacket> {
        match &mut self.session {
            Some(session) => {
                session.audio_queue_bytes = 0;
                session.audio_queue.drain(..).collect()
            }
            None => Vec::new(),
        }
    }

    /// Drop cues that can never be active again. Without this the
    /// queue retained every cue of the stream and `active_cue`
    /// scanned all of them per snapshot. Position only moves
    /// forward between seeks, and a seek clears the queue, so a
    /// cue whose end (or successor's start) has passed is dead.
    fn prune_cues(&mut self, now: MonotonicInstant) {
        let position = self.position_at(now);
        let Some(session) = &mut self.session else {
            return;
        };
        while let Some(front) = session.cues.front() {
            let end = front
                .end
                .or_else(|| session.cues.get(1).map(|next| next.pts));
            match end {
                Some(end) if end <= position => {
                    session.cues.pop_front();
                }
                _ => break,
            }
        }
    }

    fn active_cue(&self, now: MonotonicInstant) -> Option<SubtitleCue> {
        let session = self.session.as_ref()?;
        let position = self.position_at(now);
        // Dead cues are pruned in `pump`, so this scans only the
        // buffered window, not every cue of the stream. Clone once,
        // for the winner only.
        let mut active = None;
        for (index, cue) in session.cues.iter().enumerate() {
            let next_pts = session.cues.get(index + 1).map(|next| next.pts);
            if cue.is_active_at(position, next_pts) {
                active = Some(cue);
            }
        }
        active.cloned()
    }

    fn observe_audio(
        &mut self,
        now: MonotonicInstant,
        observed_pts: Timestamp,
    ) -> Option<SyncReport> {
        if self.state != StateKind::Playing {
            return None;
        }
        let session = self.session.as_mut()?;
        let report = session.clock.observe(now, observed_pts);
        if report.action == SyncAction::Snapped {
            self.events.push(PlayerEvent::ClockSnapped {
                error: report.error,
            });
        }
        Some(report)
    }
}

/// The typestate player. `S` is the state, `F` the decoder factory,
/// `R` the source reader type (unit while idle).
pub struct Player<S, F: DecoderFactory, R = NoReader>
where
    R: SourceRangeReader,
{
    // Boxed: the core (config, metrics, session) is over a kilobyte
    // inline, and typestate transitions move the player by value.
    core: Box<Core<F, R>>,
    _state: PhantomData<S>,
}

impl<S, F: DecoderFactory, R: SourceRangeReader> std::fmt::Debug for Player<S, F, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Player")
            .field("state", &self.core.state)
            .field("generation", &self.core.generation)
            .finish_non_exhaustive()
    }
}

impl<S, F: DecoderFactory, R: SourceRangeReader> Player<S, F, R> {
    fn transition<T>(self) -> Player<T, F, R> {
        Player {
            core: self.core,
            _state: PhantomData,
        }
    }

    /// Current state kind (runtime mirror of the typestate).
    pub fn state(&self) -> StateKind {
        self.core.state
    }

    /// Current playback generation.
    pub fn generation(&self) -> Generation {
        self.core.generation
    }

    /// Configuration this player was built with.
    pub fn config(&self) -> &PlayerConfig {
        &self.core.config
    }

    /// Metrics snapshot as of `now`.
    pub fn metrics(&self, now: MonotonicInstant) -> Metrics {
        self.core.metrics(now)
    }

    /// Drain queued events in order.
    pub fn take_events(&mut self) -> Vec<PlayerEvent> {
        std::mem::take(&mut self.core.events)
    }

    /// Container/track info, once open.
    pub fn media(&self) -> Option<&MediaInfo> {
        self.core.session.as_ref().map(|s| &s.media)
    }

    /// Selected subtitle track, if any.
    pub fn selected_subtitle(&self) -> Option<u64> {
        self.core.session.as_ref().and_then(|s| s.selected_subtitle)
    }

    /// Selected audio track with decoder-opening data, if any.
    pub fn selected_audio(&self) -> Option<&SelectedAudio> {
        self.core
            .session
            .as_ref()
            .and_then(|s| s.selected_audio.as_ref())
    }

    /// Drain demuxed packets of the selected audio track, in
    /// demux order. The host calls this every tick; the queue is
    /// bounded and overflow drops counted (see
    /// [`Metrics::audio_packets_dropped`]).
    pub fn take_audio_packets(&mut self) -> Vec<AudioPacket> {
        self.core.take_audio_packets()
    }

    /// Playhead position as of `now`.
    pub fn position_at(&self, now: MonotonicInstant) -> Timestamp {
        self.core.position_at(now)
    }

    /// Media buffered ahead of the playhead as of `now`.
    pub fn buffered_at(&self, now: MonotonicInstant) -> TimeDelta {
        self.core.buffered_at(now)
    }

    /// Subtitle cue on screen as of `now`, if any.
    pub fn active_cue(&self, now: MonotonicInstant) -> Option<SubtitleCue> {
        self.core.active_cue(now)
    }

    /// Close the present loop for a ticket. Stale-generation
    /// feedback is reported and counted, never credited.
    pub fn complete_present(
        &mut self,
        ticket: PresentTicket,
        feedback: PresentFeedback,
        now: MonotonicInstant,
    ) -> Result<PresentCompletion, (PresentTicket, PlayerError)> {
        self.core.complete_present(ticket, feedback, now)
    }

    /// Stop playback and return to idle, invalidating outstanding
    /// tickets. Metrics and events are retained.
    pub fn stop(mut self) -> Player<Idle, F, NoReader> {
        self.core.stop_session();
        Player {
            core: Box::new((*self.core).into_core()),
            _state: PhantomData,
        }
    }
}

impl<F: DecoderFactory> Player<Idle, F, NoReader> {
    /// A new idle player. Validates the configuration.
    pub fn new(config: PlayerConfig, factory: F) -> Result<Self, PlayerError> {
        config.validate()?;
        Ok(Self {
            core: Box::new(Core::new(config, factory)),
            _state: PhantomData,
        })
    }

    /// Open a stream from a source range reader: demux, select
    /// tracks/subtitles, open the decoder (with explicit hardware
    /// fallback), and enter buffering under a new generation.
    /// On error the idle player is handed back.
    pub fn open<R: SourceRangeReader>(
        self,
        reader: R,
        now: MonotonicInstant,
    ) -> Result<Player<Buffering, F, R>, (Self, PlayerError)> {
        let mut core: Core<F, R> = (*self.core).into_core();
        match core.open(reader, now) {
            Ok(()) => Ok(Player {
                core: Box::new(core),
                _state: PhantomData,
            }),
            Err(err) => Err((
                Player {
                    core: Box::new(core.into_core()),
                    _state: PhantomData,
                },
                err,
            )),
        }
    }
}

macro_rules! seek_and_subtitles {
    ($state:ty) => {
        impl<F: DecoderFactory, R: SourceRangeReader> Player<$state, F, R> {
            /// Seek to `target` under a new generation: scheduler and
            /// decoder flush, preroll decodes from the cue cluster,
            /// frames before the target are dropped after decoding.
            pub fn seek(
                mut self,
                target: Timestamp,
                now: MonotonicInstant,
            ) -> Result<Player<Seeking, F, R>, (Self, PlayerError)> {
                match self.core.seek(target, now) {
                    Ok(()) => Ok(self.transition()),
                    Err(err) => Err((self, err)),
                }
            }

            /// Select a subtitle track (`None` = off). Validated
            /// against the container's subtitle tracks.
            pub fn select_subtitle(&mut self, track: Option<u64>) -> Result<(), PlayerError> {
                self.core.select_subtitle(track)
            }

            /// Select an audio track (`None` = off) as of `now`.
            /// Validated against the container's audio tracks;
            /// queued packets of the old track are discarded and
            /// demux rewinds to the playhead for the new track
            /// (catch-up), so its packets start at the current
            /// position, not at the demux cursor seconds ahead.
            /// A track whose CodecPrivate cannot be read selects
            /// nothing and events `AudioUnavailable` instead of
            /// failing: video never stops for audio.
            pub fn select_audio(
                &mut self,
                track: Option<u64>,
                now: MonotonicInstant,
            ) -> Result<(), PlayerError> {
                self.core.select_audio(track, now)
            }
        }
    };
}

seek_and_subtitles!(Buffering);
seek_and_subtitles!(Playing);
seek_and_subtitles!(Paused);
seek_and_subtitles!(Seeking);

impl<F: DecoderFactory, R: SourceRangeReader> Player<Buffering, F, R> {
    /// Why playback is buffering; decides the resume threshold.
    pub fn buffer_reason(&self) -> Option<BufferReason> {
        self.core.session.as_ref().map(|s| s.buffer_reason)
    }

    /// Demux/decode ahead; start playing once the reason's
    /// threshold is buffered (or the stream is fully drained).
    pub fn pump(
        mut self,
        now: MonotonicInstant,
    ) -> Result<BufferingPump<F, R>, (Self, PlayerError)> {
        let outcome = match self.core.pump(now) {
            Ok(outcome) => outcome,
            Err(err) => return Err((self, err)),
        };
        if outcome.recovered_from_hw {
            return Ok(BufferingPump::Buffering(self, outcome));
        }
        if self.core.stream_ended(now) {
            self.core.finish_ended();
            return Ok(BufferingPump::Ended(
                Player {
                    core: Box::new((*self.core).into_core()),
                    _state: PhantomData,
                },
                outcome,
            ));
        }
        if self.core.buffer_satisfied(now) {
            self.core.enter_playing(now);
            Ok(BufferingPump::Playing(self.transition(), outcome))
        } else {
            Ok(BufferingPump::Buffering(self, outcome))
        }
    }
}

impl<F: DecoderFactory, R: SourceRangeReader> Player<Playing, F, R> {
    /// Demux/decode ahead of the playhead. Starvation (source would
    /// block with an empty queue at the buffer edge) transitions to
    /// buffering as a counted stall; end of stream returns to idle.
    pub fn pump(mut self, now: MonotonicInstant) -> Result<PlayingPump<F, R>, (Self, PlayerError)> {
        let outcome = match self.core.pump(now) {
            Ok(outcome) => outcome,
            Err(err) => return Err((self, err)),
        };
        if self.core.state == StateKind::Buffering {
            // Hardware fallback recovery rebuffers.
            return Ok(PlayingPump::Buffering(self.transition(), outcome));
        }
        if self.core.stream_ended(now) {
            self.core.finish_ended();
            return Ok(PlayingPump::Ended(
                Player {
                    core: Box::new((*self.core).into_core()),
                    _state: PhantomData,
                },
                outcome,
            ));
        }
        let starved = self.core.session.as_ref().is_some_and(|session| {
            !session.decoder_eos
                && session.scheduler.queued() == 0
                && session.pending_frame.is_none()
                && self.core.position_at(now)
                    >= session.buffered_until.unwrap_or(session.frozen_position)
        }) && (outcome.would_block || outcome.frames_queued == 0);
        if starved {
            self.core.enter_buffering(BufferReason::Stall, now);
            return Ok(PlayingPump::Buffering(self.transition(), outcome));
        }
        Ok(PlayingPump::Playing(self, outcome))
    }

    /// Freeze the playhead. Queued frames and buffer are kept.
    pub fn pause(mut self, now: MonotonicInstant) -> Player<Paused, F, R> {
        let position = self.core.position_at(now);
        if let Some(session) = &mut self.core.session {
            session.frozen_position = position;
        }
        self.core.state = StateKind::Paused;
        self.transition()
    }

    /// Scheduler decision for this vsync, against the audio-master
    /// clock. Dropped late frames are counted and evented here.
    pub fn on_vsync(&mut self, now: MonotonicInstant) -> VsyncOutcome {
        self.core.on_vsync(now)
    }

    /// Synchronous convenience: vsync, present through `presenter`,
    /// close the feedback loop.
    pub fn present_next(
        &mut self,
        now: MonotonicInstant,
        presenter: &mut impl Presenter,
    ) -> PresentNextOutcome {
        match self.core.on_vsync(now) {
            VsyncOutcome::Present(ticket) => {
                let feedback = presenter.present(ticket.frame(), ticket.request());
                // Synchronous presenter: returning means it is done
                // reading the frame.
                ticket.signal_fence();
                match self.core.complete_present(ticket, feedback, now) {
                    Ok(completion) => PresentNextOutcome::Completed(completion),
                    Err((ticket, _)) => PresentNextOutcome::InvalidFeedback { ticket },
                }
            }
            VsyncOutcome::Hold { until } => PresentNextOutcome::Hold { until },
            VsyncOutcome::Idle { buffered } => PresentNextOutcome::Idle { buffered },
        }
    }

    /// Feed an audio-render observation to the master clock.
    pub fn observe_audio(
        &mut self,
        now: MonotonicInstant,
        observed_pts: Timestamp,
    ) -> Option<SyncReport> {
        self.core.observe_audio(now, observed_pts)
    }
}

impl<F: DecoderFactory, R: SourceRangeReader> Player<Paused, F, R> {
    /// Keep filling the buffer while paused.
    pub fn pump(
        mut self,
        now: MonotonicInstant,
    ) -> Result<(Self, PumpOutcome), (Self, PlayerError)> {
        match self.core.pump(now) {
            Ok(outcome) => Ok((self, outcome)),
            Err(err) => Err((self, err)),
        }
    }

    /// Resume: playing immediately when enough is buffered,
    /// buffering (resume threshold, not a stall) otherwise.
    pub fn play(mut self, now: MonotonicInstant) -> PlayTransition<F, R> {
        if self.core.buffer_satisfied(now) {
            self.core.enter_playing(now);
            PlayTransition::Playing(self.transition())
        } else {
            self.core.enter_buffering(BufferReason::Resume, now);
            PlayTransition::Buffering(self.transition())
        }
    }
}

impl<F: DecoderFactory, R: SourceRangeReader> Player<Seeking, F, R> {
    /// Demux/decode preroll; once the first frame at or after the
    /// target is queued, move to buffering for the seek threshold.
    pub fn pump(mut self, now: MonotonicInstant) -> Result<SeekingPump<F, R>, (Self, PlayerError)> {
        let outcome = match self.core.pump(now) {
            Ok(outcome) => outcome,
            Err(err) => return Err((self, err)),
        };
        if self.core.stream_ended(now) {
            self.core.finish_ended();
            return Ok(SeekingPump::Ended(
                Player {
                    core: Box::new((*self.core).into_core()),
                    _state: PhantomData,
                },
                outcome,
            ));
        }
        let first_frame = self
            .core
            .session
            .as_ref()
            .is_some_and(|s| s.seek_first_frame);
        if first_frame {
            self.core.enter_buffering(BufferReason::Seek, now);
            Ok(SeekingPump::Buffering(self.transition(), outcome))
        } else {
            Ok(SeekingPump::Seeking(self, outcome))
        }
    }
}

enum AnyInner<F: DecoderFactory, R: SourceRangeReader> {
    Idle(Player<Idle, F, NoReader>),
    Buffering(Player<Buffering, F, R>),
    Playing(Player<Playing, F, R>),
    Paused(Player<Paused, F, R>),
    Seeking(Player<Seeking, F, R>),
}

/// Dynamic facade over the typestate player, for hosts that hold one
/// player value across transitions. `pump` drives through
/// intermediate states (seeking -> buffering -> playing) in one call,
/// bounded; every other method is a direct delegation. Illegal
/// transitions return [`PlayerError::WrongState`] instead of not
/// compiling.
pub struct AnyPlayer<F: DecoderFactory, R: SourceRangeReader> {
    inner: Option<AnyInner<F, R>>,
}

impl<F: DecoderFactory, R: SourceRangeReader> AnyPlayer<F, R> {
    /// A new idle player. Validates the configuration.
    pub fn new(config: PlayerConfig, factory: F) -> Result<Self, PlayerError> {
        Ok(Self {
            inner: Some(AnyInner::Idle(Player::new(config, factory)?)),
        })
    }

    /// Current state.
    pub fn state(&self) -> StateKind {
        match &self.inner {
            Some(AnyInner::Idle(_)) => StateKind::Idle,
            Some(AnyInner::Buffering(_)) => StateKind::Buffering,
            Some(AnyInner::Playing(_)) => StateKind::Playing,
            Some(AnyInner::Paused(_)) => StateKind::Paused,
            Some(AnyInner::Seeking(_)) => StateKind::Seeking,
            None => StateKind::Idle,
        }
    }

    /// Current playback generation.
    pub fn generation(&self) -> Generation {
        macro_rules! get {
            ($player:expr) => {
                $player.generation()
            };
        }
        match &self.inner {
            Some(AnyInner::Idle(p)) => get!(p),
            Some(AnyInner::Buffering(p)) => get!(p),
            Some(AnyInner::Playing(p)) => get!(p),
            Some(AnyInner::Paused(p)) => get!(p),
            Some(AnyInner::Seeking(p)) => get!(p),
            None => Generation::ZERO,
        }
    }

    /// Metrics snapshot as of `now`.
    pub fn metrics(&self, now: MonotonicInstant) -> Metrics {
        match &self.inner {
            Some(AnyInner::Idle(p)) => p.metrics(now),
            Some(AnyInner::Buffering(p)) => p.metrics(now),
            Some(AnyInner::Playing(p)) => p.metrics(now),
            Some(AnyInner::Paused(p)) => p.metrics(now),
            Some(AnyInner::Seeking(p)) => p.metrics(now),
            None => Metrics::default(),
        }
    }

    /// Drain queued events in order.
    pub fn take_events(&mut self) -> Vec<PlayerEvent> {
        match &mut self.inner {
            Some(AnyInner::Idle(p)) => p.take_events(),
            Some(AnyInner::Buffering(p)) => p.take_events(),
            Some(AnyInner::Playing(p)) => p.take_events(),
            Some(AnyInner::Paused(p)) => p.take_events(),
            Some(AnyInner::Seeking(p)) => p.take_events(),
            None => Vec::new(),
        }
    }

    /// Container/track info, once open.
    pub fn media(&self) -> Option<&MediaInfo> {
        match &self.inner {
            Some(AnyInner::Idle(p)) => p.media(),
            Some(AnyInner::Buffering(p)) => p.media(),
            Some(AnyInner::Playing(p)) => p.media(),
            Some(AnyInner::Paused(p)) => p.media(),
            Some(AnyInner::Seeking(p)) => p.media(),
            None => None,
        }
    }

    /// Selected subtitle track, if any.
    pub fn selected_subtitle(&self) -> Option<u64> {
        match &self.inner {
            Some(AnyInner::Idle(p)) => p.selected_subtitle(),
            Some(AnyInner::Buffering(p)) => p.selected_subtitle(),
            Some(AnyInner::Playing(p)) => p.selected_subtitle(),
            Some(AnyInner::Paused(p)) => p.selected_subtitle(),
            Some(AnyInner::Seeking(p)) => p.selected_subtitle(),
            None => None,
        }
    }

    /// Selected audio track with decoder-opening data, if any.
    pub fn selected_audio(&self) -> Option<&SelectedAudio> {
        match &self.inner {
            Some(AnyInner::Idle(p)) => p.selected_audio(),
            Some(AnyInner::Buffering(p)) => p.selected_audio(),
            Some(AnyInner::Playing(p)) => p.selected_audio(),
            Some(AnyInner::Paused(p)) => p.selected_audio(),
            Some(AnyInner::Seeking(p)) => p.selected_audio(),
            None => None,
        }
    }

    /// Drain demuxed packets of the selected audio track.
    pub fn take_audio_packets(&mut self) -> Vec<AudioPacket> {
        match &mut self.inner {
            Some(AnyInner::Idle(p)) => p.take_audio_packets(),
            Some(AnyInner::Buffering(p)) => p.take_audio_packets(),
            Some(AnyInner::Playing(p)) => p.take_audio_packets(),
            Some(AnyInner::Paused(p)) => p.take_audio_packets(),
            Some(AnyInner::Seeking(p)) => p.take_audio_packets(),
            None => Vec::new(),
        }
    }

    /// Playhead position as of `now`.
    pub fn position_at(&self, now: MonotonicInstant) -> Timestamp {
        match &self.inner {
            Some(AnyInner::Idle(p)) => p.position_at(now),
            Some(AnyInner::Buffering(p)) => p.position_at(now),
            Some(AnyInner::Playing(p)) => p.position_at(now),
            Some(AnyInner::Paused(p)) => p.position_at(now),
            Some(AnyInner::Seeking(p)) => p.position_at(now),
            None => Timestamp::ZERO,
        }
    }

    /// Media buffered ahead of the playhead as of `now`.
    pub fn buffered_at(&self, now: MonotonicInstant) -> TimeDelta {
        match &self.inner {
            Some(AnyInner::Idle(p)) => p.buffered_at(now),
            Some(AnyInner::Buffering(p)) => p.buffered_at(now),
            Some(AnyInner::Playing(p)) => p.buffered_at(now),
            Some(AnyInner::Paused(p)) => p.buffered_at(now),
            Some(AnyInner::Seeking(p)) => p.buffered_at(now),
            None => TimeDelta::ZERO,
        }
    }

    /// Subtitle cue on screen as of `now`, if any.
    pub fn active_cue(&self, now: MonotonicInstant) -> Option<SubtitleCue> {
        match &self.inner {
            Some(AnyInner::Idle(p)) => p.active_cue(now),
            Some(AnyInner::Buffering(p)) => p.active_cue(now),
            Some(AnyInner::Playing(p)) => p.active_cue(now),
            Some(AnyInner::Paused(p)) => p.active_cue(now),
            Some(AnyInner::Seeking(p)) => p.active_cue(now),
            None => None,
        }
    }

    /// Open a stream. Only valid from idle.
    pub fn open(&mut self, reader: R, now: MonotonicInstant) -> Result<(), PlayerError> {
        match self.inner.take() {
            Some(AnyInner::Idle(player)) => match player.open(reader, now) {
                Ok(player) => {
                    self.inner = Some(AnyInner::Buffering(player));
                    Ok(())
                }
                Err((player, err)) => {
                    self.inner = Some(AnyInner::Idle(player));
                    Err(err)
                }
            },
            other => {
                let state = self.state_name_of(&other);
                self.inner = other;
                Err(PlayerError::WrongState {
                    operation: "open",
                    state,
                })
            }
        }
    }

    /// Pump, driving through seeking -> buffering -> playing in one
    /// call (bounded to a few transitions).
    pub fn pump(&mut self, now: MonotonicInstant) -> Result<PumpOutcome, PlayerError> {
        let mut last_outcome = PumpOutcome::default();
        for _ in 0..4 {
            match self.inner.take() {
                Some(AnyInner::Idle(player)) => {
                    self.inner = Some(AnyInner::Idle(player));
                    return Ok(last_outcome);
                }
                Some(AnyInner::Buffering(player)) => match player.pump(now) {
                    Ok(BufferingPump::Buffering(player, outcome)) => {
                        self.inner = Some(AnyInner::Buffering(player));
                        if outcome.recovered_from_hw {
                            last_outcome = outcome;
                            continue;
                        }
                        return Ok(outcome);
                    }
                    Ok(BufferingPump::Playing(player, outcome)) => {
                        self.inner = Some(AnyInner::Playing(player));
                        return Ok(outcome);
                    }
                    Ok(BufferingPump::Ended(player, outcome)) => {
                        self.inner = Some(AnyInner::Idle(player));
                        return Ok(outcome);
                    }
                    Err((player, err)) => {
                        self.inner = Some(AnyInner::Buffering(player));
                        return Err(err);
                    }
                },
                Some(AnyInner::Seeking(player)) => match player.pump(now) {
                    Ok(SeekingPump::Seeking(player, outcome)) => {
                        self.inner = Some(AnyInner::Seeking(player));
                        return Ok(outcome);
                    }
                    Ok(SeekingPump::Buffering(player, outcome)) => {
                        self.inner = Some(AnyInner::Buffering(player));
                        last_outcome = outcome;
                        continue;
                    }
                    Ok(SeekingPump::Ended(player, outcome)) => {
                        self.inner = Some(AnyInner::Idle(player));
                        return Ok(outcome);
                    }
                    Err((player, err)) => {
                        self.inner = Some(AnyInner::Seeking(player));
                        return Err(err);
                    }
                },
                Some(AnyInner::Playing(player)) => match player.pump(now) {
                    Ok(PlayingPump::Playing(player, outcome)) => {
                        self.inner = Some(AnyInner::Playing(player));
                        return Ok(outcome);
                    }
                    Ok(PlayingPump::Buffering(player, outcome)) => {
                        self.inner = Some(AnyInner::Buffering(player));
                        if outcome.recovered_from_hw {
                            last_outcome = outcome;
                            continue;
                        }
                        return Ok(outcome);
                    }
                    Ok(PlayingPump::Ended(player, outcome)) => {
                        self.inner = Some(AnyInner::Idle(player));
                        return Ok(outcome);
                    }
                    Err((player, err)) => {
                        self.inner = Some(AnyInner::Playing(player));
                        return Err(err);
                    }
                },
                Some(AnyInner::Paused(player)) => match player.pump(now) {
                    Ok((player, outcome)) => {
                        self.inner = Some(AnyInner::Paused(player));
                        return Ok(outcome);
                    }
                    Err((player, err)) => {
                        self.inner = Some(AnyInner::Paused(player));
                        return Err(err);
                    }
                },
                None => return Ok(last_outcome),
            }
        }
        Ok(last_outcome)
    }

    /// Pause. Only valid while playing.
    pub fn pause(&mut self, now: MonotonicInstant) -> Result<(), PlayerError> {
        match self.inner.take() {
            Some(AnyInner::Playing(player)) => {
                self.inner = Some(AnyInner::Paused(player.pause(now)));
                Ok(())
            }
            other => {
                let state = self.state_name_of(&other);
                self.inner = other;
                Err(PlayerError::WrongState {
                    operation: "pause",
                    state,
                })
            }
        }
    }

    /// Resume from pause (playing or buffering, by buffer level).
    pub fn play(&mut self, now: MonotonicInstant) -> Result<(), PlayerError> {
        match self.inner.take() {
            Some(AnyInner::Paused(player)) => {
                self.inner = Some(match player.play(now) {
                    PlayTransition::Playing(player) => AnyInner::Playing(player),
                    PlayTransition::Buffering(player) => AnyInner::Buffering(player),
                });
                Ok(())
            }
            other => {
                let state = self.state_name_of(&other);
                self.inner = other;
                Err(PlayerError::WrongState {
                    operation: "play",
                    state,
                })
            }
        }
    }

    /// Seek under a new generation.
    pub fn seek(&mut self, target: Timestamp, now: MonotonicInstant) -> Result<(), PlayerError> {
        macro_rules! seek {
            ($player:expr, $variant:ident) => {
                match $player.seek(target, now) {
                    Ok(player) => {
                        self.inner = Some(AnyInner::Seeking(player));
                        Ok(())
                    }
                    Err((player, err)) => {
                        self.inner = Some(AnyInner::$variant(player));
                        Err(err)
                    }
                }
            };
        }
        match self.inner.take() {
            Some(AnyInner::Buffering(player)) => seek!(player, Buffering),
            Some(AnyInner::Playing(player)) => seek!(player, Playing),
            Some(AnyInner::Paused(player)) => seek!(player, Paused),
            Some(AnyInner::Seeking(player)) => seek!(player, Seeking),
            other => {
                let state = self.state_name_of(&other);
                self.inner = other;
                Err(PlayerError::WrongState {
                    operation: "seek",
                    state,
                })
            }
        }
    }

    /// Stop and return to idle from any state.
    pub fn stop(&mut self) {
        self.inner = Some(AnyInner::Idle(match self.inner.take() {
            Some(AnyInner::Idle(player)) => player.stop(),
            Some(AnyInner::Buffering(player)) => player.stop(),
            Some(AnyInner::Playing(player)) => player.stop(),
            Some(AnyInner::Paused(player)) => player.stop(),
            Some(AnyInner::Seeking(player)) => player.stop(),
            None => return,
        }));
    }

    /// Select a subtitle track (`None` = off).
    pub fn select_subtitle(&mut self, track: Option<u64>) -> Result<(), PlayerError> {
        match &mut self.inner {
            Some(AnyInner::Buffering(p)) => p.select_subtitle(track),
            Some(AnyInner::Playing(p)) => p.select_subtitle(track),
            Some(AnyInner::Paused(p)) => p.select_subtitle(track),
            Some(AnyInner::Seeking(p)) => p.select_subtitle(track),
            _ => Err(PlayerError::WrongState {
                operation: "select subtitles",
                state: self.state().name(),
            }),
        }
    }

    /// Select an audio track (`None` = off) as of `now`; see
    /// the typestate `select_audio` for catch-up semantics.
    pub fn select_audio(
        &mut self,
        track: Option<u64>,
        now: MonotonicInstant,
    ) -> Result<(), PlayerError> {
        match &mut self.inner {
            Some(AnyInner::Buffering(p)) => p.select_audio(track, now),
            Some(AnyInner::Playing(p)) => p.select_audio(track, now),
            Some(AnyInner::Paused(p)) => p.select_audio(track, now),
            Some(AnyInner::Seeking(p)) => p.select_audio(track, now),
            _ => Err(PlayerError::WrongState {
                operation: "select audio",
                state: self.state().name(),
            }),
        }
    }

    /// Vsync decision; `Idle` outcome unless playing.
    pub fn on_vsync(&mut self, now: MonotonicInstant) -> VsyncOutcome {
        match &mut self.inner {
            Some(AnyInner::Playing(player)) => player.on_vsync(now),
            _ => VsyncOutcome::Idle {
                buffered: self.buffered_at(now),
            },
        }
    }

    /// Synchronous present through `presenter`; idle unless playing.
    pub fn present_next(
        &mut self,
        now: MonotonicInstant,
        presenter: &mut impl Presenter,
    ) -> PresentNextOutcome {
        match &mut self.inner {
            Some(AnyInner::Playing(player)) => player.present_next(now, presenter),
            _ => PresentNextOutcome::Idle {
                buffered: self.buffered_at(now),
            },
        }
    }

    /// Close the present loop for a ticket.
    pub fn complete_present(
        &mut self,
        ticket: PresentTicket,
        feedback: PresentFeedback,
        now: MonotonicInstant,
    ) -> Result<PresentCompletion, (PresentTicket, PlayerError)> {
        match &mut self.inner {
            Some(AnyInner::Idle(p)) => p.complete_present(ticket, feedback, now),
            Some(AnyInner::Buffering(p)) => p.complete_present(ticket, feedback, now),
            Some(AnyInner::Playing(p)) => p.complete_present(ticket, feedback, now),
            Some(AnyInner::Paused(p)) => p.complete_present(ticket, feedback, now),
            Some(AnyInner::Seeking(p)) => p.complete_present(ticket, feedback, now),
            None => Err((
                ticket,
                PlayerError::WrongState {
                    operation: "complete present",
                    state: "idle",
                },
            )),
        }
    }

    /// Feed an audio-render observation to the master clock.
    pub fn observe_audio(
        &mut self,
        now: MonotonicInstant,
        observed_pts: Timestamp,
    ) -> Option<SyncReport> {
        match &mut self.inner {
            Some(AnyInner::Playing(player)) => player.observe_audio(now, observed_pts),
            _ => None,
        }
    }

    fn state_name_of(&self, inner: &Option<AnyInner<F, R>>) -> &'static str {
        match inner {
            Some(AnyInner::Idle(_)) => "idle",
            Some(AnyInner::Buffering(_)) => "buffering",
            Some(AnyInner::Playing(_)) => "playing",
            Some(AnyInner::Paused(_)) => "paused",
            Some(AnyInner::Seeking(_)) => "seeking",
            None => "idle",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::queue_admits;

    const BUDGET: usize = 64 * 1024 * 1024;
    /// 3840x2160 P010: 3 bytes per pixel.
    const FRAME_4K_P010: usize = 3840 * 2160 * 3;
    /// 1920x1080 I420: 1.5 bytes per pixel.
    const FRAME_1080P_I420: usize = 1920 * 1080 * 3 / 2;

    fn admitted_frames(frame_bytes: usize, budget: usize) -> usize {
        let mut queued = 0;
        while queue_admits(queued, queued * frame_bytes, frame_bytes, budget) {
            queued += 1;
            assert!(queued < 1024, "admission must terminate");
        }
        queued
    }

    #[test]
    fn byte_budget_floor_admits_two_4k_p010_frames() {
        // The scheduler's size-blind floor of four retained
        // 4 * 24,883,200 = ~94.9 MiB against this budget. The
        // byte-aware floor admits two (~47.5 MiB) and refuses the
        // third, which would take the queue to ~71.2 MiB.
        const { assert!(FRAME_4K_P010 == 24_883_200) };
        const { assert!(2 * FRAME_4K_P010 <= BUDGET && 3 * FRAME_4K_P010 > BUDGET) };
        assert_eq!(admitted_frames(FRAME_4K_P010, BUDGET), 2);
    }

    #[test]
    fn byte_budget_is_a_ceiling_below_the_floor_sizes() {
        // 1080p I420 fits 21 frames under 64 MiB; the 22nd would
        // overshoot, so admission stops at 21 instead of crossing
        // the budget and refusing the frame after.
        assert_eq!(admitted_frames(FRAME_1080P_I420, BUDGET), 21);
        // A frame larger than the whole budget still gets the
        // two-frame floor: one to present, one behind it.
        assert_eq!(admitted_frames(BUDGET + 1, BUDGET), 2);
        // Zero budget disables the bound; protected frames (zero
        // CPU bytes) are bounded by the count cap only.
        assert!(queue_admits(100, usize::MAX / 2, FRAME_4K_P010, 0));
        assert!(queue_admits(100, usize::MAX / 2, 0, BUDGET));
    }
}
