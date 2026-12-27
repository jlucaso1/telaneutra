//! Dynamic loading and the raw FFmpeg function table.
//!
//! Nothing links against FFmpeg: both libraries are dlopen'ed at
//! runtime via `libloading`, every symbol is resolved up front, and a
//! missing library/symbol is a typed [`DecodeError`], never a link or
//! loader failure at process start. That is what lets this crate build
//! and its tests run on a machine with no FFmpeg at all.
//!
//! Struct access is limited to prefixes that are stable across the
//! supported ABI range (see [`crate::probe::abi_supported`]):
//!
//! * `AVPacket`: `buf, pts, dts, data, size, stream_index, flags,
//!   side_data, side_data_elems, duration, pos`.
//! * `AVFrame`: `data[8], linesize[8], extended_data, width, height,
//!   nb_samples, format, pict_type, sample_aspect_ratio, pts`.
//! * `AVCodecParameters`: `codec_type, codec_id, codec_tag, extradata,
//!   extradata_size, format` (only extradata is written).
//! * `AVCodecHWConfig`: `pix_fmt, methods, device_type` (whole struct).
//!
//! Everything else goes through functions. Pixel formats and decoders
//! are identified by name (`av_get_pix_fmt_name`,
//! `avcodec_find_decoder_by_name`), never by hard-coded enum values,
//! because those have been renumbered between major versions.
//!
//! ## Hardware decode without `AVCodecContext` offsets
//!
//! Wiring VAAPI/Vulkan Video needs two `AVCodecContext` fields whose
//! offsets are *not* a stable prefix: `hw_device_ctx` and the
//! `get_format` callback. Both are discovered at runtime, per opened
//! context, and discovery fails closed (hw refused typed, software
//! unaffected):
//!
//! * `get_format` is initialised to the exported
//!   `avcodec_default_get_format`. Scanning the context's pointer
//!   slots below the `hwaccel_flags` option offset for that exact
//!   address must yield exactly one hit; that slot is `get_format`.
//!   (Verified on libavcodec 60 and 63, where the slot sits at 152
//!   and 192 respectively — hard-coding either would break the other.)
//! * `hw_device_ctx` immediately precedes `hwaccel_flags` in every
//!   supported major (the hwaccel field block added in FFmpeg 3.1:
//!   `hw_frames_ctx`, `hw_device_ctx`, `hwaccel_flags`, ...). The
//!   option offset comes from `av_opt_next` enumeration, so the slot
//!   is `hwaccel_flags_offset - 8`, validated null and pointer-aligned
//!   before anything is written. (Verified on 60: 872-8, and 63:
//!   568-8, by installing an uninitialised VAAPI device and observing
//!   hwaccel initialisation being attempted.)
//!
//! With the device installed and our `get_format` choosing the hw
//! surface format, frames arrive as GPU surfaces (`vaapi`/`vulkan`)
//! and are downloaded explicitly with `av_hwframe_transfer_data` to
//! NV12/P010 CPU frames — telaneutra-video has no GPU-surface lease type,
//! so no zero-copy path is pretended. If hwaccel initialisation
//! fails, FFmpeg retries `get_format` without the hw format; the
//! callback records that, which is how a silent software fallback is
//! detected instead of believed.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use libloading::Library;

use crate::error::DecodeError;
use crate::probe::{self, DecoderInfo, HwAccel, HwConfig, ProbeReport};

/// `AV_NOPTS_VALUE`.
pub const NOPTS: i64 = i64::MIN;
/// `AVERROR(EAGAIN)`: send/receive would block; drain or feed first.
pub const AVERROR_EAGAIN: i32 = -11;
/// `AVERROR_EOF`: decoder fully flushed.
pub const AVERROR_EOF: i32 = -541_478_725;
/// `AV_PKT_FLAG_KEY`.
pub const PKT_FLAG_KEY: i32 = 0x0001;
/// Padding FFmpeg requires after extradata (`AV_INPUT_BUFFER_PADDING_SIZE`).
const INPUT_BUFFER_PADDING: usize = 64;

// AVPacket prefix offsets (see module docs).
mod packet_off {
    pub const PTS: usize = 8;
    pub const DTS: usize = 16;
    pub const DATA: usize = 24;
    pub const SIZE: usize = 32;
    pub const FLAGS: usize = 40;
    pub const DURATION: usize = 64;
}

// AVFrame prefix offsets (see module docs).
mod frame_off {
    pub const DATA: usize = 0; // *mut u8 [8]
    pub const LINESIZE: usize = 64; // i32 [8]
    pub const WIDTH: usize = 104;
    pub const HEIGHT: usize = 108;
    pub const FORMAT: usize = 116;
    pub const PTS: usize = 136;
}

// AVCodecParameters prefix offsets (see module docs).
mod params_off {
    pub const EXTRADATA: usize = 16;
    pub const EXTRADATA_SIZE: usize = 24;
}

