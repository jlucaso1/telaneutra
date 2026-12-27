//! Frame leases with typestate lifecycle: `Acquired -> Submitted ->
//! Released`.
//!
//! A decoder (or a test) acquires a lease from a bounded [`FramePool`],
//! fills it while `Acquired`, hands it to the presenter with
//! [`FrameLease::submit`], and closes the loop with
//! [`FrameLease::complete`], yielding a `Released` lease whose receipt
//! records what happened. Each transition consumes the lease, so
//! double-submit, use-after-release and mutating a submitted frame are
//! compile errors, not runtime checks.
//!
//! Zero-copy paths: [`FramePool::adopt`] moves a decoder-owned buffer
//! into the lease (no copy, no new allocation), protected/external
//! surfaces carry only a handle, and released clear buffers return to
//! the pool's bounded free list for reuse. Submission mints a
//! [`Fence`]: `complete` refuses to release (and the buffer is never
//! recycled) until the presenter signals the fence, so a surface is
//! never reused while the compositor/GPU may still read it.
//!
//! Storage is split by trust: [`StorageKind::Clear`] frames own CPU
//! planes; [`StorageKind::Protected`] frames (DRM / secure decoder /
//! external surface) carry only an opaque handle and expose no CPU
//! pointer through any API in this crate.

use crate::color::{ColorDescription, SideData};
use crate::format::{FrameLayout, PlaneView};
use crate::gpu::{GpuSurfaceDescriptor, GpuSurfaceHandle, GpuSurfaceKeepalive};
use crate::present::{PresentFeedback, PresentOutcome, PresentRequest};
use crate::time::{TimeDelta, Timestamp};
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Unique frame identifier within a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameId(pub u64);

/// Whether other frames may reference this one for prediction. The
/// scheduler may drop late non-reference frames; reference frames are
/// presented even when late rather than breaking the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReferenceKind {
    /// Reference frame (I/P, or unknown — treated as reference).
    #[default]
    Reference,
    /// Non-reference frame (disposable B-frame).
    NonReference,
}

impl ReferenceKind {
    /// True when the scheduler is allowed to drop this frame late.
    pub const fn is_droppable(self) -> bool {
        matches!(self, Self::NonReference)
    }
}

/// Why a frame's pixels are not CPU-accessible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProtectionKind {
    /// DRM-protected content path.
    Drm,
    /// Secure decoder output.
    SecureDecoder,
    /// External surface owned by another process/compositor.
    ExternalSurface,
}

/// Opaque handle to protected pixels. Meaningful only to the platform
/// layer that minted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProtectedHandle(pub u64);

/// Where a frame's pixels live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageKind {
    /// CPU-accessible planes owned by the lease.
    Clear,
    /// Opaque protected surface; no CPU access.
    Protected {
        /// Platform handle.
        handle: ProtectedHandle,
        /// Why it is protected.
        kind: ProtectionKind,
    },
    /// GPU surface (NV12/P010) for zero-copy import by the
    /// presenter; no CPU access. Acquire via
    /// [`FramePool::acquire_gpu`], which attaches the surface
    /// handle and its ownership token. See [`crate::gpu`].
    Gpu(GpuSurfaceDescriptor),
}

/// Everything needed to acquire a frame lease.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameDescriptor {
    /// Plane layout.
    pub layout: FrameLayout,
    /// Presentation timestamp on the media timeline.
    pub pts: Timestamp,
    /// Frame duration, when known.
    pub duration: Option<TimeDelta>,
    /// Colour description.
    pub color: ColorDescription,
    /// Reference or disposable.
    pub reference: ReferenceKind,
    /// Clear or protected storage.
    pub storage: StorageKind,
    /// Initial side data.
    pub side_data: Vec<SideData>,
}

impl FrameDescriptor {
    /// A clear reference frame with no side data.
    pub fn clear(layout: FrameLayout, pts: Timestamp, color: ColorDescription) -> Self {
        Self {
            layout,
            pts,
            duration: None,
            color,
            reference: ReferenceKind::Reference,
            storage: StorageKind::Clear,
            side_data: Vec::new(),
        }
    }
}

/// Typestate: the lease is owned by the producer and may be filled.
#[derive(Debug)]
pub struct Acquired;
/// Typestate: the lease is with the presenter; immutable.
#[derive(Debug)]
pub struct Submitted;
/// Typestate: presentation finished; only the receipt remains.
#[derive(Debug)]
pub struct Released;

/// Identity of one submission fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FenceId(pub u64);

#[derive(Debug)]
struct FenceState {
    id: FenceId,
    signaled: AtomicBool,
}

/// Observer side of a submission fence: has the presenter finished
/// reading this frame? Cloning shares the same fence.
#[derive(Debug, Clone)]
pub struct Fence {
    state: Arc<FenceState>,
}

impl Fence {
    /// Fence identity (also recorded on the release receipt).
    pub fn id(&self) -> FenceId {
        self.state.id
    }

    /// True once the presenter signaled completion.
    pub fn is_signaled(&self) -> bool {
        self.state.signaled.load(Ordering::Acquire)
    }
}

