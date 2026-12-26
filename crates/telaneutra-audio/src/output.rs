//! Audio output backends behind one trait, loaded dynamically.
//!
//! Nothing links against ALSA or PipeWire: libraries are dlopen'ed
//! at runtime via `libloading` (the only dependency besides
//! telaneutra-video), so the crate builds and tests on a machine with no
//! audio stack at all, and a missing library or device is a typed
//! [`AudioError::OutputUnavailable`], never a loader failure.
//!
//! Declared, not faked (the telaneutra-decode hwaccel rule):
//! * **ALSA** is wired: `snd_pcm_open`/`set_params`/`writei` with
//!   float or S16 fallback, delay-based latency, xrun recovery.
//! * **PipeWire** is probed by dlopen (`pw_get_library_version`);
//!   stream wiring (thread loop + SPA format negotiation) is not
//!   landed yet, so opening it fails typed instead of pretending.
//!   On most desktops the ALSA `default` device already routes
//!   through PipeWire's ALSA plugin.
//! * **WASAPI** is declared for Windows; opening it fails typed
//!   until the COM wiring lands (and on non-Windows, always).
//! * **Passthrough** (AC-3/E-AC-3/DTS/TrueHD bitstream to a
//!   receiver) is declared in the trait via
//!   [`AudioOutput::passthrough_support`]; no backend declares it
//!   yet, and [`AudioOutput::write_passthrough`] fails typed so a
//!   caller can fall back to decoding PCM. It is never silently
//!   decoded or dropped.

use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
use std::sync::Arc;

use libloading::Library;

use crate::error::AudioError;
use crate::format::StreamFormat;

/// An output backend this crate knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Backend {
    /// ALSA (Linux), wired via dlopen'ed `libasound`.
    Alsa,
    /// PipeWire (Linux), probed via dlopen'ed `libpipewire-0.3`;
    /// stream wiring pending.
    PipeWire,
    /// WASAPI (Windows), declared; COM wiring pending.
    Wasapi,
    /// Discarding sink with frame accounting. Headless runs, tests,
    /// and the clock proof use it; it is a real sink, not a mock of
    /// one (frames are counted, latency is zero, writes never block).
    Null,
}

impl Backend {
    /// Every backend, for probing/listing.
    pub const ALL: [Self; 4] = [Self::Alsa, Self::PipeWire, Self::Wasapi, Self::Null];

    /// Short display name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Alsa => "ALSA",
            Self::PipeWire => "PipeWire",
            Self::Wasapi => "WASAPI",
            Self::Null => "null",
        }
    }
}

/// Bitstream formats passthrough could carry to a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PassthroughFormat {
    /// Dolby Digital (AC-3).
    Ac3,
    /// Dolby Digital Plus (E-AC-3).
    Eac3,
    /// DTS core.
    Dts,
    /// DTS-HD Master Audio.
    DtsHd,
    /// Dolby TrueHD.
    TrueHd,
}

impl PassthroughFormat {
    /// Short display name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ac3 => "AC-3",
            Self::Eac3 => "E-AC-3",
            Self::Dts => "DTS",
            Self::DtsHd => "DTS-HD",
            Self::TrueHd => "TrueHD",
        }
    }
}

/// What a backend declares about bitstream passthrough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughSupport {
    /// Not declared: decode to PCM. This is every backend today.
    Unsupported,
    /// Declared for these formats (IEC 61937 framing over the
    /// device). No backend returns this yet.
    Declared(&'static [PassthroughFormat]),
}

impl PassthroughSupport {
    /// Whether `format` is declared.
    pub fn declares(self, format: PassthroughFormat) -> bool {
        match self {
            Self::Unsupported => false,
            Self::Declared(formats) => formats.contains(&format),
        }
    }
}

/// Parameters for opening an output.
#[derive(Debug, Clone)]
pub struct OutputConfig {
    /// PCM format the pipeline will write.
    pub format: StreamFormat,
    /// Device name (`default`, `hw:0`, ... for ALSA). `None` picks
    /// the backend default.
    pub device: Option<String>,
    /// Period size in frames: the chunk the device consumes at a
    /// time. Drives ALSA latency; smaller is lower latency and more
    /// wakeups. Clamped to a sane range at open.
    pub period_frames: usize,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            format: StreamFormat::stereo_48k(),
            device: None,
            period_frames: 1024,
        }
    }
}