type VersionFn = unsafe extern "C" fn() -> u32;
type StrFn = unsafe extern "C" fn() -> *const c_char;
type FindDecoderByNameFn = unsafe extern "C" fn(*const c_char) -> *const c_void;
type GetHwConfigFn = unsafe extern "C" fn(*const c_void, c_int) -> *const HwConfigRaw;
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
type PixFmtNameFn = unsafe extern "C" fn(c_int) -> *const c_char;
type StrerrorFn = unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int;
type HwDeviceCreateFn =
    unsafe extern "C" fn(*mut *mut c_void, c_int, *const c_char, *mut c_void, c_int) -> c_int;
type MalloczFn = unsafe extern "C" fn(usize) -> *mut c_void;
type OptNextFn = unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void;
type BufferRefFn = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type TransferDataFn = unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int;
type GetPixFmtFn = unsafe extern "C" fn(*const c_char) -> c_int;
/// `get_format` callback signature.
pub type GetFormatFn = unsafe extern "C" fn(*mut c_void, *const c_int) -> c_int;

/// `AVCodecHWConfig`, whole struct; layout is three ints and stable.
#[repr(C)]
struct HwConfigRaw {
    pix_fmt: c_int,
    methods: c_int,
    device_type: c_int,
}

/// Resolved function table. The `Library` handles are kept alive for as
/// long as any function pointer can be called (the table lives inside
/// an `Arc` shared by `Ffmpeg` and every `Decoder`).
pub struct Loaded {
    _avcodec_lib: Library,
    _avutil_lib: Library,
    /// Sibling dependencies preloaded from the avcodec directory
    /// (libswresample on FFmpeg 9), kept alive with the pair.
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
    av_get_pix_fmt_name: PixFmtNameFn,
    av_strerror: StrerrorFn,
    av_hwdevice_ctx_create: HwDeviceCreateFn,
    av_buffer_unref: FreePtrFn,
    av_mallocz: MalloczFn,

    // Hw-decode symbols, resolved optionally: a build without them
    // still decodes in software, and hw requests fail typed instead
    // of the whole library being refused at load.
    av_opt_next: Option<OptNextFn>,
    /// Address of `avcodec_default_get_format`, the sentinel the
    /// `get_format` slot discovery scans for.
    default_get_format: Option<usize>,
    av_buffer_ref: Option<BufferRefFn>,
    av_hwframe_transfer_data: Option<TransferDataFn>,
    av_get_pix_fmt: Option<GetPixFmtFn>,
}

