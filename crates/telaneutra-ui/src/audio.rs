//! Audio output thread: decode the selected track and render it.
//!
//! ```text
//! playback engine --AudioPacket--> this thread
//!   -> AudioDecoder (FFmpeg LGPL, same provisioned build as video)
//!   -> AudioPipeline (remix/resample/ring/volume, master clock)
//!   -> PipeWire -> ALSA (Linux) / WASAPI (Windows)
//!   <- rendered pts (shared) -- engine feeds player.observe_audio
//! ```
//!
//! Why its own thread: device writes block for up to a period
//! (ALSA blocking write, PipeWire/WASAPI space waits), and the
//! engine thread must answer vsync on cadence. Why decode
//! just-in-time: the player demuxes seconds ahead of the playhead,
//! but the pipeline ring is a fraction of a second — compressed
//! packets queue here and decode only as ring space frees, so
//! nothing is dropped for being early and volume/seek latency
//! stays bounded by the ring.
//!
//! Lifecycle is explicit: the thread spawns only when a stream
//! with a selected, decodable audio track opens (no audio track,
//! no thread, no device — zero idle cost), blocks on its command
//! channel while paused/buffering/failed (zero CPU), and is
//! joined on stop/end/failure via [`AudioHandle::stop`] (also on
//! drop). Every failure — unsupported codec, no device, decoder
//! refusal, device loss — lands in [`AudioStatus::Unavailable`]
//! with a typed [`AudioNotice`]; video playback never stops for
//! audio.

use std::collections::VecDeque;
use std::fmt;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use telaneutra_audio::{
    AudioCodec, AudioDecoder, AudioDecoderConfig, AudioError, AudioOutput, AudioPipeline, Backend,
    Ffmpeg, OutputConfig, Packet, PipelineConfig, StreamFormat, open_output_preferred,
};
use telaneutra_player::{AudioPacket, SelectedAudio};
use telaneutra_video::time::{MonotonicInstant, TimeDelta, Timestamp};

/// Frames per device period pumped by this thread. 1024 at
/// 48 kHz is ~21 ms: small enough for seek/volume latency,
/// large enough that wakeups stay at ~47/s while playing.
const PERIOD_FRAMES: usize = 1024;
/// Pipeline ring capacity: ~170 ms at 48 kHz. Compressed packets
/// queue ahead of decode instead, so the ring only absorbs
/// decode/device jitter.
const RING_FRAMES: usize = 8192;
/// Compressed queue bound, mirroring the player's cap: a host
/// that keeps sending while this thread cannot decode drops
/// oldest packets here rather than growing without bound.
const MAX_QUEUE_BYTES: usize = 8 * 1024 * 1024;
/// Consecutive decode errors before giving up typed. Single
/// corrupt packets are skipped (decoder flushed); a stream that
/// only produces errors is not going to recover.
const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 16;
/// Packet pts jump that counts as a discontinuity (re-anchor +
/// decoder flush) rather than jitter: seeks flush explicitly,
/// this catches track switches and container gaps.
const DISCONTINUITY: TimeDelta = TimeDelta::from_millis(500);

/// Why audio is not playing, typed for the HUD. The engine puts
/// this in the snapshot; the shell renders its `Display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioNotice {
    /// The selected track's codec is outside the decode set
    /// (TrueHD, Vorbis, ...).
    UnsupportedCodec {
        /// Matroska CodecID, e.g. `A_TRUEHD`.
        codec_id: String,
    },
    /// No output device could be opened (no PipeWire daemon and
    /// no ALSA device, WASAPI refusal, unsupported platform).
    NoOutput {
        /// Every backend tried and why it refused.
        message: String,
    },
    /// The FFmpeg decoder could not be opened (missing/GPL build,
    /// decoder absent from a selective build, bad config record).
    DecoderUnavailable {
        /// Decoder refusal detail.
        message: String,
    },
    /// Decoding failed repeatedly mid-stream; audio stopped,
    /// video continues.
    DecodeFailed {
        /// Last decode error.
        message: String,
    },
    /// The output device failed mid-stream (unplugged, server
    /// gone); audio stopped, video continues.
    OutputFailed {
        /// Device error detail.
        message: String,
    },
}

