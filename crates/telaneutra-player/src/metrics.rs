//! Generations, events, and the metrics snapshot.
//!
//! Every open, seek, stop, and hardware-fallback recovery bumps the
//! [`Generation`]. Present tickets and encoded packets carry the
//! generation they were minted under, so feedback for a frame the
//! user has already seeked away from is recognised as stale and
//! counted instead of being mistaken for current playback.

use telaneutra_video::time::{TimeDelta, Timestamp};

use crate::decoder::DecodeBackend;

/// Playback generation: bumped on open, seek, stop, and fallback
/// recovery. Anything tagged with an older generation is stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Generation(u64);

impl Generation {
    /// The generation before anything opens.
    pub const ZERO: Self = Self(0);

    /// Raw value, for logs and for tagging host-side work.
    pub const fn get(self) -> u64 {
        self.0
    }

    pub(crate) fn bump(&mut self) -> Self {
        self.0 += 1;
        *self
    }
}

/// Why playback is (re)buffering; decides which threshold ends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BufferReason {
    /// First fill after open (startup threshold).
    Initial,
    /// Source starved during playback (resume threshold).
    Stall,
    /// Fill after a seek or fallback recovery (seek threshold).
    Seek,
    /// Fill after unpausing with too little buffered (resume
    /// threshold, but not counted as a stall).
    Resume,
}

/// Something the host UI / diagnostics should hear about. Events are
/// queued in order and drained with `take_events`; counters in
/// [`Metrics`] mirror them for polling.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum PlayerEvent {
    /// Stream opened; track summaries are available via `media()`.
    Opened {
        /// Generation of this playback.
        generation: Generation,
        /// Stream duration, when signalled.
        duration: Option<Timestamp>,
    },
    /// Decoder backend chosen at open.
    BackendSelected {
        /// Actual decode path.
        backend: DecodeBackend,
    },
    /// Hardware decode fell back to software, at open or mid-stream.
    /// This is the explicit fallback signal: it always pairs with the
    /// `hw_fallbacks` metric increment.
    HwFallback {
        /// Hwaccel that was wanted.
        from: telaneutra_decode::HwAccel,
        /// Why it fell back.
        reason: String,
    },
    /// Playback entered buffering.
    BufferingStarted {
        /// Why.
        reason: BufferReason,
        /// Buffered media at entry.
        buffered: TimeDelta,
    },
    /// Playback (re)started presenting.
    PlayingStarted {
        /// Media position playback starts from.
        position: Timestamp,
        /// Buffered media at start.
        buffered: TimeDelta,
    },
    /// A stall ended; carries how long playback was starved.
    StallEnded {
        /// Stall duration.
        duration: TimeDelta,
    },
    /// A seek began under a new generation.
    SeekStarted {
        /// New generation.
        generation: Generation,
        /// Seek target.
        target: Timestamp,
        /// False when the container has no cues and preroll decodes
        /// from the first cluster (slow seek, worth surfacing).
        via_cues: bool,
    },
    /// First frame of a seek reached the display.
    SeekCompleted {
        /// Generation that completed.
        generation: Generation,
        /// Seek call to first presented frame.
        latency: TimeDelta,
    },
    /// First frame of the stream reached the display.
    FirstFramePresented {
        /// Open call to first presented frame (TTFF).
        ttff: TimeDelta,
    },
    /// The scheduler dropped a late disposable frame.
    FrameDropped {
        /// Pts of the dropped frame.
        pts: Timestamp,
    },
    /// Subtitle selection changed (`None` = off).
    SubtitleSelected {
        /// Selected track number.
        track: Option<u64>,
    },
    /// Audio selection changed (`None` = off / no audio track).
    /// `codec` is `None` when the selected track's CodecID is
    /// outside the host decode set: the host surfaces that
    /// instead of playing silence without a word.
    AudioSelected {
        /// Selected track number.
        track: Option<u64>,
        /// Decodable codec, when the decode set covers the track.
        codec: Option<telaneutra_audio::AudioCodec>,
    },
    /// The selected audio track could not be prepared (its
    /// CodecPrivate could not be read) or its packets could not
    /// be read from the source. Video playback continues; this
    /// event is the host's cue for a typed HUD notice. Emitted
    /// once per selection/seek, not per packet.
    AudioUnavailable {
        /// What failed, human-readable.
        reason: String,
    },
    /// Audio clock observation disagreed beyond the snap threshold;
    /// the scheduler was re-anchored rather than slewed.
    ClockSnapped {
        /// Observed minus predicted media time.
        error: TimeDelta,
    },
    /// Stream ended and the player returned to idle.
    Ended,
}

