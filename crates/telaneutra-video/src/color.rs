//! Colour description: CICP tuple, HDR metadata, side data, and the
//! negotiated output state.
//!
//! Colour is never a single enum ("BT.709") — it is the H.273 CICP tuple
//! of primaries, transfer, matrix and range, because real streams mix
//! them (BT.2020 primaries + PQ + BT.709 matrix happens). Unknown code
//! points are preserved verbatim instead of being silently remapped.

use std::fmt;

/// H.273 colour primaries code point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorPrimaries {
    /// BT.709 (1).
    Bt709,
    /// Unspecified (2).
    Unspecified,
    /// BT.470M (4).
    Bt470M,
    /// BT.601 625-line (5).
    Bt601Pal,
    /// BT.601 525-line (6).
    Bt601Ntsc,
    /// SMPTE 240 (7).
    Smpte240,
    /// Generic film (8).
    Film,
    /// BT.2020 / BT.2100 (9).
    Bt2020,
    /// SMPTE 431, DCI P3 (10).
    Smpte431,
    /// SMPTE 432, Display P3 (11).
    Smpte432,
    /// EBU Tech 3213 (22).
    Ebu3213,
    /// Any other code point, preserved.
    Unknown(u8),
}

impl ColorPrimaries {
    /// Decode an H.273 code point.
    pub const fn from_code_point(v: u8) -> Self {
        match v {
            1 => Self::Bt709,
            2 => Self::Unspecified,
            4 => Self::Bt470M,
            5 => Self::Bt601Pal,
            6 => Self::Bt601Ntsc,
            7 => Self::Smpte240,
            8 => Self::Film,
            9 => Self::Bt2020,
            10 => Self::Smpte431,
            11 => Self::Smpte432,
            22 => Self::Ebu3213,
            other => Self::Unknown(other),
        }
    }

    /// Encode to an H.273 code point.
    pub const fn code_point(self) -> u8 {
        match self {
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Bt470M => 4,
            Self::Bt601Pal => 5,
            Self::Bt601Ntsc => 6,
            Self::Smpte240 => 7,
            Self::Film => 8,
            Self::Bt2020 => 9,
            Self::Smpte431 => 10,
            Self::Smpte432 => 11,
            Self::Ebu3213 => 22,
            Self::Unknown(v) => v,
        }
    }
}

/// H.273 transfer characteristics code point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferFunction {
    /// BT.709 / BT.601 / BT.2020 10-bit SDR curve (1).
    Bt709,
    /// Unspecified (2).
    Unspecified,
    /// Gamma 2.2 (4).
    Gamma22,
    /// Gamma 2.8 (5).
    Gamma28,
    /// SMPTE 240 (7).
    Smpte240,
    /// Linear (8).
    Linear,
    /// IEC 61966-2-4 xvYCC (11).
    Iec61966,
    /// BT.1361 extended gamut (12).
    Bt1361,
    /// sRGB / sYCC (13).
    Srgb,
    /// BT.2020 10-bit (14).
    Bt2020TenBit,
    /// BT.2020 12-bit (15).
    Bt2020TwelveBit,
    /// SMPTE ST 2084 perceptual quantizer, HDR10 (16).
    Pq,
    /// SMPTE 428 (17).
    Smpte428,
    /// Hybrid log-gamma, BT.2100 (18).
    Hlg,
    /// Any other code point, preserved.
    Unknown(u8),
}

impl TransferFunction {
    /// Decode an H.273 code point.
    pub const fn from_code_point(v: u8) -> Self {
        match v {
            1 | 6 | 14 => Self::Bt709,
            2 => Self::Unspecified,
            4 => Self::Gamma22,
            5 => Self::Gamma28,
            7 => Self::Smpte240,
            8 => Self::Linear,
            11 => Self::Iec61966,
            12 => Self::Bt1361,
            13 => Self::Srgb,
            15 => Self::Bt2020TwelveBit,
            16 => Self::Pq,
            17 => Self::Smpte428,
            18 => Self::Hlg,
            other => Self::Unknown(other),
        }
    }