impl fmt::Display for AudioNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedCodec { codec_id } => {
                write!(f, "Audio codec {codec_id} is not supported")
            }
            Self::NoOutput { message } => write!(f, "Audio output unavailable: {message}"),
            Self::DecoderUnavailable { message } => {
                write!(f, "Audio decoder unavailable: {message}")
            }
            Self::DecodeFailed { message } => write!(f, "Audio decode failed: {message}"),
            Self::OutputFailed { message } => write!(f, "Audio output failed: {message}"),
        }
    }
}

/// Audio state for the HUD snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioStatus {
    /// Decoding and rendering (or ready to, while buffering).
    Playing {
        /// Selected track number.
        track: u64,
        /// Codec being decoded.
        codec: AudioCodec,
        /// Output backend in use.
        backend: Backend,
    },
    /// Not playing, with the typed reason. Video continues.
    Unavailable(AudioNotice),
}

/// What the thread should play: the player's selected track plus
/// the volume state in effect.
#[derive(Debug, Clone)]
pub struct AudioConfig {
    /// Selected track with decoder-opening data.
    pub selected: SelectedAudio,
    /// User gain, 0.0..=1.0 from preferences.
    pub volume: f32,
    /// Mute engaged.
    pub muted: bool,
}

/// Packet decoding seam: the real FFmpeg decoder in production,
/// a PCM synthesizer in tests. Implementations decode one packet
/// into the pipeline and report output frames queued.
pub trait PacketDecoder: Send {
    /// Decode `packet` into `pipeline`.
    fn decode(
        &mut self,
        packet: &AudioPacket,
        pipeline: &mut AudioPipeline<Box<dyn AudioOutput>>,
    ) -> Result<usize, AudioError>;
    /// Discard decoder state (seek / discontinuity / error).
    fn flush(&mut self);
}

struct FfmpegPacketDecoder(AudioDecoder);

impl PacketDecoder for FfmpegPacketDecoder {
    fn decode(
        &mut self,
        packet: &AudioPacket,
        pipeline: &mut AudioPipeline<Box<dyn AudioOutput>>,
    ) -> Result<usize, AudioError> {
        pipeline.push_packet(
            &mut self.0,
            Some(Packet {
                data: &packet.data,
                // Nanosecond ticks, matching the decoder config's
                // timebase, so decoded frames carry exact pts.
                pts: Some(packet.pts.as_nanos()),
                dts: None,
                duration: packet.duration.map(|d| d.as_nanos()),
            }),
        )
    }

    fn flush(&mut self) {
        self.0.flush();
    }
}

/// Opens a decoder for the selected track.
pub type MakeDecoder =
    Box<dyn FnMut(&SelectedAudio) -> Result<Box<dyn PacketDecoder>, AudioNotice> + Send>;
/// Opens the output device.
pub type OpenOutput = Box<dyn FnMut() -> Result<Box<dyn AudioOutput>, AudioNotice> + Send>;

/// Injectable thread dependencies: the test seam.
pub struct AudioDeps {
    /// Open a decoder for the selected track.
    pub make_decoder: MakeDecoder,
    /// Open the output device (stereo 48 kHz requested; the
    /// negotiated format is whatever the device agreed to).
    pub open_output: OpenOutput,
}

