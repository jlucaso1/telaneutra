//! Playback engine: a dedicated thread that owns the player pipeline.
//!
//! ```text
//! App (pure state) --Command::Playback--> shell --PlaybackCommand--> engine thread
//!                                                                      │
//!   torrent session (librqbit / fake) ─► TorrentReader ─┐              │
//!   HTTP range reader (URL streams) ────────────────────┼─► AnyPlayer ─┤ pump/vsync
//!   injected reader (local/test) ───────────────────────┘              │
//!        selected audio packets ─► audio thread (decode/output)       │
//!        rendered pts ◄──────────── observe_audio (master clock)      │
//!                                                                      ▼
//! shell ◄── PlaybackEvent::Frame { seq, pts, RGBA } ◄── frame_to_rgba(ticket)
//! shell ──► PlaybackCommand::PresentAck { seq } ──► complete_present (loop closed)
//! shell ◄── PlaybackEvent::Snapshot (state/position/buffered/TTFF/stalls/cue/audio)
//! ```
//!
//! Audio runs on its own thread ([`crate::audio`]) because device
//! writes block for a period; this thread only drains demuxed
//! packets into it, forwards pause/seek/volume, and feeds its
//! rendered position back as the master clock. Audio failure is a
//! typed snapshot status, never a playback failure.
//!
//! Why a thread of its own, not the worker: the worker blocks on addon
//! and account HTTP; the player must pump and answer vsync on a cadence
//! regardless. Why frames cross as RGBA: the risco texture upload lives
//! on the UI thread, conversion is CPU work that must not stall input,
//! and one frame in flight (ack-gated, mailbox-style) bounds the copy.
//! The ticket stays on this thread; the shell only acks by sequence, so
//! a seek/stop between send and ack completes as stale in the player
//! instead of crediting the new generation.
//!
//! Blocking reads are bounded, not eliminated: the torrent sparse
//! reader waits up to `read_timeout_ms` for a piece inside `pump`, and
//! HTTP reads have their own timeout. Both are set short here so a
//! starved source becomes the player's stall state (retry next pump)
//! and pause/stop commands are never stuck behind a 30 s read.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use telaneutra_core::HardwareDecoding;
use telaneutra_player::{
    AnyPlayer, AudioPolicy, BufferPolicy, DecoderFactory, FfmpegDecoderFactory, HwPolicy, Metrics,
    PlayerConfig, PlayerError, PlayerEvent, PresentTicket, PumpOutcome, StateKind, SubtitlePolicy,
    TrackSummary, VsyncOutcome,
};

use crate::audio::{AudioConfig, AudioHandle, AudioNotice, AudioStatus};
use telaneutra_source::{HttpConfig, HttpRangeReader, InfoHash, RangeReader};
use telaneutra_torrent::{
    FileSelection, TorrentHandle, TorrentInput, TorrentSession, TorrentStats,
};
use telaneutra_video::Submitted;
use telaneutra_video::color::{Cicp, MatrixCoefficients};
use telaneutra_video::convert::{ConvertError, RgbaImage, planes_to_rgba_fit_into};
use telaneutra_video::frame::FrameLease;
use telaneutra_video::present::PresentFeedback;
use telaneutra_video::time::{MonotonicInstant, TimeDelta, Timestamp};

/// How long a sent frame may wait for the shell's ack before it is
/// completed as dropped (window occluded, presenter wedged). The
/// scheduler then drops late frames by its own rules; playback never
/// deadlocks on a missing ack.
const ACK_TIMEOUT: Duration = Duration::from_millis(750);
/// Snapshot cadence while a session is open. Frames wake the shell
/// individually; snapshots only refresh the HUD numbers.
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(200);
/// Re-pump delay while work remains but nothing is due yet (filling
/// the buffer): 4 ms keeps present latency well under a 60 Hz frame
/// without busy-spinning. Idle states do not tick at all; the engine
/// sleeps until the next deadline (see `next_wait`).
const ACTIVE_TICK: Duration = Duration::from_millis(4);
/// Retry delay when the source would block (piece not arrived). The
/// sparse/HTTP read inside `pump` already waited for the data, so
/// this only paces re-checks; 4 ms polling bought nothing.
const SOURCE_RETRY: Duration = Duration::from_millis(50);
/// Snapshot cadence while paused: position/cue are frozen, only
/// torrent stats move, and identical snapshots are not emitted.
const PAUSED_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(1);
/// Sparse-reader piece wait inside one pump (see module docs).
#[allow(dead_code)]
const PIECE_WAIT_MS: u64 = 1_500;
/// Demux open probes head/tail/cues on a cold swarm: one short
/// pump timeout per piece made open fail (and tear the swarm
/// down) before the first piece could arrive on a thin swarm.
#[allow(dead_code)]
const OPEN_PIECE_WAIT_MS: u64 = 30_000;

/// One selectable stream, as the streams screen lists it and the
/// engine opens it. `Debug` never prints the URL or tracker sources:
/// both can carry tokens.
#[derive(Clone)]
pub struct StreamChoice {
    /// Clean one-line release title (never raw addon text: that
    /// carries newlines and emoji that drew over the next row).
    pub title: String,
    /// Secondary label (file name, cleaned to one line).
    pub detail: String,
    /// Parsed quality/seeders/size/codec/audio/languages/HDR/source
    /// for badges and sorting; see [`crate::stream_meta`].
    pub meta: Box<crate::stream_meta::StreamMeta>,
    /// Where the bytes come from.
    pub source: ChoiceSource,
}

/// Byte source of a [`StreamChoice`].
#[derive(Clone)]
pub enum ChoiceSource {
    /// A file inside a torrent (addon `infoHash` stream).
    Torrent {
        /// v1 info-hash, hex or base32 as the addon sent it.
        info_hash: String,
        /// Addon `fileIdx`; negative/absent picks the largest video.
        file_idx: Option<i64>,
        /// Addon `behaviorHints.filename`: disambiguates `fileIdx`
        /// numbering around padding files (see torrent selection).
        filename: Option<String>,
        /// Tracker announce URLs from the addon.
        sources: Vec<String>,
    },
    /// Direct HTTP(S) media URL (addon `url` stream).
    Url(String),
    /// An already-open reader: local files and test fixtures. The
    /// engine treats it exactly like the other sources.
    Reader(Arc<dyn RangeReader>),
}

impl StreamChoice {
    /// Short source kind for list rows: `torrent`, `url`, `local`.
    #[must_use]
    pub const fn kind_label(&self) -> &'static str {
        match self.source {
            ChoiceSource::Torrent { .. } => "torrent",
            ChoiceSource::Url(_) => "url",
            ChoiceSource::Reader(_) => "local",
        }
    }
}

impl fmt::Debug for StreamChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamChoice")
            .field("title", &self.title)
            .field("detail", &self.detail)
            .field("kind", &self.kind_label())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for ChoiceSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Torrent {
                info_hash,
                file_idx,
                filename,
                sources,
            } => f
                .debug_struct("Torrent")
                .field("info_hash", info_hash)
                .field("file_idx", file_idx)
                .field("filename", filename)
                .field("sources", &sources.len())
                .finish(),
            Self::Url(url) => write!(f, "Url(<{} bytes>)", url.len()),
            Self::Reader(reader) => write!(f, "Reader(<{} bytes>)", reader.len()),
        }
    }
}

/// Convert one addon stream into a choice. `None` for shapes this
/// client cannot play inline (YouTube ids, external-only streams);
/// the caller counts those as a note instead of listing dead rows.
#[must_use]
pub fn choice_from_addon_stream(
    stream: &telaneutra_addon::Stream,
    addon_name: &str,
) -> Option<StreamChoice> {
    let source =
        if let Some(info_hash) = stream.info_hash.as_deref().filter(|h| !h.trim().is_empty()) {
            ChoiceSource::Torrent {
                info_hash: info_hash.trim().to_owned(),
                file_idx: stream.file_idx,
                filename: stream.behavior_hints.filename.clone(),
                sources: stream.sources.clone(),
            }
        } else {
            let url = stream.url.as_deref().filter(|u| !u.trim().is_empty())?;
            ChoiceSource::Url(url.trim().to_owned())
        };
    let subtitle_langs: Vec<Option<String>> = stream
        .subtitles
        .iter()
        .map(|sub| sub.lang.clone())
        .collect();
    let input = crate::stream_meta::MetaInput {
        name: stream.name.as_deref(),
        title: stream.title.as_deref(),
        description: stream.description.as_deref(),
        filename: stream.behavior_hints.filename.as_deref(),
        video_size: stream.behavior_hints.video_size,
        addon_name,
        subtitle_langs: &subtitle_langs,
    };
    let title = crate::stream_meta::display_title(&input);
    let detail = stream
        .behavior_hints
        .filename
        .as_deref()
        .map(crate::stream_meta::clean_line)
        .filter(|name| !name.is_empty() && *name != title)
        .unwrap_or_default();
    Some(StreamChoice {
        title,
        detail,
        meta: Box::new(crate::stream_meta::parse(&input)),
        source,
    })
}

