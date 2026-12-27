//! The safe decode surface: load (with licensing refusal), open a
//! decoder for H.264/HEVC/AV1/VP9, send packets, receive frames
//! mapped to telaneutra-video types.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use telaneutra_video::{Codec, Dimensions, FrameLayout, PixelFormat};

use crate::device::{
    DeviceClass, HwDeviceInfo, HwDevicePolicy, scan_drm_devices, select_integrated,
};
use crate::error::DecodeError;
use crate::probe::{self, HwAccel, LicenseVerdict, ProbeReport};
use crate::sys::{self, DownloadAction, HwOpenError, HwSession, Loaded, PacketData, RawFrame};

/// Probe the system FFmpeg without refusing anything: the report says
/// what was found, including a GPL/nonfree verdict. Errors only when
/// no library could be loaded or symbols are missing.
///
/// `TELANEUTRA_AVCODEC_PATH`/`TELANEUTRA_AVUTIL_PATH` pin exact files when set.
pub fn probe_system() -> Result<ProbeReport, DecodeError> {
    Ok(sys::load_system()?.report.clone())
}

/// Probe specific library files; see [`probe_system`].
pub fn probe_from(avcodec: &Path, avutil: &Path) -> Result<ProbeReport, DecodeError> {
    Ok(sys::load_from(avcodec, avutil)?.report.clone())
}

/// A loaded, accepted FFmpeg: LGPL verdict and supported ABI, checked
/// once at load. Decoders borrow it through an `Arc`, so the libraries
/// stay loaded exactly as long as they are used.
#[derive(Clone)]
pub struct Ffmpeg {
    loaded: Arc<Loaded>,
}

impl std::fmt::Debug for Ffmpeg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ffmpeg")
            .field("avcodec_version", &self.loaded.report.avcodec_version)
            .field("avutil_version", &self.loaded.report.avutil_version)
            .finish()
    }
}

impl Ffmpeg {
    /// Load a usable FFmpeg, resolving in order: an explicit
    /// `TELANEUTRA_AVCODEC_PATH`/`TELANEUTRA_AVUTIL_PATH` pin, a
    /// previously provisioned selective LGPL build in the local
    /// cache (see [`crate::provision`]), then the system libraries.
    /// GPL/nonfree builds and unsupported ABI pairs are refused
    /// with typed errors wherever they are found; when the system
    /// build is the problem, the error message explains the remedy
    /// instead of just refusing. Use [`crate::availability`] when
    /// the caller wants to offer the download itself.
    pub fn load() -> Result<Self, DecodeError> {
        match crate::availability() {
            crate::Availability::Ready { source, .. } => match source {
                crate::FfmpegSource::Cache(dir) => {
                    let (codec, util) =
                        crate::cached_pair_in(&dir).ok_or_else(|| DecodeError::LibraryLoad {
                            path: dir,
                            message: "cached FFmpeg libraries disappeared".to_owned(),
                        })?;
                    Self::load_from(&codec, &util)
                }
                // Env pin and system both resolve through load_system.
                _ => Self::accept(sys::load_system()?),
            },
            crate::Availability::NeedsProvision { problem } => Err(problem.into_decode_error()),
        }
    }

    /// Load specific library files (a bundled selective LGPL build),
    /// with the same refusals as [`Ffmpeg::load`].
    pub fn load_from(avcodec: &Path, avutil: &Path) -> Result<Self, DecodeError> {
        Self::accept(sys::load_from(avcodec, avutil)?)
    }

    fn accept(loaded: Arc<Loaded>) -> Result<Self, DecodeError> {
        let report = &loaded.report;
        if let LicenseVerdict::Rejected(reason) = &report.verdict {
            return Err(DecodeError::LicenseRejected {
                reason: *reason,
                configuration: report.configuration.clone(),
                license: report.license.clone(),
            });
        }
        if !report.abi_supported {
            return Err(DecodeError::UnsupportedVersion {
                avcodec: report.avcodec_version,
                avutil: report.avutil_version,
            });
        }
        Ok(Self { loaded })
    }

    /// The probe report gathered at load time.
    pub fn probe(&self) -> &ProbeReport {
        &self.loaded.report
    }

    /// Runtime half of the hwaccel probe: try creating a device
    /// context for `accel` under `policy` and release it. A decoder
    /// declaring VAAPI says nothing about whether a GPU/driver is
    /// usable in this session; this does. Under the default
    /// [`HwDevicePolicy::PreferIntegrated`] only an integrated-class
    /// device is opened, so probing cannot wake a discrete GPU.
    pub fn probe_hw_device(
        &self,
        accel: HwAccel,
        policy: &HwDevicePolicy,
    ) -> Result<HwDeviceInfo, DecodeError> {
        let (device_name, info) =
            resolve_device(policy, accel).map_err(|fallback| DecodeError::HwDecodeUnsupported {
                accel,
                message: fallback.to_string(),
            })?;
        self.loaded.probe_hw_device(accel, device_name.as_deref())?;
        Ok(info)
    }

    /// Open a decoder. See [`DecoderConfig`].
    pub fn open(&self, config: DecoderConfig) -> Result<Decoder, DecodeError> {
        Decoder::open(self.loaded.clone(), config)
    }
}