/// Signaler side of a submission fence, handed to the presenter by
/// [`FrameLease::submit`]. Signal it when the frame is no longer
/// being read (GPU/compositor done, or dropped without reading);
/// only then can the lease complete and its buffer be recycled.
#[derive(Debug, Clone)]
pub struct FenceSignal {
    state: Arc<FenceState>,
}

impl FenceSignal {
    /// Fence identity.
    pub fn id(&self) -> FenceId {
        self.state.id
    }

    /// Mark the frame safe to release/recycle. Idempotent.
    pub fn signal(&self) {
        self.state.signaled.store(true, Ordering::Release);
    }

    /// True once signaled.
    pub fn is_signaled(&self) -> bool {
        self.state.signaled.load(Ordering::Acquire)
    }

    /// Observer for the same fence.
    pub fn fence(&self) -> Fence {
        Fence {
            state: self.state.clone(),
        }
    }
}

enum Storage {
    Clear(Vec<u8>),
    Protected {
        handle: ProtectedHandle,
        kind: ProtectionKind,
    },
    Gpu {
        descriptor: GpuSurfaceDescriptor,
        handle: GpuSurfaceHandle,
        /// Dropped (releasing the surface to the decoder) only
        /// when the lease finishes with a signaled fence, or is
        /// dropped unsignaled — never recycled by the pool.
        /// Never read: ownership is the whole point.
        _keepalive: GpuSurfaceKeepalive,
    },
}

struct FrameInner {
    id: FrameId,
    layout: FrameLayout,
    pts: Timestamp,
    duration: Option<TimeDelta>,
    color: ColorDescription,
    reference: ReferenceKind,
    side_data: Vec<SideData>,
    storage: Storage,
    fence: Option<Fence>,
    request: Option<PresentRequest>,
    receipt: Option<ReleaseReceipt>,
    pool: PoolState,
    slot_held: bool,
}

/// Released buffers retained for reuse (see `PoolState::recycle`).
const FREE_BUFFER_CAP: usize = 4;
/// Byte ceiling for that free list beyond the first buffer. A
/// count cap alone retains 4 x 25 MiB at 4K P010 after a seek
/// flush; one buffer is always kept (the next decode target, so
/// steady state allocates nothing), the rest must fit here.
const FREE_BUFFER_BYTES_CAP: usize = 32 * 1024 * 1024;

#[derive(Clone)]
struct PoolState {
    capacity: usize,
    in_flight: Arc<AtomicUsize>,
    next_id: Arc<AtomicU64>,
    next_fence: Arc<AtomicU64>,
    /// Released clear buffers kept for reuse, at most `capacity`.
    free_buffers: Arc<Mutex<Vec<Vec<u8>>>>,
    allocations: Arc<AtomicU64>,
    reuses: Arc<AtomicU64>,
    adopted: Arc<AtomicU64>,
}

impl PoolState {
    fn release_slot(&self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }

    /// Keep a released buffer for reuse if the bounded free list has
    /// room; otherwise drop it. Never called for a buffer whose
    /// fence is unsignaled.
    fn recycle(&self, buffer: Vec<u8>) {
        if buffer.is_empty() {
            return;
        }
        let mut free = self
            .free_buffers
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        // Retain only a pipeline's worth: the free list exists so
        // the next decode/convert reuses a buffer, not to keep a
        // whole queue of decoded frames resident after a flush
        // (36 x 1080p NV12 is ~112 MB of idle retention). Count
        // and bytes both cap it; the first buffer always stays.
        let retained: usize = free.iter().map(Vec::capacity).sum();
        if free.is_empty()
            || (free.len() < self.capacity.min(FREE_BUFFER_CAP)
                && retained + buffer.capacity() <= FREE_BUFFER_BYTES_CAP)
        {
            free.push(buffer);
        }
    }

    fn take_free(&self, len: usize) -> Option<Vec<u8>> {
        let mut free = self
            .free_buffers
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let index = free.iter().position(|buffer| buffer.len() == len)?;
        Some(free.swap_remove(index))
    }
}

/// Pool counters: proof of zero-copy behaviour, not estimates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePoolStats {
    /// Maximum simultaneous leases.
    pub capacity: usize,
    /// Leases currently acquired or submitted.
    pub in_flight: usize,
    /// Buffers currently held for reuse (at most `capacity`).
    pub free_buffers: usize,
    /// Bytes those buffers retain (their capacities).
    pub free_bytes: usize,
    /// Fresh buffer allocations by `acquire`.
    pub allocations: u64,
    /// `acquire` calls served from the free list.
    pub reuses: u64,
    /// Buffers moved in via `adopt` (zero copies).
    pub adopted: u64,
}

/// How a frame's life ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReleaseOutcome {
    /// Presented at the given media time on the given vsync.
    Presented {
        /// When it became visible.
        at: Timestamp,
        /// Vsync sequence, when known.
        vsync_sequence: Option<u64>,
    },
    /// Dropped by the scheduler or presenter.
    Dropped,
    /// Replaced in mailbox mode.
    Replaced,
    /// Discarded by the producer before submission.
    Discarded,
}

