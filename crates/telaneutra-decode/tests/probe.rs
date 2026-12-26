//! Probe/error behaviour against whatever FFmpeg the machine has
//! (including none, and including a GPL distro build, which must be
//! refused). These tests assert invariants, not a specific machine.

use std::path::Path;

use telaneutra_decode::{
    DecodeError, DecoderConfig, Ffmpeg, HwPreference, LicenseRejection, LicenseVerdict, Packet,
    classify_license, probe_from, probe_system,
};
use telaneutra_video::Codec;

#[test]
fn probe_report_is_self_consistent() {
    match probe_system() {
        Ok(report) => {
            assert_eq!(report.decoders.len(), 4, "whole decode set probed");
            for codec in [Codec::H264, Codec::H265, Codec::Av1, Codec::Vp9] {
                assert!(report.decoder(codec).is_some(), "{codec:?} probed");
            }
            // The verdict must be exactly what the pure classifier
            // derives from the strings the library reported.
            assert_eq!(
                report.verdict,
                classify_license(&report.configuration, &report.license)
            );
            if report
                .configuration
                .split_whitespace()
                .any(|t| t == "--enable-gpl")
            {
                assert_eq!(
                    report.verdict,
                    LicenseVerdict::Rejected(LicenseRejection::Gpl),
                    "GPL build must be refused: {}",
                    report.configuration
                );
            }
            if report
                .configuration
                .split_whitespace()
                .any(|t| t == "--enable-nonfree")
            {
                assert_eq!(
                    report.verdict,
                    LicenseVerdict::Rejected(LicenseRejection::Nonfree)
                );
            }
        }
        Err(DecodeError::LibraryNotFound { tried }) => {
            assert!(!tried.is_empty(), "diagnostics list what was tried");
        }
        Err(DecodeError::MissingSymbol { .. }) => {}
        Err(other) => panic!("unexpected probe error: {other}"),
    }
}

#[test]
fn load_refuses_exactly_what_probe_rejects() {
    let Ok(report) = probe_system() else {
        // No usable library: load must fail typed too, never panic.
        assert!(Ffmpeg::load().is_err());
        return;
    };
    match (&report.verdict, report.abi_supported, Ffmpeg::load()) {
        (
            LicenseVerdict::Rejected(reason),
            _,
            Err(DecodeError::LicenseRejected { reason: got, .. }),
        ) => {
            assert_eq!(*reason, got);
        }
        (LicenseVerdict::Lgpl, false, Err(DecodeError::UnsupportedVersion { .. })) => {}
        (LicenseVerdict::Lgpl, true, Ok(ffmpeg)) => {
            assert_eq!(ffmpeg.probe(), &report);
        }
        (verdict, abi, other) => {
            panic!("verdict {verdict:?} abi_supported={abi} but load gave {other:?}")
        }
    }
}

#[test]
fn missing_library_files_are_typed_errors() {
    let err = probe_from(
        Path::new("/nonexistent/libavcodec.so.60"),
        Path::new("/nonexistent/libavutil.so.58"),
    )
    .expect_err("nonexistent libraries must not probe");
    assert!(
        matches!(err, DecodeError::LibraryLoad { .. }),
        "got {err:?}"
    );
    assert!(
        Ffmpeg::load_from(
            Path::new("/nonexistent/libavcodec.so.60"),
            Path::new("/nonexistent/libavutil.so.58"),
        )
        .is_err()
    );
}

/// Only runs its assertions when an accepted (LGPL, supported ABI)
/// FFmpeg is present; on a GPL-only or FFmpeg-less machine the refusal
/// tests above are the coverage, and this returns early.
#[test]
fn accepted_build_opens_and_rejects_typed() {
    let Ok(ffmpeg) = Ffmpeg::load() else {
        return;
    };

    // Outside the decode set.
    assert!(matches!(
        ffmpeg.open(DecoderConfig::new(Codec::Vp8)),
        Err(DecodeError::UnsupportedCodec(Codec::Vp8))
    ));

    // Required hwaccel: opens only with a real hw session, otherwise
    // typed (undeclared, no device, discovery refused) — never a
    // silent software decoder.
    let mut config = DecoderConfig::new(Codec::H264);
    config.hw = HwPreference::Require(telaneutra_decode::HwAccel::Vaapi);
    match ffmpeg.open(config) {
        Ok(decoder) => {
            assert_eq!(decoder.hw_active(), Some(telaneutra_decode::HwAccel::Vaapi));
            assert_eq!(decoder.hw_fallback(), None);
        }
        Err(
            DecodeError::HwDecodeUnsupported { .. }
            | DecodeError::HwDeviceFailed { .. }
            | DecodeError::OpenFailed { .. }
            | DecodeError::DecoderNotFound { .. },
        ) => {}
        Err(other) => panic!("require hwaccel: {other}"),
    }

    // Preferred hwaccel: either active hw or explicit fallback with
    // a recorded reason; never both, never neither.
    let mut config = DecoderConfig::new(Codec::H264);
    config.hw = HwPreference::Prefer(telaneutra_decode::HwAccel::Vaapi);
    if let Ok(decoder) = ffmpeg.open(config) {
        let stats = decoder.hw_stats();
        assert_eq!(stats.accel, Some(telaneutra_decode::HwAccel::Vaapi));
        match (decoder.hw_active(), decoder.hw_fallback()) {
            (Some(accel), None) => {
                assert_eq!(accel, telaneutra_decode::HwAccel::Vaapi);
                assert!(stats.active && stats.fallback.is_none());
            }
            (None, Some(accel)) => {
                assert_eq!(accel, telaneutra_decode::HwAccel::Vaapi);
                assert!(!stats.active && stats.fallback.is_some());
            }
            other => panic!("prefer hwaccel state: {other:?}"),
        }
    }

    // Every decoder the probe says is present must open; absent ones
    // must fail with DecoderNotFound, not a generic error.
    for info in &ffmpeg.probe().decoders {
        match ffmpeg.open(DecoderConfig::new(info.codec)) {
            Ok(mut decoder) => {
                assert!(
                    info.present,
                    "{:?} opened but probe said absent",
                    info.codec
                );
                // Empty packet is rejected before FFmpeg sees it.
                assert!(matches!(
                    decoder.send(Some(Packet::new(&[]))),
                    Err(DecodeError::InvalidPacket { size: 0 })
                ));
                // Garbage packet: typed outcome either way, never panic.
                let garbage = [0u8; 64];
                let _ = decoder.send(Some(Packet::new(&garbage)));
                let _ = decoder.receive();
                decoder.flush();
                assert!(!decoder.is_draining());
                let _ = decoder.send(None);
                assert!(decoder.is_draining());
                // Draining terminates typed (frame/EOF/error), not a hang:
                // bounded loop, each step must make progress or end.
                for _ in 0..16 {
                    match decoder.receive() {
                        Ok(telaneutra_decode::ReceiveOutcome::Frame(_)) => continue,
                        Ok(_) => break,
                        Err(_) => break,
                    }
                }
            }
            Err(DecodeError::DecoderNotFound { codec, .. }) => {
                assert!(!info.present, "{codec:?} absent but probe said present");
            }
            Err(other) => panic!("opening {:?}: {other}", info.codec),
        }
    }
}
