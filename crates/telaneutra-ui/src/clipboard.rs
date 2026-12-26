//! System clipboard for the shell, thin FFI only, no new crates.
//!
//! risco (pinned rev) deliberately keeps clipboard out of the core
//! and lends the native handle for exactly this suite; its
//! `external` example is the reference consumer. This module is
//! that pattern adapted to the app: Wayland `wl_data_device` on
//! the window connection, Win32 clipboard on the HWND, and an X11
//! selection fallback (dlopen'ed libX11, owner thread) for X11
//! sessions / XWayland desktops where the Wayland selection is not
//! reachable. Paste is capped at 1 MiB; fields cap further.
//!
//! All calls run on the window thread between `wait` calls, per
//! the `NativeHandle` contract. The app state never sees this
//! module: copy leaves as `Command::SetClipboard`, paste enters as
//! `Input::InsertText`, so headless tests drive a fake.

use risco::NativeHandle;

/// Clipboard boundary the shell routes through. The system
/// implementation is [`SystemClipboard`]; tests use
/// [`FakeClipboard`].
pub trait Clipboard {
    /// Write text; false when no clipboard was reachable.
    fn copy(&self, text: &str) -> bool;
    /// Read text, when the clipboard holds some.
    fn paste(&self) -> Option<String>;
}

/// In-memory clipboard for headless interaction tests.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct FakeClipboard {
    text: std::cell::RefCell<Option<String>>,
}

#[cfg(test)]
impl FakeClipboard {
    /// Fake preloaded with `text` (a paste source).
    #[must_use]
    pub fn with_text(text: &str) -> Self {
        Self {
            text: std::cell::RefCell::new(Some(text.to_owned())),
        }
    }
}

#[cfg(test)]
impl Clipboard for FakeClipboard {
    fn copy(&self, text: &str) -> bool {
        *self.text.borrow_mut() = Some(text.to_owned());
        true
    }

    fn paste(&self) -> Option<String> {
        self.text.borrow().clone()
    }
}

/// The real clipboard, built from the window's native handle.
pub struct SystemClipboard {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    inner: Inner,
    #[cfg(target_os = "linux")]
    x11: x11::X11Clipboard,
}

impl SystemClipboard {
    /// Build from the borrowed native handle. Wayland globals bind
    /// lazily through the registry; the first copy needs a serial
    /// from a keyboard/pointer event, which any Ctrl+C press is.
    #[must_use]
    pub fn new(handle: NativeHandle<'_>) -> Self {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            Self {
                inner: Inner::new(handle),
                #[cfg(target_os = "linux")]
                x11: x11::X11Clipboard::new(),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = handle;
            Self {}
        }
    }
}

impl Clipboard for SystemClipboard {
    fn copy(&self, text: &str) -> bool {
        #[cfg(target_os = "linux")]
        {
            // Wayland first (the window's own selection); X11
            // fallback owns the X selection for X11 apps/session.
            self.inner.copy(text) || self.x11.copy(text)
        }
        #[cfg(target_os = "windows")]
        {
            self.inner.copy(text)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = text;
            false
        }
    }

    fn paste(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            self.inner.paste().or_else(|| self.x11.paste())
        }
        #[cfg(target_os = "windows")]
        {
            self.inner.paste()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            None
        }
    }
}

impl Drop for SystemClipboard {
    fn drop(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        self.inner.destroy_all();
    }
}

#[cfg(target_os = "linux")]
type Inner = wayland::WlClipboard;
#[cfg(target_os = "windows")]
type Inner = win32::WinClipboard;

#[cfg(target_os = "linux")]
mod wayland {
    use risco::NativeHandle;
    use std::{
        cell::RefCell,
        ffi::{CStr, CString, c_char, c_void},
        ptr::{null, null_mut},
        rc::Rc,
    };

    type Ptr = *mut c_void;
    type Dispatch =
        unsafe extern "C" fn(*const c_void, Ptr, u32, *const Message, *const Argument) -> i32;

    #[repr(C)]
    struct Message {
        name: *const c_char,
        signature: *const c_char,
        types: *const *const Interface,
    }

    #[repr(C)]
    struct Interface {
        name: *const c_char,
        version: i32,
        methods_len: i32,
        methods: *const Message,
        events_len: i32,
        events: *const Message,
    }

    // SAFETY: Protocol descriptors here reference only immutable
    // static data, as in the core backend.
    unsafe impl Sync for Interface {}
    unsafe impl Sync for Message {}

    #[repr(C)]
    union Argument {
        int: i32,
        uint: u32,
        fixed: i32,
        string: *const c_char,
        object: Ptr,
        array: *mut c_void,
        fd: i32,
    }

    const fn msg(name: &'static CStr, signature: &'static CStr) -> Message {
        Message {
            name: name.as_ptr(),
            signature: signature.as_ptr(),
            types: [null(); 4].as_ptr(),
        }
    }