/// Point-in-time counters. Cheap to clone; take one per UI tick or
/// per diagnostics scrape.
#[derive(Debug, Clone, PartialEq)]
pub struct Metrics {
    /// Current playback generation.
    pub generation: Generation,
    /// Actual decode backend, when a stream is open.
    pub backend: Option<DecodeBackend>,
    /// Hardware device in use (`iGPU renderD128, download
    /// nv12`), when hardware decode is active. Names the actual
    /// device so a discrete GPU doing decode is visible, not
    /// assumed away.
    pub hw_device: Option<String>,
    /// Times hardware decode fell back to software (open + mid-stream).
    pub hw_fallbacks: u64,
    /// Mid-stream hardware failures recovered by reopening in
    /// software and re-seeking to the playhead.
    pub hw_recoveries: u64,
    /// Open to first presented frame, once known.
    pub ttff: Option<TimeDelta>,
    /// Seeks performed.
    pub seek_count: u64,
    /// Most recent seek latency (seek call to first presented frame).
    pub last_seek_latency: Option<TimeDelta>,
    /// Worst seek latency this session.
    pub max_seek_latency: Option<TimeDelta>,
    /// Stalls entered.
    pub stalls: u64,
    /// Total time spent stalled.
    pub stall_duration: TimeDelta,
    /// Frames the presenter confirmed presented.
    pub frames_presented: u64,
    /// Frames the presenter reported dropped.
    pub frames_dropped_by_presenter: u64,
    /// Frames replaced in mailbox mode.
    pub frames_replaced: u64,
    /// Late disposable frames the scheduler dropped.
    pub frames_dropped_late: u64,
    /// Decoded frames dropped because they precede a seek target
    /// (preroll) or arrived out of order.
    pub frames_dropped_preroll: u64,
    /// Present feedback that arrived for a stale generation.
    pub stale_feedback: u64,
    /// Video packets demuxed.
    pub packets_demuxed: u64,
    /// Video packets sent to the decoder.
    pub packets_decoded: u64,
    /// Frames received from the decoder.
    pub frames_decoded: u64,
    /// Selected-track audio packets demuxed into the host queue.
    pub audio_packets_demuxed: u64,
    /// Selected-track audio packets dropped (host queue full,
    /// payload unreadable, or entirely before a seek target).
    /// Counted, never silent.
    pub audio_packets_dropped: u64,
    /// Non-selected audio packets demuxed and skipped unread.
    pub audio_packets_skipped: u64,
    /// Subtitle cues received from the selected track.
    pub subtitle_cues_received: u64,
    /// Subtitle cues dropped (invalid UTF-8).
    pub subtitle_cues_dropped: u64,
    /// Bytes read from the source through the adapter.
    pub bytes_read: u64,
    /// Decoded frame bytes copied into frame leases. Zero on the
    /// adopt path (decoder buffer moved into the lease).
    pub frame_bytes_copied: u64,
    /// Media buffered ahead of the playhead at snapshot time.
    pub buffered: TimeDelta,
    /// Playhead position at snapshot time.
    pub position: Timestamp,
    /// Frames waiting in the scheduler queue.
    pub queued_frames: usize,
}

impl Metrics {
    /// Buffered media ahead of the playhead, in seconds.
    pub fn buffered_seconds(&self) -> f64 {
        self.buffered.as_nanos() as f64 / 1e9
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            generation: Generation::ZERO,
            backend: None,
            hw_device: None,
            hw_fallbacks: 0,
            hw_recoveries: 0,
            ttff: None,
            seek_count: 0,
            last_seek_latency: None,
            max_seek_latency: None,
            stalls: 0,
            stall_duration: TimeDelta::ZERO,
            frames_presented: 0,
            frames_dropped_by_presenter: 0,
            frames_replaced: 0,
            frames_dropped_late: 0,
            frames_dropped_preroll: 0,
            stale_feedback: 0,
            packets_demuxed: 0,
            packets_decoded: 0,
            frames_decoded: 0,
            audio_packets_demuxed: 0,
            audio_packets_dropped: 0,
            audio_packets_skipped: 0,
            subtitle_cues_received: 0,
            subtitle_cues_dropped: 0,
            bytes_read: 0,
            frame_bytes_copied: 0,
            buffered: TimeDelta::ZERO,
            position: Timestamp::ZERO,
            queued_frames: 0,
        }
    }
}