    /// Encode to an H.273 code point. Note: 6 and 14 decode to
    /// [`Self::Bt709`] and re-encode as 1 — they are the same curve.
    pub const fn code_point(self) -> u8 {
        match self {
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Gamma22 => 4,
            Self::Gamma28 => 5,
            Self::Smpte240 => 7,
            Self::Linear => 8,
            Self::Iec61966 => 11,
            Self::Bt1361 => 12,
            Self::Srgb => 13,
            Self::Bt2020TenBit => 14,
            Self::Bt2020TwelveBit => 15,
            Self::Pq => 16,
            Self::Smpte428 => 17,
            Self::Hlg => 18,
            Self::Unknown(v) => v,
        }
    }

    /// True for HDR transfer functions (PQ, HLG).
    pub const fn is_hdr(self) -> bool {
        matches!(self, Self::Pq | Self::Hlg)
    }
}

/// H.273 matrix coefficients code point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MatrixCoefficients {
    /// Identity / RGB (0).
    Identity,
    /// BT.709 (1).
    Bt709,
    /// Unspecified (2).
    Unspecified,
    /// FCC (4).
    Fcc,
    /// BT.601 625-line (5).
    Bt601Pal,
    /// BT.601 525-line (6).
    Bt601Ntsc,
    /// SMPTE 240 (7).
    Smpte240,
    /// YCgCo (8).
    YCgCo,
    /// BT.2020 non-constant luminance (9).
    Bt2020NonConstant,
    /// BT.2020 constant luminance (10).
    Bt2020Constant,
    /// SMPTE 2085 Y'D'zD'x (11).
    Smpte2085,
    /// ICTCP, BT.2100 (14).
    Ictcp,
    /// Any other code point, preserved.
    Unknown(u8),
}

impl MatrixCoefficients {
    /// Decode an H.273 code point.
    pub const fn from_code_point(v: u8) -> Self {
        match v {
            0 => Self::Identity,
            1 => Self::Bt709,
            2 => Self::Unspecified,
            4 => Self::Fcc,
            5 => Self::Bt601Pal,
            6 => Self::Bt601Ntsc,
            7 => Self::Smpte240,
            8 => Self::YCgCo,
            9 => Self::Bt2020NonConstant,
            10 => Self::Bt2020Constant,
            11 => Self::Smpte2085,
            14 => Self::Ictcp,
            other => Self::Unknown(other),
        }
    }

    /// Encode to an H.273 code point.
    pub const fn code_point(self) -> u8 {
        match self {
            Self::Identity => 0,
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Fcc => 4,
            Self::Bt601Pal => 5,
            Self::Bt601Ntsc => 6,
            Self::Smpte240 => 7,
            Self::YCgCo => 8,
            Self::Bt2020NonConstant => 9,
            Self::Bt2020Constant => 10,
            Self::Smpte2085 => 11,
            Self::Ictcp => 14,
            Self::Unknown(v) => v,
        }
    }

    /// `(Kr, Kb)` luma coefficients for the matrices the reference
    /// converter supports; `None` for identity/constant-luminance/
    /// exotic matrices, which must not be silently approximated.
    pub const fn kr_kb(self) -> Option<(f32, f32)> {
        match self {
            Self::Bt709 => Some((0.2126, 0.0722)),
            Self::Bt601Pal | Self::Bt601Ntsc => Some((0.299, 0.114)),
            Self::Bt2020NonConstant => Some((0.2627, 0.0593)),
            Self::Fcc => Some((0.30, 0.11)),
            Self::Smpte240 => Some((0.212, 0.087)),
            _ => None,
        }
    }
}

/// Sample range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorRange {
    /// Limited ("studio swing"): 16..=235 luma at 8-bit.
    Limited,
    /// Full ("PC swing"): 0..=255 at 8-bit.
    Full,
}

/// Chroma sample location for 4:2:0 (H.273 `chroma_loc_info`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChromaLocation {
    /// MPEG-2 / BT.709 default: horizontally co-sited, vertically centred (0).
    #[default]
    Left,
    /// Centred both ways, JPEG style (1).
    Center,
    /// Co-sited with top-left luma (2).
    TopLeft,
    /// Horizontally centred, vertically co-sited top (3).
    Top,
    /// Co-sited with bottom-left luma (4).
    BottomLeft,
    /// Horizontally centred, vertically co-sited bottom (5).
    Bottom,
}

