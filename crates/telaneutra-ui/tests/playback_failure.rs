//! Failure-path regression: a refused decoder (missing/GPL FFmpeg)
//! or a stream that fails to open must leave nothing running.
//!
//! The bug: the engine opened the torrent reader before validating
//! the decoder, so a decoder refusal left the swarm downloading
//! behind the error screen — constant CPU processing nothing the
//! user could see or stop. These tests drive the real engine thread
//! with the counting fake torrent session and prove, over repeated
//! open-fail cycles, that either nothing starts or everything that
//! started is removed, and that the engine then stays silent (no
//! retry, no wake) until the next explicit command.
//!
//! Ungated: no FFmpeg, no network, no window.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use telaneutra_player::{
    DecodeBackend, DecodeFailure, DecoderFactory, DecoderRequest, EncodedPacket, ReceiveStep,
    SendStep, VideoDecoder,
};
use telaneutra_source::InfoHash;
use telaneutra_torrent::{CacheConfig, FakeSession, FakeTorrent, TorrentConfig};
use telaneutra_ui::playback::{
    ChoiceSource, EngineDeps, OpenOptions, PlaybackCommand, PlaybackConfig, PlaybackEvent,
    StreamChoice, spawn_with,
};

/// Decoder factory that builds fine; the stream content decides
/// whether open succeeds. Never actually decodes in these tests.
struct StubFactory;

struct StubDecoder;

impl VideoDecoder for StubDecoder {
    fn backend(&self) -> DecodeBackend {
        DecodeBackend::Software {
            fallback_from: None,
        }
    }

    fn send(&mut self, _packet: Option<&EncodedPacket>) -> Result<SendStep, DecodeFailure> {
        Ok(SendStep::Accepted)
    }

    fn receive(&mut self) -> Result<ReceiveStep, DecodeFailure> {
        Ok(ReceiveStep::NeedMoreInput)
    }

    fn flush(&mut self) {}
}

impl DecoderFactory for StubFactory {
    type Decoder = StubDecoder;

    fn open(&mut self, _request: &DecoderRequest) -> Result<Self::Decoder, DecodeFailure> {
        Ok(StubDecoder)
    }
}

const HASH: [u8; 20] = [7u8; 20];

fn fake_session(content: Vec<u8>) -> Arc<FakeSession> {
    let fake = FakeSession::new(TorrentConfig::new(CacheConfig::new(
        "/tmp/telaneutra-playback-failure-unused",
    )));
    fake.register(
        InfoHash(HASH),
        FakeTorrent::new(16 * 1024, vec![("movie.mkv".to_owned(), content)]),
    );
    Arc::new(fake)
}

fn torrent_choice() -> StreamChoice {
    StreamChoice {
        title: "movie".to_owned(),
        detail: "fake swarm".to_owned(),
        meta: Default::default(),
        source: ChoiceSource::Torrent {
            info_hash: InfoHash(HASH).to_hex(),
            file_idx: None,
            filename: None,
            sources: Vec::new(),
        },
    }
}

struct Engine {
    commands: Sender<PlaybackCommand>,
    events: Receiver<PlaybackEvent>,
    wakes: Arc<AtomicUsize>,
}

fn spawn(
    fake: &Arc<FakeSession>,
    make_decoder: Box<dyn FnMut() -> Result<StubFactory, String> + Send>,
) -> Engine {
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    let (commands, events) = spawn_with(
        PlaybackConfig {
            cache_dir: PathBuf::from("/tmp/telaneutra-playback-failure-cache"),
            max_cache_bytes: None,
        },
        move || {
            counter.fetch_add(1, Ordering::Relaxed);
        },
        EngineDeps {
            torrent: Some(Arc::clone(fake) as Arc<dyn telaneutra_torrent::TorrentSession>),
            make_decoder,
            // Never reached: these streams fail before a session
            // (and therefore an audio thread) exists.
            make_audio: Box::new(telaneutra_ui::audio::AudioHandle::spawn),
        },
    );
    Engine {
        commands,
        events,
        wakes,
    }
}

impl Engine {
    fn open_expect_failure(&self) -> String {
        self.commands
            .send(PlaybackCommand::Open {
                choice: torrent_choice(),
                options: OpenOptions::default(),
            })
            .unwrap();
        match self.events.recv_timeout(Duration::from_secs(10)) {
            Ok(PlaybackEvent::Failed { message }) => message,
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// After a terminal failure the engine must be silent: no
    /// retry events, no wakes, however long the shell waits.
    fn assert_silent(&self) {
        // Settle first: the wake for the Failed just received may
        // land after the event itself (send, then wake).
        match self.events.recv_timeout(Duration::from_millis(300)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            other => panic!("expected silence after failure, got {other:?}"),
        }
        let wakes = self.wakes.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            self.wakes.load(Ordering::Relaxed),
            wakes,
            "no wake without a state change"
        );
        assert!(
            self.events.try_recv().is_err(),
            "no event without a command"
        );
    }
}

#[test]
fn decoder_refusal_never_starts_the_swarm() {
    // The reported host bug: GPL FFmpeg refused at open.
    let fake = fake_session(vec![0u8; 64 * 1024]);
    let engine = spawn(
        &fake,
        Box::new(|| Err("FFmpeg unavailable: refusing FFmpeg build: GPL build".to_owned())),
    );

    for cycle in 1..=5 {
        let message = engine.open_expect_failure();
        assert!(message.contains("FFmpeg unavailable"), "{message}");
        assert_eq!(fake.add_count(), 0, "cycle {cycle}: nothing may start");
        assert_eq!(fake.active_count(), 0, "cycle {cycle}: no live swarm");
    }
    engine.assert_silent();
}

#[test]
fn failed_open_removes_the_torrent_it_added() {
    // Decoder fine, container garbage: the swarm starts, demux
    // refuses, and the add must be undone — every cycle, with no
    // accumulation.
    let fake = fake_session(vec![0xAB; 64 * 1024]);
    let engine = spawn(&fake, Box::new(|| Ok(StubFactory)));

    for cycle in 1..=3 {
        engine.open_expect_failure();
        assert_eq!(fake.add_count(), cycle, "cycle {cycle}");
        assert_eq!(fake.remove_count(), cycle, "cycle {cycle}: add undone");
        assert_eq!(fake.active_count(), 0, "cycle {cycle}: no live swarm");
    }
    engine.assert_silent();
}

#[test]
fn cache_hole_purges_and_retries_once() {
    // Regression: demux read 0x00 at offset 0 from a cache hole.
    // The head piece now fails hash verification, the cached
    // torrent is purged, and the open retries exactly once. The
    // retry serves the real (garbage-container) bytes, so the
    // final failure is the demux refusal, not corruption, and
    // nothing stays active.
    let fake = FakeSession::new(TorrentConfig::new(CacheConfig::new(
        "/tmp/telaneutra-playback-failure-unused",
    )));
    let mut torrent = FakeTorrent::new(
        16 * 1024,
        vec![("movie.mkv".to_owned(), vec![0xAB; 64 * 1024])],
    );
    torrent.hole_until_purge = true;
    fake.register(InfoHash(HASH), torrent);
    let fake = Arc::new(fake);
    let engine = spawn(&fake, Box::new(|| Ok(StubFactory)));

    let message = engine.open_expect_failure();
    assert!(
        !message.contains("hash verification"),
        "retry must get past the hole: {message}"
    );
    assert_eq!(fake.purge_count(), 1, "hole purged exactly once");
    assert_eq!(fake.add_count(), 2, "open retried after purge");
    assert_eq!(fake.active_count(), 0, "no live swarm after failure");
    engine.assert_silent();
}
