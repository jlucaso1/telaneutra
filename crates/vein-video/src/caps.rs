//! Typed decoder capability negotiation, in the shape of WebCodecs
//! `MediaCapabilities.decodingInfo`: for a concrete codec configuration,
//! is it **supported**, will it play **smooth**ly, and is it
//! **power-efficient** (hardware path)?
//!
//! The verdict type makes illegal states unrepresentable: smooth and
//! power-efficient can only be set on a supported verdict.

use crate::time::Rational;

/// A video codec this crate knows how to describe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Codec {
    /// H.264 / AVC.
    H264,
    /// H.265 / HEVC.
    H265,
    /// AV1.
    Av1,
    /// VP9.
    Vp9,
    /// VP8.
    Vp8,
    /// MPEG-2 video.
    Mpeg2,
}

impl Codec {
    /// Short name, for logs and UI.
    pub const fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::Av1 => "AV1",
            Self::Vp9 => "VP9",
            Self::Vp8 => "VP8",
            Self::Mpeg2 => "MPEG-2",
        }
    }
}

/// A concrete configuration to ask capabilities about. Capabilities are
/// meaningless without resolution/rate: 720p H.264 hardware decode says
/// nothing about 4K120.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CodecConfig {
    /// Codec.
    pub codec: Codec,
    /// Codec-specific profile code (e.g. H.264 `profile_idc`), if known.
    pub profile: Option<u16>,
    /// Codec-specific level code, if known.
    pub level: Option<u16>,
    /// Coded width.
    pub width: u32,
    /// Coded height.
    pub height: u32,
    /// Bitrate in bits per second, if known.
    pub bitrate_bps: Option<u64>,
    /// Frame rate, if known.
    pub framerate: Option<Rational>,
    /// Bits per sample (8, 10, 12).
    pub bit_depth: u8,
    /// HDR transfer (PQ/HLG) is in use.
    pub hdr: bool,
}

impl CodecConfig {
    /// A baseline config; refine fields as needed.
    pub const fn new(codec: Codec, width: u32, height: u32) -> Self {
        Self {
            codec,
            profile: None,
            level: None,
            width,
            height,
            bitrate_bps: None,
            framerate: None,
            bit_depth: 8,
            hdr: false,
        }
    }

    /// Coded pixels per frame.
    pub const fn pixels(&self) -> u64 {
        self.width as u64 * self.height as u64
    }
}

/// The capability verdict for one configuration.
///
/// Invariant, enforced by construction: `smooth` and `power_efficient`
/// imply `supported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CapabilitySet {
    supported: bool,
    smooth: bool,
    power_efficient: bool,
}

impl CapabilitySet {
    /// Not decodable at all.
    pub const UNSUPPORTED: Self = Self {
        supported: false,
        smooth: false,
        power_efficient: false,
    };

    /// Supported, with smoothness and power characteristics.
    pub const fn supported(smooth: bool, power_efficient: bool) -> Self {
        Self {
            supported: true,
            smooth,
            power_efficient,
        }
    }

    /// Decodable at all.
    pub const fn is_supported(self) -> bool {
        self.supported
    }

    /// Expected to sustain the frame rate without drops.
    pub const fn is_smooth(self) -> bool {
        self.smooth
    }

    /// Hardware / low-power decode path.
    pub const fn is_power_efficient(self) -> bool {
        self.power_efficient
    }

    /// Ranking score for choosing between supported configurations:
    /// smooth beats not, power-efficient breaks the next tie.
    pub const fn score(self) -> u32 {
        if !self.supported {
            return 0;
        }
        1 + (self.smooth as u32) * 2 + (self.power_efficient as u32)
    }
}

/// Something that can answer capability questions: a platform decoder
/// registry, a hardware probe, a test double. Closures qualify.
pub trait CapabilityProvider {
    /// Verdict for one configuration.
    fn query(&self, config: &CodecConfig) -> CapabilitySet;
}

impl<F> CapabilityProvider for F
where
    F: Fn(&CodecConfig) -> CapabilitySet,
{
    fn query(&self, config: &CodecConfig) -> CapabilitySet {
        self(config)
    }
}

/// Pick the best supported configuration by [`CapabilitySet::score`];
/// earliest wins ties, unsupported configurations are excluded.
pub fn select_best<'a>(
    provider: &dyn CapabilityProvider,
    configs: &'a [CodecConfig],
) -> Option<(&'a CodecConfig, CapabilitySet)> {
    let mut best: Option<(&CodecConfig, CapabilitySet)> = None;
    for config in configs {
        let verdict = provider.query(config);
        if !verdict.is_supported() {
            continue;
        }
        let better = match best {
            None => true,
            Some((_, current)) => verdict.score() > current.score(),
        };
        if better {
            best = Some((config, verdict));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_invariant_and_score() {
        assert_eq!(CapabilitySet::UNSUPPORTED.score(), 0);
        assert!(!CapabilitySet::UNSUPPORTED.is_smooth());
        assert!(
            CapabilitySet::supported(true, true).score()
                > CapabilitySet::supported(true, false).score()
        );
        assert!(
            CapabilitySet::supported(false, true).score()
                < CapabilitySet::supported(true, false).score()
        );
    }

    #[test]
    fn select_best_prefers_smooth_hardware() {
        let configs = [
            CodecConfig::new(Codec::Av1, 3840, 2160),
            CodecConfig::new(Codec::H265, 3840, 2160),
            CodecConfig::new(Codec::H264, 3840, 2160),
        ];
        let provider = |c: &CodecConfig| match c.codec {
            Codec::Av1 => CapabilitySet::UNSUPPORTED,
            Codec::H265 => CapabilitySet::supported(true, true),
            _ => CapabilitySet::supported(true, false),
        };
        let (chosen, verdict) = select_best(&provider, &configs).expect("one supported");
        assert_eq!(chosen.codec, Codec::H265);
        assert!(verdict.is_power_efficient());
        let none = |_: &CodecConfig| CapabilitySet::UNSUPPORTED;
        assert!(select_best(&none, &configs).is_none());
    }
}