/// One opened audio output. Writes are interleaved `f32` in the
/// format reported by [`AudioOutput::format`].
pub trait AudioOutput: Send {
    /// Backend this output belongs to.
    fn backend(&self) -> Backend;

    /// PCM format writes must use.
    fn format(&self) -> StreamFormat;

    /// Write interleaved frames. Returns frames accepted. ALSA in
    /// blocking mode waits for device space; the null sink never
    /// blocks. Partial acceptance is reported, not hidden.
    fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError>;

    /// Frames queued in the device but not yet rendered. The master
    /// clock subtracts this from frames written to get the rendered
    /// position.
    fn latency_frames(&self) -> u64;

    /// Total frames accepted since open.
    fn written_frames(&self) -> u64;

    /// What this backend declares about passthrough.
    fn passthrough_support(&self) -> PassthroughSupport {
        PassthroughSupport::Unsupported
    }

    /// Write one compressed passthrough frame (IEC 61937). Fails
    /// typed while no backend declares passthrough, so the caller
    /// falls back to PCM decode explicitly.
    fn write_passthrough(
        &mut self,
        format: PassthroughFormat,
        _frame: &[u8],
    ) -> Result<usize, AudioError> {
        Err(AudioError::PassthroughUnsupported {
            backend: self.backend(),
            format,
        })
    }

    /// Wait until queued frames have rendered (end of stream).
    fn drain(&mut self) -> Result<(), AudioError> {
        Ok(())
    }
}

/// Boxed outputs are outputs, so `open_output`'s return value can
/// drive a pipeline directly.
impl AudioOutput for Box<dyn AudioOutput> {
    fn backend(&self) -> Backend {
        (**self).backend()
    }

    fn format(&self) -> StreamFormat {
        (**self).format()
    }

    fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        (**self).write(samples)
    }

    fn latency_frames(&self) -> u64 {
        (**self).latency_frames()
    }

    fn written_frames(&self) -> u64 {
        (**self).written_frames()
    }

    fn passthrough_support(&self) -> PassthroughSupport {
        (**self).passthrough_support()
    }

    fn write_passthrough(
        &mut self,
        format: PassthroughFormat,
        frame: &[u8],
    ) -> Result<usize, AudioError> {
        (**self).write_passthrough(format, frame)
    }

    fn drain(&mut self) -> Result<(), AudioError> {
        (**self).drain()
    }
}

/// What probing a backend found, without opening a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendProbe {
    /// Backend probed.
    pub backend: Backend,
    /// Whether the backend's library/platform is present. A present
    /// library does not guarantee a usable device; opening decides.
    pub present: bool,
    /// Human-readable detail (library version, or why absent).
    pub detail: String,
    /// Passthrough declaration for this backend.
    pub passthrough: PassthroughSupport,
}

/// Probe a backend's presence without opening a device.
pub fn probe_backend(backend: Backend) -> BackendProbe {
    let (present, detail) = match backend {
        Backend::Null => (true, "discarding sink, always available".to_string()),
        Backend::Alsa => match alsa::probe() {
            Ok(version) => (true, format!("libasound {version}")),
            Err(error) => (false, error.to_string()),
        },
        Backend::PipeWire => match pipewire::probe() {
            Ok(version) => (
                true,
                format!("libpipewire {version}; stream wiring pending, ALSA routes via PipeWire"),
            ),
            Err(error) => (false, error.to_string()),
        },
        Backend::Wasapi => {
            if cfg!(target_os = "windows") {
                (true, "WASAPI declared; COM wiring pending".to_string())
            } else {
                (false, "WASAPI is Windows-only".to_string())
            }
        }
    };
    BackendProbe {
        backend,
        present,
        detail,
        passthrough: PassthroughSupport::Unsupported,
    }
}