    const DESTROY: Message = msg(c"destroy", c"");

    static SOURCE: Interface = interface(
        c"wl_data_source",
        &[msg(c"offer", c"s"), DESTROY, msg(c"set_actions", c"u")],
        &[
            msg(c"target", c"s"),
            msg(c"send", c"sh"),
            msg(c"cancelled", c""),
            msg(c"dnd_drop_performed", c""),
            msg(c"dnd_finished", c""),
            msg(c"action", c"u"),
        ],
    );
    static SOURCE_TYPES: [&Interface; 1] = [&SOURCE];
    static OFFER: Interface = interface(
        c"wl_data_offer",
        &[
            msg(c"accept", c"us"),
            msg(c"receive", c"sh"),
            DESTROY,
            msg(c"finish", c""),
            msg(c"set_actions", c"uu"),
        ],
        &[
            msg(c"offer", c"s"),
            msg(c"source_actions", c"u"),
            msg(c"action", c"u"),
        ],
    );
    static OFFER_TYPES: [&Interface; 1] = [&OFFER];
    static DEVICE: Interface = interface(
        c"wl_data_device",
        &[
            msg(c"start_drag", c"oous"),
            Message {
                types: SOURCE_TYPES.as_ptr().cast(),
                ..msg(c"set_selection", c"ou")
            },
            msg(c"release", c""),
        ],
        &[
            Message {
                types: OFFER_TYPES.as_ptr().cast(),
                ..msg(c"data_offer", c"n")
            },
            Message {
                types: ENTER_TYPES.as_ptr().cast(),
                ..msg(c"enter", c"uoffo")
            },
            msg(c"leave", c""),
            msg(c"motion", c"uff"),
            msg(c"drop", c""),
            Message {
                types: SELECTION_TYPES.as_ptr().cast(),
                ..msg(c"selection", c"?o")
            },
        ],
    );
    static DEVICE_TYPES: [&Interface; 2] = [&DEVICE, unsafe { &wl_seat_interface }];
    // The enter event carries objects at argument positions 1 and
    // 4, and libwayland indexes this table by argument position.
    static ENTER_TYPES: [&Interface; 5] = [
        &DEVICE,
        unsafe { &wl_surface_interface },
        &DEVICE,
        &DEVICE,
        &OFFER,
    ];
    static SELECTION_TYPES: [&Interface; 1] = [&OFFER];
    static MANAGER: Interface = interface(
        c"wl_data_device_manager",
        &[
            Message {
                types: SOURCE_TYPES.as_ptr().cast(),
                ..msg(c"create_data_source", c"n")
            },
            Message {
                types: DEVICE_TYPES.as_ptr().cast(),
                ..msg(c"get_data_device", c"no")
            },
            msg(c"release", c""),
        ],
        &[],
    );

