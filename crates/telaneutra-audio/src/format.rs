//! Audio contracts: codecs, stream format, canonical PCM, remix.
//!
//! Canonical PCM inside telaneutra-audio is interleaved `f32` in
//! `[-1.0, 1.0]`. Decoders convert into it, the resampler and volume
//! work on it, outputs convert out of it at the device boundary.

use telaneutra_video::time::Timestamp;

use crate::error::AudioError;

/// Audio codecs this crate decodes, by FFmpeg decoder name.
///
/// Lookup is by name, not numeric `AVCodecID`: names are the stable
/// contract, ids have been renumbered between major versions. Every
/// decoder in the set is LGPL code in FFmpeg (the native `aac`,
/// `ac3`, `eac3`, `dca`, `opus`, `flac`, and `mp3` decoders — the
/// codecs real torrent releases carry); a selective LGPL build can
/// carry exactly this set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AudioCodec {
    /// AAC (native FFmpeg decoder `aac`).
    Aac,
    /// Dolby Digital (native FFmpeg decoder `ac3`).
    Ac3,
    /// Dolby Digital Plus (native FFmpeg decoder `eac3`).
    Eac3,
    /// DTS, including the DTS-HD core/extensions the native FFmpeg
    /// decoder `dca` handles.
    Dts,
    /// Opus (native FFmpeg decoder `opus`).
    Opus,
    /// FLAC (native FFmpeg decoder `flac`).
    Flac,
    /// MP3 (native FFmpeg decoder `mp3`).
    Mp3,
}

impl AudioCodec {
    /// Every codec in the decode set.
    pub const ALL: [Self; 7] = [
        Self::Aac,
        Self::Ac3,
        Self::Eac3,
        Self::Dts,
        Self::Opus,
        Self::Flac,
        Self::Mp3,
    ];

    /// FFmpeg decoder name for this codec.
    pub const fn decoder_name(self) -> &'static str {
        match self {
            Self::Aac => "aac",
            Self::Ac3 => "ac3",
            Self::Eac3 => "eac3",
            // FFmpeg names the DTS decoder `dca` (DTS Coherent
            // Acoustics); there is no decoder literally named `dts`.
            Self::Dts => "dca",
            Self::Opus => "opus",
            Self::Flac => "flac",
            Self::Mp3 => "mp3",
        }
    }

    /// Short display name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Aac => "AAC",
            Self::Ac3 => "AC-3",
            Self::Eac3 => "E-AC-3",
            Self::Dts => "DTS",
            Self::Opus => "Opus",
            Self::Flac => "FLAC",
            Self::Mp3 => "MP3",
        }
    }

    /// Map a Matroska `CodecID` to a decodable codec, when this
    /// crate decodes it. `None` is a declared gap (TrueHD, Vorbis,
    /// PCM, ...), never a guess: the caller surfaces it instead of
    /// silently playing silence. The `A_AAC/...` and `A_DTS/...`
    /// profile suffixes are the same bitstream family to the
    /// decoder, so they map by prefix.
    pub fn from_matroska_id(codec_id: &str) -> Option<Self> {
        match codec_id {
            "A_AC3" => Some(Self::Ac3),
            "A_EAC3" => Some(Self::Eac3),
            "A_OPUS" => Some(Self::Opus),
            "A_FLAC" => Some(Self::Flac),
            "A_MPEG/L3" => Some(Self::Mp3),
            _ if codec_id == "A_AAC" || codec_id.starts_with("A_AAC/") => Some(Self::Aac),
            _ if codec_id == "A_DTS" || codec_id.starts_with("A_DTS/") => Some(Self::Dts),
            _ => None,
        }
    }
}

/// Sample rate and channel count of a PCM stream.
///
/// Constructed through [`StreamFormat::new`], which rejects zero or
/// absurd values, so downstream code never divides by a zero rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamFormat {
    sample_rate: u32,
    channels: u16,
}

/// Highest sample rate accepted (768 kHz covers DXD; beyond that the
/// container is lying or hostile).
pub const MAX_SAMPLE_RATE: u32 = 768_000;
/// Highest channel count accepted (22.2 is 24; 32 leaves headroom).
pub const MAX_CHANNELS: u16 = 32;

