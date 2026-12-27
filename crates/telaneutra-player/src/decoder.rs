//! The decoder seam of the pipeline.
//!
//! The player talks to decoders through [`VideoDecoder`] /
//! [`DecoderFactory`] so the real FFmpeg binding ([`telaneutra_decode`],
//! adapted by [`FfmpegDecoderFactory`]) and test fakes are
//! interchangeable. The send/receive asymmetry mirrors FFmpeg's
//! `avcodec_send_packet` / `avcodec_receive_frame`: a decoder may need
//! draining before it accepts the next packet, and frames come out in
//! presentation order, possibly several packets after they went in.
//!
//! Hardware fallback is explicit at this seam: a factory asked for
//! hardware either returns a decoder whose [`VideoDecoder::backend`]
//! *is* hardware, returns a software decoder that names what it fell
//! back from, or fails with [`DecodeFailure::HardwareUnavailable`].
//! The player turns every one of those into a metric and an event;
//! nothing silently believes it got GPU frames.

use std::fmt;

use telaneutra_decode::{
    DecodeError, Decoder, DecoderConfig, Ffmpeg, HwAccel, HwPreference, Packet, ReceiveOutcome,
    SendOutcome,
};
use telaneutra_video::Codec;
use telaneutra_video::format::FrameLayout;
use telaneutra_video::frame::ReferenceKind;
use telaneutra_video::time::{TimeDelta, Timestamp};

use crate::Generation;

/// How the player should treat hardware decode for a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwPolicy {
    /// Software decode, no questions asked.
    Software,
    /// Prefer the named hwaccel; fall back to software *explicitly*
    /// (metric + event) when it cannot be opened or fails mid-stream.
    Prefer(HwAccel),
    /// Require the named hwaccel; opening fails typed instead of
    /// falling back.
    Require(HwAccel),
}

impl HwPolicy {
    /// The hwaccel this policy wants, if any.
    pub const fn accel(self) -> Option<HwAccel> {
        match self {
            Self::Software => None,
            Self::Prefer(accel) | Self::Require(accel) => Some(accel),
        }
    }

    /// True when a hardware failure may degrade to software.
    pub const fn allows_fallback(self) -> bool {
        matches!(self, Self::Prefer(_))
    }
}

impl Default for HwPolicy {
    /// Prefer VA-API (the Linux hwaccel) with explicit fallback.
    /// Hosts on other platforms set their own policy.
    fn default() -> Self {
        Self::Prefer(HwAccel::Vaapi)
    }
}

/// What one decoder open is asking for. Mirrors [`HwPolicy`] at the
/// factory boundary so a factory can distinguish "prefer" (may return
/// declared software) from "require" (must fail).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwRequest {
    /// Open software decode.
    Software,
    /// Open hardware if possible; declared software is acceptable.
    Prefer(HwAccel),
    /// Open hardware or fail.
    Require(HwAccel),
}

/// Which decode path a live decoder is actually on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecodeBackend {
    /// Hardware decode via this hwaccel.
    Hardware(HwAccel),
    /// Software decode. `fallback_from` names the hwaccel that was
    /// wanted but not obtained; `None` means software was asked for.
    Software {
        /// Hwaccel that fell back, when this was a fallback.
        fallback_from: Option<HwAccel>,
    },
}

impl DecodeBackend {
    /// True on the hardware path.
    pub const fn is_hardware(self) -> bool {
        matches!(self, Self::Hardware(_))
    }

    /// The hwaccel this backend fell back from, if it did.
    pub const fn fallback_from(self) -> Option<HwAccel> {
        match self {
            Self::Hardware(_) => None,
            Self::Software { fallback_from } => fallback_from,
        }
    }
}

/// Why a decoder refused or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeFailure {
    /// The requested hwaccel cannot be opened on this machine/build.
    HardwareUnavailable {
        /// Hwaccel that was requested.
        accel: HwAccel,
        /// Diagnostic detail.
        message: String,
    },
    /// Hardware decode failed mid-stream (device lost, surface pool
    /// exhausted, driver reset). The player may reopen in software
    /// and re-seek to the playhead when the policy allows fallback.
    HardwareFailed {
        /// Hwaccel that failed.
        accel: HwAccel,
        /// Diagnostic detail.
        message: String,
    },
    /// Codec/profile/pixel-format outside what the decoder supports.
    Unsupported {
        /// Diagnostic detail.
        message: String,
    },
    /// Any other decode failure. Not recoverable by fallback.
    Failed {
        /// Diagnostic detail.
        message: String,
    },
}

impl DecodeFailure {
    /// True for the two hardware failure kinds the fallback path
    /// handles.
    pub const fn is_hardware(&self) -> bool {
        matches!(
            self,
            Self::HardwareUnavailable { .. } | Self::HardwareFailed { .. }
        )
    }

    /// The hwaccel involved, for hardware failures.
    pub const fn accel(&self) -> Option<HwAccel> {
        match self {
            Self::HardwareUnavailable { accel, .. } | Self::HardwareFailed { accel, .. } => {
                Some(*accel)
            }
            _ => None,
        }
    }
}

