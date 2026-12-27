use super::*;
use crate::iec61937::frame_burst;
use crate::negotiate::{DeviceCaps, NegotiatedFormat, negotiate};

type HResult = i32;
type ComPtr = *mut c_void;

const S_OK: HResult = 0;
const S_FALSE: HResult = 1;
const CLSCTX_ALL: u32 = 23;
const COINIT_MULTITHREADED: u32 = 0;
const RPC_E_CHANGED_MODE: HResult = 0x8001_0106u32 as i32;
const AUDCLNT_SHAREMODE_SHARED: i32 = 0;
const AUDCLNT_SHAREMODE_EXCLUSIVE: i32 = 1;
const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED: HResult = 0x8889_0019u32 as i32;

const CLSID_MM_DEVICE_ENUMERATOR: Guid = guid(
    0xBCDE_0395,
    0xE52F,
    0x467C,
    [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
);
const IID_IMM_DEVICE_ENUMERATOR: Guid = guid(
    0xA956_64D2,
    0x9614,
    0x4F35,
    [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
);
const IID_IAUDIO_CLIENT: Guid = guid(
    0x1CB9_AD4C,
    0xDBFA,
    0x4C32,
    [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
);
const IID_IAUDIO_RENDER_CLIENT: Guid = guid(
    0xF294_ACFC,
    0x3146,
    0x4483,
    [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2],
);
const IID_IAUDIO_CLOCK: Guid = guid(
    0xCD63_314F,
    0x3FBA,
    0x4A1B,
    [0x81, 0x2C, 0xEF, 0x96, 0x35, 0x87, 0x28, 0xE7],
);

fn hresult_text(hr: HResult) -> String {
    let name = match hr as u32 {
        0x8889_0004 => "AUDCLNT_E_DEVICE_INVALIDATED",
        0x8889_0008 => "AUDCLNT_E_UNSUPPORTED_FORMAT",
        0x8889_000A => "AUDCLNT_E_DEVICE_IN_USE",
        0x8889_000E => "AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED",
        0x8889_0010 => "AUDCLNT_E_SERVICE_NOT_RUNNING",
        0x8889_0019 => "AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED",
        0x8007_0005 => "E_ACCESSDENIED",
        0x8004_0154 => "REGDB_E_CLASSNOTREG",
        _ => "HRESULT",
    };
    format!("{name} 0x{:08X}", hr as u32)
}

fn failed(backend: Backend, hr: HResult, what: &str) -> AudioError {
    AudioError::OutputFailed {
        backend,
        code: hr,
        message: format!("{what}: {}", hresult_text(hr)),
    }
}

/// Call vtable slot `slot` of COM object `this` as `F`.
///
/// SAFETY: `this` is a live COM interface pointer whose
/// vtable has `slot`, and `F` is that method's signature with
/// `this` first. Slot indices are the published interface
/// layouts (IUnknown 0..2, then declaration order).
unsafe fn method<F: Copy>(this: ComPtr, slot: usize) -> F {
    // SAFETY: per caller contract.
    unsafe {
        let vtable = *(this as *const *const *const c_void);
        std::mem::transmute_copy(&*vtable.add(slot))
    }
}

unsafe fn release(this: ComPtr) {
    if !this.is_null() {
        // SAFETY: IUnknown::Release, slot 2.
        let release: unsafe extern "system" fn(ComPtr) -> u32 = unsafe { method(this, 2) };
        unsafe { release(this) };
    }
}

type CoInitializeExFn = unsafe extern "system" fn(*const c_void, u32) -> HResult;
type CoCreateInstanceFn =
    unsafe extern "system" fn(*const Guid, ComPtr, u32, *const Guid, *mut ComPtr) -> HResult;
type CoUninitializeFn = unsafe extern "system" fn();
type CoTaskMemFreeFn = unsafe extern "system" fn(*mut c_void);
type QpcFrequencyFn = unsafe extern "system" fn(*mut i64) -> i32;

struct Ole32 {
    _lib: Library,
    co_initialize_ex: CoInitializeExFn,
    co_create_instance: CoCreateInstanceFn,
    co_uninitialize: CoUninitializeFn,
    co_task_mem_free: CoTaskMemFreeFn,
    qpc_frequency: QpcFrequencyFn,
    _kernel32: Library,
}

fn load_ole32() -> Result<Ole32, AudioError> {
    let lib = load_library("ole32", &["ole32.dll"])?;
    let kernel32 = load_library("kernel32", &["kernel32.dll"])?;
    Ok(Ole32 {
        co_initialize_ex: sym!(lib, "ole32", "CoInitializeEx", CoInitializeExFn),
        co_create_instance: sym!(lib, "ole32", "CoCreateInstance", CoCreateInstanceFn),
        co_uninitialize: sym!(lib, "ole32", "CoUninitialize", CoUninitializeFn),
        co_task_mem_free: sym!(lib, "ole32", "CoTaskMemFree", CoTaskMemFreeFn),
        qpc_frequency: sym!(
            kernel32,
            "kernel32",
            "QueryPerformanceFrequency",
            QpcFrequencyFn
        ),
        _lib: lib,
        _kernel32: kernel32,
    })
}

/// Which sample encoding the shared PCM stream carries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SampleKind {
    Float,
    S16,
}

pub struct Inner {
    ole32: Option<Ole32>,
    owns_com: bool,
    client: ComPtr,
    render: ComPtr,
    clock: ComPtr,
    pub format: StreamFormat,
    pub negotiation: Negotiation,
    declared: Vec<PassthroughFormat>,
    kind: SampleKind,
    buffer_frames: u32,
    pub written: u64,
    burst_queue: VecDeque<u8>,
    qpc_frequency: i64,
}

// SAFETY: COM objects are owned exclusively here, created in
// a multithreaded apartment, and only touched through &mut
// (device_clock/latency are read-only queries WASAPI allows
// from any thread in MTA).
unsafe impl Send for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        // SAFETY: live interface pointers owned by self;
        // Stop (slot 11; Start is slot 10) before Release, each
        // exactly once.
        unsafe {
            if !self.client.is_null() {
                let stop: unsafe extern "system" fn(ComPtr) -> HResult = method(self.client, 11);
                stop(self.client);
            }
            release(self.clock);
            release(self.render);
            release(self.client);
            if self.owns_com
                && let Some(ole32) = &self.ole32
            {
                (ole32.co_uninitialize)();
            }
        }
    }
}