impl StreamFormat {
    /// Validate and build a format.
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, AudioError> {
        if sample_rate == 0 || sample_rate > MAX_SAMPLE_RATE {
            return Err(AudioError::InvalidFormat {
                message: format!("sample rate {sample_rate} Hz out of range"),
            });
        }
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(AudioError::InvalidFormat {
                message: format!("channel count {channels} out of range"),
            });
        }
        Ok(Self {
            sample_rate,
            channels,
        })
    }

    /// 48 kHz stereo, the default output format.
    pub const fn stereo_48k() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
        }
    }

    /// Sample rate in Hz.
    pub const fn sample_rate(self) -> u32 {
        self.sample_rate
    }

    /// Channel count.
    pub const fn channels(self) -> u16 {
        self.channels
    }

    /// Interleaved samples per frame (one sample per channel).
    pub const fn samples_per_frame(self) -> usize {
        self.channels as usize
    }

    /// Duration of `frames` frames in nanoseconds, exact rational
    /// arithmetic.
    pub const fn frames_to_nanos(self, frames: u64) -> i64 {
        (frames as i128 * 1_000_000_000 / self.sample_rate as i128) as i64
    }
}

/// One buffer of decoded PCM: interleaved `f32`, with the media
/// timestamp of its first frame when known.
#[derive(Debug, Clone, PartialEq)]
pub struct PcmBuffer {
    /// Format of `samples`.
    pub format: StreamFormat,
    /// Interleaved samples, `frames() * channels` long.
    pub samples: Vec<f32>,
    /// Presentation timestamp of the first frame, when the decoder or
    /// caller knows it.
    pub pts: Option<Timestamp>,
}

impl PcmBuffer {
    /// Buffer from interleaved samples. Trailing samples that do not
    /// complete a frame are dropped.
    pub fn new(format: StreamFormat, mut samples: Vec<f32>, pts: Option<Timestamp>) -> Self {
        let per_frame = format.samples_per_frame();
        samples.truncate(samples.len() / per_frame * per_frame);
        Self {
            format,
            samples,
            pts,
        }
    }

    /// Whole frames in the buffer.
    pub fn frames(&self) -> usize {
        self.samples.len() / self.format.samples_per_frame()
    }

    /// Whether the buffer holds no frames.
    pub fn is_empty(&self) -> bool {
        self.frames() == 0
    }
}

/// Remix interleaved PCM between channel counts.
///
/// Rules, deliberately small and declared:
/// * Same count: copy.
/// * Mono to N: duplicate to every channel.
/// * N to mono: average all channels.
/// * N to stereo with N > 2: assumes the usual order
///   `FL FR FC LFE BL BR SL SR ...`; `L = FL + 0.707*FC + 0.707*BL
///   (+ 0.707*SL)`, mirrored for `R`, LFE dropped, then scaled by
///   `1 / (1 + 0.707 * folded)` so a correlated signal cannot clip
///   past full scale by construction.
/// * Stereo to N > 2: front pair placed, rest silent.
/// * Anything else: first `min(from, to)` channels copied, rest
///   silent.
pub fn remix(samples: &[f32], from: u16, to: u16) -> Vec<f32> {
    let (from, to) = (from as usize, to as usize);
    if from == 0 || to == 0 {
        return Vec::new();
    }
    let frames = samples.len() / from;
    if from == to {
        return samples[..frames * from].to_vec();
    }
    let mut out = vec![0.0f32; frames * to];
    const FOLD: f32 = std::f32::consts::FRAC_1_SQRT_2;
    for frame in 0..frames {
        let src = &samples[frame * from..(frame + 1) * from];
        let dst = &mut out[frame * to..(frame + 1) * to];
        match (from, to) {
            (1, _) => dst.fill(src[0]),
            (_, 1) => dst[0] = src.iter().sum::<f32>() / from as f32,
            (_, 2) => {
                // src.len() > 2 here (1 and 2 handled above).
                let mut left = src[0] + FOLD * src[2];
                let mut right = src[1] + FOLD * src[2];
                let mut folded = 1.0f32;
                if from > 4 {
                    left += FOLD * src[4];
                    folded += 1.0;
                }
                if from > 5 {
                    right += FOLD * src[5];
                }
                if from > 6 {
                    left += FOLD * src[6];
                    folded += 1.0;
                }
                if from > 7 {
                    right += FOLD * src[7];
                }
                let scale = 1.0 / (1.0 + FOLD * folded);
                dst[0] = left * scale;
                dst[1] = right * scale;
            }
            _ => {
                let copy = from.min(to);
                dst[..copy].copy_from_slice(&src[..copy]);
            }
        }
    }
    out
}

/// Synthetic sine tone as interleaved PCM: the deterministic proof
/// signal for the pipeline (hash/RMS) and for examples. Phase starts
/// at zero; every channel carries the same tone.
pub fn sine_tone(
    format: StreamFormat,
    frequency_hz: f64,
    frames: usize,
    amplitude: f32,
) -> PcmBuffer {
    let channels = format.samples_per_frame();
    let mut samples = Vec::with_capacity(frames * channels);
    for frame in 0..frames {
        // Deterministic sine, not libm: `f64::sin` differs in the
        // last ulp between platforms, which flipped the pinned PCM
        // hash on Windows CI. Plain IEEE arithmetic (Rust does not
        // contract to FMA) is bit-identical everywhere.
        let cycles = frequency_hz * frame as f64 / format.sample_rate() as f64;
        let value = (crate::det::sin_cycles(cycles) as f32) * amplitude;
        samples.extend(std::iter::repeat_n(value, channels));
    }
    PcmBuffer::new(format, samples, Some(Timestamp::ZERO))
}

