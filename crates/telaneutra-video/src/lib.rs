//! Video contracts for telaneutra: frame leases, colour, capability
//! negotiation, presentation pacing and a pure Matroska demuxer.
//!
//! Design rules, in order:
//!
//! * **Typed state over flags.** A frame moves `Acquired -> Submitted ->
//!   Released` ([`frame::FrameLease`]); illegal transitions do not compile.
//!   Capability verdicts ([`caps::CapabilitySet`]) cannot claim "smooth"
//!   without "supported". Clear and protected frames are different storage
//!   variants, and protected frames expose no CPU pointer at all.
//! * **Colour is a tuple, not a guess.** Every frame carries a full CICP
//!   description ([`color::Cicp`]) plus HDR metadata and side data; the
//!   output side is an explicit [`color::OutputColorState`] negotiated
//!   against display capabilities.
//! * **Audio is the master clock.** [`clock::AudioMasterClock`] anchors
//!   media time to the audio device and tracks drift in ppm; the
//!   [`scheduler::VsyncScheduler`] holds early frames and drops late
//!   non-reference frames against vsync.
//! * **Hostile input is bounded.** The Matroska/EBML demuxer
//!   ([`matroska`]) parses over a caller-supplied [`reader::RangeReader`],
//!   never copies payloads it does not need, and enforces hard limits on
//!   depth, counts and sizes so arbitrary bytes cannot panic or exhaust it.
//!
//! The crate is std-only and forbids `unsafe`.

#![feature(portable_simd)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod caps;
pub mod clock;
pub mod color;
pub mod convert;
pub mod format;
pub mod frame;
pub mod gpu;
pub mod matroska;
pub mod present;
pub mod reader;
pub mod scheduler;
pub mod time;

pub use caps::{CapabilityProvider, CapabilitySet, Codec, CodecConfig};
pub use clock::AudioMasterClock;
pub use color::{Cicp, ColorDescription, OutputColorState};
pub use format::{Dimensions, FrameLayout, PixelFormat};
pub use frame::{
    Acquired, Fence, FenceId, FenceSignal, FrameLease, FramePool, FramePoolStats, Released,
    StorageKind, Submitted,
};
pub use gpu::{
    CpuFallbackReason, GpuPlane, GpuSurfaceDescriptor, GpuSurfaceError, GpuSurfaceHandle,
    GpuSurfaceKeepalive, GpuSurfaceKind, PresentPath, PresenterGpuCaps, negotiate_present_path,
};
pub use matroska::MatroskaDemuxer;
pub use present::{PresentFeedback, PresentRequest};
pub use reader::RangeReader;
pub use scheduler::VsyncScheduler;
pub use time::{MonotonicInstant, Rational, TimeDelta, Timestamp};
