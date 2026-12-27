//! Audio for telaneutra: decode, resample, ring buffer, output,
//! and the master-clock feed.
//!
//! ```text
//! AAC/AC-3/E-AC-3/DTS/Opus/FLAC/MP3 packets
//!   -> Ffmpeg/AudioDecoder (dynamic LGPL FFmpeg, dlopen)
//!   -> remix + Resampler (windowed sinc, drift slew in ppm)
//!   -> Volume (ramped gain/mute) -> SPSC ring buffer
//!   -> AudioOutput (ALSA, PipeWire, WASAPI wired; passthrough
//!      negotiated with the device, never assumed)
//!        ^ MasterClockFeed: device position -> AudioMasterClock
//!          (telaneutra-video) -> drift ppm -> resampler slew
//! ```
//!
//! Design rules, in order (the telaneutra-decode rules, applied to audio):
//!
//! * **Minimal deps, nothing linked.** `libloading`
//!   (`default-features = false`) and telaneutra-video (time/clock types)
//!   are the only dependencies — no cpal, no `pipewire`/`windows`
//!   crates. FFmpeg, ALSA, PipeWire, and ole32 are dlopen'ed at
//!   runtime and called through thin FFI (SPA pods and COM
//!   vtables by hand); the crate builds and tests with none of
//!   them present, and absence is a typed error, not a loader
//!   failure.
//! * **LGPL only, enforced.** GPL/nonfree FFmpeg builds are refused
//!   before any decoder opens. The decode set (AAC/AC-3/E-AC-3/DTS/Opus/FLAC/MP3)
//!   is LGPL native decoders, looked up by name.
//! * **Negotiated, not assumed.** PipeWire offers IEC 958
//!   passthrough first and raw PCM second; the fixated format is
//!   the agreement. WASAPI probes exclusive IEC 61937 formats and
//!   the shared mix format before choosing. Either way
//!   `open_output_negotiated` reports PCM (possibly converted) or
//!   passthrough of a declared codec, and why — a fallback to
//!   decoding is visible, never silent.
//! * **Audio is the master clock.** The device's own position
//!   counter (PipeWire graph ticks, WASAPI `IAudioClock`) feeds
//!   telaneutra-video's `AudioMasterClock`; drift is estimated in ppm
//!   by least squares over device samples and slews the
//!   resampler, so sync is held by construction rather than by
//!   dropping/repeating samples. Write accounting is the
//!   fallback for backends without a device clock.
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
pub mod drift;
pub mod error;
pub mod fake;
pub mod ffmpeg;
pub mod format;
pub mod iec61937;
pub mod negotiate;
pub mod output;
pub mod pipeline;
pub mod resample;
pub mod ring;
pub mod volume;

pub use clock::MasterClockFeed;
pub use drift::{DeviceClockSample, DriftEstimator};
pub use error::{AudioError, LicenseRejection};
pub use fake::{LoopbackConfig, LoopbackOutput};
pub use ffmpeg::{
    AudioDecoder, AudioDecoderConfig, DecodedAudio, DecoderInfo, Ffmpeg, LicenseVerdict, Packet,
    ProbeReport, ReceiveOutcome, SendOutcome, abi_supported, classify_license, probe_from,
    probe_system,
};
pub use format::{AudioCodec, PcmBuffer, StreamFormat, pcm_hash, pcm_rms, remix, sine_tone};
pub use negotiate::{
    CarrierFormat, DeviceCaps, NegotiatedFormat, Negotiation, NegotiationRefusal,
    NegotiationRequest, negotiate,
};
pub use output::{
    AlsaOutput, AudioOutput, Backend, BackendProbe, NegotiatedOutput, NullOutput, OutputConfig,
    PassthroughFormat, PassthroughSupport, PipeWireOutput, WasapiOutput, open_output,
    open_output_negotiated, open_output_preferred, preferred_backends, probe_backend,
};
pub use pipeline::{AudioPipeline, PipelineConfig, PipelineStats, PumpReport, PushReport};
pub use resample::Resampler;
pub use ring::{RingConsumer, RingProducer, ring};
pub use volume::Volume;