/// How to treat hardware acceleration when opening a decoder.
///
/// VAAPI and Vulkan Video (and any accel the decoder declares with a
/// device-context config) are wired for real: a device context is
/// created, installed in the codec context, `get_format` chooses the
/// GPU surface format, and each surface is downloaded explicitly to
/// an NV12/P010 CPU frame (telaneutra-video has no GPU lease type, so no
/// zero-copy is pretended). Fallback is explicit and measured in
/// [`Decoder::hw_stats`], never silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwPreference {
    /// Software decode, no questions asked.
    Software,
    /// Prefer this hwaccel; on any hw failure fall back to software
    /// and say so in [`Decoder::hw_fallback`]/[`Decoder::hw_stats`].
    Prefer(HwAccel),
    /// Require this hwaccel; succeed only with real hw decode.
    /// Open fails typed when the accel is undeclared, the device
    /// cannot be created, or the ABI discovery fails closed; if
    /// decoding later falls back to a software frame, `receive`
    /// fails typed instead of delivering it.
    Require(HwAccel),
}

/// Why a preferred hwaccel fell back to software. Recorded in
/// [`HwStats::fallback`]; the metric surface callers should count.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HwFallback {
    /// The decoder declares no device-context config for the accel.
    NotDeclared,
    /// Runtime ABI discovery or a hw symbol is unavailable; detail
    /// says which. Software decode is unaffected.
    Unsupported(String),
    /// Creating the hw device failed (no GPU/driver/session).
    DeviceFailed {
        /// FFmpeg error code.
        code: i32,
        /// `av_strerror` text.
        message: String,
    },
    /// Opening the decoder with the device installed failed.
    OpenFailed {
        /// FFmpeg error code.
        code: i32,
        /// `av_strerror` text.
        message: String,
    },
    /// The hw surface format was never offered for this stream
    /// (unsupported profile/resolution for the accel).
    FormatNotOffered,
    /// The hw format was offered, hwaccel initialisation failed, and
    /// FFmpeg retried `get_format` without it.
    HwInitFailed,
    /// No integrated-class device exists to select under
    /// [`HwDevicePolicy::PreferIntegrated`]. The default device is
    /// not tried: it might be a discrete GPU.
    NoIntegratedDevice,
}

impl std::fmt::Display for HwFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotDeclared => f.write_str("decoder does not declare this hwaccel"),
            Self::Unsupported(detail) => write!(f, "hwaccel unsupported here: {detail}"),
            Self::DeviceFailed { code, message } => {
                write!(f, "hw device creation failed ({code}): {message}")
            }
            Self::OpenFailed { code, message } => {
                write!(
                    f,
                    "opening decoder with hw device failed ({code}): {message}"
                )
            }
            Self::FormatNotOffered => f.write_str("hw surface format not offered for this stream"),
            Self::HwInitFailed => f.write_str("hwaccel initialisation failed"),
            Self::NoIntegratedDevice => {
                f.write_str("no integrated GPU found; discrete GPU left asleep")
            }
        }
    }
}

/// Resolve a device policy to the FFmpeg device string to open
/// (`None` = FFmpeg default) plus its typed description. Pure
/// apart from the sysfs scan under `PreferIntegrated`, which
/// opens no device node (see [`crate::device`]).
fn resolve_device(
    policy: &HwDevicePolicy,
    accel: HwAccel,
) -> Result<(Option<String>, HwDeviceInfo), HwFallback> {
    match policy {
        HwDevicePolicy::DefaultDevice => Ok((
            None,
            HwDeviceInfo {
                class: DeviceClass::Unknown,
                label: "default device".to_owned(),
            },
        )),
        HwDevicePolicy::Explicit(name) => Ok((
            Some(name.clone()),
            HwDeviceInfo {
                class: DeviceClass::Unknown,
                label: name.clone(),
            },
        )),
        HwDevicePolicy::PreferIntegrated => match accel {
            HwAccel::Vaapi => {
                let devices = scan_drm_devices();
                let chosen = select_integrated(&devices).ok_or(HwFallback::NoIntegratedDevice)?;
                Ok((
                    Some(chosen.render_node.display().to_string()),
                    HwDeviceInfo {
                        class: chosen.class(),
                        label: chosen.label(),
                    },
                ))
            }
            // FFmpeg resolves a Vulkan device string by
            // enumerating every physical device, loading every
            // ICD including a sleeping discrete GPU's. Refuse
            // typed; an explicit index from a presenter that
            // already enumerated is the supported route.
            HwAccel::Vulkan => Err(HwFallback::Unsupported(
                "Vulkan device selection enumerates all physical devices; \
                 pass HwDevicePolicy::Explicit(index) from presenter enumeration"
                    .to_owned(),
            )),
            other => Err(HwFallback::Unsupported(format!(
                "no integrated-device selection for {other:?}; \
                 use HwDevicePolicy::Explicit or DefaultDevice"
            ))),
        },
    }
}

/// Hardware-decode accounting for one decoder. Counters are exact,
/// not sampled: every delivered frame is counted as hw or software.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HwStats {
    /// Accel asked for, if any.
    pub accel: Option<HwAccel>,
    /// A hw session is installed and has not fallen back.
    pub active: bool,
    /// Fallback reason, once fallen back (at open or mid-stream).
    pub fallback: Option<HwFallback>,
    /// GPU surfaces downloaded and delivered.
    pub hw_frames: u64,
    /// Software frames delivered (all frames for a software decoder;
    /// fallback frames for a hw-preferring one).
    pub software_frames: u64,
    /// Surface downloads that failed typed.
    pub download_failures: u64,
    /// `get_format` invocations observed.
    pub get_format_calls: u64,
    /// Device the hw session opened (class + label), when one did.
    /// This is what the HUD names: `iGPU renderD128`, never a
    /// guess.
    pub device: Option<HwDeviceInfo>,
    /// CPU format surfaces download to (`nv12`/`p010le`), once a
    /// hw frame has been delivered.
    pub download_format: Option<&'static str>,
}