/// Load and probe FFmpeg from explicit library paths.
///
/// Returns the loaded table even for a GPL/nonfree or unsupported-ABI
/// build (the verdict is in `report`); refusing those is the caller's
/// job, so a probe can still describe what was found.
pub fn load_from(avcodec_path: &Path, avutil_path: &Path) -> Result<Arc<Loaded>, DecodeError> {
    // avutil first: libavcodec depends on it, and loading the exact
    // avutil the caller picked keeps the pair consistent.
    let avutil_lib = open_library(avutil_path)?;
    // FFmpeg 9 libavcodec links libswresample directly. When the
    // build carries it next to libavcodec (a provisioned cache),
    // load that exact copy first so the loader satisfies the
    // dependency from the same build instead of a system copy.
    let mut sibling_libs = Vec::new();
    if let Some(dir) = avcodec_path.parent() {
        for name in probe::swresample_candidates() {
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

/// Load and probe FFmpeg from the system search path.
///
/// `TELANEUTRA_AVCODEC_PATH` / `TELANEUTRA_AVUTIL_PATH` environment variables, when
/// set, pin exact files (a bundled selective LGPL build, a test
/// fixture); otherwise versioned sonames are tried newest first.
pub fn load_system() -> Result<Arc<Loaded>, DecodeError> {
    if let (Ok(codec), Ok(util)) = (
        std::env::var("TELANEUTRA_AVCODEC_PATH"),
        std::env::var("TELANEUTRA_AVUTIL_PATH"),
    ) {
        return load_from(Path::new(&codec), Path::new(&util));
    }
    let mut tried = Vec::new();
    let avutil_lib = first_loadable(&probe::avutil_candidates(), &mut tried)?;
    let avcodec_lib = first_loadable(&probe::avcodec_candidates(), &mut tried)?;
    load_from_libraries(avcodec_lib, avutil_lib, Vec::new())
}

fn open_library(path: &Path) -> Result<Library, DecodeError> {
    // SAFETY: loading a shared library runs its initializers; that is
    // the documented purpose of this crate and the path is either
    // caller-supplied or a system soname.
    unsafe { Library::new(path) }.map_err(|e| DecodeError::LibraryLoad {
        path: PathBuf::from(path),
        message: e.to_string(),
    })
}

fn first_loadable(candidates: &[String], tried: &mut Vec<String>) -> Result<Library, DecodeError> {
    for name in candidates {
        tried.push(name.clone());
        // SAFETY: see open_library.
        if let Ok(lib) = unsafe { Library::new(name) } {
            return Ok(lib);
        }
    }
    Err(DecodeError::LibraryNotFound {
        tried: tried.clone(),
    })
}

macro_rules! sym {
    ($lib:expr, $library:literal, $name:literal, $ty:ty) => {{
        // SAFETY: the symbol name and signature are FFmpeg's public ABI;
        // the pointer is copied out and the Library outlives it inside
        // `Loaded`.
        let symbol = unsafe { $lib.get::<$ty>($name.as_bytes()) }.map_err(|_| {
            DecodeError::MissingSymbol {
                library: $library,
                symbol: $name,
            }
        })?;
        *symbol
    }};
}

/// Optional symbol: `None` when absent (hw path refuses typed).
macro_rules! opt_sym {
    ($lib:expr, $name:literal, $ty:ty) => {{
        // SAFETY: same contract as `sym!`; absence is not an error.
        unsafe { $lib.get::<$ty>($name.as_bytes()) }
            .ok()
            .map(|symbol| *symbol)
    }};
}

fn load_from_libraries(
    avcodec_lib: Library,
    avutil_lib: Library,
    sibling_libs: Vec<Library>,
) -> Result<Arc<Loaded>, DecodeError> {
    let avcodec_version: VersionFn = sym!(avcodec_lib, "libavcodec", "avcodec_version", VersionFn);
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
    let avcodec_get_hw_config: GetHwConfigFn = sym!(
        avcodec_lib,
        "libavcodec",
        "avcodec_get_hw_config",
        GetHwConfigFn
    );
    let av_get_pix_fmt_name: PixFmtNameFn =
        sym!(avutil_lib, "libavutil", "av_get_pix_fmt_name", PixFmtNameFn);

    // SAFETY: version/configuration/license are pure getters returning
    // static data; decoder lookup by name returns a static AVCodec or
    // null; hw config enumeration is index-until-null per the docs.
    let report = unsafe {
        let avcodec = split_version(avcodec_version());
        let avutil = split_version(avutil_version());
        let configuration = cstr_to_string(avcodec_configuration());
        let license = cstr_to_string(avcodec_license());
        let verdict = probe::classify_license(&configuration, &license);

        let mut decoders = Vec::new();
        for (codec, name) in probe::DECODE_SET {
            let cname = std::ffi::CString::new(name).expect("static decoder name");
            let decoder = avcodec_find_decoder_by_name(cname.as_ptr());
            let mut hw_configs = Vec::new();
            if !decoder.is_null() {
                for index in 0..64 {
                    let raw = avcodec_get_hw_config(decoder, index);
                    if raw.is_null() {
                        break;
                    }
                    hw_configs.push(HwConfig {
                        accel: HwAccel::from_device_type((*raw).device_type),
                        surface_format: cstr_to_string(av_get_pix_fmt_name((*raw).pix_fmt)),
                        methods: (*raw).methods,
                    });
                }
            }
            decoders.push(DecoderInfo {
                codec,
                decoder_name: name,
                present: !decoder.is_null(),
                hw_configs,
            });
        }

        ProbeReport {
            avcodec_version: avcodec,
            avutil_version: avutil,
            configuration,
            license,
            verdict,
            abi_supported: probe::abi_supported(avcodec.0, avutil.0),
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
        avcodec_flush_buffers: sym!(avcodec_lib, "libavcodec", "avcodec_flush_buffers", FlushFn),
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
        av_get_pix_fmt_name,
        av_strerror: sym!(avutil_lib, "libavutil", "av_strerror", StrerrorFn),
        av_hwdevice_ctx_create: sym!(
            avutil_lib,
            "libavutil",
            "av_hwdevice_ctx_create",
            HwDeviceCreateFn
        ),
        av_buffer_unref: sym!(avutil_lib, "libavutil", "av_buffer_unref", FreePtrFn),
        av_mallocz: sym!(avutil_lib, "libavutil", "av_mallocz", MalloczFn),
        av_opt_next: opt_sym!(avutil_lib, "av_opt_next", OptNextFn),
        default_get_format: opt_sym!(avcodec_lib, "avcodec_default_get_format", GetFormatFn)
            .map(|f| f as usize),
        av_buffer_ref: opt_sym!(avutil_lib, "av_buffer_ref", BufferRefFn),
        av_hwframe_transfer_data: opt_sym!(avutil_lib, "av_hwframe_transfer_data", TransferDataFn),
        av_get_pix_fmt: opt_sym!(avutil_lib, "av_get_pix_fmt", GetPixFmtFn),
        _avcodec_lib: avcodec_lib,
        _avutil_lib: avutil_lib,
        _sibling_libs: sibling_libs,
    }))
}

fn split_version(v: u32) -> (u32, u32, u32) {
    (v >> 16, (v >> 8) & 0xff, v & 0xff)
}

/// SAFETY: `ptr` must be null or a valid NUL-terminated C string.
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
    /// `av_strerror` text for an AVERROR code.
    pub fn error_message(&self, code: i32) -> String {
        let mut buf = [0 as c_char; 128];
        // SAFETY: buf is a valid writable buffer of the given size.
        let rc = unsafe { (self.av_strerror)(code, buf.as_mut_ptr(), buf.len()) };
        if rc != 0 {
            return format!("unknown FFmpeg error {code}");
        }
        // SAFETY: av_strerror NUL-terminates on success.
        unsafe { cstr_to_string(buf.as_ptr()) }
    }

    /// Static `AVCodec*` for a decoder name, or null.
    pub fn find_decoder(&self, name: &str) -> *const c_void {
        let Ok(cname) = std::ffi::CString::new(name) else {
            return std::ptr::null();
        };
        // SAFETY: cname is NUL-terminated; result is static or null.
        unsafe { (self.avcodec_find_decoder_by_name)(cname.as_ptr()) }
    }

    /// Try creating (and immediately releasing) a hardware device
    /// context: the runtime half of the hwaccel probe. Declared config
    /// alone does not mean a GPU/driver is actually usable.
    pub fn probe_hw_device(
        &self,
        accel: HwAccel,
        device_name: Option<&str>,
    ) -> Result<(), DecodeError> {
        let mut device: *mut c_void = std::ptr::null_mut();
        let cname = device_name.and_then(|name| std::ffi::CString::new(name).ok());
        // SAFETY: device is a valid out-pointer; the device string
        // (or null for FFmpeg's default) and null options follow
        // av_hwdevice_ctx_create docs.
        let rc = unsafe {
            (self.av_hwdevice_ctx_create)(
                &mut device,
                accel.device_type(),
                cname
                    .as_ref()
                    .map_or(std::ptr::null(), |name| name.as_ptr()),
                std::ptr::null_mut(),
                0,
            )
        };
        if rc < 0 || device.is_null() {
            return Err(DecodeError::HwDeviceFailed {
                accel,
                code: rc,
                message: self.error_message(rc),
            });
        }
        // SAFETY: device is a live AVBufferRef from the call above.
        unsafe { (self.av_buffer_unref)(&mut device) };
        Ok(())
    }

    /// Allocate an opened decoder context. `extradata` (avcC/hvcC/AV1
    /// config record, as stored in Matroska) is installed via
    /// `AVCodecParameters` before `avcodec_open2`.
    pub fn open_context(
        &self,
        decoder: *const c_void,
        extradata: Option<&[u8]>,
    ) -> Result<*mut c_void, (i32, String)> {
        // SAFETY: decoder is a static AVCodec from find_decoder; every
        // allocation is checked and freed on the error paths.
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
        // SAFETY: params is allocated/freed here; the extradata buffer
        // is av_mallocz'ed with the padding FFmpeg requires and freed
        // by avcodec_parameters_free after to_context copies it.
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
        // SAFETY: ctx came from open_context and is freed once (the
        // FFmpeg call nulls the pointer).
        unsafe { (self.avcodec_free_context)(ctx) }
    }

    pub fn flush(&self, ctx: *mut c_void) {
        // SAFETY: ctx is a live opened context.
        unsafe { (self.avcodec_flush_buffers)(ctx) }
    }

    /// Send one packet (or `None` to enter draining mode). The packet
    /// bytes are borrowed only for the call: with no `AVBufferRef`
    /// attached, `avcodec_send_packet` copies the data internally
    /// (`av_packet_make_refcounted`).
    pub fn send_packet(&self, ctx: *mut c_void, data: Option<PacketData<'_>>) -> Result<(), i32> {
        // SAFETY: packet is allocated, filled via the stable prefix,
        // sent, and freed on every path; data outlives the call.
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
                write_i32(
                    packet,
                    packet_off::FLAGS,
                    if p.keyframe { PKT_FLAG_KEY } else { 0 },
                );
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
        // SAFETY: plain allocation; caller checks null and frees.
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
        // SAFETY: ctx is opened, frame is a live AVFrame.
        let rc = unsafe { (self.avcodec_receive_frame)(ctx, frame) };
        if rc < 0 { Err(rc) } else { Ok(()) }
    }

    /// Pixel format name for a raw `AVPixelFormat`, empty if unknown.
    pub fn pix_fmt_name(&self, raw: i32) -> String {
        // SAFETY: returns a static string or null for any int.
        unsafe { cstr_to_string((self.av_get_pix_fmt_name)(raw)) }
    }
}

// ---------------------------------------------------------------------------
// Hardware decode: runtime ABI discovery, get_format, surface download.
// See the module docs for why discovery is shaped this way.
// ---------------------------------------------------------------------------

/// Discovered `AVCodecContext` slots for hw wiring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CtxSlots {
    /// Offset of the `get_format` function pointer.
    pub get_format: usize,
    /// Offset of the `hw_device_ctx` `AVBufferRef*`.
    pub hw_device_ctx: usize,
}