    const fn interface(
        name: &'static CStr,
        methods: &'static [Message],
        events: &'static [Message],
    ) -> Interface {
        Interface {
            name: name.as_ptr(),
            version: 1,
            methods_len: methods.len() as i32,
            methods: methods.as_ptr(),
            events_len: events.len() as i32,
            events: events.as_ptr(),
        }
    }

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    #[link(name = "wayland-client")]
    unsafe extern "C" {
        static wl_registry_interface: Interface;
        static wl_surface_interface: Interface;
        static wl_seat_interface: Interface;
        static wl_keyboard_interface: Interface;
        static wl_pointer_interface: Interface;
        fn wl_display_roundtrip(display: Ptr) -> i32;
        fn wl_proxy_destroy(proxy: Ptr);
        fn wl_proxy_add_dispatcher(
            proxy: Ptr,
            cb: Dispatch,
            state: *const c_void,
            data: Ptr,
        ) -> i32;
        fn wl_proxy_marshal_flags(
            proxy: Ptr,
            op: u32,
            iface: *const Interface,
            version: u32,
            flags: u32,
            ...
        ) -> Ptr;
        fn pipe(fds: *mut i32) -> i32;
        fn read(fd: i32, buffer: *mut c_void, count: usize) -> isize;
        fn write(fd: i32, buffer: *const c_void, count: usize) -> isize;
        fn close(fd: i32) -> i32;
        fn poll(fds: *mut PollFd, count: usize, timeout_ms: i32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }

    const TEXT_MIME: &CStr = c"text/plain;charset=utf-8";
    const ACCEPTED_MIMES: [&CStr; 3] = [TEXT_MIME, c"text/plain", c"UTF8_STRING"];
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;
    const O_NONBLOCK: i32 = 0o4000;
    const POLLIN: i16 = 1;

    struct WlInner {
        display: Ptr,
        registry: Ptr,
        seat: Ptr,
        keyboard: Ptr,
        pointer: Ptr,
        manager: Ptr,
        manager_version: u32,
        device: Ptr,
        source: Ptr,
        offer: Ptr,
        serial: u32,
        paste_mime: Option<String>,
        payload: String,
    }

    /// Clipboard state lives behind a `RefCell` because paste
    /// roundtrips the display, which re-enters the dispatcher
    /// while no borrow is held.
    pub struct WlClipboard {
        inner: Rc<RefCell<WlInner>>,
    }

    impl WlClipboard {
        pub fn new(handle: NativeHandle<'_>) -> Self {
            let NativeHandle::Wayland { display, .. } = handle;
            let inner = Rc::new(RefCell::new(WlInner {
                display,
                registry: null_mut(),
                seat: null_mut(),
                keyboard: null_mut(),
                pointer: null_mut(),
                manager: null_mut(),
                manager_version: 1,
                device: null_mut(),
                source: null_mut(),
                offer: null_mut(),
                serial: 0,
                paste_mime: None,
                payload: String::new(),
            }));
            let this = Self { inner };
            let data = this.data();
            let mut inner = this.inner.borrow_mut();
            // SAFETY: The display comes from the borrowed handle and
            // the registry proxy belongs to this connection.
            unsafe {
                let registry = wl_proxy_marshal_flags(
                    display,
                    1,
                    &wl_registry_interface,
                    1,
                    0,
                    null_mut::<c_void>(),
                );
                inner.registry = registry;
                watch(registry, data);
                inner.maybe_device(data);
            }
            drop(inner);
            this
        }

        fn data(&self) -> *const c_void {
            Rc::as_ptr(&self.inner).cast::<c_void>()
        }

        pub fn copy(&self, text: &str) -> bool {
            let mut inner = self.inner.borrow_mut();
            if inner.manager.is_null() || inner.device.is_null() || inner.serial == 0 {
                return false;
            }
            inner.payload.clear();
            inner.payload.push_str(text);
            let version = inner.manager_version;
            let data = self.data();
            // SAFETY: The manager, device and new source belong to
            // this connection on the window thread. Marshaling only
            // queues requests, so no dispatch re-enters here.
            unsafe {
                if !inner.source.is_null() {
                    wl_proxy_destroy(inner.source);
                    inner.source = null_mut();
                }
                let source = wl_proxy_marshal_flags(
                    inner.manager,
                    0,
                    &SOURCE,
                    version,
                    0,
                    null_mut::<c_void>(),
                );
                inner.source = source;
                watch(source, data);
                // No set_actions here. The protocol restricts that
                // request to drag-and-drop sources, and this source
                // owns the clipboard selection instead. Like the
                // set_selection below, offer constructs nothing, so
                // its interface argument stays null.
                wl_proxy_marshal_flags(source, 0, null(), version, 0, TEXT_MIME.as_ptr());
                wl_proxy_marshal_flags(inner.device, 1, null(), version, 0, source, inner.serial);
            }
            true
        }

        pub fn paste(&self) -> Option<String> {
            let (display, offer, mime) = {
                let inner = self.inner.borrow();
                if inner.offer.is_null() {
                    return None;
                }
                (inner.display, inner.offer, inner.paste_mime.clone()?)
            };
            let mime = CString::new(mime).ok()?;
            let mut fds = [0i32; 2];
            // SAFETY: pipe writes two descriptors into owned storage.
            if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
                return None;
            }
            // SAFETY: The offer belongs to this connection. The
            // borrow drops before the roundtrip, which flushes the
            // receive request and dispatches the owner's send. The
            // owner writes to the pipe and closes its end.
            unsafe {
                {
                    let inner = self.inner.borrow();
                    wl_proxy_marshal_flags(
                        offer,
                        1,
                        null(),
                        inner.manager_version,
                        0,
                        mime.as_ptr(),
                        fds[1],
                    );
                }
                close(fds[1]);
                if wl_display_roundtrip(display) < 0 {
                    close(fds[0]);
                    return None;
                }
            }
            let text = self.read_paste_pipe(fds[0]);
            // SAFETY: fds[0] is the open pipe read end.
            unsafe { close(fds[0]) };
            // The offer stays for a repeated paste of the same
            // selection. The next selection event replaces it.
            String::from_utf8(text).ok()
        }

        /// Read one paste reply. The owner closes its end after
        /// sending, as the protocol requires. Our own remainder, if
        /// any, streams from the writer thread the send handler
        /// spawned. A one second idle gap bounds a silent owner so
        /// the window thread cannot hang here.
        fn read_paste_pipe(&self, fd: i32) -> Vec<u8> {
            let mut bytes = Vec::new();
            // SAFETY: fcntl reads and sets this descriptor's flags.
            unsafe {
                let flags = fcntl(fd, F_GETFL);
                if flags >= 0 {
                    fcntl(fd, F_SETFL, flags | O_NONBLOCK);
                }
            }
            let mut eof = false;
            let mut idle_polls = 0u32;
            while !eof {
                let mut pfd = PollFd {
                    fd,
                    events: POLLIN,
                    revents: 0,
                };
                // SAFETY: pfd is owned storage the kernel fills.
                let ready = unsafe { poll(&mut pfd, 1, 10) };
                let mut progressed = false;
                if ready > 0 && pfd.revents & POLLIN != 0 {
                    loop {
                        let mut chunk = [0u8; 256];
                        // SAFETY: chunk is owned writable storage.
                        let read_now = unsafe { read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                        match read_now {
                            1.. => {
                                progressed = true;
                                bytes.extend_from_slice(&chunk[..read_now as usize]);
                                if bytes.len() > 1_048_576 {
                                    eof = true;
                                    break;
                                }
                            }
                            0 => {
                                eof = true;
                                break;
                            }
                            _ => break,
                        }
                    }
                }
                if progressed {
                    idle_polls = 0;
                } else {
                    idle_polls += 1;
                    if idle_polls >= 100 {
                        break;
                    }
                }
            }
            bytes
        }

        pub fn destroy_all(&self) {
            let mut inner = self.inner.borrow_mut();
            let proxies = [
                std::mem::replace(&mut inner.source, null_mut()),
                std::mem::replace(&mut inner.offer, null_mut()),
                std::mem::replace(&mut inner.device, null_mut()),
                std::mem::replace(&mut inner.keyboard, null_mut()),
                std::mem::replace(&mut inner.pointer, null_mut()),
                std::mem::replace(&mut inner.seat, null_mut()),
                std::mem::replace(&mut inner.manager, null_mut()),
                std::mem::replace(&mut inner.registry, null_mut()),
            ];
            for proxy in proxies {
                if !proxy.is_null() {
                    // SAFETY: Every proxy here was created by this
                    // clipboard on the display from the handle.
                    unsafe { wl_proxy_destroy(proxy) };
                }
            }
            inner.paste_mime = None;
        }
    }

    impl Drop for WlClipboard {
        fn drop(&mut self) {
            self.destroy_all();
        }
    }

    impl WlInner {
        fn clear_offer(&mut self) {
            if !self.offer.is_null() {
                // SAFETY: The offer belongs to this connection.
                unsafe { wl_proxy_destroy(self.offer) };
                self.offer = null_mut();
            }
            self.paste_mime = None;
        }

        fn maybe_device(&mut self, data: *const c_void) {
            if !self.device.is_null() || self.manager.is_null() || self.seat.is_null() {
                return;
            }
            // SAFETY: The manager and seat belong to this connection.
            unsafe {
                let device = wl_proxy_marshal_flags(
                    self.manager,
                    1,
                    &DEVICE,
                    self.manager_version,
                    0,
                    null_mut::<c_void>(),
                    self.seat,
                );
                self.device = device;
                watch(device, data);
            }
        }
    }

    // SAFETY: Every proxy passed here belongs to the clipboard's
    // connection, and the cell outlives every watched proxy.
    unsafe fn watch(proxy: Ptr, data: *const c_void) {
        if !proxy.is_null() {
            // SAFETY: The caller contract covers the proxy and data.
            unsafe { wl_proxy_add_dispatcher(proxy, dispatch, data, null_mut()) };
        }
    }

    // SAFETY: libwayland passes argument arrays matching the wire
    // signature of each event handled below, and the state pointer
    // is the clipboard cell for every watched proxy.
    unsafe extern "C" fn dispatch(
        data: *const c_void,
        object: Ptr,
        op: u32,
        _: *const Message,
        args: *const Argument,
    ) -> i32 {
        // SAFETY: The caller contract covers the data pointer. The
        // cell stays alive in the clipboard the loop owns, and no
        // borrow is held across a nested dispatch.
        let cell = unsafe { &*data.cast_mut().cast::<RefCell<WlInner>>() };
        let mut clip = cell.borrow_mut();
        unsafe {
            if object == clip.registry {
                if op == 0 {
                    let name = CStr::from_ptr((*args.add(1)).string).to_bytes();
                    let global = (*args).uint;
                    let advertised = (*args.add(2)).uint;
                    let version = if name == b"wl_data_device_manager" {
                        advertised.clamp(1, 3)
                    } else {
                        1
                    };
                    let (slot, iface) = match name {
                        b"wl_seat" => (&mut clip.seat, &wl_seat_interface),
                        b"wl_data_device_manager" => (&mut clip.manager, &MANAGER),
                        _ => return 0,
                    };
                    if slot.is_null() {
                        let proxy = wl_proxy_marshal_flags(
                            object,
                            0,
                            iface,
                            version,
                            0,
                            global,
                            iface.name,
                            version,
                            null_mut::<c_void>(),
                        );
                        *slot = proxy;
                        watch(proxy, data);
                        if name == b"wl_data_device_manager" {
                            clip.manager_version = version;
                        }
                        clip.maybe_device(data);
                    }
                }
            } else if object == clip.seat {
                if op == 0 {
                    let capabilities = (*args).uint;
                    if capabilities & 1 != 0 && clip.pointer.is_null() {
                        let pointer = wl_proxy_marshal_flags(
                            object,
                            0,
                            &wl_pointer_interface,
                            1,
                            0,
                            null_mut::<c_void>(),
                        );
                        clip.pointer = pointer;
                        watch(pointer, data);
                    }
                    if capabilities & 2 != 0 && clip.keyboard.is_null() {
                        let keyboard = wl_proxy_marshal_flags(
                            object,
                            1,
                            &wl_keyboard_interface,
                            1,
                            0,
                            null_mut::<c_void>(),
                        );
                        clip.keyboard = keyboard;
                        watch(keyboard, data);
                    }
                }
            } else if object == clip.keyboard {
                // Opcode 1 is enter and opcode 3 is key. Both carry
                // their serial first. Opcode 0 is the keymap, whose
                // first argument is a format, not a serial.
                if op == 1 || op == 3 {
                    clip.serial = (*args).uint;
                }
            } else if !clip.pointer.is_null() && object == clip.pointer {
                if op == 3 {
                    // Button serial first, timestamp second.
                    clip.serial = (*args).uint;
                }
            } else if object == clip.device {
                match op {
                    0 => {
                        clip.clear_offer();
                        clip.offer = (*args).object;
                        watch(clip.offer, data);
                    }
                    5 => {
                        let offered = (*args).object;
                        if offered.is_null() {
                            clip.clear_offer();
                        } else if offered != clip.offer {
                            clip.clear_offer();
                            clip.offer = offered;
                            watch(clip.offer, data);
                        }
                    }
                    _ => {}
                }
            } else if !clip.offer.is_null() && object == clip.offer {
                if op == 0 {
                    // An unsupported mime listed after a supported
                    // one must not erase it. Only replacing or
                    // removing the offer clears the kept mime.
                    let mime = (*args).string;
                    if !mime.is_null() {
                        let text = CStr::from_ptr(mime);
                        if let Some(accepted) = ACCEPTED_MIMES
                            .iter()
                            .find(|accepted| accepted.to_bytes() == text.to_bytes())
                        {
                            clip.paste_mime = Some(accepted.to_string_lossy().into_owned());
                        }
                    }
                }
            } else if !clip.source.is_null() && object == clip.source {
                match op {
                    1 => {
                        // Write only what fits without blocking.
                        // A payload larger than the pipe would
                        // deadlock against a paste that waits for
                        // this dispatch to return before draining.
                        let fd = (*args.add(1)).fd;
                        let flags = fcntl(fd, F_GETFL);
                        if flags >= 0 {
                            fcntl(fd, F_SETFL, flags | O_NONBLOCK);
                        }
                        let mut offset = 0usize;
                        loop {
                            let left = &clip.payload.as_bytes()[offset..];
                            if left.is_empty() {
                                close(fd);
                                break;
                            }
                            let written = write(fd, left.as_ptr().cast(), left.len());
                            if written <= 0 {
                                // The pipe is full. A writer thread
                                // owns the remainder and this
                                // descriptor from here, for our own
                                // paste and for other applications
                                // alike, while dispatch returns and
                                // the read side drains.
                                let rest = clip.payload.as_bytes()[offset..].to_vec();
                                let spawned = std::thread::Builder::new()
                                    .name("clipboard-writer".into())
                                    .spawn(move || {
                                        let mut left = rest.as_slice();
                                        while !left.is_empty() {
                                            let done = write(fd, left.as_ptr().cast(), left.len());
                                            if done <= 0 {
                                                break;
                                            }
                                            left = &left[done as usize..];
                                        }
                                        close(fd);
                                    })
                                    .is_ok();
                                if !spawned {
                                    close(fd);
                                }
                                break;
                            }
                            offset += written as usize;
                        }
                    }
                    2 => {
                        let source = std::mem::replace(&mut clip.source, null_mut());
                        wl_proxy_destroy(source);
                    }
                    _ => {}
                }
            }
        }
        0
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use risco::NativeHandle;
    use std::ffi::c_void;

    type Handle = *mut c_void;
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(owner: Handle) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, data: Handle) -> Handle;
        fn GetClipboardData(format: u32) -> Handle;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
        fn GlobalLock(data: Handle) -> *mut u8;
        fn GlobalUnlock(data: Handle) -> i32;
        fn GlobalFree(data: Handle) -> Handle;
        fn GlobalSize(data: Handle) -> usize;
    }

