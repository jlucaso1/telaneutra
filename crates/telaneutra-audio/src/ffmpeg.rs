//! Decode-only FFmpeg binding for audio, loaded dynamically.
//!
//! Same rules as telaneutra-decode, applied to the torrent audio set
//! (AAC/AC-3/E-AC-3/DTS/Opus/FLAC/MP3):
//!
//! * **No link-time FFmpeg.** `libavcodec`/`libavutil` are dlopen'ed
//!   at runtime; the crate builds and tests with no FFmpeg present,
//!   and a missing library is a typed [`AudioError::LibraryNotFound`].
//! * **LGPL only, enforced.** `avcodec_configuration()` /
//!   `avcodec_license()` are checked and `--enable-gpl` /
//!   `--enable-nonfree` builds are refused before any decoder opens.
//!   The classification rule is identical to telaneutra-decode's; it is
//!   duplicated (30 lines, unit-tested) rather than making audio
//!   depend on the video decoder crate.
//! * **Decoders by name** (`aac`/`ac3`/`eac3`/`dca`/`opus`/`flac`/`mp3`), never by
//!   numeric codec id. All are LGPL native decoders, so a
//!   selective LGPL build can carry exactly this set.
//! * **Frames land as interleaved `f32`.** Sample format is read by
//!   name (`av_get_sample_fmt_name`); `u8`/`s16`/`s32`/`flt`/`dbl`,
//!   packed or planar, convert; anything else (e.g. `s64p`) is
//!   [`AudioError::UnsupportedSampleFormat`] naming the format.
//! * **Rate is container-declared, channels are decoder-truth.**
//!   Only the stable `AVFrame` prefix (data, linesize, `nb_samples`,
//!   format, pts — the same prefix telaneutra-decode relies on,
//!   ABI-gated to FFmpeg 4.4–9.x) is read directly; sample rate sits
//!   outside it, so the caller declares it from the container
//!   (Matroska track header). For planar frames the plane count
//!   *is* in the prefix and wins over the declared channel count:
//!   containers routinely declare the wrong count (DTS-HD MA
//!   signalled 8, core decoded 6; HE-AAC PS), and refusing the
//!   frame would silence a playable track. Packed frames carry no
//!   plane count, so they use the declaration.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use libloading::Library;
use telaneutra_video::time::{TimeDelta, Timestamp};

use crate::error::{AudioError, LicenseRejection};
use crate::format::{AudioCodec, PcmBuffer, StreamFormat};

/// Licensing verdict for a probed FFmpeg build.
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

/// Classify a build from its configuration and license strings.
/// Identical rule to telaneutra-decode: nonfree first, then `--enable-gpl`
/// token, then a license string claiming GPL without LGPL.
pub fn classify_license(configuration: &str, license: &str) -> LicenseVerdict {
    let mut gpl = false;
    for token in configuration.split_whitespace() {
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
/// range (FFmpeg 4.4 through 9.x; same pairs as telaneutra-decode).
pub const fn abi_supported(avcodec_major: u32, avutil_major: u32) -> bool {
    matches!(
        (avcodec_major, avutil_major),
        (58, 56) | (59, 57) | (60, 58) | (61, 59) | (62, 60) | (63, 61)
    )
}

/// What the probe found for one codec in the decode set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderInfo {
    /// Codec asked about.
    pub codec: AudioCodec,
    /// Decoder name looked up.
    pub decoder_name: &'static str,
    /// Whether this build contains that decoder.
    pub present: bool,
}

/// Everything learned about an FFmpeg build without opening a
/// decoder. Returned even for a rejected build, so callers can show
/// why.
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
    /// Per-codec decoder presence for the whole decode set.
    pub decoders: Vec<DecoderInfo>,
}

impl ProbeReport {
    /// Probe entry for one codec.
    pub fn decoder(&self, codec: AudioCodec) -> Option<&DecoderInfo> {
        self.decoders.iter().find(|d| d.codec == codec)
    }
}

/// Probe the system FFmpeg without refusing anything: the report
/// says what was found, including a GPL/nonfree verdict.
/// `TELANEUTRA_AVCODEC_PATH`/`TELANEUTRA_AVUTIL_PATH` pin exact files when set
/// (same variables as telaneutra-decode, so one bundled build serves both).
pub fn probe_system() -> Result<ProbeReport, AudioError> {
    Ok(sys::load_system()?.report.clone())
}

/// Probe specific library files; see [`probe_system`].
pub fn probe_from(avcodec: &Path, avutil: &Path) -> Result<ProbeReport, AudioError> {
    Ok(sys::load_from(avcodec, avutil)?.report.clone())
}

/// A loaded, accepted FFmpeg: LGPL verdict and supported ABI,
/// checked once at load.
#[derive(Clone)]
pub struct Ffmpeg {
    loaded: Arc<sys::Loaded>,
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
    /// Load the system FFmpeg, refusing GPL/nonfree builds and
    /// unsupported ABI pairs with typed errors.
    pub fn load() -> Result<Self, AudioError> {
        Self::accept(sys::load_system()?)
    }

    /// Load specific library files (a bundled selective LGPL build),
    /// with the same refusals as [`Ffmpeg::load`].
    pub fn load_from(avcodec: &Path, avutil: &Path) -> Result<Self, AudioError> {
        Self::accept(sys::load_from(avcodec, avutil)?)
    }

