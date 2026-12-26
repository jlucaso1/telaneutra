//! Probe types and the pure licensing classification.
//!
//! The classification is deliberately string-based and unit-tested
//! without any library present: `avcodec_configuration()` is the ground
//! truth for how the build was configured, and `avcodec_license()` is
//! cross-checked because a build can in principle be mislabelled in one
//! of the two.

use telaneutra_video::Codec;

use crate::error::LicenseRejection;

/// A hardware acceleration backend this crate knows how to probe for.
///
/// Declared means: the decoder advertises an `AVCodecHWConfig` for the
/// device type (see [`HwConfig`]) and, when explicitly asked, a device
/// context can be created. It does not yet mean frames are decoded on
/// the GPU; see `HwPreference`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HwAccel {
    /// VA-API (Linux).
    Vaapi,
    /// Vulkan Video.
    Vulkan,
    /// Direct3D 11 Video Acceleration (Windows).
    D3d11Va,
    /// Any other `AVHWDeviceType` a decoder declares (CUDA, QSV,
    /// VideoToolbox, ...), kept as the raw enum value.
    Other(i32),
}

impl HwAccel {
    /// `AVHWDeviceType` value. The enum is append-only in FFmpeg, so
    /// these values are stable across versions.
    pub const fn device_type(self) -> i32 {
        match self {
            Self::Vaapi => 3,
            Self::D3d11Va => 7,
            Self::Vulkan => 11,
            Self::Other(raw) => raw,
        }
    }

    /// Map a raw `AVHWDeviceType` to the typed form.
    pub const fn from_device_type(raw: i32) -> Self {
        match raw {
            3 => Self::Vaapi,
            7 => Self::D3d11Va,
            11 => Self::Vulkan,
            other => Self::Other(other),
        }
    }
}

/// One hardware configuration a decoder declares, from
/// `avcodec_get_hw_config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwConfig {
    /// Backend this config belongs to.
    pub accel: HwAccel,
    /// Surface pixel format name (`vaapi`, `vulkan`, `d3d11`, ...), via
    /// `av_get_pix_fmt_name`; kept as a name because the numeric
    /// `AVPixelFormat` values are not a stable contract to hard-code.
    pub surface_format: String,
    /// Raw `AV_CODEC_HW_CONFIG_METHOD_*` bitmask: `0x01` hw device ctx,
    /// `0x02` hw frames ctx, `0x04` internal, `0x08` ad-hoc.
    pub methods: i32,
}

impl HwConfig {
    /// Whether this config can be driven with a caller-created
    /// `AVHWDeviceContext` (`AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX`).
    pub const fn supports_device_ctx(&self) -> bool {
        self.methods & 0x01 != 0
    }
}

/// What the probe found for one codec in the decode set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderInfo {
    /// Codec asked about.
    pub codec: Codec,
    /// Decoder name looked up (`h264`, `hevc`, `av1`, `vp9`).
    pub decoder_name: &'static str,
    /// Whether this build contains that decoder. Selective LGPL builds
    /// may legitimately omit some.
    pub present: bool,
    /// Hardware configs the decoder declares; empty when absent or
    /// software-only.
    pub hw_configs: Vec<HwConfig>,
}

impl DecoderInfo {
    /// Whether the decoder declares a config for `accel`.
    pub fn declares(&self, accel: HwAccel) -> bool {
        self.hw_configs.iter().any(|c| c.accel == accel)
    }
}

/// Licensing verdict for a probed build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LicenseVerdict {
    /// LGPL build: acceptable to load.
    Lgpl,
    /// GPL or nonfree build: refused.
    Rejected(LicenseRejection),
}

impl LicenseVerdict {
    /// Whether decoders may be opened from this build.
    pub const fn is_accepted(&self) -> bool {
        matches!(self, Self::Lgpl)
    }
}