/// Sort choices for display: best quality, then healthiest swarm,
/// then HDR, then smaller file. Stable, so equal keys keep the
/// order addons returned (their own ranking is the tiebreak).
pub fn sort_choices(choices: &mut [StreamChoice]) {
    choices.sort_by_key(|choice| std::cmp::Reverse(choice.meta.sort_key()));
}

/// Synthetic example choices for the headless screenshot harness.
/// Feature-gated out of shipped binaries: production code carries
/// no addon, provider or content data.
#[cfg(feature = "preview")]
#[doc(hidden)]
#[must_use]
pub fn preview_choices() -> Vec<StreamChoice> {
    let raw = [
        (
            "Example Addon\n1080p",
            "Example.Movie.2024.1080p.WEB-DL.DDP5.1.Atmos.H.264-GROUP.mkv",
            "👤 1.240 💾 8.4 GB ⚙️ Example Addon",
        ),
        (
            "Example Addon\n4K HDR",
            "Example.Movie.2024.2160p.WEB-DL.DV.HDR10+.HEVC.DTS-HD.MA.5.1.mkv",
            "👤 386 💾 24.7 GB ⚙️ Example Addon",
        ),
        (
            "Example Addon\n720p",
            "Example.Movie.2024.720p.WEBRip.x264.Dublado.AAC.mkv",
            "👤 92 💾 1.9 GB ⚙️ Example Addon",
        ),
        (
            "Example Dub\n1080p",
            "Example Movie (2024) 1080p Dual Audio PT-BR EN Legendado.mkv",
            "👤 517 💾 6.1 GB ⚙️ Example Dub",
        ),
        (
            "Example Addon\n480p",
            "Example.Movie.2024.480p.HDRip.XviD.AC3.mkv",
            "👤 41 💾 820 MB ⚙️ Example Addon",
        ),
    ];
    raw.into_iter()
        .map(|(name, filename, meta)| {
            let stream = telaneutra_addon::Stream {
                name: Some(name.to_owned()),
                title: Some(format!("{filename}\n{meta}")),
                description: None,
                url: None,
                yt_id: None,
                info_hash: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
                file_idx: None,
                sources: Vec::new(),
                subtitles: Vec::new(),
                behavior_hints: telaneutra_addon::StreamBehaviorHints {
                    filename: Some(filename.to_owned()),
                    ..Default::default()
                },
            };
            choice_from_addon_stream(&stream, "Example Addon").expect("preview stream is playable")
        })
        .collect()
}

/// Synthetic detail header for the headless screenshot harness.
#[cfg(feature = "preview")]
#[doc(hidden)]
#[must_use]
pub fn preview_detail() -> crate::app::WorkDetail {
    crate::app::WorkDetail {
        title: "Example Movie".to_owned(),
        release_info: Some("2024".to_owned()),
        runtime: Some("2h 46min".to_owned()),
        rating: Some(8.6),
        genres: vec![
            "Science fiction".to_owned(),
            "Adventure".to_owned(),
            "Drama".to_owned(),
        ],
        cast: vec![
            "Example Actor".to_owned(),
            "Example Actress".to_owned(),
            "Example Supporting Actor".to_owned(),
            "Example Supporting Actress".to_owned(),
        ],
        director: vec!["Example Director".to_owned()],
        summary: Some(
            "An example summary for the headless screenshot harness, long enough to wrap over several lines in the detail header."
                .to_owned(),
        ),
        background: None,
        logo: None,
        poster: None,
    }
}

/// Playback preferences snapshot taken when a stream is opened, so a
/// settings change mid-stream never reconfigures a live player.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenOptions {
    /// Show subtitles by default.
    pub subtitles_enabled: bool,
    /// Preferred subtitle language tag, when known.
    pub subtitle_language: Option<String>,
    /// Preferred audio language tag, when known. A decodable
    /// track in this language beats the container default; an
    /// undecodable one does not (audible beats silent).
    pub audio_language: Option<String>,
    /// Output volume, 0.0..=1.0, from preferences.
    pub volume: f32,
    /// Hardware decoding preference.
    pub hardware: HardwareDecoding,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            subtitles_enabled: true,
            subtitle_language: None,
            audio_language: None,
            volume: 1.0,
            hardware: HardwareDecoding::Auto,
        }
    }
}

/// Commands for the engine thread. The shell routes
/// [`crate::app::Command::Playback`] here; everything else goes to the
/// worker.
pub enum PlaybackCommand {
    /// Open a stream (stops any current session first).
    Open {
        /// Stream to play.
        choice: StreamChoice,
        /// Preferences in effect at selection time.
        options: OpenOptions,
    },
    /// Pause if playing, resume if paused, no-op otherwise.
    TogglePause,
    /// Pause (no-op unless playing).
    Pause,
    /// Resume (no-op unless paused).
    Play,
    /// Seek relative to the playhead, clamped to the stream.
    SeekBy {
        /// Signed offset, e.g. -10 s / +10 s.
        delta: TimeDelta,
    },
    /// Seek to an absolute media position.
    SeekTo {
        /// Target position.
        position: Timestamp,
    },
    /// Cycle subtitle selection: off -> each track -> off.
    CycleSubtitle,
    /// Cycle audio selection: each track -> off -> first track.
    CycleAudio,
    /// Set output volume/mute for the live session.
    SetVolume {
        /// User gain, 0.0..=1.0.
        volume: f32,
        /// Mute engaged.
        muted: bool,
    },
    /// Stop and close the session. No event follows; the app already
    /// knows it asked.
    Stop,
    /// Display size in buffer pixels: frames convert downscaled to
    /// fit it, never larger than the source. `[0, 0]` is unknown
    /// (full-size conversion).
    SetDisplaySize {
        /// Window buffer width/height in pixels.
        size: [u32; 2],
    },
    /// The shell presented (or failed to present) frame `seq`.
    PresentAck {
        /// Sequence from [`FrameMsg::seq`].
        seq: u64,
        /// True when the frame reached the display.
        presented: bool,
        /// The frame's RGBA buffer, returned for reuse as the next
        /// conversion target (empty when the shell dropped it).
        recycle: Vec<u8>,
    },
}

impl fmt::Debug for PlaybackCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { choice, options } => f
                .debug_struct("Open")
                .field("choice", choice)
                .field("options", options)
                .finish(),
            Self::TogglePause => f.write_str("TogglePause"),
            Self::Pause => f.write_str("Pause"),
            Self::Play => f.write_str("Play"),
            Self::SeekBy { delta } => f.debug_struct("SeekBy").field("delta", delta).finish(),
            Self::SeekTo { position } => f
                .debug_struct("SeekTo")
                .field("position", position)
                .finish(),
            Self::CycleSubtitle => f.write_str("CycleSubtitle"),
            Self::CycleAudio => f.write_str("CycleAudio"),
            Self::SetVolume { volume, muted } => f
                .debug_struct("SetVolume")
                .field("volume", volume)
                .field("muted", muted)
                .finish(),
            Self::Stop => f.write_str("Stop"),
            Self::SetDisplaySize { size } => f
                .debug_struct("SetDisplaySize")
                .field("size", size)
                .finish(),
            Self::PresentAck {
                seq,
                presented,
                recycle,
            } => f
                .debug_struct("PresentAck")
                .field("seq", seq)
                .field("presented", presented)
                .field("recycle_bytes", &recycle.len())
                .finish(),
        }
    }
}

/// One converted frame for the shell to upload and draw.
#[derive(Debug)]
pub struct FrameMsg {
    /// Monotonic sequence; ack it with
    /// [`PlaybackCommand::PresentAck`].
    pub seq: u64,
    /// Media time of the frame.
    pub pts: Timestamp,
    /// RGBA8 pixels, ready for a risco texture.
    pub image: RgbaImage,
}