    fn accept(loaded: Arc<sys::Loaded>) -> Result<Self, AudioError> {
        let report = &loaded.report;
        if let LicenseVerdict::Rejected(reason) = &report.verdict {
            return Err(AudioError::LicenseRejected {
                reason: *reason,
                configuration: report.configuration.clone(),
                license: report.license.clone(),
            });
        }
        if !report.abi_supported {
            return Err(AudioError::UnsupportedVersion {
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

    /// Open an audio decoder. See [`AudioDecoderConfig`].
    pub fn open(&self, config: AudioDecoderConfig) -> Result<AudioDecoder, AudioError> {
        AudioDecoder::open(self.loaded.clone(), config)
    }
}

/// Decoder opening parameters.
#[derive(Debug, Clone)]
pub struct AudioDecoderConfig {
    /// Codec to decode.
    pub codec: AudioCodec,
    /// Codec configuration record from the container (AAC
    /// AudioSpecificConfig, OpusHead, FLAC STREAMINFO), if the
    /// stream carries one.
    pub extradata: Option<Vec<u8>>,
    /// Container-declared stream format. Decoded frames are
    /// labelled with this rate; planar frames report their actual
    /// plane count as channels when it differs (see module docs).
    pub format: StreamFormat,
    /// Stream timebase as `(numerator, denominator)` seconds per
    /// tick, when the caller wants packet pts converted to
    /// [`Timestamp`] on decoded frames. `None` leaves `pcm.pts`
    /// unset and only `pts_ticks` is reported.
    pub timebase: Option<(i32, i32)>,
}

impl AudioDecoderConfig {
    /// Decoder for `codec` producing `format`, no extradata, no
    /// timebase conversion.
    pub fn new(codec: AudioCodec, format: StreamFormat) -> Self {
        Self {
            codec,
            extradata: None,
            format,
            timebase: None,
        }
    }
}

/// One compressed packet, borrowed. Timestamps are in the caller's
/// stream timebase ticks and round-trip to
/// [`DecodedAudio::pts_ticks`].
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
}

impl<'a> Packet<'a> {
    /// Packet with no timestamps.
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pts: None,
            dts: None,
            duration: None,
        }
    }
}

/// Outcome of [`AudioDecoder::send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// Packet accepted (or draining started, for `None`).
    Accepted,
    /// Decoder is full: receive frames, then resend the same packet.
    NeedReceiveFirst,
}

/// Outcome of [`AudioDecoder::receive`].
#[derive(Debug)]
pub enum ReceiveOutcome {
    /// A decoded PCM buffer.
    Frame(Box<DecodedAudio>),
    /// No frame ready: send more packets.
    NeedMoreInput,
    /// Draining finished; every frame has been delivered.
    EndOfStream,
}

/// Decoded audio: interleaved `f32` PCM plus timing.
#[derive(Debug, Clone)]
pub struct DecodedAudio {
    /// PCM samples; `pcm.pts` is set when the config carried a
    /// timebase and the frame had a pts.
    pub pcm: PcmBuffer,
    /// Presentation timestamp in stream ticks, when known.
    pub pts_ticks: Option<i64>,
}

/// An open audio decoder. Not `Sync`: FFmpeg contexts are
/// single-threaded from the caller's side.
pub struct AudioDecoder {
    loaded: Arc<sys::Loaded>,
    ctx: *mut c_void,
    frame: *mut c_void,
    config: AudioDecoderConfig,
    draining: bool,
}

// SAFETY: the context/frame pointers are owned exclusively by this
// decoder and only touched through &mut methods; moving it to
// another thread moves that exclusive ownership with it.
unsafe impl Send for AudioDecoder {}

impl AudioDecoder {
    fn open(loaded: Arc<sys::Loaded>, config: AudioDecoderConfig) -> Result<Self, AudioError> {
        let name = config.codec.decoder_name();
        let decoder = loaded.find_decoder(name);
        if decoder.is_null() {
            return Err(AudioError::DecoderNotFound {
                codec: config.codec,
                decoder_name: name,
            });
        }
        let ctx = loaded
            .open_context(decoder, config.extradata.as_deref())
            .map_err(|(code, message)| AudioError::OpenFailed {
                codec: config.codec,
                code,
                message,
            })?;
        let frame = loaded.alloc_frame();
        if frame.is_null() {
            let mut ctx = ctx;
            loaded.free_context(&mut ctx);
            return Err(AudioError::OpenFailed {
                codec: config.codec,
                code: 0,
                message: "av_frame_alloc returned null".to_string(),
            });
        }
        Ok(Self {
            loaded,
            ctx,
            frame,
            config,
            draining: false,
        })
    }

    /// Codec this decoder was opened for.
    pub const fn codec(&self) -> AudioCodec {
        self.config.codec
    }

    /// Declared stream format.
    pub const fn format(&self) -> StreamFormat {
        self.config.format
    }

    /// Send one packet, or `None` to enter draining mode.
    pub fn send(&mut self, packet: Option<Packet<'_>>) -> Result<SendOutcome, AudioError> {
        if let Some(packet) = packet {
            if packet.data.is_empty() || packet.data.len() > i32::MAX as usize {
                return Err(AudioError::InvalidPacket {
                    size: packet.data.len(),
                });
            }
        } else {
            self.draining = true;
        }
        match self.loaded.send_packet(
            self.ctx,
            packet.map(|p| sys::PacketData {
                data: p.data,
                pts: p.pts,
                dts: p.dts,
                duration: p.duration,
            }),
        ) {
            Ok(()) => Ok(SendOutcome::Accepted),
            Err(sys::AVERROR_EAGAIN) => Ok(SendOutcome::NeedReceiveFirst),
            Err(code) => Err(AudioError::SendFailed {
                code,
                message: self.loaded.error_message(code),
            }),
        }
    }

