//! End-to-end proof with a synthetic tone: decode-side PCM in,
//! resample + volume + ring + null sink out, checked by frame
//! count, RMS, zero-crossing pitch, and a pinned PCM hash. Plus a
//! simulated fast device proving drift estimation and resampler
//! slew hold the ring where the uncorrected pipeline underruns.

use telaneutra_audio::{
    AudioPipeline, NullOutput, PcmBuffer, PipelineConfig, StreamFormat, pcm_hash, pcm_rms,
    sine_tone,
};
use telaneutra_video::time::{MonotonicInstant, Timestamp};

fn mono_ms(ms: i64) -> MonotonicInstant {
    MonotonicInstant::from_nanos(ms * 1_000_000)
}

#[test]
fn synthetic_tone_pcm_hash_and_rms() {
    // 440 Hz, amplitude 0.5, 1 s of 44.1 kHz stereo in; 48 kHz
    // stereo out at gain 0.5. Expected steady RMS:
    // 0.5 (tone) * 0.5 (gain) / sqrt(2) = 0.17678.
    let in_format = StreamFormat::new(44_100, 2).unwrap();
    let out_format = StreamFormat::stereo_48k();
    let mut pipeline = AudioPipeline::new(
        NullOutput::capturing(out_format),
        PipelineConfig::default(),
        Timestamp::ZERO,
        mono_ms(0),
    );
    pipeline.volume_mut().set_gain(0.5);
    let tone = sine_tone(in_format, 440.0, 44_100, 0.5);
    // Chunked push/pump as a host would (ring < 1 s by design).
    let mut written = 0usize;
    let mut frames_in = 0usize;
    for chunk in tone.samples.chunks(8_820) {
        let part = PcmBuffer::new(in_format, chunk.to_vec(), None);
        let push = pipeline.push_pcm(&part);
        frames_in += push.frames_in;
        assert_eq!(push.frames_dropped, 0);
        while pipeline.buffered_frames() > 0 {
            written += pipeline.pump(mono_ms(1_000)).unwrap().frames_written;
        }
    }
    assert_eq!(frames_in, 44_100);
    let flush = pipeline.flush_input();
    assert_eq!(flush.frames_dropped, 0);
    while pipeline.buffered_frames() > 0 {
        written += pipeline.pump(mono_ms(1_000)).unwrap().frames_written;
    }
    // 1 s at 48 kHz, ±2 frames of resampler edge.
    assert!((written as i64 - 48_000).abs() <= 2, "written {written}");
    assert_eq!(pipeline.stats().silence_frames, 0);

    let captured = pipeline.output().captured().unwrap();
    assert_eq!(captured.len(), written * 2);
    // Steady-state middle half, clear of kernel edges and gain ramp.
    let middle = &captured[captured.len() / 4..captured.len() * 3 / 4];
    let rms = pcm_rms(middle);
    assert!((rms - 0.17678).abs() < 0.002, "rms {rms}");
    // Pitch: left channel rising zero crossings over the middle
    // 0.5 s must be ~220 (440 Hz).
    let crossings = middle
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
        .count();
    assert!((crossings as i64 - 220).abs() <= 2, "crossings {crossings}");

    // Pinned fingerprint of the exact output samples. Regenerate
    // with `cargo run --example tone` if the resampler kernel or
    // tone generation changes deliberately.
    assert_eq!(
        pcm_hash(captured),
        TONE_HASH,
        "hash {:#018x}",
        pcm_hash(captured)
    );
}

/// FNV-1a over the tone proof output; see test above.
/// Regenerated for the polyphase weight table: against the exact
/// per-frame kernel its measured delta is max 2.1e-6 / RMS 7.9e-7
/// on a 19 kHz tone plus pseudo-noise (pinned in resample.rs),
/// which flips this hash without changing frame count or RMS.
const TONE_HASH: u64 = 0x1185_bedc_f937_95c9;