/// HUD state, refreshed on [`SNAPSHOT_INTERVAL`] and on transitions.
/// Equality is the wake gate: an unchanged snapshot is never
/// re-emitted, so a paused/starved session cannot redraw the shell.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// Stream title.
    pub title: String,
    /// Player state (buffering/playing/paused/seeking).
    pub state: StateKind,
    /// Playhead position.
    pub position: Timestamp,
    /// Stream duration, when the container signals it.
    pub duration: Option<Timestamp>,
    /// Media buffered ahead of the playhead.
    pub buffered: TimeDelta,
    /// Player counters: TTFF, stalls, presented/dropped, backend.
    pub metrics: Metrics,
    /// Subtitle cue on screen now, when one is active.
    pub cue: Option<String>,
    /// Selected subtitle track number, when any.
    pub subtitle_track: Option<u64>,
    /// Audio state: playing (track/codec/backend) or the typed
    /// reason it is not. `None` = no audio track / audio off.
    pub audio: Option<AudioStatus>,
    /// Selected audio track number, when any.
    pub audio_track: Option<u64>,
    /// Audio tracks the container offers (shared like subtitles).
    pub audio_tracks: Arc<[TrackSummary]>,
    /// Subtitle tracks the container offers. Shared, not cloned per
    /// snapshot: the list never changes within a session.
    pub subtitle_tracks: Arc<[TrackSummary]>,
    /// Torrent swarm stats, for torrent sources.
    pub torrent: Option<TorrentStats>,
    /// Last notable player event, human-readable (hw fallback, stall
    /// ended, seek latency). Sticky until the next one.
    pub notice: Option<String>,
    /// Frames dropped because CPU conversion refused them (protected
    /// frames, unsupported matrix). Counted, never silent.
    pub convert_errors: u64,
}

/// Events from the engine thread to the shell.
#[derive(Debug)]
pub enum PlaybackEvent {
    /// Draw this frame, then ack it.
    Frame(FrameMsg),
    /// Refresh the HUD.
    Snapshot(Box<Snapshot>),
    /// Stream ended on its own; the session is closed.
    Ended {
        /// Title that ended.
        title: String,
    },
    /// Open or playback failed; the session is closed. The message is
    /// safe to show (no URLs, no tokens).
    Failed {
        /// Failure message.
        message: String,
    },
}

/// Where the torrent cache lives. The shell resolves platform dirs.
#[derive(Debug, Clone)]
pub struct PlaybackConfig {
    /// Directory the torrent engine downloads into.
    pub cache_dir: PathBuf,
    /// Cache cap from preferences, when set.
    pub max_cache_bytes: Option<u64>,
}

/// Injectable engine dependencies: the test seam. Production uses
/// [`spawn`]; tests inject a fake torrent session and/or decoder
/// factory while keeping the real thread, player and present loop.
pub struct EngineDeps<F: DecoderFactory> {
    /// Torrent session to open torrent choices through, when the
    /// caller provides one (fake in tests). `None` = create the real
    /// engine lazily, or fail typed when it was not compiled in.
    pub torrent: Option<Arc<dyn TorrentSession>>,
    /// Builds the decoder factory on first open (FFmpeg load in
    /// production). Called again on the next open after a failure.
    pub make_decoder: Box<dyn FnMut() -> Result<F, String> + Send>,
    /// Spawns the audio thread for a selected, decodable track.
    /// Production opens the real device; tests inject a null
    /// output. Never called for streams without decodable audio.
    pub make_audio: Box<dyn FnMut(AudioConfig, Instant) -> AudioHandle + Send>,
}

/// Spawn the production engine: librqbit torrent session (feature
/// `torrent-engine`) and dynamically loaded FFmpeg decode. Dropping
/// the command sender ends the thread. `wake` runs after every event
/// is queued, like the worker's.
pub fn spawn(
    config: PlaybackConfig,
    wake: impl Fn() + Send + Sync + 'static,
) -> (Sender<PlaybackCommand>, Receiver<PlaybackEvent>) {
    spawn_with(
        config,
        wake,
        EngineDeps {
            torrent: None,
            make_decoder: Box::new(|| {
                FfmpegDecoderFactory::load().map_err(|e| format!("FFmpeg unavailable: {e}"))
            }),
            make_audio: Box::new(AudioHandle::spawn),
        },
    )
}

/// Spawn the engine with injected dependencies (tests).
pub fn spawn_with<F: DecoderFactory + Send + 'static>(
    config: PlaybackConfig,
    wake: impl Fn() + Send + Sync + 'static,
    deps: EngineDeps<F>,
) -> (Sender<PlaybackCommand>, Receiver<PlaybackEvent>)
where
    F::Decoder: Send,
{
    let (command_tx, command_rx) = channel::<PlaybackCommand>();
    let (event_tx, event_rx) = channel::<PlaybackEvent>();
    std::thread::Builder::new()
        .name("telaneutra-playback".to_owned())
        .spawn(move || {
            let mut engine = Engine {
                config,
                deps,
                torrent_session: None,
                session: None,
                epoch: Instant::now(),
                seq: 0,
                events: event_tx,
                wake: Arc::new(wake),
                wait: None,
                spare_rgba: Vec::new(),
                display_size: [0, 0],
            };
            engine.run(&command_rx);
        })
        .expect("spawn playback thread");
    (command_tx, event_rx)
}

/// Reader plus the torrent handle keeping its swarm alive, when the
/// source is a torrent.
type OpenedReader = (
    Arc<dyn RangeReader>,
    Option<Arc<dyn TorrentHandle>>,
    Option<telaneutra_torrent::TorrentReader>,
);

/// One failed open attempt. `corrupt` names the torrent whose
/// cached piece failed hash verification, when that is why the
/// open failed: the caller purges it and retries once.
struct OpenFailure {
    message: String,
    corrupt: Option<InfoHash>,
}

impl OpenFailure {
    fn message(message: String) -> Self {
        Self {
            message,
            corrupt: None,
        }
    }
}

struct Session<F: DecoderFactory> {
    player: AnyPlayer<F, Arc<dyn RangeReader>>,
    handle: Option<Arc<dyn TorrentHandle>>,
    title: String,
    duration: Option<Timestamp>,
    subtitle_tracks: Arc<[TrackSummary]>,
    audio_tracks: Arc<[TrackSummary]>,
    /// Audio thread, when a decodable track is selected. `None`
    /// for no-audio streams (zero cost) and undecodable selections
    /// (status override below carries the typed reason).
    audio: Option<AudioHandle>,
    /// Typed audio status when there is no thread to ask.
    audio_status: Option<AudioStatus>,
    /// Volume/mute in effect, kept for track switches/respawns.
    volume: f32,
    muted: bool,
    /// Last audio notice shown, so a persistent failure notifies
    /// once instead of overwriting every later notice.
    last_audio_notice: Option<String>,
    pending: Option<Pending>,
    notice: Option<String>,
    convert_errors: u64,
    last_snapshot: Instant,
    last_state: StateKind,
    /// Last snapshot actually emitted, for dirty-checking paused
    /// refreshes (identical HUD state must not wake the shell).
    last_sent: Option<Snapshot>,
}

struct Pending {
    seq: u64,
    ticket: PresentTicket,
    sent_at: Instant,
}

struct Engine<F: DecoderFactory> {
    config: PlaybackConfig,
    deps: EngineDeps<F>,
    torrent_session: Option<Arc<dyn TorrentSession>>,
    session: Option<Session<F>>,
    epoch: Instant,
    seq: u64,
    events: Sender<PlaybackEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// How long the command wait may block, from the last tick's
    /// deadlines. `None` blocks until a command arrives.
    wait: Option<Duration>,
    /// Recycled RGBA conversion buffer (see `PresentAck::recycle`).
    spare_rgba: Vec<u8>,
    /// Window buffer size for downscaled conversion.
    display_size: [u32; 2],
}

impl<F: DecoderFactory> Engine<F> {
    fn now(&self) -> MonotonicInstant {
        MonotonicInstant::from_nanos(
            i64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(i64::MAX),
        )
    }

    fn emit(&self, event: PlaybackEvent) {
        if self.events.send(event).is_ok() {
            (self.wake)();
        }
    }

