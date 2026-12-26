//! Presentation request/feedback contract between the scheduler and the
//! presenter (compositor, swapchain, overlay plane).

use crate::color::OutputColorState;
use crate::time::Timestamp;

/// How a frame should reach the display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PresentMode {
    /// Present at the next vsync at or after the target time. The
    /// normal video path: no tearing, predictable cadence.
    #[default]
    Vsync,
    /// Present as soon as possible, tearing allowed. For scrubbing and
    /// latency-critical stills, not steady playback.
    Immediate,
    /// Mailbox: replace any not-yet-presented frame. Latest wins.
    Mailbox,
}

/// A request to present one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentRequest {
    /// Media time the frame is for.
    pub target: Timestamp,
    /// Presentation mode.
    pub mode: PresentMode,
    /// Colour state negotiated for the output; attached per request so
    /// the presenter never re-derives it.
    pub output: OutputColorState,
}

impl PresentRequest {
    /// A vsync-aligned request.
    pub const fn new(target: Timestamp, output: OutputColorState) -> Self {
        Self {
            target,
            mode: PresentMode::Vsync,
            output,
        }
    }

    /// Override the presentation mode.
    pub const fn with_mode(mut self, mode: PresentMode) -> Self {
        self.mode = mode;
        self
    }
}

/// What actually happened to a submitted frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PresentOutcome {
    /// The frame reached the display.
    Presented,
    /// The frame was dropped before display (late, or presenter policy).
    Dropped,
    /// A newer frame replaced it in mailbox mode.
    Replaced,
}

/// Feedback closing the loop on a [`PresentRequest`]. The scheduler uses
/// `presented_at` and `vsync_sequence` to measure cadence error instead
/// of assuming the request was honoured exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentFeedback {
    /// What happened.
    pub outcome: PresentOutcome,
    /// Media-clock time at which the frame became visible; required
    /// when `outcome` is [`PresentOutcome::Presented`].
    pub presented_at: Option<Timestamp>,
    /// Monotonic vsync counter of the presentation, when known.
    pub vsync_sequence: Option<u64>,
}

impl PresentFeedback {
    /// The frame was presented at `at`, on vsync `sequence`.
    pub const fn presented(at: Timestamp, sequence: u64) -> Self {
        Self {
            outcome: PresentOutcome::Presented,
            presented_at: Some(at),
            vsync_sequence: Some(sequence),
        }
    }

    /// The frame was dropped.
    pub const fn dropped() -> Self {
        Self {
            outcome: PresentOutcome::Dropped,
            presented_at: None,
            vsync_sequence: None,
        }
    }

    /// The frame was replaced by a newer one.
    pub const fn replaced() -> Self {
        Self {
            outcome: PresentOutcome::Replaced,
            presented_at: None,
            vsync_sequence: None,
        }
    }

    /// Structural validity: presented feedback must carry a time.
    pub const fn is_valid(&self) -> bool {
        match self.outcome {
            PresentOutcome::Presented => self.presented_at.is_some(),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Cicp;

    #[test]
    fn feedback_validity() {
        assert!(PresentFeedback::presented(Timestamp::ZERO, 7).is_valid());
        assert!(PresentFeedback::dropped().is_valid());
        let bogus = PresentFeedback {
            outcome: PresentOutcome::Presented,
            presented_at: None,
            vsync_sequence: None,
        };
        assert!(!bogus.is_valid());
        let req = PresentRequest::new(
            Timestamp::from_millis(40),
            OutputColorState::Sdr {
                cicp: Cicp::BT709_LIMITED,
            },
        );
        assert_eq!(req.mode, PresentMode::Vsync);
    }
}
