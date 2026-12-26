//! Streaming sample-rate conversion, pure Rust.
//!
//! Windowed-sinc interpolation (Blackman window, 16 zero crossings
//! each side, cutoff scaled for downsampling so content above the
//! output Nyquist is filtered, not aliased). No dependency: the
//! kernel is ~60 lines and the quality is measurable (the tone proof
//! checks RMS and zero-crossing rate after 44.1k -> 48k).
//!
//! The ratio can be slewed by a few hundred ppm at runtime
//! ([`Resampler::set_adjust_ppm`]): that is the drift-correction
//! actuator. When the output device consumes fast (positive drift),
//! producing proportionally more output frames keeps the ring level
//! and A/V sync without dropping or repeating samples.

/// Zero crossings kept on each side of the sinc kernel.
const HALF_WIDTH: f64 = 16.0;
/// Largest rate adjustment accepted, ppm. Real device drift is tens
/// to hundreds of ppm; beyond this something else is wrong.
pub const MAX_ADJUST_PPM: i32 = 2_000;

/// Streaming resampler for interleaved `f32` PCM.
#[derive(Debug, Clone)]
pub struct Resampler {
    in_rate: u32,
    out_rate: u32,
    channels: usize,
    adjust_ppm: i32,
    /// Recent input frames, interleaved, kept for kernel overlap.
    history: Vec<f32>,
    /// Absolute input frame index of `history`'s first frame.
    history_start: u64,
    /// Total input frames received.
    input_frames: u64,
    /// Input-frame position of the next output frame's center.
    pos: f64,
}

impl Resampler {
    /// Resampler from `in_rate` to `out_rate` for `channels`
    /// interleaved channels. Rates must be nonzero (validated by
    /// `StreamFormat` at the edges; zero here is clamped to 48 kHz
    /// rather than dividing by zero).
    pub fn new(in_rate: u32, out_rate: u32, channels: u16) -> Self {
        Self {
            in_rate: if in_rate == 0 { 48_000 } else { in_rate },
            out_rate: if out_rate == 0 { 48_000 } else { out_rate },
            channels: (channels as usize).max(1),
            adjust_ppm: 0,
            history: Vec::new(),
            history_start: 0,
            input_frames: 0,
            pos: 0.0,
        }
    }

    /// Input sample rate.
    pub const fn in_rate(&self) -> u32 {
        self.in_rate
    }

    /// Output sample rate (nominal; see `adjust_ppm`).
    pub const fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// Current rate adjustment in ppm.
    pub const fn adjust_ppm(&self) -> i32 {
        self.adjust_ppm
    }

    /// Slew the conversion ratio by `ppm` (clamped to
    /// ±[`MAX_ADJUST_PPM`]). Positive produces more output frames
    /// per input frame, matching a fast-consuming device. Takes
    /// effect on the next output frame; phase is continuous.
    pub fn set_adjust_ppm(&mut self, ppm: i32) {
        self.adjust_ppm = ppm.clamp(-MAX_ADJUST_PPM, MAX_ADJUST_PPM);
    }

    /// Whether conversion is currently an exact copy (same rate, no
    /// adjustment): samples pass through bit-exact.
    pub const fn is_identity(&self) -> bool {
        self.in_rate == self.out_rate && self.adjust_ppm == 0
    }

    /// Algorithmic latency in output frames: how far the kernel
    /// looks ahead. Zero in identity mode.
    pub fn latency_out_frames(&self) -> usize {
        if self.is_identity() {
            0
        } else {
            (self.kernel_half_width() * self.out_rate as f64 / self.in_rate as f64).ceil() as usize
        }
    }

    /// Drop all state (seek / stream switch), keeping rates and
    /// adjustment.
    pub fn reset(&mut self) {
        self.history.clear();
        self.history_start = 0;
        self.input_frames = 0;
        self.pos = 0.0;
    }