/// Activate a fresh IAudioClient on `device`. Initialize may
/// only be called once per client, so fallback paths activate
/// again rather than reusing a failed client.
unsafe fn activate_client(device: ComPtr) -> Result<ComPtr, HResult> {
    let mut client: ComPtr = std::ptr::null_mut();
    // SAFETY: IMMDevice::Activate, slot 3.
    let activate: unsafe extern "system" fn(
        ComPtr,
        *const Guid,
        u32,
        *const c_void,
        *mut ComPtr,
    ) -> HResult = unsafe { method(device, 3) };
    let hr = unsafe {
        activate(
            device,
            &IID_IAUDIO_CLIENT,
            CLSCTX_ALL,
            std::ptr::null(),
            &mut client,
        )
    };
    if hr < 0 || client.is_null() {
        Err(hr)
    } else {
        Ok(client)
    }
}

pub fn open(config: &OutputConfig) -> Result<NegotiatedOutput, AudioError> {
    let ole32 = load_ole32()?;
    // SAFETY: standard COM apartment init on this thread.
    let hr = unsafe { (ole32.co_initialize_ex)(std::ptr::null(), COINIT_MULTITHREADED) };
    let owns_com = hr == S_OK || hr == S_FALSE;
    if hr < 0 && hr != RPC_E_CHANGED_MODE {
        return Err(failed(Backend::Wasapi, hr, "CoInitializeEx"));
    }
    match open_inner(ole32, owns_com, config) {
        Ok(inner) => {
            let negotiation = inner.negotiation.clone();
            Ok(NegotiatedOutput {
                output: Box::new(WasapiOutput { inner }),
                negotiation,
            })
        }
        Err(error) => Err(error),
    }
}