/// Pure slot discovery over a context image, so it is unit-testable
/// against fake ABI buffers. `read_qword(offset)` reads one pointer
/// slot; `options` is the `(name, offset)` list from `av_opt_next`;
/// `default_get_format` is the sentinel address.
///
/// Fails closed (`None`) unless every anchor checks out: the
/// `pixel_format`/`hwaccel_flags`/`extra_hw_frames` options exist
/// (proves the `AVOption` layout we read), `hwaccel_flags` is
/// pointer-aligned with a null slot before it, and exactly one slot
/// below it holds the default `get_format` pointer.
pub fn discover_slots(
    read_qword: impl Fn(usize) -> usize,
    options: &[(String, i32)],
    default_get_format: usize,
) -> Option<CtxSlots> {
    let option = |name: &str| {
        options
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, offset)| *offset)
    };
    let pixel_format = option("pixel_format")?;
    let hwaccel_flags = option("hwaccel_flags")?;
    let extra_hw_frames = option("extra_hw_frames")?;
    if pixel_format < 0 || pixel_format % 4 != 0 {
        return None;
    }
    if hwaccel_flags < 16 || hwaccel_flags % 8 != 0 || extra_hw_frames <= hwaccel_flags {
        return None;
    }
    let hw_device_ctx = (hwaccel_flags - 8) as usize;
    if read_qword(hw_device_ctx) != 0 {
        return None; // slot occupied: not the field we think it is
    }
    let mut get_format = None;
    let mut offset = 0usize;
    while offset < hwaccel_flags as usize {
        if read_qword(offset) == default_get_format {
            if get_format.is_some() {
                return None; // ambiguous sentinel: refuse to guess
            }
            get_format = Some(offset);
        }
        offset += 8;
    }
    Some(CtxSlots {
        get_format: get_format?,
        hw_device_ctx,
    })
}