/// The CICP tuple: primaries + transfer + matrix + range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cicp {
    /// Colour primaries.
    pub primaries: ColorPrimaries,
    /// Transfer function.
    pub transfer: TransferFunction,
    /// Matrix coefficients.
    pub matrix: MatrixCoefficients,
    /// Sample range.
    pub range: ColorRange,
}

impl Cicp {
    /// BT.709 SDR limited — the HD default.
    pub const BT709_LIMITED: Self = Self {
        primaries: ColorPrimaries::Bt709,
        transfer: TransferFunction::Bt709,
        matrix: MatrixCoefficients::Bt709,
        range: ColorRange::Limited,
    };

    /// BT.601 SDR limited — the SD default.
    pub const BT601_LIMITED: Self = Self {
        primaries: ColorPrimaries::Bt601Ntsc,
        transfer: TransferFunction::Bt709,
        matrix: MatrixCoefficients::Bt601Ntsc,
        range: ColorRange::Limited,
    };

    /// BT.2020 PQ limited — HDR10.
    pub const BT2020_PQ_LIMITED: Self = Self {
        primaries: ColorPrimaries::Bt2020,
        transfer: TransferFunction::Pq,
        matrix: MatrixCoefficients::Bt2020NonConstant,
        range: ColorRange::Limited,
    };

    /// BT.2020 HLG limited — broadcast HDR.
    pub const BT2020_HLG_LIMITED: Self = Self {
        primaries: ColorPrimaries::Bt2020,
        transfer: TransferFunction::Hlg,
        matrix: MatrixCoefficients::Bt2020NonConstant,
        range: ColorRange::Limited,
    };

    /// sRGB full-range identity — desktop RGB.
    pub const SRGB: Self = Self {
        primaries: ColorPrimaries::Bt709,
        transfer: TransferFunction::Srgb,
        matrix: MatrixCoefficients::Identity,
        range: ColorRange::Full,
    };

    /// Build from H.273 code points plus the full-range flag, as stored
    /// in Matroska `Colour` and codec VUI.
    pub const fn from_code_points(
        primaries: u8,
        transfer: u8,
        matrix: u8,
        full_range: bool,
    ) -> Self {
        Self {
            primaries: ColorPrimaries::from_code_point(primaries),
            transfer: TransferFunction::from_code_point(transfer),
            matrix: MatrixCoefficients::from_code_point(matrix),
            range: if full_range {
                ColorRange::Full
            } else {
                ColorRange::Limited
            },
        }
    }

    /// Encode to `(primaries, transfer, matrix, full_range)`.
    pub const fn to_code_points(self) -> (u8, u8, u8, bool) {
        (
            self.primaries.code_point(),
            self.transfer.code_point(),
            self.matrix.code_point(),
            matches!(self.range, ColorRange::Full),
        )
    }

    /// True when the transfer function is HDR (PQ/HLG).
    pub const fn is_hdr(self) -> bool {
        self.transfer.is_hdr()
    }

    /// Reject combinations that cannot describe a real frame, instead of
    /// letting them reach a converter that would guess.
    pub fn validate(self) -> Result<(), ColorError> {
        if self.matrix == MatrixCoefficients::Identity
            && self.range == ColorRange::Limited
            && self.transfer.is_hdr()
        {
            return Err(ColorError::IncoherentCicp(self));
        }
        if self.matrix == MatrixCoefficients::Ictcp && !self.transfer.is_hdr() {
            return Err(ColorError::IncoherentCicp(self));
        }
        Ok(())
    }
}

/// A CIE 1931 xy chromaticity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Chromaticity {
    /// x coordinate, 0..=1.
    pub x: f32,
    /// y coordinate, 0..=1.
    pub y: f32,
}

impl Chromaticity {
    /// Validate and build.
    pub fn new(x: f32, y: f32) -> Result<Self, ColorError> {
        if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
            return Err(ColorError::InvalidChromaticity { x, y });
        }
        Ok(Self { x, y })
    }

    /// Decode one ST 2086 / Matroska fixed-point coordinate
    /// (units of 0.00002).
    pub fn coordinate_from_st2086(v: u16) -> f32 {
        v as f32 * 0.00002
    }
}

/// ST 2086 mastering display metadata.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MasteringDisplay {
    /// R, G, B primary chromaticities.
    pub primaries: [Chromaticity; 3],
    /// White point chromaticity.
    pub white_point: Chromaticity,
    /// Maximum luminance in nits (cd/m²).
    pub max_luminance_nits: f32,
    /// Minimum luminance in nits.
    pub min_luminance_nits: f32,
}

