//! Probe report: FFmpeg build (license verdict, decoder presence)
//! and output backends, without opening a device or decoder.

use telaneutra_audio::{Backend, probe_backend, probe_system};

fn main() {
    match probe_system() {
        Ok(report) => {
            println!(
                "ffmpeg avcodec {}.{}.{} avutil {}.{}.{}",
                report.avcodec_version.0,
                report.avcodec_version.1,
                report.avcodec_version.2,
                report.avutil_version.0,
                report.avutil_version.1,
                report.avutil_version.2
            );
            println!("license: {}", report.license);
            println!("verdict: {:?}", report.verdict);
            println!("abi_supported: {}", report.abi_supported);
            for decoder in &report.decoders {
                println!(
                    "decoder {} ({}): {}",
                    decoder.codec.name(),
                    decoder.decoder_name,
                    if decoder.present { "present" } else { "absent" }
                );
            }
        }
        Err(error) => println!("ffmpeg: {error}"),
    }
    for backend in Backend::ALL {
        let probe = probe_backend(backend);
        println!(
            "backend {}: present={} passthrough={:?} ({})",
            probe.backend.name(),
            probe.present,
            probe.passthrough,
            probe.detail
        );
    }
}
