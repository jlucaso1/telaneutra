//! Pipeline tests against fakes: a synthetic Matroska file in a
//! source reader, a scripted decoder factory, and a recording
//! presenter. Time is injected, so TTFF / seek latency / stall
//! duration assertions are exact.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use telaneutra_decode::HwAccel;
use telaneutra_player::{
    AnyPlayer, AudioCodec, AudioPolicy, BufferPolicy, BufferingPump, DecodeBackend, DecodeFailure,
    DecodedFrame, DecoderFactory, DecoderRequest, EncodedPacket, HwPolicy, HwRequest, Player,
    PlayerConfig, PlayerError, PlayerEvent, PlayingPump, PresentCompletion, PresentNextOutcome,
    ReceiveStep, SendStep, StateKind, SubtitlePolicy, VideoDecoder,
};
use telaneutra_source::{MemoryReader, RangeReader as SourceRangeReader, SourceError};
use telaneutra_video::format::{Dimensions, FrameLayout, PixelFormat};
use telaneutra_video::frame::ReferenceKind;
use telaneutra_video::present::{PresentFeedback, PresentOutcome};
use telaneutra_video::scheduler::SchedulerConfig;
use telaneutra_video::time::{MonotonicInstant, TimeDelta, Timestamp};

// ---------- synthetic Matroska ----------

fn id_bytes(id: u32) -> Vec<u8> {
    let bytes = id.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
    bytes[start..].to_vec()
}

fn size_bytes(len: usize) -> Vec<u8> {
    for width in 1..=8usize {
        if (len as u64) < (1u64 << (7 * width)) - 1 {
            let mut value = len as u64 | (1u64 << (7 * width));
            let mut out = vec![0u8; width];
            for i in (0..width).rev() {
                out[i] = value as u8;
                value >>= 8;
            }
            return out;
        }
    }
    unreachable!()
}

fn el(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.extend(size_bytes(payload.len()));
    out.extend_from_slice(payload);
    out
}

fn uint_el(id: u32, value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    el(id, &bytes[start..])
}

fn uint_el_fixed(id: u32, value: u64, width: usize) -> Vec<u8> {
    el(id, &value.to_be_bytes()[8 - width..])
}

fn str_el(id: u32, value: &str) -> Vec<u8> {
    el(id, value.as_bytes())
}

fn f64_el(id: u32, value: f64) -> Vec<u8> {
    el(id, &value.to_be_bytes())
}

fn simple_block(track: u8, timecode: i16, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vec![0x80 | track];
    body.extend(timecode.to_be_bytes());
    body.push(flags);
    body.extend_from_slice(payload);
    el(0xA3, &body)
}

const FRAME_MS: u64 = 40;
const FRAMES_PER_CLUSTER: u64 = 25; // 1 second per cluster

/// Video track 1 (H.264 64x64, 40 ms frames), audio track 2 (por),
/// subtitle track 3 (por, default), subtitle track 4 (eng, forced).
/// One cluster per second, cue per cluster, subtitle cue per cluster
/// per language. Video payload: pts_ms u32 BE + non-reference flag.
fn build_mkv(clusters: u64, non_reference_pts_ms: &[u64]) -> Vec<u8> {
    build_mkv_with_audio(clusters, non_reference_pts_ms, &[(2, "A_AAC", "por", true)])
}

