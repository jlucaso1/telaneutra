//! The playback pipeline: decoded PCM in, device frames out.
//!
//! ```text
//! AudioDecoder (FFmpeg, dynamic LGPL)     or any PcmBuffer source
//!   -> remix (channel count) -> resample (rate + drift slew)
//!   -> SPSC ring buffer -> volume/mute (ramped, at pump time so
//!      a mute lands within one device period, not one ring)
//!   -> pump() -> AudioOutput (ALSA / null / declared backends)
//!        ^ MasterClockFeed observes rendered position, estimates
//!          drift ppm, and slews the resampler to compensate
//! ```
//!
//! Host-driven and deterministic, like telaneutra-player: no threads or
//! hidden timers. The host pushes decoded buffers as they arrive
//! and calls [`AudioPipeline::pump`] from its output cadence (or
//! [`AudioPipeline::pump_silence`] from a device callback that must
//! always fill a period), passing monotonic instants in.

use telaneutra_video::clock::SyncReport;
use telaneutra_video::time::{MonotonicInstant, Timestamp};

use crate::clock::MasterClockFeed;
use crate::error::AudioError;
use crate::ffmpeg::{AudioDecoder, Packet, ReceiveOutcome, SendOutcome};
use crate::format::{PcmBuffer, StreamFormat, remix};
use crate::output::AudioOutput;
use crate::resample::Resampler;
use crate::ring::{RingConsumer, RingProducer, ring};
use crate::volume::Volume;

/// Pipeline sizing and behavior.
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Ring capacity in output frames (rounded up to a power of
    /// two). Default 32_768 (~0.68 s at 48 kHz): enough to absorb
    /// decode jitter, small enough that seek latency stays low.
    pub ring_frames: usize,
    /// Frames per `pump` call (the device period). Default 1024.
    pub period_frames: usize,
    /// Slew the resampler by the clock's drift estimate. Default
    /// on; turn off only to measure raw drift.
    pub drift_correction: bool,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            ring_frames: 32_768,
            period_frames: 1024,
            drift_correction: true,
        }
    }
}

/// What one `push_pcm` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushReport {
    /// Input frames offered.
    pub frames_in: usize,
    /// Output-format frames queued in the ring.
    pub frames_queued: usize,
    /// Output-format frames dropped because the ring was full.
    /// Nonzero means the host is decoding too far ahead or the
    /// device stalled; audio is dropped counted, never blocking.
    pub frames_dropped: usize,
}

/// What one `pump` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PumpReport {
    /// Media frames accepted by the output.
    pub frames_written: usize,
    /// Silence frames written to fill the period (pump_silence
    /// only; counted as underrun).
    pub silence_frames: usize,
    /// Frames still buffered in the ring after the pump.
    pub buffered_frames: usize,
    /// Current drift estimate, ppm.
    pub drift_ppm: i32,
    /// Master-clock report for this pump's observation.
    pub sync: Option<SyncReport>,
}

/// Cumulative pipeline counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PipelineStats {
    /// Input frames pushed (input format).
    pub frames_in: u64,
    /// Output-format frames queued in the ring.
    pub frames_queued: u64,
    /// Output-format frames dropped on a full ring.
    pub frames_dropped: u64,
    /// Media frames accepted by the output.
    pub frames_written: u64,
    /// Silence frames written on underrun.
    pub silence_frames: u64,
}

/// Decoded-PCM-to-device pipeline over one output.
pub struct AudioPipeline<O: AudioOutput> {
    output: O,
    output_format: StreamFormat,
    config: PipelineConfig,
    resampler: Option<Resampler>,
    resampler_input: Option<StreamFormat>,
    volume: Volume,
    producer: RingProducer,
    consumer: RingConsumer,
    clock: MasterClockFeed,
    stats: PipelineStats,
    scratch: Vec<f32>,
}