/// Decoder opening parameters.
#[derive(Debug, Clone)]
pub struct DecoderConfig {
    /// Codec to decode; must be H.264, HEVC, AV1, or VP9.
    pub codec: Codec,
    /// Codec configuration record from the container (avcC, hvcC, AV1
    /// config), if the stream carries one. `None` means packets must
    /// be self-contained (Annex B with in-band parameter sets, AV1
    /// OBUs, raw VP9).
    pub extradata: Option<Vec<u8>>,
    /// Hardware acceleration preference.
    pub hw: HwPreference,
    /// Which hardware device may be opened. Defaults to
    /// [`HwDevicePolicy::PreferIntegrated`]: an integrated-class
    /// GPU is selected explicitly and a discrete GPU is never
    /// opened (or woken) for decode.
    pub hw_device: HwDevicePolicy,
}

impl DecoderConfig {
    /// Software decoder for `codec`, no extradata.
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            extradata: None,
            hw: HwPreference::Software,
            hw_device: HwDevicePolicy::default(),
        }
    }
}

/// One compressed packet, borrowed. Timestamps are in the caller's
/// stream timebase ticks; they round-trip to [`DecodedFrame::pts_ticks`]
/// unchanged (presentation order).
#[derive(Debug, Clone, Copy)]
pub struct Packet<'a> {
    /// Compressed data for one access unit.
    pub data: &'a [u8],
    /// Presentation timestamp in stream ticks, if known.
    pub pts: Option<i64>,
    /// Decode timestamp in stream ticks, if known.
    pub dts: Option<i64>,
    /// Duration in stream ticks, if known.
    pub duration: Option<i64>,
    /// Whether this is a keyframe (sync sample).
    pub keyframe: bool,
}

impl<'a> Packet<'a> {
    /// Packet with no timestamps.
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pts: None,
            dts: None,
            duration: None,
            keyframe: false,
        }
    }
}

/// Outcome of [`Decoder::send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// Packet accepted (or draining started, for `None`).
    Accepted,
    /// Decoder is full: receive frames, then resend the same packet.
    NeedReceiveFirst,
}

/// Outcome of [`Decoder::receive`].
#[derive(Debug)]
pub enum ReceiveOutcome {
    /// A decoded frame, planes copied into owned telaneutra-video layout.
    Frame(Box<DecodedFrame>),
    /// No frame ready: send more packets.
    NeedMoreInput,
    /// Draining finished; every frame has been delivered. Flush or
    /// reopen before sending again.
    EndOfStream,
}

/// A decoded frame mapped to telaneutra-video types.
///
/// Planes are copied out of FFmpeg's frame into one owned allocation
/// described by [`FrameLayout`] (64-byte row alignment), so the frame
/// outlives the decoder call and can move to the presenter. Colour is
/// not read from `AVFrame` (those fields sit outside the stable
/// prefix); the caller knows the stream's CICP from the container and
/// attaches it when building a `FrameDescriptor`.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    /// Plane geometry and format (NV12, P010, or I420).
    pub layout: FrameLayout,
    /// Plane bytes, `layout.total_len()` long.
    pub data: Vec<u8>,
    /// Presentation timestamp in stream ticks, when known.
    pub pts_ticks: Option<i64>,
    /// Accel that decoded this frame on the GPU before the explicit
    /// NV12/P010 download, or `None` for a software-decoded frame.
    pub hw_accel: Option<HwAccel>,
}

impl DecodedFrame {
    /// Pixel format shortcut.
    pub fn format(&self) -> PixelFormat {
        self.layout.format()
    }

    /// Dimensions shortcut.
    pub fn dimensions(&self) -> Dimensions {
        self.layout.dimensions()
    }
}

/// An open decoder. Not `Sync`: FFmpeg contexts are single-threaded
/// from the caller's side (internal frame threading is FFmpeg's).
pub struct Decoder {
    loaded: Arc<Loaded>,
    ctx: *mut std::ffi::c_void,
    frame: *mut std::ffi::c_void,
    /// Download destination for GPU surfaces, allocated lazily.
    sw_frame: *mut std::ffi::c_void,
    codec: Codec,
    require_hw: bool,
    hw_session: Option<HwSession>,
    /// Download format that worked for this stream, preset on
    /// later transfers so each surface downloads exactly once
    /// (a native-format mismatch would otherwise pay a second
    /// full-surface transfer on every frame).
    download_preset: Option<&'static str>,
    stats: HwStats,
    /// PTS of packets sent but not yet presented, for validating the
    /// frame PTS read from the struct prefix. Bounded: entries older
    /// than the reorder window are dropped.
    pending_pts: BTreeSet<i64>,
    draining: bool,
}

// SAFETY: the context/frame pointers are owned exclusively by this
// Decoder and only touched through &mut methods; moving it to another
// thread moves that exclusive ownership with it.
unsafe impl Send for Decoder {}

