//! Headless playback E2E: a locally generated legal MKV (ffmpeg
//! `testsrc` + sine + SRT subtitle, no protected content) served as
//! torrent pieces by `FakeSession`, decoded by the real FFmpeg
//! pipeline, converted to RGBA, drawn through risco's offscreen
//! composition, and acked back — the same loop the shell runs, minus
//! the window. Play/pause/seek/subtitle/stop and a mid-play stall
//! are driven through the engine commands and asserted on frames
//! (hash + pixel), snapshots and metrics.
//!
//! Gated on `TELANEUTRA_PLAYBACK_E2E=1` because it needs the ffmpeg CLI to
//! generate the fixture and an LGPL FFmpeg for telaneutra-decode to load
//! (a GPL system build is refused by design). Point
//! `TELANEUTRA_AVCODEC_PATH`/`TELANEUTRA_AVUTIL_PATH` at LGPL libraries when the
//! system ones are GPL:
//!
//! ```sh
//! TELANEUTRA_PLAYBACK_E2E=1 TELANEUTRA_AVCODEC_PATH=.../libavcodec.so.63 \
//!   TELANEUTRA_AVUTIL_PATH=.../libavutil.so.61 \
//!   forge test -p telaneutra-ui --test playback_e2e -- --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use telaneutra_core::HardwareDecoding;
use telaneutra_player::{FfmpegDecoderFactory, StateKind};
use telaneutra_source::{InfoHash, MemoryReader, RangeReader, Result as SourceResult, SourceError};
use telaneutra_torrent::{CacheConfig, FakeSession, FakeTorrent, TorrentConfig};
use telaneutra_ui::audio::{AudioDeps, AudioHandle, AudioStatus};
use telaneutra_ui::playback::{
    ChoiceSource, EngineDeps, OpenOptions, PlaybackCommand, PlaybackConfig, PlaybackEvent,
    Snapshot, StreamChoice, spawn_with,
};
use telaneutra_video::time::{TimeDelta, Timestamp};

fn enabled() -> bool {
    std::env::var_os("TELANEUTRA_PLAYBACK_E2E").is_some_and(|v| v == "1")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "telaneutra-playback-e2e-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Generate the fixture MKV with the ffmpeg CLI. Returns its bytes.
fn generate_mkv(dir: &Path, seconds: u32) -> Vec<u8> {
    let srt = dir.join("subs.srt");
    std::fs::write(
        &srt,
        "1\n00:00:00,500 --> 00:00:03,500\nola legenda\n\n\
         2\n00:00:04,000 --> 00:00:07,500\nsegunda legenda\n",
    )
    .unwrap();
    let out = dir.join("testsrc.mkv");
    let status = std::process::Command::new("ffmpeg")
        // The CLI must use its own libraries: LD_LIBRARY_PATH may
        // point at the LGPL decode libs, which lack encoders.
        .env_remove("LD_LIBRARY_PATH")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={seconds}:size=320x180:rate=25"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={seconds}"),
            "-i",
            srt.to_str().unwrap(),
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:s",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "25",
            "-c:a",
            "aac",
            "-c:s",
            "srt",
            "-metadata:s:s:0",
            "language=por",
            out.to_str().unwrap(),
        ])
        .status()
        .expect("ffmpeg CLI available");
    assert!(status.success(), "ffmpeg fixture generation failed");
    std::fs::read(&out).unwrap()
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

struct Harness {
    commands: Sender<PlaybackCommand>,
    events: Receiver<PlaybackEvent>,
    frames: Vec<(Timestamp, u64)>,
    snapshots: Vec<Snapshot>,
    offscreen: risco::Offscreen,
    texture: Option<(risco::Texture, risco::Image)>,
    last_center: Option<[u8; 4]>,
    /// Draw through risco offscreen per frame (pixel proof). The
    /// stall test turns this off: debug-build soft rendering is
    /// slower than realtime and would mask the stall with presenter
    /// lag; hash + ack still exercise the present loop.
    draw_frames: bool,
}

impl Harness {
    fn new(commands: Sender<PlaybackCommand>, events: Receiver<PlaybackEvent>) -> Self {
        Self {
            commands,
            events,
            frames: Vec::new(),
            snapshots: Vec::new(),
            offscreen: risco::Offscreen::new(320, 180).unwrap(),
            texture: None,
            last_center: None,
            draw_frames: true,
        }
    }