impl<O: AudioOutput> AudioPipeline<O> {
    /// Pipeline writing to `output`, whose first frame carries
    /// `stream_start_pts` at monotonic instant `now`.
    pub fn new(
        output: O,
        config: PipelineConfig,
        stream_start_pts: Timestamp,
        now: MonotonicInstant,
    ) -> Self {
        let output_format = output.format();
        let (producer, consumer) = ring(config.ring_frames, output_format.channels());
        Self {
            volume: Volume::new(output_format.sample_rate()),
            clock: MasterClockFeed::new(output_format, stream_start_pts, now),
            output,
            output_format,
            config,
            resampler: None,
            resampler_input: None,
            producer,
            consumer,
            stats: PipelineStats::default(),
            scratch: Vec::new(),
        }
    }

    /// Output format (fixed at construction).
    pub const fn output_format(&self) -> StreamFormat {
        self.output_format
    }

    /// The output, for inspection (captured samples, xruns).
    pub const fn output(&self) -> &O {
        &self.output
    }

    /// The output, mutably (fake-device tick, device controls).
    pub const fn output_mut(&mut self) -> &mut O {
        &mut self.output
    }

    /// Consume the pipeline, returning the output.
    pub fn into_output(self) -> O {
        self.output
    }

    /// Volume/mute state.
    pub const fn volume(&self) -> &Volume {
        &self.volume
    }

    /// Mutable volume/mute state.
    pub const fn volume_mut(&mut self) -> &mut Volume {
        &mut self.volume
    }

    /// Master-clock feed (drift, rendered position).
    pub const fn clock(&self) -> &MasterClockFeed {
        &self.clock
    }

    /// Cumulative counters.
    pub const fn stats(&self) -> PipelineStats {
        self.stats
    }

    /// Frames currently buffered in the ring.
    pub fn buffered_frames(&self) -> usize {
        self.consumer.buffered_frames()
    }

    /// Push one decoded PCM buffer: remix, resample, ring.
    /// Volume is applied later, at pump time.
    /// Input format may differ from the output format and may change
    /// between pushes (stream switch); the resampler is rebuilt on
    /// change, keeping the drift slew.
    pub fn push_pcm(&mut self, pcm: &PcmBuffer) -> PushReport {
        let frames_in = pcm.frames();
        self.stats.frames_in += frames_in as u64;
        if frames_in == 0 {
            return PushReport {
                frames_in: 0,
                frames_queued: 0,
                frames_dropped: 0,
            };
        }
        let remixed;
        let samples: &[f32] = if pcm.format.channels() == self.output_format.channels() {
            &pcm.samples
        } else {
            remixed = remix(
                &pcm.samples,
                pcm.format.channels(),
                self.output_format.channels(),
            );
            &remixed
        };
        if self.resampler_input != Some(pcm.format) {
            let adjust = self.resampler.as_ref().map(|r| r.adjust_ppm()).unwrap_or(0);
            let mut resampler = Resampler::new(
                pcm.format.sample_rate(),
                self.output_format.sample_rate(),
                self.output_format.channels(),
            );
            resampler.set_adjust_ppm(adjust);
            self.resampler = Some(resampler);
            self.resampler_input = Some(pcm.format);
        }
        let converted = self
            .resampler
            .as_mut()
            .expect("resampler just built")
            .process(samples);
        self.queue(&converted, frames_in)
    }

    /// Flush the resampler tail into the ring (end of stream).
    pub fn flush_input(&mut self) -> PushReport {
        let tail = match self.resampler.as_mut() {
            Some(resampler) => resampler.flush(),
            None => Vec::new(),
        };
        self.queue(&tail, 0)
    }

    fn queue(&mut self, converted: &[f32], frames_in: usize) -> PushReport {
        let offered = converted.len() / self.output_format.samples_per_frame();
        let queued = self.producer.write(converted);
        let dropped = offered - queued;
        self.stats.frames_queued += queued as u64;
        self.stats.frames_dropped += dropped as u64;
        PushReport {
            frames_in,
            frames_queued: queued,
            frames_dropped: dropped,
        }
    }