/// The record left behind by a released frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseReceipt {
    /// Frame identifier.
    pub id: FrameId,
    /// Presentation timestamp the frame carried.
    pub pts: Timestamp,
    /// How its life ended.
    pub outcome: ReleaseOutcome,
    /// Submission fence that gated release, when it was submitted.
    pub fence: Option<FenceId>,
}

/// A bounded pool of frame leases. The bound is the backpressure
/// mechanism: when every slot is in flight, `acquire` fails instead of
/// queueing unbounded decoded frames.
#[derive(Clone)]
pub struct FramePool {
    state: PoolState,
}

impl FramePool {
    /// A pool holding at most `capacity` simultaneous leases.
    /// Capacity 0 is clamped to 1.
    pub fn new(capacity: usize) -> Self {
        Self {
            state: PoolState {
                capacity: capacity.max(1),
                in_flight: Arc::new(AtomicUsize::new(0)),
                next_id: Arc::new(AtomicU64::new(1)),
                next_fence: Arc::new(AtomicU64::new(1)),
                free_buffers: Arc::new(Mutex::new(Vec::new())),
                allocations: Arc::new(AtomicU64::new(0)),
                reuses: Arc::new(AtomicU64::new(0)),
                adopted: Arc::new(AtomicU64::new(0)),
            },
        }
    }

    /// Maximum simultaneous leases.
    pub fn capacity(&self) -> usize {
        self.state.capacity
    }

    /// Leases currently acquired or submitted.
    pub fn in_flight(&self) -> usize {
        self.state.in_flight.load(Ordering::Acquire)
    }

    /// Pool counters (allocations vs reuses vs adoptions).
    pub fn stats(&self) -> FramePoolStats {
        let free = self
            .state
            .free_buffers
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        FramePoolStats {
            capacity: self.state.capacity,
            in_flight: self.in_flight(),
            free_buffers: free.len(),
            free_bytes: free.iter().map(Vec::capacity).sum(),
            allocations: self.state.allocations.load(Ordering::Acquire),
            reuses: self.state.reuses.load(Ordering::Acquire),
            adopted: self.state.adopted.load(Ordering::Acquire),
        }
    }

