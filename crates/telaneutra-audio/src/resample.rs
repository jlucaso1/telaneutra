//! Streaming sample-rate conversion, pure Rust.
//!
//! Windowed-sinc interpolation (Blackman window, 16 zero crossings
//! each side, cutoff scaled for downsampling so content above the
//! output Nyquist is filtered, not aliased). No dependency: the
//! kernel is ~60 lines and the quality is measurable (the tone proof
//! checks RMS and zero-crossing rate after 44.1k -> 48k).
//!
//! Kernel weights are precomputed once into a polyphase table
//! (up to 512 fractional phases, linearly interpolated between
//! rows, `f32` weights, `f64` accumulation) instead of evaluating
//! deterministic trig per tap per output frame. The table is built
//! lazily on the first non-identity frame, so an identity stream
//! never pays for it, and its size is capped
//! ([`MAX_TABLE_WEIGHTS`]) by dropping phases for wide downsample
//! kernels, where the weights vary slowly with phase anyway.
//! Against the exact per-frame kernel the table's measured error
//! on a 19 kHz tone plus pseudo-noise is at most 2.1e-6 absolute
//! (RMS 7.9e-7, about -116 dB relative to the tone), pinned by
//! `polyphase_matches_exact_kernel_within_measured_delta`; the
//! pinned tone hash changed with the table and was regenerated.
//!
//! The ratio can be slewed by a few hundred ppm at runtime
//! ([`Resampler::set_adjust_ppm`]): that is the drift-correction
//! actuator. When the output device consumes fast (positive drift),
//! producing proportionally more output frames keeps the ring level
//! and A/V sync without dropping or repeating samples. A deadband
//! ([`ADJUST_DEADBAND_PPM`]) keeps estimator noise and negligible
//! drift from engaging the kernel at all: at equal rates the stream
//! stays bit-exact identity until the drift is worth correcting.

/// Zero crossings kept on each side of the sinc kernel.
const HALF_WIDTH: f64 = 16.0;
/// Largest rate adjustment accepted, ppm. Real device drift is tens
/// to hundreds of ppm; beyond this something else is wrong.
pub const MAX_ADJUST_PPM: i32 = 2_000;
/// Drift magnitude, ppm, at or below which the slew stays disengaged
/// (adjustment 0, identity at equal rates). The residual ring drift
/// this leaves uncorrected is at most ~0.5 frames/s at 48 kHz
/// (~32 ms of latency change per hour, tracked by the master
/// clock), which is cheaper than running the kernel forever to
/// chase estimator noise. Once engaged, the slew releases back to
/// zero at half this magnitude and ignores target changes smaller
/// than half this magnitude, so it cannot flap at the boundary.
pub const ADJUST_DEADBAND_PPM: i32 = 10;
/// Release/step threshold while engaged: half the deadband.
const ADJUST_STEP_PPM: i32 = ADJUST_DEADBAND_PPM / 2;
/// Fractional phases in the polyphase table when the kernel is
/// narrow enough to afford them.
const MAX_PHASES: usize = 512;
/// Cap on polyphase table size, weights (`f32`, so 128 KiB). Wide
/// downsample kernels trade phases for taps under this cap, down
/// to a single phase; beyond that (rate ratios past ~470:1, where
/// the kernel itself is already thousands of taps) the table is
/// two rows of taps and grows with the kernel.
const MAX_TABLE_WEIGHTS: usize = 32_768;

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
    /// Polyphase weights, `(phases + 1) * taps` row-major: row `p`
    /// holds the normalized kernel for fractional phase `p / phases`
    /// (the extra last row is phase 1.0, for interpolation). Empty
    /// until the first kernel frame; identity never builds it.
    table: Vec<f32>,
    /// Fractional phases in `table` (power of two, at most
    /// [`MAX_PHASES`]).
    phases: usize,
    /// Kernel taps per output frame: `2 * ceil(half_width)`, the
    /// fixed support covering every phase.
    taps: usize,
    /// Per-channel accumulator scratch, reused every frame.
    acc: Vec<f64>,
    /// While draining back to identity (slew released at equal
    /// rates), the first input frame that will be copied verbatim
    /// once the kernel centers before it have been emitted. `None`
    /// outside that transition.
    identity_copy_from: Option<u64>,
}