impl Decoder {
    fn open(loaded: Arc<Loaded>, config: DecoderConfig) -> Result<Self, DecodeError> {
        let name =
            probe::decoder_name(config.codec).ok_or(DecodeError::UnsupportedCodec(config.codec))?;
        let decoder = loaded.find_decoder(name);
        if decoder.is_null() {
            return Err(DecodeError::DecoderNotFound {
                codec: config.codec,
                decoder_name: name,
            });
        }
        let mut stats = HwStats::default();
        let mut require_hw = false;
        let mut hw_session = None;
        let ctx = match config.hw {
            HwPreference::Software => None,
            HwPreference::Prefer(accel) | HwPreference::Require(accel) => {
                require_hw = matches!(config.hw, HwPreference::Require(_));
                stats.accel = Some(accel);
                match Self::open_hw(&loaded, decoder, &config, accel) {
                    Ok((ctx, session, device)) => {
                        stats.active = true;
                        stats.device = Some(device);
                        hw_session = Some(session);
                        Some(ctx)
                    }
                    Err(fallback) => {
                        if require_hw {
                            return Err(match fallback {
                                HwFallback::DeviceFailed { code, message } => {
                                    DecodeError::HwDeviceFailed {
                                        accel,
                                        code,
                                        message,
                                    }
                                }
                                HwFallback::OpenFailed { code, message } => {
                                    DecodeError::OpenFailed {
                                        codec: config.codec,
                                        code,
                                        message,
                                    }
                                }
                                other => DecodeError::HwDecodeUnsupported {
                                    accel,
                                    message: other.to_string(),
                                },
                            });
                        }
                        stats.fallback = Some(fallback);
                        None
                    }
                }
            }
        };
        let ctx = match ctx {
            Some(ctx) => ctx,
            None => loaded
                .open_context(decoder, config.extradata.as_deref())
                .map_err(|(code, message)| DecodeError::OpenFailed {
                    codec: config.codec,
                    code,
                    message,
                })?,
        };
        let frame = loaded.alloc_frame();
        if frame.is_null() {
            let ctx_addr = ctx;
            let mut ctx = ctx;
            loaded.free_context(&mut ctx);
            if let Some(session) = hw_session {
                loaded.close_hw_session(ctx_addr, session);
            }
            return Err(DecodeError::OpenFailed {
                codec: config.codec,
                code: 0,
                message: "av_frame_alloc returned null".into(),
            });
        }
        Ok(Self {
            loaded,
            ctx,
            frame,
            sw_frame: std::ptr::null_mut(),
            codec: config.codec,
            require_hw,
            hw_session,
            download_preset: None,
            stats,
            pending_pts: BTreeSet::new(),
            draining: false,
        })
    }

    /// Attempt the hw open; failure is a [`HwFallback`] reason, which
    /// `Prefer` records and `Require` maps to a typed error.
    fn open_hw(
        loaded: &Loaded,
        decoder: *const std::ffi::c_void,
        config: &DecoderConfig,
        accel: HwAccel,
    ) -> Result<(*mut std::ffi::c_void, HwSession, HwDeviceInfo), HwFallback> {
        let surface = loaded
            .report
            .decoder(config.codec)
            .and_then(|info| {
                info.hw_configs
                    .iter()
                    .find(|c| c.accel == accel && c.supports_device_ctx())
            })
            .map(|c| c.surface_format.clone())
            .ok_or(HwFallback::NotDeclared)?;
        // Device policy resolves before any device is created:
        // under PreferIntegrated only the selected integrated
        // render node is ever opened.
        let (device_name, device_info) = resolve_device(&config.hw_device, accel)?;
        let (ctx, session) = loaded
            .open_context_hw(
                decoder,
                config.extradata.as_deref(),
                accel,
                &surface,
                device_name.as_deref(),
            )
            .map_err(|e| match e {
                HwOpenError::Unsupported(detail) => HwFallback::Unsupported(detail),
                HwOpenError::Device { code, message } => HwFallback::DeviceFailed { code, message },
                HwOpenError::Open { code, message } => HwFallback::OpenFailed { code, message },
            })?;
        Ok((ctx, session, device_info))
    }

    /// Codec this decoder decodes.
    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// The hwaccel that was preferred but fell back to software, if
    /// any (at open or mid-stream). `None` means software was asked
    /// for outright, or hw decode is active.
    pub fn hw_fallback(&self) -> Option<HwAccel> {
        if self.stats.fallback.is_some() {
            self.stats.accel
        } else {
            None
        }
    }

    /// The accel actively decoding on the GPU, if any. `Some` only
    /// while a hw session is installed and has not fallen back;
    /// frames still prove it individually via
    /// [`DecodedFrame::hw_accel`].
    pub fn hw_active(&self) -> Option<HwAccel> {
        if self.hw_session.is_some() && self.stats.fallback.is_none() {
            self.stats.accel
        } else {
            None
        }
    }

    /// Exact hw accounting: fallback reason and per-frame counters.
    pub fn hw_stats(&self) -> HwStats {
        let mut stats = self.stats.clone();
        if let Some(session) = &self.hw_session {
            let choice = session
                .choice
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            stats.get_format_calls = choice.calls;
        }
        stats.active = self.hw_active().is_some();
        stats
    }