    fn step(&self) -> f64 {
        // Input frames advanced per output frame.
        self.in_rate as f64 / (self.out_rate as f64 * (1.0 + self.adjust_ppm as f64 / 1e6))
    }

    fn cutoff(&self) -> f64 {
        // 1.0 when upsampling; out/in when downsampling, with a
        // small guard band below Nyquist.
        (self.out_rate as f64 / self.in_rate as f64).min(1.0) * 0.92
    }

    fn kernel_half_width(&self) -> f64 {
        HALF_WIDTH / self.cutoff()
    }

    /// Convert a chunk of interleaved input, returning interleaved
    /// output. Output frames whose kernel would need input that has
    /// not arrived yet are held for the next call, so chunk
    /// boundaries are inaudible and total output depends only on
    /// total input.
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let frames = input.len() / self.channels;
        if self.is_identity() {
            self.input_frames += frames as u64;
            self.pos = self.input_frames as f64;
            self.keep_tail(input);
            return input[..frames * self.channels].to_vec();
        }
        self.history
            .extend_from_slice(&input[..frames * self.channels]);
        self.input_frames += frames as u64;
        let half = self.kernel_half_width();
        let mut out = Vec::new();
        while self.pos + half < self.input_frames as f64 {
            self.emit(&mut out);
        }
        self.trim_history();
        out
    }

    /// Emit everything still held, treating input past the end as
    /// silence. Call at end of stream; [`Resampler::reset`] before
    /// reusing for a new stream.
    pub fn flush(&mut self) -> Vec<f32> {
        if self.is_identity() {
            return Vec::new();
        }
        let mut out = Vec::new();
        while self.pos < self.input_frames as f64 {
            self.emit(&mut out);
        }
        out
    }

    fn emit(&mut self, out: &mut Vec<f32>) {
        let half = self.kernel_half_width();
        let cutoff = self.cutoff();
        let center = self.pos;
        let start = (center - half).ceil() as i64;
        let end = (center + half).floor() as i64;
        // Kernel weights first, normalized so DC gain is exactly 1.
        let mut weights = Vec::with_capacity((end - start + 1).max(0) as usize);
        let mut sum = 0.0f64;
        for index in start..=end {
            let x = (index as f64 - center) * cutoff;
            let w = sinc(x) * blackman((index as f64 - center) / half);
            weights.push(w);
            sum += w;
        }
        let inv_sum = if sum.abs() > f64::EPSILON {
            1.0 / sum
        } else {
            0.0
        };
        for channel in 0..self.channels {
            let mut acc = 0.0f64;
            for (offset, weight) in weights.iter().enumerate() {
                let index = start + offset as i64;
                acc += weight * self.sample_at(index, channel) as f64;
            }
            out.push((acc * inv_sum) as f32);
        }
        self.pos += self.step();
    }

    fn sample_at(&self, frame: i64, channel: usize) -> f32 {
        if frame < 0 {
            return 0.0;
        }
        let frame = frame as u64;
        if frame < self.history_start || frame >= self.input_frames {
            return 0.0;
        }
        let offset = (frame - self.history_start) as usize * self.channels + channel;
        self.history.get(offset).copied().unwrap_or(0.0)
    }

    fn keep_tail(&mut self, input: &[f32]) {
        // Identity mode still keeps a tail so engaging the adjust
        // slew later has kernel history to work with.
        const TAIL_FRAMES: usize = 512;
        let frames = input.len() / self.channels;
        let keep = frames.min(TAIL_FRAMES);
        self.history.clear();
        self.history
            .extend_from_slice(&input[(frames - keep) * self.channels..frames * self.channels]);
        self.history_start = self.input_frames - keep as u64;
    }

    fn trim_history(&mut self) {
        let half = self.kernel_half_width().ceil() as u64 + 2;
        let keep_from = (self.pos as u64).saturating_sub(half);
        if keep_from > self.history_start {
            let drop_frames = (keep_from - self.history_start) as usize;
            let buffered = self.history.len() / self.channels;
            let drop_frames = drop_frames.min(buffered);
            self.history.drain(..drop_frames * self.channels);
            self.history_start += drop_frames as u64;
        }
    }
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        1.0
    } else {
        let pi_x = std::f64::consts::PI * x;
        crate::det::sin(pi_x) / pi_x
    }
}