/// As `build_mkv`, with explicit audio tracks:
/// (number, CodecID, language, default flag).
fn build_mkv_with_audio(
    clusters: u64,
    non_reference_pts_ms: &[u64],
    audio_tracks: &[(u8, &str, &str, bool)],
) -> Vec<u8> {
    let video = el(0xE0, &[uint_el(0xB0, 64), uint_el(0xBA, 64)].concat());
    let track1 = el(
        0xAE,
        &[
            uint_el(0xD7, 1),
            uint_el(0x83, 1),
            str_el(0x86, "V_MPEG4/ISO/AVC"),
            el(0x63A2, &[1, 0x64, 0, 0x1f]),
            uint_el(0x0023_E383, FRAME_MS * 1_000_000),
            video,
        ]
        .concat(),
    );
    let audio_track_els: Vec<Vec<u8>> = audio_tracks
        .iter()
        .map(|(number, codec_id, language, default)| {
            el(
                0xAE,
                &[
                    uint_el(0xD7, u64::from(*number)),
                    uint_el(0x83, 2),
                    str_el(0x86, codec_id),
                    str_el(0x0022_B59C, language),
                    uint_el(0x88, u64::from(*default)),
                    el(0xE1, &[f64_el(0xB5, 48_000.0), uint_el(0x9F, 2)].concat()),
                ]
                .concat(),
            )
        })
        .collect();
    let subtitle_track = |number: u64, language: &str, default: bool, forced: bool| {
        el(
            0xAE,
            &[
                uint_el(0xD7, number),
                uint_el(0x83, 17),
                str_el(0x86, "S_TEXT/UTF8"),
                str_el(0x0022_B59C, language),
                uint_el(0x88, u64::from(default)),
                uint_el(0x55AA, u64::from(forced)),
            ]
            .concat(),
        )
    };
    let mut track_els = vec![track1];
    track_els.extend(audio_track_els);
    track_els.push(subtitle_track(3, "por", true, false));
    track_els.push(subtitle_track(4, "eng", false, true));
    let tracks = el(0x1654_AE6B, &track_els.concat());
    let info = el(
        0x1549_A966,
        &[
            uint_el(0x002A_D7B1, 1_000_000),
            f64_el(0x4489, (clusters * 1000) as f64),
        ]
        .concat(),
    );

    let mut cluster_bytes = Vec::new();
    for cluster in 0..clusters {
        let cluster_ts = cluster * 1000;
        let mut payload = uint_el(0xE7, cluster_ts);
        for (number, ..) in audio_tracks {
            payload.extend(simple_block(*number, 0, 0, b"audio"));
        }
        for (track, text) in [
            (3u8, format!("legenda {cluster_ts}")),
            (4u8, format!("subtitle {cluster_ts}")),
        ] {
            let mut body = vec![0x80 | track];
            body.extend(0i16.to_be_bytes());
            body.push(0);
            body.extend_from_slice(text.as_bytes());
            payload.extend(el(0xA0, &[el(0xA1, &body), uint_el(0x9B, 900)].concat()));
        }
        for frame in 0..FRAMES_PER_CLUSTER {
            let pts_ms = cluster_ts + frame * FRAME_MS;
            let mut body = (pts_ms as u32).to_be_bytes().to_vec();
            body.push(u8::from(non_reference_pts_ms.contains(&pts_ms)));
            body.extend_from_slice(b"payload");
            let flags = if frame == 0 { 0x80 } else { 0x00 };
            payload.extend(simple_block(1, (frame * FRAME_MS) as i16, flags, &body));
        }
        cluster_bytes.push(el(0x1F43_B675, &payload));
    }

    let segment_prefix_len = (info.len() + tracks.len()) as u64;
    let mut cues_payload = Vec::new();
    let mut offset = segment_prefix_len;
    for cluster in 0..clusters {
        cues_payload.extend(el(
            0xBB,
            &[
                uint_el(0xB3, cluster * 1000),
                el(
                    0xB7,
                    &[uint_el(0xF7, 1), uint_el_fixed(0xF1, offset, 4)].concat(),
                ),
            ]
            .concat(),
        ));
        offset += cluster_bytes[cluster as usize].len() as u64;
    }
    let cues = el(0x1C53_BB6B, &cues_payload);

    let mut segment_content = Vec::new();
    segment_content.extend(&info);
    segment_content.extend(&tracks);
    for cluster in &cluster_bytes {
        segment_content.extend(cluster);
    }
    segment_content.extend(&cues);
    let segment = el(0x1853_8067, &segment_content);
    let header = el(
        0x1A45_DFA3,
        &[
            uint_el(0x4286, 1),
            uint_el(0x42F7, 4),
            uint_el(0x42F2, 8),
            str_el(0x4282, "matroska"),
            uint_el(0x4287, 4),
            uint_el(0x4285, 2),
        ]
        .concat(),
    );
    [header, segment].concat()
}

// ---------- fakes ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HwMode {
    /// Hardware opens and works.
    Works,
    /// Hardware open fails; software works.
    FailOpen,
    /// Hardware opens in software and declares the fallback
    /// (what the FFmpeg adapter does today).
    DeclaredFallback,
    /// Hardware dies after N accepted packets.
    FailMidStream { after_packets: usize },
}

#[derive(Default)]
struct FactoryState {
    opens: Vec<HwRequest>,
}

struct FakeFactory {
    mode: HwMode,
    state: Arc<Mutex<FactoryState>>,
}

impl FakeFactory {
    fn new(mode: HwMode) -> Self {
        Self {
            mode,
            state: Arc::new(Mutex::new(FactoryState::default())),
        }
    }
}

struct FakeDecoder {
    backend: DecodeBackend,
    fail_after: Option<usize>,
    accepted: usize,
    queue: VecDeque<EncodedPacket>,
    draining: bool,
}

impl VideoDecoder for FakeDecoder {
    fn backend(&self) -> DecodeBackend {
        self.backend
    }

    fn send(&mut self, packet: Option<&EncodedPacket>) -> Result<SendStep, DecodeFailure> {
        match packet {
            Some(packet) => {
                if self.fail_after.is_some_and(|limit| self.accepted >= limit) {
                    return Err(DecodeFailure::HardwareFailed {
                        accel: HwAccel::Vaapi,
                        message: "device lost".into(),
                    });
                }
                self.accepted += 1;
                self.queue.push_back(packet.clone());
                Ok(SendStep::Accepted)
            }
            None => {
                self.draining = true;
                Ok(SendStep::Accepted)
            }
        }
    }

    fn receive(&mut self) -> Result<ReceiveStep, DecodeFailure> {
        match self.queue.pop_front() {
            Some(packet) => {
                let layout = FrameLayout::compute(
                    PixelFormat::Nv12,
                    Dimensions::new(64, 64).expect("dims"),
                    64,
                )
                .expect("layout");
                let non_reference = packet.data.get(4).copied().unwrap_or(0) != 0;
                Ok(ReceiveStep::Frame(Box::new(DecodedFrame {
                    layout,
                    data: vec![0u8; layout.total_len()],
                    pts: Some(packet.pts),
                    duration: packet.duration,
                    reference: if non_reference {
                        ReferenceKind::NonReference
                    } else {
                        ReferenceKind::Reference
                    },
                })))
            }
            None if self.draining => Ok(ReceiveStep::EndOfStream),
            None => Ok(ReceiveStep::NeedMoreInput),
        }
    }