    /// Send one packet, or `None` to start draining at end of stream.
    ///
    /// On [`SendOutcome::NeedReceiveFirst`] the packet was not
    /// consumed: receive until [`ReceiveOutcome::NeedMoreInput`], then
    /// resend it.
    pub fn send(&mut self, packet: Option<Packet<'_>>) -> Result<SendOutcome, DecodeError> {
        let data = match packet {
            Some(p) => {
                if p.data.is_empty() || p.data.len() > i32::MAX as usize {
                    return Err(DecodeError::InvalidPacket { size: p.data.len() });
                }
                Some(PacketData {
                    data: p.data,
                    pts: p.pts,
                    dts: p.dts,
                    duration: p.duration,
                    keyframe: p.keyframe,
                })
            }
            None => None,
        };
        match self.loaded.send_packet(self.ctx, data) {
            Ok(()) => {
                match packet {
                    Some(p) => {
                        if let Some(pts) = p.pts {
                            self.pending_pts.insert(pts);
                            // Reorder windows are small; a stream that
                            // never yields frames must not grow this.
                            while self.pending_pts.len() > 64 {
                                self.pending_pts.pop_first();
                            }
                        }
                    }
                    None => self.draining = true,
                }
                Ok(SendOutcome::Accepted)
            }
            Err(code) if code == sys::AVERROR_EAGAIN => Ok(SendOutcome::NeedReceiveFirst),
            Err(code) => Err(DecodeError::SendFailed {
                code,
                message: self.loaded.error_message(code),
            }),
        }
    }

    /// Receive the next frame in presentation order.
    ///
    /// GPU surfaces are downloaded to NV12/P010 before delivery
    /// ([`DecodedFrame::hw_accel`] says so). A software frame from a
    /// `Require` decoder is a typed [`DecodeError::HwDecodeFailed`],
    /// never a silent delivery; from a `Prefer` decoder it is
    /// delivered and counted as a fallback frame.
    pub fn receive(&mut self) -> Result<ReceiveOutcome, DecodeError> {
        self.receive_into(&mut Vec::new())
    }

    /// Receive, copying planes into a caller-recycled buffer
    /// instead of allocating one per frame. On a frame, `spare` is
    /// emptied into it; otherwise `spare` keeps its capacity (its
    /// contents may be partially overwritten on error).
    pub fn receive_into(&mut self, spare: &mut Vec<u8>) -> Result<ReceiveOutcome, DecodeError> {
        match self.loaded.receive_frame(self.ctx, self.frame) {
            Ok(()) => {
                // SAFETY: frame holds a decoded picture until unref.
                let raw = unsafe { sys::read_frame(self.frame) };
                let result = self.map_received(&raw, spare);
                self.loaded.unref_frame(self.frame);
                result.map(|f| ReceiveOutcome::Frame(Box::new(f)))
            }
            Err(code) if code == sys::AVERROR_EAGAIN => Ok(ReceiveOutcome::NeedMoreInput),
            Err(code) if code == sys::AVERROR_EOF => Ok(ReceiveOutcome::EndOfStream),
            Err(code) => Err(DecodeError::ReceiveFailed {
                code,
                message: self.loaded.error_message(code),
            }),
        }
    }

    fn map_received(
        &mut self,
        raw: &RawFrame,
        spare: &mut Vec<u8>,
    ) -> Result<DecodedFrame, DecodeError> {
        let name = self.loaded.pix_fmt_name(raw.format);
        let is_surface = self
            .hw_session
            .as_ref()
            .is_some_and(|session| session.surface_format == name);
        if is_surface {
            let accel = self.stats.accel.expect("hw session implies accel");
            let frame = self.download(raw, accel, spare)?;
            self.stats.hw_frames += 1;
            return Ok(frame);
        }
        if self.hw_session.is_some() {
            // Software frame from a hw session: FFmpeg fell back.
            // Record why from the callback state, then enforce the
            // preference.
            if self.stats.fallback.is_none() {
                let offered = self
                    .hw_session
                    .as_ref()
                    .map(|session| {
                        session
                            .choice
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .offered_hw
                    })
                    .unwrap_or(false);
                self.stats.fallback = Some(if offered {
                    HwFallback::HwInitFailed
                } else {
                    HwFallback::FormatNotOffered
                });
                self.stats.active = false;
            }
            if self.require_hw {
                let accel = self.stats.accel.expect("hw session implies accel");
                return Err(DecodeError::HwDecodeFailed {
                    accel,
                    message: format!(
                        "decoder produced a software frame ({name});                          fallback: {:?}",
                        self.stats.fallback
                    ),
                });
            }
        }
        let frame = self.map_frame(raw, None, spare)?;
        self.stats.software_frames += 1;
        Ok(frame)
    }

