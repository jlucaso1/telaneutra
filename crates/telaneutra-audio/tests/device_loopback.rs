//! Loopback proofs: fake device end-to-end (negotiation, drift
//! ppm through the pipeline, passthrough bursts), plus the real
//! PipeWire daemon loopback when CI provides one
//! (`TELANEUTRA_AUDIO_PW_LOOPBACK=1` with a dummy sink running).
//! Without the env gate the real-device test asserts the typed
//! refusal shape instead of pretending a device exists.

use telaneutra_audio::{
    AudioOutput, AudioPipeline, Backend, DeviceCaps, LoopbackConfig, LoopbackOutput, OutputConfig,
    PassthroughFormat, PipelineConfig, StreamFormat, open_output_negotiated, pcm_rms, sine_tone,
};
use telaneutra_video::time::{MonotonicInstant, Timestamp};

fn mono_ms(ms: i64) -> MonotonicInstant {
    MonotonicInstant::from_nanos(ms * 1_000_000)
}

#[test]
fn fake_loopback_pipeline_measures_drift_ppm() {
    // Device renders +500 ppm fast. Producer pushes nominal
    // media; the pipeline must estimate the drift from device
    // samples and slew the resampler to match.
    let format = StreamFormat::stereo_48k();
    let device = LoopbackOutput::open(
        &OutputConfig::default(),
        LoopbackConfig {
            drift_ppm: 500,
            latency_frames: 960,
            ..LoopbackConfig::default()
        },
    )
    .unwrap();
    let mut pipeline = AudioPipeline::new(
        device,
        PipelineConfig {
            period_frames: 4_800,
            ..PipelineConfig::default()
        },
        Timestamp::ZERO,
        mono_ms(0),
    );
    let chunk = sine_tone(format, 440.0, 4_800, 0.5);
    for step in 0..200i64 {
        pipeline.push_pcm(&chunk);
        pipeline.pump(mono_ms(step * 100)).unwrap();
        pipeline.output_mut().tick(100_000_000);
    }
    let drift = pipeline.clock().drift_ppm();
    assert!(
        (drift - 500).abs() <= 100,
        "drift estimate {drift} ppm, expected ~500"
    );
    assert!(pipeline.clock().estimator().samples() > 100);
    let captured = pipeline.output().captured();
    assert!(captured.len() > 48_000 * 2, "captured {}", captured.len());
    assert!(pcm_rms(captured) > 0.1, "tone must reach the loopback");
}

#[test]
fn fake_loopback_negotiation_matrix() {
    // Sink declares AC-3 only: AC-3 negotiates passthrough,
    // TrueHD falls back to PCM visibly, required TrueHD refuses.
    let caps = DeviceCaps {
        pcm_formats: vec![StreamFormat::stereo_48k()],
        preferred_pcm: Some(StreamFormat::stereo_48k()),
        passthrough: vec![PassthroughFormat::Ac3],
        passthrough_exclusive: false,
    };
    let device = |config: &OutputConfig| {
        LoopbackOutput::open(
            config,
            LoopbackConfig {
                caps: caps.clone(),
                ..LoopbackConfig::default()
            },
        )
    };
    let ac3 = device(&OutputConfig {
        passthrough: Some(PassthroughFormat::Ac3),
        ..OutputConfig::default()
    })
    .unwrap();
    assert!(ac3.negotiation().unwrap().format.is_passthrough());

    let fallback = device(&OutputConfig {
        passthrough: Some(PassthroughFormat::TrueHd),
        ..OutputConfig::default()
    })
    .unwrap();
    assert!(!fallback.negotiation().unwrap().format.is_passthrough());
    assert!(fallback.negotiation().unwrap().reason.contains("TrueHD"));

    assert!(
        device(&OutputConfig {
            passthrough: Some(PassthroughFormat::TrueHd),
            allow_pcm_fallback: false,
            ..OutputConfig::default()
        })
        .is_err()
    );
}

#[test]
fn pipewire_real_loopback_or_typed_refusal() {
    let gated = std::env::var("TELANEUTRA_AUDIO_PW_LOOPBACK").is_ok_and(|value| value == "1");
    let config = OutputConfig::default();
    match open_output_negotiated(Backend::PipeWire, config) {
        Ok(mut opened) => {
            // A daemon with a sink answered: negotiation must be
            // PCM here (no codec requested) and frames must flow.
            assert!(!opened.negotiation.format.is_passthrough());
            let format = opened.output.format();
            let tone = sine_tone(format, 440.0, 4_800, 0.25);
            let mut written = 0usize;
            for chunk in tone.samples.chunks(1024 * format.samples_per_frame()) {
                written += opened.output.write(chunk).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(written > 0, "device accepted no frames");
            assert_eq!(opened.output.written_frames(), written as u64);
            // Device clock may lag the first graph cycle; give it
            // a moment, then it must report a position.
            let mut clock = None;
            for _ in 0..50 {
                clock = opened.output.device_clock();
                if clock.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if gated {
                let clock = clock.expect("gated loopback must report a device clock");
                assert_eq!(clock.sample_rate, format.sample_rate());
                // Reopen in the same process (device switch):
                // teardown + open again must also work.
                drop(opened);
                let reopened = open_output_negotiated(Backend::PipeWire, OutputConfig::default())
                    .expect("reopen after teardown");
                assert!(!reopened.negotiation.format.is_passthrough());
            }
        }
        Err(error) => {
            assert!(
                !gated,
                "TELANEUTRA_AUDIO_PW_LOOPBACK=1 but PipeWire open failed: {error}"
            );
            // Typed refusal, never a fake sink.
            assert!(
                error.to_string().contains("PipeWire") || error.to_string().contains("libpipewire"),
                "{error}"
            );
        }
    }
}

#[test]
fn wasapi_real_or_typed_refusal() {
    // Windows CI runners usually have no audio endpoint: typed
    // refusal is the honest outcome there. With a device, PCM
    // must flow and the clock must report.
    match open_output_negotiated(Backend::Wasapi, OutputConfig::default()) {
        Ok(mut opened) => {
            // Only Windows can open WASAPI.
            assert!(opened.output.backend() == Backend::Wasapi);
            let format = opened.output.format();
            let silence = vec![0.0f32; 1024 * format.samples_per_frame()];
            let written = opened.output.write(&silence).unwrap();
            assert!(written > 0);
            assert!(opened.output.device_clock().is_some());
        }
        Err(error) => {
            assert!(
                error.to_string().contains("WASAPI"),
                "typed WASAPI refusal expected: {error}"
            );
        }
    }
}