impl AudioDeps {
    /// Production dependencies: FFmpeg from the same resolution
    /// path as video decode (env pin, provisioned LGPL cache,
    /// system — GPL refused), output PipeWire→ALSA on Linux,
    /// WASAPI on Windows.
    pub fn production() -> Self {
        let mut ffmpeg: Option<Ffmpeg> = None;
        Self {
            make_decoder: Box::new(move |selected| {
                let codec = selected
                    .codec
                    .ok_or_else(|| AudioNotice::UnsupportedCodec {
                        codec_id: selected.track.codec_id.clone(),
                    })?;
                // Declared format from the container; missing
                // values fall back to the common case, absurd
                // values refuse typed instead of guessing.
                let format = StreamFormat::new(
                    selected.track.sample_rate.unwrap_or(48_000),
                    u16::try_from(selected.track.channels.unwrap_or(2)).unwrap_or(u16::MAX),
                )
                .map_err(|error| AudioNotice::DecoderUnavailable {
                    message: error.to_string(),
                })?;
                if ffmpeg.is_none() {
                    ffmpeg =
                        Some(
                            Ffmpeg::load().map_err(|error| AudioNotice::DecoderUnavailable {
                                message: error.to_string(),
                            })?,
                        );
                }
                let decoder = ffmpeg
                    .as_ref()
                    .expect("just loaded")
                    .open(AudioDecoderConfig {
                        codec,
                        extradata: selected.codec_private.clone(),
                        format,
                        timebase: Some((1, 1_000_000_000)),
                    })
                    .map_err(|error| AudioNotice::DecoderUnavailable {
                        message: error.to_string(),
                    })?;
                Ok(Box::new(FfmpegPacketDecoder(decoder)) as Box<dyn PacketDecoder>)
            }),
            open_output: Box::new(|| {
                open_output_preferred(OutputConfig {
                    format: StreamFormat::stereo_48k(),
                    period_frames: PERIOD_FRAMES,
                    ..OutputConfig::default()
                })
                .map(|opened| opened.output)
                .map_err(|error| AudioNotice::NoOutput {
                    message: error.to_string(),
                })
            }),
        }
    }
}

enum Command {
    Packets(Vec<AudioPacket>),
    Pause,
    Resume,
    /// Seek flush, tagged with the shared-state epoch it
    /// invalidated (see [`Shared`]).
    Flush(u64),
    /// Track switch, tagged likewise.
    Switch(u64, AudioConfig),
    SetVolume {
        volume: f32,
        muted: bool,
    },
    Stop,
}

/// State the engine reads without blocking the audio thread.
///
/// `epoch` is the invalidation counter for seek/switch: the
/// handle bumps it and clears `rendered` (and `status` on
/// switch) synchronously, so the engine can never feed the
/// player a pre-seek rendered position. The thread tags every
/// publish with the epoch of the command it is acting on;
/// publishes from a superseded epoch (a period pumped while
/// the flush was in flight) are dropped.
#[derive(Default)]
struct Shared {
    epoch: u64,
    status: Option<(u64, AudioStatus)>,
    rendered: Option<(u64, Timestamp)>,
}

/// Handle to the audio thread. Dropping it stops and joins the
/// thread: no leaked thread or held device, ever.
pub struct AudioHandle {
    commands: Sender<Command>,
    join: Option<std::thread::JoinHandle<()>>,
    shared: Arc<Mutex<Shared>>,
}

impl AudioHandle {
    /// Spawn with production dependencies. `epoch` is the engine
    /// thread's monotonic origin, so rendered pts and engine
    /// instants share a clock.
    pub fn spawn(config: AudioConfig, epoch: Instant) -> Self {
        Self::spawn_with(config, epoch, AudioDeps::production())
    }

    /// Spawn with injected dependencies (tests).
    pub fn spawn_with(config: AudioConfig, epoch: Instant, deps: AudioDeps) -> Self {
        let (command_tx, command_rx) = channel::<Command>();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let thread_shared = Arc::clone(&shared);
        let join = std::thread::Builder::new()
            .name("telaneutra-audio".to_owned())
            .spawn(move || {
                let mut thread = Thread {
                    deps,
                    epoch,
                    shared: thread_shared,
                    config,
                    pipeline: None,
                    decoder: None,
                    queue: VecDeque::new(),
                    queue_bytes: 0,
                    playing: false,
                    failed: false,
                    shared_epoch: 0,
                    anchored: false,
                    expected_pts: None,
                    consecutive_errors: 0,
                    next_deadline: Instant::now(),
                };
                thread.open();
                thread.run(&command_rx);
            })
            .expect("spawn audio thread");
        Self {
            commands: command_tx,
            join: Some(join),
            shared,
        }
    }