    /// Receive the next decoded frame, if one is ready.
    pub fn receive(&mut self) -> Result<ReceiveOutcome, AudioError> {
        match self.loaded.receive_frame(self.ctx, self.frame) {
            Ok(()) => {}
            Err(sys::AVERROR_EAGAIN) => return Ok(ReceiveOutcome::NeedMoreInput),
            Err(sys::AVERROR_EOF) => return Ok(ReceiveOutcome::EndOfStream),
            Err(code) => {
                return Err(AudioError::ReceiveFailed {
                    code,
                    message: self.loaded.error_message(code),
                });
            }
        }
        // SAFETY: receive_frame succeeded, so frame holds a decoded
        // audio frame; unref'ed on every path below.
        let raw = unsafe { sys::read_frame(self.frame) };
        let result = self.convert(&raw);
        self.loaded.unref_frame(self.frame);
        result.map(|decoded| ReceiveOutcome::Frame(Box::new(decoded)))
    }

    fn convert(&self, raw: &sys::RawFrame) -> Result<DecodedAudio, AudioError> {
        let format = self.config.format;
        let channels = format.channels() as usize;
        if raw.nb_samples < 0 {
            return Err(AudioError::ReceiveFailed {
                code: 0,
                message: format!("negative nb_samples {}", raw.nb_samples),
            });
        }
        let frames = raw.nb_samples as usize;
        let name = self.loaded.sample_fmt_name(raw.format);
        let (kind, planar) =
            SampleKind::from_name(&name).ok_or_else(|| AudioError::UnsupportedSampleFormat {
                name: name.clone(),
                raw: raw.format,
            })?;
        let mut format = format;
        let samples = if planar {
            // Plane count is decoder truth and wins over the
            // container declaration (see module docs); the pipeline
            // remixes whatever arrives. Only an absurd count is
            // refused, via the same format validation as any stream.
            let planes = raw.plane_count();
            format = StreamFormat::new(
                format.sample_rate(),
                u16::try_from(planes).unwrap_or(u16::MAX),
            )
            .map_err(|_| AudioError::ReceiveFailed {
                code: 0,
                message: format!("planar frame has {planes} planes"),
            })?;
            let channels = planes;
            let mut planes_bytes = Vec::with_capacity(channels);
            for channel in 0..channels {
                let ptr = raw.plane_ptr(channel);
                if ptr.is_null() && frames > 0 {
                    return Err(AudioError::ReceiveFailed {
                        code: 0,
                        message: format!("null data plane for channel {channel}"),
                    });
                }
                // SAFETY: plane pointer from a decoded frame with
                // nb_samples samples of this format; the slice is
                // only read during conversion, before unref.
                planes_bytes
                    .push(unsafe { std::slice::from_raw_parts(ptr, frames * kind.bytes()) });
            }
            convert_planar(kind, &planes_bytes, frames)
        } else {
            let needed = frames * channels * kind.bytes();
            if raw.data[0].is_null() && frames > 0 {
                return Err(AudioError::ReceiveFailed {
                    code: 0,
                    message: "null data plane for packed frame".to_string(),
                });
            }
            if (raw.linesize[0] as usize) < needed && frames > 0 {
                return Err(AudioError::ReceiveFailed {
                    code: 0,
                    message: format!(
                        "packed linesize {} smaller than {needed} bytes of audio",
                        raw.linesize[0]
                    ),
                });
            }
            // SAFETY: as above; linesize sanity checked.
            let bytes = unsafe { std::slice::from_raw_parts(raw.data[0], needed) };
            convert_packed(kind, bytes)
        };
        let pts_ticks = if raw.pts == sys::NOPTS {
            None
        } else {
            Some(raw.pts)
        };
        let pts = match (pts_ticks, self.config.timebase) {
            (Some(ticks), Some((num, den))) if den != 0 => {
                let ns = ticks as i128 * num as i128 * 1_000_000_000 / den as i128;
                Some(Timestamp::ZERO + TimeDelta::from_nanos(ns as i64))
            }
            _ => None,
        };
        Ok(DecodedAudio {
            pcm: PcmBuffer::new(format, samples, pts),
            pts_ticks,
        })
    }

    /// Flush decoder state (seek): buffered frames are discarded and
    /// draining mode ends.
    pub fn flush(&mut self) {
        self.loaded.flush(self.ctx);
        self.draining = false;
    }

    /// Whether draining mode was entered via `send(None)`.
    pub const fn is_draining(&self) -> bool {
        self.draining
    }
}

impl Drop for AudioDecoder {
    fn drop(&mut self) {
        self.loaded.free_frame(&mut self.frame);
        self.loaded.free_context(&mut self.ctx);
    }
}

/// Decoded sample kinds this crate converts, by FFmpeg name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleKind {
    U8,
    S16,
    S32,
    F32,
    F64,
}

impl SampleKind {
    fn from_name(name: &str) -> Option<(Self, bool)> {
        let (base, planar) = match name.strip_suffix('p') {
            Some(base) => (base, true),
            None => (name, false),
        };
        let kind = match base {
            "u8" => Self::U8,
            "s16" => Self::S16,
            "s32" => Self::S32,
            "flt" => Self::F32,
            "dbl" => Self::F64,
            _ => return None,
        };
        Some((kind, planar))
    }

    const fn bytes(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::S16 => 2,
            Self::S32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }

    fn read(self, bytes: &[u8]) -> f32 {
        match self {
            Self::U8 => (bytes[0] as f32 - 128.0) / 128.0,
            Self::S16 => i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32_768.0,
            Self::S32 => {
                i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
                    / 2_147_483_648.0
            }
            Self::F32 => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            Self::F64 => f64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]) as f32,
        }
    }
}

fn convert_packed(kind: SampleKind, bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(kind.bytes())
        .map(|chunk| kind.read(chunk))
        .collect()
}