    fn reserve_slot(&self) -> Result<(), FrameError> {
        // Reserve a slot with CAS so concurrent acquirers cannot overshoot.
        let mut current = self.state.in_flight.load(Ordering::Acquire);
        loop {
            if current >= self.state.capacity {
                return Err(FrameError::PoolExhausted {
                    capacity: self.state.capacity,
                });
            }
            match self.state.in_flight.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    fn lease(&self, descriptor: FrameDescriptor, storage: Storage) -> FrameLease<Acquired> {
        let id = FrameId(self.state.next_id.fetch_add(1, Ordering::AcqRel));
        FrameLease {
            inner: Box::new(FrameInner {
                id,
                layout: descriptor.layout,
                pts: descriptor.pts,
                duration: descriptor.duration,
                color: descriptor.color,
                reference: descriptor.reference,
                side_data: descriptor.side_data,
                storage,
                fence: None,
                request: None,
                receipt: None,
                pool: self.state.clone(),
                slot_held: true,
            }),
            _state: PhantomData,
        }
    }

    /// Take a released buffer for reuse as a decode target, if the
    /// pool has one. Contents are stale; the caller overwrites.
    /// This is how the production decode path recycles: buffers
    /// adopted from the decoder return here on release and are
    /// handed back for the next frame instead of allocating anew.
    pub fn take_buffer(&self) -> Option<Vec<u8>> {
        let buffer = self
            .state
            .free_buffers
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pop()?;
        self.state.reuses.fetch_add(1, Ordering::AcqRel);
        Some(buffer)
    }

    /// Acquire a lease. Clear frames get a zeroed contiguous buffer
    /// sized by the layout, reusing a released buffer of the same
    /// size when the pool has one; protected frames allocate nothing.
    pub fn acquire(&self, descriptor: FrameDescriptor) -> Result<FrameLease<Acquired>, FrameError> {
        descriptor
            .color
            .validate()
            .map_err(FrameError::InvalidColor)?;
        if matches!(descriptor.storage, StorageKind::Gpu(_)) {
            // A GPU surface needs its handle and ownership token;
            // acquiring one without them would fake zero-copy.
            return Err(FrameError::GpuNeedsHandle);
        }
        self.reserve_slot()?;
        let storage = match descriptor.storage {
            StorageKind::Clear => {
                let len = descriptor.layout.total_len();
                let buffer = match self.state.take_free(len) {
                    Some(mut buffer) => {
                        buffer.fill(0);
                        self.state.reuses.fetch_add(1, Ordering::AcqRel);
                        buffer
                    }
                    None => {
                        self.state.allocations.fetch_add(1, Ordering::AcqRel);
                        vec![0u8; len]
                    }
                };
                Storage::Clear(buffer)
            }
            StorageKind::Protected { handle, kind } => Storage::Protected { handle, kind },
            StorageKind::Gpu(_) => unreachable!("refused above"),
        };
        Ok(self.lease(descriptor, storage))
    }

    /// Acquire a lease over a GPU surface: zero CPU copies, zero
    /// CPU access. The descriptor's storage must be
    /// [`StorageKind::Gpu`] describing the same format/dimensions
    /// as its layout. `keepalive` owns the surface until the lease
    /// finishes (presenter fence signaled) or is dropped; the pool
    /// never recycles it. Submission/fence rules are the same as
    /// for clear frames, so the surface cannot return to the
    /// decoder while the presenter may still sample it.
    pub fn acquire_gpu(
        &self,
        descriptor: FrameDescriptor,
        handle: GpuSurfaceHandle,
        keepalive: GpuSurfaceKeepalive,
    ) -> Result<FrameLease<Acquired>, FrameError> {
        descriptor
            .color
            .validate()
            .map_err(FrameError::InvalidColor)?;
        let StorageKind::Gpu(surface) = descriptor.storage else {
            return Err(FrameError::GpuNeedsHandle);
        };
        if surface.format != descriptor.layout.format()
            || surface.dimensions != descriptor.layout.dimensions()
        {
            return Err(FrameError::GpuLayoutMismatch);
        }
        self.reserve_slot()?;
        Ok(self.lease(
            descriptor,
            Storage::Gpu {
                descriptor: surface,
                handle,
                _keepalive: keepalive,
            },
        ))
    }

    /// Acquire a lease by moving a decoder-owned buffer in: zero
    /// copies, zero new allocations. The buffer must be exactly
    /// `descriptor.layout.total_len()` bytes and the descriptor must
    /// be clear storage; on error the buffer is handed back.
    pub fn adopt(
        &self,
        descriptor: FrameDescriptor,
        data: Vec<u8>,
    ) -> Result<FrameLease<Acquired>, (Vec<u8>, FrameError)> {
        if let Err(err) = descriptor.color.validate() {
            return Err((data, FrameError::InvalidColor(err)));
        }
        if !matches!(descriptor.storage, StorageKind::Clear) {
            return Err((data, FrameError::AdoptNotClear));
        }
        let expected = descriptor.layout.total_len();
        if data.len() != expected {
            let got = data.len();
            return Err((data, FrameError::AdoptLength { expected, got }));
        }
        if let Err(err) = self.reserve_slot() {
            return Err((data, err));
        }
        self.state.adopted.fetch_add(1, Ordering::AcqRel);
        Ok(self.lease(descriptor, Storage::Clear(data)))
    }
}

/// A frame lease in state `S` ([`Acquired`], [`Submitted`] or
/// [`Released`]). Dropping an acquired/submitted lease returns its pool
/// slot; the receipt path is preferred because it records the outcome.
pub struct FrameLease<S> {
    inner: Box<FrameInner>,
    _state: PhantomData<S>,
}

impl<S> fmt::Debug for FrameLease<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameLease")
            .field("id", &self.inner.id)
            .field("pts", &self.inner.pts)
            .field("format", &self.inner.layout.format())
            .field("protected", &self.is_protected())
            .field("gpu", &self.is_gpu())
            .finish()
    }
}

impl<S> Drop for FrameLease<S> {
    fn drop(&mut self) {
        if self.inner.slot_held {
            self.inner.slot_held = false;
            // Recycle the buffer only when no presenter may still
            // read it: never submitted, or fence signaled. An
            // unsignaled submitted buffer is dropped, not reused.
            let safe = self
                .inner
                .fence
                .as_ref()
                .is_none_or(|fence| fence.is_signaled());
            if safe
                && let Storage::Clear(buffer) =
                    std::mem::replace(&mut self.inner.storage, Storage::Clear(Vec::new()))
            {
                self.inner.pool.recycle(buffer);
            }
            self.inner.pool.release_slot();
        }
    }
}

impl<S> FrameLease<S> {
    /// Frame identifier.
    pub fn id(&self) -> FrameId {
        self.inner.id
    }

    /// Presentation timestamp.
    pub fn pts(&self) -> Timestamp {
        self.inner.pts
    }

    /// Frame duration, when known.
    pub fn duration(&self) -> Option<TimeDelta> {
        self.inner.duration
    }

    /// End of the frame's presentation interval, when duration is known.
    pub fn end_pts(&self) -> Option<Timestamp> {
        self.inner.duration.map(|d| self.inner.pts + d)
    }

    /// Plane layout.
    pub fn layout(&self) -> FrameLayout {
        self.inner.layout
    }

    /// Colour description.
    pub fn color(&self) -> &ColorDescription {
        &self.inner.color
    }

    /// Reference or disposable.
    pub fn reference_kind(&self) -> ReferenceKind {
        self.inner.reference
    }

    /// Side data attached to the frame.
    pub fn side_data(&self) -> &[SideData] {
        &self.inner.side_data
    }

    /// True for protected storage (no CPU access, ever).
    pub fn is_protected(&self) -> bool {
        matches!(self.inner.storage, Storage::Protected { .. })
    }