    /// Send one compressed packet to `decoder` and push every frame
    /// it yields. `None` drains the decoder. Returns frames queued.
    pub fn push_packet(
        &mut self,
        decoder: &mut AudioDecoder,
        packet: Option<Packet<'_>>,
    ) -> Result<usize, AudioError> {
        let mut queued = 0;
        match decoder.send(packet)? {
            SendOutcome::Accepted => {}
            SendOutcome::NeedReceiveFirst => {
                queued += self.drain_decoder(decoder)?;
                // Resend once after draining; a second refusal is a
                // decoder contract violation, surfaced typed.
                if decoder.send(packet)? == SendOutcome::NeedReceiveFirst {
                    return Err(AudioError::SendFailed {
                        code: 0,
                        message: "decoder still full after drain".to_string(),
                    });
                }
            }
        }
        queued += self.drain_decoder(decoder)?;
        Ok(queued)
    }

    fn drain_decoder(&mut self, decoder: &mut AudioDecoder) -> Result<usize, AudioError> {
        let mut queued = 0;
        while let ReceiveOutcome::Frame(decoded) = decoder.receive()? {
            queued += self.push_pcm(&decoded.pcm).frames_queued;
        }
        Ok(queued)
    }

    /// Write up to one period of buffered audio to the output and
    /// observe the master clock at monotonic `now`. Writes nothing
    /// when the ring is empty (the host decides whether silence is
    /// appropriate; see [`AudioPipeline::pump_silence`]).
    pub fn pump(&mut self, now: MonotonicInstant) -> Result<PumpReport, AudioError> {
        self.pump_inner(now, self.config.period_frames, false)
    }

    /// Like [`AudioPipeline::pump`] with an explicit frame count
    /// (device period reported by the backend, drift simulation).
    pub fn pump_frames(
        &mut self,
        now: MonotonicInstant,
        frames: usize,
    ) -> Result<PumpReport, AudioError> {
        self.pump_inner(now, frames, false)
    }

    /// Like [`AudioPipeline::pump`], but always writes a full
    /// period, filling shortfall with counted silence. This is the
    /// device-callback shape.
    pub fn pump_silence(&mut self, now: MonotonicInstant) -> Result<PumpReport, AudioError> {
        self.pump_inner(now, self.config.period_frames, true)
    }

    /// Like [`AudioPipeline::pump_silence`] with an explicit frame
    /// count.
    pub fn pump_silence_frames(
        &mut self,
        now: MonotonicInstant,
        frames: usize,
    ) -> Result<PumpReport, AudioError> {
        self.pump_inner(now, frames, true)
    }

    fn pump_inner(
        &mut self,
        now: MonotonicInstant,
        period_frames: usize,
        fill_silence: bool,
    ) -> Result<PumpReport, AudioError> {
        let channels = self.output_format.samples_per_frame();
        if period_frames == 0 {
            return Ok(PumpReport {
                frames_written: 0,
                silence_frames: 0,
                buffered_frames: self.consumer.buffered_frames(),
                drift_ppm: self.clock.drift_ppm(),
                sync: None,
            });
        }
        let period = period_frames;
        self.scratch.resize(period * channels, 0.0);
        let (real_frames, silence_frames) = if fill_silence {
            let real = self.consumer.read_or_silence(&mut self.scratch);
            (real, period - real)
        } else {
            (self.consumer.read(&mut self.scratch), 0)
        };
        let total = real_frames + silence_frames;
        let mut written = 0;
        if total > 0 {
            // Gain at the last moment: ring contents stay
            // unscaled, so volume/mute changes apply to the
            // next period instead of after the ring drains.
            self.volume.apply(
                &mut self.scratch[..total * channels],
                self.output_format.channels(),
            );
            written = self.output.write(&self.scratch[..total * channels])?;
        }
        // The output accepting fewer frames than offered (partial
        // device write) counts media first: silence is at the tail.
        let media_written = written.min(real_frames);
        let silence_written = written.saturating_sub(real_frames);
        self.clock.on_written(media_written);
        self.clock.on_silence(silence_written);
        self.stats.frames_written += media_written as u64;
        self.stats.silence_frames += silence_written as u64;

        // Prefer the device's own position counter (PipeWire
        // graph ticks, WASAPI IAudioClock, loopback fake): drift
        // measured at the crystal, not inferred from pumping.
        // Write accounting remains the fallback for ALSA/null.
        let sync = if written > 0 {
            Some(match self.output.device_clock() {
                Some(sample) => self.clock.observe_device(sample),
                None => self.clock.observe(now, self.output.latency_frames()),
            })
        } else {
            None
        };
        if self.config.drift_correction
            && let Some(resampler) = self.resampler.as_mut()
        {
            resampler.set_adjust_ppm(self.clock.suggested_adjust_ppm());
        }
        Ok(PumpReport {
            frames_written: media_written,
            silence_frames: silence_written,
            buffered_frames: self.consumer.buffered_frames(),
            drift_ppm: self.clock.drift_ppm(),
            sync,
        })
    }