fn convert_planar(kind: SampleKind, planes: &[&[u8]], frames: usize) -> Vec<f32> {
    let channels = planes.len();
    let mut out = Vec::with_capacity(frames * channels);
    for frame in 0..frames {
        for plane in planes {
            let offset = frame * kind.bytes();
            out.push(kind.read(&plane[offset..offset + kind.bytes()]));
        }
    }
    out
}

mod sys {
    //! Dynamic loading and the raw FFmpeg function table. Struct
    //! access is limited to the same stable prefixes telaneutra-decode
    //! uses; see the parent module docs.

    use super::*;

    pub const NOPTS: i64 = i64::MIN;
    pub const AVERROR_EAGAIN: i32 = -11;
    pub const AVERROR_EOF: i32 = -541_478_725;
    const INPUT_BUFFER_PADDING: usize = 64;

    mod packet_off {
        pub const PTS: usize = 8;
        pub const DTS: usize = 16;
        pub const DATA: usize = 24;
        pub const SIZE: usize = 32;
        pub const FLAGS: usize = 40;
        pub const DURATION: usize = 64;
    }

    mod frame_off {
        pub const DATA: usize = 0; // *mut u8 [8]
        pub const LINESIZE: usize = 64; // i32 [8]
        pub const EXTENDED_DATA: usize = 96;
        pub const NB_SAMPLES: usize = 112;
        pub const FORMAT: usize = 116;
        pub const PTS: usize = 136;
    }

    mod params_off {
        pub const EXTRADATA: usize = 16;
        pub const EXTRADATA_SIZE: usize = 24;
    }

    type VersionFn = unsafe extern "C" fn() -> u32;
    type StrFn = unsafe extern "C" fn() -> *const c_char;
    type FindDecoderByNameFn = unsafe extern "C" fn(*const c_char) -> *const c_void;
    type AllocContextFn = unsafe extern "C" fn(*const c_void) -> *mut c_void;
    type Open2Fn = unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int;
    type SendPacketFn = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
    type ReceiveFrameFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
    type FlushFn = unsafe extern "C" fn(*mut c_void);
    type FreeContextFn = unsafe extern "C" fn(*mut *mut c_void);
    type AllocFn = unsafe extern "C" fn() -> *mut c_void;
    type FreePtrFn = unsafe extern "C" fn(*mut *mut c_void);
    type UnrefFn = unsafe extern "C" fn(*mut c_void);
    type ParamsToContextFn = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
    type SampleFmtNameFn = unsafe extern "C" fn(c_int) -> *const c_char;
    type StrerrorFn = unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int;
    type MalloczFn = unsafe extern "C" fn(usize) -> *mut c_void;

    /// Resolved function table; library handles stay alive inside
    /// the `Arc` shared by `Ffmpeg` and every decoder.
    pub struct Loaded {
        _avcodec_lib: Library,
        _avutil_lib: Library,
        /// Sibling libswresample preloaded from the avcodec
        /// directory (FFmpeg 9 libavcodec links it directly).
        _sibling_libs: Vec<Library>,
        pub report: ProbeReport,
        avcodec_find_decoder_by_name: FindDecoderByNameFn,
        avcodec_alloc_context3: AllocContextFn,
        avcodec_open2: Open2Fn,
        avcodec_send_packet: SendPacketFn,
        avcodec_receive_frame: ReceiveFrameFn,
        avcodec_flush_buffers: FlushFn,
        avcodec_free_context: FreeContextFn,
        avcodec_parameters_alloc: AllocFn,
        avcodec_parameters_free: FreePtrFn,
        avcodec_parameters_to_context: ParamsToContextFn,
        av_packet_alloc: AllocFn,
        av_packet_free: FreePtrFn,
        av_packet_unref: UnrefFn,
        av_frame_alloc: AllocFn,
        av_frame_free: FreePtrFn,
        av_frame_unref: UnrefFn,
        av_get_sample_fmt_name: SampleFmtNameFn,
        av_strerror: StrerrorFn,
        av_mallocz: MalloczFn,
    }

    pub fn load_from(avcodec_path: &Path, avutil_path: &Path) -> Result<Arc<Loaded>, AudioError> {
        let avutil_lib = open_library(avutil_path)?;
        // Load a sibling libswresample from the same build first
        // (provisioned cache), so libavcodec's direct dependency
        // never resolves to a system copy of another build.
        let mut sibling_libs = Vec::new();
        if let Some(dir) = avcodec_path.parent() {
            for name in candidates("swresample", &[7, 6, 5, 4, 3]) {
                let candidate = dir.join(&name);
                if candidate.is_file() {
                    sibling_libs.push(open_library(&candidate)?);
                    break;
                }
            }
        }
        let avcodec_lib = open_library(avcodec_path)?;
        load_from_libraries(avcodec_lib, avutil_lib, sibling_libs)
    }

    pub fn load_system() -> Result<Arc<Loaded>, AudioError> {
        if let (Ok(codec), Ok(util)) = (
            std::env::var("TELANEUTRA_AVCODEC_PATH"),
            std::env::var("TELANEUTRA_AVUTIL_PATH"),
        ) {
            return load_from(Path::new(&codec), Path::new(&util));
        }
        // A selective LGPL build provisioned into the local cache
        // (telaneutra-decode's provision module owns the download;
        // the cache convention is shared so one build serves video
        // and audio) wins over the system libraries, which on most
        // distributions are a GPL build this crate must refuse.
        // The verdict is still enforced by the caller on every load.
        if let Some((codec, util)) = cached_pair() {
            return load_from(&codec, &util);
        }
        let avutil_lib = first_loadable(
            "libavutil",
            &candidates("avutil", &[61, 60, 59, 58, 57, 56]),
        )?;
        let avcodec_lib = first_loadable(
            "libavcodec",
            &candidates("avcodec", &[63, 62, 61, 60, 59, 58]),
        )?;
        load_from_libraries(avcodec_lib, avutil_lib, Vec::new())
    }

