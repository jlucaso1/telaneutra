//! Reference YUV -> RGB conversion.
//!
//! This is the correctness reference, not the fast path: float math,
//! nearest-neighbour chroma upsampling, explicit matrix/range handling
//! from the frame's CICP tuple. GPU/shader paths must match these
//! vectors within rounding. Matrices without known `(Kr, Kb)`
//! (identity, constant-luminance, ICTCP, unknown) are refused rather
//! than approximated.

use crate::color::{Cicp, ColorRange};
use crate::format::{FrameLayout, PixelFormat};
use crate::frame::FrameLease;
use std::fmt;

/// An RGBA8 image, row-major, no padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub data: Vec<u8>,
}

/// Convert one YUV sample triple to RGB8.
///
/// Samples are in the format's native depth (`bit_depth` 8 or 10);
/// range and matrix come from `cicp`. Returns `None` for matrices the
/// reference does not implement.
pub fn yuv_to_rgb8(y: u16, u: u16, v: u16, bit_depth: u8, cicp: Cicp) -> Option<[u8; 3]> {
    let (kr, kb) = cicp.matrix.kr_kb()?;
    let kg = 1.0 - kr - kb;
    let shift = bit_depth.saturating_sub(8) as u32;
    let max = ((1u32 << bit_depth) - 1) as f32;
    let (y_n, u_n, v_n) = match cicp.range {
        ColorRange::Limited => {
            let y_black = (16u32 << shift) as f32;
            let y_range = (219u32 << shift) as f32;
            let c_center = (128u32 << shift) as f32;
            let c_range = (224u32 << shift) as f32;
            (
                (y as f32 - y_black) / y_range,
                (u as f32 - c_center) / c_range,
                (v as f32 - c_center) / c_range,
            )
        }
        // Full range: luma over the whole code range, chroma centred
        // at 2^(depth-1) so neutral chroma is exact.
        ColorRange::Full => {
            let center = (1u32 << (bit_depth - 1)) as f32;
            (
                y as f32 / max,
                (u as f32 - center) / max,
                (v as f32 - center) / max,
            )
        }
    };
    let r = y_n + 2.0 * (1.0 - kr) * v_n;
    let b = y_n + 2.0 * (1.0 - kb) * u_n;
    let g = y_n - 2.0 * (1.0 - kb) * kb / kg * u_n - 2.0 * (1.0 - kr) * kr / kg * v_n;
    Some([to_u8(r), to_u8(g), to_u8(b)])
}

