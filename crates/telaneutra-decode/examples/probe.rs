//! Print what FFmpeg this machine has and whether telaneutra-decode accepts
//! it. Run: `forge run --manifest-path crates/telaneutra-decode/Cargo.toml
//! --example probe` (honours TELANEUTRA_AVCODEC_PATH/TELANEUTRA_AVUTIL_PATH).

fn main() {
    match telaneutra_decode::probe_system() {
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
    match telaneutra_decode::Ffmpeg::load() {
        Ok(ffmpeg) => {
            println!("load: accepted {ffmpeg:?}");
            for accel in [
                telaneutra_decode::HwAccel::Vaapi,
                telaneutra_decode::HwAccel::Vulkan,
            ] {
                // Default policy: integrated-class device only,
                // so probing never wakes a discrete GPU.
                match ffmpeg
                    .probe_hw_device(accel, &telaneutra_decode::HwDevicePolicy::PreferIntegrated)
                {
                    Ok(info) => println!("hw device {accel:?}: created on {}", info.label),
                    Err(e) => println!("hw device {accel:?}: {e}"),
                }
                for hw in [
                    telaneutra_decode::HwPreference::Require(accel),
                    telaneutra_decode::HwPreference::Prefer(accel),
                ] {
                    let mut config =
                        telaneutra_decode::DecoderConfig::new(telaneutra_video::Codec::H264);
                    config.hw = hw;
                    match ffmpeg.open(config) {
                        Ok(decoder) => println!(
                            "open h264 {hw:?}: active={:?} fallback={:?} stats={:?}",
                            decoder.hw_active(),
                            decoder.hw_fallback(),
                            decoder.hw_stats()
                        ),
                        Err(e) => println!("open h264 {hw:?}: refused: {e}"),
                    }
                }
            }
        }
        Err(e) => println!("load: refused: {e}"),
    }
}