fn open_inner(ole32: Ole32, owns_com: bool, config: &OutputConfig) -> Result<Inner, AudioError> {
    let mut enumerator: ComPtr = std::ptr::null_mut();
    // SAFETY: CoCreateInstance with published CLSID/IID.
    let hr = unsafe {
        (ole32.co_create_instance)(
            &CLSID_MM_DEVICE_ENUMERATOR,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enumerator,
        )
    };
    if hr < 0 || enumerator.is_null() {
        if owns_com {
            // SAFETY: balancing the successful init above.
            unsafe { (ole32.co_uninitialize)() };
        }
        return Err(failed(
            Backend::Wasapi,
            hr,
            "CoCreateInstance(MMDeviceEnumerator)",
        ));
    }
    let result = open_on_enumerator(&ole32, enumerator, config);
    // SAFETY: enumerator owned here, released once.
    unsafe { release(enumerator) };
    let mut inner = result?;
    inner.ole32 = Some(ole32);
    inner.owns_com = owns_com;
    Ok(inner)
}

fn open_on_enumerator(
    ole32: &Ole32,
    enumerator: ComPtr,
    config: &OutputConfig,
) -> Result<Inner, AudioError> {
    let mut device: ComPtr = std::ptr::null_mut();
    let hr = if let Some(name) = &config.device {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: IMMDeviceEnumerator::GetDevice, slot 5.
        let get_device: unsafe extern "system" fn(ComPtr, *const u16, *mut ComPtr) -> HResult =
            unsafe { method(enumerator, 5) };
        unsafe { get_device(enumerator, wide.as_ptr(), &mut device) }
    } else {
        // SAFETY: GetDefaultAudioEndpoint, slot 4;
        // eRender = 0, eMultimedia = 1.
        let get_default: unsafe extern "system" fn(ComPtr, i32, i32, *mut ComPtr) -> HResult =
            unsafe { method(enumerator, 4) };
        unsafe { get_default(enumerator, 0, 1, &mut device) }
    };
    if hr < 0 || device.is_null() {
        return Err(AudioError::OutputUnavailable {
            backend: Backend::Wasapi,
            message: format!("no default render endpoint: {}", hresult_text(hr)),
        });
    }
    let result = open_on_device(ole32, device, config);
    // SAFETY: device owned here, released once. The client
    // keeps its own reference to the endpoint.
    unsafe { release(device) };
    result
}

