//! Master-clock feed: rendered-frame accounting that drives
//! telaneutra-video's [`AudioMasterClock`].
//!
//! Audio is the master clock: video follows where the audio device
//! actually is, not where the host monotonic clock thinks it should
//! be. The pipeline reports frames accepted by the output; this feed
//! subtracts device latency to get the rendered media position,
//! hands observations to the clock (which estimates drift in ppm),
//! and exposes the resampler slew that compensates that drift.
//!
//! The host feeds the resulting media time to the player
//! (`observe_audio(now, feed.rendered_pts())` in telaneutra-player terms,
//! or `feed.media_time_at(now)` for scheduling).

use telaneutra_video::clock::{AudioMasterClock, SyncReport};
use telaneutra_video::time::{MonotonicInstant, TimeDelta, Timestamp};

use crate::drift::{DeviceClockSample, DriftEstimator};
use crate::format::StreamFormat;
use crate::resample::MAX_ADJUST_PPM;

/// Rendered-position accounting + drift estimation for one output
/// stream.
#[derive(Debug, Clone)]
pub struct MasterClockFeed {
    clock: AudioMasterClock,
    format: StreamFormat,
    stream_start_pts: Timestamp,
    /// Media frames accepted by the output since (re)anchor.
    frames_written: u64,
    /// Silence frames synthesized on underrun since (re)anchor. The
    /// device rendered them, but they are not media position.
    silence_frames: u64,
    /// Drift from the device's own position counter, when the
    /// backend reports one. Preferred over the write-accounting
    /// estimate: it measures the crystal, not the host's pumping.
    estimator: DriftEstimator,
    /// First device sample of this anchor: (position, rendered
    /// pts then). Later positions are deltas from here.
    device_anchor: Option<(u64, Timestamp)>,
}

impl MasterClockFeed {
    /// Start a feed for an output in `format`, whose first frame
    /// carries media timestamp `stream_start_pts` at monotonic
    /// instant `now`.
    pub fn new(format: StreamFormat, stream_start_pts: Timestamp, now: MonotonicInstant) -> Self {
        Self {
            clock: AudioMasterClock::new(format.sample_rate(), stream_start_pts, now),
            format,
            stream_start_pts,
            frames_written: 0,
            silence_frames: 0,
            estimator: DriftEstimator::new(format.sample_rate()),
            device_anchor: None,
        }
    }

    /// Output format this feed accounts in.
    pub const fn format(&self) -> StreamFormat {
        self.format
    }

    /// Report media frames accepted by the output.
    pub fn on_written(&mut self, frames: usize) {
        self.frames_written += frames as u64;
    }

    /// Report silence frames the consumer synthesized on underrun.
    /// They advance the device but not the media position, so they
    /// are accounted separately and never inflate rendered pts.
    pub fn on_silence(&mut self, frames: usize) {
        self.silence_frames += frames as u64;
    }

    /// Media frames accepted by the output since (re)anchor.
    pub const fn frames_written(&self) -> u64 {
        self.frames_written
    }

    /// Silence frames since (re)anchor.
    pub const fn silence_frames(&self) -> u64 {
        self.silence_frames
    }

    /// Media timestamp the device has rendered up to, given
    /// `latency_frames` still queued in it. Latency is clamped to
    /// frames written: the device cannot be behind the stream
    /// start. (Queued silence vs media mix inside the device is not
    /// observable through the output trait; latency is treated as
    /// media, the standard approximation, exact when underruns are
    /// rare.)
    pub fn rendered_pts(&self, latency_frames: u64) -> Timestamp {
        let rendered = self
            .frames_written
            .saturating_sub(latency_frames.min(self.frames_written));
        self.stream_start_pts + TimeDelta::from_nanos(self.format.frames_to_nanos(rendered))
    }

    /// Feed one observation to the master clock at monotonic `now`,
    /// using the output's current `latency_frames`. Returns the
    /// clock's report (error, drift estimate, slew vs snap).
    pub fn observe(&mut self, now: MonotonicInstant, latency_frames: u64) -> SyncReport {
        let rendered = self.rendered_pts(latency_frames);
        self.clock.observe(now, rendered)
    }