    fn send(&self, command: Command) {
        // A dead thread already published its Unavailable status;
        // commands to it are simply moot.
        let _ = self.commands.send(command);
    }

    /// Queue demuxed packets for decoding.
    pub fn send_packets(&self, packets: Vec<AudioPacket>) {
        if !packets.is_empty() {
            self.send(Command::Packets(packets));
        }
    }

    /// Stop rendering (pause / buffering). The thread blocks;
    /// queued packets are kept for resume.
    pub fn pause(&self) {
        self.send(Command::Pause);
    }

    /// Start/resume rendering. After a failure this retries
    /// opening decoder/output once.
    pub fn resume(&self) {
        self.send(Command::Resume);
    }

    /// Seek: discard queued packets and device-queued frames;
    /// the next packet re-anchors the clock. The rendered
    /// position is invalidated synchronously, before the
    /// thread processes the flush.
    pub fn flush(&self) {
        let epoch = {
            let mut shared = self.shared.lock().expect("audio shared poisoned");
            shared.epoch += 1;
            shared.rendered = None;
            shared.epoch
        };
        self.send(Command::Flush(epoch));
    }

    /// Switch track (or volume baseline) without reopening the
    /// device. Status and rendered position are invalidated
    /// synchronously, as in [`AudioHandle::flush`].
    pub fn switch(&self, config: AudioConfig) {
        let epoch = {
            let mut shared = self.shared.lock().expect("audio shared poisoned");
            shared.epoch += 1;
            shared.status = None;
            shared.rendered = None;
            shared.epoch
        };
        self.send(Command::Switch(epoch, config));
    }

    /// Apply volume/mute (ramped in the pipeline).
    pub fn set_volume(&self, volume: f32, muted: bool) {
        self.send(Command::SetVolume { volume, muted });
    }

    /// Current typed status for the HUD snapshot.
    pub fn status(&self) -> Option<AudioStatus> {
        self.shared
            .lock()
            .expect("audio shared poisoned")
            .status
            .as_ref()
            .map(|(_, status)| status.clone())
    }

    /// Rendered media position, once frames have rendered. The
    /// engine feeds this to `player.observe_audio`.
    pub fn rendered_pts(&self) -> Option<Timestamp> {
        self.shared
            .lock()
            .expect("audio shared poisoned")
            .rendered
            .map(|(_, pts)| pts)
    }

    /// Stop the thread and join it. Bounded by one device write
    /// (period-scale waits in every backend).
    pub fn stop(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = self.commands.send(Command::Stop);
            let _ = join.join();
        }
    }
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Thread {
    deps: AudioDeps,
    epoch: Instant,
    shared: Arc<Mutex<Shared>>,
    config: AudioConfig,
    pipeline: Option<AudioPipeline<Box<dyn AudioOutput>>>,
    decoder: Option<Box<dyn PacketDecoder>>,
    queue: VecDeque<AudioPacket>,
    queue_bytes: usize,
    playing: bool,
    failed: bool,
    /// Shared-state epoch this thread is acting under; updated
    /// by Flush/Switch commands. (`epoch` above is the
    /// monotonic origin.)
    shared_epoch: u64,
    anchored: bool,
    expected_pts: Option<Timestamp>,
    consecutive_errors: u32,
    next_deadline: Instant,
}

impl Thread {
    fn now(&self) -> MonotonicInstant {
        MonotonicInstant::from_nanos(
            i64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(i64::MAX),
        )
    }

    fn publish(&self, status: Option<AudioStatus>, rendered: Option<Timestamp>) {
        let mut shared = self.shared.lock().expect("audio shared poisoned");
        if shared.epoch != self.shared_epoch {
            // Superseded by a flush/switch still in flight.
            return;
        }
        if let Some(status) = status {
            shared.status = Some((self.shared_epoch, status));
        }
        shared.rendered = rendered.map(|pts| (self.shared_epoch, pts));
    }

    fn publish_status(&self, status: AudioStatus) {
        let mut shared = self.shared.lock().expect("audio shared poisoned");
        if shared.epoch == self.shared_epoch {
            shared.status = Some((self.shared_epoch, status));
        }
    }