/// Blackman window over `[-1, 1]`, zero outside.
fn blackman(x: f64) -> f64 {
    if x.abs() >= 1.0 {
        0.0
    } else {
        let pi_x = std::f64::consts::PI * x;
        0.42 + 0.5 * crate::det::cos(pi_x) + 0.08 * crate::det::cos(2.0 * pi_x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{StreamFormat, pcm_rms, sine_tone};

    #[test]
    fn identity_is_bit_exact() {
        let mut resampler = Resampler::new(48_000, 48_000, 2);
        let input: Vec<f32> = (0..1000).map(|i| i as f32 / 1000.0).collect();
        assert_eq!(resampler.process(&input), input);
        assert!(resampler.flush().is_empty());
    }

    #[test]
    fn upsample_preserves_tone_level_and_pitch() {
        let format = StreamFormat::new(44_100, 1).unwrap();
        let tone = sine_tone(format, 440.0, 44_100, 0.5);
        let mut resampler = Resampler::new(44_100, 48_000, 1);
        let mut out = Vec::new();
        // Chunked feeding must equal one-shot feeding in total.
        for chunk in tone.samples.chunks(4_410) {
            out.extend(resampler.process(chunk));
        }
        out.extend(resampler.flush());
        assert!(
            (out.len() as i64 - 48_000).abs() <= 2,
            "frames {}",
            out.len()
        );
        // Steady-state middle: RMS of a 0.5 sine, pitch by zero
        // crossings (440 Hz over 0.5 s = 440 crossings).
        let middle = &out[12_000..36_000];
        let rms = pcm_rms(middle);
        assert!(
            (rms - 0.5 / std::f64::consts::SQRT_2).abs() < 0.005,
            "{rms}"
        );
        let crossings = middle
            .windows(2)
            .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
            .count();
        assert!((crossings as i64 - 220).abs() <= 2, "{crossings}");
    }

    #[test]
    fn downsample_filters_above_nyquist() {
        // 18 kHz at 48k in, 24k out: above the 12 kHz output
        // Nyquist, must be filtered rather than aliased to 6 kHz.
        let format = StreamFormat::new(48_000, 1).unwrap();
        let tone = sine_tone(format, 18_000.0, 48_000, 0.5);
        let mut resampler = Resampler::new(48_000, 24_000, 1);
        let mut out = resampler.process(&tone.samples);
        out.extend(resampler.flush());
        let middle = &out[6_000..18_000];
        assert!(pcm_rms(middle) < 0.01, "rms {}", pcm_rms(middle));
    }

    #[test]
    fn adjust_ppm_slews_output_count() {
        let input = vec![0.25f32; 480_000];
        let mut plain = Resampler::new(48_000, 48_000, 1);
        plain.set_adjust_ppm(0);
        // Identity at 0 ppm; use a non-identity pair for the slew
        // comparison so both go through the kernel.
        let mut base = Resampler::new(44_100, 48_000, 1);
        let mut slewed = Resampler::new(44_100, 48_000, 1);
        slewed.set_adjust_ppm(1_000);
        let base_out = base.process(&input).len() + base.flush().len();
        let slewed_out = slewed.process(&input).len() + slewed.flush().len();
        // +1000 ppm over ~522k output frames is ~522 extra frames.
        let extra = slewed_out as i64 - base_out as i64;
        assert!((400..=650).contains(&extra), "extra {extra}");
        assert_eq!(plain.adjust_ppm(), 0);
    }
}