    /// The protected handle and kind, for protected frames.
    pub fn protected_handle(&self) -> Option<(ProtectedHandle, ProtectionKind)> {
        match self.inner.storage {
            Storage::Protected { handle, kind } => Some((handle, kind)),
            Storage::Clear(_) | Storage::Gpu { .. } => None,
        }
    }

    /// True for GPU-surface storage (zero-copy import path).
    pub fn is_gpu(&self) -> bool {
        matches!(self.inner.storage, Storage::Gpu { .. })
    }

    /// The GPU surface descriptor and handle, for GPU frames.
    /// The presenter imports `handle` per `descriptor`; ownership
    /// stays with the lease until it finishes.
    pub fn gpu_surface(&self) -> Option<(GpuSurfaceDescriptor, GpuSurfaceHandle)> {
        match &self.inner.storage {
            Storage::Gpu {
                descriptor, handle, ..
            } => Some((*descriptor, *handle)),
            Storage::Clear(_) | Storage::Protected { .. } => None,
        }
    }

    /// CPU bytes this lease retains: the clear buffer's capacity,
    /// zero for protected (GPU-resident) frames. The queue's byte
    /// budget accounts with this, not the layout length, so an
    /// over-capacity recycled buffer cannot hide retention.
    pub fn cpu_bytes(&self) -> usize {
        match &self.inner.storage {
            Storage::Clear(data) => data.capacity(),
            Storage::Protected { .. } | Storage::Gpu { .. } => 0,
        }
    }

    /// CPU bytes of a clear frame; `None` for protected frames.
    pub fn cpu_data(&self) -> Option<&[u8]> {
        match &self.inner.storage {
            Storage::Clear(data) => Some(data),
            Storage::Protected { .. } | Storage::Gpu { .. } => None,
        }
    }

    /// Borrowed view of one plane of a clear frame.
    pub fn plane_view(&self, index: usize) -> Option<PlaneView<'_>> {
        let data = self.cpu_data()?;
        let layout = self.inner.layout.plane(index)?;
        let slice = data.get(layout.offset..layout.offset + layout.len)?;
        Some(PlaneView {
            data: slice,
            layout,
            bytes_per_sample: self.inner.layout.format().bytes_per_sample(),
        })
    }

    fn transition<T>(mut self) -> FrameLease<T> {
        // Move the inner out without running Drop on the old lease:
        // replace with a released-slot dummy is wasteful, so use
        // ManuallyDrop and ptr::read via Box::from_raw equivalent.
        let layout = self.inner.layout;
        let pool = self.inner.pool.clone();
        let inner = std::mem::replace(
            &mut self.inner,
            Box::new(FrameInner {
                id: FrameId(0),
                layout,
                pts: Timestamp::ZERO,
                duration: None,
                color: ColorDescription::BT709_SDR,
                reference: ReferenceKind::Reference,
                side_data: Vec::new(),
                storage: Storage::Clear(Vec::new()),
                fence: None,
                request: None,
                receipt: None,
                pool,
                slot_held: false,
            }),
        );
        FrameLease {
            inner,
            _state: PhantomData,
        }
    }

    fn finish(mut self, outcome: ReleaseOutcome) -> FrameLease<Released> {
        self.inner.receipt = Some(ReleaseReceipt {
            id: self.inner.id,
            pts: self.inner.pts,
            outcome,
            fence: self.inner.fence.as_ref().map(|fence| fence.id()),
        });
        if self.inner.slot_held {
            self.inner.slot_held = false;
            // Pixels return to the pool's bounded free list; a
            // released lease is only a receipt. Callers reach here
            // only with no fence or a signaled one (complete
            // checks), so dropping a GPU surface's keepalive here
            // cannot recycle it under the presenter.
            if let Storage::Clear(buffer) =
                std::mem::replace(&mut self.inner.storage, Storage::Clear(Vec::new()))
            {
                self.inner.pool.recycle(buffer);
            }
            self.inner.pool.release_slot();
        }
        self.transition()
    }
}

impl FrameLease<Acquired> {
    /// Mutable CPU bytes of a clear frame; `None` for
    /// protected/GPU frames.
    pub fn cpu_data_mut(&mut self) -> Option<&mut [u8]> {
        match &mut self.inner.storage {
            Storage::Clear(data) => Some(data),
            Storage::Protected { .. } | Storage::Gpu { .. } => None,
        }
    }

    /// Attach side data before submission.
    pub fn push_side_data(&mut self, data: SideData) {
        self.inner.side_data.push(data);
    }

    /// Hand the frame to the presenter. After this call the frame is
    /// immutable; the only way forward is [`FrameLease::complete`],
    /// which requires the returned [`FenceSignal`] to be signaled
    /// first (presenter/GPU no longer reading the frame).
    pub fn submit(mut self, request: PresentRequest) -> (FrameLease<Submitted>, FenceSignal) {
        let id = FenceId(self.inner.pool.next_fence.fetch_add(1, Ordering::AcqRel));
        let state = Arc::new(FenceState {
            id,
            signaled: AtomicBool::new(false),
        });
        self.inner.fence = Some(Fence {
            state: state.clone(),
        });
        self.inner.request = Some(request);
        (self.transition(), FenceSignal { state })
    }

