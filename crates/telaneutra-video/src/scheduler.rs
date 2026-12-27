//! Vsync presentation scheduler.
//!
//! Policy, deliberately simple and total:
//!
//! * **Early frame: hold it.** A frame whose pts is after the vsync
//!   (beyond a small tolerance) waits; the previous frame repeats.
//! * **Late non-reference frame: drop it.** Once a disposable frame's
//!   whole presentation interval has passed, presenting it only adds
//!   latency; it is released and counted.
//! * **Late reference frame: present it anyway.** Dropping reference
//!   frames breaks prediction chains and judders worse than one late
//!   present; the scheduler catches up one frame per vsync.
//!
//! The queue is bounded and pts-ordered; both violations are reported
//! with the lease handed back, never silently swallowed.

use crate::frame::{Acquired, FrameLease, ReleaseReceipt};
use crate::time::{MonotonicInstant, TimeDelta, Timestamp};
use std::collections::VecDeque;
use std::fmt;

/// Frames the byte budget never takes away: below this many queued
/// frames the queue accepts regardless of bytes, so one huge frame
/// format cannot shrink the queue to a single frame and starve the
/// presenter on any decode jitter. The budget bounds retention
/// beyond this floor, it does not promise an absolute ceiling for
/// formats whose floor alone exceeds it (4K 10-bit).
const MIN_QUEUED_FRAMES: usize = 4;

/// Scheduler tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// Maximum queued frames before backpressure.
    pub max_queued: usize,
    /// Maximum CPU bytes of queued clear frames before
    /// backpressure. A frame-count cap alone scales with
    /// resolution: 32 queued frames are ~44 MiB at 720p I420 but
    /// ~100 MiB at 1080p and ~760 MiB at 4K P010, so the count
    /// that spans the buffer thresholds at film rates is not a
    /// memory bound. Protected (GPU-resident) frames hold no CPU
    /// bytes and are bounded by `max_queued` only. Zero disables
    /// the byte budget.
    pub max_queued_bytes: usize,
    /// How early a frame may be and still present at this vsync.
    /// Absorbs timestamp jitter; keep well under a frame interval.
    pub early_tolerance: TimeDelta,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_queued: 8,
            max_queued_bytes: 64 * 1024 * 1024,
            early_tolerance: TimeDelta::from_micros(500),
        }
    }
}

/// Counters for diagnostics and dropped-frame reporting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SchedulerStats {
    /// Frames handed to the presenter.
    pub presented: u64,
    /// Of those, how many were already past their interval (reference
    /// frames presented late to preserve the chain).
    pub presented_late: u64,
    /// Disposable frames dropped for lateness or queue pressure.
    pub dropped: u64,
    /// Vsyncs where the head frame was held as early.
    pub held: u64,
    /// Vsyncs with an empty queue.
    pub idle: u64,
}

/// What to do at one vsync.
#[derive(Debug)]
#[non_exhaustive]
pub enum VsyncAction {
    /// Present this frame now.
    Present(FrameLease<Acquired>),
    /// Head frame is early; repeat the previous frame and wake at
    /// `until` (its pts).
    Hold {
        /// Pts of the held frame.
        until: Timestamp,
    },
    /// Nothing queued.
    Idle,
}

/// The scheduler's decision for one vsync, including receipts of any
/// frames dropped while reaching it.
#[derive(Debug)]
pub struct VsyncDecision {
    /// The action to take.
    pub action: VsyncAction,
    /// Receipts of frames dropped at this vsync, in pts order.
    pub dropped: Vec<ReleaseReceipt>,
}

/// Why a push was refused. The lease is handed back.
#[derive(Debug)]
pub struct PushError {
    /// The refused lease.
    pub lease: FrameLease<Acquired>,
    /// The reason.
    pub kind: PushErrorKind,
}

/// Push refusal reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushErrorKind {
    /// Pts went backwards relative to the queue tail.
    OutOfOrder,
    /// Queue full of frames that may not be dropped.
    Backpressure,
}

impl fmt::Display for PushErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfOrder => write!(f, "frame pts out of order"),
            Self::Backpressure => write!(f, "scheduler queue full"),
        }
    }
}