/// Everything learned about an FFmpeg build without opening a decoder.
///
/// Returned even for a rejected build, so callers can show *why* (and
/// tests can assert the refusal) instead of getting a bare error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// libavcodec version `(major, minor, micro)`.
    pub avcodec_version: (u32, u32, u32),
    /// libavutil version `(major, minor, micro)`.
    pub avutil_version: (u32, u32, u32),
    /// Full `avcodec_configuration()` string.
    pub configuration: String,
    /// `avcodec_license()` string.
    pub license: String,
    /// Licensing verdict derived from the two strings above.
    pub verdict: LicenseVerdict,
    /// Whether the avcodec/avutil major pair is inside the ABI range
    /// this crate's struct-prefix assumptions cover.
    pub abi_supported: bool,
    /// Per-codec decoder presence and declared hwaccels, for the whole
    /// decode set (H.264, HEVC, AV1, VP9).
    pub decoders: Vec<DecoderInfo>,
}

impl ProbeReport {
    /// Probe entry for one codec, if it is in the decode set.
    pub fn decoder(&self, codec: Codec) -> Option<&DecoderInfo> {
        self.decoders.iter().find(|d| d.codec == codec)
    }
}

/// The codecs this crate opens, with the FFmpeg decoder name for each.
///
/// Lookup is by name, not numeric `AVCodecID`: names are the stable
/// contract, ids have been renumbered between major versions.
pub const DECODE_SET: [(Codec, &str); 4] = [
    (Codec::H264, "h264"),
    (Codec::H265, "hevc"),
    (Codec::Av1, "av1"),
    (Codec::Vp9, "vp9"),
];

/// Decoder name for a codec, or `None` outside the decode set.
pub fn decoder_name(codec: Codec) -> Option<&'static str> {
    DECODE_SET
        .iter()
        .find(|(c, _)| *c == codec)
        .map(|(_, name)| *name)
}

/// Classify a build from its configuration and license strings.
///
/// Rules, in order:
/// * `--enable-nonfree` anywhere in the configuration, or a license
///   string mentioning nonfree, rejects as nonfree (checked first: a
///   nonfree build is usually also GPL).
/// * `--enable-gpl` in the configuration rejects as GPL.
/// * A license string that says GPL without saying LGPL rejects as GPL
///   (the configuration could theoretically be doctored; the license
///   string is what the build claims to be).
/// * Anything else is treated as LGPL: that is FFmpeg's default when
///   neither flag is given, with or without `--enable-version3`
///   (LGPLv3 is still LGPL).
pub fn classify_license(configuration: &str, license: &str) -> LicenseVerdict {
    let config_tokens = configuration.split_whitespace();
    let mut gpl = false;
    for token in config_tokens {
        match token {
            "--enable-nonfree" => {
                return LicenseVerdict::Rejected(LicenseRejection::Nonfree);
            }
            "--enable-gpl" => gpl = true,
            _ => {}
        }
    }
    let license_lower = license.to_ascii_lowercase();
    if license_lower.contains("nonfree") {
        return LicenseVerdict::Rejected(LicenseRejection::Nonfree);
    }
    if gpl || (license_lower.contains("gpl") && !license_lower.contains("lgpl")) {
        return LicenseVerdict::Rejected(LicenseRejection::Gpl);
    }
    LicenseVerdict::Lgpl
}

/// Whether an avcodec/avutil major pair is inside the supported ABI
/// range. The pairs are FFmpeg's own: each avcodec major ships with
/// exactly one avutil major. The range covers FFmpeg 4.4 (58/56)
/// through 9.x (63/61); the struct prefixes this crate reads
/// (`AVFrame`/`AVPacket`/`AVCodecParameters` heads) are unchanged
/// across it. Outside it, refuse typed instead of guessing offsets.
pub const fn abi_supported(avcodec_major: u32, avutil_major: u32) -> bool {
    matches!(
        (avcodec_major, avutil_major),
        (58, 56) | (59, 57) | (60, 58) | (61, 59) | (62, 60) | (63, 61)
    )
}

/// Candidate sonames for libavcodec, newest first, per platform.
pub fn avcodec_candidates() -> Vec<String> {
    candidates("avcodec", &[63, 62, 61, 60, 59, 58])
}