#[test]
fn identity_pipeline_is_bit_exact_and_mute_silences() {
    let format = StreamFormat::stereo_48k();
    let mut pipeline = AudioPipeline::new(
        NullOutput::capturing(format),
        PipelineConfig::default(),
        Timestamp::ZERO,
        mono_ms(0),
    );
    let tone = sine_tone(format, 440.0, 4_800, 0.5);
    pipeline.push_pcm(&tone);
    while pipeline.buffered_frames() > 0 {
        pipeline.pump(mono_ms(100)).unwrap();
    }
    // Same rate, unity gain: samples pass through unchanged.
    assert_eq!(pipeline.output().captured().unwrap(), &tone.samples[..]);

    pipeline.volume_mut().set_muted(true);
    // Let the mute ramp settle on silence, then push tone.
    let silence = sine_tone(format, 440.0, 48_000, 0.0);
    for chunk in silence.samples.chunks(9_600) {
        pipeline.push_pcm(&PcmBuffer::new(format, chunk.to_vec(), None));
        while pipeline.buffered_frames() > 0 {
            pipeline.pump(mono_ms(200)).unwrap();
        }
    }
    pipeline.push_pcm(&tone);
    while pipeline.buffered_frames() > 0 {
        pipeline.pump(mono_ms(300)).unwrap();
    }
    let captured = pipeline.output().captured().unwrap();
    let tail = &captured[captured.len() - tone.samples.len()..];
    assert!(
        tail.iter().all(|s| *s == 0.0),
        "muted output must be silent"
    );
}

/// Simulate a device consuming `drift_ppm` fast for `seconds`,
/// producer pushing nominal-rate PCM. Returns (silence frames,
/// peak drift estimate, final ring level). Peak, not final: once
/// the uncorrected ring empties, silence masks the drift and the
/// estimate decays back toward zero — itself a real effect worth
/// not asserting away.
fn simulate_fast_device(drift_ppm: i32, seconds: i64, correction: bool) -> (u64, i32, usize) {
    let format = StreamFormat::new(48_000, 1).unwrap();
    let mut pipeline = AudioPipeline::new(
        NullOutput::new(format),
        PipelineConfig {
            ring_frames: 32_768,
            period_frames: 4_800,
            drift_correction: correction,
        },
        Timestamp::ZERO,
        mono_ms(0),
    );
    // Prefill ~43 ms: enough for startup, far less than the
    // 5_760 frames a +2000 ppm device drains over 60 s.
    let chunk = sine_tone(format, 440.0, 4_800, 0.5);
    pipeline.push_pcm(&sine_tone(format, 440.0, 2_048, 0.5));
    let mut device_frames = 0.0f64;
    let mut peak_drift = 0i32;
    for tick in 1..=(seconds * 10) {
        // Producer: nominal 100 ms of media per tick.
        pipeline.push_pcm(&chunk);
        // Device: 100 ms of frames at its own fast rate.
        device_frames += 4_800.0 * (1.0 + drift_ppm as f64 / 1e6);
        let consume = device_frames.floor() as usize;
        device_frames -= consume as f64;
        let report = pipeline
            .pump_silence_frames(mono_ms(tick * 100), consume)
            .unwrap();
        peak_drift = peak_drift.max(report.drift_ppm);
    }
    (
        pipeline.stats().silence_frames,
        peak_drift,
        pipeline.buffered_frames(),
    )
}

#[test]
fn simulated_drift_is_estimated_and_corrected() {
    // +2000 ppm fast device, 60 s: uncorrected, the ring drains
    // 96 frames/s and underruns thousands of frames of silence.
    let (silence_off, drift_off, _) = simulate_fast_device(2_000, 60, false);
    assert!(
        silence_off > 1_000,
        "uncorrected silence {silence_off}, expected heavy underrun"
    );
    assert!(
        (drift_off - 2_000).abs() <= 150,
        "peak drift estimate {drift_off} ppm, expected ~2000"
    );

    // Corrected: resampler slew matches consumption, ring holds,
    // silence stays at startup-transient level.
    let (silence_on, drift_on, buffered) = simulate_fast_device(2_000, 60, true);
    assert!(
        silence_on < silence_off / 10,
        "corrected silence {silence_on} vs uncorrected {silence_off}"
    );
    assert!((drift_on - 2_000).abs() <= 150, "drift {drift_on}");
    assert!(buffered > 0, "ring must not be drained dry");
}
