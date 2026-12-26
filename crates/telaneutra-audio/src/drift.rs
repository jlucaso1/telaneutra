//! Device-clock samples and drift estimation in ppm.
//!
//! Real backends can ask the device where it actually is:
//! PipeWire `pw_stream_get_time_n` (graph ticks, monotonic now,
//! delay) and WASAPI `IAudioClock::GetPosition` (device
//! position, QPC timestamp). Each reading becomes a
//! [`DeviceClockSample`]: frames rendered, paired with the host
//! monotonic instant they were rendered at. [`DriftEstimator`]
//! turns a stream of those pairs into the device-vs-host rate
//! error in ppm by least squares over a sliding window — the
//! number the resampler slew and the master clock consume.
//!
//! Least squares over a window, not two-point differences: device
//! timestamps are quantized to periods (a 1024-frame period at
//! 48 kHz is 21 ms of position granularity on some paths), and
//! two-point ppm over short spans is mostly that quantization.
//! The window trades a few seconds of convergence for a stable
//! estimate; discontinuities (seek, device switch, position
//! jumping backwards) reset it instead of poisoning it.

use std::collections::VecDeque;

/// One device-clock reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceClockSample {
    /// Frames the device has rendered since it started (its own
    /// counter; only deltas between samples are meaningful).
    pub position_frames: u64,
    /// Host monotonic instant the position was valid at, in
    /// nanoseconds (PipeWire graph `now`, WASAPI QPC converted,
    /// fake device's simulated host clock). Same domain as
    /// `telaneutra_video::time::MonotonicInstant`.
    pub host_nanos: i64,
    /// Frames queued in the device/graph but not yet rendered.
    pub latency_frames: u64,
    /// Device sample rate the position counts in.
    pub sample_rate: u32,
}

/// Largest drift magnitude believed, ppm. Beyond this the samples
/// describe a discontinuity, not a crystal.
pub const MAX_DRIFT_PPM: i32 = 5_000;

/// Sliding-window least-squares drift estimator.
///
/// Feed samples in host-time order with [`DriftEstimator::observe`];
/// read [`DriftEstimator::drift_ppm`] once
/// [`DriftEstimator::span_nanos`] is long enough to mean anything
/// (the estimator reports 0 until then rather than noise).
#[derive(Debug, Clone)]
pub struct DriftEstimator {
    sample_rate: u32,
    window: VecDeque<(i64, u64)>,
    window_capacity: usize,
    min_span_nanos: i64,
    drift_ppm: i32,
    resets: u64,
}