/// Open an output on `backend`. Unwired or absent backends fail with
/// [`AudioError::OutputUnavailable`] naming the reason.
pub fn open_output(
    backend: Backend,
    config: OutputConfig,
) -> Result<Box<dyn AudioOutput>, AudioError> {
    match backend {
        Backend::Null => Ok(Box::new(NullOutput::new(config.format))),
        Backend::Alsa => Ok(Box::new(alsa::AlsaOutput::open(&config)?)),
        Backend::PipeWire => {
            // Probe first so the error distinguishes "no library"
            // from "library present, wiring pending".
            let version = pipewire::probe()?;
            Err(AudioError::OutputUnavailable {
                backend,
                message: format!(
                    "libpipewire {version} present but stream wiring is not landed yet; \
                     use ALSA (routes through PipeWire on most desktops)"
                ),
            })
        }
        Backend::Wasapi => Err(AudioError::OutputUnavailable {
            backend,
            message: if cfg!(target_os = "windows") {
                "WASAPI COM wiring is not landed yet".to_string()
            } else {
                "WASAPI is Windows-only".to_string()
            },
        }),
    }
}

/// Discarding sink with exact frame accounting. In capturing mode it
/// also keeps every sample, which is how the tone proof inspects
/// what the pipeline produced end to end.
#[derive(Debug, Clone)]
pub struct NullOutput {
    format: StreamFormat,
    written: u64,
    captured: Option<Vec<f32>>,
}

impl NullOutput {
    /// Discarding sink for `format`.
    pub fn new(format: StreamFormat) -> Self {
        Self {
            format,
            written: 0,
            captured: None,
        }
    }

    /// Sink that keeps all samples for later inspection.
    pub fn capturing(format: StreamFormat) -> Self {
        Self {
            format,
            written: 0,
            captured: Some(Vec::new()),
        }
    }

    /// Captured samples, when built with [`NullOutput::capturing`].
    pub fn captured(&self) -> Option<&[f32]> {
        self.captured.as_deref()
    }
}

impl AudioOutput for NullOutput {
    fn backend(&self) -> Backend {
        Backend::Null
    }

    fn format(&self) -> StreamFormat {
        self.format
    }

    fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        let frames = samples.len() / self.format.samples_per_frame();
        self.written += frames as u64;
        if let Some(captured) = &mut self.captured {
            captured.extend_from_slice(&samples[..frames * self.format.samples_per_frame()]);
        }
        Ok(frames)
    }

    fn latency_frames(&self) -> u64 {
        0
    }

    fn written_frames(&self) -> u64 {
        self.written
    }
}

/// dlopen helper shared by the backends: try sonames in order,
/// typed error listing every attempt.
fn load_library(library: &'static str, candidates: &[&str]) -> Result<Library, AudioError> {
    let mut tried = Vec::new();
    for name in candidates {
        tried.push((*name).to_string());
        // SAFETY: loading a shared library runs its initializers;
        // that is the documented purpose here and the names are
        // fixed system sonames.
        if let Ok(lib) = unsafe { Library::new(name) } {
            return Ok(lib);
        }
    }
    Err(AudioError::LibraryNotFound { library, tried })
}

