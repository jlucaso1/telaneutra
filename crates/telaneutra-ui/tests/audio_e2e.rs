//! Headless audio codec E2E: a locally generated MKV carrying one
//! track per torrent codec (AAC, AC-3, E-AC-3, DTS, Opus, FLAC,
//! MP3) played through the real engine, cycling the audio track
//! and asserting each codec is selected, demuxed, decoded by the
//! LGPL FFmpeg build, and reported Playing in the snapshot.
//! Rendering goes to the null sink; no audio device is needed,
//! and none is touched.
//!
//! Gated on `TELANEUTRA_AUDIO_E2E=1` because it needs the ffmpeg
//! CLI to generate the fixture and an LGPL FFmpeg for
//! telaneutra-audio/telaneutra-decode to load (a GPL system build
//! is refused by design):
//!
//! ```sh
//! TELANEUTRA_AUDIO_E2E=1 TELANEUTRA_AVCODEC_PATH=.../libavcodec.so.63 \
//!   TELANEUTRA_AVUTIL_PATH=.../libavutil.so.61 \
//!   forge test -p telaneutra-ui --test audio_e2e -- --nocapture
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use telaneutra_audio::{AudioCodec, AudioError, AudioOutput, Backend, StreamFormat};
use telaneutra_core::HardwareDecoding;
use telaneutra_player::FfmpegDecoderFactory;
use telaneutra_source::MemoryReader;
use telaneutra_ui::audio::{AudioDeps, AudioHandle, AudioStatus};
use telaneutra_ui::playback::{
    ChoiceSource, EngineDeps, OpenOptions, PlaybackCommand, PlaybackConfig, PlaybackEvent,
    Snapshot, StreamChoice, spawn_with,
};

fn enabled() -> bool {
    std::env::var_os("TELANEUTRA_AUDIO_E2E").is_some_and(|v| v == "1")
}

/// (ffmpeg encoder, expected codec) per audio track, in container
/// order. The first track is the container default, so selection
/// starts there and CycleAudio walks the list.
const TRACKS: [(&str, AudioCodec); 7] = [
    ("aac", AudioCodec::Aac),
    ("ac3", AudioCodec::Ac3),
    ("eac3", AudioCodec::Eac3),
    ("dca", AudioCodec::Dts),
    ("libopus", AudioCodec::Opus),
    ("flac", AudioCodec::Flac),
    ("libmp3lame", AudioCodec::Mp3),
];

/// Rendered-frame accounting shared with the test: proves each
/// codec actually decoded to audible PCM, not just opened.
#[derive(Default, Clone, Copy)]
struct RenderStats {
    frames: u64,
    nonzero: u64,
}

struct CountingOutput(Arc<Mutex<RenderStats>>);

impl AudioOutput for CountingOutput {
    fn backend(&self) -> Backend {
        Backend::Null
    }
    fn format(&self) -> StreamFormat {
        StreamFormat::stereo_48k()
    }
    fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        let frames = samples.len() / 2;
        let mut stats = self.0.lock().unwrap();
        stats.frames += frames as u64;
        stats.nonzero += samples.iter().filter(|s| **s != 0.0).count() as u64;
        Ok(frames)
    }
    fn latency_frames(&self) -> u64 {
        0
    }
    fn written_frames(&self) -> u64 {
        self.0.lock().unwrap().frames
    }
}

fn generate_mkv(dir: &Path) -> Vec<u8> {
    let out = dir.join("codecs.mkv");
    let mut command = std::process::Command::new("ffmpeg");
    // The CLI must use its own libraries: LD_LIBRARY_PATH may
    // point at the LGPL decode libs, which lack encoders.
    command.env_remove("LD_LIBRARY_PATH");
    command.args(["-y", "-v", "error"]);
    command.args([
        "-f",
        "lavfi",
        "-i",
        "testsrc=duration=30:size=320x180:rate=25",
    ]);
    for (index, _) in TRACKS.iter().enumerate() {
        let frequency = 330 + index * 55;
        command.args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={frequency}:duration=30:sample_rate=48000"),
        ]);
    }
    command.args(["-map", "0:v"]);
    for index in 0..TRACKS.len() {
        command.args(["-map", &format!("{}:a", index + 1)]);
    }
    command.args([
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-pix_fmt", "yuv420p", "-g", "25",
    ]);
    for (index, (encoder, _)) in TRACKS.iter().enumerate() {
        command.arg(format!("-c:a:{index}")).arg(encoder);
        command.arg(format!("-ac:a:{index}")).arg("2");
        // Only the first track carries the default flag, so
        // auto-selection and cycling are deterministic.
        command
            .arg(format!("-disposition:a:{index}"))
            .arg(if index == 0 { "default" } else { "0" });
    }
    // The native DTS encoder is experimental in FFmpeg.
    command.args(["-strict", "-2"]);
    command.arg(out.to_str().unwrap());
    let status = command.status().expect("ffmpeg CLI available");
    assert!(status.success(), "ffmpeg fixture generation failed");
    std::fs::read(&out).unwrap()
}

struct Harness {
    commands: Sender<PlaybackCommand>,
    events: Receiver<PlaybackEvent>,
    snapshots: Vec<Snapshot>,
    frames: usize,
}