    /// Discard without presenting (seek flush, decoder reset).
    pub fn discard(self) -> FrameLease<Released> {
        self.finish(ReleaseOutcome::Discarded)
    }

    /// Drop as a scheduling decision (late non-reference frame).
    pub fn drop_late(self) -> FrameLease<Released> {
        self.finish(ReleaseOutcome::Dropped)
    }
}

impl FrameLease<Submitted> {
    /// Observer for this submission's fence.
    pub fn fence(&self) -> Option<Fence> {
        self.inner.fence.clone()
    }

    /// The request this frame was submitted with.
    pub fn request(&self) -> PresentRequest {
        // Invariant: submit() always sets the request. The fallback
        // keeps this panic-free even if that invariant is ever broken.
        self.inner.request.unwrap_or(PresentRequest::new(
            self.inner.pts,
            crate::color::OutputColorState::Sdr {
                cicp: self.inner.color.cicp,
            },
        ))
    }

    /// Close the loop with presenter feedback. Invalid feedback (a
    /// "presented" outcome with no presentation time) or an
    /// unsignaled fence returns the lease unchanged alongside the
    /// error: the buffer is not released or recycled while the
    /// presenter may still read it.
    pub fn complete(
        self,
        feedback: PresentFeedback,
    ) -> Result<FrameLease<Released>, (Self, FrameError)> {
        if !feedback.is_valid() {
            return Err((self, FrameError::InvalidFeedback));
        }
        if let Some(fence) = &self.inner.fence
            && !fence.is_signaled()
        {
            let fence = fence.id();
            return Err((self, FrameError::FenceNotSignaled { fence }));
        }
        let outcome = match feedback.outcome {
            PresentOutcome::Presented => ReleaseOutcome::Presented {
                at: feedback.presented_at.unwrap_or(self.inner.pts),
                vsync_sequence: feedback.vsync_sequence,
            },
            PresentOutcome::Dropped => ReleaseOutcome::Dropped,
            PresentOutcome::Replaced => ReleaseOutcome::Replaced,
        };
        Ok(self.finish(outcome))
    }
}

impl FrameLease<Released> {
    /// The release receipt.
    pub fn receipt(&self) -> ReleaseReceipt {
        self.inner.receipt.unwrap_or(ReleaseReceipt {
            id: self.inner.id,
            pts: self.inner.pts,
            outcome: ReleaseOutcome::Discarded,
            fence: self.inner.fence.as_ref().map(|fence| fence.id()),
        })
    }

    /// Consume the lease, keeping only the receipt.
    pub fn into_receipt(self) -> ReleaseReceipt {
        self.receipt()
    }
}

/// Frame pool / lifecycle failures.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum FrameError {
    /// Every pool slot is in flight; this is the backpressure signal.
    PoolExhausted {
        /// Pool capacity.
        capacity: usize,
    },
    /// The descriptor's colour description is incoherent.
    InvalidColor(crate::color::ColorError),
    /// Presenter feedback was structurally invalid.
    InvalidFeedback,
    /// Completion attempted before the presenter signaled the fence.
    FenceNotSignaled {
        /// The unsignaled fence.
        fence: FenceId,
    },
    /// Adopted buffer length does not match the layout.
    AdoptLength {
        /// Layout byte length.
        expected: usize,
        /// Buffer byte length handed in.
        got: usize,
    },
    /// Adoption is for clear buffers; protected/GPU surfaces carry
    /// a handle, not CPU bytes.
    AdoptNotClear,
    /// GPU storage was acquired without a surface handle and
    /// ownership token (use [`FramePool::acquire_gpu`]), or
    /// `acquire_gpu` was given non-GPU storage.
    GpuNeedsHandle,
    /// GPU surface descriptor disagrees with the frame layout
    /// (format or dimensions).
    GpuLayoutMismatch,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PoolExhausted { capacity } => {
                write!(f, "frame pool exhausted (capacity {capacity})")
            }
            Self::InvalidColor(e) => write!(f, "invalid colour description: {e}"),
            Self::InvalidFeedback => write!(f, "invalid present feedback"),
            Self::FenceNotSignaled { fence } => {
                write!(f, "present fence {} not signaled", fence.0)
            }
            Self::AdoptLength { expected, got } => {
                write!(f, "adopted buffer is {got} bytes, layout needs {expected}")
            }
            Self::AdoptNotClear => {
                write!(f, "cannot adopt CPU bytes into a non-clear frame")
            }
            Self::GpuNeedsHandle => {
                write!(f, "GPU surface lease needs a handle and keepalive")
            }
            Self::GpuLayoutMismatch => {
                write!(f, "GPU surface descriptor disagrees with frame layout")
            }
        }
    }
}