    fn fail(&mut self, notice: AudioNotice) {
        self.failed = true;
        self.publish(Some(AudioStatus::Unavailable(notice)), None);
    }

    /// Open decoder then output (in that order, so a decoder
    /// refusal never holds a device). Success publishes Playing;
    /// failure publishes the typed notice and the thread waits
    /// for Switch/Resume/Stop.
    fn open(&mut self) {
        if self.failed {
            // Reopening after a failure (resume/switch retry):
            // the old output is the suspect, drop it so a fresh
            // device is negotiated below.
            self.pipeline = None;
        }
        self.failed = false;
        self.decoder = None;
        let Some(codec) = self.config.selected.codec else {
            self.publish_status(AudioStatus::Unavailable(AudioNotice::UnsupportedCodec {
                codec_id: self.config.selected.track.codec_id.clone(),
            }));
            return;
        };
        match (self.deps.make_decoder)(&self.config.selected) {
            Ok(decoder) => self.decoder = Some(decoder),
            Err(notice) => {
                self.fail(notice);
                return;
            }
        }
        if self.pipeline.is_none() {
            match (self.deps.open_output)() {
                Ok(output) => {
                    let mut pipeline = AudioPipeline::new(
                        output,
                        PipelineConfig {
                            ring_frames: RING_FRAMES,
                            period_frames: PERIOD_FRAMES,
                            drift_correction: true,
                        },
                        Timestamp::ZERO,
                        self.now(),
                    );
                    pipeline
                        .volume_mut()
                        .set_gain_immediate(self.config.volume, self.config.muted);
                    self.pipeline = Some(pipeline);
                }
                Err(notice) => {
                    self.decoder = None;
                    self.fail(notice);
                    return;
                }
            }
        }
        let backend = self
            .pipeline
            .as_ref()
            .expect("pipeline just opened")
            .output()
            .backend();
        self.publish_status(AudioStatus::Playing {
            track: self.config.selected.track.number,
            codec,
            backend,
        });
    }