impl Harness {
    fn pump_events(&mut self, wait: Duration) {
        let deadline = Instant::now() + wait;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            match self.events.recv_timeout(remaining) {
                Ok(PlaybackEvent::Frame(frame)) => {
                    self.frames += 1;
                    self.commands
                        .send(PlaybackCommand::PresentAck {
                            seq: frame.seq,
                            presented: true,
                            recycle: frame.image.data,
                        })
                        .unwrap();
                }
                Ok(PlaybackEvent::Snapshot(snapshot)) => self.snapshots.push(*snapshot),
                Ok(PlaybackEvent::Ended { title }) => panic!("ended early: {title}"),
                Ok(PlaybackEvent::Failed { message }) => panic!("playback failed: {message}"),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("engine thread ended")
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
                self.frames,
                self.snapshots.last()
            );
            self.pump_events(Duration::from_millis(200));
        }
    }

    fn last_snapshot(&self) -> &Snapshot {
        self.snapshots.last().expect("at least one snapshot")
    }
}

#[test]
fn every_torrent_audio_codec_decodes_and_renders() {
    if !enabled() {
        eprintln!("skipped: set TELANEUTRA_AUDIO_E2E=1 (needs ffmpeg CLI + LGPL FFmpeg)");
        return;
    }
    let dir: PathBuf =
        std::env::temp_dir().join(format!("telaneutra-audio-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bytes = generate_mkv(&dir);
    eprintln!("fixture MKV: {} bytes", bytes.len());
    let stats = Arc::new(Mutex::new(RenderStats::default()));
    let output_stats = Arc::clone(&stats);

    let (commands, events) = spawn_with(
        PlaybackConfig {
            cache_dir: dir.join("cache"),
            max_cache_bytes: None,
        },
        || {},
        EngineDeps {
            torrent: None,
            make_decoder: Box::new(|| {
                FfmpegDecoderFactory::load().map_err(|e| format!("FFmpeg unavailable: {e}"))
            }),
            make_audio: Box::new(move |config, epoch| {
                let production = AudioDeps::production();
                let output_stats = Arc::clone(&output_stats);
                AudioHandle::spawn_with(
                    config,
                    epoch,
                    AudioDeps {
                        make_decoder: production.make_decoder,
                        open_output: Box::new(move || {
                            Ok(Box::new(CountingOutput(Arc::clone(&output_stats)))
                                as Box<dyn AudioOutput>)
                        }),
                    },
                )
            }),
        },
    );
    let mut harness = Harness {
        commands,
        events,
        snapshots: Vec::new(),
        frames: 0,
    };
    harness
        .commands
        .send(PlaybackCommand::Open {
            choice: StreamChoice {
                title: "codec fixture".to_owned(),
                detail: "memory reader".to_owned(),
                meta: Default::default(),
                source: ChoiceSource::Reader(Arc::new(MemoryReader::from(bytes))),
            },
            options: OpenOptions {
                subtitles_enabled: false,
                subtitle_language: None,
                audio_language: None,
                volume: 1.0,
                hardware: HardwareDecoding::Off,
            },
        })
        .unwrap();

    // Walk every track: the first by auto-selection (container
    // default), the rest by CycleAudio. Each must reach Playing
    // with its codec and demux fresh packets.
    for (index, (_, codec)) in TRACKS.iter().enumerate() {
        if index > 0 {
            harness.commands.send(PlaybackCommand::CycleAudio).unwrap();
        }
        harness.until(
            &format!("{} playing", codec.name()),
            Duration::from_secs(20),
            |h| {
                h.snapshots.last().is_some_and(|snapshot| {
                    matches!(
                        snapshot.audio,
                        Some(AudioStatus::Playing { codec: playing, .. }) if playing == *codec
                    )
                })
            },
        );
        // Status alone only proves the decoder opened; require
        // fresh audible PCM rendered after the switch.
        let before = *stats.lock().unwrap();
        harness.until(
            &format!("{} renders audible PCM", codec.name()),
            Duration::from_secs(20),
            |_| {
                let now = *stats.lock().unwrap();
                now.frames >= before.frames + 4_800 && now.nonzero > before.nonzero
            },
        );
        let rendered = *stats.lock().unwrap();
        eprintln!(
            "{}: track {:?} demuxed {} packets, rendered {} frames ({} nonzero samples), notice {:?}",
            codec.name(),
            harness.last_snapshot().audio_track,
            harness.last_snapshot().metrics.audio_packets_demuxed,
            rendered.frames - before.frames,
            rendered.nonzero - before.nonzero,
            harness.last_snapshot().notice,
        );
    }

    // Volume/mute commands reach the session without disturbing
    // playback; stop closes everything.
    harness
        .commands
        .send(PlaybackCommand::SetVolume {
            volume: 0.5,
            muted: true,
        })
        .unwrap();
    harness.until("muted notice", Duration::from_secs(5), |h| {
        h.snapshots
            .last()
            .is_some_and(|s| s.notice.as_deref() == Some("Muted"))
    });
    harness.commands.send(PlaybackCommand::Stop).unwrap();
    harness.pump_events(Duration::from_millis(300));
    let _ = std::fs::remove_dir_all(&dir);
}