    /// Drain events for up to `wait`, presenting every frame through
    /// the risco offscreen composition and acking it, exactly like
    /// the shell. Returns false on Ended/Failed (recorded in panic
    /// messages by callers that do not expect them).
    fn pump_events(&mut self, wait: Duration) -> Result<(), String> {
        let deadline = Instant::now() + wait;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            match self.events.recv_timeout(remaining) {
                Ok(PlaybackEvent::Frame(frame)) => {
                    assert_eq!([frame.image.width, frame.image.height], [320, 180]);
                    let hash = fnv1a(&frame.image.data);
                    if self.draw_frames {
                        // Draw 1:1 through risco and read the center pixel
                        // back: conversion + texture + composition proof.
                        // risco updates a texture only through the image
                        // it was created from: keep one persistent image.
                        match &mut self.texture {
                            Some((texture, image)) => {
                                image.pixels_mut().copy_from_slice(&frame.image.data);
                                self.offscreen.update_texture(*texture, image).unwrap();
                            }
                            None => {
                                let image = risco::Image::from_vec(
                                    frame.image.width,
                                    frame.image.height,
                                    frame.image.data.clone(),
                                )
                                .unwrap();
                                let texture = self.offscreen.create_texture(&image).unwrap();
                                self.texture = Some((texture, image));
                            }
                        }
                        let texture = self.texture.as_ref().unwrap().0;
                        let mut textured = risco::TexturedBatch::default();
                        textured
                            .draw_image(
                                texture,
                                risco::Rect::new(0., 0., 320., 180.),
                                [255, 255, 255, 255],
                            )
                            .unwrap();
                        let overlay = risco::Batch::default();
                        self.offscreen
                            .draw_composition(&risco::Composition {
                                clear: [0, 0, 0, 255],
                                camera: risco::Camera::default(),
                                layers: [
                                    risco::Layer::TexturedFlat(&textured),
                                    risco::Layer::Flat(&overlay),
                                ],
                            })
                            .unwrap();
                        let center = self.offscreen.pixel(160, 90).unwrap();
                        let frame_center = {
                            let i = (90 * 320 + 160) * 4;
                            [
                                frame.image.data[i],
                                frame.image.data[i + 1],
                                frame.image.data[i + 2],
                                frame.image.data[i + 3],
                            ]
                        };
                        for channel in 0..3 {
                            let delta = (i32::from(center[channel])
                                - i32::from(frame_center[channel]))
                            .abs();
                            assert!(
                                delta <= 2,
                                "offscreen center {center:?} vs frame center {frame_center:?}"
                            );
                        }
                        self.last_center = Some(center);
                    }
                    self.frames.push((frame.pts, hash));
                    self.commands
                        .send(PlaybackCommand::PresentAck {
                            seq: frame.seq,
                            presented: true,
                            recycle: frame.image.data,
                        })
                        .unwrap();
                }
                Ok(PlaybackEvent::Snapshot(snapshot)) => self.snapshots.push(*snapshot),
                Ok(PlaybackEvent::Ended { title }) => {
                    return Err(format!("ended: {title}"));
                }
                Ok(PlaybackEvent::Failed { message }) => return Err(message),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Ok(()),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("engine thread ended".to_owned());
                }
            }
        }
    }

    fn until(&mut self, what: &str, timeout: Duration, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + timeout;
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: frames={} last_snapshot={:?}",
                self.frames.len(),
                self.snapshots.last()
            );
            if let Err(message) = self.pump_events(Duration::from_millis(200)) {
                panic!("waiting for {what}: {message}");
            }
        }
    }

    fn last_snapshot(&self) -> &Snapshot {
        self.snapshots.last().expect("at least one snapshot")
    }
}

fn spawn_engine(
    dir: &Path,
    torrent: Option<Arc<dyn telaneutra_torrent::TorrentSession>>,
) -> (Sender<PlaybackCommand>, Receiver<PlaybackEvent>) {
    spawn_with(
        PlaybackConfig {
            cache_dir: dir.join("cache"),
            max_cache_bytes: None,
        },
        || {},
        EngineDeps {
            torrent,
            make_decoder: Box::new(|| {
                FfmpegDecoderFactory::load().map_err(|e| format!("FFmpeg unavailable: {e}"))
            }),
            // Real AAC decode through the provisioned FFmpeg,
            // rendered into the null sink: no device needed, and
            // the snapshot must report Playing.
            make_audio: Box::new(|config, epoch| {
                let production = AudioDeps::production();
                AudioHandle::spawn_with(
                    config,
                    epoch,
                    AudioDeps {
                        make_decoder: production.make_decoder,
                        open_output: Box::new(|| {
                            Ok(Box::new(telaneutra_audio::NullOutput::new(
                                telaneutra_audio::StreamFormat::stereo_48k(),
                            ))
                                as Box<dyn telaneutra_audio::AudioOutput>)
                        }),
                    },
                )
            }),
        },
    )
}

fn options() -> OpenOptions {
    OpenOptions {
        subtitles_enabled: true,
        subtitle_language: Some("por".to_owned()),
        audio_language: Some("por".to_owned()),
        volume: 1.0,
        hardware: HardwareDecoding::Off,
    }
}

