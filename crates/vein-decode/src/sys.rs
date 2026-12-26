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
    let avcodec_lib = open_library(avcodec_path)?;
    load_from_libraries(avcodec_lib, avutil_lib)
}

/// Load and probe FFmpeg from the system search path.
///
/// `VEIN_AVCODEC_PATH` / `VEIN_AVUTIL_PATH` environment variables, when
/// set, pin exact files (a bundled selective LGPL build, a test
/// fixture); otherwise versioned sonames are tried newest first.
pub fn load_system() -> Result<Arc<Loaded>, DecodeError> {
    if let (Ok(codec), Ok(util)) = (
        std::env::var("VEIN_AVCODEC_PATH"),
        std::env::var("VEIN_AVUTIL_PATH"),
    ) {
        return load_from(Path::new(&codec), Path::new(&util));
    }
    let mut tried = Vec::new();
    let avutil_lib = first_loadable(&probe::avutil_candidates(), &mut tried)?;
    let avcodec_lib = first_loadable(&probe::avcodec_candidates(), &mut tried)?;
    load_from_libraries(avcodec_lib, avutil_lib)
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

fn load_from_libraries(
    avcodec_lib: Library,
    avutil_lib: Library,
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
        _avcodec_lib: avcodec_lib,
        _avutil_lib: avutil_lib,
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
    pub fn probe_hw_device(&self, accel: HwAccel) -> Result<(), DecodeError> {
        let mut device: *mut c_void = std::ptr::null_mut();
        // SAFETY: device is a valid out-pointer; null device string and
        // options select defaults, per av_hwdevice_ctx_create docs.
        let rc = unsafe {
            (self.av_hwdevice_ctx_create)(
                &mut device,
                accel.device_type(),
                std::ptr::null(),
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