impl fmt::Display for DecodeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HardwareUnavailable { accel, message } => {
                write!(f, "hardware decode via {accel:?} unavailable: {message}")
            }
            Self::HardwareFailed { accel, message } => {
                write!(f, "hardware decode via {accel:?} failed: {message}")
            }
            Self::Unsupported { message } => write!(f, "unsupported stream: {message}"),
            Self::Failed { message } => write!(f, "decode failed: {message}"),
        }
    }
}

impl std::error::Error for DecodeFailure {}

/// One compressed access unit on its way into the decoder, tagged
/// with the playback generation it belongs to. Packets from a stale
/// generation (pre-seek) are never sent: the player flushes instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPacket {
    /// Presentation timestamp on the media timeline.
    pub pts: Timestamp,
    /// Frame duration, when the container signals it.
    pub duration: Option<TimeDelta>,
    /// Keyframe (sync sample) flag from the container.
    pub keyframe: bool,
    /// Playback generation this packet was demuxed under.
    pub generation: Generation,
    /// Compressed payload, copied out of the source.
    pub data: Vec<u8>,
}

/// One decoded frame on its way to the scheduler.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    /// Plane geometry and pixel format.
    pub layout: FrameLayout,
    /// Plane bytes, `layout.total_len()` long.
    pub data: Vec<u8>,
    /// Presentation timestamp, when the decoder knows it. The player
    /// falls back to the oldest unpresented packet pts when absent.
    pub pts: Option<Timestamp>,
    /// Frame duration, when known.
    pub duration: Option<TimeDelta>,
    /// Whether later frames may reference this one. Decoders that do
    /// not know must say [`ReferenceKind::Reference`]: the scheduler
    /// only drops frames declared disposable.
    pub reference: ReferenceKind,
}

/// Outcome of [`VideoDecoder::send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendStep {
    /// Packet accepted (or draining started).
    Accepted,
    /// Decoder is full: receive frames, then resend the same packet.
    NeedReceiveFirst,
}

/// Outcome of [`VideoDecoder::receive`].
#[derive(Debug)]
pub enum ReceiveStep {
    /// A decoded frame in presentation order.
    Frame(Box<DecodedFrame>),
    /// No frame ready: send more packets.
    NeedMoreInput,
    /// Draining finished; every frame has been delivered.
    EndOfStream,
}

/// A video decoder instance for one stream.
pub trait VideoDecoder {
    /// Which path this decoder is actually on. Live, not cached
    /// at open: a decoder that falls back mid-stream must say so
    /// here, or metrics/HUD keep claiming hardware.
    fn backend(&self) -> DecodeBackend;

    /// Human label for the hardware device actually in use
    /// (`iGPU renderD128, download nv12`), when hardware is
    /// active. For HUD/metrics; `None` in software or when the
    /// decoder cannot name its device.
    fn hw_device_label(&self) -> Option<String> {
        None
    }

    /// Send one packet, or `None` to start draining at end of stream.
    /// On [`SendStep::NeedReceiveFirst`] the packet was not consumed.
    fn send(&mut self, packet: Option<&EncodedPacket>) -> Result<SendStep, DecodeFailure>;

    /// Receive the next frame in presentation order.
    fn receive(&mut self) -> Result<ReceiveStep, DecodeFailure>;

    /// Receive, reusing `spare` as the frame buffer when the
    /// decoder copies planes out (the FFmpeg path). On a frame,
    /// `spare` is emptied into it; otherwise it keeps its capacity
    /// for the next attempt. Decoders that allocate internally
    /// ignore it.
    fn receive_into(&mut self, spare: &mut Vec<u8>) -> Result<ReceiveStep, DecodeFailure> {
        let _ = spare;
        self.receive()
    }

    /// Discard buffered state (seek). Also clears draining mode.
    fn flush(&mut self);
}

/// Parameters for opening one decoder.
#[derive(Debug, Clone)]
pub struct DecoderRequest {
    /// Codec to decode.
    pub codec: Codec,
    /// Codec configuration record from the container (avcC, hvcC,
    /// AV1 config), when the stream carries one.
    pub codec_private: Option<Vec<u8>>,
    /// Hardware acceleration request.
    pub hw: HwRequest,
}

/// Opens decoders. The player owns one factory and reopens through it
/// for hardware-to-software fallback, so factories must be reusable.
pub trait DecoderFactory {
    /// The decoder type this factory produces.
    type Decoder: VideoDecoder;

    /// Open a decoder for `request`.
    fn open(&mut self, request: &DecoderRequest) -> Result<Self::Decoder, DecodeFailure>;
}

/// [`DecoderFactory`] over the dynamically loaded FFmpeg binding.
///
/// Timestamps cross this adapter in nanosecond ticks: packet pts goes
/// in as `pts.as_nanos()` and frame pts comes back the same way, so
/// the round trip is exact.
pub struct FfmpegDecoderFactory {
    ffmpeg: Ffmpeg,
}