    pub struct WinClipboard {
        pub hwnd: Handle,
    }

    impl WinClipboard {
        pub fn new(handle: NativeHandle<'_>) -> Self {
            let NativeHandle::Win32 { hwnd, .. } = handle;
            Self { hwnd }
        }

        pub fn copy(&self, text: &str) -> bool {
            let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: Every call below takes documented values. The
            // allocation is filled before the clipboard opens, so a
            // failure here leaves the previous contents in place.
            // After SetClipboardData takes ownership, failure frees
            // the block again.
            unsafe {
                let data = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2);
                if data.is_null() {
                    return false;
                }
                let locked = GlobalLock(data);
                if locked.is_null() {
                    GlobalFree(data);
                    return false;
                }
                let target = std::slice::from_raw_parts_mut(locked.cast::<u16>(), units.len());
                target.copy_from_slice(&units);
                GlobalUnlock(data);
                if OpenClipboard(self.hwnd) == 0 {
                    GlobalFree(data);
                    return false;
                }
                // Zero is also the success return when the clipboard
                // held nothing, so only the SetClipboardData result
                // decides failure.
                EmptyClipboard();
                let ok = !SetClipboardData(CF_UNICODETEXT, data).is_null();
                if !ok {
                    GlobalFree(data);
                }
                CloseClipboard();
                ok
            }
        }