    fn run(&mut self, commands: &Receiver<PlaybackCommand>) {
        loop {
            // Sleep until the next deadline the last tick computed
            // (frame pts, ack timeout, snapshot, source retry), or
            // block outright when nothing is due: paused with a full
            // buffer and no torrent stats to refresh wakes zero
            // times per second, not 250.
            let received = match self.wait {
                Some(wait) => commands.recv_timeout(wait),
                None => commands
                    .recv()
                    .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(command) => {
                    if !self.handle(command) {
                        return;
                    }
                    while let Ok(command) = commands.try_recv() {
                        if !self.handle(command) {
                            return;
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
            self.tick();
        }
    }

    /// Returns false when the engine should exit (never today; the
    /// channel closing is the exit, this keeps the shape honest).
    fn handle(&mut self, command: PlaybackCommand) -> bool {
        match command {
            PlaybackCommand::Open { choice, options } => self.open(choice, &options),
            PlaybackCommand::TogglePause => {
                let now = self.now();
                if let Some(session) = &mut self.session {
                    match session.player.state() {
                        StateKind::Playing => {
                            let _ = session.player.pause(now);
                        }
                        StateKind::Paused => {
                            let _ = session.player.play(now);
                        }
                        _ => {}
                    }
                }
                self.snapshot(true);
            }
            PlaybackCommand::Pause => {
                let now = self.now();
                if let Some(session) = &mut self.session {
                    let _ = session.player.pause(now);
                }
                self.snapshot(true);
            }
            PlaybackCommand::Play => {
                let now = self.now();
                if let Some(session) = &mut self.session {
                    let _ = session.player.play(now);
                }
                self.snapshot(true);
            }
            PlaybackCommand::SeekBy { delta } => {
                let now = self.now();
                if let Some(session) = &mut self.session {
                    let target =
                        clamp_seek(session.player.position_at(now) + delta, session.duration);
                    Self::seek(session, target, now);
                }
                self.snapshot(true);
            }
            PlaybackCommand::SeekTo { position } => {
                let now = self.now();
                if let Some(session) = &mut self.session {
                    let target = clamp_seek(position, session.duration);
                    Self::seek(session, target, now);
                }
                self.snapshot(true);
            }
            PlaybackCommand::CycleSubtitle => {
                if let Some(session) = &mut self.session {
                    let next =
                        next_track(session.player.selected_subtitle(), &session.subtitle_tracks);
                    match session.player.select_subtitle(next) {
                        Ok(()) => {
                            session.notice = Some(match next {
                                Some(track) => format!("Subtitles: track {track}"),
                                None => "Subtitles off".to_owned(),
                            });
                        }
                        Err(error) => session.notice = Some(format!("Subtitles: {error}")),
                    }
                }
                self.snapshot(true);
            }
            PlaybackCommand::CycleAudio => {
                let now = self.now();
                self.cycle_audio(now);
                self.snapshot(true);
            }
            PlaybackCommand::SetVolume { volume, muted } => {
                if let Some(session) = &mut self.session {
                    session.volume = volume.clamp(0.0, 1.0);
                    session.muted = muted;
                    if let Some(audio) = &session.audio {
                        audio.set_volume(session.volume, muted);
                    }
                    session.notice = Some(if muted {
                        "Muted".to_owned()
                    } else {
                        format!("Volume {}%", (session.volume * 100.0).round() as i32)
                    });
                }
                self.snapshot(true);
            }
            PlaybackCommand::Stop => self.end_session(),
            PlaybackCommand::SetDisplaySize { size } => {
                self.display_size = size;
            }
            PlaybackCommand::PresentAck {
                seq,
                presented,
                recycle,
            } => {
                // A late ack after stop must not resurrect the
                // full-frame buffer `end_session` just released.
                if self.session.is_some() && recycle.capacity() > self.spare_rgba.capacity() {
                    self.spare_rgba = recycle;
                }
                let now = self.now();
                if let Some(session) = &mut self.session
                    && session.pending.as_ref().is_some_and(|p| p.seq == seq)
                    && let Some(pending) = session.pending.take()
                {
                    // Fence was signaled right after conversion: the
                    // shell owns the RGBA copy, not the lease planes.
                    let feedback = if presented {
                        PresentFeedback::presented(pending.ticket.pts(), seq)
                    } else {
                        PresentFeedback::dropped()
                    };
                    let _ = session
                        .player
                        .complete_present(pending.ticket, feedback, now);
                }
            }
        }
        true
    }

    fn seek(session: &mut Session<F>, target: Timestamp, now: MonotonicInstant) {
        // Unblock the present loop first: the pending frame belongs to
        // the pre-seek generation and completing it after the seek
        // would only count as stale while delaying the first
        // post-seek frame behind the ack timeout.
        if let Some(pending) = session.pending.take() {
            let _ =
                session
                    .player
                    .complete_present(pending.ticket, PresentFeedback::dropped(), now);
        }
        if let Err(error) = session.player.seek(target, now) {
            session.notice = Some(format!("Seek failed: {error}"));
        } else if let Some(audio) = &session.audio {
            // Discard queued/ring/device audio of the old
            // position; post-seek packets re-anchor the clock.
            // Channel order puts Flush before the packets the
            // next tick drains.
            audio.flush();
        }
    }

    /// Cycle audio track selection and rewire the audio thread
    /// to match: switch in place when a thread exists, spawn
    /// when the new track is the first decodable one, stop when
    /// audio turns off. An undecodable track keeps the thread
    /// (it publishes the typed notice) or, without one, records
    /// the status override.
    fn cycle_audio(&mut self, now: MonotonicInstant) {
        let Some(session) = &mut self.session else {
            return;
        };
        if session.audio_tracks.is_empty() {
            session.notice = Some("No audio tracks".to_owned());
            return;
        }
        let current = session.player.selected_audio().map(|a| a.track.number);
        let next = next_track(current, &session.audio_tracks);
        if let Err(error) = session.player.select_audio(next, now) {
            session.notice = Some(format!("Audio: {error}"));
            return;
        }
        let selected = session.player.selected_audio().cloned();
        match selected {
            Some(selected) if selected.codec.is_some() => {
                let config = AudioConfig {
                    selected: selected.clone(),
                    volume: session.volume,
                    muted: session.muted,
                };
                match &session.audio {
                    Some(audio) => audio.switch(config),
                    None => {
                        session.audio = Some((self.deps.make_audio)(config, self.epoch));
                    }
                }
                session.audio_status = None;
                // If playback is already running, the switched
                // thread must render immediately, not wait for
                // the next state transition.
                if session.player.state() == StateKind::Playing
                    && let Some(audio) = &session.audio
                {
                    audio.resume();
                }
                session.notice = Some(format!(
                    "Audio: track {} ({}{})",
                    selected.track.number,
                    selected.codec.map(|codec| codec.name()).unwrap_or_default(),
                    selected
                        .track
                        .language
                        .as_deref()
                        .map(|language| format!(", {language}"))
                        .unwrap_or_default()
                ));
            }
            Some(selected) => {
                let notice = AudioNotice::UnsupportedCodec {
                    codec_id: selected.track.codec_id.clone(),
                };
                match &session.audio {
                    Some(audio) => audio.switch(AudioConfig {
                        selected,
                        volume: session.volume,
                        muted: session.muted,
                    }),
                    None => {
                        session.audio_status = Some(AudioStatus::Unavailable(notice.clone()));
                    }
                }
                session.notice = Some(notice.to_string());
            }
            None => {
                if let Some(audio) = &mut session.audio {
                    audio.stop();
                }
                session.audio = None;
                session.audio_status = None;
                session.notice = Some("Audio off".to_owned());
            }
        }
        session.last_audio_notice = None;
    }

    /// Close the live session, returning its torrent hash (if any)
    /// so the caller decides whether the swarm stays warm for a
    /// stream switch or is torn down terminally.
    fn close_session(&mut self) -> Option<InfoHash> {
        let mut session = self.session.take()?;
        if let Some(pending) = session.pending.take() {
            let now = self.now();
            let _ =
                session
                    .player
                    .complete_present(pending.ticket, PresentFeedback::dropped(), now);
        }
        if let Some(audio) = &mut session.audio {
            audio.stop();
        }
        session.player.stop();
        let hash = session.handle.as_ref().map(|handle| handle.info_hash());
        // Player (reader/engine) and handle drop with `session`
        // here, before any remove: no anchor stream may keep the
        // torrent live across its own deletion.
        drop(session);
        hash
    }

    /// The session the engine would open torrents through, without
    /// creating one: injected (tests) or already-running real.
    fn torrent_session_ref(&self) -> Option<Arc<dyn TorrentSession>> {
        self.deps
            .torrent
            .clone()
            .or_else(|| self.torrent_session.clone())
    }

    /// Best-effort swarm stop. A remove failure has no useful
    /// surface left (the terminal event is already decided) and
    /// dropping the real session right after is the backstop that
    /// ends its runtime regardless.
    fn remove_torrent(&self, info_hash: InfoHash) {
        if let Some(session) = self.torrent_session_ref() {
            let _ = session.remove(info_hash);
        }
    }

    fn purge_torrent(&self, info_hash: InfoHash) {
        if let Some(session) = self.torrent_session_ref() {
            let _ = session.purge(info_hash);
        }
    }

    /// Terminal teardown, shared by Stop, Ended, playback failure
    /// and failed open: close the player, remove the torrent from
    /// its session (dropping the handle alone leaves the swarm
    /// downloading — the session owns it), and release the torrent
    /// engine itself (runtime, DHT, peer tasks) so idle keeps no
    /// threads resident. The next open recreates it and re-checks
    /// the cached files (no fastresume: see the torrent adapter). After this the engine blocks on the
    /// command channel: zero tick, wake or redraw until the user
    /// explicitly opens something else — failure never retries.
    fn end_session(&mut self) {
        if let Some(info_hash) = self.close_session() {
            self.remove_torrent(info_hash);
        }
        self.torrent_session = None;
        self.wait = None;
        // The recycled RGBA buffer is a full frame (33 MiB at 4K);
        // keeping it for a hypothetical next stream is idle
        // retention for as long as the app sits on a menu. The
        // next open reallocates it once.
        self.spare_rgba = Vec::new();
    }

    fn open(&mut self, choice: StreamChoice, options: &OpenOptions) {
        // Switch: the previous swarm stays warm only if the new
        // stream actually opens; a failed open is terminal and
        // tears the previous torrent down too, or it would keep
        // downloading behind the error screen.
        let previous = self.close_session();
        match self.open_inner(&choice, options) {
            Ok(session) => {
                self.session = Some(session);
                self.snapshot(true);
            }
            Err(message) => {
                if let Some(info_hash) = previous {
                    self.remove_torrent(info_hash);
                }
                self.end_session();
                self.emit(PlaybackEvent::Failed { message });
            }
        }
    }

    fn open_inner(
        &mut self,
        choice: &StreamChoice,
        options: &OpenOptions,
    ) -> Result<Session<F>, String> {
        // A cache hole (piece hash mismatch at open) heals exactly
        // once: purge the cached torrent and retry from scratch.
        // A second mismatch is a real failure, not a loop.
        match self.open_once(choice, options) {
            Err(OpenFailure {
                corrupt: Some(info_hash),
                ..
            }) => {
                self.purge_torrent(info_hash);
                self.open_once(choice, options)
                    .map_err(|failure| failure.message)
            }
            other => other.map_err(|failure| failure.message),
        }
    }

    fn open_once(
        &mut self,
        choice: &StreamChoice,
        options: &OpenOptions,
    ) -> Result<Session<F>, OpenFailure> {
        // Fail fast, before any side effect: the decoder is the one
        // dependency that can refuse outright (missing/GPL FFmpeg),
        // and validating it after opening the reader left a live
        // torrent swarm downloading behind the error. One factory
        // per session (AnyPlayer owns it); FFmpeg load is a dlopen
        // + probe paid once per stream open, not per frame.
        let factory = (self.deps.make_decoder)().map_err(OpenFailure::message)?;
        let config = player_config(options);
        let mut player = AnyPlayer::new(config, factory)
            .map_err(|e| OpenFailure::message(format!("player config: {e}")))?;
        let (reader, handle, torrent_reader) =
            self.open_reader(choice).map_err(OpenFailure::message)?;
        if let Some(torrent_reader) = &torrent_reader {
            torrent_reader.set_read_timeout_ms(OPEN_PIECE_WAIT_MS);
        }
        if let Err(error) = player.open(reader, self.now()) {
            // The reader/swarm already started; undo it completely
            // instead of dropping the handle and hoping. A corrupt
            // piece is reported up instead: the caller purges the
            // cache and retries once, so removal here would keep
            // the hole on disk.
            let info_hash = handle.as_ref().map(|handle| handle.info_hash());
            let corrupt = matches!(error, PlayerError::SourceCorrupt { .. })
                .then_some(info_hash)
                .flatten();
            drop(handle);
            drop(player);
            if corrupt.is_none()
                && let Some(info_hash) = info_hash
            {
                self.remove_torrent(info_hash);
            }
            return Err(OpenFailure {
                message: format!("open failed: {error}"),
                corrupt,
            });
        }
        if let Some(torrent_reader) = &torrent_reader {
            torrent_reader.set_read_timeout_ms(PIECE_WAIT_MS);
        }
        let (duration, subtitle_tracks, audio_tracks) = match player.media() {
            Some(media) => (
                media.duration,
                Arc::from(media.subtitle_tracks.clone()),
                Arc::from(media.audio_tracks.clone()),
            ),
            None => (None, Arc::from([]), Arc::from([])),
        };
        // Spawn the audio thread only for a selected, decodable
        // track. An undecodable selection is a typed status with
        // no thread and no device held; no audio track is silence
        // by container design, also with no thread.
        let (audio, audio_status) = match player.selected_audio() {
            Some(selected) if selected.codec.is_some() => {
                let config = AudioConfig {
                    selected: selected.clone(),
                    volume: options.volume,
                    muted: false,
                };
                (Some((self.deps.make_audio)(config, self.epoch)), None)
            }
            Some(selected) => (
                None,
                Some(AudioStatus::Unavailable(AudioNotice::UnsupportedCodec {
                    codec_id: selected.track.codec_id.clone(),
                })),
            ),
            None => (None, None),
        };
        Ok(Session {
            player,
            handle,
            title: choice.title.clone(),
            duration,
            subtitle_tracks,
            audio_tracks,
            audio,
            audio_status,
            volume: options.volume,
            muted: false,
            last_audio_notice: None,
            pending: None,
            notice: None,
            convert_errors: 0,
            last_snapshot: Instant::now(),
            last_state: StateKind::Buffering,
            last_sent: None,
        })
    }

    fn open_reader(&mut self, choice: &StreamChoice) -> Result<OpenedReader, String> {
        match &choice.source {
            ChoiceSource::Reader(reader) => Ok((Arc::clone(reader), None, None)),
            ChoiceSource::Url(url) => {
                let config = HttpConfig {
                    // Bounded so a stalled server becomes a stall the
                    // player reports, not a wedged engine thread.
                    read_timeout: Duration::from_secs(5),
                    max_retries: 2,
                    ..HttpConfig::default()
                };
                let reader = HttpRangeReader::open(url.clone(), config, None)
                    .map_err(|e| format!("stream URL failed: {e}"))?;
                Ok((Arc::new(reader), None, None))
            }
            ChoiceSource::Torrent {
                info_hash,
                file_idx,
                filename,
                sources,
            } => {
                // Validate before creating the engine: a malformed
                // hash must not spin up runtime/DHT just to fail.
                let hash = InfoHash::parse(info_hash)
                    .map_err(|_| "invalid torrent info-hash from addon".to_owned())?;
                let session = self.torrent_session()?;
                let input = TorrentInput::from_info_hash(hash, sources.clone());
                let selection = FileSelection::Preferred {
                    index: file_idx
                        .filter(|index| *index >= 0)
                        .and_then(|index| usize::try_from(index).ok()),
                    filename: filename.clone(),
                };
                // A failed add may still have registered the torrent
                // inside the engine (metadata fetched, selection
                // refused); remove by hash so no partial add keeps
                // downloading. Same for a reader that refuses after
                // a successful add.
                let handle = match session.add(&input, &selection) {
                    Ok(handle) => handle,
                    Err(error) => {
                        let _ = session.remove(hash);
                        return Err(format!("torrent failed: {error}"));
                    }
                };
                let reader = match handle.open_reader() {
                    Ok(reader) => reader,
                    Err(error) => {
                        drop(handle);
                        let _ = session.remove(hash);
                        return Err(format!("torrent reader failed: {error}"));
                    }
                };
                Ok((Arc::new(reader.clone()), Some(handle), Some(reader)))
            }
        }
    }

    fn torrent_session(&mut self) -> Result<Arc<dyn TorrentSession>, String> {
        if let Some(session) = &self.deps.torrent {
            return Ok(Arc::clone(session));
        }
        if let Some(session) = &self.torrent_session {
            return Ok(Arc::clone(session));
        }
        let session = real_torrent_session(&self.config)?;
        self.torrent_session = Some(Arc::clone(&session));
        Ok(session)
    }

    fn tick(&mut self) {
        // Split fields so the session borrow never blocks seq/events.
        let now = self.now();
        let mut outgoing: Vec<PlaybackEvent> = Vec::new();
        let mut close = false;
        let mut snapshot_due = false;
        let mut outcome = PumpOutcome::default();
        let mut hold_in: Option<Duration> = None;
        {
            let Self {
                session,
                seq,
                spare_rgba,
                display_size,
                ..
            } = self;
            let display_size = *display_size;
            let Some(session) = session.as_mut() else {
                self.wait = None;
                return;
            };
            // Ack timeout: complete as dropped so the loop never wedges.
            if session
                .pending
                .as_ref()
                .is_some_and(|p| p.sent_at.elapsed() > ACK_TIMEOUT)
                && let Some(pending) = session.pending.take()
            {
                let _ = session.player.complete_present(
                    pending.ticket,
                    PresentFeedback::dropped(),
                    now,
                );
                session.notice = Some("Presenter ack timed out; frame dropped".to_owned());
            }
            match session.player.pump(now) {
                Ok(pumped) => outcome = pumped,
                Err(error) => {
                    outgoing.push(PlaybackEvent::Failed {
                        message: format!("playback failed: {error}"),
                    });
                    close = true;
                }
            }
            if !close {
                for event in session.player.take_events() {
                    if let Some(notice) = notice_for(&event) {
                        session.notice = Some(notice);
                    }
                }
                if session.player.state() == StateKind::Idle {
                    outgoing.push(PlaybackEvent::Ended {
                        title: session.title.clone(),
                    });
                    close = true;
                }
            }
            if !close {
                // Audio wiring, every tick: hand demuxed packets
                // to the audio thread, follow player state
                // transitions (render only while Playing), and
                // feed rendered position back as the master clock
                // before the vsync decision below.
                let packets = session.player.take_audio_packets();
                if let Some(audio) = &session.audio {
                    audio.send_packets(packets);
                    let state = session.player.state();
                    if state == StateKind::Playing && session.last_state != StateKind::Playing {
                        audio.resume();
                    } else if state != StateKind::Playing
                        && session.last_state == StateKind::Playing
                    {
                        audio.pause();
                    }
                    if state == StateKind::Playing
                        && let Some(rendered) = audio.rendered_pts()
                    {
                        session.player.observe_audio(now, rendered);
                    }
                    // Typed audio failure surfaces once per
                    // distinct notice; recovery announces itself.
                    match audio.status() {
                        Some(AudioStatus::Unavailable(notice)) => {
                            let text = notice.to_string();
                            if session.last_audio_notice.as_deref() != Some(&text) {
                                session.last_audio_notice = Some(text.clone());
                                session.notice = Some(text);
                            }
                        }
                        Some(AudioStatus::Playing { codec, backend, .. }) => {
                            if session.last_audio_notice.take().is_some() {
                                session.notice =
                                    Some(format!("Audio: {} via {}", codec.name(), backend.name()));
                            }
                        }
                        None => {}
                    }
                }
            }
            // Present at most one unacked frame. Only ask the
            // scheduler when a present is possible: while a frame
            // is unacked, or not playing, on_vsync can only say
            // Idle/Hold and the ack/state-change command re-ticks.
            if !close && session.pending.is_none() && session.player.state() == StateKind::Playing {
                match session.player.on_vsync(now) {
                    VsyncOutcome::Present(ticket) => {
                        match convert_frame(ticket.frame(), spare_rgba, display_size) {
                            Ok(image) => {
                                // Conversion copied the planes out; the
                                // lease buffer is safe to release on ack.
                                ticket.signal_fence();
                                *seq += 1;
                                let seq = *seq;
                                let pts = ticket.pts();
                                session.pending = Some(Pending {
                                    seq,
                                    ticket,
                                    sent_at: Instant::now(),
                                });
                                outgoing.push(PlaybackEvent::Frame(FrameMsg { seq, pts, image }));
                            }
                            Err(error) => {
                                ticket.signal_fence();
                                session.convert_errors += 1;
                                session.notice = Some(format!("Frame conversion refused: {error}"));
                                let _ = session.player.complete_present(
                                    ticket,
                                    PresentFeedback::dropped(),
                                    now,
                                );
                            }
                        }
                    }
                    VsyncOutcome::Hold { until } => {
                        let due = until - session.player.position_at(now);
                        hold_in = Some(Duration::from_nanos(
                            u64::try_from(due.as_nanos()).unwrap_or(0),
                        ));
                    }
                    VsyncOutcome::Idle { .. } => {}
                    _ => {}
                }
            }
            if !close {
                let state = session.player.state();
                snapshot_due = session.last_snapshot.elapsed() >= snapshot_interval(state)
                    || state != session.last_state;
                session.last_state = state;
                self.wait = next_wait(
                    state,
                    &outcome,
                    hold_in,
                    session
                        .pending
                        .as_ref()
                        .map(|p| ACK_TIMEOUT.saturating_sub(p.sent_at.elapsed())),
                    // A snapshot emitted this tick is next due one
                    // interval out, not immediately.
                    if snapshot_due {
                        snapshot_in(session, state).map(|_| snapshot_interval(state))
                    } else {
                        snapshot_in(session, state)
                    },
                );
            }
        }
        if close {
            // Ended/Failed are terminal: same teardown as Stop, or
            // the swarm and engine outlive the stream they served.
            self.end_session();
            self.wait = None;
        }
        for event in outgoing {
            self.emit(event);
        }
        if snapshot_due {
            self.snapshot(false);
        }
    }

    fn snapshot(&mut self, force: bool) {
        let now = self.now();
        let Some(session) = &mut self.session else {
            return;
        };
        // Cadence/state-change due-ness is the tick's decision;
        // forced snapshots come from user commands.
        session.last_snapshot = Instant::now();
        let snapshot = Snapshot {
            title: session.title.clone(),
            state: session.player.state(),
            position: session.player.position_at(now),
            duration: session.duration,
            buffered: session.player.buffered_at(now),
            metrics: session.player.metrics(now),
            cue: session.player.active_cue(now).map(|cue| cue.text),
            subtitle_track: session.player.selected_subtitle(),
            audio: session
                .audio
                .as_ref()
                .and_then(|audio| audio.status())
                .or_else(|| session.audio_status.clone()),
            audio_track: session.player.selected_audio().map(|a| a.track.number),
            audio_tracks: Arc::clone(&session.audio_tracks),
            subtitle_tracks: Arc::clone(&session.subtitle_tracks),
            torrent: session.handle.as_ref().map(|handle| handle.stats()),
            notice: session.notice.clone(),
            convert_errors: session.convert_errors,
        };
        // Paused HUD state is frozen; re-emitting it only wakes the
        // shell to redraw identical pixels. Forced snapshots (user
        // action) always emit so the action is visibly answered.
        if !force && session.last_sent.as_ref() == Some(&snapshot) {
            return;
        }
        session.last_sent = Some(snapshot.clone());
        self.emit(PlaybackEvent::Snapshot(Box::new(snapshot)));
    }
}

/// Real torrent session, or the typed reason there is none. The
/// sparse read timeout is shortened from the 30 s default: inside
/// `pump` a missing piece must surface as a stall the player can
/// report and retry, not block pause/stop for half a minute.
#[cfg(feature = "torrent-engine")]
fn real_torrent_session(config: &PlaybackConfig) -> Result<Arc<dyn TorrentSession>, String> {
    use telaneutra_torrent::{CacheConfig, RqbitSession, TorrentConfig};
    let mut cache = CacheConfig::new(config.cache_dir.clone());
    if let Some(cap) = config.max_cache_bytes {
        cache = cache.with_cap_bytes(cap);
    }
    let mut torrent = TorrentConfig::new(cache);
    torrent.sparse.read_timeout_ms = PIECE_WAIT_MS;
    let session =
        RqbitSession::new(torrent).map_err(|e| format!("torrent engine failed to start: {e}"))?;
    Ok(Arc::new(session))
}

#[cfg(not(feature = "torrent-engine"))]
fn real_torrent_session(_config: &PlaybackConfig) -> Result<Arc<dyn TorrentSession>, String> {
    Err("torrent engine not compiled in (build with feature torrent-engine)".to_owned())
}

/// Preferences -> player config. Hardware `Auto` keeps the player
/// default (prefer the platform accel, explicit fallback event +
/// metric when it cannot open — never silent); `On` requires that
/// same accel; `Off` is software.
fn player_config(options: &OpenOptions) -> PlayerConfig {
    let mut config = PlayerConfig::default();
    // Sized for this pipeline's decoded-frame queue: buffered seconds
    // are the queue span, so the count must span the thresholds at
    // film rates (32 frames = 1.3 s at 24 fps), while the byte
    // budget is the actual memory bound (32 x 1080p I420 would be
    // ~100 MiB, 32 x 4K P010 ~760 MiB; the budget holds ~20 frames
    // at 1080p and the 4-frame floor at 4K 10-bit). Compressed
    // packet buffering ahead of decode is future telaneutra-player work.
    config.scheduler.max_queued = 32;
    config.scheduler.max_queued_bytes = 64 * 1024 * 1024;
    config.frame_pool_capacity = 36;
    if let Ok(buffer) = BufferPolicy::new(
        TimeDelta::from_millis(600),
        TimeDelta::from_secs(2),
        TimeDelta::from_millis(600),
        TimeDelta::from_secs(3),
    ) {
        config.buffer = buffer;
    }
    config.hw = match options.hardware {
        // Auto (and any future variant) keeps the player default.
        HardwareDecoding::Auto => config.hw,
        HardwareDecoding::Off => HwPolicy::Software,
        HardwareDecoding::On => match config.hw.accel() {
            Some(accel) => HwPolicy::Require(accel),
            None => config.hw,
        },
        _ => config.hw,
    };
    config.audio = AudioPolicy::Auto {
        preferred_languages: options.audio_language.iter().cloned().collect(),
    };
    config.subtitles = if options.subtitles_enabled {
        SubtitlePolicy::Auto {
            preferred_languages: options.subtitle_language.iter().cloned().collect(),
        }
    } else {
        SubtitlePolicy::Off
    };
    config
}

fn clamp_seek(target: Timestamp, duration: Option<Timestamp>) -> Timestamp {
    let target = target.max(Timestamp::ZERO);
    match duration {
        // Keep the last second reachable but never seek past the end:
        // the player would end the stream instead of landing.
        Some(duration) if duration > Timestamp::from_secs(1) => {
            target.min(duration - TimeDelta::from_secs(1))
        }
        _ => target,
    }
}

fn next_track(current: Option<u64>, tracks: &[TrackSummary]) -> Option<u64> {
    if tracks.is_empty() {
        return None;
    }
    match current {
        None => tracks.first().map(|t| t.number),
        Some(number) => {
            let position = tracks.iter().position(|t| t.number == number);
            match position {
                Some(index) if index + 1 < tracks.len() => tracks.get(index + 1).map(|t| t.number),
                _ => None,
            }
        }
    }
}

/// HUD backend label: the actual decode device and present path,
/// never a bare enum debug. Hardware names the device the decoder
/// opened (`iGPU renderD128, download nv12`) and states the CPU
/// conversion the risco presenter still requires (no external
/// surface import at pin `094f58ae`, negotiated typed in
/// telaneutra-video); software fallback names what it fell back
/// from.
pub fn backend_label(metrics: &Metrics) -> String {
    use telaneutra_player::DecodeBackend;
    use telaneutra_video::PixelFormat;
    use telaneutra_video::gpu::{PresentPath, PresenterGpuCaps, negotiate_present_path};

    match metrics.backend {
        Some(DecodeBackend::Hardware(accel)) => {
            let accel = match accel {
                telaneutra_decode::HwAccel::Vaapi => "VAAPI".to_owned(),
                telaneutra_decode::HwAccel::Vulkan => "Vulkan Video".to_owned(),
                telaneutra_decode::HwAccel::D3d11Va => "D3D11VA".to_owned(),
                other => format!("{other:?}"),
            };
            let device = metrics
                .hw_device
                .as_deref()
                .map(|label| format!(" {label}"))
                .unwrap_or_default();
            let present =
                match negotiate_present_path(PresenterGpuCaps::RISCO_094F58AE, PixelFormat::Nv12) {
                    PresentPath::GpuZeroCopy => ", zero-copy present",
                    PresentPath::CpuDownload { .. } => ", CPU RGBA present",
                };
            format!("{accel}{device}{present}")
        }
        Some(DecodeBackend::Software {
            fallback_from: Some(accel),
        }) => format!("CPU decode (fallback from {accel:?})"),
        Some(DecodeBackend::Software {
            fallback_from: None,
        }) => "CPU decode".to_owned(),
        None => "-".to_owned(),
    }
}

/// Human-readable notice for events the HUD should surface. Routine
/// events (opened, playing started) stay in metrics only.
fn notice_for(event: &PlayerEvent) -> Option<String> {
    match event {
        PlayerEvent::HwFallback { from, reason } => {
            Some(format!("Hardware decode ({from:?}) fell back: {reason}"))
        }
        PlayerEvent::BufferingStarted { reason, .. } => Some(format!("Buffering ({reason:?})")),
        PlayerEvent::StallEnded { duration } => Some(format!(
            "Stall ended after {:.1}s",
            duration.as_nanos() as f64 / 1e9
        )),
        PlayerEvent::SeekCompleted { latency, .. } => Some(format!(
            "Seek landed in {}ms",
            latency.as_nanos() / 1_000_000
        )),
        PlayerEvent::FirstFramePresented { ttff } => {
            Some(format!("First frame in {}ms", ttff.as_nanos() / 1_000_000))
        }
        PlayerEvent::ClockSnapped { .. } => Some("Audio clock snapped".to_owned()),
        PlayerEvent::AudioUnavailable { reason } => Some(format!("Audio unavailable: {reason}")),
        _ => None,
    }
}

/// Convert one presented frame to RGBA. A container that leaves the
/// colour matrix unspecified (common in the wild) gets the industry
/// fallback by resolution — BT.709 for HD, BT.601 for SD, limited
/// range — instead of a black screen; explicitly signalled exotic
/// matrices (identity, ICTCP, YCgCo) are still refused and counted
/// by the caller, never approximated.
fn convert_frame(
    frame: &FrameLease<Submitted>,
    spare: &mut Vec<u8>,
    display_size: [u32; 2],
) -> Result<RgbaImage, ConvertError> {
    let data = frame.cpu_data().ok_or(if frame.is_gpu() {
        ConvertError::GpuSurfaceFrame
    } else {
        ConvertError::ProtectedFrame
    })?;
    let mut cicp = frame.color().cicp;
    if cicp.matrix == MatrixCoefficients::Unspecified {
        cicp = if frame.layout().dimensions().height() > 576 {
            Cicp::BT709_LIMITED
        } else {
            Cicp::BT601_LIMITED
        };
    }
    let (width, height) = planes_to_rgba_fit_into(frame.layout(), data, cicp, display_size, spare)?;
    Ok(RgbaImage {
        width,
        height,
        data: std::mem::take(spare),
    })
}

/// Snapshot cadence by state: HUD numbers move while playing or
/// buffering; paused only torrent stats move.
fn snapshot_interval(state: StateKind) -> Duration {
    match state {
        StateKind::Paused => PAUSED_SNAPSHOT_INTERVAL,
        _ => SNAPSHOT_INTERVAL,
    }
}

/// Time until the next snapshot is due, or `None` when no snapshot
/// can change: paused without a torrent handle has frozen position,
/// cue, metrics and stats, so there is nothing to refresh.
fn snapshot_in<F: DecoderFactory>(session: &Session<F>, state: StateKind) -> Option<Duration> {
    if state == StateKind::Paused && session.handle.is_none() {
        return None;
    }
    Some(snapshot_interval(state).saturating_sub(session.last_snapshot.elapsed()))
}

/// How long the engine may sleep before the next tick is due.
/// `None` blocks until a command arrives. Every wakeup must be
/// earned by a deadline: frame pts (`hold_in`), ack timeout,
/// snapshot cadence, source retry, or work the pump left behind.
/// Commands (pause/seek/ack/...) always wake immediately, so a
/// long sleep never delays user action.
fn next_wait(
    state: StateKind,
    outcome: &PumpOutcome,
    hold_in: Option<Duration>,
    ack_in: Option<Duration>,
    snapshot_in: Option<Duration>,
) -> Option<Duration> {
    let mut wait: Option<Duration> = None;
    let mut consider = |candidate: Duration| {
        wait = Some(wait.map_or(candidate, |current| current.min(candidate)));
    };
    if let Some(ack_in) = ack_in {
        consider(ack_in);
    }
    if let Some(snapshot_in) = snapshot_in {
        consider(snapshot_in);
    }
    // A due frame outranks every pump state: presenting on time is
    // the one deadline that must never slip behind a retry pace.
    if let Some(hold_in) = hold_in {
        consider(hold_in);
    }
    let settled = outcome.buffer_full || outcome.backpressure || outcome.eos;
    if outcome.budget_exhausted {
        // Decode work remains; that is throughput, not idle.
        consider(Duration::ZERO);
    } else if outcome.would_block {
        consider(SOURCE_RETRY);
        if state == StateKind::Playing {
            // Declare the stall when the playhead hits the buffer
            // edge, not up to a retry pace later.
            let buffered =
                Duration::from_nanos(u64::try_from(outcome.buffered.as_nanos()).unwrap_or(0));
            consider(buffered.clamp(ACTIVE_TICK, SOURCE_RETRY));
        }
    } else {
        match state {
            StateKind::Playing => {
                if hold_in.is_none() && ack_in.is_none() {
                    // Queue empty with nothing unacked: wake when
                    // the playhead reaches the buffer edge so the
                    // stall/end transition is declared on time.
                    let buffered = Duration::from_nanos(
                        u64::try_from(outcome.buffered.as_nanos()).unwrap_or(0),
                    );
                    consider(buffered.clamp(ACTIVE_TICK, SNAPSHOT_INTERVAL));
                }
            }
            StateKind::Paused => {
                if !settled {
                    // Still filling while paused.
                    consider(ACTIVE_TICK);
                }
            }
            StateKind::Buffering | StateKind::Seeking => {
                // Settled-but-not-satisfied should not happen
                // (queue-full satisfies buffering); pace the safety
                // re-check instead of spinning at tick rate.
                consider(if settled { SOURCE_RETRY } else { ACTIVE_TICK });
            }
            StateKind::Idle => {}
        }
    }
    wait
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addon_stream() -> telaneutra_addon::Stream {
        telaneutra_addon::Stream {
            name: Some("1080p".to_owned()),
            title: None,
            description: None,
            url: None,
            yt_id: None,
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
            file_idx: Some(2),
            sources: vec!["udp://tracker.example:1337".to_owned()],
            subtitles: Vec::new(),
            behavior_hints: telaneutra_addon::StreamBehaviorHints {
                filename: Some("movie.mkv".to_owned()),
                video_size: Some(2_000_000_000),
                ..Default::default()
            },
        }
    }

    #[test]
    fn backend_label_names_device_and_cpu_fallback() {
        use telaneutra_player::DecodeBackend;
        let mut metrics = Metrics::default();
        assert_eq!(backend_label(&metrics), "-");
        metrics.backend = Some(DecodeBackend::Hardware(telaneutra_decode::HwAccel::Vaapi));
        metrics.hw_device = Some("iGPU renderD128, download nv12".to_owned());
        assert_eq!(
            backend_label(&metrics),
            "VAAPI iGPU renderD128, download nv12, CPU RGBA present"
        );
        metrics.backend = Some(DecodeBackend::Software {
            fallback_from: Some(telaneutra_decode::HwAccel::Vaapi),
        });
        metrics.hw_device = None;
        assert_eq!(backend_label(&metrics), "CPU decode (fallback from Vaapi)");
        metrics.backend = Some(DecodeBackend::Software {
            fallback_from: None,
        });
        assert_eq!(backend_label(&metrics), "CPU decode");
    }

    #[test]
    fn addon_torrent_stream_becomes_choice_without_leaking_in_debug() {
        let choice = choice_from_addon_stream(&addon_stream(), "Addon").unwrap();
        assert_eq!(choice.kind_label(), "torrent");
        assert_eq!(choice.title, "movie.mkv");
        assert_eq!(choice.meta.size_label().as_deref(), Some("2.0 GB"));
        assert_eq!(
            choice.meta.quality,
            Some(crate::stream_meta::Quality::Hd1080)
        );
        let debug = format!("{choice:?}");
        assert!(!debug.contains("tracker.example"), "{debug}");

        let mut url_stream = addon_stream();
        url_stream.info_hash = None;
        url_stream.url = Some("https://cdn.example/movie.mkv?token=SECRET".to_owned());
        let choice = choice_from_addon_stream(&url_stream, "Addon").unwrap();
        assert_eq!(choice.kind_label(), "url");
        assert!(!format!("{choice:?}").contains("SECRET"));

        let mut yt = addon_stream();
        yt.info_hash = None;
        yt.yt_id = Some("abc".to_owned());
        assert!(choice_from_addon_stream(&yt, "Addon").is_none());
    }

    #[test]
    fn next_wait_sleeps_until_a_real_deadline() {
        let settled = PumpOutcome {
            buffer_full: true,
            ..PumpOutcome::default()
        };
        // Paused, buffer full, no torrent stats: block until a
        // command (was: 250 wakeups/s + 5 snapshots/s forever).
        assert_eq!(
            next_wait(StateKind::Paused, &settled, None, None, None),
            None
        );
        // Paused with torrent stats: one snapshot check per second.
        assert_eq!(
            next_wait(
                StateKind::Paused,
                &settled,
                None,
                None,
                Some(PAUSED_SNAPSHOT_INTERVAL)
            ),
            Some(PAUSED_SNAPSHOT_INTERVAL)
        );
        // Paused but still filling: keep pumping at tick rate.
        assert_eq!(
            next_wait(StateKind::Paused, &PumpOutcome::default(), None, None, None),
            Some(ACTIVE_TICK)
        );
        // Source starved: paced retry, not 4 ms polling.
        let starved = PumpOutcome {
            would_block: true,
            ..PumpOutcome::default()
        };
        assert_eq!(
            next_wait(StateKind::Buffering, &starved, None, None, None),
            Some(SOURCE_RETRY)
        );
        // Playing: wake at the frame's pts, even when the pump is
        // starved ahead of it.
        let hold = Duration::from_millis(33);
        let starved_ahead = PumpOutcome {
            buffered: TimeDelta::from_millis(100),
            ..starved
        };
        assert_eq!(
            next_wait(
                StateKind::Playing,
                &starved_ahead,
                Some(hold),
                None,
                Some(SNAPSHOT_INTERVAL)
            ),
            Some(hold)
        );
        // Unacked frame: ack timeout bounds the sleep.
        assert_eq!(
            next_wait(
                StateKind::Playing,
                &settled,
                None,
                Some(ACK_TIMEOUT),
                Some(SNAPSHOT_INTERVAL)
            ),
            Some(SNAPSHOT_INTERVAL)
        );
        // Decode work left: no sleep.
        let busy = PumpOutcome {
            budget_exhausted: true,
            ..PumpOutcome::default()
        };
        assert_eq!(
            next_wait(StateKind::Buffering, &busy, None, None, None),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn seek_clamps_and_subtitle_cycle_wraps_through_off() {
        let duration = Some(Timestamp::from_secs(60));
        assert_eq!(
            clamp_seek(Timestamp::from_secs(-5), duration),
            Timestamp::ZERO
        );
        assert_eq!(
            clamp_seek(Timestamp::from_secs(90), duration),
            Timestamp::from_secs(59)
        );
        let track = |number| TrackSummary {
            number,
            codec_id: "S_TEXT/UTF8".to_owned(),
            language: None,
            name: None,
            enabled: true,
            default: false,
            forced: false,
            sample_rate: None,
            channels: None,
        };
        let tracks = vec![track(3), track(4)];
        assert_eq!(next_track(None, &tracks), Some(3));
        assert_eq!(next_track(Some(3), &tracks), Some(4));
        assert_eq!(next_track(Some(4), &tracks), None);
        assert_eq!(next_track(None, &[]), None);
    }
}