impl MasteringDisplay {
    /// Validate luminance ordering and finiteness.
    pub fn validate(&self) -> Result<(), ColorError> {
        let ok = self.max_luminance_nits.is_finite()
            && self.min_luminance_nits.is_finite()
            && self.min_luminance_nits >= 0.0
            && self.max_luminance_nits >= self.min_luminance_nits;
        if ok {
            Ok(())
        } else {
            Err(ColorError::InvalidMasteringLuminance {
                max: self.max_luminance_nits,
                min: self.min_luminance_nits,
            })
        }
    }
}

/// CTA-861 content light levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentLightLevel {
    /// Maximum content light level, nits.
    pub max_cll_nits: u16,
    /// Maximum frame-average light level, nits.
    pub max_fall_nits: u16,
}

/// Static HDR metadata attached to a stream or frame.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HdrMetadata {
    /// Mastering display, when signalled.
    pub mastering: Option<MasteringDisplay>,
    /// Content light levels, when signalled.
    pub content_light: Option<ContentLightLevel>,
}

impl HdrMetadata {
    /// True when nothing is signalled.
    pub const fn is_empty(&self) -> bool {
        self.mastering.is_none() && self.content_light.is_none()
    }
}

/// Per-frame side data. Opaque payloads stay opaque: the contract moves
/// them, it does not interpret dynamic metadata it does not own.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SideData {
    /// Static HDR metadata update.
    HdrMetadata(HdrMetadata),
    /// Dynamic HDR metadata (e.g. HDR10+ / Dolby Vision RPU), opaque.
    DynamicHdrMetadata {
        /// Format tag, e.g. `"hdr10plus"`, `"dovi-rpu"`.
        kind: String,
        /// Payload bytes.
        data: Vec<u8>,
    },
    /// ICC profile for the frame's colour space.
    IccProfile(Vec<u8>),
    /// Film grain parameters (AV1-style), opaque to this crate.
    FilmGrain(Vec<u8>),
    /// Closed-caption payload (CEA-608/708), opaque.
    ClosedCaptions(Vec<u8>),
}

/// Everything known about a frame's colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorDescription {
    /// The CICP tuple.
    pub cicp: Cicp,
    /// Chroma siting.
    pub chroma_location: ChromaLocation,
    /// Static HDR metadata, if any.
    pub hdr: HdrMetadata,
}

impl ColorDescription {
    /// SDR BT.709 limited, the safe default for HD content.
    pub const BT709_SDR: Self = Self {
        cicp: Cicp::BT709_LIMITED,
        chroma_location: ChromaLocation::Left,
        hdr: HdrMetadata {
            mastering: None,
            content_light: None,
        },
    };

    /// Wrap a CICP tuple with defaults.
    pub const fn from_cicp(cicp: Cicp) -> Self {
        Self {
            cicp,
            chroma_location: ChromaLocation::Left,
            hdr: HdrMetadata {
                mastering: None,
                content_light: None,
            },
        }
    }

    /// True for HDR transfer functions.
    pub const fn is_hdr(&self) -> bool {
        self.cicp.is_hdr()
    }

    /// Validate the tuple and any HDR metadata.
    pub fn validate(&self) -> Result<(), ColorError> {
        self.cicp.validate()?;
        if let Some(m) = &self.hdr.mastering {
            m.validate()?;
        }
        Ok(())
    }
}

/// What the display/output path can actually show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayCapabilities {
    /// Widest primaries the display can reproduce.
    pub primaries: ColorPrimaries,
    /// Peak luminance in nits.
    pub peak_luminance_nits: u32,
    /// PQ (ST 2084) is accepted end-to-end.
    pub supports_pq: bool,
    /// HLG is accepted end-to-end.
    pub supports_hlg: bool,
}

impl DisplayCapabilities {
    /// A plain SDR BT.709 display at 100 nits.
    pub const SDR_BT709: Self = Self {
        primaries: ColorPrimaries::Bt709,
        peak_luminance_nits: 100,
        supports_pq: false,
        supports_hlg: false,
    };
}

