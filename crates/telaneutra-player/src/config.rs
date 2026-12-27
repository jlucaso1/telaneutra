//! Player configuration: buffer thresholds in seconds of media,
//! subtitle/audio policy, hardware policy, and the bounds that keep
//! every pump terminating.

use telaneutra_video::color::{Cicp, OutputColorState};
use telaneutra_video::scheduler::SchedulerConfig;
use telaneutra_video::time::TimeDelta;

use crate::decoder::HwPolicy;
use crate::error::PlayerError;

/// How much media to buffer before each playback (re)start, and how
/// far ahead to keep buffering while playing.
///
/// The thresholds are deliberately separate: starting fast (TTFF) and
/// resuming after a stall want different amounts — resuming on the
/// startup threshold flaps between playing and stalling on a marginal
/// source, so `resume` is normally larger. Invariant, enforced by
/// [`BufferPolicy::new`]: every threshold is positive and no larger
/// than `target`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferPolicy {
    startup: TimeDelta,
    resume: TimeDelta,
    seek: TimeDelta,
    target: TimeDelta,
}

impl BufferPolicy {
    /// A policy from its four thresholds.
    pub fn new(
        startup: TimeDelta,
        resume: TimeDelta,
        seek: TimeDelta,
        target: TimeDelta,
    ) -> Result<Self, PlayerError> {
        for (name, value) in [
            ("startup", startup),
            ("resume", resume),
            ("seek", seek),
            ("target", target),
        ] {
            if value <= TimeDelta::ZERO {
                return Err(PlayerError::InvalidConfig(format!(
                    "buffer {name} threshold must be positive"
                )));
            }
            if value > target {
                return Err(PlayerError::InvalidConfig(format!(
                    "buffer {name} threshold exceeds target"
                )));
            }
        }
        Ok(Self {
            startup,
            resume,
            seek,
            target,
        })
    }

    /// Buffered media required before first playback (TTFF knob).
    pub const fn startup(&self) -> TimeDelta {
        self.startup
    }

    /// Buffered media required to resume after a stall.
    pub const fn resume(&self) -> TimeDelta {
        self.resume
    }

    /// Buffered media required to play after a seek.
    pub const fn seek(&self) -> TimeDelta {
        self.seek
    }

    /// How far ahead of the playhead the pump keeps buffering.
    pub const fn target(&self) -> TimeDelta {
        self.target
    }
}

impl Default for BufferPolicy {
    /// 750 ms to start or seek, 3 s to resume after a stall, 10 s
    /// buffered ahead while playing.
    fn default() -> Self {
        Self {
            startup: TimeDelta::from_millis(750),
            resume: TimeDelta::from_secs(3),
            seek: TimeDelta::from_millis(750),
            target: TimeDelta::from_secs(10),
        }
    }
}

/// Which subtitle track to select when a stream opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtitlePolicy {
    /// No subtitles until the user picks a track.
    Off,
    /// Pick by preferred language tags (as stored in the container,
    /// e.g. `por`, `eng`; matching is case-insensitive and accepts a
    /// prefix in either direction, so `pt` matches `pt-BR`), then a
    /// forced track, then the container default, then the first
    /// enabled subtitle track.
    Auto {
        /// Preferred language tags, most preferred first.
        preferred_languages: Vec<String>,
    },
    /// Select exactly this track number; opening fails typed when the
    /// container has no such subtitle track.
    Track(u64),
}

impl Default for SubtitlePolicy {
    fn default() -> Self {
        Self::Auto {
            preferred_languages: Vec::new(),
        }
    }
}

/// Which audio track to demux for the host audio path when a
/// stream opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPolicy {
    /// No audio: packets are counted and skipped unread, exactly
    /// like an unselected track. Zero audio cost.
    Off,
    /// Pick by decodability first (an audible track beats a silent
    /// preferred-language one), then preferred language tags (as
    /// stored in the container, e.g. `por`, `eng`; matching is
    /// case-insensitive and accepts a prefix in either direction,
    /// so `pt` matches `pt-BR`), then the container default, then
    /// the first enabled audio track. See
    /// [`crate::select_audio_track`].
    Auto {
        /// Preferred language tags, most preferred first.
        preferred_languages: Vec<String>,
    },
    /// Select exactly this track number; opening fails typed when
    /// the container has no such audio track.
    Track(u64),
}

