//! Audio-master clock with drift tracking.
//!
//! Audio hardware runs at its own rate; the display and the host
//! monotonic clock run at theirs. If video follows the host clock, A/V
//! sync walks away at the relative drift (tens to hundreds of ppm —
//! audible within minutes). So media time is anchored to the audio
//! device: each audio callback reports how many frames have actually
//! been rendered, and this clock converts that into media time, tracks
//! the drift in ppm, and decides between slewing (rate adjustment) and
//! snapping (seek / discontinuity) when observations disagree.

use crate::time::{MonotonicInstant, TimeDelta, Timestamp};

/// Largest drift magnitude the estimator will believe, in ppm. Real
/// audio clocks are within a few hundred ppm; beyond this the
/// observation is treated as a discontinuity, not drift.
pub const MAX_DRIFT_PPM: i32 = 5_000;

/// What the clock did with an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncAction {
    /// Observation matched prediction; drift estimate refined.
    Slewed,
    /// Error exceeded the snap threshold; clock re-anchored outright.
    /// The scheduler should flush and re-sync rather than catch up.
    Snapped,
}

/// Result of feeding one audio observation to the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncReport {
    /// Observed minus predicted media time at the observation instant.
    pub error: TimeDelta,
    /// Current drift estimate after the observation, ppm. Positive
    /// means media time runs fast relative to the monotonic clock.
    pub drift_ppm: i32,
    /// How the clock absorbed the observation.
    pub action: SyncAction,
}

/// Media clock anchored to the audio device.
#[derive(Debug, Clone)]
pub struct AudioMasterClock {
    sample_rate: u32,
    anchor_media: Timestamp,
    anchor_mono: MonotonicInstant,
    drift_ppm: i32,
    last_observation: Option<(MonotonicInstant, Timestamp)>,
    snap_threshold: TimeDelta,
}

impl AudioMasterClock {
    /// Start at `start_pts` as of monotonic instant `now`.
    /// `sample_rate` 0 is clamped to 48 kHz.
    pub fn new(sample_rate: u32, start_pts: Timestamp, now: MonotonicInstant) -> Self {
        Self {
            sample_rate: if sample_rate == 0 {
                48_000
            } else {
                sample_rate
            },
            anchor_media: start_pts,
            anchor_mono: now,
            drift_ppm: 0,
            last_observation: None,
            snap_threshold: TimeDelta::from_millis(100),
        }
    }

    /// Audio sample rate in Hz.
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Current drift estimate in ppm.
    pub const fn drift_ppm(&self) -> i32 {
        self.drift_ppm
    }

    /// Set the error magnitude above which observations snap instead of
    /// slew. Default 100 ms.
    pub fn set_snap_threshold(&mut self, threshold: TimeDelta) {
        self.snap_threshold = threshold.abs();
    }

