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
//! * **PipeWire** is wired via dlopen'ed `libpipewire-0.3`:
//!   thread loop + stream, SPA format params offering IEC 958
//!   passthrough first and raw PCM second, `pw_stream_get_time_n`
//!   for the device clock. No daemon is a typed refusal.
//! * **WASAPI** is wired on Windows via raw COM vtables (no
//!   `windows` crate): shared-mode PCM at the mix format, or
//!   exclusive-mode IEC 61937 passthrough when the device declares
//!   the codec; `IAudioClock` for position + QPC. On non-Windows
//!   it fails typed, always.
//! * **Passthrough** (AC-3/E-AC-3/DTS/DTS-HD/TrueHD bitstream to
//!   a receiver) is negotiated, never assumed:
//!   [`open_output_negotiated`] reports whether the device agreed
//!   to the codec on its IEC 61937 carrier or the caller is
//!   decoding to PCM, and why. It is never silently decoded or
//!   dropped.

use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
use std::sync::Arc;

use libloading::Library;

use crate::drift::DeviceClockSample;
use crate::error::AudioError;
use crate::format::StreamFormat;
use crate::negotiate::{DeviceCaps, Negotiation, NegotiationRequest, negotiate};

/// An output backend this crate knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Backend {
    /// ALSA (Linux), wired via dlopen'ed `libasound`.
    Alsa,
    /// PipeWire (Linux), wired via dlopen'ed `libpipewire-0.3`.
    PipeWire,
    /// WASAPI (Windows), wired via raw COM vtables.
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
    /// Not declared: decode to PCM.
    Unsupported,
    /// The backend can negotiate these formats with the device at
    /// open; whether this device agreed is in the [`Negotiation`]
    /// from [`open_output_negotiated`], not assumed here.
    Negotiable(&'static [PassthroughFormat]),
    /// The opened device agreed to these formats.
    Declared(&'static [PassthroughFormat]),
}

impl PassthroughSupport {
    /// Whether the opened device declared `format`.
    pub fn declares(self, format: PassthroughFormat) -> bool {
        match self {
            Self::Declared(formats) => formats.contains(&format),
            Self::Unsupported | Self::Negotiable(_) => false,
        }
    }

    /// Whether `format` can be negotiated at open on this backend.
    pub fn negotiable(self, format: PassthroughFormat) -> bool {
        match self {
            Self::Negotiable(formats) | Self::Declared(formats) => formats.contains(&format),
            Self::Unsupported => false,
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
    /// Passthrough codec to negotiate, when the stream carries
    /// one. `None` is plain PCM.
    pub passthrough: Option<PassthroughFormat>,
    /// Content sample rate of the passthrough stream (48 kHz
    /// family carrier is wired; see `crate::negotiate`).
    pub passthrough_content_rate: u32,
    /// Accept PCM decode when the device does not declare the
    /// passthrough codec. When false, opening refuses typed
    /// instead of falling back.
    pub allow_pcm_fallback: bool,
}

impl OutputConfig {
    /// The negotiation request this config describes.
    pub const fn negotiation_request(&self) -> NegotiationRequest {
        NegotiationRequest {
            pcm: self.format,
            passthrough: self.passthrough,
            content_sample_rate: self.passthrough_content_rate,
            allow_pcm_fallback: self.allow_pcm_fallback,
        }
    }
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            format: StreamFormat::stereo_48k(),
            device: None,
            period_frames: 1024,
            passthrough: None,
            passthrough_content_rate: 48_000,
            allow_pcm_fallback: true,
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

    /// The negotiation this output was opened with, when the
    /// backend negotiated (PipeWire/WASAPI/fake). `None` for
    /// backends that take the requested PCM format as-is.
    fn negotiation(&self) -> Option<&Negotiation> {
        None
    }

    /// Latest device-clock reading (rendered position + host
    /// instant + latency), when the backend can ask the device.
    /// This is the master clock's preferred input: drift comes
    /// from the device's own counter, not from write accounting.
    fn device_clock(&self) -> Option<DeviceClockSample> {
        None
    }

    /// Write one compressed passthrough frame, framed into one
    /// IEC 61937 burst by the backend. Returns carrier frames
    /// accepted (one burst). Fails typed when this output did not
    /// negotiate that codec, so the caller falls back to PCM
    /// decode explicitly.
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

    /// Discard frames queued in the device but not yet rendered
    /// (seek / track switch: the old position must not keep
    /// sounding). Frames already handed to the hardware graph may
    /// still play out — at most one device period. The default is
    /// a no-op for sinks with no queue of their own.
    fn flush(&mut self) -> Result<(), AudioError> {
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

    fn negotiation(&self) -> Option<&Negotiation> {
        (**self).negotiation()
    }

    fn device_clock(&self) -> Option<DeviceClockSample> {
        (**self).device_clock()
    }

    fn drain(&mut self) -> Result<(), AudioError> {
        (**self).drain()
    }

    fn flush(&mut self) -> Result<(), AudioError> {
        (**self).flush()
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
    let (present, detail, passthrough) = match backend {
        Backend::Null => (
            true,
            "discarding sink, always available".to_string(),
            PassthroughSupport::Unsupported,
        ),
        Backend::Alsa => match alsa::probe() {
            Ok(version) => (
                true,
                format!("libasound {version}"),
                PassthroughSupport::Unsupported,
            ),
            Err(error) => (false, error.to_string(), PassthroughSupport::Unsupported),
        },
        Backend::PipeWire => match pipewire::probe() {
            Ok(version) => (
                true,
                format!("libpipewire {version}; daemon and sink decide at open"),
                PassthroughSupport::Negotiable(&PassthroughFormat::ALL),
            ),
            Err(error) => (false, error.to_string(), PassthroughSupport::Unsupported),
        },
        Backend::Wasapi => match wasapi::probe() {
            Ok(detail) => (
                true,
                detail,
                PassthroughSupport::Negotiable(&PassthroughFormat::ALL),
            ),
            Err(error) => (false, error.to_string(), PassthroughSupport::Unsupported),
        },
    };
    BackendProbe {
        backend,
        present,
        detail,
        passthrough,
    }
}

/// An opened output plus what was actually negotiated with the
/// device. The negotiation is the contract: PCM at a possibly
/// converted format, or passthrough of a declared codec — never
/// an assumption.
pub struct NegotiatedOutput {
    /// The opened output, ready to write.
    pub output: Box<dyn AudioOutput>,
    /// What the device agreed to, and why.
    pub negotiation: Negotiation,
}

/// Open an output on `backend` and report the negotiation.
/// Absent libraries, daemons, and devices fail typed
/// ([`AudioError::OutputUnavailable`] / `LibraryNotFound`), as
/// does a required passthrough codec the device does not declare.
pub fn open_output_negotiated(
    backend: Backend,
    config: OutputConfig,
) -> Result<NegotiatedOutput, AudioError> {
    match backend {
        Backend::PipeWire => pipewire::open(&config),
        Backend::Wasapi => wasapi::open(&config),
        Backend::Null | Backend::Alsa => {
            // These backends convert/take PCM as requested and
            // declare no passthrough; negotiation still runs so a
            // required codec refuses instead of silently decoding.
            let negotiation = negotiate(&DeviceCaps::pcm_any(), config.negotiation_request())
                .map_err(|refusal| AudioError::OutputUnavailable {
                    backend,
                    message: refusal.to_string(),
                })?;
            let output: Box<dyn AudioOutput> = match backend {
                Backend::Null => Box::new(NullOutput::new(config.format)),
                _ => Box::new(alsa::AlsaOutput::open(&config)?),
            };
            Ok(NegotiatedOutput {
                output,
                negotiation,
            })
        }
    }
}

/// Open an output on `backend`, discarding the negotiation
/// report. Prefer [`open_output_negotiated`] when passthrough or
/// format conversion matters: this form cannot tell the caller
/// the device agreed to something else.
pub fn open_output(
    backend: Backend,
    config: OutputConfig,
) -> Result<Box<dyn AudioOutput>, AudioError> {
    Ok(open_output_negotiated(backend, config)?.output)
}

/// Backends to try, in order, on this platform: PipeWire then
/// ALSA on Linux (the session server first, the raw device as
/// fallback), WASAPI on Windows, none elsewhere — an empty list
/// is the typed "no output on this platform" answer, not a
/// silent sink.
pub const fn preferred_backends() -> &'static [Backend] {
    #[cfg(target_os = "linux")]
    {
        &[Backend::PipeWire, Backend::Alsa]
    }
    #[cfg(target_os = "windows")]
    {
        &[Backend::Wasapi]
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        &[]
    }
}

/// Open the first preferred backend that accepts the config.
/// Every refusal is collected: on total failure the error names
/// each backend tried and why, so the caller can show one honest
/// notice instead of the last backend's complaint.
pub fn open_output_preferred(config: OutputConfig) -> Result<NegotiatedOutput, AudioError> {
    let backends = preferred_backends();
    let mut failures: Vec<String> = Vec::new();
    for backend in backends {
        match open_output_negotiated(*backend, config.clone()) {
            Ok(opened) => return Ok(opened),
            Err(error) => failures.push(format!("{}: {error}", backend.name())),
        }
    }
    Err(AudioError::OutputUnavailable {
        // The first preference names the platform's expected
        // backend; with none, Null stands for "no backend here"
        // (it is never actually opened by this function).
        backend: backends.first().copied().unwrap_or(Backend::Null),
        message: if failures.is_empty() {
            "no audio output backend on this platform".to_string()
        } else {
            failures.join("; ")
        },
    })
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
mod alsa;

// Pure format/pod halves compile and test on every platform;
// the FFI halves are platform-gated, hence dead code elsewhere.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod pipewire;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod wasapi;

pub use pipewire::PipeWireOutput;
pub use wasapi::WasapiOutput;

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
    fn real_backends_open_or_fail_typed_never_fake() {
        for backend in [Backend::PipeWire, Backend::Wasapi] {
            match open_output(backend, OutputConfig::default()) {
                Ok(mut out) => {
                    // A real device/daemon exists here: it must
                    // account frames honestly.
                    assert_eq!(out.backend(), backend);
                    let _ = out.write(&[0.0; 2048]);
                    assert!(out.written_frames() > 0);
                }
                Err(
                    AudioError::OutputUnavailable { backend: got, .. }
                    | AudioError::OutputFailed { backend: got, .. },
                ) => assert_eq!(got, backend),
                Err(AudioError::LibraryNotFound { .. }) => {
                    assert_eq!(backend, Backend::PipeWire);
                }
                Err(other) => panic!("{backend:?} wrong error kind: {other}"),
            }
        }
        // WASAPI off Windows is always a typed refusal.
        if !cfg!(target_os = "windows") {
            assert!(matches!(
                open_output(Backend::Wasapi, OutputConfig::default()),
                Err(AudioError::OutputUnavailable {
                    backend: Backend::Wasapi,
                    ..
                })
            ));
        }
    }

    #[test]
    fn probe_reports_every_backend() {
        for backend in Backend::ALL {
            let probe = probe_backend(backend);
            assert_eq!(probe.backend, backend);
            assert!(!probe.detail.is_empty());
            if probe.present && matches!(backend, Backend::PipeWire | Backend::Wasapi) {
                assert!(probe.passthrough.negotiable(PassthroughFormat::Ac3));
                // Negotiable is not declared: the device decides.
                assert!(!probe.passthrough.declares(PassthroughFormat::Ac3));
            }
        }
        assert!(probe_backend(Backend::Null).present);
    }

    #[test]
    fn required_passthrough_on_null_refuses() {
        let config = OutputConfig {
            passthrough: Some(PassthroughFormat::Ac3),
            allow_pcm_fallback: false,
            ..OutputConfig::default()
        };
        assert!(matches!(
            open_output(Backend::Null, config),
            Err(AudioError::OutputUnavailable {
                backend: Backend::Null,
                ..
            })
        ));
        // With fallback allowed the negotiation says so, visibly.
        let config = OutputConfig {
            passthrough: Some(PassthroughFormat::Ac3),
            ..OutputConfig::default()
        };
        let opened = open_output_negotiated(Backend::Null, config).unwrap();
        assert!(!opened.negotiation.format.is_passthrough());
        assert!(opened.negotiation.reason.contains("AC-3"));
    }

    #[test]
    fn preferred_backends_match_the_platform() {
        let preferred = preferred_backends();
        if cfg!(target_os = "linux") {
            assert_eq!(preferred, [Backend::PipeWire, Backend::Alsa]);
        } else if cfg!(target_os = "windows") {
            assert_eq!(preferred, [Backend::Wasapi]);
        } else {
            assert!(preferred.is_empty());
            // No backend here is a typed refusal, never a sink.
            assert!(matches!(
                open_output_preferred(OutputConfig::default()),
                Err(AudioError::OutputUnavailable { .. })
            ));
        }
        // Null is a test sink, never a production preference.
        assert!(!preferred.contains(&Backend::Null));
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