macro_rules! sym {
    ($lib:expr, $library:literal, $name:literal, $ty:ty) => {{
        // SAFETY: the symbol name and signature are the library's
        // public ABI; the pointer is copied out and the Library
        // outlives it inside the owning struct.
        let symbol = unsafe { $lib.get::<$ty>($name.as_bytes()) }.map_err(|_| {
            AudioError::MissingSymbol {
                library: $library,
                symbol: $name,
            }
        })?;
        *symbol
    }};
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

pub use alsa::AlsaOutput;

mod alsa {
    use super::*;

    // snd_pcm_format_t / snd_pcm_access_t / snd_pcm_stream_t values
    // from alsa-lib's pcm.h; append-only enums, stable ABI.
    const FORMAT_S16_LE: c_int = 2;
    const FORMAT_FLOAT_LE: c_int = 14;
    const ACCESS_RW_INTERLEAVED: c_int = 3;
    const STREAM_PLAYBACK: c_int = 0;
    const EPIPE: i32 = 32;
    const ESTRPIPE: i32 = 86;

    type VersionFn = unsafe extern "C" fn() -> *const c_char;
    type OpenFn = unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int, c_int) -> c_int;
    type SetParamsFn =
        unsafe extern "C" fn(*mut c_void, c_int, c_int, c_ulong, c_ulong, c_int, c_ulong) -> c_int;
    type WriteiFn = unsafe extern "C" fn(*mut c_void, *const c_void, c_ulong) -> isize;
    type DelayFn = unsafe extern "C" fn(*mut c_void, *mut isize) -> c_int;
    type PcmFn = unsafe extern "C" fn(*mut c_void) -> c_int;
    type RecoverFn = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int;
    type StrerrorFn = unsafe extern "C" fn(c_int) -> *const c_char;

    struct Loaded {
        _lib: Library,
        open: OpenFn,
        set_params: SetParamsFn,
        writei: WriteiFn,
        delay: DelayFn,
        prepare: PcmFn,
        drain: PcmFn,
        close: PcmFn,
        recover: RecoverFn,
        strerror: StrerrorFn,
    }

    fn load() -> Result<(Arc<Loaded>, String), AudioError> {
        let lib = load_library("libasound", &["libasound.so.2", "libasound.so"])?;
        let version_fn: VersionFn = sym!(lib, "libasound", "snd_asoundlib_version", VersionFn);
        // SAFETY: pure getter returning a static string.
        let version = unsafe { cstr_to_string(version_fn()) };
        let loaded = Loaded {
            open: sym!(lib, "libasound", "snd_pcm_open", OpenFn),
            set_params: sym!(lib, "libasound", "snd_pcm_set_params", SetParamsFn),
            writei: sym!(lib, "libasound", "snd_pcm_writei", WriteiFn),
            delay: sym!(lib, "libasound", "snd_pcm_delay", DelayFn),
            prepare: sym!(lib, "libasound", "snd_pcm_prepare", PcmFn),
            drain: sym!(lib, "libasound", "snd_pcm_drain", PcmFn),
            close: sym!(lib, "libasound", "snd_pcm_close", PcmFn),
            recover: sym!(lib, "libasound", "snd_pcm_recover", RecoverFn),
            strerror: sym!(lib, "libasound", "snd_strerror", StrerrorFn),
            _lib: lib,
        };
        Ok((Arc::new(loaded), version))
    }

    /// Library version string, or a typed error when libasound is
    /// absent. Does not open a device.
    pub fn probe() -> Result<String, AudioError> {
        Ok(load()?.1)
    }

    impl Loaded {
        fn error_text(&self, code: c_int) -> String {
            // SAFETY: snd_strerror returns a static string for any
            // error code.
            unsafe { cstr_to_string((self.strerror)(code)) }
        }
    }

    /// Which sample format the device accepted.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DeviceFormat {
        Float,
        S16,
    }

    /// Open ALSA playback device.
    pub struct AlsaOutput {
        loaded: Arc<Loaded>,
        pcm: *mut c_void,
        format: StreamFormat,
        device_format: DeviceFormat,
        written: u64,
        xruns: u64,
        scratch: Vec<i16>,
    }

    // SAFETY: the PCM handle is owned exclusively by this struct and
    // only touched through &mut methods (latency query is a read the
    // ALSA docs allow from another thread, but we keep it &self on
    // the same owner in practice); moving it moves that ownership.
    unsafe impl Send for AlsaOutput {}

    impl AlsaOutput {
        /// Open the ALSA device named in `config` (default
        /// `default`), float format with S16 fallback.
        pub fn open(config: &OutputConfig) -> Result<Self, AudioError> {
            let (loaded, _version) = load()?;
            let device_name = config.device.as_deref().unwrap_or("default");
            let cname = CString::new(device_name).map_err(|_| AudioError::OutputUnavailable {
                backend: Backend::Alsa,
                message: format!("device name {device_name:?} contains a NUL byte"),
            })?;
            let mut pcm: *mut c_void = std::ptr::null_mut();
            // SAFETY: pcm is a valid out-pointer, cname is
            // NUL-terminated; mode 0 is blocking playback.
            let rc = unsafe { (loaded.open)(&mut pcm, cname.as_ptr(), STREAM_PLAYBACK, 0) };
            if rc < 0 || pcm.is_null() {
                return Err(AudioError::OutputUnavailable {
                    backend: Backend::Alsa,
                    message: format!("opening {device_name:?} failed: {}", loaded.error_text(rc)),
                });
            }
            let period = config.period_frames.clamp(64, 65_536);
            // set_params latency is total latency in microseconds;
            // two periods is the usual double-buffered target.
            let latency_us =
                (period as u64 * 2 * 1_000_000 / config.format.sample_rate() as u64) as c_ulong;
            let mut device_format = DeviceFormat::Float;
            // SAFETY: pcm is a live handle from snd_pcm_open.
            let mut rc = unsafe {
                (loaded.set_params)(
                    pcm,
                    FORMAT_FLOAT_LE,
                    ACCESS_RW_INTERLEAVED,
                    config.format.channels() as c_ulong,
                    config.format.sample_rate() as c_ulong,
                    1, // soft resample: let ALSA adapt rate if needed
                    latency_us,
                )
            };
            if rc < 0 {
                // Device refuses float (some hardware paths do):
                // fall back to S16 and convert at write time.
                device_format = DeviceFormat::S16;
                // SAFETY: same live handle; set_params reconfigures.
                rc = unsafe {
                    (loaded.set_params)(
                        pcm,
                        FORMAT_S16_LE,
                        ACCESS_RW_INTERLEAVED,
                        config.format.channels() as c_ulong,
                        config.format.sample_rate() as c_ulong,
                        1,
                        latency_us,
                    )
                };
            }
            if rc < 0 {
                let message = loaded.error_text(rc);
                // SAFETY: closing the handle we opened, once.
                unsafe { (loaded.close)(pcm) };
                return Err(AudioError::OutputFailed {
                    backend: Backend::Alsa,
                    code: rc,
                    message: format!("configuring {device_name:?} failed: {message}"),
                });
            }
            Ok(Self {
                loaded,
                pcm,
                format: config.format,
                device_format,
                written: 0,
                xruns: 0,
                scratch: Vec::new(),
            })
        }

        /// Underruns (EPIPE) recovered since open.
        pub fn xruns(&self) -> u64 {
            self.xruns
        }
    }

    impl AudioOutput for AlsaOutput {
        fn backend(&self) -> Backend {
            Backend::Alsa
        }

        fn format(&self) -> StreamFormat {
            self.format
        }

        fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
            let channels = self.format.samples_per_frame();
            let frames = samples.len() / channels;
            if frames == 0 {
                return Ok(0);
            }
            // Materialize the device-format buffer first so the
            // write loop below is format-agnostic.
            let (ptr, bytes_per_frame): (*const c_void, usize) = match self.device_format {
                DeviceFormat::Float => (samples.as_ptr().cast(), channels * 4),
                DeviceFormat::S16 => {
                    self.scratch.clear();
                    self.scratch.extend(
                        samples[..frames * channels]
                            .iter()
                            .map(|s| (s.clamp(-1.0, 1.0) * 32_767.0) as i16),
                    );
                    (self.scratch.as_ptr().cast(), channels * 2)
                }
            };
            let mut done = 0usize;
            while done < frames {
                // SAFETY: ptr + done*bytes_per_frame is inside the
                // buffer materialized above, which outlives the loop;
                // pcm is the live handle.
                let rc = unsafe {
                    (self.loaded.writei)(
                        self.pcm,
                        ptr.cast::<u8>().add(done * bytes_per_frame).cast(),
                        (frames - done) as c_ulong,
                    )
                };
                if rc >= 0 {
                    done += rc as usize;
                    continue;
                }
                let code = rc as c_int;
                if code == -EPIPE || code == -ESTRPIPE {
                    self.xruns += 1;
                    // SAFETY: recover/prepare on the live handle is
                    // the documented xrun path.
                    let recovered = unsafe { (self.loaded.recover)(self.pcm, code, 1) };
                    if recovered >= 0 {
                        continue;
                    }
                    let prepared = unsafe { (self.loaded.prepare)(self.pcm) };
                    if prepared >= 0 {
                        continue;
                    }
                    return Err(AudioError::OutputFailed {
                        backend: Backend::Alsa,
                        code,
                        message: format!(
                            "xrun recovery failed: {}",
                            self.loaded.error_text(prepared)
                        ),
                    });
                }
                return Err(AudioError::OutputFailed {
                    backend: Backend::Alsa,
                    code,
                    message: self.loaded.error_text(code),
                });
            }
            self.written += done as u64;
            Ok(done)
        }

        fn latency_frames(&self) -> u64 {
            let mut delay: isize = 0;
            // SAFETY: delay is a valid out-pointer; pcm is live.
            let rc = unsafe { (self.loaded.delay)(self.pcm, &mut delay) };
            if rc < 0 { 0 } else { delay.max(0) as u64 }
        }

        fn written_frames(&self) -> u64 {
            self.written
        }

        fn drain(&mut self) -> Result<(), AudioError> {
            // SAFETY: live handle; drain blocks until queued frames
            // have rendered.
            let rc = unsafe { (self.loaded.drain)(self.pcm) };
            if rc < 0 {
                return Err(AudioError::OutputFailed {
                    backend: Backend::Alsa,
                    code: rc,
                    message: self.loaded.error_text(rc),
                });
            }
            Ok(())
        }
    }

    impl Drop for AlsaOutput {
        fn drop(&mut self) {
            // SAFETY: handle opened in `open`, closed exactly once
            // here; the library stays loaded in `loaded` until after
            // this runs (field drop order: loaded drops last is not
            // guaranteed, but the function pointer was copied out and
            // the Arc keeps the library alive through this call
            // because `self.loaded` is still owned here).
            unsafe { (self.loaded.close)(self.pcm) };
        }
    }
}

