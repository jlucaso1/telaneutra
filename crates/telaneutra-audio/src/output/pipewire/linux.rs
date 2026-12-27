//! PipeWire FFI: thread loop + stream over dlopen'ed
//! `libpipewire-0.3`. See the parent module for the negotiation
//! contract. All struct layouts are the published C ABI
//! (stream.h / spa buffer.h / hook.h), verified against the
//! system headers; nothing links.

use std::collections::VecDeque;
use std::ffi::{CString, c_char, c_int, c_uint, c_void};
use std::sync::{Arc, Condvar, Mutex};

use super::*;
use crate::iec61937::frame_burst;
use crate::negotiate::NegotiatedFormat;

type PwPtr = *mut c_void;

type VersionFn = unsafe extern "C" fn() -> *const c_char;
type InitFn = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
type ThreadLoopNewFn = unsafe extern "C" fn(*const c_char, *const c_void) -> PwPtr;
type ThreadLoopFn = unsafe extern "C" fn(PwPtr);
type ThreadLoopStartFn = unsafe extern "C" fn(PwPtr) -> c_int;
type ThreadLoopGetLoopFn = unsafe extern "C" fn(PwPtr) -> PwPtr;
type ContextNewFn = unsafe extern "C" fn(PwPtr, PwPtr, usize) -> PwPtr;
type ContextConnectFn = unsafe extern "C" fn(PwPtr, PwPtr, usize) -> PwPtr;
type CoreDisconnectFn = unsafe extern "C" fn(PwPtr) -> c_int;
type PropertiesNewFn = unsafe extern "C" fn(*const c_char, ...) -> PwPtr;
type PropertiesSetFn = unsafe extern "C" fn(PwPtr, *const c_char, *const c_char) -> c_int;
type StreamNewFn = unsafe extern "C" fn(PwPtr, *const c_char, PwPtr) -> PwPtr;
type StreamAddListenerFn =
    unsafe extern "C" fn(PwPtr, *mut c_void, *const StreamEvents, *mut c_void);
type StreamConnectFn =
    unsafe extern "C" fn(PwPtr, c_int, u32, c_int, *const *const u8, u32) -> c_int;
type StreamFn = unsafe extern "C" fn(PwPtr) -> c_int;
type StreamDestroyFn = unsafe extern "C" fn(PwPtr);
type DequeueFn = unsafe extern "C" fn(PwPtr) -> *mut PwBuffer;
type QueueFn = unsafe extern "C" fn(PwPtr, *mut PwBuffer) -> c_int;
type GetTimeFn = unsafe extern "C" fn(PwPtr, *mut PwTime, usize) -> c_int;

struct Loaded {
    _lib: Library,
    version: VersionFn,
    init: InitFn,
    thread_loop_new: ThreadLoopNewFn,
    thread_loop_start: ThreadLoopStartFn,
    thread_loop_stop: ThreadLoopFn,
    thread_loop_destroy: ThreadLoopFn,
    thread_loop_lock: ThreadLoopFn,
    thread_loop_unlock: ThreadLoopFn,
    thread_loop_get_loop: ThreadLoopGetLoopFn,
    context_new: ContextNewFn,
    context_connect: ContextConnectFn,
    context_destroy: ThreadLoopFn,
    core_disconnect: CoreDisconnectFn,
    properties_new: PropertiesNewFn,
    properties_set: PropertiesSetFn,
    stream_new: StreamNewFn,
    stream_add_listener: StreamAddListenerFn,
    stream_connect: StreamConnectFn,
    stream_disconnect: StreamFn,
    stream_destroy: StreamDestroyFn,
    dequeue_buffer: DequeueFn,
    queue_buffer: QueueFn,
    get_time_n: GetTimeFn,
}