/// Root-mean-square level of interleaved samples (all channels
/// pooled). A full-scale sine measures `1/sqrt(2)`.
pub fn pcm_rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    (sum / samples.len() as f64).sqrt()
}

/// FNV-1a hash over the exact `f32` bit patterns: a cheap,
/// deterministic fingerprint for proof tests (same pipeline in, same
/// hash out; any sample change flips it).
pub fn pcm_hash(samples: &[f32]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for sample in samples {
        for byte in sample.to_bits().to_le_bytes() {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matroska_codec_ids_map_to_the_decode_set() {
        // The codecs real releases carry, incl. profile suffixes.
        assert_eq!(AudioCodec::from_matroska_id("A_AAC"), Some(AudioCodec::Aac));
        assert_eq!(
            AudioCodec::from_matroska_id("A_AAC/MPEG4/LC/SBR"),
            Some(AudioCodec::Aac)
        );
        assert_eq!(AudioCodec::from_matroska_id("A_AC3"), Some(AudioCodec::Ac3));
        assert_eq!(
            AudioCodec::from_matroska_id("A_EAC3"),
            Some(AudioCodec::Eac3)
        );
        assert_eq!(AudioCodec::from_matroska_id("A_DTS"), Some(AudioCodec::Dts));
        assert_eq!(
            AudioCodec::from_matroska_id("A_DTS/LOSSLESS"),
            Some(AudioCodec::Dts)
        );
        assert_eq!(
            AudioCodec::from_matroska_id("A_OPUS"),
            Some(AudioCodec::Opus)
        );
        assert_eq!(
            AudioCodec::from_matroska_id("A_FLAC"),
            Some(AudioCodec::Flac)
        );
        assert_eq!(
            AudioCodec::from_matroska_id("A_MPEG/L3"),
            Some(AudioCodec::Mp3)
        );
        // Declared gaps, not guesses.
        assert_eq!(AudioCodec::from_matroska_id("A_TRUEHD"), None);
        assert_eq!(AudioCodec::from_matroska_id("A_VORBIS"), None);
        assert_eq!(AudioCodec::from_matroska_id("A_PCM/INT/LIT"), None);
        assert_eq!(AudioCodec::from_matroska_id(""), None);
        // Decoder names are FFmpeg's, DTS included.
        assert_eq!(AudioCodec::Dts.decoder_name(), "dca");
        assert_eq!(AudioCodec::ALL.len(), 7);
    }

    #[test]
    fn format_validation() {
        assert!(StreamFormat::new(48_000, 2).is_ok());
        assert!(StreamFormat::new(0, 2).is_err());
        assert!(StreamFormat::new(48_000, 0).is_err());
        assert!(StreamFormat::new(10_000_000, 2).is_err());
        assert!(StreamFormat::new(48_000, 64).is_err());
    }

    #[test]
    fn remix_mono_stereo_and_downmix() {
        assert_eq!(remix(&[0.5, -0.5], 1, 2), vec![0.5, 0.5, -0.5, -0.5]);
        assert_eq!(remix(&[1.0, 0.0], 2, 1), vec![0.5]);
        // 5.1 center-only folds equally into L/R, scaled, no clip.
        let out = remix(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0], 6, 2);
        assert_eq!(out[0], out[1]);
        assert!(out[0] > 0.0 && out[0] < 0.707);
        // Correlated full-scale 5.1 cannot exceed full scale.
        let out = remix(&[1.0; 6], 6, 2);
        assert!(out[0].abs() <= 1.0 && out[1].abs() <= 1.0);
    }

    #[test]
    fn tone_rms_and_hash_are_deterministic() {
        let format = StreamFormat::stereo_48k();
        let tone = sine_tone(format, 440.0, 48_000, 0.5);
        assert_eq!(tone.frames(), 48_000);
        let rms = pcm_rms(&tone.samples);
        assert!(
            (rms - 0.5 / std::f64::consts::SQRT_2).abs() < 0.001,
            "{rms}"
        );
        assert_eq!(pcm_hash(&tone.samples), pcm_hash(&tone.samples.clone()));
        let mut changed = tone.samples.clone();
        changed[100] += 0.001;
        assert_ne!(pcm_hash(&tone.samples), pcm_hash(&changed));
    }
}