/// The colour state frames will be presented in. Negotiated once per
/// stream/display change, then attached to every present request so the
/// presenter never re-derives it per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputColorState {
    /// SDR passthrough in the source CICP.
    Sdr {
        /// Output CICP.
        cicp: Cicp,
    },
    /// HDR passthrough: source transfer reaches the display.
    Hdr {
        /// Output CICP.
        cicp: Cicp,
        /// Display peak the presenter may map into, nits.
        peak_luminance_nits: u32,
    },
    /// Source must be tone-mapped (and gamut-mapped) to the target.
    ToneMapped {
        /// Source CICP.
        source: Cicp,
        /// Target CICP.
        target: Cicp,
    },
}

impl OutputColorState {
    /// Negotiate source colour against display capabilities.
    ///
    /// HDR passthrough requires the display to accept the transfer
    /// function; otherwise HDR is tone-mapped to BT.709 SDR rather than
    /// clipped. SDR passes through untouched.
    pub fn negotiate(source: &ColorDescription, display: &DisplayCapabilities) -> Self {
        match source.cicp.transfer {
            TransferFunction::Pq if display.supports_pq => Self::Hdr {
                cicp: source.cicp,
                peak_luminance_nits: display.peak_luminance_nits,
            },
            TransferFunction::Hlg if display.supports_hlg => Self::Hdr {
                cicp: source.cicp,
                peak_luminance_nits: display.peak_luminance_nits,
            },
            t if t.is_hdr() => Self::ToneMapped {
                source: source.cicp,
                target: Cicp::BT709_LIMITED,
            },
            _ => Self::Sdr { cicp: source.cicp },
        }
    }

    /// True when frames reach the display in HDR.
    pub const fn is_hdr(&self) -> bool {
        matches!(self, Self::Hdr { .. })
    }
}

/// Colour validation failures.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ColorError {
    /// The CICP tuple cannot describe a real frame.
    IncoherentCicp(Cicp),
    /// Chromaticity outside 0..=1.
    InvalidChromaticity {
        /// x coordinate.
        x: f32,
        /// y coordinate.
        y: f32,
    },
    /// Mastering luminance max < min, negative, or non-finite.
    InvalidMasteringLuminance {
        /// Maximum luminance, nits.
        max: f32,
        /// Minimum luminance, nits.
        min: f32,
    },
}

impl fmt::Display for ColorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncoherentCicp(c) => write!(f, "incoherent CICP tuple {c:?}"),
            Self::InvalidChromaticity { x, y } => {
                write!(f, "invalid chromaticity ({x}, {y})")
            }
            Self::InvalidMasteringLuminance { max, min } => {
                write!(f, "invalid mastering luminance max={max} min={min}")
            }
        }
    }
}

impl std::error::Error for ColorError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cicp_round_trip() {
        let c = Cicp::from_code_points(9, 16, 9, false);
        assert_eq!(c, Cicp::BT2020_PQ_LIMITED);
        assert_eq!(c.to_code_points(), (9, 16, 9, false));
        assert!(c.is_hdr());
        let unknown = Cicp::from_code_points(99, 98, 97, true);
        assert_eq!(unknown.to_code_points(), (99, 98, 97, true));
    }

    #[test]
    fn negotiate_hdr() {
        let src = ColorDescription::from_cicp(Cicp::BT2020_PQ_LIMITED);
        let sdr = DisplayCapabilities::SDR_BT709;
        assert!(matches!(
            OutputColorState::negotiate(&src, &sdr),
            OutputColorState::ToneMapped { .. }
        ));
        let hdr = DisplayCapabilities {
            primaries: ColorPrimaries::Bt2020,
            peak_luminance_nits: 1000,
            supports_pq: true,
            supports_hlg: false,
        };
        let out = OutputColorState::negotiate(&src, &hdr);
        assert!(out.is_hdr());
        let sdr_src = ColorDescription::BT709_SDR;
        assert!(matches!(
            OutputColorState::negotiate(&sdr_src, &hdr),
            OutputColorState::Sdr { .. }
        ));
    }

    #[test]
    fn validation_rejects_nonsense() {
        let bad = Cicp {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferFunction::Bt709,
            matrix: MatrixCoefficients::Ictcp,
            range: ColorRange::Limited,
        };
        assert!(bad.validate().is_err());
        assert!(Chromaticity::new(1.5, 0.3).is_err());
        assert!(Chromaticity::new(0.64, 0.33).is_ok());
    }
}