    /// Current drift estimate in ppm. Positive means the device
    /// renders media fast relative to the host monotonic clock.
    /// From the device position counter once it has spanned
    /// enough time to estimate; write accounting until then.
    pub fn drift_ppm(&self) -> i32 {
        if self.estimator.span_nanos() >= 2_000_000_000 {
            self.estimator.drift_ppm()
        } else {
            self.clock.drift_ppm()
        }
    }

    /// Device-counter drift estimator (samples, span, resets),
    /// for diagnostics.
    pub const fn estimator(&self) -> &DriftEstimator {
        &self.estimator
    }

    /// Feed one device-clock sample: the device's own rendered
    /// position at a host instant. Anchors on the first sample
    /// (position deltas are what count, the counter's origin is
    /// the device's business), then observes rendered pts —
    /// minus synthesized silence, which rendered but is not
    /// media — into the master clock.
    pub fn observe_device(&mut self, sample: DeviceClockSample) -> SyncReport {
        self.estimator.observe(sample);
        let (anchor_position, anchor_pts) = match self.device_anchor {
            Some(anchor) if sample.position_frames >= anchor.0 => anchor,
            _ => {
                // First sample, or the counter restarted (device
                // switch): anchor at the current rendered pts.
                let anchor = (
                    sample.position_frames,
                    self.rendered_pts(sample.latency_frames),
                );
                self.device_anchor = Some(anchor);
                anchor
            }
        };
        let rendered_frames = sample.position_frames - anchor_position;
        let media_frames = rendered_frames.saturating_sub(self.silence_frames);
        let pts = anchor_pts + TimeDelta::from_nanos(self.format.frames_to_nanos(media_frames));
        self.clock
            .observe(MonotonicInstant::from_nanos(sample.host_nanos), pts)
    }

    /// Resampler slew that compensates the estimated drift: a
    /// fast-consuming device (+ppm) needs proportionally more
    /// output frames per input frame to hold ring level and sync.
    /// Clamped to the resampler's accepted range.
    pub fn suggested_adjust_ppm(&self) -> i32 {
        self.drift_ppm().clamp(-MAX_ADJUST_PPM, MAX_ADJUST_PPM)
    }

    /// Media time at monotonic instant `now`, drift applied: what
    /// video scheduling should follow.
    pub fn media_time_at(&self, now: MonotonicInstant) -> Timestamp {
        self.clock.media_time_at(now)
    }

    /// Resume after a pause (user pause, stall): the rendered
    /// position froze while host time kept running, so the clock
    /// re-anchors at the frozen rendered pts and the device
    /// estimator restarts — without this, the first observation
    /// after a long pause reads as a huge drift/snap. Frame
    /// counters and ring contents are untouched: this is not a
    /// seek.
    pub fn resume(&mut self, latency_frames: u64, now: MonotonicInstant) {
        let rendered = self.rendered_pts(latency_frames);
        self.device_anchor = None;
        self.estimator.reset();
        self.clock.reanchor(rendered, now);
    }