    /// Media time at monotonic instant `now`, drift applied.
    pub fn media_time_at(&self, now: MonotonicInstant) -> Timestamp {
        let elapsed = (now - self.anchor_mono).as_nanos() as i128;
        let drifted = elapsed + elapsed * self.drift_ppm as i128 / 1_000_000;
        let ns = self.anchor_media.as_nanos() as i128 + drifted;
        Timestamp::from_nanos(ns.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    }

    /// Media time corresponding to `frames_rendered` audio frames since
    /// `stream_start_pts`. Exact rational arithmetic, no float.
    pub fn pts_for_frames(&self, stream_start_pts: Timestamp, frames_rendered: u64) -> Timestamp {
        let ns = frames_rendered as i128 * 1_000_000_000 / self.sample_rate as i128;
        stream_start_pts + TimeDelta::from_nanos(ns.clamp(0, i64::MAX as i128) as i64)
    }

    /// Audio frames between two media timestamps at this sample rate.
    pub fn frames_between(&self, from: Timestamp, to: Timestamp) -> i64 {
        let delta = (to - from).as_nanos() as i128;
        (delta * self.sample_rate as i128 / 1_000_000_000) as i64
    }

    /// Feed an observation: at monotonic `now`, the audio device had
    /// rendered up to media time `observed_pts` (typically derived via
    /// [`Self::pts_for_frames`] minus output latency).
    ///
    /// Small errors refine the drift estimate (EWMA over the
    /// instantaneous ppm) and re-anchor phase; large errors snap.
    pub fn observe(&mut self, now: MonotonicInstant, observed_pts: Timestamp) -> SyncReport {
        let predicted = self.media_time_at(now);
        let error = observed_pts - predicted;
        if error.abs() > self.snap_threshold {
            self.anchor_media = observed_pts;
            self.anchor_mono = now;
            self.last_observation = Some((now, observed_pts));
            return SyncReport {
                error,
                drift_ppm: self.drift_ppm,
                action: SyncAction::Snapped,
            };
        }
        if let Some((prev_mono, prev_pts)) = self.last_observation {
            let mono_delta = (now - prev_mono).as_nanos() as i128;
            let media_delta = (observed_pts - prev_pts).as_nanos() as i128;
            // Only trust intervals long enough that timestamp jitter
            // (sub-ms) cannot dominate the ppm estimate.
            if mono_delta >= 100_000_000 {
                let instant_ppm = ((media_delta - mono_delta) * 1_000_000 / mono_delta)
                    .clamp(-(MAX_DRIFT_PPM as i128), MAX_DRIFT_PPM as i128)
                    as i32;
                // EWMA, weight 1/4 on the new sample.
                self.drift_ppm += (instant_ppm - self.drift_ppm) / 4;
                self.drift_ppm = self.drift_ppm.clamp(-MAX_DRIFT_PPM, MAX_DRIFT_PPM);
            }
        }
        self.anchor_media = observed_pts;
        self.anchor_mono = now;
        self.last_observation = Some((now, observed_pts));
        SyncReport {
            error,
            drift_ppm: self.drift_ppm,
            action: SyncAction::Slewed,
        }
    }

    /// Re-anchor outright (seek, stream switch), keeping the drift
    /// estimate: the hardware did not change, only the content did.
    pub fn reanchor(&mut self, pts: Timestamp, now: MonotonicInstant) {
        self.anchor_media = pts;
        self.anchor_mono = now;
        self.last_observation = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mono_ms(ms: i64) -> MonotonicInstant {
        MonotonicInstant::from_nanos(ms * 1_000_000)
    }

    #[test]
    fn media_time_tracks_monotonic_without_drift() {
        let clock = AudioMasterClock::new(48_000, Timestamp::from_secs(10), mono_ms(0));
        assert_eq!(
            clock.media_time_at(mono_ms(500)),
            Timestamp::from_millis(10_500)
        );
    }

    #[test]
    fn frames_convert_exactly() {
        let clock = AudioMasterClock::new(48_000, Timestamp::ZERO, mono_ms(0));
        assert_eq!(
            clock.pts_for_frames(Timestamp::ZERO, 48_000),
            Timestamp::from_secs(1)
        );
        assert_eq!(
            clock.frames_between(Timestamp::ZERO, Timestamp::from_millis(500)),
            24_000
        );
    }

    #[test]
    fn drift_estimate_converges_toward_fast_audio() {
        // Audio runs +200 ppm fast: after 10 s of monotonic time it has
        // rendered 10.002 s of media.
        let mut clock = AudioMasterClock::new(48_000, Timestamp::ZERO, mono_ms(0));
        let mut report = clock.observe(mono_ms(0), Timestamp::ZERO);
        for step in 1..=40 {
            let mono = mono_ms(step * 250);
            let media_ns = step * 250_000_000i64 + step * 250_000_000 / 5_000;
            report = clock.observe(mono, Timestamp::from_nanos(media_ns));
            assert_eq!(report.action, SyncAction::Slewed);
        }
        assert!(
            (report.drift_ppm - 200).abs() <= 20,
            "drift {} ppm, expected ~200",
            report.drift_ppm
        );
        // Prediction 1 s ahead uses the drift.
        let predicted = clock.media_time_at(mono_ms(11_000));
        let expected = Timestamp::from_nanos(11_000_000_000 + 11_000_000_000 / 5_000);
        assert!((predicted - expected).abs() < TimeDelta::from_millis(1));
    }

    #[test]
    fn large_error_snaps() {
        let mut clock = AudioMasterClock::new(48_000, Timestamp::ZERO, mono_ms(0));
        let report = clock.observe(mono_ms(1_000), Timestamp::from_secs(30));
        assert_eq!(report.action, SyncAction::Snapped);
        assert_eq!(
            clock.media_time_at(mono_ms(1_000)),
            Timestamp::from_secs(30)
        );
    }

    #[test]
    fn hostile_drift_is_clamped() {
        let mut clock = AudioMasterClock::new(48_000, Timestamp::ZERO, mono_ms(0));
        clock.set_snap_threshold(TimeDelta::from_secs(60));
        clock.observe(mono_ms(0), Timestamp::ZERO);
        // Media races 10% fast: instantaneous 100_000 ppm, must clamp.
        for step in 1..=20 {
            clock.observe(mono_ms(step * 1000), Timestamp::from_millis(step * 1100));
        }
        assert!(clock.drift_ppm() <= MAX_DRIFT_PPM);
    }
}