        pub fn paste(&self) -> Option<String> {
            // SAFETY: Every call below takes documented values, and
            // the lock is released before the clipboard closes.
            unsafe {
                if OpenClipboard(self.hwnd) == 0 {
                    return None;
                }
                if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                    CloseClipboard();
                    return None;
                }
                let data = GetClipboardData(CF_UNICODETEXT);
                if data.is_null() {
                    CloseClipboard();
                    return None;
                }
                let size = GlobalSize(data);
                let locked = GlobalLock(data);
                if locked.is_null() {
                    CloseClipboard();
                    return None;
                }
                let count = (size / 2).min(524_288);
                let words = std::slice::from_raw_parts(locked.cast::<u16>(), count);
                let end = words.iter().position(|&unit| unit == 0).unwrap_or(count);
                let text = String::from_utf16(&words[..end]).ok();
                GlobalUnlock(data);
                CloseClipboard();
                text
            }
        }

        pub fn destroy_all(&self) {}
    }
}

/// X11 selection fallback via dlopen'ed libX11: no link-time
/// dependency, no crate. Paste converts the CLIPBOARD selection;
/// copy spawns an owner thread that serves SelectionRequest until
/// another app takes ownership or a newer copy replaces it.
#[cfg(target_os = "linux")]
mod x11 {
    use std::ffi::{CStr, c_char, c_int, c_uchar, c_ulong, c_void};
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    type Display = c_void;
    type Window = c_ulong;
    type Atom = c_ulong;
    type Time = c_ulong;

