//! Real-device proof: open a backend, print the negotiation,
//! play one second of tone (or synthetic passthrough bursts),
//! and print written/latency/device-clock/drift.
//!
//! ```sh
//! cargo run -p telaneutra-audio --example device -- pipewire
//! cargo run -p telaneutra-audio --example device -- wasapi ac3
//! cargo run -p telaneutra-audio --example device -- alsa
//! ```
//!
//! Passthrough frames here are synthetic (valid syncword, filler
//! payload): a receiver will reject the payload, but the device
//! path, carrier, and burst framing are the real ones.

use telaneutra_audio::{
    Backend, DriftEstimator, OutputConfig, PassthroughFormat, StreamFormat, open_output_negotiated,
    sine_tone,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let backend = match args.first().map(String::as_str) {
        Some("pipewire") => Backend::PipeWire,
        Some("wasapi") => Backend::Wasapi,
        Some("alsa") => Backend::Alsa,
        _ => Backend::Null,
    };
    let passthrough = match args.get(1).map(String::as_str) {
        Some("ac3") => Some(PassthroughFormat::Ac3),
        Some("eac3") => Some(PassthroughFormat::Eac3),
        Some("dts") => Some(PassthroughFormat::Dts),
        Some("dtshd") => Some(PassthroughFormat::DtsHd),
        Some("truehd") => Some(PassthroughFormat::TrueHd),
        _ => None,
    };
    let config = OutputConfig {
        format: StreamFormat::stereo_48k(),
        device: std::env::var("TELANEUTRA_DEVICE").ok(),
        passthrough,
        ..OutputConfig::default()
    };
    let mut opened = match open_output_negotiated(backend, config) {
        Ok(opened) => opened,
        Err(error) => {
            println!("open {}: {error}", backend.name());
            std::process::exit(1);
        }
    };
    println!("backend: {}", backend.name());
    println!(
        "negotiation: {:?} ({})",
        opened.negotiation.format, opened.negotiation.reason
    );
    println!(
        "format: {} Hz/{}ch",
        opened.output.format().sample_rate(),
        opened.output.format().channels()
    );
    println!(
        "passthrough support: {:?}",
        opened.output.passthrough_support()
    );

    let mut estimator = DriftEstimator::new(opened.output.format().sample_rate());
    if let Some(codec) = passthrough.filter(|_| opened.negotiation.format.is_passthrough()) {
        // ~1 s of synthetic codec frames.
        let frames = 48_000 / 1_536;
        for _ in 0..frames {
            let mut frame = vec![0xA5u8; 1_280];
            match codec {
                PassthroughFormat::Ac3 | PassthroughFormat::Eac3 => {
                    frame[0] = 0x0B;
                    frame[1] = 0x77;
                }
                PassthroughFormat::Dts | PassthroughFormat::DtsHd => {
                    frame[..4].copy_from_slice(&[0x7F, 0xFE, 0x80, 0x01]);
                }
                PassthroughFormat::TrueHd => {
                    frame[4..8].copy_from_slice(&[0xF8, 0x72, 0x6F, 0xBA]);
                }
                _ => {}
            }
            match opened.output.write_passthrough(codec, &frame) {
                Ok(carrier_frames) => println!("burst: {carrier_frames} carrier frames"),
                Err(error) => {
                    println!("write_passthrough: {error}");
                    break;
                }
            }
            if let Some(sample) = opened.output.device_clock() {
                estimator.observe(sample);
            }
            std::thread::sleep(std::time::Duration::from_millis(32));
        }
    } else {
        let format = opened.output.format();
        let tone = sine_tone(format, 440.0, format.sample_rate() as usize, 0.25);
        let period = 1024 * format.samples_per_frame();
        for chunk in tone.samples.chunks(period) {
            match opened.output.write(chunk) {
                Ok(frames) => {
                    if frames == 0 {
                        println!("write: device accepted 0 frames (timeout)");
                        break;
                    }
                }
                Err(error) => {
                    println!("write: {error}");
                    break;
                }
            }
            if let Some(sample) = opened.output.device_clock() {
                estimator.observe(sample);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    let _ = opened.output.drain();
    println!("written_frames: {}", opened.output.written_frames());
    println!("latency_frames: {}", opened.output.latency_frames());
    match opened.output.device_clock() {
        Some(sample) => println!(
            "device_clock: position={} host_nanos={} latency={} rate={}",
            sample.position_frames, sample.host_nanos, sample.latency_frames, sample.sample_rate
        ),
        None => println!("device_clock: none (backend has no device counter)"),
    }
    println!(
        "drift_ppm: {} (span {} ms, {} samples)",
        estimator.drift_ppm(),
        estimator.span_nanos() / 1_000_000,
        estimator.samples()
    );
}