impl FfmpegDecoderFactory {
    /// Load FFmpeg (typed refusal on missing/GPL/nonfree builds).
    pub fn load() -> Result<Self, DecodeError> {
        Ok(Self {
            ffmpeg: Ffmpeg::load()?,
        })
    }

    /// Wrap an already-loaded FFmpeg.
    pub fn new(ffmpeg: Ffmpeg) -> Self {
        Self { ffmpeg }
    }
}

impl DecoderFactory for FfmpegDecoderFactory {
    type Decoder = FfmpegVideoDecoder;

    fn open(&mut self, request: &DecoderRequest) -> Result<Self::Decoder, DecodeFailure> {
        let hw = match request.hw {
            HwRequest::Software => HwPreference::Software,
            HwRequest::Prefer(accel) => HwPreference::Prefer(accel),
            HwRequest::Require(accel) => HwPreference::Require(accel),
        };
        let config = DecoderConfig {
            codec: request.codec,
            extradata: request.codec_private.clone(),
            hw,
            // Integrated-class GPU only: decode must not wake a
            // discrete GPU. No integrated device is a typed
            // fallback to software, recorded as such.
            hw_device: telaneutra_decode::HwDevicePolicy::PreferIntegrated,
        };
        let inner = self.ffmpeg.open(config).map_err(map_decode_error)?;
        Ok(FfmpegVideoDecoder { inner })
    }
}

/// A [`VideoDecoder`] backed by one FFmpeg decoder context.
pub struct FfmpegVideoDecoder {
    inner: Decoder,
}

impl VideoDecoder for FfmpegVideoDecoder {
    fn backend(&self) -> DecodeBackend {
        // Live from telaneutra-decode's accounting: hardware only
        // while a hw session is active and has not fallen back.
        match self.inner.hw_active() {
            Some(accel) => DecodeBackend::Hardware(accel),
            None => DecodeBackend::Software {
                fallback_from: self.inner.hw_fallback(),
            },
        }
    }

    fn hw_device_label(&self) -> Option<String> {
        let stats = self.inner.hw_stats();
        if !stats.active {
            return None;
        }
        let device = stats.device?;
        Some(match stats.download_format {
            Some(format) => format!("{}, download {format}", device.label),
            None => device.label,
        })
    }

    fn send(&mut self, packet: Option<&EncodedPacket>) -> Result<SendStep, DecodeFailure> {
        let packet = packet.map(|p| Packet {
            data: &p.data,
            pts: Some(p.pts.as_nanos()),
            dts: None,
            duration: p.duration.map(|d| d.as_nanos()),
            keyframe: p.keyframe,
        });
        match self.inner.send(packet).map_err(map_decode_error)? {
            SendOutcome::Accepted => Ok(SendStep::Accepted),
            SendOutcome::NeedReceiveFirst => Ok(SendStep::NeedReceiveFirst),
        }
    }

    fn receive(&mut self) -> Result<ReceiveStep, DecodeFailure> {
        self.receive_into(&mut Vec::new())
    }

    fn receive_into(&mut self, spare: &mut Vec<u8>) -> Result<ReceiveStep, DecodeFailure> {
        match self.inner.receive_into(spare).map_err(map_decode_error)? {
            ReceiveOutcome::Frame(frame) => Ok(ReceiveStep::Frame(Box::new(DecodedFrame {
                layout: frame.layout,
                data: frame.data,
                pts: frame.pts_ticks.map(Timestamp::from_nanos),
                duration: None,
                // FFmpeg's pict_type sits outside the stable struct
                // prefix telaneutra-decode reads, so disposability is
                // unknown: declare reference, never drop on a guess.
                reference: ReferenceKind::Reference,
            }))),
            ReceiveOutcome::NeedMoreInput => Ok(ReceiveStep::NeedMoreInput),
            ReceiveOutcome::EndOfStream => Ok(ReceiveStep::EndOfStream),
        }
    }

    fn flush(&mut self) {
        self.inner.flush();
    }
}

fn map_decode_error(err: DecodeError) -> DecodeFailure {
    match &err {
        DecodeError::HwDecodeUnsupported { accel, .. }
        | DecodeError::HwDeviceFailed { accel, .. } => DecodeFailure::HardwareUnavailable {
            accel: *accel,
            message: err.to_string(),
        },
        // Mid-stream hw failures: the player may reopen in
        // software under Prefer instead of ending playback.
        DecodeError::HwDecodeFailed { accel, .. } | DecodeError::HwDownloadFailed { accel, .. } => {
            DecodeFailure::HardwareFailed {
                accel: *accel,
                message: err.to_string(),
            }
        }
        DecodeError::UnsupportedCodec(_)
        | DecodeError::DecoderNotFound { .. }
        | DecodeError::UnsupportedPixelFormat { .. } => DecodeFailure::Unsupported {
            message: err.to_string(),
        },
        _ => DecodeFailure::Failed {
            message: err.to_string(),
        },
    }
}
