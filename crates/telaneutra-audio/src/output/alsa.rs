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
    drop_frames: PcmFn,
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
        drop_frames: sym!(lib, "libasound", "snd_pcm_drop", PcmFn),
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
                    message: format!("xrun recovery failed: {}", self.loaded.error_text(prepared)),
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

    fn flush(&mut self) -> Result<(), AudioError> {
        // snd_pcm_drop stops playback and discards queued frames
        // immediately; prepare re-arms the device for the next
        // write. Either failing is typed, never silent.
        // SAFETY: live handle from snd_pcm_open.
        let rc = unsafe { (self.loaded.drop_frames)(self.pcm) };
        if rc < 0 {
            return Err(AudioError::OutputFailed {
                backend: Backend::Alsa,
                code: rc,
                message: self.loaded.error_text(rc),
            });
        }
        // SAFETY: live handle, just dropped.
        let rc = unsafe { (self.loaded.prepare)(self.pcm) };
        if rc < 0 {
            return Err(AudioError::OutputFailed {
                backend: Backend::Alsa,
                code: rc,
                message: self.loaded.error_text(rc),
            });
        }
        Ok(())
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
