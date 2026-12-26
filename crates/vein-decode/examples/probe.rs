//! Print what FFmpeg this machine has and whether vein-decode accepts
//! it. Run: `forge run --manifest-path crates/vein-decode/Cargo.toml
//! --example probe` (honours VEIN_AVCODEC_PATH/VEIN_AVUTIL_PATH).

fn main() {
    match vein_decode::probe_system() {
        Ok(report) => {
            println!(
                "libavcodec {}.{}.{}  libavutil {}.{}.{}",
                report.avcodec_version.0,
                report.avcodec_version.1,
                report.avcodec_version.2,
                report.avutil_version.0,
                report.avutil_version.1,
                report.avutil_version.2
            );
            println!("license: {}", report.license);
            println!("configuration: {}", report.configuration);
            println!("verdict: {:?}", report.verdict);
            println!("abi_supported: {}", report.abi_supported);
            for decoder in &report.decoders {
                println!(
                    "{} ({}): present={} hw={:?}",
                    decoder.codec.name(),
                    decoder.decoder_name,
                    decoder.present,
                    decoder
                        .hw_configs
                        .iter()
                        .map(|c| format!("{:?}/{}", c.accel, c.surface_format))
                        .collect::<Vec<_>>()
                );
            }
        }
        Err(e) => println!("probe failed: {e}"),
    }
    match vein_decode::Ffmpeg::load() {
        Ok(ffmpeg) => println!("load: accepted {ffmpeg:?}"),
        Err(e) => println!("load: refused: {e}"),
    }
}