/// Surface pixel-format names: formats that live on the GPU and must
/// never be chosen as the "software" fallback in `get_format`.
const HW_SURFACE_FORMATS: &[&str] = &[
    "vaapi",
    "vulkan",
    "d3d11",
    "d3d12",
    "dxva2_vld",
    "cuda",
    "vdpau",
    "qsv",
    "drm_prime",
    "opencl",
    "videotoolbox_vld",
    "mediacodec",
    "mmal",
];

/// What `get_format` decided for one offered list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatChoice {
    /// The hw surface format was offered and chosen.
    Hw,
    /// Hw format absent; a CPU format was chosen. `ten_bit` is the
    /// depth hint from the offered CPU formats (`yuv420p10le` &c).
    Software {
        /// Stream is (at least) 10-bit per the offered CPU formats.
        ten_bit: bool,
    },
    /// Nothing choosable was offered.
    None,
}

/// Pure `get_format` decision over `(raw, name)` offered formats.
/// Chooses the hw surface when present; otherwise the first CPU
/// format (never another vendor's surface, which would fail init
/// without its device and loop).
pub fn choose_format(offered: &[(i32, String)], hw_pix_fmt: i32) -> (i32, FormatChoice) {
    let ten_bit = offered.iter().any(|(_, name)| {
        !HW_SURFACE_FORMATS.contains(&name.as_str())
            && (name.contains("10") || name.contains("12") || name.contains("16"))
    });
    if offered.iter().any(|(raw, _)| *raw == hw_pix_fmt) {
        return (hw_pix_fmt, FormatChoice::Hw);
    }
    for (raw, name) in offered {
        if !HW_SURFACE_FORMATS.contains(&name.as_str()) {
            return (*raw, FormatChoice::Software { ten_bit });
        }
    }
    (-1, FormatChoice::None) // AV_PIX_FMT_NONE
}

/// What to do with a downloaded CPU frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAction {
    /// Native download format maps to telaneutra-video at full depth.
    Accept,
    /// Retry the transfer with this format preset on the destination.
    RetryPreset(&'static str),
}

/// Pure download-format policy. Native VAAPI/Vulkan downloads are
/// NV12 (8-bit) or P010 (10-bit); anything else, or an 8-bit result
/// for a 10-bit stream (silent depth loss), retries once with the
/// depth-appropriate format preset.
pub fn download_action(native_name: &str, ten_bit: bool) -> DownloadAction {
    match (native_name, ten_bit) {
        ("p010le" | "yuv420p10le", _) => DownloadAction::Accept,
        ("nv12" | "yuv420p", false) => DownloadAction::Accept,
        (_, true) => DownloadAction::RetryPreset("p010le"),
        (_, false) => DownloadAction::RetryPreset("nv12"),
    }
}

/// Mutable state the `get_format` callback records for one context.
#[derive(Debug)]
pub struct HwChoiceState {
    hw_pix_fmt: i32,
    pix_fmt_name: PixFmtNameFn,
    /// The hw format was offered at least once.
    pub offered_hw: bool,
    /// The hw format was chosen at least once.
    pub chose_hw: bool,
    /// A CPU format was chosen because hw was absent: FFmpeg removed
    /// it after a failed hwaccel init, or never offered it.
    pub chose_software: bool,
    /// Depth hint from offered CPU formats.
    pub ten_bit: bool,
    /// `get_format` invocations.
    pub calls: u64,
}

/// Shared handle to one context's [`HwChoiceState`].
pub type SharedHwChoice = Arc<std::sync::Mutex<HwChoiceState>>;