    /// Download one GPU surface to a CPU NV12/P010 frame.
    fn download(
        &mut self,
        raw: &RawFrame,
        accel: HwAccel,
        spare: &mut Vec<u8>,
    ) -> Result<DecodedFrame, DecodeError> {
        if self.sw_frame.is_null() {
            self.sw_frame = self.loaded.alloc_frame();
            if self.sw_frame.is_null() {
                self.stats.download_failures += 1;
                return Err(DecodeError::HwDownloadFailed {
                    accel,
                    code: 0,
                    message: "av_frame_alloc for download returned null".into(),
                });
            }
        }
        let ten_bit = self
            .hw_session
            .as_ref()
            .map(|session| {
                session
                    .choice
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .ten_bit
            })
            .unwrap_or(false);

        // Learned format: preset it so this surface downloads
        // exactly once, in the format already proven for the
        // stream. First frame (or a format change) takes the
        // native path and learns.
        let result = if let Some(preset) = self.download_preset {
            self.download_preset(raw, accel, preset, spare)
        } else {
            // Native download first (NV12/P010 as the surface
            // dictates).
            match self.loaded.transfer_to_software(self.sw_frame, self.frame) {
                Ok(()) => {
                    // SAFETY: sw_frame holds the downloaded picture.
                    let sw = unsafe { sys::read_frame(self.sw_frame) };
                    let name = self.loaded.pix_fmt_name(sw.format);
                    match sys::download_action(&name, ten_bit) {
                        DownloadAction::Accept => {
                            // Learn only the direct formats; a
                            // planar native download stays native
                            // (it already costs one transfer).
                            self.download_preset = match name.as_str() {
                                "nv12" => Some("nv12"),
                                "p010le" => Some("p010le"),
                                _ => None,
                            };
                            self.map_frame(&sw, Some(accel), spare)
                        }
                        DownloadAction::RetryPreset(preset) => {
                            let frame = self.download_preset(raw, accel, preset, spare);
                            if frame.is_ok() {
                                self.download_preset = Some(preset);
                            }
                            frame
                        }
                    }
                }
                Err(_) => {
                    let preset = if ten_bit { "p010le" } else { "nv12" };
                    let frame = self.download_preset(raw, accel, preset, spare);
                    if frame.is_ok() {
                        self.download_preset = Some(preset);
                    }
                    frame
                }
            }
        };
        self.loaded.unref_frame(self.sw_frame);
        match &result {
            Ok(frame) => {
                self.stats.download_format = Some(match frame.format() {
                    PixelFormat::Nv12 => "nv12",
                    PixelFormat::P010 => "p010le",
                    PixelFormat::I420 => "yuv420p",
                });
            }
            Err(_) => self.stats.download_failures += 1,
        }
        result
    }

    /// Retry the download with a forced destination format. The
    /// result must still map at full depth; anything else is a typed
    /// download failure, not a truncated frame.
    fn download_preset(
        &mut self,
        raw: &RawFrame,
        accel: HwAccel,
        preset: &'static str,
        spare: &mut Vec<u8>,
    ) -> Result<DecodedFrame, DecodeError> {
        self.loaded.unref_frame(self.sw_frame);
        let Some(format) = self.loaded.pix_fmt_from_name(preset) else {
            return Err(DecodeError::HwDownloadFailed {
                accel,
                code: 0,
                message: format!("preset format {preset} unknown to this build"),
            });
        };
        self.loaded
            .preset_frame(self.sw_frame, format, raw.width, raw.height);
        self.loaded
            .transfer_to_software(self.sw_frame, self.frame)
            .map_err(|code| DecodeError::HwDownloadFailed {
                accel,
                code,
                message: self.loaded.error_message(code),
            })?;
        // SAFETY: sw_frame holds the downloaded picture.
        let sw = unsafe { sys::read_frame(self.sw_frame) };
        let name = self.loaded.pix_fmt_name(sw.format);
        if name != preset {
            return Err(DecodeError::HwDownloadFailed {
                accel,
                code: 0,
                message: format!("download produced {name}, expected {preset}"),
            });
        }
        self.map_frame(&sw, Some(accel), spare)
    }

    /// Discard buffered state (seek). Also clears draining mode.
    pub fn flush(&mut self) {
        self.loaded.flush(self.ctx);
        self.pending_pts.clear();
        self.draining = false;
    }

    /// Whether draining (`send(None)`) has started.
    pub fn is_draining(&self) -> bool {
        self.draining
    }

    fn map_frame(
        &mut self,
        raw: &RawFrame,
        hw_accel: Option<HwAccel>,
        spare: &mut Vec<u8>,
    ) -> Result<DecodedFrame, DecodeError> {
        let dims = Dimensions::new(
            u32::try_from(raw.width).unwrap_or(0),
            u32::try_from(raw.height).unwrap_or(0),
        )
        .map_err(|_| DecodeError::ReceiveFailed {
            code: 0,
            message: format!("impossible frame geometry {}x{}", raw.width, raw.height),
        })?;
        let name = self.loaded.pix_fmt_name(raw.format);
        let format = copy_planes(&name, dims, raw, spare).ok_or_else(|| {
            DecodeError::UnsupportedPixelFormat {
                name: name.clone(),
                raw: raw.format,
            }
        })?;
        let data = std::mem::take(spare);
        let layout =
            FrameLayout::compute(format, dims, 64).map_err(|e| DecodeError::ReceiveFailed {
                code: 0,
                message: e.to_string(),
            })?;
        debug_assert_eq!(data.len(), layout.total_len());

        // Trust the frame PTS only when it matches a packet we sent;
        // otherwise fall back to the oldest unpresented PTS (frames
        // arrive in presentation order). Guards against a future ABI
        // moving the pts field inside the prefix.
        let pts_ticks = if raw.pts != sys::NOPTS && self.pending_pts.remove(&raw.pts) {
            Some(raw.pts)
        } else if let Some(oldest) = self.pending_pts.pop_first() {
            Some(oldest)
        } else if raw.pts != sys::NOPTS {
            Some(raw.pts)
        } else {
            None
        };

        Ok(DecodedFrame {
            layout,
            data,
            pts_ticks,
            hw_accel,
        })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.loaded.free_frame(&mut self.frame);
        self.loaded.free_frame(&mut self.sw_frame);
        let ctx_addr = self.ctx;
        self.loaded.free_context(&mut self.ctx);
        if let Some(session) = self.hw_session.take() {
            self.loaded.close_hw_session(ctx_addr, session);
        }
    }
}