fn open_on_device(
    ole32: &Ole32,
    device: ComPtr,
    config: &OutputConfig,
) -> Result<Inner, AudioError> {
    // SAFETY: device is a live IMMDevice.
    let probe_client = unsafe { activate_client(device) }
        .map_err(|hr| failed(Backend::Wasapi, hr, "IMMDevice::Activate(IAudioClient)"))?;
    let caps = probe_caps(ole32, probe_client, config);
    // SAFETY: probe client owned here.
    unsafe { release(probe_client) };
    let (caps, mix_format, mix_kind) = caps?;
    let request = config.negotiation_request();
    let mut negotiation =
        negotiate(&caps, request).map_err(|refusal| AudioError::OutputUnavailable {
            backend: Backend::Wasapi,
            message: refusal.to_string(),
        })?;

    // Try the negotiated mode; exclusive passthrough failure
    // with fallback allowed retries as shared PCM on a fresh
    // client, and the negotiation is rewritten to say so.
    let attempt = initialize(ole32, device, config, &negotiation, mix_format, mix_kind);
    let (client, buffer_frames, kind) = match attempt {
        Ok(parts) => parts,
        Err(error) => {
            let codec = match negotiation.format {
                NegotiatedFormat::Passthrough { codec, .. } => Some(codec),
                NegotiatedFormat::Pcm { .. } => None,
            };
            match (codec, config.allow_pcm_fallback) {
                (Some(codec), true) => {
                    let pcm_request = crate::negotiate::NegotiationRequest {
                        passthrough: None,
                        ..request
                    };
                    negotiation = negotiate(&caps, pcm_request).map_err(|refusal| {
                        AudioError::OutputUnavailable {
                            backend: Backend::Wasapi,
                            message: refusal.to_string(),
                        }
                    })?;
                    negotiation.reason = format!(
                        "{} exclusive initialize failed ({error}); decoding to PCM. {}",
                        codec.name(),
                        negotiation.reason
                    );
                    initialize(ole32, device, config, &negotiation, mix_format, mix_kind)?
                }
                _ => return Err(error),
            }
        }
    };

    // Render + clock services, then Start.
    let render = get_service(client, &IID_IAUDIO_RENDER_CLIENT);
    let clock = get_service(client, &IID_IAUDIO_CLOCK);
    let (render, clock) = match (render, clock) {
        (Ok(render), Ok(clock)) => (render, clock),
        (Err(hr), _) | (_, Err(hr)) => {
            // SAFETY: client owned here on this error path.
            unsafe { release(client) };
            return Err(failed(Backend::Wasapi, hr, "IAudioClient::GetService"));
        }
    };
    // SAFETY: IAudioClient::Start, slot 10.
    let start: unsafe extern "system" fn(ComPtr) -> HResult = unsafe { method(client, 10) };
    let hr = unsafe { start(client) };
    if hr < 0 {
        // SAFETY: all three owned here on this error path.
        unsafe {
            release(clock);
            release(render);
            release(client);
        }
        return Err(failed(Backend::Wasapi, hr, "IAudioClient::Start"));
    }
    let mut qpc_frequency: i64 = 10_000_000;
    // SAFETY: QueryPerformanceFrequency out-pointer.
    unsafe { (ole32.qpc_frequency)(&mut qpc_frequency) };
    Ok(Inner {
        // Filled by the caller, which owns the loaded ole32.
        ole32: None,
        owns_com: false,
        client,
        render,
        clock,
        format: negotiation.format.stream_format(),
        negotiation,
        declared: caps.passthrough.clone(),
        kind,
        buffer_frames,
        written: 0,
        burst_queue: VecDeque::new(),
        qpc_frequency: qpc_frequency.max(1),
    })
}

fn get_service(client: ComPtr, iid: &Guid) -> Result<ComPtr, HResult> {
    let mut service: ComPtr = std::ptr::null_mut();
    // SAFETY: IAudioClient::GetService, slot 14.
    let get_service: unsafe extern "system" fn(ComPtr, *const Guid, *mut ComPtr) -> HResult =
        unsafe { method(client, 14) };
    let hr = unsafe { get_service(client, iid, &mut service) };
    if hr < 0 || service.is_null() {
        Err(hr)
    } else {
        Ok(service)
    }
}