mod pipewire {
    use super::*;

    type VersionFn = unsafe extern "C" fn() -> *const c_char;

    /// Library version string, or a typed error when libpipewire is
    /// absent. Does not connect to a daemon: presence of the library
    /// and presence of a running PipeWire are different facts, and
    /// only the first is claimed here.
    pub fn probe() -> Result<String, AudioError> {
        let lib = load_library(
            "libpipewire",
            &["libpipewire-0.3.so.0", "libpipewire-0.3.so"],
        )?;
        let version_fn: VersionFn = sym!(lib, "libpipewire", "pw_get_library_version", VersionFn);
        // SAFETY: pure getter returning a static string; the library
        // handle outlives the call.
        Ok(unsafe { cstr_to_string(version_fn()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_output_accounts_frames_and_captures() {
        let mut out = NullOutput::capturing(StreamFormat::stereo_48k());
        assert_eq!(out.write(&[0.1, 0.2, 0.3, 0.4, 0.5]).unwrap(), 2);
        assert_eq!(out.written_frames(), 2);
        assert_eq!(out.latency_frames(), 0);
        assert_eq!(out.captured().unwrap(), &[0.1, 0.2, 0.3, 0.4]);
        assert_eq!(out.passthrough_support(), PassthroughSupport::Unsupported);
    }

    #[test]
    fn passthrough_is_declared_unsupported_not_faked() {
        let mut out = open_output(Backend::Null, OutputConfig::default()).unwrap();
        let error = out
            .write_passthrough(PassthroughFormat::Eac3, &[0u8; 32])
            .unwrap_err();
        assert!(matches!(
            error,
            AudioError::PassthroughUnsupported {
                backend: Backend::Null,
                format: PassthroughFormat::Eac3
            }
        ));
    }

    #[test]
    fn unwired_backends_fail_typed() {
        for backend in [Backend::PipeWire, Backend::Wasapi] {
            match open_output(backend, OutputConfig::default()) {
                Err(AudioError::OutputUnavailable { backend: got, .. }) => {
                    assert_eq!(got, backend);
                }
                Err(AudioError::LibraryNotFound { .. }) => {
                    // PipeWire library absent on this machine is also
                    // a typed refusal, not a panic.
                    assert_eq!(backend, Backend::PipeWire);
                }
                Ok(_) => panic!("{backend:?} must fail typed, but it opened"),
                Err(other) => panic!("{backend:?} wrong error kind: {other}"),
            }
        }
    }

    #[test]
    fn probe_reports_every_backend() {
        for backend in Backend::ALL {
            let probe = probe_backend(backend);
            assert_eq!(probe.backend, backend);
            assert!(!probe.detail.is_empty());
            assert_eq!(probe.passthrough, PassthroughSupport::Unsupported);
        }
        assert!(probe_backend(Backend::Null).present);
    }

    #[test]
    fn alsa_nonexistent_device_fails_typed() {
        // Whether libasound exists or not, this must be a typed
        // error, never a panic or a fake sink. (On a machine with a
        // real device named this, the test would need revisiting;
        // the name is chosen to not exist.)
        let config = OutputConfig {
            device: Some("telaneutra-audio-nonexistent-device-xyz".to_string()),
            ..OutputConfig::default()
        };
        match open_output(Backend::Alsa, config) {
            Err(
                AudioError::OutputUnavailable { .. }
                | AudioError::LibraryNotFound { .. }
                | AudioError::OutputFailed { .. },
            ) => {}
            Err(other) => panic!("unexpected error kind: {other}"),
            Ok(_) => panic!("nonexistent ALSA device must not open"),
        }
    }
}