    /// The provisioned `(libavcodec, libavutil)` pair in the local
    /// cache, mirroring telaneutra-decode's cache convention:
    /// `TELANEUTRA_FFMPEG_CACHE` overrides the root, otherwise the
    /// platform cache directory; the newest subdirectory holding
    /// both libraries wins, then the root itself.
    fn cached_pair() -> Option<(PathBuf, PathBuf)> {
        fn pair_in(dir: &Path) -> Option<(PathBuf, PathBuf)> {
            let codec = candidates("avcodec", &[63, 62, 61, 60, 59, 58])
                .into_iter()
                .map(|name| dir.join(name))
                .find(|path| path.is_file())?;
            let util = candidates("avutil", &[61, 60, 59, 58, 57, 56])
                .into_iter()
                .map(|name| dir.join(name))
                .find(|path| path.is_file())?;
            Some((codec, util))
        }
        let root = cache_root()?;
        let mut newest: Option<(std::time::SystemTime, (PathBuf, PathBuf))> = None;
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(pair) = pair_in(&path) else { continue };
                let modified = entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                if newest.as_ref().is_none_or(|(seen, _)| modified >= *seen) {
                    newest = Some((modified, pair));
                }
            }
        }
        newest.map(|(_, pair)| pair).or_else(|| pair_in(&root))
    }

    fn cache_root() -> Option<PathBuf> {
        if let Ok(dir) = std::env::var("TELANEUTRA_FFMPEG_CACHE")
            && !dir.is_empty()
        {
            return Some(PathBuf::from(dir));
        }
        #[cfg(target_os = "windows")]
        {
            std::env::var_os("LOCALAPPDATA")
                .map(|base| PathBuf::from(base).join("telaneutra").join("ffmpeg"))
        }
        #[cfg(target_os = "macos")]
        {
            std::env::var_os("HOME").map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Caches")
                    .join("telaneutra")
                    .join("ffmpeg")
            })
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
                && !xdg.is_empty()
            {
                return Some(PathBuf::from(xdg).join("telaneutra").join("ffmpeg"));
            }
            std::env::var_os("HOME").map(|home| {
                PathBuf::from(home)
                    .join(".cache")
                    .join("telaneutra")
                    .join("ffmpeg")
            })
        }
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
        #[cfg(target_os = "windows")]
        out.push(format!("{lib}.dll"));
        #[cfg(target_os = "macos")]
        out.push(format!("lib{lib}.dylib"));
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        out.push(format!("lib{lib}.so"));
        out
    }

    fn open_library(path: &Path) -> Result<Library, AudioError> {
        // SAFETY: loading a shared library runs its initializers;
        // that is the documented purpose and the path is
        // caller-supplied.
        unsafe { Library::new(path) }.map_err(|e| AudioError::LibraryLoad {
            path: PathBuf::from(path),
            message: e.to_string(),
        })
    }

    fn first_loadable(library: &'static str, candidates: &[String]) -> Result<Library, AudioError> {
        for name in candidates {
            // SAFETY: see open_library; names are fixed sonames.
            if let Ok(lib) = unsafe { Library::new(name) } {
                return Ok(lib);
            }
        }
        Err(AudioError::LibraryNotFound {
            library,
            tried: candidates.to_vec(),
        })
    }

    macro_rules! sym {
        ($lib:expr, $library:literal, $name:literal, $ty:ty) => {{
            // SAFETY: symbol name/signature are FFmpeg's public ABI;
            // the pointer is copied out and the Library outlives it
            // inside `Loaded`.
            let symbol = unsafe { $lib.get::<$ty>($name.as_bytes()) }.map_err(|_| {
                AudioError::MissingSymbol {
                    library: $library,
                    symbol: $name,
                }
            })?;
            *symbol
        }};
    }

    fn load_from_libraries(
        avcodec_lib: Library,
        avutil_lib: Library,
        sibling_libs: Vec<Library>,
    ) -> Result<Arc<Loaded>, AudioError> {
        let avcodec_version: VersionFn =
            sym!(avcodec_lib, "libavcodec", "avcodec_version", VersionFn);
        let avcodec_configuration: StrFn =
            sym!(avcodec_lib, "libavcodec", "avcodec_configuration", StrFn);
        let avcodec_license: StrFn = sym!(avcodec_lib, "libavcodec", "avcodec_license", StrFn);
        let avutil_version: VersionFn = sym!(avutil_lib, "libavutil", "avutil_version", VersionFn);
        let avcodec_find_decoder_by_name: FindDecoderByNameFn = sym!(
            avcodec_lib,
            "libavcodec",
            "avcodec_find_decoder_by_name",
            FindDecoderByNameFn
        );

        // SAFETY: version/configuration/license are pure getters
        // returning static data; decoder lookup by name returns a
        // static AVCodec or null.
        let report = unsafe {
            let avcodec = split_version(avcodec_version());
            let avutil = split_version(avutil_version());
            let configuration = cstr_to_string(avcodec_configuration());
            let license = cstr_to_string(avcodec_license());
            let verdict = classify_license(&configuration, &license);
            let decoders = AudioCodec::ALL
                .iter()
                .map(|codec| {
                    let cname = CString::new(codec.decoder_name()).expect("static name");
                    DecoderInfo {
                        codec: *codec,
                        decoder_name: codec.decoder_name(),
                        present: !avcodec_find_decoder_by_name(cname.as_ptr()).is_null(),
                    }
                })
                .collect();
            ProbeReport {
                avcodec_version: avcodec,
                avutil_version: avutil,
                configuration,
                license,
                verdict,
                abi_supported: abi_supported(avcodec.0, avutil.0),
                decoders,
            }
        };

        Ok(Arc::new(Loaded {
            report,
            avcodec_find_decoder_by_name,
            avcodec_alloc_context3: sym!(
                avcodec_lib,
                "libavcodec",
                "avcodec_alloc_context3",
                AllocContextFn
            ),
            avcodec_open2: sym!(avcodec_lib, "libavcodec", "avcodec_open2", Open2Fn),
            avcodec_send_packet: sym!(
                avcodec_lib,
                "libavcodec",
                "avcodec_send_packet",
                SendPacketFn
            ),
            avcodec_receive_frame: sym!(
                avcodec_lib,
                "libavcodec",
                "avcodec_receive_frame",
                ReceiveFrameFn
            ),
            avcodec_flush_buffers: sym!(
                avcodec_lib,
                "libavcodec",
                "avcodec_flush_buffers",
                FlushFn
            ),
            avcodec_free_context: sym!(
                avcodec_lib,
                "libavcodec",
                "avcodec_free_context",
                FreeContextFn
            ),
            avcodec_parameters_alloc: sym!(
                avcodec_lib,
                "libavcodec",
                "avcodec_parameters_alloc",
                AllocFn
            ),
            avcodec_parameters_free: sym!(
                avcodec_lib,
                "libavcodec",
                "avcodec_parameters_free",
                FreePtrFn
            ),
            avcodec_parameters_to_context: sym!(
                avcodec_lib,
                "libavcodec",
                "avcodec_parameters_to_context",
                ParamsToContextFn
            ),
            av_packet_alloc: sym!(avcodec_lib, "libavcodec", "av_packet_alloc", AllocFn),
            av_packet_free: sym!(avcodec_lib, "libavcodec", "av_packet_free", FreePtrFn),
            av_packet_unref: sym!(avcodec_lib, "libavcodec", "av_packet_unref", UnrefFn),
            av_frame_alloc: sym!(avutil_lib, "libavutil", "av_frame_alloc", AllocFn),
            av_frame_free: sym!(avutil_lib, "libavutil", "av_frame_free", FreePtrFn),
            av_frame_unref: sym!(avutil_lib, "libavutil", "av_frame_unref", UnrefFn),
            av_get_sample_fmt_name: sym!(
                avutil_lib,
                "libavutil",
                "av_get_sample_fmt_name",
                SampleFmtNameFn
            ),
            av_strerror: sym!(avutil_lib, "libavutil", "av_strerror", StrerrorFn),
            av_mallocz: sym!(avutil_lib, "libavutil", "av_mallocz", MalloczFn),
            _avcodec_lib: avcodec_lib,
            _avutil_lib: avutil_lib,
            _sibling_libs: sibling_libs,
        }))
    }

    fn split_version(v: u32) -> (u32, u32, u32) {
        (v >> 16, (v >> 8) & 0xff, v & 0xff)
    }

    /// SAFETY: `ptr` must be null or a valid NUL-terminated string.
    unsafe fn cstr_to_string(ptr: *const c_char) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: per caller contract.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }

    impl Loaded {
        pub fn error_message(&self, code: i32) -> String {
            let mut buf = [0 as c_char; 128];
            // SAFETY: buf is a valid writable buffer of this size.
            let rc = unsafe { (self.av_strerror)(code, buf.as_mut_ptr(), buf.len()) };
            if rc != 0 {
                return format!("unknown FFmpeg error {code}");
            }
            // SAFETY: av_strerror NUL-terminates on success.
            unsafe { cstr_to_string(buf.as_ptr()) }
        }

        pub fn find_decoder(&self, name: &str) -> *const c_void {
            let Ok(cname) = CString::new(name) else {
                return std::ptr::null();
            };
            // SAFETY: cname is NUL-terminated; result static or null.
            unsafe { (self.avcodec_find_decoder_by_name)(cname.as_ptr()) }
        }

        pub fn sample_fmt_name(&self, raw: i32) -> String {
            // SAFETY: returns a static string or null for any int.
            unsafe { cstr_to_string((self.av_get_sample_fmt_name)(raw)) }
        }

        pub fn open_context(
            &self,
            decoder: *const c_void,
            extradata: Option<&[u8]>,
        ) -> Result<*mut c_void, (i32, String)> {
            // SAFETY: decoder is a static AVCodec from find_decoder;
            // allocations are checked and freed on error paths.
            unsafe {
                let ctx = (self.avcodec_alloc_context3)(decoder);
                if ctx.is_null() {
                    return Err((0, "avcodec_alloc_context3 returned null".into()));
                }
                if let Some(extra) = extradata
                    && let Err(e) = self.install_extradata(ctx, extra)
                {
                    let mut ctx = ctx;
                    (self.avcodec_free_context)(&mut ctx);
                    return Err(e);
                }
                let rc = (self.avcodec_open2)(ctx, decoder, std::ptr::null_mut());
                if rc < 0 {
                    let message = self.error_message(rc);
                    let mut ctx = ctx;
                    (self.avcodec_free_context)(&mut ctx);
                    return Err((rc, message));
                }
                Ok(ctx)
            }
        }

        /// SAFETY: `ctx` is a live, not-yet-opened AVCodecContext.
        unsafe fn install_extradata(
            &self,
            ctx: *mut c_void,
            extra: &[u8],
        ) -> Result<(), (i32, String)> {
            // SAFETY: params allocated/freed here; extradata buffer
            // is av_mallocz'ed with required padding and freed by
            // avcodec_parameters_free after to_context copies it.
            unsafe {
                let params = (self.avcodec_parameters_alloc)();
                if params.is_null() {
                    return Err((0, "avcodec_parameters_alloc returned null".into()));
                }
                let buf = (self.av_mallocz)(extra.len() + INPUT_BUFFER_PADDING);
                if buf.is_null() {
                    let mut params = params;
                    (self.avcodec_parameters_free)(&mut params);
                    return Err((0, "av_mallocz for extradata failed".into()));
                }
                std::ptr::copy_nonoverlapping(extra.as_ptr(), buf.cast::<u8>(), extra.len());
                write_ptr(params, params_off::EXTRADATA, buf);
                write_i32(
                    params,
                    params_off::EXTRADATA_SIZE,
                    i32::try_from(extra.len()).unwrap_or(i32::MAX),
                );
                let rc = (self.avcodec_parameters_to_context)(ctx, params);
                let mut params = params;
                (self.avcodec_parameters_free)(&mut params);
                if rc < 0 {
                    Err((rc, self.error_message(rc)))
                } else {
                    Ok(())
                }
            }
        }

        pub fn free_context(&self, ctx: &mut *mut c_void) {
            // SAFETY: ctx came from open_context, freed once.
            unsafe { (self.avcodec_free_context)(ctx) }
        }

        pub fn flush(&self, ctx: *mut c_void) {
            // SAFETY: ctx is a live opened context.
            unsafe { (self.avcodec_flush_buffers)(ctx) }
        }

        pub fn send_packet(
            &self,
            ctx: *mut c_void,
            data: Option<PacketData<'_>>,
        ) -> Result<(), i32> {
            // SAFETY: packet allocated, filled via the stable
            // prefix, sent, freed on every path; data outlives the
            // call (FFmpeg copies when no AVBufferRef is attached).
            unsafe {
                let packet = (self.av_packet_alloc)();
                if packet.is_null() {
                    return Err(0);
                }
                if let Some(p) = data {
                    write_i64(packet, packet_off::PTS, p.pts.unwrap_or(NOPTS));
                    write_i64(packet, packet_off::DTS, p.dts.unwrap_or(NOPTS));
                    write_ptr(packet, packet_off::DATA, p.data.as_ptr() as *mut c_void);
                    write_i32(packet, packet_off::SIZE, p.data.len() as i32);
                    write_i32(packet, packet_off::FLAGS, 0);
                    write_i64(packet, packet_off::DURATION, p.duration.unwrap_or(0));
                }
                let rc = if data.is_some() {
                    (self.avcodec_send_packet)(ctx, packet)
                } else {
                    (self.avcodec_send_packet)(ctx, std::ptr::null())
                };
                let mut packet = packet;
                (self.av_packet_unref)(packet);
                (self.av_packet_free)(&mut packet);
                if rc < 0 { Err(rc) } else { Ok(()) }
            }
        }

        pub fn alloc_frame(&self) -> *mut c_void {
            // SAFETY: plain allocation; caller checks null.
            unsafe { (self.av_frame_alloc)() }
        }

        pub fn free_frame(&self, frame: &mut *mut c_void) {
            // SAFETY: frame came from alloc_frame, freed once.
            unsafe { (self.av_frame_free)(frame) }
        }

        pub fn unref_frame(&self, frame: *mut c_void) {
            // SAFETY: frame is a live AVFrame.
            unsafe { (self.av_frame_unref)(frame) }
        }

        pub fn receive_frame(&self, ctx: *mut c_void, frame: *mut c_void) -> Result<(), i32> {
            // SAFETY: ctx opened, frame live.
            let rc = unsafe { (self.avcodec_receive_frame)(ctx, frame) };
            if rc < 0 { Err(rc) } else { Ok(()) }
        }
    }

    #[derive(Clone, Copy)]
    pub struct PacketData<'a> {
        pub data: &'a [u8],
        pub pts: Option<i64>,
        pub dts: Option<i64>,
        pub duration: Option<i64>,
    }

    /// Snapshot of a decoded `AVFrame`'s stable prefix. Plane
    /// pointers are borrowed from the frame, valid until unref.
    pub struct RawFrame {
        pub nb_samples: i32,
        pub format: i32,
        pub pts: i64,
        pub data: [*const u8; 8],
        pub linesize: [i32; 8],
        extended_data: *const *const u8,
    }

    impl RawFrame {
        /// Number of non-null planes, following `extended_data` past
        /// 8 channels. Capped at 64 against a corrupt frame.
        pub fn plane_count(&self) -> usize {
            let mut count = 0;
            while count < 8 && !self.data[count].is_null() {
                count += 1;
            }
            if count == 8 && !self.extended_data.is_null() {
                // SAFETY: extended_data is FFmpeg's plane array for
                // >8 channels, null-terminated in practice by the
                // channel count; the cap bounds the walk.
                unsafe {
                    while count < 64 && !(*self.extended_data.add(count)).is_null() {
                        count += 1;
                    }
                }
            }
            count
        }

        pub fn plane_ptr(&self, channel: usize) -> *const u8 {
            if channel < 8 {
                self.data[channel]
            } else if self.extended_data.is_null() {
                std::ptr::null()
            } else {
                // SAFETY: channel < plane_count was checked by the
                // caller against the declared channel count.
                unsafe { *self.extended_data.add(channel) }
            }
        }
    }

    /// SAFETY: `frame` is a live AVFrame holding a decoded frame.
    pub unsafe fn read_frame(frame: *const c_void) -> RawFrame {
        // SAFETY: per caller contract; offsets are the stable prefix.
        unsafe {
            let mut data = [std::ptr::null(); 8];
            let mut linesize = [0i32; 8];
            for i in 0..8 {
                data[i] = read_ptr(frame, frame_off::DATA + i * 8).cast::<u8>();
                linesize[i] = read_i32(frame, frame_off::LINESIZE + i * 4);
            }
            RawFrame {
                nb_samples: read_i32(frame, frame_off::NB_SAMPLES),
                format: read_i32(frame, frame_off::FORMAT),
                pts: read_i64(frame, frame_off::PTS),
                data,
                linesize,
                extended_data: read_ptr(frame, frame_off::EXTENDED_DATA).cast::<*const u8>(),
            }
        }
    }

    /// SAFETY: `base + offset` is a valid `i64` field.
    unsafe fn read_i64(base: *const c_void, offset: usize) -> i64 {
        // SAFETY: per caller contract.
        unsafe { base.cast::<u8>().add(offset).cast::<i64>().read_unaligned() }
    }

    /// SAFETY: `base + offset` is a valid `i32` field.
    unsafe fn read_i32(base: *const c_void, offset: usize) -> i32 {
        // SAFETY: per caller contract.
        unsafe { base.cast::<u8>().add(offset).cast::<i32>().read_unaligned() }
    }

    /// SAFETY: `base + offset` is a valid pointer field.
    unsafe fn read_ptr(base: *const c_void, offset: usize) -> *const c_void {
        // SAFETY: per caller contract.
        unsafe {
            base.cast::<u8>()
                .add(offset)
                .cast::<*const c_void>()
                .read_unaligned()
        }
    }

    /// SAFETY: `base + offset` is a valid `i64` field.
    unsafe fn write_i64(base: *mut c_void, offset: usize, value: i64) {
        // SAFETY: per caller contract.
        unsafe {
            base.cast::<u8>()
                .add(offset)
                .cast::<i64>()
                .write_unaligned(value)
        }
    }

    /// SAFETY: `base + offset` is a valid `i32` field.
    unsafe fn write_i32(base: *mut c_void, offset: usize, value: i32) {
        // SAFETY: per caller contract.
        unsafe {
            base.cast::<u8>()
                .add(offset)
                .cast::<i32>()
                .write_unaligned(value)
        }
    }

    /// SAFETY: `base + offset` is a valid pointer field.
    unsafe fn write_ptr(base: *mut c_void, offset: usize, value: *mut c_void) {
        // SAFETY: per caller contract.
        unsafe {
            base.cast::<u8>()
                .add(offset)
                .cast::<*mut c_void>()
                .write_unaligned(value)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn license_classification_matches_telaneutra_decode() {
        assert_eq!(
            classify_license("--enable-shared", "LGPL version 2.1 or later"),
            LicenseVerdict::Lgpl
        );
        assert_eq!(
            classify_license("--enable-gpl --enable-libx264", "GPL version 2 or later"),
            LicenseVerdict::Rejected(LicenseRejection::Gpl)
        );
        assert_eq!(
            classify_license("--enable-gpl --enable-nonfree", "nonfree"),
            LicenseVerdict::Rejected(LicenseRejection::Nonfree)
        );
        assert_eq!(
            classify_license("--disable-gpl", "LGPL version 3 or later"),
            LicenseVerdict::Lgpl
        );
    }

    #[test]
    fn abi_pairs() {
        assert!(abi_supported(60, 58));
        assert!(abi_supported(63, 61));
        assert!(!abi_supported(60, 59));
        assert!(!abi_supported(64, 62));
    }

    #[test]
    fn sample_conversion_packed_and_planar() {
        // s16 packed stereo: L=16384, R=-16384, L=32767, R=0.
        let mut bytes = Vec::new();
        for value in [16384i16, -16384, 32767, 0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let out = convert_packed(SampleKind::S16, &bytes);
        assert_eq!(out[0], 0.5);
        assert_eq!(out[1], -0.5);
        assert!(out[2] > 0.9999);
        assert_eq!(out[3], 0.0);

        // fltp: two planes deinterleave.
        let left: Vec<u8> = [0.25f32, 0.75]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let right: Vec<u8> = [-0.25f32, -0.75]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let out = convert_planar(SampleKind::F32, &[&left, &right], 2);
        assert_eq!(out, vec![0.25, -0.25, 0.75, -0.75]);

        assert_eq!(SampleKind::from_name("fltp"), Some((SampleKind::F32, true)));
        assert_eq!(SampleKind::from_name("s16"), Some((SampleKind::S16, false)));
        assert_eq!(SampleKind::from_name("s64p"), None);
        assert_eq!(SampleKind::from_name("dsd"), None);
    }

    #[test]
    fn system_probe_is_typed_either_way() {
        // Whatever this machine has (LGPL build, GPL build, or no
        // FFmpeg), probing must not panic and loading must agree
        // with the verdict.
        match probe_system() {
            Ok(report) => {
                assert_eq!(report.decoders.len(), AudioCodec::ALL.len());
                match Ffmpeg::load() {
                    Ok(_) => {
                        assert!(report.verdict.is_accepted());
                        assert!(report.abi_supported);
                    }
                    Err(AudioError::LicenseRejected { .. }) => {
                        assert!(!report.verdict.is_accepted());
                    }
                    Err(AudioError::UnsupportedVersion { .. }) => {
                        assert!(!report.abi_supported);
                    }
                    Err(other) => panic!("load disagrees with probe: {other}"),
                }
            }
            Err(AudioError::LibraryNotFound { .. }) => {
                assert!(matches!(
                    Ffmpeg::load(),
                    Err(AudioError::LibraryNotFound { .. })
                ));
            }
            Err(other) => panic!("unexpected probe error: {other}"),
        }
    }
}