fn to_u8(v: f32) -> u8 {
    (v * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Convert a clear frame lease (any lifecycle state) to RGBA8.
/// Protected frames are refused: they have no CPU pixels to convert.
pub fn frame_to_rgba<S>(frame: &FrameLease<S>) -> Result<RgbaImage, ConvertError> {
    let data = frame.cpu_data().ok_or(ConvertError::ProtectedFrame)?;
    planes_to_rgba(frame.layout(), data, frame.color().cicp)
}

/// Convert raw planes laid out per `layout` to RGBA8.
pub fn planes_to_rgba(
    layout: FrameLayout,
    data: &[u8],
    cicp: Cicp,
) -> Result<RgbaImage, ConvertError> {
    if cicp.matrix.kr_kb().is_none() {
        return Err(ConvertError::UnsupportedMatrix(cicp.matrix));
    }
    if data.len() < layout.total_len() {
        return Err(ConvertError::ShortBuffer {
            needed: layout.total_len(),
            got: data.len(),
        });
    }
    let dims = layout.dimensions();
    let (w, h) = (dims.width(), dims.height());
    let format = layout.format();
    let bit_depth = format.bit_depth();
    let mut out = vec![0u8; w as usize * h as usize * 4];

    let sample = |plane: usize, x: u32, y: u32| -> u16 {
        // Bounds are guaranteed by the layout check above; indexing is
        // still done through `get` so this can never panic.
        let Some(p) = layout.plane(plane) else {
            return 0;
        };
        let bps = format.bytes_per_sample();
        let offset = p.offset + y as usize * p.stride + x as usize * bps;
        match bps {
            1 => data.get(offset).copied().unwrap_or(0) as u16,
            _ => {
                let lo = data.get(offset).copied().unwrap_or(0) as u16;
                let hi = data.get(offset + 1).copied().unwrap_or(0) as u16;
                // P010: 10 bits in the high bits of the u16.
                ((hi << 8) | lo) >> 6
            }
        }
    };

    for y in 0..h {
        let cy = (y / 2).min(dims.chroma_height() - 1);
        for x in 0..w {
            let cx = (x / 2).min(dims.chroma_width() - 1);
            let luma = sample(0, x, y);
            let (u, v) = match format {
                PixelFormat::Nv12 | PixelFormat::P010 => {
                    (sample(1, cx * 2, cy), sample(1, cx * 2 + 1, cy))
                }
                PixelFormat::I420 => (sample(1, cx, cy), sample(2, cx, cy)),
            };
            let rgb = yuv_to_rgb8(luma, u, v, bit_depth, cicp).unwrap_or([0, 0, 0]);
            let i = (y as usize * w as usize + x as usize) * 4;
            out[i] = rgb[0];
            out[i + 1] = rgb[1];
            out[i + 2] = rgb[2];
            out[i + 3] = 255;
        }
    }
    Ok(RgbaImage {
        width: w,
        height: h,
        data: out,
    })
}

/// Conversion failures.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConvertError {
    /// Protected frames cannot be converted on CPU.
    ProtectedFrame,
    /// The matrix has no reference implementation here.
    UnsupportedMatrix(crate::color::MatrixCoefficients),
    /// The plane buffer is smaller than the layout requires.
    ShortBuffer {
        /// Bytes required.
        needed: usize,
        /// Bytes provided.
        got: usize,
    },
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProtectedFrame => write!(f, "protected frame has no CPU pixels"),
            Self::UnsupportedMatrix(m) => write!(f, "unsupported matrix {m:?}"),
            Self::ShortBuffer { needed, got } => {
                write!(f, "plane buffer too short: need {needed}, got {got}")
            }
        }
    }
}