fn load() -> Result<Arc<Loaded>, AudioError> {
    let lib = load_library(
        "libpipewire",
        &["libpipewire-0.3.so.0", "libpipewire-0.3.so"],
    )?;
    Ok(Arc::new(Loaded {
        version: sym!(lib, "libpipewire", "pw_get_library_version", VersionFn),
        init: sym!(lib, "libpipewire", "pw_init", InitFn),
        thread_loop_new: sym!(lib, "libpipewire", "pw_thread_loop_new", ThreadLoopNewFn),
        thread_loop_start: sym!(
            lib,
            "libpipewire",
            "pw_thread_loop_start",
            ThreadLoopStartFn
        ),
        thread_loop_stop: sym!(lib, "libpipewire", "pw_thread_loop_stop", ThreadLoopFn),
        thread_loop_destroy: sym!(lib, "libpipewire", "pw_thread_loop_destroy", ThreadLoopFn),
        thread_loop_lock: sym!(lib, "libpipewire", "pw_thread_loop_lock", ThreadLoopFn),
        thread_loop_unlock: sym!(lib, "libpipewire", "pw_thread_loop_unlock", ThreadLoopFn),
        thread_loop_get_loop: sym!(
            lib,
            "libpipewire",
            "pw_thread_loop_get_loop",
            ThreadLoopGetLoopFn
        ),
        context_new: sym!(lib, "libpipewire", "pw_context_new", ContextNewFn),
        context_connect: sym!(lib, "libpipewire", "pw_context_connect", ContextConnectFn),
        context_destroy: sym!(lib, "libpipewire", "pw_context_destroy", ThreadLoopFn),
        core_disconnect: sym!(lib, "libpipewire", "pw_core_disconnect", CoreDisconnectFn),
        properties_new: sym!(lib, "libpipewire", "pw_properties_new", PropertiesNewFn),
        properties_set: sym!(lib, "libpipewire", "pw_properties_set", PropertiesSetFn),
        stream_new: sym!(lib, "libpipewire", "pw_stream_new", StreamNewFn),
        stream_add_listener: sym!(
            lib,
            "libpipewire",
            "pw_stream_add_listener",
            StreamAddListenerFn
        ),
        stream_connect: sym!(lib, "libpipewire", "pw_stream_connect", StreamConnectFn),
        stream_disconnect: sym!(lib, "libpipewire", "pw_stream_disconnect", StreamFn),
        stream_destroy: sym!(lib, "libpipewire", "pw_stream_destroy", StreamDestroyFn),
        dequeue_buffer: sym!(lib, "libpipewire", "pw_stream_dequeue_buffer", DequeueFn),
        queue_buffer: sym!(lib, "libpipewire", "pw_stream_queue_buffer", QueueFn),
        get_time_n: sym!(lib, "libpipewire", "pw_stream_get_time_n", GetTimeFn),
        _lib: lib,
    }))
}

pub fn probe() -> Result<String, AudioError> {
    let loaded = load()?;
    // SAFETY: pure getter returning a static string.
    Ok(unsafe { cstr_to_string((loaded.version)()) })
}

/// `struct pw_buffer` (stream.h).
#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

/// `struct spa_buffer` (spa/buffer/buffer.h).
#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

/// `struct spa_data`.
#[repr(C)]
struct SpaData {
    type_: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

/// `struct spa_chunk`.
#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

/// `struct pw_time` (stream.h). `delay`/`ticks` count in
/// `rate` units (usually 1/sample_rate seconds per tick).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PwTime {
    now: i64,
    rate_num: u32,
    rate_denom: u32,
    ticks: u64,
    delay: i64,
    queued: u64,
    buffered: u64,
    queued_buffers: u32,
    avail_buffers: u32,
    size: u64,
}

/// `struct pw_stream_events`, version 2.
#[repr(C)]
struct StreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const u8)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_PAUSED: c_int = 2;
const PW_STREAM_STATE_STREAMING: c_int = 3;
const PW_DIRECTION_OUTPUT: c_int = 1;
const PW_ID_ANY: u32 = 0xFFFF_FFFF;
const PW_STREAM_FLAG_AUTOCONNECT: c_int = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: c_int = 1 << 2;

/// State shared between the host thread (write) and PipeWire
/// callbacks (process/state/param). The process callback is not
/// hard-RT here (no RT_PROCESS flag), so a plain mutex is the
/// honest synchronization; it is held only for queue moves.
struct Shared {
    state: Mutex<SharedState>,
    space: Condvar,
    loaded: Arc<Loaded>,
    stream: Mutex<PwPtr>,
}

// SAFETY: stream pointer is only dereferenced by callbacks while
// the stream is alive (open..drop teardown order) and by the
// owner under the thread-loop lock.
unsafe impl Send for Shared {}
// SAFETY: see above; interior state is mutex-guarded.
unsafe impl Sync for Shared {}

struct SharedState {
    stream_state: c_int,
    error: Option<String>,
    format: Option<ParsedFormat>,
    /// Bytes per frame once format is fixated; 0 before that.
    bytes_per_frame: usize,
    passthrough: bool,
    pcm_queue: VecDeque<f32>,
    burst_queue: VecDeque<u8>,
    consumed_frames: u64,
    underrun_frames: u64,
}