/// Device capabilities from real probes: mix format, shared
/// exact-format support, exclusive passthrough support.
fn probe_caps(
    ole32: &Ole32,
    client: ComPtr,
    config: &OutputConfig,
) -> Result<(DeviceCaps, StreamFormat, SampleKind), AudioError> {
    let mut mix: *mut u8 = std::ptr::null_mut();
    // SAFETY: IAudioClient::GetMixFormat, slot 8.
    let get_mix: unsafe extern "system" fn(ComPtr, *mut *mut u8) -> HResult =
        unsafe { method(client, 8) };
    let hr = unsafe { get_mix(client, &mut mix) };
    if hr < 0 || mix.is_null() {
        return Err(failed(Backend::Wasapi, hr, "IAudioClient::GetMixFormat"));
    }
    // SAFETY: mix is a WAVEFORMATEXTENSIBLE allocated by
    // WASAPI; fields read by offset, freed with CoTaskMemFree.
    let (mix_format, mix_kind) = unsafe {
        let read16 = |offset: usize| u16::from_le_bytes([*mix.add(offset), *mix.add(offset + 1)]);
        let read32 = |offset: usize| {
            u32::from_le_bytes([
                *mix.add(offset),
                *mix.add(offset + 1),
                *mix.add(offset + 2),
                *mix.add(offset + 3),
            ])
        };
        let channels = read16(2);
        let rate = read32(4);
        let tag = read16(0);
        let bits = read16(14);
        let kind = if tag == 3 || (tag == 0xFFFE && read32(24) == SUBFORMAT_FLOAT.data1) {
            SampleKind::Float
        } else {
            SampleKind::S16
        };
        let _ = bits;
        (StreamFormat::new(rate, channels), kind)
    };
    // SAFETY: freeing the WASAPI allocation exactly once.
    unsafe { (ole32.co_task_mem_free)(mix.cast()) };
    let mix_format = mix_format.map_err(|_| AudioError::OutputUnavailable {
        backend: Backend::Wasapi,
        message: "device mix format is out of range".to_string(),
    })?;

    let mut pcm_formats = vec![mix_format];
    if config.format != mix_format
        && is_format_supported(
            client,
            AUDCLNT_SHAREMODE_SHARED,
            &pcm_float_format_bytes(config.format),
        )
    {
        pcm_formats.push(config.format);
    }
    let mut passthrough = Vec::new();
    for codec in PassthroughFormat::ALL {
        if is_format_supported(
            client,
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            &iec61937_format_bytes(codec),
        ) {
            passthrough.push(codec);
        }
    }
    Ok((
        DeviceCaps {
            pcm_formats,
            preferred_pcm: Some(mix_format),
            passthrough,
            passthrough_exclusive: true,
        },
        mix_format,
        mix_kind,
    ))
}

fn is_format_supported(client: ComPtr, share_mode: i32, format: &[u8]) -> bool {
    // SAFETY: IAudioClient::IsFormatSupported, slot 7. A null
    // closest-match out-pointer is documented for exclusive
    // mode and accepted in shared mode when only exactness
    // matters (S_FALSE then means "not exact").
    let is_supported: unsafe extern "system" fn(ComPtr, i32, *const u8, *mut *mut u8) -> HResult =
        unsafe { method(client, 7) };
    let hr = unsafe { is_supported(client, share_mode, format.as_ptr(), std::ptr::null_mut()) };
    hr == S_OK
}