impl Default for AudioPolicy {
    fn default() -> Self {
        Self::Auto {
            preferred_languages: Vec::new(),
        }
    }
}

/// Everything the player needs decided up front.
#[derive(Debug, Clone)]
pub struct PlayerConfig {
    /// Buffer thresholds.
    pub buffer: BufferPolicy,
    /// Vsync scheduler tuning (queue bound, early tolerance).
    pub scheduler: SchedulerConfig,
    /// Frame pool capacity. Must exceed the scheduler queue by at
    /// least two (one frame in flight to the presenter, one decoded
    /// frame waiting for queue room) or playback deadlocks against
    /// its own backpressure.
    pub frame_pool_capacity: usize,
    /// Audio sample rate for the master clock.
    pub sample_rate: u32,
    /// Colour state attached to every present request.
    pub output: OutputColorState,
    /// Hardware decode policy.
    pub hw: HwPolicy,
    /// Subtitle selection at open.
    pub subtitles: SubtitlePolicy,
    /// Audio track selection at open.
    pub audio: AudioPolicy,
    /// Hard bound on demux/decode steps in one pump call, so a
    /// hostile stream or a misbehaving decoder cannot spin the host
    /// loop forever. Exhaustion is reported, not hidden.
    pub max_pump_steps: usize,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            buffer: BufferPolicy::default(),
            scheduler: SchedulerConfig {
                max_queued: 12,
                ..SchedulerConfig::default()
            },
            frame_pool_capacity: 16,
            sample_rate: 48_000,
            output: OutputColorState::Sdr {
                cicp: Cicp::BT709_LIMITED,
            },
            hw: HwPolicy::default(),
            subtitles: SubtitlePolicy::default(),
            audio: AudioPolicy::default(),
            max_pump_steps: 512,
        }
    }
}

impl PlayerConfig {
    /// Check the cross-field invariants. [`crate::Player::new`] calls
    /// this; call it directly to validate a config before building.
    pub fn validate(&self) -> Result<(), PlayerError> {
        if self.frame_pool_capacity < self.scheduler.max_queued + 2 {
            return Err(PlayerError::InvalidConfig(format!(
                "frame pool capacity {} must exceed scheduler queue {} by at least 2",
                self.frame_pool_capacity, self.scheduler.max_queued
            )));
        }
        if self.sample_rate == 0 {
            return Err(PlayerError::InvalidConfig(
                "sample rate must be positive".into(),
            ));
        }
        if self.max_pump_steps == 0 {
            return Err(PlayerError::InvalidConfig(
                "max pump steps must be positive".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_policy_rejects_inverted_thresholds() {
        let ok = BufferPolicy::new(
            TimeDelta::from_millis(500),
            TimeDelta::from_secs(2),
            TimeDelta::from_millis(500),
            TimeDelta::from_secs(8),
        );
        assert!(ok.is_ok());
        // Resume above target could never be satisfied: the pump
        // stops at target, so playback would stall forever.
        assert!(matches!(
            BufferPolicy::new(
                TimeDelta::from_millis(500),
                TimeDelta::from_secs(9),
                TimeDelta::from_millis(500),
                TimeDelta::from_secs(8),
            ),
            Err(PlayerError::InvalidConfig(_))
        ));
        assert!(matches!(
            BufferPolicy::new(
                TimeDelta::ZERO,
                TimeDelta::from_secs(2),
                TimeDelta::from_millis(500),
                TimeDelta::from_secs(8),
            ),
            Err(PlayerError::InvalidConfig(_))
        ));
    }

    #[test]
    fn config_rejects_pool_that_deadlocks_scheduler() {
        let config = PlayerConfig {
            frame_pool_capacity: 12,
            ..PlayerConfig::default()
        };
        assert!(matches!(
            config.validate(),
            Err(PlayerError::InvalidConfig(_))
        ));
        assert!(PlayerConfig::default().validate().is_ok());
    }
}