impl Shared {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state.lock().expect("shared state poisoned")
    }
}

unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    _old: c_int,
    state: c_int,
    error: *const c_char,
) {
    // SAFETY: data is the Shared raw pointer registered at open,
    // alive until teardown completes.
    let shared = unsafe { &*(data as *const Shared) };
    let mut guard = shared.lock_state();
    guard.stream_state = state;
    if state == PW_STREAM_STATE_ERROR && !error.is_null() {
        // SAFETY: error is a NUL-terminated string from PipeWire.
        guard.error = Some(unsafe { cstr_to_string(error) });
    }
    shared.space.notify_all();
}

unsafe extern "C" fn on_param_changed(data: *mut c_void, id: u32, param: *const u8) {
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: data is the registered Shared pointer.
    let shared = unsafe { &*(data as *const Shared) };
    // Pod size is the first word; bound the slice by it.
    // SAFETY: param points at a spa_pod owned by PipeWire for
    // the duration of the callback.
    let size = unsafe { u32::from_le_bytes([*param, *param.add(1), *param.add(2), *param.add(3)]) };
    let total = 8 + size as usize;
    if total > 1_048_576 {
        return;
    }
    // SAFETY: total bytes of pod per its own header.
    let bytes = unsafe { std::slice::from_raw_parts(param, total) };
    if let Some(parsed) = parse_format_pod(bytes) {
        let mut guard = shared.lock_state();
        guard.format = Some(parsed);
        guard.passthrough = parsed.iec958;
        guard.bytes_per_frame = if parsed.iec958 {
            parsed.channels as usize * 2
        } else {
            parsed.channels as usize * 4
        };
    }
    shared.space.notify_all();
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    // SAFETY: data is the registered Shared pointer.
    let shared = unsafe { &*(data as *const Shared) };
    let stream = *shared.stream.lock().expect("stream lock poisoned");
    if stream.is_null() {
        return;
    }
    // SAFETY: dequeue/queue are the documented process-callback
    // calls on the live stream.
    let buffer = unsafe { (shared.loaded.dequeue_buffer)(stream) };
    if buffer.is_null() {
        return;
    }
    // SAFETY: buffer and its spa_buffer/datas are PipeWire-owned
    // until queue_buffer below.
    unsafe { fill_buffer(shared, buffer) };
    // SAFETY: returning the buffer exactly once.
    unsafe { (shared.loaded.queue_buffer)(stream, buffer) };
    shared.space.notify_all();
}

/// Fill one dequeued buffer from the queues, silence on underrun.
///
/// SAFETY: `buffer` came from `pw_stream_dequeue_buffer` and is
/// not yet queued back.
unsafe fn fill_buffer(shared: &Shared, buffer: *mut PwBuffer) {
    // SAFETY: per caller contract.
    let spa = unsafe { (*buffer).buffer };
    if spa.is_null() {
        return;
    }
    // SAFETY: spa_buffer layout per buffer.h.
    let (n_datas, datas) = unsafe { ((*spa).n_datas, (*spa).datas) };
    if n_datas == 0 || datas.is_null() {
        return;
    }
    // SAFETY: first data plane; audio streams have exactly one.
    let data = unsafe { &mut *datas };
    if data.data.is_null() || data.chunk.is_null() {
        return;
    }
    let mut guard = shared.lock_state();
    // Stride: fixated format when known; before that, derive
    // from requested frames so pre-negotiation silence still has
    // the shape PipeWire asked for.
    // SAFETY: requested/maxsize are plain fields of the buffer.
    let requested = unsafe { (*buffer).requested };
    let stride = if guard.bytes_per_frame > 0 {
        guard.bytes_per_frame
    } else if let Some(stride) = (data.maxsize as u64).checked_div(requested) {
        stride.max(1) as usize
    } else {
        8
    };
    let capacity_frames = data.maxsize as usize / stride;
    let frames = if requested > 0 {
        (requested as usize).min(capacity_frames)
    } else {
        capacity_frames
    };
    // SAFETY: data.data holds maxsize mapped bytes (MAP_BUFFERS).
    let dst = unsafe { std::slice::from_raw_parts_mut(data.data.cast::<u8>(), frames * stride) };
    if guard.passthrough {
        let mut filled = 0usize;
        while filled < dst.len() {
            match guard.burst_queue.pop_front() {
                Some(byte) => {
                    dst[filled] = byte;
                    filled += 1;
                }
                None => break,
            }
        }
        dst[filled..].fill(0);
        if filled < dst.len() {
            guard.underrun_frames += ((dst.len() - filled) / stride) as u64;
        }
    } else {
        let channels = (stride / 4).max(1);
        let mut filled_frames = 0usize;
        // SAFETY: dst is frames*stride bytes; viewed as f32 it
        // holds frames*channels samples when stride is the
        // fixated float frame size.
        let samples =
            unsafe { std::slice::from_raw_parts_mut(data.data.cast::<f32>(), frames * channels) };
        while filled_frames < frames && guard.pcm_queue.len() >= channels {
            for channel in 0..channels {
                samples[filled_frames * channels + channel] =
                    guard.pcm_queue.pop_front().expect("checked");
            }
            filled_frames += 1;
        }
        samples[filled_frames * channels..].fill(0.0);
        if filled_frames < frames {
            guard.underrun_frames += (frames - filled_frames) as u64;
        }
    }
    guard.consumed_frames += frames as u64;
    // SAFETY: chunk fields are ours to set before queueing.
    unsafe {
        (*data.chunk).offset = 0;
        (*data.chunk).size = (frames * stride) as u32;
        (*data.chunk).stride = stride as i32;
        (*data.chunk).flags = 0;
        (*buffer).size = frames as u64;
    }
}