    fn flush(&mut self) {
        self.queue.clear();
        self.draining = false;
    }
}

impl DecoderFactory for FakeFactory {
    type Decoder = FakeDecoder;

    fn open(&mut self, request: &DecoderRequest) -> Result<Self::Decoder, DecodeFailure> {
        self.state.lock().expect("lock").opens.push(request.hw);
        let software = |fallback_from| FakeDecoder {
            backend: DecodeBackend::Software { fallback_from },
            fail_after: None,
            accepted: 0,
            queue: VecDeque::new(),
            draining: false,
        };
        match request.hw {
            HwRequest::Software => Ok(software(None)),
            HwRequest::Prefer(accel) | HwRequest::Require(accel) => match self.mode {
                HwMode::Works => Ok(FakeDecoder {
                    backend: DecodeBackend::Hardware(accel),
                    fail_after: None,
                    accepted: 0,
                    queue: VecDeque::new(),
                    draining: false,
                }),
                HwMode::FailOpen => Err(DecodeFailure::HardwareUnavailable {
                    accel,
                    message: "no device".into(),
                }),
                HwMode::DeclaredFallback => Ok(software(Some(accel))),
                HwMode::FailMidStream { after_packets } => Ok(FakeDecoder {
                    backend: DecodeBackend::Hardware(accel),
                    fail_after: Some(after_packets),
                    accepted: 0,
                    queue: VecDeque::new(),
                    draining: false,
                }),
            },
        }
    }
}

/// Source reader that can be switched to "piece not arrived" to
/// starve playback on demand.
struct FlakyReader {
    inner: MemoryReader,
    unavailable: Arc<AtomicBool>,
}

impl SourceRangeReader for FlakyReader {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> telaneutra_source::Result<usize> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(SourceError::PieceUnavailable { piece: 42 });
        }
        self.inner.read_at(offset, buf)
    }
}

fn mono_ms(ms: i64) -> MonotonicInstant {
    MonotonicInstant::from_nanos(ms * 1_000_000)
}

fn test_config() -> PlayerConfig {
    PlayerConfig {
        buffer: BufferPolicy::new(
            TimeDelta::from_millis(120),
            TimeDelta::from_millis(400),
            TimeDelta::from_millis(120),
            TimeDelta::from_secs(1),
        )
        .expect("policy"),
        scheduler: SchedulerConfig {
            max_queued: 64,
            ..SchedulerConfig::default()
        },
        frame_pool_capacity: 72,
        hw: HwPolicy::Prefer(HwAccel::Vaapi),
        subtitles: SubtitlePolicy::Auto {
            preferred_languages: vec!["eng".into()],
        },
        ..PlayerConfig::default()
    }
}

fn presented_at_pts(
    frame: &telaneutra_video::FrameLease<telaneutra_video::Submitted>,
    _request: telaneutra_video::present::PresentRequest,
) -> PresentFeedback {
    PresentFeedback::presented(frame.pts(), 1)
}

// ---------- tests ----------

#[test]
fn ttff_present_feedback_and_subtitle_autoselect() {
    let bytes = build_mkv(3, &[]);
    let factory = FakeFactory::new(HwMode::Works);
    let player = Player::new(test_config(), factory).expect("player");
    let player = match player.open(MemoryReader::from(bytes), mono_ms(0)) {
        Ok(player) => player,
        Err((_, err)) => panic!("open: {err}"),
    };
    // Preferred language (eng) beats container default (por).
    assert_eq!(player.selected_subtitle(), Some(4));
    let media = player.media().expect("media");
    assert_eq!(media.subtitle_tracks.len(), 2);
    assert_eq!(media.audio_tracks.len(), 1);
    assert_eq!(media.duration, Some(Timestamp::from_secs(3)));

    let mut player = match player.pump(mono_ms(30)) {
        Ok(BufferingPump::Playing(player, outcome)) => {
            assert!(outcome.buffered >= TimeDelta::from_millis(120));
            assert!(outcome.buffered.as_nanos() >= 120_000_000);
            player
        }
        Ok(BufferingPump::Buffering(_, outcome)) => {
            panic!("should be playing, buffered {:?}", outcome.buffered)
        }
        Ok(BufferingPump::Ended(_, _)) => panic!("ended early"),
        Err((_, err)) => panic!("pump: {err}"),
    };

    // First frame presents at its pts; TTFF is open->presented.
    let mut presenter = presented_at_pts;
    match player.present_next(mono_ms(30), &mut presenter) {
        PresentNextOutcome::Completed(PresentCompletion::Presented { ttff, .. }) => {
            assert_eq!(ttff, Some(TimeDelta::from_millis(30)));
        }
        other => panic!("expected presented, got {other:?}"),
    }
    let metrics = player.metrics(mono_ms(30));
    assert_eq!(metrics.ttff, Some(TimeDelta::from_millis(30)));
    assert_eq!(metrics.frames_presented, 1);
    assert_eq!(
        metrics.backend,
        Some(DecodeBackend::Hardware(HwAccel::Vaapi))
    );
    assert_eq!(metrics.hw_fallbacks, 0);
    assert!(metrics.bytes_read > 0);
    assert_eq!(
        metrics.frame_bytes_copied, 0,
        "decoder buffer adopted, not copied"
    );
    // The single AAC track is selected by default and demuxed
    // for the host, not skipped.
    assert!(metrics.audio_packets_demuxed >= 1);
    assert_eq!(metrics.audio_packets_skipped, 0);

    // English cue is on screen; Portuguese cue was never demuxed.
    let cue = player.active_cue(mono_ms(30)).expect("cue");
    assert_eq!(cue.track, 4);
    assert_eq!(cue.text, "subtitle 0");

    let events = player.take_events();
    assert!(events.iter().any(|e| matches!(
        e,
        PlayerEvent::FirstFramePresented { ttff } if *ttff == TimeDelta::from_millis(30)
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        PlayerEvent::BackendSelected {
            backend: DecodeBackend::Hardware(HwAccel::Vaapi)
        }
    )));
}