fn choice_registry() -> &'static std::sync::Mutex<std::collections::HashMap<usize, SharedHwChoice>>
{
    static REGISTRY: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<usize, SharedHwChoice>>,
    > = std::sync::OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The `get_format` callback installed in hw contexts. Looks the
/// context up in the registry (the callback receives no user data),
/// records the decision, and never panics across the C boundary.
unsafe extern "C" fn hw_get_format(ctx: *mut c_void, fmts: *const c_int) -> c_int {
    if ctx.is_null() || fmts.is_null() {
        return -1;
    }
    let choice = lock(choice_registry()).get(&(ctx as usize)).cloned();
    let Some(choice) = choice else {
        return -1;
    };
    let mut state = lock(&choice);
    state.calls += 1;
    let mut offered = Vec::new();
    for i in 0..64 {
        // SAFETY: FFmpeg passes a -1-terminated format list; the scan
        // is bounded regardless.
        let raw = unsafe { *fmts.add(i) };
        if raw == -1 {
            break;
        }
        // SAFETY: static name or null for any format value.
        let name = unsafe { cstr_to_string((state.pix_fmt_name)(raw)) };
        offered.push((raw, name));
    }
    if offered.iter().any(|(raw, _)| *raw == state.hw_pix_fmt) {
        state.offered_hw = true;
    }
    let (picked, decision) = choose_format(&offered, state.hw_pix_fmt);
    match decision {
        FormatChoice::Hw => state.chose_hw = true,
        FormatChoice::Software { ten_bit } => {
            state.chose_software = true;
            state.ten_bit = ten_bit;
        }
        FormatChoice::None => {}
    }
    if state.chose_hw {
        // Depth hint also matters on the hw path (download policy);
        // derive it from any CPU format offered alongside.
        let (_, probe) = choose_format(
            &offered
                .iter()
                .filter(|(raw, _)| *raw != state.hw_pix_fmt)
                .cloned()
                .collect::<Vec<_>>(),
            i32::MIN,
        );
        if let FormatChoice::Software { ten_bit } = probe {
            state.ten_bit = ten_bit;
        }
    }
    picked
}

/// A live hw session attached to an opened context: our device
/// reference (the context holds its own) plus the callback state.
pub struct HwSession {
    device: *mut c_void,
    /// Callback-recorded format decisions.
    pub choice: SharedHwChoice,
    /// Surface format name (`vaapi`, `vulkan`, ...).
    pub surface_format: String,
}

/// Why opening a hw context failed, before mapping to public errors.
#[derive(Debug)]
pub enum HwOpenError {
    /// Discovery/symbol/config problem: hw cannot be wired here.
    Unsupported(String),
    /// `av_hwdevice_ctx_create` failed (no GPU/driver/session).
    Device {
        /// FFmpeg error code.
        code: i32,
        /// `av_strerror` text.
        message: String,
    },
    /// `avcodec_open2` failed with the device installed.
    Open {
        /// FFmpeg error code.
        code: i32,
        /// `av_strerror` text.
        message: String,
    },
}

impl Loaded {
    /// Raw `AVPixelFormat` for a name (`vaapi`, `nv12`, ...), if the
    /// symbol and the format exist.
    pub fn pix_fmt_from_name(&self, name: &str) -> Option<i32> {
        let get = self.av_get_pix_fmt?;
        let cname = std::ffi::CString::new(name).ok()?;
        // SAFETY: cname is NUL-terminated; -1 means unknown.
        let raw = unsafe { get(cname.as_ptr()) };
        (raw >= 0).then_some(raw)
    }

    /// Enumerate `(name, offset)` AVOptions of a context. Bounded;
    /// empty when `av_opt_next` is absent.
    fn context_options(&self, ctx: *const c_void) -> Vec<(String, i32)> {
        let Some(opt_next) = self.av_opt_next else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut prev: *const c_void = std::ptr::null();
        for _ in 0..1024 {
            // SAFETY: ctx is a live AVCodecContext (an AVClass object);
            // prev is the previous AVOption or null, per av_opt_next.
            // AVOption layout: name at 0, offset at 16 (stable public
            // struct in libavutil/opt.h across the supported range).
            let opt = unsafe { opt_next(ctx, prev) };
            if opt.is_null() {
                break;
            }
            // SAFETY: per the layout above; name is a static string.
            let (name, offset) = unsafe {
                (
                    cstr_to_string(read_ptr(opt, 0).cast::<c_char>()),
                    read_i32(opt, 16),
                )
            };
            if name.is_empty() {
                break;
            }
            out.push((name, offset));
            prev = opt;
        }
        out
    }

    /// Open a decoder context with a hw device installed and the
    /// recording `get_format` callback choosing `surface_format`.
    /// On failure everything allocated here is released.
    pub fn open_context_hw(
        &self,
        decoder: *const c_void,
        extradata: Option<&[u8]>,
        accel: HwAccel,
        surface_format: &str,
        device_name: Option<&str>,
    ) -> Result<(*mut c_void, HwSession), HwOpenError> {
        let (Some(default_get_format), Some(buffer_ref)) =
            (self.default_get_format, self.av_buffer_ref)
        else {
            return Err(HwOpenError::Unsupported(
                "avcodec_default_get_format/av_buffer_ref absent".into(),
            ));
        };
        if self.av_hwframe_transfer_data.is_none() {
            return Err(HwOpenError::Unsupported(
                "av_hwframe_transfer_data absent".into(),
            ));
        }
        let Some(hw_pix_fmt) = self.pix_fmt_from_name(surface_format) else {
            return Err(HwOpenError::Unsupported(format!(
                "surface format {surface_format} unknown to this build"
            )));
        };
        // SAFETY: decoder is a static AVCodec; every allocation below
        // is checked and released on the error paths.
        unsafe {
            let ctx = (self.avcodec_alloc_context3)(decoder);
            if ctx.is_null() {
                return Err(HwOpenError::Open {
                    code: 0,
                    message: "avcodec_alloc_context3 returned null".into(),
                });
            }
            let cleanup = |loaded: &Loaded, ctx: *mut c_void, device: *mut c_void| {
                lock(choice_registry()).remove(&(ctx as usize));
                let mut ctx = ctx;
                loaded.free_context(&mut ctx);
                if !device.is_null() {
                    let mut device = device;
                    (loaded.av_buffer_unref)(&mut device);
                }
            };

            let options = self.context_options(ctx);
            let slots = discover_slots(
                |offset| read_ptr(ctx, offset) as usize,
                &options,
                default_get_format,
            );
            let Some(slots) = slots else {
                cleanup(self, ctx, std::ptr::null_mut());
                return Err(HwOpenError::Unsupported(
                    "AVCodecContext hw slot discovery failed closed".into(),
                ));
            };

            let mut device: *mut c_void = std::ptr::null_mut();
            // Explicit device string (e.g. an integrated GPU's
            // VAAPI render node) or null for FFmpeg's default.
            // Only the named device is opened by the hwcontext.
            let cname = device_name.and_then(|name| std::ffi::CString::new(name).ok());
            let rc = (self.av_hwdevice_ctx_create)(
                &mut device,
                accel.device_type(),
                cname
                    .as_ref()
                    .map_or(std::ptr::null(), |name| name.as_ptr()),
                std::ptr::null_mut(),
                0,
            );
            if rc < 0 || device.is_null() {
                cleanup(self, ctx, std::ptr::null_mut());
                return Err(HwOpenError::Device {
                    code: rc,
                    message: self.error_message(rc),
                });
            }

            let choice: SharedHwChoice = Arc::new(std::sync::Mutex::new(HwChoiceState {
                hw_pix_fmt,
                pix_fmt_name: self.av_get_pix_fmt_name,
                offered_hw: false,
                chose_hw: false,
                chose_software: false,
                ten_bit: false,
                calls: 0,
            }));
            lock(choice_registry()).insert(ctx as usize, choice.clone());
            // The context takes its own reference; ours lives in the
            // session until close_hw_session.
            write_ptr(ctx, slots.hw_device_ctx, buffer_ref(device));
            write_ptr(ctx, slots.get_format, hw_get_format as *mut c_void);

            if let Some(extra) = extradata
                && let Err((code, message)) = self.install_extradata(ctx, extra)
            {
                cleanup(self, ctx, device);
                return Err(HwOpenError::Open { code, message });
            }
            let rc = (self.avcodec_open2)(ctx, decoder, std::ptr::null_mut());
            if rc < 0 {
                let message = self.error_message(rc);
                cleanup(self, ctx, device);
                return Err(HwOpenError::Open { code: rc, message });
            }
            Ok((
                ctx,
                HwSession {
                    device,
                    choice,
                    surface_format: surface_format.to_string(),
                },
            ))
        }
    }

    /// Release a hw session after its context has been freed:
    /// unregister the callback state, drop our device reference.
    pub fn close_hw_session(&self, ctx: *mut c_void, session: HwSession) {
        lock(choice_registry()).remove(&(ctx as usize));
        if !session.device.is_null() {
            let mut device = session.device;
            // SAFETY: device is our live AVBufferRef from open.
            unsafe { (self.av_buffer_unref)(&mut device) };
        }
    }

    /// Download a GPU surface frame into a CPU frame. With no preset
    /// on `dst` the native format (NV12/P010) is produced; preset
    /// `dst` format/width/height first to force a format.
    pub fn transfer_to_software(&self, dst: *mut c_void, src: *const c_void) -> Result<(), i32> {
        let Some(transfer) = self.av_hwframe_transfer_data else {
            return Err(0);
        };
        // SAFETY: both are live AVFrames; dst is unref'ed/preset by
        // the caller, src holds a hw surface.
        let rc = unsafe { transfer(dst, src, 0) };
        if rc < 0 { Err(rc) } else { Ok(()) }
    }

    /// Preset a destination frame's format and geometry before a
    /// forced-format transfer (stable AVFrame prefix fields).
    pub fn preset_frame(&self, frame: *mut c_void, format: i32, width: i32, height: i32) {
        // SAFETY: frame is a live, unref'ed AVFrame.
        unsafe {
            write_i32(frame, frame_off::FORMAT, format);
            write_i32(frame, frame_off::WIDTH, width);
            write_i32(frame, frame_off::HEIGHT, height);
        }
    }
}

/// Borrowed packet fields for [`Loaded::send_packet`].
#[derive(Clone, Copy)]
pub struct PacketData<'a> {
    pub data: &'a [u8],
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub duration: Option<i64>,
    pub keyframe: bool,
}