    const XA_STRING: Atom = 31;
    const PROP_MODE_REPLACE: c_int = 0;
    const SELECTION_CLEAR: c_int = 29;
    const SELECTION_REQUEST: c_int = 30;
    const SELECTION_NOTIFY: c_int = 31;
    const CURRENT_TIME: Time = 0;
    const MAX_PASTE_BYTES: usize = 1_048_576;

    /// XEvent is a 192-byte union on 64-bit libX11; the selection
    /// events share the field offsets read below.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XEvent {
        words: [c_ulong; 24],
    }

    impl XEvent {
        fn kind(&self) -> c_int {
            self.words[0] as c_int
        }
        fn word(&self, index: usize) -> c_ulong {
            self.words[index]
        }
    }

    struct Lib {
        open_display: unsafe extern "C" fn(*const c_char) -> *mut Display,
        close_display: unsafe extern "C" fn(*mut Display) -> c_int,
        root_window: unsafe extern "C" fn(*mut Display, c_int) -> Window,
        create_simple_window: unsafe extern "C" fn(
            *mut Display,
            Window,
            c_int,
            c_int,
            u32,
            u32,
            u32,
            c_ulong,
            c_ulong,
        ) -> Window,
        destroy_window: unsafe extern "C" fn(*mut Display, Window) -> c_int,
        intern_atom: unsafe extern "C" fn(*mut Display, *const c_char, c_int) -> Atom,
        set_selection_owner: unsafe extern "C" fn(*mut Display, Atom, Window, Time) -> c_int,
        get_selection_owner: unsafe extern "C" fn(*mut Display, Atom) -> Window,
        convert_selection:
            unsafe extern "C" fn(*mut Display, Atom, Atom, Atom, Window, Time) -> c_int,
        next_event: unsafe extern "C" fn(*mut Display, *mut XEvent) -> c_int,
        pending: unsafe extern "C" fn(*mut Display) -> c_int,
        connection_number: unsafe extern "C" fn(*mut Display) -> c_int,
        get_window_property: unsafe extern "C" fn(
            *mut Display,
            Window,
            Atom,
            i64,
            i64,
            c_int,
            Atom,
            *mut Atom,
            *mut c_int,
            *mut c_ulong,
            *mut c_ulong,
            *mut *mut c_uchar,
        ) -> c_int,
        change_property: unsafe extern "C" fn(
            *mut Display,
            Window,
            Atom,
            Atom,
            c_int,
            c_int,
            *const c_uchar,
            c_int,
        ) -> c_int,
        delete_property: unsafe extern "C" fn(*mut Display, Window, Atom) -> c_int,
        send_event: unsafe extern "C" fn(*mut Display, Window, c_int, i64, *mut XEvent) -> c_int,
        flush: unsafe extern "C" fn(*mut Display) -> c_int,
        free: unsafe extern "C" fn(*mut c_void) -> c_int,
    }

    // SAFETY: function pointers into libX11, loaded once, callable
    // from the owner thread and the window thread; each Display is
    // only used by the thread that opened it.
    unsafe impl Send for Lib {}
    unsafe impl Sync for Lib {}

    // dlsym returns an untyped pointer; each field type is the
    // documented libX11 signature, so annotations would only
    // repeat the struct definition.
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> Option<&'static Lib> {
        use std::sync::OnceLock;
        static LIB: OnceLock<Option<Lib>> = OnceLock::new();
        LIB.get_or_init(|| unsafe {
            let handle = dlopen(c"libX11.so.6".as_ptr(), 2);
            if handle.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let ptr = dlsym(handle, concat!($name, "\0").as_ptr().cast());
                    if ptr.is_null() {
                        return None;
                    }
                    std::mem::transmute(ptr)
                }};
            }
            Some(Lib {
                open_display: sym!("XOpenDisplay"),
                close_display: sym!("XCloseDisplay"),
                root_window: sym!("XRootWindow"),
                create_simple_window: sym!("XCreateSimpleWindow"),
                destroy_window: sym!("XDestroyWindow"),
                intern_atom: sym!("XInternAtom"),
                set_selection_owner: sym!("XSetSelectionOwner"),
                get_selection_owner: sym!("XGetSelectionOwner"),
                convert_selection: sym!("XConvertSelection"),
                next_event: sym!("XNextEvent"),
                pending: sym!("XPending"),
                connection_number: sym!("XConnectionNumber"),
                get_window_property: sym!("XGetWindowProperty"),
                change_property: sym!("XChangeProperty"),
                delete_property: sym!("XDeleteProperty"),
                send_event: sym!("XSendEvent"),
                flush: sym!("XFlush"),
                free: sym!("XFree"),
            })
        })
        .as_ref()
    }

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn poll(fds: *mut PollFd, count: usize, timeout_ms: c_int) -> c_int;
    }

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: i16,
        revents: i16,
    }

    fn display_name() -> Option<std::ffi::CString> {
        std::env::var_os("DISPLAY")
            .filter(|value| !value.is_empty())
            .and_then(|value| std::ffi::CString::new(value.to_string_lossy().as_bytes()).ok())
    }

    struct Connection {
        lib: &'static Lib,
        display: *mut Display,
        window: Window,
        clipboard: Atom,
        utf8: Atom,
        targets: Atom,
        property: Atom,
    }

    impl Connection {
        fn open() -> Option<Self> {
            let lib = load()?;
            let name = display_name()?;
            // SAFETY: libX11 entry points with documented values;
            // the display/window pair is owned by this connection
            // and closed in Drop on the same thread.
            unsafe {
                let display = (lib.open_display)(name.as_ptr());
                if display.is_null() {
                    return None;
                }
                let root = (lib.root_window)(display, 0);
                let window = (lib.create_simple_window)(display, root, 0, 0, 1, 1, 0, 0, 0);
                if window == 0 {
                    (lib.close_display)(display);
                    return None;
                }
                let atom = |text: &CStr| (lib.intern_atom)(display, text.as_ptr(), 0);
                Some(Self {
                    lib,
                    display,
                    window,
                    clipboard: atom(c"CLIPBOARD"),
                    utf8: atom(c"UTF8_STRING"),
                    targets: atom(c"TARGETS"),
                    property: atom(c"TELANEUTRA_SELECTION"),
                })
            }
        }

        fn wait_event(&self, timeout_ms: c_int) -> Option<XEvent> {
            // SAFETY: poll on the connection fd, then drain one
            // event libX11 has queued for this display.
            unsafe {
                if (self.lib.pending)(self.display) == 0 {
                    let mut pfd = PollFd {
                        fd: (self.lib.connection_number)(self.display),
                        events: 1,
                        revents: 0,
                    };
                    if poll(&mut pfd, 1, timeout_ms) <= 0 {
                        return None;
                    }
                }
                if (self.lib.pending)(self.display) == 0 {
                    return None;
                }
                let mut event = XEvent { words: [0; 24] };
                (self.lib.next_event)(self.display, &mut event);
                Some(event)
            }
        }
    }

    impl Drop for Connection {
        fn drop(&mut self) {
            // SAFETY: owned display/window, same thread.
            unsafe {
                (self.lib.destroy_window)(self.display, self.window);
                (self.lib.close_display)(self.display);
            }
        }
    }

    pub struct X11Clipboard {
        generation: Arc<AtomicU64>,
    }

    impl X11Clipboard {
        pub fn new() -> Self {
            Self {
                generation: Arc::new(AtomicU64::new(0)),
            }
        }

        pub fn paste(&self) -> Option<String> {
            let conn = Connection::open()?;
            // SAFETY: documented selection conversion on the owned
            // window; property data is freed with XFree.
            unsafe {
                if (conn.lib.get_selection_owner)(conn.display, conn.clipboard) == 0 {
                    return None;
                }
                (conn.lib.delete_property)(conn.display, conn.window, conn.property);
                (conn.lib.convert_selection)(
                    conn.display,
                    conn.clipboard,
                    conn.utf8,
                    conn.property,
                    conn.window,
                    CURRENT_TIME,
                );
                (conn.lib.flush)(conn.display);
                // Bounded wait: a silent owner must not hang paste.
                for _ in 0..50 {
                    let Some(event) = conn.wait_event(20) else {
                        continue;
                    };
                    if event.kind() != SELECTION_NOTIFY {
                        continue;
                    }
                    // SelectionNotify: property at word 8.
                    if event.word(8) == 0 {
                        return None;
                    }
                    let mut actual: Atom = 0;
                    let mut format: c_int = 0;
                    let mut items: c_ulong = 0;
                    let mut after: c_ulong = 0;
                    let mut data: *mut c_uchar = null_mut();
                    let status = (conn.lib.get_window_property)(
                        conn.display,
                        conn.window,
                        conn.property,
                        0,
                        (MAX_PASTE_BYTES / 4) as i64,
                        1,
                        0,
                        &mut actual,
                        &mut format,
                        &mut items,
                        &mut after,
                        &mut data,
                    );
                    if status != 0 || data.is_null() {
                        return None;
                    }
                    let bytes =
                        std::slice::from_raw_parts(data, (items as usize).min(MAX_PASTE_BYTES));
                    let text = String::from_utf8_lossy(bytes).into_owned();
                    (conn.lib.free)(data.cast());
                    return Some(text);
                }
                None
            }
        }

        pub fn copy(&self, text: &str) -> bool {
            if load().is_none() || display_name().is_none() {
                return false;
            }
            let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            let counter = Arc::clone(&self.generation);
            let payload = text.to_owned();
            // Ownership must outlive the call: the owner thread
            // holds the selection and serves requests until another
            // app takes it or a newer copy supersedes this one.
            std::thread::Builder::new()
                .name("x11-clipboard".into())
                .spawn(move || serve(payload, generation, &counter))
                .is_ok()
        }
    }

    fn serve(text: String, generation: u64, counter: &AtomicU64) {
        let Some(conn) = Connection::open() else {
            return;
        };
        // SAFETY: selection ownership + request replies on the
        // owned window, this thread only.
        unsafe {
            (conn.lib.set_selection_owner)(conn.display, conn.clipboard, conn.window, CURRENT_TIME);
            (conn.lib.flush)(conn.display);
            if (conn.lib.get_selection_owner)(conn.display, conn.clipboard) != conn.window {
                return;
            }
            while counter.load(Ordering::SeqCst) == generation {
                // Block indefinitely: SelectionClear (another app,
                // or our next copy, taking ownership) is the exit
                // event. Polling here woke 4x/s forever after a copy.
                let Some(event) = conn.wait_event(-1) else {
                    continue;
                };
                match event.kind() {
                    SELECTION_CLEAR => return,
                    SELECTION_REQUEST => {
                        // Words: owner 4, requestor 5, selection 6,
                        // target 7, property 8, time 9.
                        let requestor = event.word(5);
                        let target = event.word(7);
                        let mut property = event.word(8);
                        if property == 0 {
                            property = target;
                        }
                        let served = if target == conn.utf8 || target == XA_STRING {
                            (conn.lib.change_property)(
                                conn.display,
                                requestor,
                                property,
                                target,
                                8,
                                PROP_MODE_REPLACE,
                                text.as_ptr(),
                                text.len() as c_int,
                            );
                            true
                        } else if target == conn.targets {
                            let offered = [conn.targets, conn.utf8, XA_STRING];
                            (conn.lib.change_property)(
                                conn.display,
                                requestor,
                                property,
                                4, // XA_ATOM
                                32,
                                PROP_MODE_REPLACE,
                                offered.as_ptr().cast(),
                                offered.len() as c_int,
                            );
                            true
                        } else {
                            false
                        };
                        let mut notify = XEvent { words: [0; 24] };
                        notify.words[0] = SELECTION_NOTIFY as c_ulong;
                        notify.words[5] = requestor;
                        notify.words[6] = event.word(6);
                        notify.words[7] = target;
                        notify.words[8] = if served { property } else { 0 };
                        notify.words[9] = event.word(9);
                        (conn.lib.send_event)(conn.display, requestor, 0, 0, &mut notify);
                        (conn.lib.flush)(conn.display);
                    }
                    _ => {}
                }
            }
        }
    }
}