    fn run(&mut self, commands: &Receiver<Command>) {
        'run: loop {
            if self.playing && !self.failed && self.decoder.is_some() {
                // Drain pending commands first so pause/seek/stop
                // are never stuck behind a period of rendering.
                loop {
                    match commands.try_recv() {
                        Ok(command) => {
                            if !self.handle(command) {
                                return;
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    }
                }
                if !self.playing || self.failed || self.decoder.is_none() {
                    continue;
                }
                // Pace to the period deadline before pumping.
                // Commands arriving during the wait are handled
                // (packets queue, pause/seek/stop act at once)
                // but never pull the next period early: the
                // engine sends packets every tick, and pumping
                // on packet arrival would render faster than
                // real time until the ring ran dry.
                while Instant::now() < self.next_deadline {
                    let remaining = self.next_deadline - Instant::now();
                    match commands.recv_timeout(remaining) {
                        Ok(command) => {
                            if !self.handle(command) {
                                return;
                            }
                            if !self.playing || self.failed || self.decoder.is_none() {
                                continue 'run;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                self.decode_ahead();
                if self.failed {
                    continue;
                }
                self.pump_period();
                if self.failed {
                    continue;
                }
                // Next period one period after this deadline; a
                // blocking device write already consumed most
                // of it. Behind by more than a period (scheduling
                // hiccup): re-base instead of bursting.
                self.next_deadline += self.period_duration();
                let now = Instant::now();
                if self.next_deadline <= now {
                    self.next_deadline = now + self.period_duration();
                }
            } else {
                // Paused, buffering, failed, or no decoder: block
                // until a command. Zero CPU, zero wakeups.
                match commands.recv() {
                    Ok(command) => {
                        if !self.handle(command) {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        }
    }

    fn period_duration(&self) -> Duration {
        let rate = self
            .pipeline
            .as_ref()
            .map(|pipeline| pipeline.output_format().sample_rate())
            .unwrap_or(48_000);
        Duration::from_nanos(PERIOD_FRAMES as u64 * 1_000_000_000 / u64::from(rate.max(1)))
    }

    /// Returns false when the thread should exit.
    fn handle(&mut self, command: Command) -> bool {
        match command {
            Command::Packets(packets) => {
                if self.decoder.is_some() && !self.failed {
                    for packet in packets {
                        self.queue_bytes += packet.data.len();
                        self.queue.push_back(packet);
                    }
                    while self.queue_bytes > MAX_QUEUE_BYTES {
                        match self.queue.pop_front() {
                            Some(dropped) => self.queue_bytes -= dropped.data.len(),
                            None => break,
                        }
                    }
                }
            }
            Command::Pause => self.playing = false,
            Command::Resume => {
                if self.failed {
                    // One retry per resume: device replugged,
                    // daemon started, provisioned FFmpeg landed.
                    self.pipeline = None;
                    self.open();
                }
                if !self.playing {
                    self.playing = true;
                    self.next_deadline = Instant::now();
                    if self.anchored {
                        // The pause gap is not drift.
                        let now = self.now();
                        if let Some(pipeline) = &mut self.pipeline {
                            pipeline.resume(now);
                        }
                    }
                }
            }
            Command::Flush(epoch) => {
                self.shared_epoch = epoch;
                self.flush();
            }
            Command::Switch(epoch, config) => {
                self.shared_epoch = epoch;
                self.config = config;
                self.flush();
                self.open();
                if let Some(pipeline) = &mut self.pipeline {
                    pipeline
                        .volume_mut()
                        .set_gain_immediate(self.config.volume, self.config.muted);
                }
            }
            Command::SetVolume { volume, muted } => {
                self.config.volume = volume;
                self.config.muted = muted;
                if let Some(pipeline) = &mut self.pipeline {
                    pipeline.volume_mut().set_gain(volume);
                    pipeline.volume_mut().set_muted(muted);
                }
            }
            Command::Stop => return false,
        }
        true
    }

    fn flush(&mut self) {
        self.queue.clear();
        self.queue_bytes = 0;
        self.anchored = false;
        self.expected_pts = None;
        self.consecutive_errors = 0;
        if let Some(decoder) = &mut self.decoder {
            decoder.flush();
        }
        let now = self.now();
        if let Some(pipeline) = &mut self.pipeline {
            // Clear the ring now (reanchor), not at the next
            // packet: old-position PCM must not render while
            // waiting for post-seek packets. The next packet
            // re-anchors at its exact pts.
            pipeline.reanchor(Timestamp::ZERO, now);
            if let Err(error) = pipeline.flush_output() {
                self.fail(AudioNotice::OutputFailed {
                    message: error.to_string(),
                });
                return;
            }
        }
        self.publish(None, None);
    }

    fn decode_ahead(&mut self) {
        loop {
            let ring_full = self
                .pipeline
                .as_ref()
                .is_none_or(|pipeline| pipeline.buffered_frames() + PERIOD_FRAMES > RING_FRAMES);
            if ring_full || self.decoder.is_none() {
                return;
            }
            let Some(packet) = self.queue.pop_front() else {
                return;
            };
            self.queue_bytes -= packet.data.len();
            let now = self.now();
            let mut failure: Option<AudioNotice> = None;
            {
                let pipeline = self.pipeline.as_mut().expect("checked above");
                let decoder = self.decoder.as_mut().expect("checked above");
                if !self.anchored {
                    // First packet after open/seek/switch anchors
                    // the master clock exactly at its pts.
                    pipeline.reanchor(packet.pts, now);
                    self.anchored = true;
                    self.expected_pts = None;
                } else if let Some(expected) = self.expected_pts
                    && (packet.pts - expected).abs() > DISCONTINUITY
                {
                    decoder.flush();
                    match pipeline.flush_output() {
                        Ok(()) => {
                            pipeline.reanchor(packet.pts, now);
                            self.expected_pts = None;
                        }
                        Err(error) => {
                            failure = Some(AudioNotice::OutputFailed {
                                message: error.to_string(),
                            });
                        }
                    }
                }
                if failure.is_none() {
                    match decoder.decode(&packet, pipeline) {
                        Ok(queued) => {
                            self.consecutive_errors = 0;
                            let rate = pipeline.output_format().sample_rate().max(1);
                            let decoded = TimeDelta::from_nanos(
                                queued as i64 * 1_000_000_000 / i64::from(rate),
                            );
                            self.expected_pts =
                                Some(packet.pts + packet.duration.unwrap_or(decoded));
                        }
                        Err(error) => {
                            self.consecutive_errors += 1;
                            decoder.flush();
                            self.expected_pts = None;
                            if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                                failure = Some(AudioNotice::DecodeFailed {
                                    message: error.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            if let Some(notice) = failure {
                self.fail(notice);
                return;
            }
        }
    }

    fn pump_period(&mut self) {
        let now = self.now();
        let anchored = self.anchored;
        let result = match &mut self.pipeline {
            Some(pipeline) => match pipeline.pump_frames(now, PERIOD_FRAMES) {
                Ok(_) if anchored && pipeline.clock().frames_written() > 0 => {
                    Ok(Some(pipeline.rendered_pts()))
                }
                Ok(_) => Ok(None),
                Err(error) => Err(error),
            },
            None => Ok(None),
        };
        match result {
            Ok(Some(rendered)) => self.publish(None, Some(rendered)),
            Ok(None) => {}
            Err(error) => self.fail(AudioNotice::OutputFailed {
                message: error.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use telaneutra_audio::{PcmBuffer, sine_tone};
    use telaneutra_player::{Generation, TrackSummary};

    /// Decoder fake: every packet becomes 20 ms of 440 Hz tone at
    /// the pipeline's output format, regardless of payload.
    struct ToneDecoder;
    impl PacketDecoder for ToneDecoder {
        fn decode(
            &mut self,
            packet: &AudioPacket,
            pipeline: &mut AudioPipeline<Box<dyn AudioOutput>>,
        ) -> Result<usize, AudioError> {
            let format = pipeline.output_format();
            let frames = format.sample_rate() as usize / 50;
            let tone = sine_tone(format, 440.0, frames, 0.5);
            let buffer = PcmBuffer::new(format, tone.samples, Some(packet.pts));
            Ok(pipeline.push_pcm(&buffer).frames_queued)
        }
        fn flush(&mut self) {}
    }

    /// Capturing output fake, inspectable after the thread stops.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<f32>>>);
    impl AudioOutput for Capture {
        fn backend(&self) -> Backend {
            Backend::Null
        }
        fn format(&self) -> StreamFormat {
            StreamFormat::stereo_48k()
        }
        fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
            self.0.lock().unwrap().extend_from_slice(samples);
            Ok(samples.len() / 2)
        }
        fn latency_frames(&self) -> u64 {
            0
        }
        fn written_frames(&self) -> u64 {
            (self.0.lock().unwrap().len() / 2) as u64
        }
    }

    fn config(codec_id: &str, codec: Option<AudioCodec>) -> AudioConfig {
        AudioConfig {
            selected: SelectedAudio {
                track: TrackSummary {
                    number: 2,
                    codec_id: codec_id.into(),
                    language: Some("por".into()),
                    name: None,
                    enabled: true,
                    default: true,
                    forced: false,
                    sample_rate: Some(48_000),
                    channels: Some(2),
                },
                codec,
                codec_private: None,
            },
            volume: 1.0,
            muted: false,
        }
    }

    fn packet(pts_ms: i64) -> AudioPacket {
        AudioPacket {
            track: 2,
            pts: Timestamp::from_millis(pts_ms),
            duration: Some(TimeDelta::from_millis(20)),
            generation: Generation::ZERO,
            data: vec![0u8; 100],
        }
    }

    fn deps(capture: Capture) -> AudioDeps {
        AudioDeps {
            make_decoder: Box::new(|_| Ok(Box::new(ToneDecoder) as Box<dyn PacketDecoder>)),
            open_output: Box::new(move || Ok(Box::new(capture.clone()) as Box<dyn AudioOutput>)),
        }
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn renders_only_while_playing_and_reports_position() {
        let capture = Capture::default();
        let mut handle = AudioHandle::spawn_with(
            config("A_AC3", Some(AudioCodec::Ac3)),
            Instant::now(),
            deps(capture.clone()),
        );
        wait_for("playing status", || {
            matches!(handle.status(), Some(AudioStatus::Playing { .. }))
        });
        // Paused (buffering): packets queue, nothing renders.
        handle.send_packets((0..10).map(|i| packet(i * 20)).collect());
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(capture.0.lock().unwrap().len(), 0);
        assert_eq!(handle.rendered_pts(), None);

        handle.resume();
        wait_for("rendered position advances", || {
            handle
                .rendered_pts()
                .is_some_and(|pts| pts >= Timestamp::from_millis(80))
        });
        assert!(!capture.0.lock().unwrap().is_empty());

        // Pause freezes rendering (device queue already drained
        // into capture by the fake; no new frames may appear).
        handle.pause();
        std::thread::sleep(Duration::from_millis(60));
        let frozen = capture.0.lock().unwrap().len();
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(capture.0.lock().unwrap().len(), frozen);

        // Mute: resumed rendering is silence.
        handle.set_volume(1.0, true);
        handle.send_packets((10..30).map(|i| packet(i * 20)).collect());
        handle.resume();
        wait_for("muted frames render", || {
            capture.0.lock().unwrap().len() > frozen + 4_800
        });
        let samples = capture.0.lock().unwrap();
        assert!(
            samples[frozen + 4_800..].iter().all(|s| *s == 0.0),
            "muted output must be silent"
        );
        drop(samples);
        handle.stop();
    }

    #[test]
    fn flush_reanchors_and_switch_reports_unsupported() {
        let capture = Capture::default();
        let mut handle = AudioHandle::spawn_with(
            config("A_EAC3", Some(AudioCodec::Eac3)),
            Instant::now(),
            deps(capture.clone()),
        );
        handle.send_packets((0..10).map(|i| packet(i * 20)).collect());
        handle.resume();
        wait_for("initial render", || handle.rendered_pts().is_some());

        // Seek: flush, then packets at 10 s re-anchor the clock.
        handle.flush();
        assert_eq!(handle.rendered_pts(), None);
        handle.send_packets((0..10).map(|i| packet(10_000 + i * 20)).collect());
        wait_for("rendered near seek target", || {
            handle
                .rendered_pts()
                .is_some_and(|pts| pts >= Timestamp::from_secs(10))
        });

        // Switch to an undecodable track: typed notice, thread
        // alive; switch back recovers.
        handle.switch(config("A_TRUEHD", None));
        wait_for("unsupported notice", || {
            matches!(
                handle.status(),
                Some(AudioStatus::Unavailable(
                    AudioNotice::UnsupportedCodec { .. }
                ))
            )
        });
        handle.switch(config("A_DTS", Some(AudioCodec::Dts)));
        wait_for("recovered status", || {
            matches!(
                handle.status(),
                Some(AudioStatus::Playing {
                    codec: AudioCodec::Dts,
                    ..
                })
            )
        });
        handle.stop();
    }

    #[test]
    fn decoder_refusal_is_typed_and_thread_still_stops() {
        let capture = Capture::default();
        let deps = AudioDeps {
            make_decoder: Box::new(|_| {
                Err(AudioNotice::DecoderUnavailable {
                    message: "GPL build refused".into(),
                })
            }),
            open_output: Box::new(move || Ok(Box::new(capture.clone()) as Box<dyn AudioOutput>)),
        };
        let mut handle =
            AudioHandle::spawn_with(config("A_AAC", Some(AudioCodec::Aac)), Instant::now(), deps);
        wait_for("unavailable status", || {
            matches!(
                handle.status(),
                Some(AudioStatus::Unavailable(
                    AudioNotice::DecoderUnavailable { .. }
                ))
            )
        });
        // Packets are discarded, rendering never starts, stop joins.
        handle.send_packets(vec![packet(0)]);
        handle.resume();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(handle.rendered_pts(), None);
        handle.stop();
    }
}