#[test]
fn torrent_mkv_plays_pauses_seeks_and_stops_headless() {
    if !enabled() {
        eprintln!("skipped: set TELANEUTRA_PLAYBACK_E2E=1 (needs ffmpeg CLI + LGPL FFmpeg)");
        return;
    }
    let dir = temp_dir("torrent");
    let bytes = generate_mkv(&dir, 8);
    eprintln!("fixture MKV: {} bytes", bytes.len());

    let info_hash = InfoHash([7u8; 20]);
    let fake = FakeSession::new(TorrentConfig::new(CacheConfig::new(dir.join("fake-cache"))));
    fake.register(
        info_hash,
        FakeTorrent::new(16 * 1024, vec![("testsrc.mkv".to_owned(), bytes.clone())]),
    );
    let (commands, events) = spawn_engine(&dir, Some(Arc::new(fake)));
    let mut harness = Harness::new(commands, events);

    harness
        .commands
        .send(PlaybackCommand::Open {
            choice: StreamChoice {
                title: "testsrc torrent".to_owned(),
                detail: "fake swarm".to_owned(),
                meta: Default::default(),
                source: ChoiceSource::Torrent {
                    info_hash: info_hash.to_hex(),
                    file_idx: None,
                    filename: None,
                    sources: Vec::new(),
                },
            },
            options: options(),
        })
        .unwrap();

    // TTFF + first frames + subtitle cue + metrics.
    harness.until("30 presented frames", Duration::from_secs(20), |h| {
        h.frames.len() >= 30
    });
    let first_hash = harness.frames[0].1;
    assert_eq!(harness.frames[0].0, Timestamp::ZERO);
    assert!(
        harness.frames.iter().any(|(_, hash)| *hash != first_hash),
        "frames must change over time (testsrc moves)"
    );
    harness.until("subtitle cue", Duration::from_secs(10), |h| {
        h.snapshots
            .iter()
            .any(|s| s.cue.as_deref().is_some_and(|cue| cue.contains("legenda")))
    });
    let snapshot = harness.last_snapshot().clone();
    eprintln!(
        "snapshot: state={:?} pos={:.2}s buffered={:.2}s ttff={:?} presented={} cue={:?} subtitle={:?} torrent={:?}",
        snapshot.state,
        snapshot.position.as_secs_f64(),
        snapshot.buffered.as_nanos() as f64 / 1e9,
        snapshot.metrics.ttff,
        snapshot.metrics.frames_presented,
        snapshot.cue,
        snapshot.subtitle_track,
        snapshot.torrent,
    );
    assert!(snapshot.metrics.ttff.is_some(), "TTFF must be measured");
    // Audio is wired end to end: the AAC track was selected,
    // demuxed, decoded and is rendering into the null sink.
    harness.until("audio playing", Duration::from_secs(10), |h| {
        matches!(h.last_snapshot().audio, Some(AudioStatus::Playing { .. }))
            && h.last_snapshot().metrics.audio_packets_demuxed > 0
    });
    assert!(snapshot.subtitle_track.is_some(), "por subtitle selected");
    assert!(snapshot.torrent.is_some(), "torrent stats in snapshot");
    assert!(harness.last_center.is_some());

    // Pause freezes presentation.
    harness.commands.send(PlaybackCommand::Pause).unwrap();
    harness.until("paused snapshot", Duration::from_secs(5), |h| {
        h.last_snapshot().state == StateKind::Paused
    });
    harness.pump_events(Duration::from_millis(300)).unwrap();
    let frames_at_pause = harness.frames.len();
    harness.pump_events(Duration::from_millis(600)).unwrap();
    assert_eq!(
        harness.frames.len(),
        frames_at_pause,
        "no frames while paused"
    );

    // Resume, then seek forward: frames land past the target.
    harness.commands.send(PlaybackCommand::Play).unwrap();
    harness.until("frames after resume", Duration::from_secs(10), |h| {
        h.frames.len() > frames_at_pause + 5
    });
    let pre_seek_hash = harness.frames.last().unwrap().1;
    harness
        .commands
        .send(PlaybackCommand::SeekBy {
            delta: TimeDelta::from_secs(4),
        })
        .unwrap();
    harness.until("frame past seek target", Duration::from_secs(10), |h| {
        h.frames
            .last()
            .is_some_and(|(pts, _)| *pts >= Timestamp::from_secs(4))
    });
    assert_ne!(harness.frames.last().unwrap().1, pre_seek_hash);
    harness.until("seek metrics", Duration::from_secs(5), |h| {
        h.last_snapshot().metrics.seek_count >= 1
            && h.last_snapshot().metrics.last_seek_latency.is_some()
    });

    // Seek back to zero: deterministic decode reproduces frame one.
    harness
        .commands
        .send(PlaybackCommand::SeekTo {
            position: Timestamp::ZERO,
        })
        .unwrap();
    let frames_before = harness.frames.len();
    harness.until("frame at zero after seek", Duration::from_secs(10), |h| {
        h.frames[frames_before..]
            .iter()
            .any(|(pts, _)| *pts == Timestamp::ZERO)
    });
    let replayed = harness.frames[frames_before..]
        .iter()
        .find(|(pts, _)| *pts == Timestamp::ZERO)
        .unwrap();
    assert_eq!(replayed.1, first_hash, "seek to 0 replays identical frame");

    // Subtitle cycle turns the single track off.
    harness
        .commands
        .send(PlaybackCommand::CycleSubtitle)
        .unwrap();
    harness.until("subtitles off", Duration::from_secs(5), |h| {
        h.last_snapshot().subtitle_track.is_none()
    });

    // Stop, then reopen through a local reader (same pipeline).
    harness.commands.send(PlaybackCommand::Stop).unwrap();
    harness.pump_events(Duration::from_millis(300)).unwrap();
    let frames_before = harness.frames.len();
    harness
        .commands
        .send(PlaybackCommand::Open {
            choice: StreamChoice {
                title: "testsrc local".to_owned(),
                detail: "memory reader".to_owned(),
                meta: Default::default(),
                source: ChoiceSource::Reader(Arc::new(MemoryReader::from(bytes))),
            },
            options: options(),
        })
        .unwrap();
    harness.until("local reader frames", Duration::from_secs(15), |h| {
        h.frames.len() > frames_before + 10
    });
    harness.commands.send(PlaybackCommand::Stop).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Reader that starves after serving `budget` bytes until released:
/// the piece-unavailable stall path, without a swarm.
struct StarvingReader {
    inner: MemoryReader,
    served: AtomicU64,
    budget: u64,
    released: Arc<AtomicBool>,
}

impl RangeReader for StarvingReader {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> SourceResult<usize> {
        if !self.released.load(Ordering::Relaxed)
            && self.served.load(Ordering::Relaxed) > self.budget
        {
            return Err(SourceError::PieceUnavailable { piece: 999 });
        }
        let read = self.inner.read_at(offset, buf)?;
        self.served.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

#[test]
fn starved_source_stalls_and_recovers() {
    if !enabled() {
        eprintln!("skipped: set TELANEUTRA_PLAYBACK_E2E=1 (needs ffmpeg CLI + LGPL FFmpeg)");
        return;
    }
    let dir = temp_dir("stall");
    let bytes = generate_mkv(&dir, 20);
    let released = Arc::new(AtomicBool::new(false));
    let reader = StarvingReader {
        budget: bytes.len() as u64 * 30 / 100,
        inner: MemoryReader::from(bytes),
        served: AtomicU64::new(0),
        released: Arc::clone(&released),
    };
    let (commands, events) = spawn_engine(&dir, None);
    let mut harness = Harness::new(commands, events);
    harness.draw_frames = false;
    harness
        .commands
        .send(PlaybackCommand::Open {
            choice: StreamChoice {
                title: "starving".to_owned(),
                detail: "gated reader".to_owned(),
                meta: Default::default(),
                source: ChoiceSource::Reader(Arc::new(reader)),
            },
            options: options(),
        })
        .unwrap();

    harness.until("playing before stall", Duration::from_secs(20), |h| {
        h.frames.len() >= 25
    });
    harness.until("stall entered", Duration::from_secs(30), |h| {
        h.snapshots.iter().any(|s| s.metrics.stalls >= 1)
    });
    let stall_snapshot = harness
        .snapshots
        .iter()
        .find(|s| s.metrics.stalls >= 1)
        .unwrap()
        .clone();
    eprintln!(
        "stall snapshot: state={:?} pos={:.2}s buffered={:.2}s stalls={}",
        stall_snapshot.state,
        stall_snapshot.position.as_secs_f64(),
        stall_snapshot.buffered.as_nanos() as f64 / 1e9,
        stall_snapshot.metrics.stalls,
    );
    // Hold the starvation briefly so stall duration is measurable.
    harness.pump_events(Duration::from_millis(800)).unwrap();
    released.store(true, Ordering::Relaxed);
    let frames_before = harness.frames.len();
    harness.until("frames after recovery", Duration::from_secs(20), |h| {
        h.frames.len() > frames_before + 10 && h.last_snapshot().state == StateKind::Playing
    });
    let snapshot = harness.last_snapshot().clone();
    eprintln!(
        "recovered: stalls={} stall_duration={:.2}s presented={}",
        snapshot.metrics.stalls,
        snapshot.metrics.stall_duration.as_nanos() as f64 / 1e9,
        snapshot.metrics.frames_presented,
    );
    assert!(snapshot.metrics.stall_duration.as_nanos() > 0);
    harness.commands.send(PlaybackCommand::Stop).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