/// Snapshot of a decoded `AVFrame`'s stable prefix. Plane pointers are
/// borrowed from the frame and valid until it is unref'ed.
pub struct RawFrame {
    pub width: i32,
    pub height: i32,
    pub format: i32,
    pub pts: i64,
    pub data: [*const u8; 8],
    pub linesize: [i32; 8],
}

/// SAFETY: `frame` is a live AVFrame holding a decoded picture.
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
            width: read_i32(frame, frame_off::WIDTH),
            height: read_i32(frame, frame_off::HEIGHT),
            format: read_i32(frame, frame_off::FORMAT),
            pts: read_i64(frame, frame_off::PTS),
            data,
            linesize,
        }
    }
}

/// SAFETY: `base + offset` must be a valid, aligned `i64` field.
unsafe fn read_i64(base: *const c_void, offset: usize) -> i64 {
    // SAFETY: per caller contract.
    unsafe { base.cast::<u8>().add(offset).cast::<i64>().read_unaligned() }
}

/// SAFETY: `base + offset` must be a valid, aligned `i32` field.
unsafe fn read_i32(base: *const c_void, offset: usize) -> i32 {
    // SAFETY: per caller contract.
    unsafe { base.cast::<u8>().add(offset).cast::<i32>().read_unaligned() }
}