#[test]
fn buffer_target_bounds_demux_ahead() {
    let bytes = build_mkv(10, &[]);
    let mut config = test_config();
    config.buffer = BufferPolicy::new(
        TimeDelta::from_millis(120),
        TimeDelta::from_millis(200),
        TimeDelta::from_millis(120),
        TimeDelta::from_millis(200),
    )
    .expect("policy");
    let mut player = AnyPlayer::new(config, FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    let outcome = player.pump(mono_ms(0)).expect("pump");
    assert_eq!(player.state(), StateKind::Playing);
    // 200 ms target at 40 ms/frame: 5 frames, not the whole file.
    assert_eq!(outcome.queued_frames, 5);
    assert_eq!(outcome.buffered, TimeDelta::from_millis(200));
    assert!(outcome.buffer_full);
    let metrics = player.metrics(mono_ms(0));
    assert_eq!(metrics.packets_demuxed, 5);
    assert!((metrics.buffered_seconds() - 0.2).abs() < 1e-9);
}

#[test]
fn seek_generation_preroll_and_stale_feedback() {
    let bytes = build_mkv(4, &[]);
    let mut player =
        AnyPlayer::new(test_config(), FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    player.pump(mono_ms(0)).expect("pump");
    assert_eq!(player.state(), StateKind::Playing);
    let generation_before = player.generation();

    // Take a ticket, then seek away: its feedback must go stale.
    let ticket = match player.on_vsync(mono_ms(0)) {
        telaneutra_player::VsyncOutcome::Present(ticket) => ticket,
        other => panic!("expected present, got {other:?}"),
    };
    player
        .seek(Timestamp::from_millis(2050), mono_ms(100))
        .expect("seek");
    assert_eq!(player.state(), StateKind::Seeking);
    assert!(player.generation() > generation_before);
    match player.complete_present(
        ticket,
        PresentFeedback::presented(Timestamp::ZERO, 1),
        mono_ms(110),
    ) {
        Ok(PresentCompletion::Stale { generation }) => {
            assert_eq!(generation, generation_before);
        }
        other => panic!("expected stale, got {other:?}"),
    }
    assert_eq!(player.metrics(mono_ms(110)).stale_feedback, 1);
    assert_eq!(player.metrics(mono_ms(110)).frames_presented, 0);

    // Pump drives seeking -> buffering -> playing in one call.
    player.pump(mono_ms(120)).expect("seek pump");
    assert_eq!(player.state(), StateKind::Playing);
    // Frame at 2000 was preroll-dropped; 2040 covers the 2050 target.
    assert_eq!(player.metrics(mono_ms(120)).frames_dropped_preroll, 1);
    assert_eq!(
        player.position_at(mono_ms(120)),
        Timestamp::from_millis(2050)
    );

    let mut presenter = presented_at_pts;
    match player.present_next(mono_ms(120), &mut presenter) {
        PresentNextOutcome::Completed(PresentCompletion::Presented {
            receipt,
            seek_latency,
            ..
        }) => {
            assert_eq!(receipt.pts, Timestamp::from_millis(2040));
            // Seek at 100 ms, first presented frame at 120 ms.
            assert_eq!(seek_latency, Some(TimeDelta::from_millis(20)));
        }
        other => panic!("expected presented, got {other:?}"),
    }
    let metrics = player.metrics(mono_ms(120));
    assert_eq!(metrics.seek_count, 1);
    assert_eq!(metrics.last_seek_latency, Some(TimeDelta::from_millis(20)));

    // Out-of-range seek is typed and leaves the player playing.
    assert!(matches!(
        player.seek(Timestamp::from_secs(99), mono_ms(130)),
        Err(PlayerError::SeekOutOfRange { .. })
    ));
    assert_eq!(player.state(), StateKind::Playing);
}

#[test]
fn stall_starves_then_resumes_with_hysteresis() {
    let bytes = build_mkv(4, &[]);
    let unavailable = Arc::new(AtomicBool::new(false));
    let reader = FlakyReader {
        inner: MemoryReader::from(bytes),
        unavailable: Arc::clone(&unavailable),
    };
    let player = Player::new(test_config(), FakeFactory::new(HwMode::Works)).expect("player");
    let player = match player.open(reader, mono_ms(0)) {
        Ok(player) => player,
        Err((_, err)) => panic!("open: {err}"),
    };
    let mut player = match player.pump(mono_ms(0)) {
        Ok(BufferingPump::Playing(player, _)) => player,
        Ok(_) => panic!("should be playing"),
        Err((_, err)) => panic!("pump: {err}"),
    };
    // One second buffered (cluster 0). Starve the source, then play
    // the buffer out frame by frame.
    unavailable.store(true, Ordering::SeqCst);
    let mut presenter = presented_at_pts;
    for frame in 0..25 {
        match player.present_next(mono_ms(frame * 40), &mut presenter) {
            PresentNextOutcome::Completed(PresentCompletion::Presented { .. }) => {}
            other => panic!("frame {frame}: {other:?}"),
        }
    }
    // At the buffer edge with the source unavailable: stall, counted.
    let mut player = match player.pump(mono_ms(1000)) {
        Ok(PlayingPump::Buffering(player, outcome)) => {
            assert!(outcome.would_block);
            player
        }
        Ok(_) => panic!("should be stalled/buffering"),
        Err((_, err)) => panic!("pump: {err}"),
    };
    assert_eq!(
        player.buffer_reason(),
        Some(telaneutra_player::BufferReason::Stall)
    );
    assert_eq!(player.metrics(mono_ms(1000)).stalls, 1);

    // Still unavailable: pump reports would_block, stays buffering.
    match player.pump(mono_ms(1100)) {
        Ok(BufferingPump::Buffering(p, outcome)) => {
            assert!(outcome.would_block);
            player = p;
        }
        Ok(_) => panic!("should stay buffering"),
        Err((_, err)) => panic!("pump: {err}"),
    }

    // Source returns 500 ms after the stall began; resume threshold
    // (400 ms) is above startup (120 ms), and stall duration is exact.
    unavailable.store(false, Ordering::SeqCst);
    let mut player = match player.pump(mono_ms(1500)) {
        Ok(BufferingPump::Playing(player, outcome)) => {
            assert!(outcome.buffered >= TimeDelta::from_millis(400));
            player
        }
        Ok(_) => panic!("should resume"),
        Err((_, err)) => panic!("pump: {err}"),
    };
    let metrics = player.metrics(mono_ms(1500));
    assert_eq!(metrics.stall_duration, TimeDelta::from_millis(500));
    // Playback continues where it starved: frame at 1000 ms.
    match player.present_next(mono_ms(1500), &mut presenter) {
        PresentNextOutcome::Completed(PresentCompletion::Presented { receipt, .. }) => {
            assert_eq!(receipt.pts, Timestamp::from_millis(1000));
        }
        other => panic!("expected presented, got {other:?}"),
    }
    let events = player.take_events();
    assert!(events.iter().any(|e| matches!(
        e,
        PlayerEvent::StallEnded { duration } if *duration == TimeDelta::from_millis(500)
    )));
}

#[test]
fn late_non_reference_frame_is_dropped() {
    // Frame at 40 ms is disposable; present frame 0, then jump the
    // clock past the disposable frame's whole interval.
    let bytes = build_mkv(2, &[40]);
    let mut player =
        AnyPlayer::new(test_config(), FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    player.pump(mono_ms(0)).expect("pump");
    let mut presenter = presented_at_pts;
    match player.present_next(mono_ms(0), &mut presenter) {
        PresentNextOutcome::Completed(PresentCompletion::Presented { receipt, .. }) => {
            assert_eq!(receipt.pts, Timestamp::ZERO);
        }
        other => panic!("expected presented, got {other:?}"),
    }
    match player.present_next(mono_ms(500), &mut presenter) {
        PresentNextOutcome::Completed(PresentCompletion::Presented { receipt, .. }) => {
            // Disposable 40 ms frame dropped; reference 80 ms frame
            // presented late instead of breaking the chain.
            assert_eq!(receipt.pts, Timestamp::from_millis(80));
        }
        other => panic!("expected presented, got {other:?}"),
    }
    let metrics = player.metrics(mono_ms(500));
    assert_eq!(metrics.frames_dropped_late, 1);
    let events = player.take_events();
    assert!(events.iter().any(|e| matches!(
        e,
        PlayerEvent::FrameDropped { pts } if *pts == Timestamp::from_millis(40)
    )));
}

#[test]
fn hw_fallback_at_open_is_explicit() {
    for mode in [HwMode::FailOpen, HwMode::DeclaredFallback] {
        let bytes = build_mkv(2, &[]);
        let mut player = AnyPlayer::new(test_config(), FakeFactory::new(mode)).expect("player");
        player
            .open(MemoryReader::from(bytes), mono_ms(0))
            .expect("open falls back");
        player.pump(mono_ms(0)).expect("pump");
        assert_eq!(player.state(), StateKind::Playing);
        let metrics = player.metrics(mono_ms(0));
        assert_eq!(metrics.hw_fallbacks, 1, "mode {mode:?}");
        assert_eq!(
            metrics.backend,
            Some(DecodeBackend::Software {
                fallback_from: Some(HwAccel::Vaapi)
            })
        );
        let events = player.take_events();
        assert!(
            events.iter().any(|e| matches!(
                e,
                PlayerEvent::HwFallback {
                    from: HwAccel::Vaapi,
                    ..
                }
            )),
            "mode {mode:?} events {events:?}"
        );
    }
}

#[test]
fn hw_require_fails_typed_instead_of_falling_back() {
    let bytes = build_mkv(2, &[]);
    let mut config = test_config();
    config.hw = HwPolicy::Require(HwAccel::Vaapi);
    let player = Player::new(config, FakeFactory::new(HwMode::FailOpen)).expect("player");
    match player.open(MemoryReader::from(bytes), mono_ms(0)) {
        Ok(_) => panic!("require must not fall back"),
        Err((player, err)) => {
            assert_eq!(player.state(), StateKind::Idle);
            assert!(matches!(
                err,
                PlayerError::Decode(DecodeFailure::HardwareUnavailable {
                    accel: HwAccel::Vaapi,
                    ..
                })
            ));
        }
    }
}

#[test]
fn hw_failure_mid_stream_recovers_in_software() {
    let bytes = build_mkv(3, &[]);
    let mut player = AnyPlayer::new(
        test_config(),
        FakeFactory::new(HwMode::FailMidStream { after_packets: 3 }),
    )
    .expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    let generation_before = player.generation();
    player.pump(mono_ms(0)).expect("pump recovers");
    assert_eq!(player.state(), StateKind::Playing);
    assert!(player.generation() > generation_before);
    let metrics = player.metrics(mono_ms(0));
    assert_eq!(metrics.hw_fallbacks, 1);
    assert_eq!(metrics.hw_recoveries, 1);
    assert_eq!(
        metrics.backend,
        Some(DecodeBackend::Software {
            fallback_from: Some(HwAccel::Vaapi)
        })
    );
    // Playback still presents from the start after recovery re-seek.
    let mut presenter = presented_at_pts;
    match player.present_next(mono_ms(0), &mut presenter) {
        PresentNextOutcome::Completed(PresentCompletion::Presented { receipt, .. }) => {
            assert_eq!(receipt.pts, Timestamp::ZERO);
        }
        other => panic!("expected presented, got {other:?}"),
    }
}

#[test]
fn subtitle_runtime_selection_validates_and_clears_cues() {
    let bytes = build_mkv(3, &[]);
    let mut player =
        AnyPlayer::new(test_config(), FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    player.pump(mono_ms(0)).expect("pump");
    assert_eq!(player.selected_subtitle(), Some(4));
    assert_eq!(
        player.active_cue(mono_ms(0)).expect("cue").text,
        "subtitle 0"
    );

    // Unknown / non-subtitle tracks are typed errors.
    assert!(matches!(
        player.select_subtitle(Some(99)),
        Err(PlayerError::UnknownSubtitleTrack(99))
    ));
    assert!(matches!(
        player.select_subtitle(Some(1)),
        Err(PlayerError::UnknownSubtitleTrack(1))
    ));

    // Switching clears the old track's cues; the new track's cues
    // arrive as demux proceeds into the next cluster.
    player.select_subtitle(Some(3)).expect("select por");
    assert_eq!(player.selected_subtitle(), Some(3));
    assert!(player.active_cue(mono_ms(0)).is_none());
    player
        .seek(Timestamp::from_millis(1000), mono_ms(10))
        .expect("seek");
    player.pump(mono_ms(10)).expect("pump");
    assert_eq!(player.state(), StateKind::Playing);
    let cue = player.active_cue(mono_ms(10)).expect("por cue");
    assert_eq!(cue.track, 3);
    assert_eq!(cue.text, "legenda 1000");

    player.select_subtitle(None).expect("off");
    assert_eq!(player.selected_subtitle(), None);
    assert!(player.active_cue(mono_ms(10)).is_none());
}

#[test]
fn pause_play_and_end_of_stream() {
    let bytes = build_mkv(1, &[]);
    let mut player =
        AnyPlayer::new(test_config(), FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    player.pump(mono_ms(0)).expect("pump");
    assert_eq!(player.state(), StateKind::Playing);

    player.pause(mono_ms(200)).expect("pause");
    assert_eq!(player.state(), StateKind::Paused);
    assert_eq!(
        player.position_at(mono_ms(5000)),
        Timestamp::from_millis(200)
    );
    // Vsync while paused presents nothing.
    assert!(matches!(
        player.on_vsync(mono_ms(5000)),
        telaneutra_player::VsyncOutcome::Idle { .. }
    ));
    player.play(mono_ms(5000)).expect("play");
    assert_eq!(player.state(), StateKind::Playing);
    assert_eq!(
        player.position_at(mono_ms(5000)),
        Timestamp::from_millis(200)
    );

    // Drain the single cluster: present every frame, then pump ends.
    let mut presenter = presented_at_pts;
    let mut presented = 0;
    for step in 0..40 {
        player.pump(mono_ms(5000 + step * 40)).expect("pump");
        match player.present_next(mono_ms(5000 + step * 40), &mut presenter) {
            PresentNextOutcome::Completed(PresentCompletion::Presented { .. }) => {
                presented += 1;
            }
            PresentNextOutcome::Idle { .. } => break,
            other => panic!("unexpected {other:?}"),
        }
        if player.state() == StateKind::Idle {
            break;
        }
    }
    // Frames before the pause point were dropped late or presented;
    // the stream must terminate in idle with an Ended event.
    player.pump(mono_ms(9000)).expect("final pump");
    assert_eq!(player.state(), StateKind::Idle);
    assert!(presented > 0);
    let events = player.take_events();
    assert!(events.iter().any(|e| matches!(e, PlayerEvent::Ended)));
    let metrics = player.metrics(mono_ms(9000));
    assert_eq!(metrics.backend, None);
    assert!(metrics.bytes_read > 0, "byte count retained after end");
}

#[test]
fn presenter_dropped_feedback_is_counted_not_credited_as_ttff() {
    let bytes = build_mkv(2, &[]);
    let mut player =
        AnyPlayer::new(test_config(), FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    player.pump(mono_ms(0)).expect("pump");
    let mut dropper = |_frame: &telaneutra_video::FrameLease<telaneutra_video::Submitted>,
                       _request: telaneutra_video::present::PresentRequest| {
        PresentFeedback::dropped()
    };
    match player.present_next(mono_ms(10), &mut dropper) {
        PresentNextOutcome::Completed(PresentCompletion::Dropped { .. }) => {}
        other => panic!("expected dropped, got {other:?}"),
    }
    let metrics = player.metrics(mono_ms(10));
    assert_eq!(metrics.frames_dropped_by_presenter, 1);
    assert_eq!(metrics.ttff, None, "dropped frame is not TTFF");
    assert_eq!(PresentFeedback::dropped().outcome, PresentOutcome::Dropped);
}

#[test]
fn full_queue_satisfies_buffering_when_threshold_exceeds_queue_span() {
    // Regression: 12 queued frames at 40 ms span 480 ms, below the
    // 750 ms startup threshold. Buffering must start playing on a
    // full queue instead of deadlocking (presenting is the only way
    // to drain it and demux further).
    let bytes = build_mkv(4, &[]);
    let mut config = test_config();
    config.buffer = BufferPolicy::new(
        TimeDelta::from_millis(750),
        TimeDelta::from_secs(3),
        TimeDelta::from_millis(750),
        TimeDelta::from_secs(10),
    )
    .expect("policy");
    config.scheduler.max_queued = 12;
    config.frame_pool_capacity = 16;
    let mut player = AnyPlayer::new(config, FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    let outcome = player.pump(mono_ms(0)).expect("pump");
    assert_eq!(player.state(), StateKind::Playing);
    assert_eq!(outcome.queued_frames, 12);
    assert!(outcome.buffered < TimeDelta::from_millis(750));
}

#[test]
fn byte_budget_floor_starts_playback_on_two_huge_frames() {
    // Scaled-down 4K P010: the fake frame is 64x64 NV12 (6,144
    // bytes) and the budget holds 2.7 frames, the same ratio as
    // 64 MiB against a 24,883,200-byte 4K P010 frame. The
    // scheduler's size-blind floor would queue four frames
    // (~94.9 MiB at 4K) before the budget binds; the player's
    // byte-aware floor queues two (~47.5 MiB), counts that as a
    // full queue for startup, and does not decode a third frame
    // to park against it.
    let frame_bytes = 64 * 64 * 3 / 2;
    let bytes = build_mkv(4, &[]);
    let mut config = test_config();
    config.buffer = BufferPolicy::new(
        TimeDelta::from_millis(750),
        TimeDelta::from_secs(3),
        TimeDelta::from_millis(750),
        TimeDelta::from_secs(10),
    )
    .expect("policy");
    config.scheduler.max_queued = 32;
    config.scheduler.max_queued_bytes = frame_bytes * 27 / 10;
    config.frame_pool_capacity = 36;
    let mut player = AnyPlayer::new(config, FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    let outcome = player.pump(mono_ms(0)).expect("pump");
    // Two 40 ms frames span 80 ms, far below the 750 ms startup
    // threshold: playback starts because the queue is full under
    // the byte budget, not because the threshold was met.
    assert_eq!(player.state(), StateKind::Playing);
    assert_eq!(outcome.queued_frames, 2);
    assert!(outcome.buffer_full);
    assert!(outcome.buffered < TimeDelta::from_millis(750));
    // No third frame was decoded to wait as pending.
    assert_eq!(player.metrics(mono_ms(0)).frames_decoded, 2);

    // Presenting one frame makes room for exactly one more.
    let mut presenter = presented_at_pts;
    match player.present_next(mono_ms(0), &mut presenter) {
        PresentNextOutcome::Completed(PresentCompletion::Presented { .. }) => {}
        other => panic!("expected presented, got {other:?}"),
    }
    let outcome = player.pump(mono_ms(0)).expect("pump");
    assert_eq!(outcome.queued_frames, 2);
    assert_eq!(player.metrics(mono_ms(0)).frames_decoded, 3);
}

// ---------- audio selection / demux ----------

fn two_audio_tracks() -> Vec<u8> {
    build_mkv_with_audio(
        6,
        &[],
        &[(5, "A_EAC3", "eng", true), (6, "A_AC3", "por", false)],
    )
}

#[test]
fn audio_preferred_language_selected_and_demuxed() {
    let mut config = test_config();
    config.audio = AudioPolicy::Auto {
        preferred_languages: vec!["por".into()],
    };
    let mut player = AnyPlayer::new(config, FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(two_audio_tracks()), mono_ms(0))
        .expect("open");
    // Preferred language beats the container default.
    let selected = player.selected_audio().expect("audio selected");
    assert_eq!(selected.track.number, 6);
    assert_eq!(selected.codec, Some(AudioCodec::Ac3));
    assert_eq!(selected.track.sample_rate, Some(48_000));
    assert_eq!(selected.track.channels, Some(2));
    assert!(
        player.take_events().iter().any(|e| matches!(
            e,
            PlayerEvent::AudioSelected {
                track: Some(6),
                codec: Some(AudioCodec::Ac3)
            }
        )),
        "AudioSelected event"
    );
    player.pump(mono_ms(0)).expect("pump");
    let packets = player.take_audio_packets();
    assert!(!packets.is_empty(), "selected track packets demuxed");
    assert!(packets.iter().all(|p| p.track == 6 && p.data == b"audio"));
    assert_eq!(packets[0].pts, Timestamp::ZERO);
    // Queue drains: a second take is empty until more demux.
    assert!(player.take_audio_packets().is_empty());
    let metrics = player.metrics(mono_ms(0));
    assert!(metrics.audio_packets_demuxed >= 1);
    // The non-selected track was skipped unread.
    assert!(metrics.audio_packets_skipped >= 1);
    assert_eq!(metrics.audio_packets_dropped, 0);
}

#[test]
fn audio_off_and_undecodable_are_declared_not_silent() {
    // Off: nothing selected, nothing read, packets counted skipped.
    let mut config = test_config();
    config.audio = AudioPolicy::Off;
    let mut player = AnyPlayer::new(config, FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(two_audio_tracks()), mono_ms(0))
        .expect("open");
    assert!(player.selected_audio().is_none());
    player.pump(mono_ms(0)).expect("pump");
    assert!(player.take_audio_packets().is_empty());
    let metrics = player.metrics(mono_ms(0));
    assert_eq!(metrics.audio_packets_demuxed, 0);
    assert!(metrics.audio_packets_skipped >= 1);

    // Undecodable-only container: the track is still selected
    // with codec None so the host can say why there is no sound.
    let bytes = build_mkv_with_audio(3, &[], &[(5, "A_TRUEHD", "eng", true)]);
    let mut player =
        AnyPlayer::new(test_config(), FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(bytes), mono_ms(0))
        .expect("open");
    let selected = player.selected_audio().expect("selected despite gap");
    assert_eq!(selected.track.number, 5);
    assert_eq!(selected.codec, None);
    assert!(player.take_events().iter().any(|e| matches!(
        e,
        PlayerEvent::AudioSelected {
            track: Some(5),
            codec: None
        }
    )));
}

#[test]
fn audio_seek_clears_queue_and_drops_preroll() {
    let mut config = test_config();
    config.audio = AudioPolicy::Auto {
        preferred_languages: vec!["por".into()],
    };
    let mut player = AnyPlayer::new(config, FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(two_audio_tracks()), mono_ms(0))
        .expect("open");
    player.pump(mono_ms(0)).expect("pump");
    let generation_before = player.generation();
    // Seek without draining: pre-seek packets must not survive.
    player
        .seek(Timestamp::from_secs(3), mono_ms(10))
        .expect("seek");
    assert!(player.generation() > generation_before);
    player.pump(mono_ms(10)).expect("pump after seek");
    let packets = player.take_audio_packets();
    assert!(!packets.is_empty(), "audio resumes after seek");
    assert!(
        packets
            .iter()
            .all(|p| p.pts >= Timestamp::from_secs(3) && p.generation == player.generation()),
        "only post-target packets of the new generation: {packets:?}"
    );
}

#[test]
fn audio_runtime_switch_and_off() {
    let mut config = test_config();
    config.audio = AudioPolicy::Auto {
        preferred_languages: vec!["por".into()],
    };
    let mut player = AnyPlayer::new(config, FakeFactory::new(HwMode::Works)).expect("player");
    player
        .open(MemoryReader::from(two_audio_tracks()), mono_ms(0))
        .expect("open");
    player.pump(mono_ms(0)).expect("pump");
    let _ = player.take_audio_packets();
    // Advance to 1 s; demux runs ahead to the buffer target.
    player.pump(mono_ms(1_000)).expect("pump");
    let _ = player.take_audio_packets();

    // Switch to the English track with demux already ahead of
    // the playhead: queued por packets are gone and catch-up
    // rewinds demux so the new track's packets start at the
    // playhead, not at the demux cursor.
    let playhead = player.position_at(mono_ms(1_000));
    player
        .select_audio(Some(5), mono_ms(1_000))
        .expect("switch");
    assert_eq!(player.selected_audio().map(|a| a.track.number), Some(5));
    assert_eq!(
        player.selected_audio().and_then(|a| a.codec),
        Some(AudioCodec::Eac3)
    );
    player.pump(mono_ms(1_000)).expect("pump");
    let packets = player.take_audio_packets();
    assert!(!packets.is_empty(), "catch-up demuxed the new track");
    assert!(
        packets.iter().all(|p| p.track == 5),
        "only switched-track packets: {packets:?}"
    );
    assert_eq!(
        packets[0].pts, playhead,
        "first packet at the playhead, not the demux cursor: {packets:?}"
    );

    // Unknown track is typed; off stops demuxing audio entirely.
    assert!(matches!(
        player.select_audio(Some(99), mono_ms(1_000)),
        Err(PlayerError::UnknownAudioTrack(99))
    ));
    player.select_audio(None, mono_ms(1_000)).expect("off");
    assert!(player.selected_audio().is_none());
    let demuxed_before = player.metrics(mono_ms(1_000)).audio_packets_demuxed;
    player.pump(mono_ms(2_000)).expect("pump");
    assert!(player.take_audio_packets().is_empty());
    assert_eq!(
        player.metrics(mono_ms(2_000)).audio_packets_demuxed,
        demuxed_before
    );
    // Stop returns to idle with no packets left behind.
    player.stop();
    assert_eq!(player.state(), StateKind::Idle);
    assert!(player.take_audio_packets().is_empty());
    assert!(player.selected_audio().is_none());
}