/// Activate + Initialize one client in the negotiated mode.
/// Returns (client, buffer_frames, sample kind).
fn initialize(
    ole32: &Ole32,
    device: ComPtr,
    config: &OutputConfig,
    negotiation: &Negotiation,
    mix_format: StreamFormat,
    mix_kind: SampleKind,
) -> Result<(ComPtr, u32, SampleKind), AudioError> {
    let (share_mode, format_bytes, kind, rate): (i32, Vec<u8>, SampleKind, u32) =
        match negotiation.format {
            NegotiatedFormat::Passthrough { codec, carrier, .. } => (
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                iec61937_format_bytes(codec).to_vec(),
                SampleKind::S16,
                carrier.sample_rate,
            ),
            NegotiatedFormat::Pcm { format, .. } => {
                // Float extensible at the negotiated format;
                // when that is the mix format and the mix is
                // S16, initialize as PCM16 instead.
                if format == mix_format && mix_kind == SampleKind::S16 {
                    (
                        AUDCLNT_SHAREMODE_SHARED,
                        pcm_s16_format_bytes(format).to_vec(),
                        SampleKind::S16,
                        format.sample_rate(),
                    )
                } else {
                    (
                        AUDCLNT_SHAREMODE_SHARED,
                        pcm_float_format_bytes(format).to_vec(),
                        SampleKind::Float,
                        format.sample_rate(),
                    )
                }
            }
        };
    let period = config.period_frames.clamp(64, 65_536) as u64;
    // Buffer duration in 100 ns units; two periods shared,
    // one period exclusive (periodicity must equal it there).
    let period_100ns = period * 10_000_000 / rate as u64;
    let (buffer_100ns, periodicity_100ns) = if share_mode == AUDCLNT_SHAREMODE_EXCLUSIVE {
        (period_100ns, period_100ns)
    } else {
        (period_100ns * 2, 0)
    };

    let mut duration = buffer_100ns;
    for attempt in 0..2 {
        // SAFETY: device is a live IMMDevice.
        let client = unsafe { activate_client(device) }
            .map_err(|hr| failed(Backend::Wasapi, hr, "IMMDevice::Activate(IAudioClient)"))?;
        // SAFETY: IAudioClient::Initialize, slot 3.
        let initialize: unsafe extern "system" fn(
            ComPtr,
            i32,
            u32,
            i64,
            i64,
            *const u8,
            *const Guid,
        ) -> HResult = unsafe { method(client, 3) };
        let hr = unsafe {
            initialize(
                client,
                share_mode,
                0,
                duration as i64,
                if share_mode == AUDCLNT_SHAREMODE_EXCLUSIVE {
                    duration as i64
                } else {
                    periodicity_100ns as i64
                },
                format_bytes.as_ptr(),
                std::ptr::null(),
            )
        };
        if hr == S_OK {
            let mut buffer_frames: u32 = 0;
            // SAFETY: IAudioClient::GetBufferSize, slot 4.
            let get_buffer_size: unsafe extern "system" fn(ComPtr, *mut u32) -> HResult =
                unsafe { method(client, 4) };
            let hr = unsafe { get_buffer_size(client, &mut buffer_frames) };
            if hr < 0 {
                // SAFETY: client owned here on error path.
                unsafe { release(client) };
                return Err(failed(Backend::Wasapi, hr, "IAudioClient::GetBufferSize"));
            }
            return Ok((client, buffer_frames, kind));
        }
        if hr == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED && attempt == 0 {
            // Documented dance: read the aligned buffer size,
            // convert to duration, retry on a fresh client.
            let mut buffer_frames: u32 = 0;
            // SAFETY: GetBufferSize on the failed client is
            // the documented way to learn the alignment.
            let get_buffer_size: unsafe extern "system" fn(ComPtr, *mut u32) -> HResult =
                unsafe { method(client, 4) };
            let size_hr = unsafe { get_buffer_size(client, &mut buffer_frames) };
            // SAFETY: client owned here; released before retry.
            unsafe { release(client) };
            if size_hr < 0 || buffer_frames == 0 {
                return Err(failed(Backend::Wasapi, hr, "IAudioClient::Initialize"));
            }
            duration = buffer_frames as u64 * 10_000_000 / rate as u64;
            continue;
        }
        // SAFETY: client owned here on error path.
        unsafe { release(client) };
        let _ = ole32;
        return Err(failed(Backend::Wasapi, hr, "IAudioClient::Initialize"));
    }
    unreachable!("initialize attempts are bounded")
}

fn pcm_s16_format_bytes(format: StreamFormat) -> [u8; 40] {
    let mut bytes = pcm_float_format_bytes(format);
    let channels = format.channels();
    let block_align = channels * 2;
    bytes[12..14].copy_from_slice(&block_align.to_le_bytes());
    bytes[14..16].copy_from_slice(&16u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&16u16.to_le_bytes());
    bytes[8..12].copy_from_slice(&(format.sample_rate() * block_align as u32).to_le_bytes());
    bytes[24..28].copy_from_slice(&SUBFORMAT_PCM.data1.to_le_bytes());
    bytes
}

impl Inner {
    fn padding(&self) -> u32 {
        let mut padding: u32 = 0;
        // SAFETY: IAudioClient::GetCurrentPadding, slot 6.
        let get_padding: unsafe extern "system" fn(ComPtr, *mut u32) -> HResult =
            unsafe { method(self.client, 6) };
        let hr = unsafe { get_padding(self.client, &mut padding) };
        if hr < 0 { 0 } else { padding }
    }