    /// Re-anchor at a seek or stream switch: counters reset, drift
    /// estimate kept (the hardware did not change).
    pub fn reanchor(&mut self, stream_start_pts: Timestamp, now: MonotonicInstant) {
        self.stream_start_pts = stream_start_pts;
        self.frames_written = 0;
        self.silence_frames = 0;
        self.device_anchor = None;
        self.estimator.reset();
        self.clock.reanchor(stream_start_pts, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mono_ms(ms: i64) -> MonotonicInstant {
        MonotonicInstant::from_nanos(ms * 1_000_000)
    }

    #[test]
    fn rendered_pts_subtracts_latency_and_ignores_silence() {
        let mut feed = MasterClockFeed::new(
            StreamFormat::stereo_48k(),
            Timestamp::from_secs(10),
            mono_ms(0),
        );
        feed.on_written(48_000);
        feed.on_silence(4_800);
        assert_eq!(feed.rendered_pts(0), Timestamp::from_secs(11));
        assert_eq!(feed.rendered_pts(4_800), Timestamp::from_millis(10_900));
        // Latency beyond written clamps at stream start.
        assert_eq!(feed.rendered_pts(999_999), Timestamp::from_secs(10));
    }

    #[test]
    fn drift_estimate_converges_and_suggests_slew() {
        // Device renders +300 ppm fast: every 250 ms of monotonic
        // time it consumes 250 ms * 1.0003 of media.
        let format = StreamFormat::stereo_48k();
        let mut feed = MasterClockFeed::new(format, Timestamp::ZERO, mono_ms(0));
        let mut report = feed.observe(mono_ms(0), 0);
        for step in 1..=80i64 {
            // Frames rendered by step*250ms at +300 ppm.
            let target_frames = (step as f64 * 0.250 * 48_000.0 * 1.0003) as u64;
            let already = feed.frames_written();
            feed.on_written((target_frames - already) as usize);
            report = feed.observe(mono_ms(step * 250), 0);
        }
        assert!(
            (report.drift_ppm - 300).abs() <= 40,
            "drift {} ppm, expected ~300",
            report.drift_ppm
        );
        assert_eq!(feed.suggested_adjust_ppm(), feed.drift_ppm());
        assert!(feed.suggested_adjust_ppm() > 0);
    }

    #[test]
    fn reanchor_resets_counters_keeps_drift() {
        let mut feed =
            MasterClockFeed::new(StreamFormat::stereo_48k(), Timestamp::ZERO, mono_ms(0));
        feed.on_written(48_000);
        feed.observe(mono_ms(1_000), 0);
        feed.reanchor(Timestamp::from_secs(60), mono_ms(1_000));
        assert_eq!(feed.frames_written(), 0);
        assert_eq!(feed.rendered_pts(0), Timestamp::from_secs(60));
    }
    #[test]
    fn resume_after_pause_does_not_read_as_drift() {
        let mut feed =
            MasterClockFeed::new(StreamFormat::stereo_48k(), Timestamp::ZERO, mono_ms(0));
        feed.on_written(48_000);
        feed.observe(mono_ms(1_000), 0);
        // Ten seconds paused: nothing written, then resume and
        // render another second. Media time must be ~2 s, not
        // snapped by the 10 s host gap.
        feed.resume(0, mono_ms(11_000));
        feed.on_written(48_000);
        let report = feed.observe(mono_ms(12_000), 0);
        assert_eq!(feed.rendered_pts(0), Timestamp::from_secs(2));
        assert!(
            report.error.as_nanos().abs() < 50_000_000,
            "error {:?} after resume",
            report.error
        );
        let media = feed.media_time_at(mono_ms(12_000));
        assert!(
            (media.as_nanos() - 2_000_000_000).abs() < 50_000_000,
            "media {media:?}"
        );
    }

    #[test]
    fn device_samples_drive_drift_and_pts() {
        // Device counter starts at an arbitrary origin and runs
        // +300 ppm fast; host samples every 250 ms for 20 s.
        let format = StreamFormat::stereo_48k();
        let mut feed = MasterClockFeed::new(format, Timestamp::ZERO, mono_ms(0));
        let mut report = None;
        for step in 0..=80i64 {
            let position = 1_000_000 + (step as f64 * 0.250 * 48_000.0 * 1.0003).round() as u64;
            report = Some(feed.observe_device(DeviceClockSample {
                position_frames: position,
                host_nanos: step * 250_000_000,
                latency_frames: 0,
                sample_rate: 48_000,
            }));
        }
        let report = report.expect("samples fed");
        assert!(
            (feed.drift_ppm() - 300).abs() <= 25,
            "drift {} ppm, expected ~300",
            feed.drift_ppm()
        );
        assert!((report.drift_ppm - 300).abs() <= 60, "{}", report.drift_ppm);
        // Media time follows the device: 20 s host = 20.006 s media.
        let media = feed.media_time_at(mono_ms(20_000));
        assert!(
            (media.as_nanos() - 20_006_000_000).abs() < 5_000_000,
            "media {media:?}"
        );
    }
}