impl Resampler {
    /// Resampler from `in_rate` to `out_rate` for `channels`
    /// interleaved channels. Rates must be nonzero (validated by
    /// `StreamFormat` at the edges; zero here is clamped to 48 kHz
    /// rather than dividing by zero).
    pub fn new(in_rate: u32, out_rate: u32, channels: u16) -> Self {
        let in_rate = if in_rate == 0 { 48_000 } else { in_rate };
        let out_rate = if out_rate == 0 { 48_000 } else { out_rate };
        let cutoff = (out_rate as f64 / in_rate as f64).min(1.0) * 0.92;
        let taps = 2 * (HALF_WIDTH / cutoff).ceil() as usize;
        // Largest power-of-two phase count whose table fits the cap.
        let mut phases = MAX_PHASES;
        while phases > 1 && (phases + 1) * taps > MAX_TABLE_WEIGHTS {
            phases /= 2;
        }
        Self {
            in_rate,
            out_rate,
            channels: (channels as usize).max(1),
            adjust_ppm: 0,
            history: Vec::new(),
            history_start: 0,
            input_frames: 0,
            pos: 0.0,
            table: Vec::new(),
            phases,
            taps,
            acc: Vec::new(),
            identity_copy_from: None,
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

    /// Current rate adjustment in ppm, after the deadband: this is
    /// the slew actually applied, which may lag the last target
    /// passed to [`Resampler::set_adjust_ppm`] by up to
    /// [`ADJUST_DEADBAND_PPM`].
    pub const fn adjust_ppm(&self) -> i32 {
        self.adjust_ppm
    }

    /// Slew the conversion ratio by `ppm` (clamped to
    /// ±[`MAX_ADJUST_PPM`]). Positive produces more output frames
    /// per input frame, matching a fast-consuming device. Takes
    /// effect on the next output frame; phase is continuous.
    ///
    /// Deadband with hysteresis: from disengaged, targets within
    /// ±[`ADJUST_DEADBAND_PPM`] leave the adjustment at 0; once
    /// engaged, targets within half the deadband release it back
    /// to 0 and smaller target changes than that are ignored as
    /// estimator noise. Releasing at equal rates drains the
    /// kernel's lookahead debt before identity copy resumes, so
    /// no frames are skipped at the transition.
    pub fn set_adjust_ppm(&mut self, ppm: i32) {
        let target = ppm.clamp(-MAX_ADJUST_PPM, MAX_ADJUST_PPM);
        self.adjust_ppm = if self.adjust_ppm == 0 {
            if target.abs() <= ADJUST_DEADBAND_PPM {
                0
            } else {
                target
            }
        } else if target.abs() <= ADJUST_STEP_PPM {
            0
        } else if (target - self.adjust_ppm).abs() < ADJUST_STEP_PPM {
            self.adjust_ppm
        } else {
            target
        };
        if self.adjust_ppm != 0 {
            // Re-engaging mid-drain cancels the identity copy: the
            // queued frames are ordinary kernel input again.
            self.identity_copy_from = None;
        }
    }

    /// Whether conversion is currently an exact copy (same rate, no
    /// adjustment): samples pass through bit-exact, once any kernel
    /// lookahead debt from a released slew has drained.
    pub const fn is_identity(&self) -> bool {
        self.in_rate == self.out_rate && self.adjust_ppm == 0
    }

    /// Algorithmic latency in output frames: how far the kernel
    /// looks ahead. Zero in identity mode with no debt to drain.
    pub fn latency_out_frames(&self) -> usize {
        if self.is_identity() && !self.has_kernel_debt() {
            0
        } else {
            (self.kernel_half_width() * self.out_rate as f64 / self.in_rate as f64).ceil() as usize
        }
    }

    /// Drop all state (seek / stream switch), keeping rates,
    /// adjustment, and the precomputed table.
    pub fn reset(&mut self) {
        self.history.clear();
        self.history_start = 0;
        self.input_frames = 0;
        self.pos = 0.0;
        self.identity_copy_from = None;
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

    /// Kernel centers still owed before identity copy can resume:
    /// the slew was released while `pos` lagged the input by the
    /// kernel lookahead.
    fn has_kernel_debt(&self) -> bool {
        self.identity_copy_from.is_some() || self.pos < self.input_frames as f64
    }

    /// Convert a chunk of interleaved input, returning interleaved
    /// output. Output frames whose kernel would need input that has
    /// not arrived yet are held for the next call, so chunk
    /// boundaries are inaudible and total output depends only on
    /// total input.
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let frames = input.len() / self.channels;
        if self.is_identity() {
            if !self.has_kernel_debt() {
                self.input_frames += frames as u64;
                self.pos = self.input_frames as f64;
                self.keep_tail(input);
                return input[..frames * self.channels].to_vec();
            }
            return self.process_identity_drain(input, frames);
        }
        self.history
            .extend_from_slice(&input[..frames * self.channels]);
        self.input_frames += frames as u64;
        let half = self.kernel_half_width();
        let mut out = Vec::with_capacity(self.output_capacity(frames));
        while self.pos + half < self.input_frames as f64 {
            self.emit(&mut out);
        }
        self.trim_history();
        out
    }

    /// Identity with kernel debt: emit the owed kernel centers
    /// (using the new input as lookahead), then copy the queued
    /// input verbatim. If the chunk is too small to finish the
    /// debt, the copy stays queued for the next call instead of
    /// skipping frames.
    fn process_identity_drain(&mut self, input: &[f32], frames: usize) -> Vec<f32> {
        let copy_from = *self.identity_copy_from.get_or_insert(self.input_frames);
        self.history
            .extend_from_slice(&input[..frames * self.channels]);
        self.input_frames += frames as u64;
        let half = self.kernel_half_width();
        let mut out = Vec::with_capacity(self.output_capacity(frames));
        while self.pos < copy_from as f64 && self.pos + half < self.input_frames as f64 {
            self.emit(&mut out);
        }
        if self.pos >= copy_from as f64 {
            self.copy_queued(&mut out, copy_from);
        }
        out
    }

    /// Copy queued identity frames `[copy_from, input_frames)` out
    /// of history and resume exact-copy state.
    fn copy_queued(&mut self, out: &mut Vec<f32>, copy_from: u64) {
        let start = (copy_from - self.history_start) as usize * self.channels;
        let end = (self.input_frames - self.history_start) as usize * self.channels;
        if let Some(samples) = self.history.get(start..end) {
            out.extend_from_slice(samples);
        }
        self.identity_copy_from = None;
        self.pos = self.input_frames as f64;
        self.trim_history();
    }

    /// Emit everything still held, treating input past the end as
    /// silence. Call at end of stream; [`Resampler::reset`] before
    /// reusing for a new stream.
    pub fn flush(&mut self) -> Vec<f32> {
        if self.is_identity() {
            if !self.has_kernel_debt() {
                return Vec::new();
            }
            let copy_from = self.identity_copy_from.unwrap_or(self.input_frames);
            let mut out = Vec::new();
            while self.pos < copy_from as f64 {
                self.emit(&mut out);
            }
            self.copy_queued(&mut out, copy_from);
            return out;
        }
        let mut out = Vec::new();
        while self.pos < self.input_frames as f64 {
            self.emit(&mut out);
        }
        out
    }

    /// Output samples to reserve for `input_frames` of input, so
    /// the output vector does not grow by reallocation.
    fn output_capacity(&self, input_frames: usize) -> usize {
        let frames = (input_frames as f64 / self.step()).ceil() as usize + 2;
        frames.saturating_mul(self.channels)
    }

    /// Build the polyphase table on first kernel use. Weights are
    /// the exact kernel at each row's phase, normalized per row so
    /// DC gain is 1; interpolating between normalized rows keeps
    /// it 1. Deterministic trig, so the table — and therefore the
    /// output — is bit-identical across platforms.
    fn ensure_table(&mut self) {
        if !self.table.is_empty() {
            return;
        }
        let cutoff = self.cutoff();
        let half = self.kernel_half_width();
        let radius = (self.taps / 2) as i64;
        self.table.reserve((self.phases + 1) * self.taps);
        for phase in 0..=self.phases {
            let frac = phase as f64 / self.phases as f64;
            let row_start = self.table.len();
            let mut sum = 0.0f64;
            for tap in 0..self.taps {
                // Tap offset from floor(center); the fixed support
                // [-(radius-1), radius] covers the kernel's
                // [-half, half] at every phase, with the outermost
                // weights exactly zero where they fall outside it.
                let d = (tap as i64 - (radius - 1)) as f64 - frac;
                let w = sinc(d * cutoff) * blackman(d / half);
                self.table.push(w as f32);
                sum += w;
            }
            let inv_sum = if sum.abs() > f64::EPSILON {
                1.0 / sum
            } else {
                0.0
            };
            for w in &mut self.table[row_start..] {
                *w = (*w as f64 * inv_sum) as f32;
            }
        }
    }

    fn emit(&mut self, out: &mut Vec<f32>) {
        self.ensure_table();
        let base = self.pos.floor();
        let phase_f = (self.pos - base) * self.phases as f64;
        let phase = (phase_f as usize).min(self.phases - 1);
        let t = phase_f - phase as f64;
        let taps = self.taps;
        let start_frame = base as i64 - (taps / 2) as i64 + 1;
        if self.acc.len() != self.channels {
            self.acc.resize(self.channels, 0.0);
        }
        self.acc.fill(0.0);
        let row0 = &self.table[phase * taps..(phase + 1) * taps];
        let row1 = &self.table[(phase + 1) * taps..(phase + 2) * taps];
        for tap in 0..taps {
            let w0 = row0[tap] as f64;
            let w = w0 + (row1[tap] as f64 - w0) * t;
            if w == 0.0 {
                continue;
            }
            let frame = start_frame + tap as i64;
            if frame < 0 {
                continue;
            }
            let frame = frame as u64;
            if frame < self.history_start || frame >= self.input_frames {
                continue;
            }
            let offset = (frame - self.history_start) as usize * self.channels;
            let Some(samples) = self.history.get(offset..offset + self.channels) else {
                continue;
            };
            for (acc, &sample) in self.acc.iter_mut().zip(samples) {
                *acc += w * sample as f64;
            }
        }
        out.extend(self.acc.iter().map(|&acc| acc as f32));
        self.pos += self.step();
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
        // Identity never builds the polyphase table.
        assert!(resampler.table.is_empty());
    }

    #[test]
    fn deadband_keeps_identity_and_ignores_noise() {
        let mut resampler = Resampler::new(48_000, 48_000, 1);
        let input: Vec<f32> = (0..1000).map(|i| i as f32 / 1000.0).collect();
        // Negligible drift: slew stays disengaged, bit-exact copy.
        for ppm in [3, -10, 10, 0] {
            resampler.set_adjust_ppm(ppm);
            assert_eq!(resampler.adjust_ppm(), 0, "ppm {ppm}");
            assert!(resampler.is_identity());
        }
        assert_eq!(resampler.process(&input), input);
        assert!(resampler.table.is_empty());
        // Real drift engages at the full target.
        resampler.set_adjust_ppm(300);
        assert_eq!(resampler.adjust_ppm(), 300);
        // Estimator noise below the step threshold is ignored.
        resampler.set_adjust_ppm(303);
        assert_eq!(resampler.adjust_ppm(), 300);
        resampler.set_adjust_ppm(296);
        assert_eq!(resampler.adjust_ppm(), 300);
        // A real change is followed.
        resampler.set_adjust_ppm(320);
        assert_eq!(resampler.adjust_ppm(), 320);
        // Hysteresis: inside the deadband but above the release
        // threshold the slew stays engaged, then releases to zero.
        resampler.set_adjust_ppm(8);
        assert_eq!(resampler.adjust_ppm(), 8);
        resampler.set_adjust_ppm(5);
        assert_eq!(resampler.adjust_ppm(), 0);
        // And from zero, 8 ppm alone does not re-engage it.
        resampler.set_adjust_ppm(8);
        assert_eq!(resampler.adjust_ppm(), 0);
        resampler.set_adjust_ppm(-300);
        assert_eq!(resampler.adjust_ppm(), -300);
    }

    #[test]
    fn releasing_slew_drains_debt_without_skipping_frames() {
        let format = StreamFormat::new(48_000, 1).unwrap();
        let tone = sine_tone(format, 440.0, 48_000, 0.5);
        let mut resampler = Resampler::new(48_000, 48_000, 1);
        resampler.set_adjust_ppm(300);
        let mut out = Vec::new();
        // Slewed for the first half, then released; small chunks
        // after the release exercise the queued identity copy.
        out.extend(resampler.process(&tone.samples[..24_000]));
        resampler.set_adjust_ppm(0);
        for chunk in tone.samples[24_000..].chunks(64) {
            out.extend(resampler.process(chunk));
        }
        out.extend(resampler.flush());
        // +300 ppm over the first 24k frames adds ~7 frames; the
        // release must not skip the ~18-frame kernel lookahead.
        let extra = out.len() as i64 - tone.samples.len() as i64;
        assert!((3..=12).contains(&extra), "extra {extra}");
        // No discontinuity at the transition: a 440 Hz, 0.5 sine
        // moves at most ~0.029 per frame (skip the kernel warmup).
        let max_step = out[1_000..]
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 0.04, "max_step {max_step}");
        // Back in exact-copy state afterwards.
        assert!(resampler.is_identity());
        assert_eq!(resampler.latency_out_frames(), 0);
        assert_eq!(resampler.process(&tone.samples[..100]), tone.samples[..100]);
    }

    #[test]
    fn flush_after_release_emits_debt() {
        let format = StreamFormat::new(48_000, 1).unwrap();
        let tone = sine_tone(format, 440.0, 48_000, 0.5);
        let mut resampler = Resampler::new(48_000, 48_000, 1);
        resampler.set_adjust_ppm(-300);
        let mut out = resampler.process(&tone.samples);
        resampler.set_adjust_ppm(0);
        out.extend(resampler.flush());
        // -300 ppm over 48k frames removes ~14; flush repays the
        // lookahead debt instead of dropping it.
        let delta = out.len() as i64 - tone.samples.len() as i64;
        assert!((-20..=-8).contains(&delta), "delta {delta}");
    }

    #[test]
    fn polyphase_table_is_capped() {
        for (in_rate, out_rate) in [
            (44_100, 48_000),
            (48_000, 48_000),
            (48_000, 24_000),
            (192_000, 48_000),
            (192_000, 8_000),
            (8_000, 48_000),
        ] {
            let mut resampler = Resampler::new(in_rate, out_rate, 1);
            resampler.set_adjust_ppm(300);
            let _ = resampler.process(&vec![0.1f32; 8_192]);
            assert!(
                resampler.table.len() <= MAX_TABLE_WEIGHTS,
                "{in_rate}->{out_rate}: {} weights",
                resampler.table.len()
            );
            assert_eq!(
                resampler.table.len(),
                (resampler.phases + 1) * resampler.taps
            );
        }
        // The common case gets the full phase count.
        assert_eq!(Resampler::new(44_100, 48_000, 2).phases, MAX_PHASES);
    }

    /// Exact per-frame kernel (the pre-table algorithm) as the
    /// reference the polyphase table is measured against.
    fn exact_kernel(input: &[f32], in_rate: u32, out_rate: u32, ppm: i32) -> Vec<f32> {
        let cutoff = (out_rate as f64 / in_rate as f64).min(1.0) * 0.92;
        let half = HALF_WIDTH / cutoff;
        let step = in_rate as f64 / (out_rate as f64 * (1.0 + ppm as f64 / 1e6));
        let mut out = Vec::new();
        let mut pos = 0.0f64;
        while pos < input.len() as f64 {
            let start = (pos - half).ceil() as i64;
            let end = (pos + half).floor() as i64;
            let mut acc = 0.0f64;
            let mut sum = 0.0f64;
            for index in start..=end {
                let d = index as f64 - pos;
                let w = sinc(d * cutoff) * blackman(d / half);
                sum += w;
                if index >= 0 && (index as usize) < input.len() {
                    acc += w * input[index as usize] as f64;
                }
            }
            out.push((acc / sum) as f32);
            pos += step;
        }
        out
    }

    #[test]
    fn polyphase_matches_exact_kernel_within_measured_delta() {
        // Worst case for phase interpolation: energy near Nyquist.
        // Deterministic pseudo-noise plus a 19 kHz tone, slewed so
        // phases do not repeat on a short cycle.
        let format = StreamFormat::new(44_100, 1).unwrap();
        let tone = sine_tone(format, 19_000.0, 44_100, 0.5);
        let mut state = 0x1234_5678u32;
        let input: Vec<f32> = tone
            .samples
            .iter()
            .map(|&sample| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (state >> 8) as f32 / (1 << 24) as f32 - 0.5;
                noise * 0.5 + sample
            })
            .collect();
        let exact = exact_kernel(&input, 44_100, 48_000, 300);
        let mut resampler = Resampler::new(44_100, 48_000, 1);
        resampler.set_adjust_ppm(300);
        let mut out = resampler.process(&input);
        out.extend(resampler.flush());
        assert_eq!(out.len(), exact.len());
        // Steady region, clear of the silence-padded edges.
        let (out, exact) = (&out[4_800..43_200], &exact[4_800..43_200]);
        let mut max_err = 0.0f64;
        let mut sq_err = 0.0f64;
        for (a, b) in out.iter().zip(exact) {
            let err = (*a - *b) as f64;
            max_err = max_err.max(err.abs());
            sq_err += err * err;
        }
        let rms_err = (sq_err / out.len() as f64).sqrt();
        // Measured on this signal: max 2.1e-6, RMS 7.9e-7. Bounds
        // carry headroom for the f32 weight rounding floor.
        assert!(max_err < 1e-5, "max_err {max_err:e}");
        assert!(rms_err < 2e-6, "rms_err {rms_err:e}");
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