pub struct Inner {
    loaded: Arc<Loaded>,
    thread_loop: PwPtr,
    context: PwPtr,
    core: PwPtr,
    stream: PwPtr,
    shared: Arc<Shared>,
    /// spa_hook storage; address must stay stable while the
    /// stream lives, contents are PipeWire's.
    _hook: Box<[u64; 6]>,
    /// Stream events: PipeWire keeps a pointer to this struct
    /// (spa_callbacks.funcs), it does not copy it.
    _events: Box<StreamEvents>,
    pub format: StreamFormat,
    pub negotiation: Negotiation,
    pub written: u64,
    capacity_frames: usize,
}

// SAFETY: pointers are owned exclusively; callbacks reach Shared
// through its own synchronization, and teardown stops the loop
// before freeing anything callbacks could touch.
unsafe impl Send for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        // SAFETY: teardown order is disconnect/destroy stream,
        // disconnect core, destroy context, all under the thread
        // loop lock; then stop+destroy the loop; only then is
        // the Shared raw pointer reclaimed.
        unsafe {
            (self.loaded.thread_loop_lock)(self.thread_loop);
            if !self.stream.is_null() {
                (self.loaded.stream_disconnect)(self.stream);
                (self.loaded.stream_destroy)(self.stream);
            }
            if !self.core.is_null() {
                (self.loaded.core_disconnect)(self.core);
            }
            if !self.context.is_null() {
                (self.loaded.context_destroy)(self.context);
            }
            (self.loaded.thread_loop_unlock)(self.thread_loop);
            (self.loaded.thread_loop_stop)(self.thread_loop);
            (self.loaded.thread_loop_destroy)(self.thread_loop);
            // shared Arc drops after this, with no callbacks left.
        }
    }
}

fn unavailable(message: String) -> AudioError {
    AudioError::OutputUnavailable {
        backend: Backend::PipeWire,
        message,
    }
}