    /// Seek / stream switch: ring cleared, resampler reset, clock
    /// re-anchored at `stream_start_pts` (drift estimate kept).
    pub fn reanchor(&mut self, stream_start_pts: Timestamp, now: MonotonicInstant) {
        self.consumer.clear();
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.reset();
        }
        self.clock.reanchor(stream_start_pts, now);
    }

    /// Drain the output (wait for queued device frames to render).
    pub fn drain_output(&mut self) -> Result<(), AudioError> {
        self.output.drain()
    }

    /// Discard device-queued frames (seek / track switch). Pair
    /// with [`AudioPipeline::reanchor`], which clears the ring;
    /// this clears what already left it.
    pub fn flush_output(&mut self) -> Result<(), AudioError> {
        self.output.flush()
    }

    /// Resume after a pause: re-anchor the master clock at the
    /// frozen rendered position (ring and counters kept), so the
    /// pause gap is not read as drift. The host stops pumping
    /// while paused; the device drains and underruns to silence.
    pub fn resume(&mut self, now: MonotonicInstant) {
        let latency = self.output.latency_frames();
        self.clock.resume(latency, now);
    }

    /// Media timestamp rendered so far, device latency subtracted:
    /// what the host feeds the player's `observe_audio`.
    pub fn rendered_pts(&self) -> Timestamp {
        self.clock.rendered_pts(self.output.latency_frames())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::sine_tone;
    use crate::output::NullOutput;

    fn mono_ms(ms: i64) -> MonotonicInstant {
        MonotonicInstant::from_nanos(ms * 1_000_000)
    }

    #[test]
    fn tone_flows_through_pipeline() {
        let format = StreamFormat::stereo_48k();
        let output = NullOutput::capturing(format);
        let mut pipeline = AudioPipeline::new(
            output,
            PipelineConfig::default(),
            Timestamp::ZERO,
            mono_ms(0),
        );
        let tone = sine_tone(format, 440.0, 48_000, 0.5);
        // Push in chunks with pumps between, as a host would: the
        // ring is deliberately smaller than a second of audio.
        let mut written = 0;
        for chunk in tone.samples.chunks(9_600) {
            let part = PcmBuffer::new(format, chunk.to_vec(), None);
            let report = pipeline.push_pcm(&part);
            assert_eq!(report.frames_dropped, 0);
            while pipeline.buffered_frames() > 0 {
                written += pipeline.pump(mono_ms(0)).unwrap().frames_written;
            }
        }
        assert_eq!(written, 48_000);
        assert_eq!(pipeline.output().captured().unwrap().len(), 96_000);
        assert_eq!(pipeline.stats().frames_written, 48_000);
    }

    #[test]
    fn pump_silence_counts_underrun() {
        let format = StreamFormat::stereo_48k();
        let mut pipeline = AudioPipeline::new(
            NullOutput::new(format),
            PipelineConfig {
                period_frames: 512,
                ..PipelineConfig::default()
            },
            Timestamp::ZERO,
            mono_ms(0),
        );
        let report = pipeline.pump_silence(mono_ms(0)).unwrap();
        assert_eq!(report.frames_written, 0);
        assert_eq!(report.silence_frames, 512);
        assert_eq!(pipeline.stats().silence_frames, 512);
        assert_eq!(pipeline.clock().rendered_pts(0), Timestamp::ZERO);
    }
}