impl std::error::Error for ConvertError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorDescription;
    use crate::format::Dimensions;
    use crate::frame::{FrameDescriptor, FramePool, ProtectedHandle, ProtectionKind, StorageKind};
    use crate::time::Timestamp;

    /// Known vectors. BT.601 limited primaries are the classic
    /// studio-swing encodings; BT.709 red/green/blue likewise.
    #[test]
    fn reference_vectors() {
        let bt601 = Cicp::BT601_LIMITED;
        assert_eq!(yuv_to_rgb8(16, 128, 128, 8, bt601), Some([0, 0, 0]));
        assert_eq!(yuv_to_rgb8(235, 128, 128, 8, bt601), Some([255, 255, 255]));
        assert_eq!(yuv_to_rgb8(81, 90, 240, 8, bt601), Some([254, 0, 0]));
        assert_eq!(yuv_to_rgb8(145, 54, 34, 8, bt601), Some([0, 255, 1]));
        assert_eq!(yuv_to_rgb8(41, 240, 110, 8, bt601), Some([0, 0, 255]));
        assert_eq!(yuv_to_rgb8(128, 128, 128, 8, bt601), Some([130, 130, 130]));

        let bt709 = Cicp::BT709_LIMITED;
        assert_eq!(yuv_to_rgb8(63, 102, 240, 8, bt709), Some([255, 1, 0]));
        assert_eq!(yuv_to_rgb8(16, 128, 128, 8, bt709), Some([0, 0, 0]));
        assert_eq!(yuv_to_rgb8(235, 128, 128, 8, bt709), Some([255, 255, 255]));

        // Same code values, different matrix: must differ. This is why
        // the CICP tuple travels with the frame.
        assert_ne!(
            yuv_to_rgb8(81, 90, 240, 8, bt601),
            yuv_to_rgb8(81, 90, 240, 8, bt709)
        );

        // Full range.
        let full = Cicp {
            range: ColorRange::Full,
            ..Cicp::BT709_LIMITED
        };
        assert_eq!(yuv_to_rgb8(0, 128, 128, 8, full), Some([0, 0, 0]));
        assert_eq!(yuv_to_rgb8(255, 128, 128, 8, full), Some([255, 255, 255]));

        // 10-bit PQ-range code values through the BT.2020 matrix.
        let bt2020 = Cicp::BT2020_PQ_LIMITED;
        assert_eq!(yuv_to_rgb8(64, 512, 512, 10, bt2020), Some([0, 0, 0]));
        assert_eq!(
            yuv_to_rgb8(940, 512, 512, 10, bt2020),
            Some([255, 255, 255])
        );

        // Identity matrix is refused, not approximated.
        assert_eq!(yuv_to_rgb8(10, 20, 30, 8, Cicp::SRGB), None);
    }

    fn solid_frame(
        format: PixelFormat,
        w: u32,
        h: u32,
        fill: impl Fn(&mut [u8], FrameLayout),
    ) -> (FramePool, crate::frame::FrameLease<crate::frame::Acquired>) {
        let pool = FramePool::new(2);
        let layout =
            FrameLayout::compute(format, Dimensions::new(w, h).expect("dims"), 1).expect("layout");
        let desc = FrameDescriptor::clear(layout, Timestamp::ZERO, ColorDescription::BT709_SDR);
        let mut frame = pool.acquire(desc).expect("acquire");
        let data = frame.cpu_data_mut().expect("clear");
        fill(data, layout);
        (pool, frame)
    }

    #[test]
    fn nv12_solid_red() {
        // BT.709 limited red: Y=63, U=102, V=240.
        let (_pool, frame) = solid_frame(PixelFormat::Nv12, 4, 4, |data, layout| {
            let y = layout.plane(0).expect("y");
            data[y.offset..y.offset + y.len].fill(63);
            let uv = layout.plane(1).expect("uv");
            for i in 0..uv.len {
                data[uv.offset + i] = if i % 2 == 0 { 102 } else { 240 };
            }
        });
        let img = frame_to_rgba(&frame).expect("convert");
        assert_eq!((img.width, img.height), (4, 4));
        for px in img.data.as_chunks::<4>().0 {
            assert_eq!(px, &[255, 1, 0, 255]);
        }
    }

    #[test]
    fn i420_and_p010_white() {
        let (_p, frame) = solid_frame(PixelFormat::I420, 2, 2, |data, layout| {
            let y = layout.plane(0).expect("y");
            data[y.offset..y.offset + y.len].fill(235);
            for plane in [1, 2] {
                let p = layout.plane(plane).expect("chroma");
                data[p.offset..p.offset + p.len].fill(128);
            }
        });
        let img = frame_to_rgba(&frame).expect("convert");
        assert!(
            img.data
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px == &[255, 255, 255, 255])
        );

        // P010 white: Y=940<<6, UV=512<<6, little-endian u16.
        let (_p, frame) = solid_frame(PixelFormat::P010, 2, 2, |data, layout| {
            let y = layout.plane(0).expect("y");
            for i in (0..y.len).step_by(2) {
                data[y.offset + i..y.offset + i + 2].copy_from_slice(&(940u16 << 6).to_le_bytes());
            }
            let uv = layout.plane(1).expect("uv");
            for i in (0..uv.len).step_by(2) {
                data[uv.offset + i..uv.offset + i + 2]
                    .copy_from_slice(&(512u16 << 6).to_le_bytes());
            }
        });
        let img = frame_to_rgba(&frame).expect("convert");
        assert!(
            img.data
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px == &[255, 255, 255, 255])
        );
    }

    #[test]
    fn protected_and_short_buffer_refused() {
        let pool = FramePool::new(1);
        let layout =
            FrameLayout::compute(PixelFormat::Nv12, Dimensions::new(4, 4).expect("dims"), 1)
                .expect("layout");
        let mut desc = FrameDescriptor::clear(layout, Timestamp::ZERO, ColorDescription::BT709_SDR);
        desc.storage = StorageKind::Protected {
            handle: ProtectedHandle(1),
            kind: ProtectionKind::SecureDecoder,
        };
        let frame = pool.acquire(desc).expect("acquire");
        assert_eq!(frame_to_rgba(&frame), Err(ConvertError::ProtectedFrame));
        assert!(matches!(
            planes_to_rgba(layout, &[0u8; 4], Cicp::BT709_LIMITED),
            Err(ConvertError::ShortBuffer { .. })
        ));
    }
}