/// Copy (or convert) FFmpeg planes into an owned telaneutra-video layout.
///
/// Formats are matched by `av_get_pix_fmt_name`, not numeric value:
/// `nv12` and `p010le` copy directly, `yuv420p` maps to I420, and
/// planar 10-bit `yuv420p10le` (what software HEVC/AV1 decode
/// produces) converts to P010: samples shift from LSB-aligned to
/// MSB-aligned and chroma interleaves. Anything else is `None`, which
/// the caller turns into a typed error naming the format.
fn copy_planes(
    format_name: &str,
    dims: Dimensions,
    raw: &RawFrame,
    out: &mut Vec<u8>,
) -> Option<PixelFormat> {
    match format_name {
        "nv12" => copy_semiplanar(dims, raw, 1, out).map(|()| PixelFormat::Nv12),
        "p010le" => copy_semiplanar(dims, raw, 2, out).map(|()| PixelFormat::P010),
        "yuv420p" => copy_i420(dims, raw, out).map(|()| PixelFormat::I420),
        "yuv420p10le" => convert_yuv420p10le_to_p010(dims, raw, out).map(|()| PixelFormat::P010),
        _ => None,
    }
}

/// Size `out` for `layout`, reusing capacity. Same-length buffers
/// are not zeroed: every plane row is overwritten by the copy and
/// stride padding is never read downstream.
fn prepare(out: &mut Vec<u8>, layout: FrameLayout) {
    if out.len() != layout.total_len() {
        out.resize(layout.total_len(), 0);
    }
}

/// Borrow one source plane as rows. `None` when the pointer/stride
/// cannot hold the plane (hostile or misread frame).
fn plane_rows<'a>(
    raw: &'a RawFrame,
    plane: usize,
    row_bytes: usize,
    rows: u32,
) -> Option<impl Iterator<Item = &'a [u8]> + 'a> {
    let ptr = raw.data[plane];
    let stride = usize::try_from(raw.linesize[plane]).ok()?;
    if ptr.is_null() || stride < row_bytes {
        return None;
    }
    let total = stride.checked_mul(rows as usize)?;
    // SAFETY: the decoder owns this plane until av_frame_unref, which
    // the caller does only after mapping; stride/rows were validated
    // against the frame geometry above. Negative strides (flipped
    // frames) are rejected by the linesize conversion.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, total) };
    Some((0..rows as usize).map(move |y| &bytes[y * stride..y * stride + row_bytes]))
}

fn layout_or_none(format: PixelFormat, dims: Dimensions) -> Option<FrameLayout> {
    FrameLayout::compute(format, dims, 64).ok()
}

/// Copy one plane into its layout slot. When the source stride
/// equals the layout stride (the common VAAPI download at
/// 64-aligned widths) the whole plane is one memcpy; otherwise
/// rows copy individually, stripping source padding.
fn copy_plane(
    raw: &RawFrame,
    plane: usize,
    pl: telaneutra_video::format::PlaneLayout,
    row_bytes: usize,
    out: &mut [u8],
) -> Option<()> {
    let src_stride = usize::try_from(raw.linesize[plane]).ok()?;
    if src_stride == pl.stride && !raw.data[plane].is_null() && src_stride >= row_bytes {
        // SAFETY: same contract as plane_rows: decoder-owned
        // plane, stride/rows validated against frame geometry.
        let bytes = unsafe { std::slice::from_raw_parts(raw.data[plane], pl.len) };
        out[pl.offset..pl.offset + pl.len].copy_from_slice(bytes);
        return Some(());
    }
    for (y, row) in plane_rows(raw, plane, row_bytes, pl.height)?.enumerate() {
        let start = pl.offset + y * pl.stride;
        out[start..start + row_bytes].copy_from_slice(row);
    }
    Some(())
}

fn copy_semiplanar(
    dims: Dimensions,
    raw: &RawFrame,
    bytes_per_sample: usize,
    out: &mut Vec<u8>,
) -> Option<()> {
    let format = if bytes_per_sample == 1 {
        PixelFormat::Nv12
    } else {
        PixelFormat::P010
    };
    let layout = layout_or_none(format, dims)?;
    prepare(out, layout);
    for plane in 0..2 {
        let pl = layout.plane(plane)?;
        copy_plane(raw, plane, pl, pl.width as usize * bytes_per_sample, out)?;
    }
    Some(())
}

fn copy_i420(dims: Dimensions, raw: &RawFrame, out: &mut Vec<u8>) -> Option<()> {
    let layout = layout_or_none(PixelFormat::I420, dims)?;
    prepare(out, layout);
    for plane in 0..3 {
        let pl = layout.plane(plane)?;
        copy_plane(raw, plane, pl, pl.width as usize, out)?;
    }
    Some(())
}