impl DriftEstimator {
    /// Estimator for a device counting at `sample_rate`. The
    /// window holds the last 128 samples; ppm is reported once
    /// they span at least 2 s of host time.
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: sample_rate.max(1),
            window: VecDeque::new(),
            window_capacity: 128,
            min_span_nanos: 2_000_000_000,
            drift_ppm: 0,
            resets: 0,
        }
    }

    /// Device sample rate this estimator counts in.
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Current drift estimate, ppm. Positive: the device renders
    /// fast relative to the host monotonic clock. Zero until the
    /// window spans enough time to estimate from.
    pub const fn drift_ppm(&self) -> i32 {
        self.drift_ppm
    }

    /// Host-time span the current window covers, nanoseconds.
    pub fn span_nanos(&self) -> i64 {
        match (self.window.front(), self.window.back()) {
            (Some(first), Some(last)) => last.0 - first.0,
            _ => 0,
        }
    }

    /// Samples currently in the window.
    pub fn samples(&self) -> usize {
        self.window.len()
    }

    /// How many times a discontinuity reset the window.
    pub const fn resets(&self) -> u64 {
        self.resets
    }

    /// Forget all samples (seek, device switch). The last drift
    /// estimate is kept: the hardware did not change.
    pub fn reset(&mut self) {
        self.window.clear();
        self.resets += 1;
    }

    /// Feed one sample; returns the updated drift estimate.
    ///
    /// A sample that goes backwards in position or host time, or
    /// jumps by more than [`MAX_DRIFT_PPM`] worth of rate plus a
    /// period of slack over the interval, is a discontinuity: the
    /// window resets and estimation restarts from it.
    pub fn observe(&mut self, sample: DeviceClockSample) -> i32 {
        if sample.sample_rate != self.sample_rate && sample.sample_rate != 0 {
            // Device reclocked (format renegotiation): old samples
            // count in a different unit.
            self.sample_rate = sample.sample_rate;
            self.reset();
        }
        if let Some(&(prev_host, prev_position)) = self.window.back() {
            let host_delta = sample.host_nanos - prev_host;
            let position_delta = sample.position_frames as i128 - prev_position as i128;
            let expected = host_delta as i128 * self.sample_rate as i128 / 1_000_000_000;
            // Slack: one second of frames covers period
            // quantization and scheduling stalls; beyond that the
            // position did not come from rendering.
            let slack =
                self.sample_rate as i128 + expected.abs() * MAX_DRIFT_PPM as i128 / 1_000_000;
            if host_delta < 0 || position_delta < 0 || (position_delta - expected).abs() > slack {
                self.reset();
            }
        }
        self.window
            .push_back((sample.host_nanos, sample.position_frames));
        while self.window.len() > self.window_capacity {
            self.window.pop_front();
        }
        self.recompute();
        self.drift_ppm
    }

    fn recompute(&mut self) {
        if self.window.len() < 2 || self.span_nanos() < self.min_span_nanos {
            return;
        }
        // Least squares slope of position vs host time, in f64:
        // values are window-relative so magnitudes stay small and
        // the result is deterministic for identical inputs.
        let (host0, position0) = *self.window.front().expect("len checked");
        let n = self.window.len() as f64;
        let (mut sum_x, mut sum_y, mut sum_xx, mut sum_xy) = (0.0, 0.0, 0.0, 0.0);
        for &(host, position) in &self.window {
            let x = (host - host0) as f64 / 1e9;
            let y = (position - position0) as f64;
            sum_x += x;
            sum_y += y;
            sum_xx += x * x;
            sum_xy += x * y;
        }
        let denominator = n * sum_xx - sum_x * sum_x;
        if denominator <= 0.0 {
            return;
        }
        let frames_per_second = (n * sum_xy - sum_x * sum_y) / denominator;
        let ppm = (frames_per_second / self.sample_rate as f64 - 1.0) * 1e6;
        if ppm.is_finite() {
            self.drift_ppm = (ppm.round() as i32).clamp(-MAX_DRIFT_PPM, MAX_DRIFT_PPM);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(host_ms: i64, position: u64) -> DeviceClockSample {
        DeviceClockSample {
            position_frames: position,
            host_nanos: host_ms * 1_000_000,
            latency_frames: 0,
            sample_rate: 48_000,
        }
    }

    /// Feed `seconds` of samples every 100 ms from a device
    /// rendering at `drift_ppm`, with deterministic ±2 ms host
    /// jitter on the timestamps.
    fn feed(estimator: &mut DriftEstimator, drift_ppm: i32, seconds: i64) {
        for step in 0..=(seconds * 10) {
            let host_ms = step * 100;
            let jitter_ms = ((step * 37) % 5) - 2;
            let position = (host_ms as f64 * 48.0 * (1.0 + drift_ppm as f64 / 1e6)).round() as u64;
            estimator.observe(sample(host_ms + jitter_ms, position));
        }
    }

    #[test]
    fn estimates_fast_and_slow_devices() {
        for drift in [300, -150, 0, 2_000] {
            let mut estimator = DriftEstimator::new(48_000);
            feed(&mut estimator, drift, 20);
            assert!(
                (estimator.drift_ppm() - drift).abs() <= 25,
                "drift {} estimated {}",
                drift,
                estimator.drift_ppm()
            );
        }
    }

    #[test]
    fn short_span_reports_zero_not_noise() {
        let mut estimator = DriftEstimator::new(48_000);
        feed(&mut estimator, 300, 1);
        assert_eq!(estimator.drift_ppm(), 0);
        assert!(estimator.span_nanos() < 2_000_000_000);
    }

    #[test]
    fn discontinuity_resets_window_keeps_estimate() {
        let mut estimator = DriftEstimator::new(48_000);
        feed(&mut estimator, 300, 20);
        let before = estimator.drift_ppm();
        // Device switch: position restarts near zero.
        estimator.observe(sample(20_100, 480));
        assert_eq!(estimator.resets(), 1);
        assert_eq!(estimator.samples(), 1);
        assert_eq!(estimator.drift_ppm(), before);
    }

    #[test]
    fn hostile_rate_is_clamped() {
        let mut estimator = DriftEstimator::new(48_000);
        // 10% fast in small steps (each step inside the slack, so
        // no reset): the estimate must clamp, not explode.
        for step in 0..=200i64 {
            estimator.observe(sample(step * 100, (step * 5_280) as u64));
        }
        assert_eq!(estimator.drift_ppm(), MAX_DRIFT_PPM);
    }
}
