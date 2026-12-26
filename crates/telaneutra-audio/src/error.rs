//! Typed failures. Every way loading, decoding, or opening an output
//! can refuse is a distinct variant; nothing panics on a missing
//! library, a wrongly-licensed FFmpeg, or an absent audio device.

use std::fmt;
use std::path::PathBuf;

use crate::format::AudioCodec;
use crate::output::{Backend, PassthroughFormat};

/// Why a probed FFmpeg build was refused on licensing grounds.
/// Same rule as telaneutra-decode: LGPL decode-only builds are accepted,
/// GPL/nonfree builds are refused before any decoder opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LicenseRejection {
    /// Built with `--enable-gpl` (or reports a GPL license string).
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

/// Everything that can go wrong in telaneutra-audio.
#[derive(Debug)]
#[non_exhaustive]
pub enum AudioError {
    /// No candidate shared library could be loaded. Carries every
    /// name/path tried, in order, for diagnostics.
    LibraryNotFound {
        /// What was being loaded (`libavcodec`, `libasound`, ...).
        library: &'static str,
        /// Sonames/paths attempted.
        tried: Vec<String>,
    },
    /// A library file was found but dlopen failed (wrong arch,
    /// missing transitive dependency, ...).
    LibraryLoad {
        /// Path that failed to load.
        path: PathBuf,
        /// Loader error message.
        message: String,
    },
    /// A required symbol is absent: the library is not what it claims
    /// to be, or is too old.
    MissingSymbol {
        /// Library the symbol was expected in.
        library: &'static str,
        /// Symbol name.
        symbol: &'static str,
    },
    /// The FFmpeg build is GPL or nonfree; refused before any decoder
    /// opens.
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
    /// The loaded FFmpeg build has no decoder for this codec
    /// (selective build without it).
    DecoderNotFound {
        /// Codec asked for.
        codec: AudioCodec,
        /// Decoder name looked up (`aac`, `opus`, `flac`, `mp3`).
        decoder_name: &'static str,
    },
    /// `avcodec_open2` (or context allocation) failed.
    OpenFailed {
        /// Codec being opened.
        codec: AudioCodec,
        /// FFmpeg error code (negative AVERROR), 0 for allocation
        /// failure.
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
    /// EAGAIN/EOF), or produced a frame whose geometry contradicts
    /// the declared stream format.
    ReceiveFailed {
        /// FFmpeg error code (negative AVERROR), 0 for bad geometry.
        code: i32,
        /// Detail.
        message: String,
    },
    /// Decoder produced a sample format this crate does not convert
    /// to interleaved `f32` (anything but the `u8`/`s16`/`s32`/
    /// `flt`/`dbl` family, packed or planar).
    UnsupportedSampleFormat {
        /// `av_get_sample_fmt_name` of the format, e.g. `s64p`.
        name: String,
        /// Raw `AVSampleFormat` value.
        raw: i32,
    },
    /// A stream/output format outside the supported range (zero or
    /// absurd sample rate, zero or too many channels).
    InvalidFormat {
        /// What was wrong.
        message: String,
    },
    /// The output backend cannot be used here: library missing,
    /// daemon absent, no device, or backend not wired on this
    /// platform. Declared, never faked as a silent sink.
    OutputUnavailable {
        /// Backend that was asked for.
        backend: Backend,
        /// Why it is unavailable.
        message: String,
    },
    /// Opening or writing to an output device failed.
    OutputFailed {
        /// Backend in use.
        backend: Backend,
        /// Backend error code (negative errno-style for ALSA), 0 when
        /// the backend reports no code.
        code: i32,
        /// Backend error text.
        message: String,
    },
    /// Bitstream passthrough was requested but this backend does not
    /// declare it (see `PassthroughSupport`); decode to PCM instead.
    PassthroughUnsupported {
        /// Backend in use.
        backend: Backend,
        /// Format that was asked for.
        format: PassthroughFormat,
    },
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibraryNotFound { library, tried } => {
                write!(f, "{library} not found; tried: {}", tried.join(", "))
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
            Self::InvalidPacket { size } => write!(f, "invalid packet of {size} bytes"),
            Self::SendFailed { code, message } => {
                write!(f, "avcodec_send_packet failed ({code}): {message}")
            }
            Self::ReceiveFailed { code, message } => {
                write!(f, "avcodec_receive_frame failed ({code}): {message}")
            }
            Self::UnsupportedSampleFormat { name, raw } => {
                write!(f, "unsupported decoded sample format {name} ({raw})")
            }
            Self::InvalidFormat { message } => write!(f, "invalid audio format: {message}"),
            Self::OutputUnavailable { backend, message } => {
                write!(f, "{} output unavailable: {message}", backend.name())
            }
            Self::OutputFailed {
                backend,
                code,
                message,
            } => write!(f, "{} output failed ({code}): {message}", backend.name()),
            Self::PassthroughUnsupported { backend, format } => write!(
                f,
                "{} passthrough is not declared by the {} backend; decode to PCM",
                format.name(),
                backend.name()
            ),
        }
    }
}

impl std::error::Error for AudioError {}