/// The vsync scheduler. Feed decoded frames with [`Self::push`], call
/// [`Self::on_vsync`] once per display refresh with the audio-master
/// media time at that vsync.
#[derive(Debug)]
pub struct VsyncScheduler {
    config: SchedulerConfig,
    queue: VecDeque<FrameLease<Acquired>>,
    stats: SchedulerStats,
}

impl VsyncScheduler {
    /// A scheduler with the given configuration.
    pub fn new(config: SchedulerConfig) -> Self {
        Self {
            config: SchedulerConfig {
                max_queued: config.max_queued.max(1),
                ..config
            },
            queue: VecDeque::new(),
            stats: SchedulerStats::default(),
        }
    }

    /// Queued frame count.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// CPU bytes retained by queued clear frames.
    pub fn queued_bytes(&self) -> usize {
        self.queue.iter().map(|frame| frame.cpu_bytes()).sum()
    }

    /// True when another frame would meet backpressure: the count
    /// cap, or the byte budget once the floor is queued. The pump
    /// checks this before demuxing more instead of decoding a
    /// frame only to hold it as pending against a full queue.
    pub fn is_full(&self) -> bool {
        if self.queue.len() >= self.config.max_queued {
            return true;
        }
        self.config.max_queued_bytes > 0
            && self.queue.len() >= MIN_QUEUED_FRAMES
            && self.queued_bytes() >= self.config.max_queued_bytes
    }

    /// Diagnostic counters.
    pub fn stats(&self) -> SchedulerStats {
        self.stats
    }

    /// Queue a decoded frame. Frames must arrive in pts order.
    ///
    /// On a full queue the oldest droppable (non-reference) frame is
    /// dropped to make room; if none is droppable, the push is refused
    /// with [`PushErrorKind::Backpressure`] and the lease returned.
    pub fn push(&mut self, lease: FrameLease<Acquired>) -> Result<(), PushError> {
        if let Some(tail) = self.queue.back()
            && lease.pts() < tail.pts()
        {
            return Err(PushError {
                lease,
                kind: PushErrorKind::OutOfOrder,
            });
        }
        if self.is_full() {
            let droppable = self
                .queue
                .iter()
                .position(|f| f.reference_kind().is_droppable());
            match droppable {
                Some(index) => {
                    if let Some(victim) = self.queue.remove(index) {
                        let _ = victim.drop_late().into_receipt();
                        self.stats.dropped += 1;
                    }
                }
                None => {
                    return Err(PushError {
                        lease,
                        kind: PushErrorKind::Backpressure,
                    });
                }
            }
        }
        self.queue.push_back(lease);
        Ok(())
    }

    /// Decide what happens at the vsync whose media time is `vsync_time`
    /// (from the audio-master clock).
    pub fn on_vsync(&mut self, vsync_time: Timestamp) -> VsyncDecision {
        let mut dropped = Vec::new();
        // Drain expired disposable frames at the head. A frame is
        // expired when its whole interval [pts, pts+duration) is past;
        // without a duration, the next frame's pts bounds it.
        loop {
            let expired_droppable = match self.queue.front() {
                Some(head) if head.reference_kind().is_droppable() => {
                    let end = head
                        .end_pts()
                        .or_else(|| self.queue.get(1).map(|next| next.pts()));
                    matches!(end, Some(end) if end <= vsync_time)
                }
                _ => false,
            };
            if !expired_droppable {
                break;
            }
            if let Some(victim) = self.queue.pop_front() {
                dropped.push(victim.drop_late().into_receipt());
                self.stats.dropped += 1;
            }
        }

        let action = match self.queue.front() {
            None => {
                self.stats.idle += 1;
                VsyncAction::Idle
            }
            Some(head) if head.pts() > vsync_time + self.config.early_tolerance => {
                self.stats.held += 1;
                VsyncAction::Hold { until: head.pts() }
            }
            Some(_) => match self.queue.pop_front() {
                Some(frame) => {
                    self.stats.presented += 1;
                    if matches!(frame.end_pts(), Some(end) if end <= vsync_time) {
                        self.stats.presented_late += 1;
                    }
                    VsyncAction::Present(frame)
                }
                None => VsyncAction::Idle,
            },
        };
        VsyncDecision { action, dropped }
    }