/// Candidate sonames for libavutil, newest first, per platform.
pub fn avutil_candidates() -> Vec<String> {
    candidates("avutil", &[61, 60, 59, 58, 57, 56])
}

/// Candidate sonames for libswresample, newest first. FFmpeg 9
/// libavcodec links it directly, so a provisioned build must carry
/// it next to the avcodec/avutil pair or the loader resolves a
/// system copy of possibly another build.
pub fn swresample_candidates() -> Vec<String> {
    candidates("swresample", &[7, 6, 5, 4, 3])
}

fn candidates(lib: &str, majors: &[u32]) -> Vec<String> {
    let mut out = Vec::new();
    for major in majors {
        #[cfg(target_os = "windows")]
        out.push(format!("{lib}-{major}.dll"));
        #[cfg(target_os = "macos")]
        out.push(format!("lib{lib}.{major}.dylib"));
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        out.push(format!("lib{lib}.so.{major}"));
    }
    // Unversioned last: a dev symlink may point anywhere, but it is
    // still better than nothing and the version probe gates it.
    #[cfg(target_os = "windows")]
    out.push(format!("{lib}.dll"));
    #[cfg(target_os = "macos")]
    out.push(format!("lib{lib}.dylib"));
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    out.push(format!("lib{lib}.so"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lgpl_default_and_version3_accepted() {
        assert_eq!(
            classify_license("--prefix=/usr --enable-shared", "LGPL version 2.1 or later"),
            LicenseVerdict::Lgpl
        );
        assert_eq!(
            classify_license(
                "--enable-version3 --disable-encoders",
                "LGPL version 3 or later"
            ),
            LicenseVerdict::Lgpl
        );
    }

    #[test]
    fn gpl_configuration_rejected() {
        // Shape of a distro build: GPL even though decoders are LGPL code.
        let config = "--prefix=/usr --enable-gpl --enable-libx264 --enable-shared";
        assert_eq!(
            classify_license(config, "GPL version 2 or later"),
            LicenseVerdict::Rejected(LicenseRejection::Gpl)
        );
        // Configuration alone is enough, whatever the license string says.
        assert_eq!(
            classify_license(config, "LGPL version 2.1 or later"),
            LicenseVerdict::Rejected(LicenseRejection::Gpl)
        );
    }

    #[test]
    fn nonfree_rejected_first() {
        assert_eq!(
            classify_license(
                "--enable-gpl --enable-nonfree --enable-libfdk-aac",
                "nonfree and unredistributable"
            ),
            LicenseVerdict::Rejected(LicenseRejection::Nonfree)
        );
    }

    #[test]
    fn license_string_cross_checked() {
        // No --enable-gpl token, but the build claims GPL: refuse.
        assert_eq!(
            classify_license("--enable-shared", "GPL version 3 or later"),
            LicenseVerdict::Rejected(LicenseRejection::Gpl)
        );
        // LGPL contains "GPL" as a substring; must not false-positive.
        assert_eq!(
            classify_license("", "LGPL version 2.1 or later"),
            LicenseVerdict::Lgpl
        );
    }

    #[test]
    fn similar_tokens_do_not_match() {
        // --disable-gpl / --enable-gpl-ish must not trip the exact-token check.
        assert_eq!(
            classify_license("--disable-gpl --enable-shared", "LGPL version 2.1 or later"),
            LicenseVerdict::Lgpl
        );
    }

    #[test]
    fn abi_pairs() {
        assert!(abi_supported(60, 58));
        assert!(abi_supported(63, 61));
        assert!(!abi_supported(60, 59)); // mismatched pair
        assert!(!abi_supported(57, 55)); // too old
        assert!(!abi_supported(64, 62)); // unknown future
    }

    #[test]
    fn hwaccel_device_types_round_trip() {
        for accel in [HwAccel::Vaapi, HwAccel::Vulkan, HwAccel::D3d11Va] {
            assert_eq!(HwAccel::from_device_type(accel.device_type()), accel);
        }
        assert_eq!(HwAccel::from_device_type(2), HwAccel::Other(2));
    }
}