fn convert_yuv420p10le_to_p010(dims: Dimensions, raw: &RawFrame, out: &mut Vec<u8>) -> Option<()> {
    let layout = layout_or_none(PixelFormat::P010, dims)?;
    prepare(out, layout);

    // Luma: u16 LSB-aligned -> u16 MSB-aligned (<< 6).
    let luma = layout.plane(0)?;
    for (y, row) in plane_rows(raw, 0, dims.width() as usize * 2, dims.height())?.enumerate() {
        let start = luma.offset + y * luma.stride;
        for (x, sample) in row.as_chunks::<2>().0.iter().enumerate() {
            let v = u16::from_le_bytes([sample[0], sample[1]]) << 6;
            out[start + x * 2..start + x * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
    }

    // Chroma: separate U/V planes -> interleaved UV pairs.
    let chroma = layout.plane(1)?;
    let (cw, ch) = (dims.chroma_width(), dims.chroma_height());
    let u_rows = plane_rows(raw, 1, cw as usize * 2, ch)?;
    let v_rows = plane_rows(raw, 2, cw as usize * 2, ch)?;
    for (y, (u_row, v_row)) in u_rows.zip(v_rows).enumerate() {
        let start = chroma.offset + y * chroma.stride;
        for x in 0..cw as usize {
            for (i, src) in [u_row, v_row].into_iter().enumerate() {
                let sample = &src[x * 2..x * 2 + 2];
                let v = u16::from_le_bytes([sample[0], sample[1]]) << 6;
                let at = start + (x * 2 + i) * 2;
                out[at..at + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_frame(width: i32, height: i32, planes: &[(&[u8], i32)]) -> (RawFrame, Vec<Vec<u8>>) {
        // Keep the backing buffers alive alongside the RawFrame.
        let backing: Vec<Vec<u8>> = planes.iter().map(|(b, _)| b.to_vec()).collect();
        let mut data = [std::ptr::null(); 8];
        let mut linesize = [0i32; 8];
        for (i, (_, stride)) in planes.iter().enumerate() {
            data[i] = backing[i].as_ptr();
            linesize[i] = *stride;
        }
        (
            RawFrame {
                width,
                height,
                format: -1,
                pts: sys::NOPTS,
                data,
                linesize,
            },
            backing,
        )
    }

    #[test]
    fn nv12_copy_strips_stride_padding() {
        // 4x2 NV12, source stride 6 with junk padding.
        let y = [1, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99];
        let uv = [10, 11, 12, 13, 99, 99];
        let (raw, _keep) = raw_frame(4, 2, &[(&y, 6), (&uv, 6)]);
        let dims = Dimensions::new(4, 2).unwrap();
        let mut out = Vec::with_capacity(4096);
        let capacity = out.capacity();
        let format = copy_planes("nv12", dims, &raw, &mut out).unwrap();
        assert_eq!(out.capacity(), capacity, "spare buffer reused");
        assert_eq!(format, PixelFormat::Nv12);
        let layout = FrameLayout::compute(format, dims, 64).unwrap();
        assert_eq!(out.len(), layout.total_len());
        let luma = layout.plane(0).unwrap();
        assert_eq!(&out[luma.offset..luma.offset + 4], &[1, 2, 3, 4]);
        assert_eq!(
            &out[luma.offset + luma.stride..luma.offset + luma.stride + 4],
            &[5, 6, 7, 8]
        );
        let chroma = layout.plane(1).unwrap();
        assert_eq!(&out[chroma.offset..chroma.offset + 4], &[10, 11, 12, 13]);
    }

    #[test]
    fn yuv420p10le_converts_to_p010() {
        // 2x2, one chroma sample. Luma values 0, 512, 1023, 256.
        let mut y = Vec::new();
        for v in [0u16, 512, 1023, 256] {
            y.extend_from_slice(&v.to_le_bytes());
        }
        let u = 100u16.to_le_bytes();
        let v = 900u16.to_le_bytes();
        let (raw, _keep) = raw_frame(2, 2, &[(&y, 4), (&u, 2), (&v, 2)]);
        let dims = Dimensions::new(2, 2).unwrap();
        let mut out = Vec::new();
        let format = copy_planes("yuv420p10le", dims, &raw, &mut out).unwrap();
        assert_eq!(format, PixelFormat::P010);
        let layout = FrameLayout::compute(format, dims, 64).unwrap();
        let luma = layout.plane(0).unwrap();
        let sample = |plane_offset: usize, stride: usize, x: usize, row: usize| {
            let at = plane_offset + row * stride + x * 2;
            u16::from_le_bytes([out[at], out[at + 1]])
        };
        assert_eq!(sample(luma.offset, luma.stride, 1, 0), 512 << 6);
        assert_eq!(sample(luma.offset, luma.stride, 0, 1), 1023 << 6);
        let chroma = layout.plane(1).unwrap();
        assert_eq!(sample(chroma.offset, chroma.stride, 0, 0), 100 << 6);
        assert_eq!(sample(chroma.offset, chroma.stride, 1, 0), 900 << 6);
    }

    #[test]
    fn unknown_format_and_bad_stride_are_none() {
        let y = [0u8; 16];
        let (raw, _keep) = raw_frame(4, 4, &[(&y, 4)]);
        let dims = Dimensions::new(4, 4).unwrap();
        assert!(copy_planes("yuv422p", dims, &raw, &mut Vec::new()).is_none());
        // NV12 needs a chroma plane; missing pointer -> None, no panic.
        assert!(copy_planes("nv12", dims, &raw, &mut Vec::new()).is_none());
    }
}
