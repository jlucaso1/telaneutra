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
//! Storage is split by trust: [`StorageKind::Clear`] frames own CPU
//! planes; [`StorageKind::Protected`] frames (DRM / secure decoder /
//! external surface) carry only an opaque handle and expose no CPU
//! pointer through any API in this crate.

use crate::color::{ColorDescription, SideData};
use crate::format::{FrameLayout, PlaneView};
use crate::present::{PresentFeedback, PresentOutcome, PresentRequest};
use crate::time::{TimeDelta, Timestamp};
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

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

enum Storage {
    Clear(Vec<u8>),
    Protected {
        handle: ProtectedHandle,
        kind: ProtectionKind,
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
    request: Option<PresentRequest>,
    receipt: Option<ReleaseReceipt>,
    pool: PoolState,
    slot_held: bool,
}

#[derive(Clone)]
struct PoolState {
    capacity: usize,
    in_flight: Arc<AtomicUsize>,
    next_id: Arc<AtomicU64>,
}

impl PoolState {
    fn release_slot(&self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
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

    /// Acquire a lease. Clear frames get a zeroed contiguous allocation
    /// sized by the layout; protected frames allocate nothing.
    pub fn acquire(&self, descriptor: FrameDescriptor) -> Result<FrameLease<Acquired>, FrameError> {
        descriptor
            .color
            .validate()
            .map_err(FrameError::InvalidColor)?;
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
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        let storage = match descriptor.storage {
            StorageKind::Clear => Storage::Clear(vec![0u8; descriptor.layout.total_len()]),
            StorageKind::Protected { handle, kind } => Storage::Protected { handle, kind },
        };
        let id = FrameId(self.state.next_id.fetch_add(1, Ordering::AcqRel));
        Ok(FrameLease {
            inner: Box::new(FrameInner {
                id,
                layout: descriptor.layout,
                pts: descriptor.pts,
                duration: descriptor.duration,
                color: descriptor.color,
                reference: descriptor.reference,
                side_data: descriptor.side_data,
                storage,
                request: None,
                receipt: None,
                pool: self.state.clone(),
                slot_held: true,
            }),
            _state: PhantomData,
        })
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
            .finish()
    }
}

impl<S> Drop for FrameLease<S> {
    fn drop(&mut self) {
        if self.inner.slot_held {
            self.inner.slot_held = false;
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
            Storage::Clear(_) => None,
        }
    }

    /// CPU bytes of a clear frame; `None` for protected frames.
    pub fn cpu_data(&self) -> Option<&[u8]> {
        match &self.inner.storage {
            Storage::Clear(data) => Some(data),
            Storage::Protected { .. } => None,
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
        });
        if self.inner.slot_held {
            self.inner.slot_held = false;
            self.inner.pool.release_slot();
        }
        // Free pixels at release: a released lease is only a receipt.
        self.inner.storage = Storage::Clear(Vec::new());
        self.transition()
    }
}

impl FrameLease<Acquired> {
    /// Mutable CPU bytes of a clear frame; `None` for protected frames.
    pub fn cpu_data_mut(&mut self) -> Option<&mut [u8]> {
        match &mut self.inner.storage {
            Storage::Clear(data) => Some(data),
            Storage::Protected { .. } => None,
        }
    }

    /// Attach side data before submission.
    pub fn push_side_data(&mut self, data: SideData) {
        self.inner.side_data.push(data);
    }

    /// Hand the frame to the presenter. After this call the frame is
    /// immutable; the only way forward is [`FrameLease::complete`].
    pub fn submit(mut self, request: PresentRequest) -> FrameLease<Submitted> {
        self.inner.request = Some(request);
        self.transition()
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
    /// "presented" outcome with no presentation time) returns the lease
    /// unchanged alongside the error.
    pub fn complete(
        self,
        feedback: PresentFeedback,
    ) -> Result<FrameLease<Released>, (Self, FrameError)> {
        if !feedback.is_valid() {
            return Err((self, FrameError::InvalidFeedback));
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
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PoolExhausted { capacity } => {
                write!(f, "frame pool exhausted (capacity {capacity})")
            }
            Self::InvalidColor(e) => write!(f, "invalid colour description: {e}"),
            Self::InvalidFeedback => write!(f, "invalid present feedback"),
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
        let submitted = frame.submit(request(0));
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
        let submitted = pool
            .acquire(descriptor(0))
            .expect("acquire")
            .submit(request(0));
        let bogus = PresentFeedback {
            outcome: PresentOutcome::Presented,
            presented_at: None,
            vsync_sequence: None,
        };
        let (submitted, err) = submitted.complete(bogus).expect_err("invalid");
        assert_eq!(err, FrameError::InvalidFeedback);
        assert!(submitted.complete(PresentFeedback::dropped()).is_ok());
    }
}