impl std::error::Error for FrameError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{Cicp, OutputColorState};
    use crate::format::{Dimensions, PixelFormat};

    fn descriptor(pts_ms: i64) -> FrameDescriptor {
        let layout =
            FrameLayout::compute(PixelFormat::Nv12, Dimensions::new(64, 64).expect("dims"), 1)
                .expect("layout");
        FrameDescriptor::clear(
            layout,
            Timestamp::from_millis(pts_ms),
            ColorDescription::BT709_SDR,
        )
    }

    fn request(pts_ms: i64) -> PresentRequest {
        PresentRequest::new(
            Timestamp::from_millis(pts_ms),
            OutputColorState::Sdr {
                cicp: Cicp::BT709_LIMITED,
            },
        )
    }

    #[test]
    fn lifecycle_acquired_submitted_released() {
        let pool = FramePool::new(2);
        let mut frame = pool.acquire(descriptor(0)).expect("acquire");
        assert_eq!(pool.in_flight(), 1);
        assert!(frame.cpu_data_mut().is_some());
        let (submitted, signal) = frame.submit(request(0));
        signal.signal();
        assert_eq!(pool.in_flight(), 1);
        let released = submitted
            .complete(PresentFeedback::presented(Timestamp::from_millis(1), 42))
            .expect("complete");
        assert_eq!(pool.in_flight(), 0);
        let receipt = released.into_receipt();
        assert!(matches!(
            receipt.outcome,
            ReleaseOutcome::Presented {
                vsync_sequence: Some(42),
                ..
            }
        ));
    }

    #[test]
    fn pool_bound_is_backpressure() {
        let pool = FramePool::new(1);
        let first = pool.acquire(descriptor(0)).expect("first");
        assert!(matches!(
            pool.acquire(descriptor(40)),
            Err(FrameError::PoolExhausted { capacity: 1 })
        ));
        let _ = first.discard();
        assert!(pool.acquire(descriptor(40)).is_ok());
    }

    #[test]
    fn dropping_acquired_returns_slot() {
        let pool = FramePool::new(1);
        {
            let _frame = pool.acquire(descriptor(0)).expect("acquire");
            assert_eq!(pool.in_flight(), 1);
        }
        assert_eq!(pool.in_flight(), 0);
    }

    #[test]
    fn protected_frame_has_no_cpu_access() {
        let pool = FramePool::new(1);
        let mut desc = descriptor(0);
        desc.storage = StorageKind::Protected {
            handle: ProtectedHandle(7),
            kind: ProtectionKind::Drm,
        };
        let mut frame = pool.acquire(desc).expect("acquire");
        assert!(frame.is_protected());
        assert!(frame.cpu_data().is_none());
        assert!(frame.cpu_data_mut().is_none());
        assert!(frame.plane_view(0).is_none());
        assert_eq!(
            frame.protected_handle(),
            Some((ProtectedHandle(7), ProtectionKind::Drm))
        );
        let _ = frame.discard();
    }

    #[test]
    fn invalid_feedback_returns_lease() {
        let pool = FramePool::new(1);
        let (submitted, signal) = pool
            .acquire(descriptor(0))
            .expect("acquire")
            .submit(request(0));
        signal.signal();
        let bogus = PresentFeedback {
            outcome: PresentOutcome::Presented,
            presented_at: None,
            vsync_sequence: None,
        };
        let (submitted, err) = submitted.complete(bogus).expect_err("invalid");
        assert_eq!(err, FrameError::InvalidFeedback);
        assert!(submitted.complete(PresentFeedback::dropped()).is_ok());
    }
    #[test]
    fn fence_gates_release_and_recycling() {
        let pool = FramePool::new(1);
        let (submitted, signal) = pool
            .acquire(descriptor(0))
            .expect("acquire")
            .submit(request(0));
        assert!(!submitted.fence().expect("fence").is_signaled());
        let (submitted, err) = submitted
            .complete(PresentFeedback::presented(Timestamp::from_millis(1), 1))
            .expect_err("unsignaled fence must not release");
        assert!(matches!(err, FrameError::FenceNotSignaled { .. }));
        assert_eq!(pool.in_flight(), 1, "slot held until fence signals");
        signal.signal();
        let receipt = submitted
            .complete(PresentFeedback::presented(Timestamp::from_millis(1), 1))
            .expect("complete after signal")
            .into_receipt();
        assert_eq!(receipt.fence, Some(signal.id()));
        assert_eq!(pool.in_flight(), 0);
        assert_eq!(pool.stats().free_buffers, 1, "buffer recycled");
    }

    #[test]
    fn adopt_moves_buffer_and_pool_reuses_it() {
        let pool = FramePool::new(2);
        let desc = descriptor(0);
        let len = desc.layout.total_len();
        let data = vec![7u8; len];
        let ptr = data.as_ptr();
        let lease = pool.adopt(desc, data).expect("adopt");
        assert_eq!(
            lease.cpu_data().expect("clear").as_ptr(),
            ptr,
            "same allocation, zero copies"
        );
        assert_eq!(pool.stats().adopted, 1);
        assert_eq!(pool.stats().allocations, 0);
        let _ = lease.discard();
        // Next acquire of the same layout reuses the buffer (zeroed).
        let lease = pool.acquire(descriptor(40)).expect("acquire");
        assert_eq!(pool.stats().reuses, 1);
        assert!(lease.cpu_data().expect("clear").iter().all(|b| *b == 0));
        let _ = lease.discard();
        // Wrong length hands the buffer back.
        let (back, err) = pool
            .adopt(descriptor(80), vec![1u8; 3])
            .expect_err("length mismatch");
        assert_eq!(back.len(), 3);
        assert!(matches!(err, FrameError::AdoptLength { got: 3, .. }));
    }

    #[test]
    fn free_list_is_capped_and_take_buffer_recycles() {
        let pool = FramePool::new(36);
        let len = descriptor(0).layout.total_len();
        for i in 0..36 {
            let lease = pool
                .adopt(descriptor(i * 40), vec![7u8; len])
                .expect("adopt");
            let _ = lease.discard();
        }
        assert_eq!(
            pool.stats().free_buffers,
            FREE_BUFFER_CAP,
            "a flushed queue must not stay resident"
        );
        let buffer = pool.take_buffer().expect("recycled buffer");
        assert_eq!(buffer.len(), len);
        assert_eq!(pool.stats().reuses, 1);
    }

    #[test]
    fn gpu_lease_holds_surface_until_fence_signals() {
        use crate::format::Dimensions;
        use crate::gpu::{GpuPlane, GpuSurfaceHandle, GpuSurfaceKind};
        use std::sync::atomic::AtomicBool;

        struct Surface(Arc<AtomicBool>);
        impl Drop for Surface {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let pool = FramePool::new(1);
        let mut desc = descriptor(0);
        let surface = GpuSurfaceDescriptor::new(
            desc.layout.format(),
            Dimensions::new(64, 64).expect("dims"),
            GpuSurfaceKind::DmaBuf,
            0,
            [
                GpuPlane {
                    offset: 0,
                    stride: 64,
                },
                GpuPlane {
                    offset: 64 * 64,
                    stride: 64,
                },
            ],
        )
        .expect("surface");
        desc.storage = StorageKind::Gpu(surface);
        // Plain acquire refuses GPU storage: no fake zero-copy.
        assert_eq!(
            pool.acquire(desc.clone()).expect_err("needs handle"),
            FrameError::GpuNeedsHandle
        );
        let released = Arc::new(AtomicBool::new(false));
        let keepalive: GpuSurfaceKeepalive = Arc::new(Surface(released.clone()));
        let frame = pool
            .acquire_gpu(desc, GpuSurfaceHandle(9), keepalive)
            .expect("acquire gpu");
        assert!(frame.is_gpu() && !frame.is_protected());
        assert!(frame.cpu_data().is_none());
        assert_eq!(frame.gpu_surface(), Some((surface, GpuSurfaceHandle(9))));
        let (submitted, signal) = frame.submit(request(0));
        // Unsignaled fence: completion refused, surface still held.
        let (submitted, err) = submitted
            .complete(PresentFeedback::presented(Timestamp::from_millis(1), 1))
            .expect_err("fence gates GPU surface release");
        assert!(matches!(err, FrameError::FenceNotSignaled { .. }));
        assert!(!released.load(Ordering::Acquire));
        signal.signal();
        let _receipt = submitted
            .complete(PresentFeedback::presented(Timestamp::from_millis(1), 1))
            .expect("complete")
            .into_receipt();
        assert!(
            released.load(Ordering::Acquire),
            "keepalive dropped at finish, surface returns to decoder"
        );
        assert_eq!(pool.stats().free_buffers, 0, "GPU surface never recycled");
        assert_eq!(pool.in_flight(), 0);
    }

    #[test]
    fn free_list_byte_cap_keeps_one_large_buffer() {
        // 4K P010: one buffer is ~25 MiB, so the byte cap admits
        // exactly one free buffer where the count cap allowed 4
        // (~100 MiB retained after a seek flush).
        let pool = FramePool::new(36);
        let layout = FrameLayout::compute(
            PixelFormat::P010,
            Dimensions::new(3840, 2160).expect("dims"),
            1,
        )
        .expect("layout");
        let len = layout.total_len();
        for i in 0..4 {
            let desc = FrameDescriptor::clear(
                layout,
                Timestamp::from_millis(i * 40),
                ColorDescription::BT709_SDR,
            );
            let lease = pool.adopt(desc, vec![7u8; len]).expect("adopt");
            let _ = lease.discard();
        }
        let stats = pool.stats();
        assert_eq!(stats.free_buffers, 1);
        assert!(stats.free_bytes >= len && stats.free_bytes < 2 * len);
    }

    #[test]
    fn dropped_unsignaled_submitted_buffer_is_not_recycled() {
        let pool = FramePool::new(1);
        let (submitted, _signal) = pool
            .acquire(descriptor(0))
            .expect("acquire")
            .submit(request(0));
        drop(submitted);
        assert_eq!(pool.in_flight(), 0, "slot returned");
        assert_eq!(
            pool.stats().free_buffers,
            0,
            "presenter may still read it: buffer discarded, not reused"
        );
    }
}