    /// Flush every queued frame (seek, stream switch), returning their
    /// receipts in pts order.
    pub fn flush(&mut self) -> Vec<ReleaseReceipt> {
        let mut receipts = Vec::with_capacity(self.queue.len());
        while let Some(frame) = self.queue.pop_front() {
            receipts.push(frame.discard().into_receipt());
        }
        receipts
    }
}

/// Estimates the display refresh interval from observed vsync instants,
/// for predicting the next vsync and sizing tolerances.
#[derive(Debug, Clone, Copy, Default)]
pub struct VsyncEstimator {
    last: Option<MonotonicInstant>,
    interval: Option<TimeDelta>,
}

impl VsyncEstimator {
    /// A fresh estimator with no observations.
    pub const fn new() -> Self {
        Self {
            last: None,
            interval: None,
        }
    }

    /// Record a vsync instant; returns the smoothed interval once at
    /// least two vsyncs have been seen. Implausible intervals (below
    /// 1 ms or above 100 ms) reset the estimate instead of poisoning it.
    pub fn observe(&mut self, now: MonotonicInstant) -> Option<TimeDelta> {
        if let Some(last) = self.last {
            let delta = now - last;
            if delta < TimeDelta::from_millis(1) || delta > TimeDelta::from_millis(100) {
                self.interval = None;
            } else {
                self.interval = Some(match self.interval {
                    // EWMA with weight 1/4, in integer nanoseconds.
                    Some(prev) => TimeDelta::from_nanos(
                        prev.as_nanos() + (delta.as_nanos() - prev.as_nanos()) / 4,
                    ),
                    None => delta,
                });
            }
        }
        self.last = Some(now);
        self.interval
    }

    /// Smoothed refresh interval, when known.
    pub const fn interval(&self) -> Option<TimeDelta> {
        self.interval
    }

    /// Predicted instant of the next vsync, when known.
    pub fn predict_next(&self) -> Option<MonotonicInstant> {
        match (self.last, self.interval) {
            (Some(last), Some(interval)) => Some(last + interval),
            _ => None,
        }
    }