    pub fn latency_frames(&self) -> u64 {
        let queued = match self.negotiation.format {
            NegotiatedFormat::Passthrough { carrier, .. } => {
                (self.burst_queue.len() / (carrier.channels as usize * 2)) as u64
            }
            NegotiatedFormat::Pcm { .. } => 0,
        };
        self.padding() as u64 + queued
    }

    pub fn passthrough_support(&self) -> PassthroughSupport {
        match self.negotiation.format {
            NegotiatedFormat::Passthrough { codec, .. } => {
                let declared: &'static [PassthroughFormat] = match codec {
                    PassthroughFormat::Ac3 => &[PassthroughFormat::Ac3],
                    PassthroughFormat::Eac3 => &[PassthroughFormat::Eac3],
                    PassthroughFormat::Dts => &[PassthroughFormat::Dts],
                    PassthroughFormat::DtsHd => &[PassthroughFormat::DtsHd],
                    PassthroughFormat::TrueHd => &[PassthroughFormat::TrueHd],
                };
                PassthroughSupport::Declared(declared)
            }
            NegotiatedFormat::Pcm { .. } => {
                if self.declared.is_empty() {
                    PassthroughSupport::Unsupported
                } else {
                    PassthroughSupport::Negotiable(&PassthroughFormat::ALL)
                }
            }
        }
    }

    /// Get a device buffer of up to `want` frames, waiting
    /// briefly for space. Returns (ptr, frames) or (null, 0)
    /// on timeout.
    fn acquire(&mut self, want: u32) -> Result<(*mut u8, u32), AudioError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            let available = self.buffer_frames.saturating_sub(self.padding());
            if available > 0 {
                let frames = want.min(available);
                let mut ptr: *mut u8 = std::ptr::null_mut();
                // SAFETY: IAudioRenderClient::GetBuffer, slot 3.
                let get_buffer: unsafe extern "system" fn(ComPtr, u32, *mut *mut u8) -> HResult =
                    unsafe { method(self.render, 3) };
                let hr = unsafe { get_buffer(self.render, frames, &mut ptr) };
                if hr < 0 || ptr.is_null() {
                    return Err(failed(Backend::Wasapi, hr, "IAudioRenderClient::GetBuffer"));
                }
                return Ok((ptr, frames));
            }
            if std::time::Instant::now() >= deadline {
                return Ok((std::ptr::null_mut(), 0));
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn release_buffer(&mut self, frames: u32) -> Result<(), AudioError> {
        // SAFETY: IAudioRenderClient::ReleaseBuffer, slot 4;
        // flags 0 = data valid (not silence).
        let release_buffer: unsafe extern "system" fn(ComPtr, u32, u32) -> HResult =
            unsafe { method(self.render, 4) };
        let hr = unsafe { release_buffer(self.render, frames, 0) };
        if hr < 0 {
            Err(failed(
                Backend::Wasapi,
                hr,
                "IAudioRenderClient::ReleaseBuffer",
            ))
        } else {
            Ok(())
        }
    }

    pub fn write_pcm(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        if self.negotiation.format.is_passthrough() {
            return Err(AudioError::OutputFailed {
                backend: Backend::Wasapi,
                code: 0,
                message: "PCM write on a passthrough-negotiated output".to_string(),
            });
        }
        let channels = self.format.samples_per_frame();
        let total = samples.len() / channels;
        let mut done = 0usize;
        while done < total {
            let (ptr, frames) = self.acquire((total - done) as u32)?;
            if frames == 0 {
                break; // timeout: partial acceptance, reported
            }
            let frames = frames as usize;
            // SAFETY: ptr holds `frames` device frames from
            // GetBuffer, released below exactly once.
            unsafe {
                match self.kind {
                    SampleKind::Float => {
                        let dst =
                            std::slice::from_raw_parts_mut(ptr.cast::<f32>(), frames * channels);
                        dst.copy_from_slice(&samples[done * channels..(done + frames) * channels]);
                    }
                    SampleKind::S16 => {
                        let dst =
                            std::slice::from_raw_parts_mut(ptr.cast::<i16>(), frames * channels);
                        for (dst, src) in dst
                            .iter_mut()
                            .zip(&samples[done * channels..(done + frames) * channels])
                        {
                            *dst = (src.clamp(-1.0, 1.0) * 32_767.0) as i16;
                        }
                    }
                }
            }
            self.release_buffer(frames as u32)?;
            done += frames;
        }
        self.written += done as u64;
        Ok(done)
    }

    pub fn write_passthrough(
        &mut self,
        format: PassthroughFormat,
        frame: &[u8],
    ) -> Result<usize, AudioError> {
        let carrier = match self.negotiation.format {
            NegotiatedFormat::Passthrough { codec, carrier, .. } if codec == format => carrier,
            _ => {
                return Err(AudioError::PassthroughUnsupported {
                    backend: Backend::Wasapi,
                    format,
                });
            }
        };
        let burst = frame_burst(format, frame)?;
        self.burst_queue.extend(burst.iter().copied());
        let bytes_per_frame = carrier.channels as usize * 2;
        // Pump the burst queue into the device; whatever does
        // not fit stays queued (counted in latency) and is
        // pumped on the next write.
        while self.burst_queue.len() >= bytes_per_frame {
            let want = (self.burst_queue.len() / bytes_per_frame) as u32;
            let (ptr, frames) = self.acquire(want)?;
            if frames == 0 {
                break;
            }
            let bytes = frames as usize * bytes_per_frame;
            // SAFETY: ptr holds `frames` carrier frames.
            unsafe {
                let dst = std::slice::from_raw_parts_mut(ptr, bytes);
                for slot in dst.iter_mut() {
                    *slot = self.burst_queue.pop_front().expect("queue checked");
                }
            }
            self.release_buffer(frames)?;
        }
        self.written += carrier.burst_frames() as u64;
        Ok(carrier.burst_frames())
    }

    pub fn device_clock(&self) -> Option<DeviceClockSample> {
        let mut position: u64 = 0;
        let mut qpc: u64 = 0;
        // SAFETY: IAudioClock::GetPosition, slot 4.
        let get_position: unsafe extern "system" fn(ComPtr, *mut u64, *mut u64) -> HResult =
            unsafe { method(self.clock, 4) };
        let hr = unsafe { get_position(self.clock, &mut position, &mut qpc) };
        if hr < 0 {
            return None;
        }
        Some(DeviceClockSample {
            position_frames: position,
            host_nanos: (qpc as i128 * 1_000_000_000 / self.qpc_frequency as i128) as i64,
            latency_frames: self.latency_frames(),
            sample_rate: self.format.sample_rate(),
        })
    }

    pub fn flush(&mut self) -> Result<(), AudioError> {
        // The documented reset dance: Stop (slot 11) halts the
        // stream, Reset (slot 12) discards the queued buffer,
        // Start (slot 10) resumes rendering silence until the
        // next write. Any step failing is typed.
        self.burst_queue.clear();
        for (slot, what) in [
            (11, "IAudioClient::Stop"),
            (12, "IAudioClient::Reset"),
            (10, "IAudioClient::Start"),
        ] {
            // SAFETY: IAudioClient method on the live client.
            let call: unsafe extern "system" fn(ComPtr) -> HResult =
                unsafe { method(self.client, slot) };
            // SAFETY: client owned by self, alive for the call.
            let hr = unsafe { call(self.client) };
            if hr < 0 {
                return Err(failed(Backend::Wasapi, hr, what));
            }
        }
        Ok(())
    }

    pub fn drain(&mut self) -> Result<(), AudioError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while self.padding() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        Ok(())
    }
}
