//! Typed failures. Every way the dynamic FFmpeg binding can refuse or
//! fail is a distinct variant; nothing panics on a missing, mismatched,
//! or wrongly-licensed library.

use std::fmt;
use std::path::PathBuf;

use telaneutra_video::Codec;

/// Why a probed FFmpeg build was refused on licensing grounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LicenseRejection {
    /// Built with `--enable-gpl` (or reports a GPL license string):
    /// linking/loading it would make the combined work GPL.
    Gpl,
    /// Built with `--enable-nonfree`: not redistributable at all.
    Nonfree,
}

impl fmt::Display for LicenseRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gpl => write!(f, "GPL build (--enable-gpl)"),
            Self::Nonfree => write!(f, "nonfree build (--enable-nonfree)"),
        }
    }
}

/// Everything that can go wrong loading, probing, opening, or decoding.
#[derive(Debug)]
#[non_exhaustive]
pub enum DecodeError {
    /// No candidate `libavcodec`/`libavutil` could be loaded. Carries
    /// every name/path tried, in order, for diagnostics.
    LibraryNotFound {
        /// Sonames/paths attempted.
        tried: Vec<String>,
    },
    /// A library file was found but dlopen failed (wrong arch, missing
    /// transitive dependency, ...).
    LibraryLoad {
        /// Path that failed to load.
        path: PathBuf,
        /// Loader error message.
        message: String,
    },
    /// A required symbol is absent: the library is not the FFmpeg it
    /// claims to be, or is too old.
    MissingSymbol {
        /// Library the symbol was expected in (`libavcodec`/`libavutil`).
        library: &'static str,
        /// Symbol name.
        symbol: &'static str,
    },
    /// The build is GPL or nonfree; refused before any decoder opens.
    LicenseRejected {
        /// Which licensing problem was found.
        reason: LicenseRejection,
        /// The build's full `avcodec_configuration()` string.
        configuration: String,
        /// The build's `avcodec_license()` string.
        license: String,
    },
    /// libavcodec/libavutil major versions outside the ABI range whose
    /// stable struct prefixes this crate relies on, or a mismatched
    /// avcodec/avutil pair.
    UnsupportedVersion {
        /// libavcodec version as `(major, minor, micro)`.
        avcodec: (u32, u32, u32),
        /// libavutil version as `(major, minor, micro)`.
        avutil: (u32, u32, u32),
    },
    /// Codec outside the decode set this crate opens (H.264/HEVC/AV1/VP9).
    UnsupportedCodec(Codec),
    /// The loaded build has no decoder for this codec (selective build
    /// without it, e.g. no AV1 decoder compiled in).
    DecoderNotFound {
        /// Codec asked for.
        codec: Codec,
        /// Decoder name looked up (`h264`, `hevc`, `av1`, `vp9`).
        decoder_name: &'static str,
    },
    /// `avcodec_open2` (or context allocation) failed.
    OpenFailed {
        /// Codec being opened.
        codec: Codec,
        /// FFmpeg error code (negative AVERROR), 0 for allocation failure.
        code: i32,
        /// `av_strerror` text, when available.
        message: String,
    },
    /// Hardware decode was required but cannot be wired up for this
    /// decoder/build: the decoder does not declare the accel with a
    /// device-context config, the runtime ABI discovery (see
    /// `sys` module docs) failed closed, or a symbol the hw path
    /// needs is absent. Never a silent software decode.
    HwDecodeUnsupported {
        /// The hwaccel that was required.
        accel: crate::HwAccel,
        /// Why it cannot be wired (undeclared, no integrated
        /// device under the device policy, ABI discovery, ...).
        message: String,
    },
    /// Hardware decode was required and opened, but decoding fell
    /// back to a software frame (hw format not offered for this
    /// stream profile, or hwaccel initialisation failed and FFmpeg
    /// retried without it). The software frame is not delivered.
    HwDecodeFailed {
        /// The hwaccel that was required.
        accel: crate::HwAccel,
        /// Detail (which fallback was observed).
        message: String,
    },
    /// A GPU surface was decoded but downloading it to a CPU
    /// NV12/P010 frame (`av_hwframe_transfer_data`) failed, or the
    /// only downloadable format would lose bit depth. The frame is
    /// not delivered; reopening in software is the caller's call.
    HwDownloadFailed {
        /// The hwaccel that produced the surface.
        accel: crate::HwAccel,
        /// FFmpeg error code (negative AVERROR), 0 for a format
        /// refusal after a successful transfer.
        code: i32,
        /// `av_strerror` text or format detail.
        message: String,
    },
    /// Creating a hardware device context failed (no GPU/driver, headless
    /// session, hwaccel not compiled in, ...).
    HwDeviceFailed {
        /// The hwaccel probed.
        accel: crate::HwAccel,
        /// FFmpeg error code (negative AVERROR).
        code: i32,
        /// `av_strerror` text, when available.
        message: String,
    },
    /// Packet rejected before reaching FFmpeg (empty, or larger than
    /// `i32::MAX` bytes).
    InvalidPacket {
        /// Packet size in bytes.
        size: usize,
    },
    /// `avcodec_send_packet` failed with a real error (not EAGAIN).
    SendFailed {
        /// FFmpeg error code (negative AVERROR).
        code: i32,
        /// `av_strerror` text, when available.
        message: String,
    },
    /// `avcodec_receive_frame` failed with a real error (not
    /// EAGAIN/EOF), or produced a frame with impossible geometry.
    ReceiveFailed {
        /// FFmpeg error code (negative AVERROR), 0 for bad geometry.
        code: i32,
        /// Detail.
        message: String,
    },
    /// Decoder produced a pixel format this crate does not map to
    /// telaneutra-video types (anything but NV12/P010/I420 and the planar
    /// 10-bit form converted to P010).
    UnsupportedPixelFormat {
        /// `av_get_pix_fmt_name` of the format, e.g. `yuv422p`.
        name: String,
        /// Raw `AVPixelFormat` value.
        raw: i32,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibraryNotFound { tried } => {
                write!(
                    f,
                    "FFmpeg isn't installed on this system (tried: {}); \
                     telaneutra can download a small LGPL build verified \
                     by checksum into its own cache folder",
                    tried.join(", ")
                )
            }
            Self::LibraryLoad { path, message } => {
                write!(f, "failed to load {}: {message}", path.display())
            }
            Self::MissingSymbol { library, symbol } => {
                write!(f, "{library} is missing required symbol {symbol}")
            }
            Self::LicenseRejected { reason, .. } => write!(
                f,
                "the FFmpeg on this system is a {reason}, and telaneutra \
                 only loads LGPL FFmpeg builds, so playback can't start \
                 with it (most distributions ship FFmpeg this way); \
                 telaneutra can download a small LGPL build verified by \
                 checksum into its own cache folder, or use a compatible \
                 build you already have"
            ),
            Self::UnsupportedVersion { avcodec, avutil } => write!(
                f,
                "unsupported FFmpeg ABI: libavcodec {}.{}.{}, libavutil {}.{}.{}",
                avcodec.0, avcodec.1, avcodec.2, avutil.0, avutil.1, avutil.2
            ),
            Self::UnsupportedCodec(codec) => {
                write!(f, "codec {} is not in the decode set", codec.name())
            }
            Self::DecoderNotFound {
                codec,
                decoder_name,
            } => write!(
                f,
                "no {} decoder ({decoder_name}) in this FFmpeg build",
                codec.name()
            ),
            Self::OpenFailed {
                codec,
                code,
                message,
            } => write!(
                f,
                "opening {} decoder failed ({code}): {message}",
                codec.name()
            ),
            Self::HwDecodeUnsupported { accel, message } => write!(
                f,
                "hardware decode via {accel:?} is not available: {message}; \
                 use HwPreference::Prefer for software fallback"
            ),
            Self::HwDecodeFailed { accel, message } => {
                write!(f, "hardware decode via {accel:?} failed: {message}")
            }
            Self::HwDownloadFailed {
                accel,
                code,
                message,
            } => write!(
                f,
                "downloading {accel:?} surface failed ({code}): {message}"
            ),
            Self::HwDeviceFailed {
                accel,
                code,
                message,
            } => write!(f, "creating {accel:?} device failed ({code}): {message}"),
            Self::InvalidPacket { size } => write!(f, "invalid packet of {size} bytes"),
            Self::SendFailed { code, message } => {
                write!(f, "avcodec_send_packet failed ({code}): {message}")
            }
            Self::ReceiveFailed { code, message } => {
                write!(f, "avcodec_receive_frame failed ({code}): {message}")
            }
            Self::UnsupportedPixelFormat { name, raw } => {
                write!(f, "unsupported decoded pixel format {name} ({raw})")
            }
        }
    }
}

impl std::error::Error for DecodeError {}