    /// Refresh rate in Hz, when known.
    pub fn refresh_hz(&self) -> Option<f64> {
        self.interval
            .map(|i| 1e9 / i.as_nanos() as f64)
            .filter(|hz| hz.is_finite())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorDescription;
    use crate::format::{Dimensions, FrameLayout, PixelFormat};
    use crate::frame::{FrameDescriptor, FramePool, ReferenceKind};

    fn frame(pool: &FramePool, pts_ms: i64, reference: ReferenceKind) -> FrameLease<Acquired> {
        let layout =
            FrameLayout::compute(PixelFormat::Nv12, Dimensions::new(64, 64).expect("dims"), 1)
                .expect("layout");
        let mut desc = FrameDescriptor::clear(
            layout,
            Timestamp::from_millis(pts_ms),
            ColorDescription::BT709_SDR,
        );
        desc.duration = Some(TimeDelta::from_millis(40));
        desc.reference = reference;
        pool.acquire(desc).expect("acquire")
    }

    #[test]
    fn early_frame_is_held() {
        let pool = FramePool::new(4);
        let mut sched = VsyncScheduler::new(SchedulerConfig::default());
        sched
            .push(frame(&pool, 100, ReferenceKind::Reference))
            .expect("push");
        let decision = sched.on_vsync(Timestamp::from_millis(50));
        assert!(matches!(decision.action, VsyncAction::Hold { .. }));
        assert_eq!(sched.queued(), 1);
        let decision = sched.on_vsync(Timestamp::from_millis(100));
        assert!(matches!(decision.action, VsyncAction::Present(_)));
    }

    #[test]
    fn late_non_reference_dropped_reference_presented() {
        let pool = FramePool::new(8);
        let mut sched = VsyncScheduler::new(SchedulerConfig::default());
        // B-frame at 0..40, P-frame at 40..80; vsync arrives at 200.
        sched
            .push(frame(&pool, 0, ReferenceKind::NonReference))
            .expect("push b");
        sched
            .push(frame(&pool, 40, ReferenceKind::Reference))
            .expect("push p");
        let decision = sched.on_vsync(Timestamp::from_millis(200));
        assert_eq!(decision.dropped.len(), 1);
        assert_eq!(decision.dropped[0].pts, Timestamp::ZERO);
        match decision.action {
            VsyncAction::Present(frame) => {
                assert_eq!(frame.pts(), Timestamp::from_millis(40));
            }
            other => panic!("expected present, got {other:?}"),
        }
        assert_eq!(sched.stats().dropped, 1);
        assert_eq!(sched.stats().presented_late, 1);
    }

    #[test]
    fn out_of_order_and_backpressure_hand_lease_back() {
        let pool = FramePool::new(8);
        let mut sched = VsyncScheduler::new(SchedulerConfig {
            max_queued: 1,
            ..SchedulerConfig::default()
        });
        sched
            .push(frame(&pool, 100, ReferenceKind::Reference))
            .expect("push");
        let err = sched
            .push(frame(&pool, 50, ReferenceKind::Reference))
            .expect_err("out of order");
        assert_eq!(err.kind, PushErrorKind::OutOfOrder);
        drop(err.lease);
        let err = sched
            .push(frame(&pool, 140, ReferenceKind::Reference))
            .expect_err("full of reference frames");
        assert_eq!(err.kind, PushErrorKind::Backpressure);
        drop(err.lease);
        assert_eq!(pool.in_flight(), 1, "refused leases were dropped");
    }

    #[test]
    fn full_queue_drops_oldest_disposable() {
        let pool = FramePool::new(8);
        let mut sched = VsyncScheduler::new(SchedulerConfig {
            max_queued: 2,
            ..SchedulerConfig::default()
        });
        sched
            .push(frame(&pool, 0, ReferenceKind::NonReference))
            .expect("push");
        sched
            .push(frame(&pool, 40, ReferenceKind::Reference))
            .expect("push");
        sched
            .push(frame(&pool, 80, ReferenceKind::Reference))
            .expect("push makes room");
        assert_eq!(sched.stats().dropped, 1);
        assert_eq!(sched.queued(), 2);
    }

    #[test]
    fn byte_budget_bounds_queue_below_count_cap() {
        let pool = FramePool::new(36);
        let frame_bytes = frame(&pool, 0, ReferenceKind::Reference).cpu_bytes();
        let mut sched = VsyncScheduler::new(SchedulerConfig {
            max_queued: 32,
            max_queued_bytes: 4 * frame_bytes,
            ..SchedulerConfig::default()
        });
        for i in 0..4 {
            sched
                .push(frame(&pool, i * 40, ReferenceKind::Reference))
                .expect("push within budget");
        }
        assert!(sched.is_full());
        assert_eq!(sched.queued_bytes(), 4 * frame_bytes);
        let err = sched
            .push(frame(&pool, 160, ReferenceKind::Reference))
            .expect_err("byte budget is backpressure");
        assert_eq!(err.kind, PushErrorKind::Backpressure);
        drop(err.lease);
        // The floor: a budget smaller than one frame still queues
        // MIN_QUEUED_FRAMES before refusing.
        let mut sched = VsyncScheduler::new(SchedulerConfig {
            max_queued: 32,
            max_queued_bytes: 1,
            ..SchedulerConfig::default()
        });
        for i in 0..MIN_QUEUED_FRAMES {
            sched
                .push(frame(&pool, i as i64 * 40, ReferenceKind::Reference))
                .expect("floor frame");
        }
        assert!(sched.is_full());
        assert!(
            sched
                .push(frame(&pool, 999, ReferenceKind::Reference))
                .is_err()
        );
    }

    #[test]
    fn vsync_estimator_tracks_60hz() {
        let mut est = VsyncEstimator::new();
        let step = 16_666_667i64;
        for i in 0..10 {
            est.observe(MonotonicInstant::from_nanos(i * step));
        }
        let hz = est.refresh_hz().expect("known");
        assert!((hz - 60.0).abs() < 0.1, "hz {hz}");
        assert!(est.predict_next().is_some());
        // A 1 s gap (display sleep) resets rather than poisons.
        est.observe(MonotonicInstant::from_nanos(10 * step + 1_000_000_000));
        assert!(est.interval().is_none());
    }
}