/// SAFETY: `base + offset` must be a valid pointer field.
unsafe fn read_ptr(base: *const c_void, offset: usize) -> *const c_void {
    // SAFETY: per caller contract.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<*const c_void>()
            .read_unaligned()
    }
}

/// SAFETY: `base + offset` must be a valid, aligned `i64` field.
unsafe fn write_i64(base: *mut c_void, offset: usize, value: i64) {
    // SAFETY: per caller contract.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<i64>()
            .write_unaligned(value)
    }
}

/// SAFETY: `base + offset` must be a valid, aligned `i32` field.
unsafe fn write_i32(base: *mut c_void, offset: usize, value: i32) {
    // SAFETY: per caller contract.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<i32>()
            .write_unaligned(value)
    }
}

/// SAFETY: `base + offset` must be a valid pointer field.
unsafe fn write_ptr(base: *mut c_void, offset: usize, value: *mut c_void) {
    // SAFETY: per caller contract.
    unsafe {
        base.cast::<u8>()
            .add(offset)
            .cast::<*mut c_void>()
            .write_unaligned(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Vec<(String, i32)> {
        // Shape of libavcodec 63 (verified against the real library):
        // pixel_format 136, hwaccel_flags 568, extra_hw_frames 572.
        vec![
            ("pixel_format".into(), 136),
            ("hwaccel_flags".into(), 568),
            ("extra_hw_frames".into(), 572),
        ]
    }

    fn fake_ctx(slots: &[(usize, usize)]) -> Vec<u8> {
        let mut buf = vec![0u8; 1024];
        for (offset, value) in slots {
            buf[*offset..*offset + 8].copy_from_slice(&value.to_ne_bytes());
        }
        buf
    }

    fn discover(buf: &[u8], options: &[(String, i32)], sentinel: usize) -> Option<CtxSlots> {
        discover_slots(
            |offset| usize::from_ne_bytes(buf[offset..offset + 8].try_into().unwrap()),
            options,
            sentinel,
        )
    }

    #[test]
    fn discovery_finds_slots_like_avcodec_63() {
        let buf = fake_ctx(&[(192, 0xdead_beef)]);
        assert_eq!(
            discover(&buf, &options(), 0xdead_beef),
            Some(CtxSlots {
                get_format: 192,
                hw_device_ctx: 560,
            })
        );
    }

    #[test]
    fn discovery_fails_closed() {
        // No sentinel.
        assert_eq!(discover(&fake_ctx(&[]), &options(), 0xdead), None);
        // Ambiguous sentinel.
        let buf = fake_ctx(&[(152, 0xdead), (192, 0xdead)]);
        assert_eq!(discover(&buf, &options(), 0xdead), None);
        // Device slot occupied.
        let buf = fake_ctx(&[(192, 0xdead), (560, 0x1234)]);
        assert_eq!(discover(&buf, &options(), 0xdead), None);
        // Missing anchor option.
        let buf = fake_ctx(&[(192, 0xdead)]);
        assert_eq!(discover(&buf, &options()[..2], 0xdead), None);
        // Misaligned hwaccel_flags.
        let mut opts = options();
        opts[1].1 = 570;
        assert_eq!(discover(&buf, &opts, 0xdead), None);
    }

    #[test]
    fn choose_format_prefers_hw_then_cpu_never_other_surface() {
        let offered = vec![
            (10, "vdpau".to_string()),
            (11, "vaapi".to_string()),
            (12, "yuv420p".to_string()),
        ];
        assert_eq!(choose_format(&offered, 11), (11, FormatChoice::Hw));
        // Hw removed after failed init: CPU, not vdpau.
        let offered = vec![(10, "vdpau".to_string()), (12, "yuv420p10le".to_string())];
        assert_eq!(
            choose_format(&offered, 11),
            (12, FormatChoice::Software { ten_bit: true })
        );
        let offered = vec![(10, "vdpau".to_string())];
        assert_eq!(choose_format(&offered, 11), (-1, FormatChoice::None));
    }

    #[test]
    fn download_policy_preserves_depth() {
        assert_eq!(download_action("nv12", false), DownloadAction::Accept);
        assert_eq!(download_action("p010le", true), DownloadAction::Accept);
        assert_eq!(
            download_action("nv12", true),
            DownloadAction::RetryPreset("p010le")
        );
        assert_eq!(
            download_action("bgra", false),
            DownloadAction::RetryPreset("nv12")
        );
    }
}