pub fn open(config: &OutputConfig) -> Result<NegotiatedOutput, AudioError> {
    let loaded = load()?;
    // pw_init on every open, not Once: after a full teardown
    // (context/loop destroyed) a second open in the same process
    // fails thread-loop creation with "plugin directory
    // undefined" unless pw_init runs again. It is refcounted
    // internally and cheap after the first call.
    // SAFETY: pw_init with null argc/argv is documented.
    unsafe { (loaded.init)(std::ptr::null_mut(), std::ptr::null_mut()) };

    let shared = Arc::new(Shared {
        state: Mutex::new(SharedState {
            stream_state: 0,
            error: None,
            format: None,
            bytes_per_frame: 0,
            passthrough: false,
            pcm_queue: VecDeque::new(),
            burst_queue: VecDeque::new(),
            consumed_frames: 0,
            underrun_frames: 0,
        }),
        space: Condvar::new(),
        loaded: loaded.clone(),
        stream: Mutex::new(std::ptr::null_mut()),
    });
    let mut guard = TeardownGuard {
        loaded: loaded.clone(),
        thread_loop: std::ptr::null_mut(),
        context: std::ptr::null_mut(),
        core: std::ptr::null_mut(),
        stream: std::ptr::null_mut(),
        hook: None,
        events: None,
        armed: true,
    };

    let name = CString::new("telaneutra").expect("static name");
    // SAFETY: thread loop creation with null props.
    let thread_loop = unsafe { (loaded.thread_loop_new)(name.as_ptr(), std::ptr::null()) };
    if thread_loop.is_null() {
        return Err(unavailable("pw_thread_loop_new failed".to_string()));
    }
    guard.thread_loop = thread_loop;
    // SAFETY: starting the loop we just created.
    if unsafe { (loaded.thread_loop_start)(thread_loop) } < 0 {
        return Err(unavailable("pw_thread_loop_start failed".to_string()));
    }

    // SAFETY: loop lock held for context/stream setup, the
    // documented thread-loop protocol.
    unsafe { (loaded.thread_loop_lock)(thread_loop) };
    let setup = setup_locked(&loaded, thread_loop, config, &shared, &mut guard);
    // SAFETY: balancing the lock above.
    unsafe { (loaded.thread_loop_unlock)(thread_loop) };
    setup?;

    // Wait for fixation: format param + paused/streaming, an
    // error state, or timeout (no daemon sink / no session
    // manager to link the stream). Offering IEC 958 can prevent
    // fixation entirely on sinks without passthrough (observed
    // on the null sink: the stream never links), so when
    // fallback is allowed the same stream reconnects PCM-only
    // and the negotiation says so.
    let mut fell_back: Option<PassthroughFormat> = None;
    let parsed = loop {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let outcome = loop {
            let (state, error, format) = {
                let guard_state = shared.lock_state();
                (
                    guard_state.stream_state,
                    guard_state.error.clone(),
                    guard_state.format,
                )
            };
            if state == PW_STREAM_STATE_ERROR {
                break Err(unavailable(format!(
                    "stream error: {}",
                    error.unwrap_or_else(|| "unknown".to_string())
                )));
            }
            if let Some(format) = format
                && (state == PW_STREAM_STATE_PAUSED || state == PW_STREAM_STATE_STREAMING)
            {
                break Ok(format);
            }
            if std::time::Instant::now() >= deadline {
                break Err(unavailable(
                    "no sink linked the stream within 3s (daemon/session manager?)".to_string(),
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        match outcome {
            Ok(format) => break format,
            Err(error) => {
                let Some(codec) = config
                    .passthrough
                    .filter(|_| config.allow_pcm_fallback && fell_back.is_none())
                else {
                    return Err(error);
                };
                fell_back = Some(codec);
                {
                    let mut guard_state = shared.lock_state();
                    guard_state.stream_state = 0;
                    guard_state.error = None;
                    guard_state.format = None;
                    guard_state.bytes_per_frame = 0;
                    guard_state.passthrough = false;
                    guard_state.pcm_queue.clear();
                    guard_state.burst_queue.clear();
                }
                // SAFETY: disconnect + reconnect the same stream
                // under the thread loop lock, PCM pods only.
                let rc = unsafe {
                    (loaded.thread_loop_lock)(thread_loop);
                    (loaded.stream_disconnect)(guard.stream);
                    let rc = connect_stream(&loaded, guard.stream, config, false);
                    (loaded.thread_loop_unlock)(thread_loop);
                    rc
                };
                rc?;
            }
        }
    };

    let mut negotiation = negotiation_from(config, parsed)?;
    if let Some(codec) = fell_back {
        negotiation.reason = format!(
            "sink did not fixate {} passthrough; reconnected PCM-only. {}",
            codec.name(),
            negotiation.reason
        );
    }
    let format = negotiation.format.stream_format();
    guard.armed = false;
    let inner = Inner {
        loaded: loaded.clone(),
        thread_loop: guard.thread_loop,
        context: guard.context,
        core: guard.core,
        stream: guard.stream,
        shared,
        _hook: guard.hook.take().expect("setup registered listener"),
        _events: guard.events.take().expect("setup registered listener"),
        format,
        negotiation: negotiation.clone(),
        written: 0,
        capacity_frames: 65_536,
    };
    let negotiation = inner.negotiation.clone();
    Ok(NegotiatedOutput {
        output: Box::new(PipeWireOutput { inner }),
        negotiation,
    })
}

/// Owns partially-built PipeWire objects until `open` succeeds.
struct TeardownGuard {
    loaded: Arc<Loaded>,
    thread_loop: PwPtr,
    context: PwPtr,
    core: PwPtr,
    stream: PwPtr,
    hook: Option<Box<[u64; 6]>>,
    events: Option<Box<StreamEvents>>,
    armed: bool,
}

impl Drop for TeardownGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // SAFETY: same teardown order as Inner::drop, for the
        // objects that exist so far.
        unsafe {
            if !self.thread_loop.is_null() {
                (self.loaded.thread_loop_lock)(self.thread_loop);
                if !self.stream.is_null() {
                    (self.loaded.stream_disconnect)(self.stream);
                    (self.loaded.stream_destroy)(self.stream);
                }
                if !self.core.is_null() {
                    (self.loaded.core_disconnect)(self.core);
                }
                if !self.context.is_null() {
                    (self.loaded.context_destroy)(self.context);
                }
                (self.loaded.thread_loop_unlock)(self.thread_loop);
                (self.loaded.thread_loop_stop)(self.thread_loop);
                (self.loaded.thread_loop_destroy)(self.thread_loop);
            }
        }
    }
}

fn setup_locked(
    loaded: &Arc<Loaded>,
    thread_loop: PwPtr,
    config: &OutputConfig,
    shared: &Arc<Shared>,
    guard: &mut TeardownGuard,
) -> Result<(), AudioError> {
    // SAFETY: caller holds the thread loop lock.
    let main_loop = unsafe { (loaded.thread_loop_get_loop)(thread_loop) };
    // SAFETY: context on the thread loop, no props/user data.
    let context = unsafe { (loaded.context_new)(main_loop, std::ptr::null_mut(), 0) };
    if context.is_null() {
        return Err(unavailable("pw_context_new failed".to_string()));
    }
    guard.context = context;
    // SAFETY: connecting to the daemon; null core means no
    // daemon (or no permission), a typed refusal.
    let core = unsafe { (loaded.context_connect)(context, std::ptr::null_mut(), 0) };
    if core.is_null() {
        return Err(unavailable(
            "cannot connect to PipeWire daemon (is it running?)".to_string(),
        ));
    }
    guard.core = core;

    // Stream properties. pw_properties_new is variadic
    // key/value pairs terminated by NULL; ownership passes to
    // pw_stream_new.
    let media_type = CString::new("media.type").expect("static");
    let audio = CString::new("Audio").expect("static");
    let media_category = CString::new("media.category").expect("static");
    let playback = CString::new("Playback").expect("static");
    let media_role = CString::new("media.role").expect("static");
    let music = CString::new("Music").expect("static");
    let node_name = CString::new("node.name").expect("static");
    let telaneutra = CString::new("telaneutra").expect("static");
    // SAFETY: variadic key/value pairs, NULL-terminated.
    let props = unsafe {
        (loaded.properties_new)(
            media_type.as_ptr(),
            audio.as_ptr(),
            media_category.as_ptr(),
            playback.as_ptr(),
            media_role.as_ptr(),
            music.as_ptr(),
            node_name.as_ptr(),
            telaneutra.as_ptr(),
            std::ptr::null::<c_char>(),
        )
    };
    if props.is_null() {
        return Err(unavailable("pw_properties_new failed".to_string()));
    }
    if let Some(device) = &config.device {
        let key = CString::new("target.object").expect("static");
        if let Ok(value) = CString::new(device.as_str()) {
            // SAFETY: props is live; set copies both strings.
            unsafe { (loaded.properties_set)(props, key.as_ptr(), value.as_ptr()) };
        }
    }
    let stream_name = CString::new("telaneutra").expect("static");
    // SAFETY: stream on the connected core; takes props ownership.
    let stream = unsafe { (loaded.stream_new)(core, stream_name.as_ptr(), props) };
    if stream.is_null() {
        return Err(unavailable("pw_stream_new failed".to_string()));
    }
    guard.stream = stream;
    *shared.stream.lock().expect("stream lock poisoned") = stream;

    // spa_hook storage: 48 bytes, zeroed, address-stable in Box.
    // Events likewise: PipeWire stores a pointer to the struct.
    let mut hook: Box<[u64; 6]> = Box::new([0; 6]);
    let events = Box::new(StreamEvents {
        version: 2,
        destroy: None,
        state_changed: Some(on_state_changed),
        control_info: None,
        io_changed: None,
        param_changed: Some(on_param_changed),
        add_buffer: None,
        remove_buffer: None,
        process: Some(on_process),
        drained: None,
        command: None,
        trigger_done: None,
    });
    // SAFETY: listener registration; events struct is copied by
    // PipeWire, hook and data outlive the stream (Inner).
    unsafe {
        (loaded.stream_add_listener)(
            stream,
            hook.as_mut_ptr().cast(),
            &*events,
            Arc::as_ptr(shared) as *mut c_void,
        )
    };

    connect_stream(loaded, stream, config, true)?;
    guard.hook = Some(hook);
    guard.events = Some(events);
    Ok(())
}

/// Connect (or reconnect) the stream offering passthrough first
/// and raw PCM second, or PCM only when `offer_passthrough` is
/// false (the fallback retry).
fn connect_stream(
    loaded: &Arc<Loaded>,
    stream: PwPtr,
    config: &OutputConfig,
    offer_passthrough: bool,
) -> Result<(), AudioError> {
    let mut pods: Vec<Vec<u8>> = Vec::new();
    if offer_passthrough && let Some(codec) = config.passthrough {
        pods.push(build_format_pod(config.format, Some(codec)));
    }
    if config.passthrough.is_none() || config.allow_pcm_fallback || !offer_passthrough {
        pods.push(build_format_pod(config.format, None));
    }
    let pod_ptrs: Vec<*const u8> = pods.iter().map(|pod| pod.as_ptr()).collect();
    // SAFETY: connect with the offered EnumFormat pods; PipeWire
    // copies what it needs during the call. Caller holds the
    // thread loop lock.
    let rc = unsafe {
        (loaded.stream_connect)(
            stream,
            PW_DIRECTION_OUTPUT,
            PW_ID_ANY,
            PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
            pod_ptrs.as_ptr(),
            pod_ptrs.len() as u32,
        )
    };
    if rc < 0 {
        return Err(AudioError::OutputFailed {
            backend: Backend::PipeWire,
            code: rc,
            message: "pw_stream_connect failed".to_string(),
        });
    }
    Ok(())
}

fn negotiation_from(
    config: &OutputConfig,
    parsed: ParsedFormat,
) -> Result<Negotiation, AudioError> {
    if parsed.iec958 {
        let codec = parsed
            .codec
            .ok_or_else(|| unavailable("sink fixated IEC 958 without a known codec".to_string()))?;
        if config.passthrough != Some(codec) {
            return Err(unavailable(format!(
                "sink fixated {} passthrough, which was not requested",
                codec.name()
            )));
        }
        return Ok(Negotiation {
            format: NegotiatedFormat::Passthrough {
                codec,
                carrier: codec.carrier(),
                exclusive: false,
            },
            reason: format!(
                "PipeWire sink declared {} IEC 958 passthrough",
                codec.name()
            ),
        });
    }
    if let Some(codec) = config.passthrough
        && !config.allow_pcm_fallback
    {
        return Err(unavailable(format!(
            "sink does not declare {} passthrough; fixated raw PCM",
            codec.name()
        )));
    }
    let format = StreamFormat::new(parsed.sample_rate, parsed.channels).map_err(|_| {
        unavailable(format!(
            "sink fixated out-of-range PCM {} Hz/{}ch",
            parsed.sample_rate, parsed.channels
        ))
    })?;
    let reason = match config.passthrough {
        Some(codec) => format!(
            "sink does not declare {} passthrough; decoding to PCM at {} Hz/{}ch",
            codec.name(),
            format.sample_rate(),
            format.channels()
        ),
        None => format!(
            "PipeWire fixated raw PCM at {} Hz/{}ch",
            format.sample_rate(),
            format.channels()
        ),
    };
    Ok(Negotiation {
        format: NegotiatedFormat::Pcm {
            format,
            converted: format != config.format,
        },
        reason,
    })
}

impl Inner {
    fn shared(&self) -> &Shared {
        &self.shared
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
            NegotiatedFormat::Pcm { .. } => PassthroughSupport::Negotiable(&PassthroughFormat::ALL),
        }
    }

    pub fn write_pcm(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        if self.negotiation.format.is_passthrough() {
            return Err(AudioError::OutputFailed {
                backend: Backend::PipeWire,
                code: 0,
                message: "PCM write on a passthrough-negotiated output".to_string(),
            });
        }
        let channels = self.format.samples_per_frame();
        let total = samples.len() / channels;
        let shared = self.shared();
        let mut guard = shared.lock_state();
        let mut done = 0usize;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while done < total {
            let queued = guard.pcm_queue.len() / channels;
            let space = self.capacity_frames.saturating_sub(queued);
            if space == 0 {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                let (next, _) = shared
                    .space
                    .wait_timeout(guard, std::time::Duration::from_millis(10))
                    .expect("shared state poisoned");
                guard = next;
                continue;
            }
            let take = space.min(total - done);
            guard.pcm_queue.extend(
                samples[done * channels..(done + take) * channels]
                    .iter()
                    .copied(),
            );
            done += take;
        }
        drop(guard);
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
                    backend: Backend::PipeWire,
                    format,
                });
            }
        };
        let burst = frame_burst(format, frame)?;
        let shared = self.shared();
        let mut guard = shared.lock_state();
        let capacity_bytes = self.capacity_frames * carrier.channels as usize * 2;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while guard.burst_queue.len() + burst.len() > capacity_bytes
            && std::time::Instant::now() < deadline
        {
            let (next, _) = shared
                .space
                .wait_timeout(guard, std::time::Duration::from_millis(10))
                .expect("shared state poisoned");
            guard = next;
        }
        guard.burst_queue.extend(burst.iter().copied());
        drop(guard);
        self.written += carrier.burst_frames() as u64;
        Ok(carrier.burst_frames())
    }

    fn pw_time(&self) -> Option<PwTime> {
        let mut time = PwTime::default();
        // SAFETY: get_time_n under the thread loop lock, the
        // documented way to read stream time from another thread.
        let rc = unsafe {
            (self.loaded.thread_loop_lock)(self.thread_loop);
            let rc =
                (self.loaded.get_time_n)(self.stream, &mut time, std::mem::size_of::<PwTime>());
            (self.loaded.thread_loop_unlock)(self.thread_loop);
            rc
        };
        if rc < 0 { None } else { Some(time) }
    }

    pub fn latency_frames(&self) -> u64 {
        let queued = {
            let guard = self.shared().lock_state();
            match self.negotiation.format {
                NegotiatedFormat::Passthrough { carrier, .. } => {
                    (guard.burst_queue.len() / (carrier.channels as usize * 2)) as u64
                }
                NegotiatedFormat::Pcm { .. } => {
                    (guard.pcm_queue.len() / self.format.samples_per_frame()) as u64
                }
            }
        };
        let device = self.pw_time().map(|time| {
            let delay_frames = ticks_to_frames(time.delay, &time, self.format.sample_rate());
            time.queued + time.buffered + delay_frames.max(0) as u64
        });
        queued + device.unwrap_or(0)
    }

    pub fn device_clock(&self) -> Option<DeviceClockSample> {
        let time = self.pw_time()?;
        if time.rate_num == 0 || time.rate_denom == 0 {
            return None;
        }
        let tick_frames = ticks_to_frames(time.ticks as i64, &time, self.format.sample_rate());
        let delay_frames = ticks_to_frames(time.delay, &time, self.format.sample_rate());
        let position = tick_frames
            .saturating_sub(time.queued as i64)
            .saturating_sub(time.buffered as i64)
            .saturating_sub(delay_frames)
            .max(0) as u64;
        Some(DeviceClockSample {
            position_frames: position,
            host_nanos: time.now,
            latency_frames: self.latency_frames(),
            sample_rate: self.format.sample_rate(),
        })
    }

    pub fn flush(&mut self) -> Result<(), AudioError> {
        // Discard everything not yet handed to the graph; frames
        // already in PipeWire buffers (at most one quantum) still
        // play out. Discarded frames count as consumed so a later
        // drain does not wait for audio that will never render.
        let shared = self.shared();
        let mut guard = shared.lock_state();
        guard.pcm_queue.clear();
        guard.burst_queue.clear();
        guard.consumed_frames = guard.consumed_frames.max(self.written);
        drop(guard);
        shared.space.notify_all();
        Ok(())
    }

    pub fn drain(&mut self) -> Result<(), AudioError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let (queued, consumed) = {
                let guard = self.shared().lock_state();
                (
                    guard.pcm_queue.len() + guard.burst_queue.len(),
                    guard.consumed_frames,
                )
            };
            if queued == 0 && consumed >= self.written {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// Convert graph ticks (at `time.rate` seconds per tick) to
/// stream frames at `sample_rate`.
fn ticks_to_frames(ticks: i64, time: &PwTime, sample_rate: u32) -> i64 {
    if time.rate_denom == 0 {
        return 0;
    }
    (ticks as i128 * time.rate_num as i128 * sample_rate as i128 / time.rate_denom as i128) as i64
}

// c_uint is part of the FFI surface documentation (direction /
// flags are C enums); keep the import honest.
#[allow(dead_code)]
type _CEnum = c_uint;
