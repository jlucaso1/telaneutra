//! Volume and mute with click-free gain ramps.
//!
//! Gain changes are smoothed per frame (5 ms time constant) so
//! dragging a slider or toggling mute never produces a step
//! discontinuity. Mute remembers the gain; unmuting ramps back.

/// Largest gain accepted: +6 dB of headroom over unity.
pub const MAX_GAIN: f32 = 2.0;

/// Volume state for one output stream.
#[derive(Debug, Clone)]
pub struct Volume {
    /// User gain, `0.0..=MAX_GAIN`, remembered across mute.
    gain: f32,
    muted: bool,
    /// Smoothed gain actually being applied.
    current: f32,
    /// Per-frame smoothing coefficient.
    alpha: f32,
}

impl Volume {
    /// Unity gain, unmuted, for a stream at `sample_rate` (sets the
    /// ramp speed; 0 is clamped to 48 kHz).
    pub fn new(sample_rate: u32) -> Self {
        let rate = if sample_rate == 0 {
            48_000
        } else {
            sample_rate
        };
        // 5 ms time constant: alpha = 1 - exp(-1 / (rate * 0.005)).
        let alpha = 1.0 - crate::det::exp_small(-1.0 / (rate as f64 * 0.005));
        Self {
            gain: 1.0,
            muted: false,
            current: 1.0,
            alpha: alpha as f32,
        }
    }

    /// User gain (`0.0..=MAX_GAIN`), independent of mute.
    pub const fn gain(&self) -> f32 {
        self.gain
    }

    /// Set user gain, clamped to `0.0..=MAX_GAIN`. Ramps smoothly
    /// from the current level.
    pub fn set_gain(&mut self, gain: f32) {
        self.gain = if gain.is_finite() {
            gain.clamp(0.0, MAX_GAIN)
        } else {
            0.0
        };
    }

    /// Set gain and mute with no ramp: stream start, where the
    /// remembered volume must apply from the first frame instead
    /// of ramping down from unity.
    pub fn set_gain_immediate(&mut self, gain: f32, muted: bool) {
        self.set_gain(gain);
        self.muted = muted;
        self.current = self.target_gain();
    }

    /// Set user gain from decibels (`0 dB` = unity, `-inf` or below
    /// -60 dB = silence).
    pub fn set_gain_db(&mut self, db: f32) {
        if db <= -60.0 {
            self.set_gain(0.0);
        } else {
            self.set_gain(10f32.powf(db / 20.0));
        }
    }

    /// User gain in decibels (`-inf` at zero gain).
    pub fn gain_db(&self) -> f32 {
        if self.gain <= 0.0 {
            f32::NEG_INFINITY
        } else {
            20.0 * self.gain.log10()
        }
    }

    /// Whether mute is engaged.
    pub const fn is_muted(&self) -> bool {
        self.muted
    }

    /// Engage or release mute. Gain is remembered; both transitions
    /// ramp.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Toggle mute, returning the new state.
    pub fn toggle_mute(&mut self) -> bool {
        self.muted = !self.muted;
        self.muted
    }

    /// Gain the ramp is heading for (0 while muted).
    pub const fn target_gain(&self) -> f32 {
        if self.muted { 0.0 } else { self.gain }
    }

    /// Whether the ramp has settled at the target (within audibility).
    pub fn is_settled(&self) -> bool {
        (self.current - self.target_gain()).abs() < 1e-4
    }

    /// Apply volume in place to interleaved samples. The same
    /// smoothed gain multiplies every channel of a frame, so the
    /// stereo image never wobbles during a ramp.
    pub fn apply(&mut self, samples: &mut [f32], channels: u16) {
        let channels = (channels as usize).max(1);
        let target = self.target_gain();
        if self.is_settled() {
            self.current = target;
            if target == 1.0 {
                return;
            }
            if target == 0.0 {
                samples.fill(0.0);
                return;
            }
            for sample in samples.iter_mut() {
                *sample *= target;
            }
            return;
        }
        for frame in samples.chunks_mut(channels) {
            self.current += (target - self.current) * self.alpha;
            if (target - self.current).abs() < 1e-4 {
                self.current = target;
            }
            for sample in frame.iter_mut() {
                *sample *= self.current;
            }
        }
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self::new(48_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_ramps_to_silence_and_back() {
        let mut volume = Volume::new(48_000);
        volume.set_gain(0.5);
        let mut samples = vec![1.0f32; 48_000];
        volume.apply(&mut samples, 1);
        assert!((samples[47_999] - 0.5).abs() < 0.001);
        volume.set_muted(true);
        let mut samples = vec![1.0f32; 48_000];
        volume.apply(&mut samples, 1);
        // Ramp, not a step: first sample still near 0.5, tail silent.
        assert!(samples[0] > 0.49);
        assert_eq!(samples[47_999], 0.0);
        assert_eq!(volume.gain(), 0.5);
        volume.set_muted(false);
        let mut samples = vec![1.0f32; 48_000];
        volume.apply(&mut samples, 1);
        assert!((samples[47_999] - 0.5).abs() < 0.001);
    }

    #[test]
    fn gain_clamps_and_db_round_trips() {
        let mut volume = Volume::default();
        volume.set_gain(10.0);
        assert_eq!(volume.gain(), MAX_GAIN);
        volume.set_gain_db(-6.0);
        assert!((volume.gain() - 0.501).abs() < 0.002);
        assert!((volume.gain_db() + 6.0).abs() < 0.05);
        volume.set_gain_db(-100.0);
        assert_eq!(volume.gain(), 0.0);
    }
}
