//! Fake loopback device: the negotiation, clock, and passthrough
//! contracts exercised without hardware.
//!
//! [`LoopbackOutput`] is a device that renders into memory at a
//! configurable drift (ppm) and latency, driven by explicit
//! [`LoopbackOutput::tick`] host-time advances — deterministic,
//! no threads, no timers. It negotiates through the same pure
//! [`crate::negotiate::negotiate`] the real backends use, frames
//! passthrough through the same IEC 61937 code, and reports
//! device-clock samples in the same shape PipeWire/WASAPI do.
//! What it proves is the contract; what it cannot prove is a
//! real daemon/device, and it never pretends to be one
//! ([`Backend::Null`] identity, `fake` in the name).

use std::collections::VecDeque;

use crate::drift::DeviceClockSample;
use crate::error::AudioError;
use crate::format::StreamFormat;
use crate::iec61937::frame_burst;
use crate::negotiate::{DeviceCaps, NegotiatedFormat, Negotiation, negotiate};
use crate::output::{AudioOutput, Backend, OutputConfig, PassthroughFormat, PassthroughSupport};

/// Simulated device parameters.
#[derive(Debug, Clone)]
pub struct LoopbackConfig {
    /// What this device declares.
    pub caps: DeviceCaps,
    /// Render rate error vs host time, ppm. Positive renders fast.
    pub drift_ppm: i32,
    /// Frames held in the device before rendering (reported as
    /// latency, subtracted from rendered position).
    pub latency_frames: u64,
    /// Queue capacity in frames; writes beyond it accept partial.
    pub capacity_frames: usize,
}

impl Default for LoopbackConfig {
    fn default() -> Self {
        Self {
            caps: DeviceCaps::pcm_any(),
            drift_ppm: 0,
            latency_frames: 0,
            capacity_frames: 65_536,
        }
    }
}

/// Loopback device opened through negotiation.
pub struct LoopbackOutput {
    negotiation: Negotiation,
    format: StreamFormat,
    drift_ppm: i32,
    latency_frames: u64,
    capacity_frames: usize,
    queue: VecDeque<f32>,
    captured: Vec<f32>,
    bursts: Vec<Vec<u8>>,
    written: u64,
    rendered: f64,
    host_nanos: i64,
    underrun_frames: u64,
}

impl LoopbackOutput {
    /// Open the fake device for `config` against `device`
    /// capabilities. Refuses exactly where a real backend would:
    /// required passthrough the device does not declare.
    pub fn open(config: &OutputConfig, device: LoopbackConfig) -> Result<Self, AudioError> {
        let negotiation =
            negotiate(&device.caps, config.negotiation_request()).map_err(|refusal| {
                AudioError::OutputUnavailable {
                    backend: Backend::Null,
                    message: format!("loopback device: {refusal}"),
                }
            })?;
        let format = negotiation.format.stream_format();
        Ok(Self {
            negotiation,
            format,
            drift_ppm: device.drift_ppm,
            latency_frames: device.latency_frames,
            capacity_frames: device.capacity_frames.max(1),
            queue: VecDeque::new(),
            captured: Vec::new(),
            bursts: Vec::new(),
            written: 0,
            rendered: 0.0,
            host_nanos: 0,
            underrun_frames: 0,
        })
    }

    /// Advance host time by `host_nanos`; the device renders
    /// queued frames at its drifted rate into the capture buffer.
    /// Rendering past the queue counts underrun silence.
    pub fn tick(&mut self, host_nanos: i64) {
        if host_nanos <= 0 {
            return;
        }
        self.host_nanos += host_nanos;
        let channels = self.format.samples_per_frame();
        let frames = host_nanos as f64 * self.format.sample_rate() as f64 / 1e9
            * (1.0 + self.drift_ppm as f64 / 1e6);
        self.rendered += frames;
        // Whole frames now due, minus the latency holdback.
        let due = (self.rendered.floor() as u64).saturating_sub(self.latency_frames);
        let already = (self.captured.len() / channels) as u64 + self.underrun_frames;
        if due <= already {
            return;
        }
        let mut count = (due - already) as usize;
        while count > 0 {
            if self.queue.len() >= channels {
                for _ in 0..channels {
                    self.captured.push(self.queue.pop_front().expect("checked"));
                }
            } else {
                self.captured.extend(std::iter::repeat_n(0.0, channels));
                self.underrun_frames += 1;
            }
            count -= 1;
        }
    }

    /// PCM rendered so far (loopback capture), silence included
    /// where the queue underran.
    pub fn captured(&self) -> &[f32] {
        &self.captured
    }

    /// IEC 61937 bursts written so far, one per passthrough frame.
    pub fn bursts(&self) -> &[Vec<u8>] {
        &self.bursts
    }

    /// Silence frames rendered on underrun.
    pub const fn underrun_frames(&self) -> u64 {
        self.underrun_frames
    }

    /// Host time simulated so far, nanoseconds.
    pub const fn host_nanos(&self) -> i64 {
        self.host_nanos
    }
}

impl AudioOutput for LoopbackOutput {
    fn backend(&self) -> Backend {
        Backend::Null
    }

    fn format(&self) -> StreamFormat {
        self.format
    }

    fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        if self.negotiation.format.is_passthrough() {
            return Err(AudioError::OutputFailed {
                backend: Backend::Null,
                code: 0,
                message: "PCM write on a passthrough-negotiated output".to_string(),
            });
        }
        let channels = self.format.samples_per_frame();
        let offered = samples.len() / channels;
        let queued = self.queue.len() / channels;
        let accepted = offered.min(self.capacity_frames.saturating_sub(queued));
        self.queue
            .extend(samples[..accepted * channels].iter().copied());
        self.written += accepted as u64;
        Ok(accepted)
    }

    fn latency_frames(&self) -> u64 {
        (self.queue.len() / self.format.samples_per_frame()) as u64 + self.latency_frames
    }

    fn written_frames(&self) -> u64 {
        self.written
    }

    fn passthrough_support(&self) -> PassthroughSupport {
        match self.negotiation.format {
            NegotiatedFormat::Passthrough { codec, .. } => {
                // Leak-free declared list: the codec is one of five
                // statics.
                let declared: &'static [PassthroughFormat] = match codec {
                    PassthroughFormat::Ac3 => &[PassthroughFormat::Ac3],
                    PassthroughFormat::Eac3 => &[PassthroughFormat::Eac3],
                    PassthroughFormat::Dts => &[PassthroughFormat::Dts],
                    PassthroughFormat::DtsHd => &[PassthroughFormat::DtsHd],
                    PassthroughFormat::TrueHd => &[PassthroughFormat::TrueHd],
                };
                PassthroughSupport::Declared(declared)
            }
            NegotiatedFormat::Pcm { .. } => PassthroughSupport::Unsupported,
        }
    }

    fn write_passthrough(
        &mut self,
        format: PassthroughFormat,
        frame: &[u8],
    ) -> Result<usize, AudioError> {
        match self.negotiation.format {
            NegotiatedFormat::Passthrough { codec, carrier, .. } if codec == format => {
                let burst = frame_burst(format, frame)?;
                self.bursts.push(burst);
                self.written += carrier.burst_frames() as u64;
                // Bursts render on the carrier clock as they are
                // written in this fake; tick() drives PCM only.
                self.rendered += carrier.burst_frames() as f64;
                Ok(carrier.burst_frames())
            }
            _ => Err(AudioError::PassthroughUnsupported {
                backend: Backend::Null,
                format,
            }),
        }
    }

    fn flush(&mut self) -> Result<(), AudioError> {
        // Queued-but-unrendered frames are discarded, like a real
        // device reset; captured history stays for inspection.
        self.queue.clear();
        Ok(())
    }

    fn negotiation(&self) -> Option<&Negotiation> {
        Some(&self.negotiation)
    }

    fn device_clock(&self) -> Option<DeviceClockSample> {
        Some(DeviceClockSample {
            position_frames: self.rendered.floor() as u64,
            host_nanos: self.host_nanos,
            latency_frames: self.latency_frames(),
            sample_rate: self.format.sample_rate(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::sine_tone;
    use crate::iec61937::parse_burst;

    #[test]
    fn loopback_renders_what_was_written() {
        let config = OutputConfig::default();
        let mut out = LoopbackOutput::open(&config, LoopbackConfig::default()).unwrap();
        let tone = sine_tone(config.format, 440.0, 48_000, 0.5);
        assert_eq!(out.write(&tone.samples).unwrap(), 48_000);
        out.tick(1_000_000_000);
        assert_eq!(out.captured(), &tone.samples[..]);
        assert_eq!(out.underrun_frames(), 0);
        let clock = out.device_clock().unwrap();
        assert_eq!(clock.position_frames, 48_000);
        assert_eq!(clock.host_nanos, 1_000_000_000);
    }

    #[test]
    fn loopback_drift_and_latency_are_visible_in_clock() {
        let config = OutputConfig::default();
        let mut out = LoopbackOutput::open(
            &config,
            LoopbackConfig {
                drift_ppm: 1_000,
                latency_frames: 480,
                ..LoopbackConfig::default()
            },
        )
        .unwrap();
        out.write(&vec![0.0; 96_000]).unwrap();
        out.tick(1_000_000_000);
        let clock = out.device_clock().unwrap();
        // +1000 ppm over 1 s renders 48 extra frames (±1 floor).
        assert!((48_047..=48_048).contains(&clock.position_frames));
        assert!(clock.latency_frames >= 480);
    }

    #[test]
    fn loopback_passthrough_negotiates_and_frames() {
        let config = OutputConfig {
            passthrough: Some(PassthroughFormat::Ac3),
            ..OutputConfig::default()
        };
        let device = LoopbackConfig {
            caps: DeviceCaps {
                passthrough: vec![PassthroughFormat::Ac3],
                ..DeviceCaps::pcm_any()
            },
            ..LoopbackConfig::default()
        };
        let mut out = LoopbackOutput::open(&config, device).unwrap();
        assert!(out.negotiation().unwrap().format.is_passthrough());
        assert!(out.passthrough_support().declares(PassthroughFormat::Ac3));
        let mut frame = vec![0xA5u8; 1_280];
        frame[0] = 0x0B;
        frame[1] = 0x77;
        assert_eq!(
            out.write_passthrough(PassthroughFormat::Ac3, &frame)
                .unwrap(),
            1_536
        );
        let parsed = parse_burst(&out.bursts()[0]).unwrap();
        assert_eq!(parsed.payload, frame);
        // PCM on a passthrough output refuses, never mixes.
        assert!(out.write(&[0.0; 4]).is_err());
        // Wrong codec refuses typed.
        assert!(matches!(
            out.write_passthrough(PassthroughFormat::Dts, &frame),
            Err(AudioError::PassthroughUnsupported { .. })
        ));
    }
}
