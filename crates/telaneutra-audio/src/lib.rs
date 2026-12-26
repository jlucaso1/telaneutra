//! Audio for telaneutra: decode, resample, ring buffer, output,
//! and the master-clock feed.
//!
//! ```text
//! AAC/Opus/FLAC/MP3 packets
//!   -> Ffmpeg/AudioDecoder (dynamic LGPL FFmpeg, dlopen)
//!   -> remix + Resampler (windowed sinc, drift slew in ppm)
//!   -> Volume (ramped gain/mute) -> SPSC ring buffer
//!   -> AudioOutput (ALSA wired; PipeWire/WASAPI declared, probed,
//!      typed refusal until wired; passthrough declared unsupported)
//!        ^ MasterClockFeed: rendered position -> AudioMasterClock
//!          (telaneutra-video) -> drift ppm -> resampler slew
//! ```
//!
//! Design rules, in order (the telaneutra-decode rules, applied to audio):
//!
//! * **Minimal deps, nothing linked.** `libloading`
//!   (`default-features = false`) and telaneutra-video (time/clock types)
//!   are the only dependencies. FFmpeg, ALSA, and PipeWire are
//!   dlopen'ed at runtime; the crate builds and tests with none of
//!   them present, and absence is a typed error, not a loader
//!   failure.
//! * **LGPL only, enforced.** GPL/nonfree FFmpeg builds are refused
//!   before any decoder opens. The decode set (AAC/Opus/FLAC/MP3)
//!   is LGPL native decoders, looked up by name.
//! * **Declared, not faked.** PipeWire is probed by dlopen and
//!   WASAPI is declared for Windows, but neither stream path is
//!   wired yet: opening them fails typed. Passthrough is declared
//!   in the output trait and currently unsupported everywhere, so
//!   callers fall back to PCM decode explicitly. ALSA is the wired
//!   output (and routes through PipeWire on most desktops).
//! * **Audio is the master clock.** Rendered-frame accounting feeds
//!   telaneutra-video's `AudioMasterClock`; its drift estimate (ppm)
//!   slews the resampler, so sync is held by construction rather
//!   than by dropping/repeating samples.
//! * **Host-driven, deterministic.** No threads or timers in the
//!   pipeline; the host pushes PCM and pumps periods with monotonic
//!   instants. The ring buffer is the one lock-free SPSC crossing
//!   for hosts that do run a device thread.
//!
//! ```no_run
//! use telaneutra_audio::{
//!     AudioPipeline, Backend, OutputConfig, PipelineConfig, open_output, sine_tone,
//! };
//! use telaneutra_video::time::{MonotonicInstant, Timestamp};
//!
//! let output = open_output(Backend::Alsa, OutputConfig::default())?;
//! let format = output.format();
//! let mut pipeline = AudioPipeline::new(
//!     output,
//!     PipelineConfig::default(),
//!     Timestamp::ZERO,
//!     MonotonicInstant::from_nanos(0),
//! );
//! pipeline.push_pcm(&sine_tone(format, 440.0, 48_000, 0.5));
//! pipeline.pump(MonotonicInstant::from_nanos(0))?;
//! # Ok::<(), telaneutra_audio::AudioError>(())
//! ```

#![warn(missing_docs)]

mod det;

pub mod clock;
pub mod error;
pub mod ffmpeg;
pub mod format;
pub mod output;
pub mod pipeline;
pub mod resample;
pub mod ring;
pub mod volume;

pub use clock::MasterClockFeed;
pub use error::{AudioError, LicenseRejection};
pub use ffmpeg::{
    AudioDecoder, AudioDecoderConfig, DecodedAudio, DecoderInfo, Ffmpeg, LicenseVerdict, Packet,
    ProbeReport, ReceiveOutcome, SendOutcome, abi_supported, classify_license, probe_from,
    probe_system,
};
pub use format::{AudioCodec, PcmBuffer, StreamFormat, pcm_hash, pcm_rms, remix, sine_tone};
pub use output::{
    AlsaOutput, AudioOutput, Backend, BackendProbe, NullOutput, OutputConfig, PassthroughFormat,
    PassthroughSupport, open_output, probe_backend,
};
pub use pipeline::{AudioPipeline, PipelineConfig, PipelineStats, PumpReport, PushReport};
pub use resample::Resampler;
pub use ring::{RingConsumer, RingProducer, ring};
pub use volume::Volume;
