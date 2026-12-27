//! YUV -> RGB conversion.
//!
//! [`yuv_to_rgb8`] is the float correctness reference;
//! [`planes_to_rgba_into`] is the fixed-point production path and
//! matches it within 1 LSB. Nearest-neighbour chroma upsampling,
//! explicit matrix/range handling from the frame's CICP tuple.
//! Matrices without known `(Kr, Kb)` (identity, constant-luminance,
//! ICTCP, unknown) are refused rather than approximated.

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
/// Protected and GPU-surface frames are refused typed: they have
/// no CPU pixels to convert (GPU frames belong on the zero-copy
/// import path, see [`crate::gpu`]).
pub fn frame_to_rgba<S>(frame: &FrameLease<S>) -> Result<RgbaImage, ConvertError> {
    let data = frame.cpu_data().ok_or(if frame.is_gpu() {
        ConvertError::GpuSurfaceFrame
    } else {
        ConvertError::ProtectedFrame
    })?;
    planes_to_rgba(frame.layout(), data, frame.color().cicp)
}

/// Convert raw planes laid out per `layout` to RGBA8.
pub fn planes_to_rgba(
    layout: FrameLayout,
    data: &[u8],
    cicp: Cicp,
) -> Result<RgbaImage, ConvertError> {
    let mut out = Vec::new();
    let (width, height) = planes_to_rgba_into(layout, data, cicp, &mut out)?;
    Ok(RgbaImage {
        width,
        height,
        data: out,
    })
}

/// Convert into a caller-owned buffer, reusing its capacity: the
/// per-frame path recycles one buffer instead of allocating (and
/// zeroing) `width * height * 4` bytes per frame. Returns
/// `(width, height)`; `out` holds exactly `width * height * 4`
/// bytes on success and is untouched on error.
pub fn planes_to_rgba_into(
    layout: FrameLayout,
    data: &[u8],
    cicp: Cicp,
    out_buf: &mut Vec<u8>,
) -> Result<(u32, u32), ConvertError> {
    let Some(coeff) = Coeff::new(cicp, layout.format().bit_depth()) else {
        return Err(ConvertError::UnsupportedMatrix(cicp.matrix));
    };
    if data.len() < layout.total_len() {
        return Err(ConvertError::ShortBuffer {
            needed: layout.total_len(),
            got: data.len(),
        });
    }
    let dims = layout.dimensions();
    let (w, h) = (dims.width() as usize, dims.height() as usize);
    // Resize only on geometry change: a recycled same-size buffer
    // is fully overwritten below, so zeroing it would be pure waste.
    if out_buf.len() != w * h * 4 {
        out_buf.resize(w * h * 4, 0);
    }
    let out: &mut [u8] = out_buf;
    let plane = |index: usize| layout.plane(index).expect("format plane");
    let (yp, cp) = (plane(0), plane(1));
    let chroma_row = |y: usize| {
        let cy = (y / 2).min(dims.chroma_height() as usize - 1);
        cp.offset + cy * cp.stride
    };
    match layout.format() {
        PixelFormat::Nv12 => {
            for y in 0..h {
                let y_row = &data[yp.offset + y * yp.stride..][..w];
                let uv_row = &data[chroma_row(y)..][..dims.chroma_width() as usize * 2];
                let out_row = &mut out[y * w * 4..(y + 1) * w * 4];
                write_nv12_row(&coeff, y_row, uv_row, out_row);
            }
        }
        PixelFormat::I420 => {
            let vp = plane(2);
            for y in 0..h {
                let cy = (y / 2).min(dims.chroma_height() as usize - 1);
                let y_row = &data[yp.offset + y * yp.stride..][..w];
                let cw = dims.chroma_width() as usize;
                let u_row = &data[cp.offset + cy * cp.stride..][..cw];
                let v_row = &data[vp.offset + cy * vp.stride..][..cw];
                let out_row = &mut out[y * w * 4..(y + 1) * w * 4];
                write_pairs8(
                    &coeff,
                    y_row,
                    u_row.iter().zip(v_row).map(|(&u, &v)| [u, v]),
                    out_row,
                );
            }
        }
        PixelFormat::P010 => {
            for y in 0..h {
                let y_row = &data[yp.offset + y * yp.stride..][..w * 2];
                let uv_row = &data[chroma_row(y)..][..dims.chroma_width() as usize * 4];
                let out_row = &mut out[y * w * 4..(y + 1) * w * 4];
                write_pairs10(&coeff, y_row, uv_row, out_row);
            }
        }
    }
    Ok((dims.width(), dims.height()))
}

/// Convert downscaling to fit `max_dims` (never upscaling): the
/// shell only ever displays the frame inside its window, so
/// converting a 4K source at full size to show it in a 1080p
/// window pays 4x the CPU, copy and upload for pixels nobody
/// sees. Integer 2x2 box luma, nearest chroma; a source that
/// already fits takes the exact full-size path.
pub fn planes_to_rgba_fit_into(
    layout: FrameLayout,
    data: &[u8],
    cicp: Cicp,
    max_dims: [u32; 2],
    out_buf: &mut Vec<u8>,
) -> Result<(u32, u32), ConvertError> {
    let dims = layout.dimensions();
    let (sw, sh) = (dims.width(), dims.height());
    if max_dims[0] == 0 || max_dims[1] == 0 || (sw <= max_dims[0] && sh <= max_dims[1]) {
        return planes_to_rgba_into(layout, data, cicp, out_buf);
    }
    let scale =
        (f64::from(max_dims[0]) / f64::from(sw)).min(f64::from(max_dims[1]) / f64::from(sh));
    let ow = ((f64::from(sw) * scale).floor() as u32).max(1);
    let oh = ((f64::from(sh) * scale).floor() as u32).max(1);
    let Some(coeff) = Coeff::new(cicp, layout.format().bit_depth()) else {
        return Err(ConvertError::UnsupportedMatrix(cicp.matrix));
    };
    if data.len() < layout.total_len() {
        return Err(ConvertError::ShortBuffer {
            needed: layout.total_len(),
            got: data.len(),
        });
    }
    if out_buf.len() != ow as usize * oh as usize * 4 {
        out_buf.resize(ow as usize * oh as usize * 4, 0);
    }
    let plane = |index: usize| layout.plane(index).expect("format plane");
    let (yp, cp) = (plane(0), plane(1));
    let (sw, sh, ow, oh) = (sw as usize, sh as usize, ow as usize, oh as usize);
    // Integer 2x2 box for luma (exact at 4K -> 1080p, the common
    // case) and nearest chroma (already half resolution), with
    // fixed-point source coordinates stepped incrementally. A
    // float bilinear version measured 4.6x slower than the
    // full-size convert it was meant to beat.
    let x_step = ((sw as u64) << 16) / ow as u64;
    let y_step = ((sh as u64) << 16) / oh as u64;
    macro_rules! run {
        ($luma:expr, $chroma:expr) => {{
            let luma = $luma;
            let chroma = $chroma;
            let mut y_fixed = y_step / 2;
            for oy in 0..oh {
                let sy = ((y_fixed >> 16) as usize).min(sh - 1);
                y_fixed += y_step;
                let sy1 = (sy + 1).min(sh - 1);
                let cy = (sy / 2).min(dims.chroma_height() as usize - 1);
                let mut x_fixed = x_step / 2;
                for ox in 0..ow {
                    let sx = ((x_fixed >> 16) as usize).min(sw - 1);
                    x_fixed += x_step;
                    let sx1 = (sx + 1).min(sw - 1);
                    let y =
                        (luma(sy, sx) + luma(sy, sx1) + luma(sy1, sx) + luma(sy1, sx1) + 2) >> 2;
                    let (u, v) = chroma(cy, sx / 2);
                    let at = (oy * ow + ox) * 4;
                    coeff.pixel(&mut out_buf[at..at + 4], y, coeff.chroma(u, v));
                }
            }
        }};
    }
    match layout.format() {
        PixelFormat::Nv12 => run!(
            |y: usize, x: usize| i32::from(data[yp.offset + y * yp.stride + x]),
            |y: usize, x: usize| {
                let at = cp.offset + y * cp.stride + x * 2;
                (i32::from(data[at]), i32::from(data[at + 1]))
            }
        ),
        PixelFormat::I420 => {
            let vp = plane(2);
            run!(
                |y: usize, x: usize| i32::from(data[yp.offset + y * yp.stride + x]),
                |y: usize, x: usize| {
                    (
                        i32::from(data[cp.offset + y * cp.stride + x]),
                        i32::from(data[vp.offset + y * vp.stride + x]),
                    )
                }
            )
        }
        PixelFormat::P010 => run!(
            |y: usize, x: usize| {
                let at = yp.offset + y * yp.stride + x * 2;
                i32::from(u16::from_le_bytes([data[at], data[at + 1]]) >> 6)
            },
            |y: usize, x: usize| {
                let at = cp.offset + y * cp.stride + x * 4;
                let sample = |b: &[u8]| i32::from(u16::from_le_bytes([b[0], b[1]]) >> 6);
                (sample(&data[at..at + 2]), sample(&data[at + 2..at + 4]))
            }
        ),
    }
    Ok((ow as u32, oh as u32))
}

/// Fixed-point (16 fractional bits) form of [`yuv_to_rgb8`]'s affine
/// map, derived once per frame instead of per pixel: the reference
/// recomputes matrix coefficients and three float divisions per
/// pixel, which capped conversion near 3 fps at 1080p. Results match
/// the reference within 1 LSB (pinned by test).
struct Coeff {
    cy: i32,
    crv: i32,
    cgu: i32,
    cgv: i32,
    cbu: i32,
    dr: i32,
    dg: i32,
    db: i32,
}

impl Coeff {
    fn new(cicp: Cicp, bit_depth: u8) -> Option<Self> {
        let (kr, kb) = cicp.matrix.kr_kb()?;
        let kg = 1.0 - kr - kb;
        let shift = bit_depth.saturating_sub(8) as u32;
        let (y_off, y_den, c_off, c_den) = match cicp.range {
            ColorRange::Limited => (
                (16u32 << shift) as f32,
                (219u32 << shift) as f32,
                (128u32 << shift) as f32,
                (224u32 << shift) as f32,
            ),
            ColorRange::Full => {
                let max = ((1u32 << bit_depth) - 1) as f32;
                (0.0, max, (1u32 << (bit_depth - 1)) as f32, max)
            }
        };
        let ay = 255.0 / y_den;
        let ac = 255.0 / c_den;
        let (rv, gu, gv, bu) = (
            2.0 * (1.0 - kr) * ac,
            -2.0 * (1.0 - kb) * kb / kg * ac,
            -2.0 * (1.0 - kr) * kr / kg * ac,
            2.0 * (1.0 - kb) * ac,
        );
        let fix = |c: f32| (c * 65536.0).round() as i32;
        // Constant term plus the 0.5 rounding the reference applies.
        let konst = |c: f32| ((-ay * y_off + c) * 65536.0).round() as i32 + 32768;
        Some(Self {
            cy: fix(ay),
            crv: fix(rv),
            cgu: fix(gu),
            cgv: fix(gv),
            cbu: fix(bu),
            dr: konst(-rv * c_off),
            dg: konst(-(gu + gv) * c_off),
            db: konst(-bu * c_off),
        })
    }

    /// Chroma contributions shared by a horizontal pixel pair.
    fn chroma(&self, u: i32, v: i32) -> (i32, i32, i32) {
        (
            self.crv * v + self.dr,
            self.cgu * u + self.cgv * v + self.dg,
            self.cbu * u + self.db,
        )
    }

    /// Eight pixels at once (portable SIMD): the scalar loop is
    /// the 4K present bottleneck (CPU saturated converting P010
    /// at full size). Same fixed-point math, bit-identical output.
    fn pixels8(
        &self,
        out: &mut [u8],
        y: std::simd::Simd<i32, 8>,
        u: std::simd::Simd<i32, 8>,
        v: std::simd::Simd<i32, 8>,
    ) {
        use std::simd::Simd;
        use std::simd::cmp::SimdOrd;
        use std::simd::num::SimdInt;
        let base = Simd::splat(self.cy) * y;
        let r = ((base + Simd::splat(self.crv) * v + Simd::splat(self.dr)) >> Simd::splat(16))
            .simd_clamp(Simd::splat(0), Simd::splat(255))
            .cast::<u8>()
            .to_array();
        let g =
            ((base + Simd::splat(self.cgu) * u + Simd::splat(self.cgv) * v + Simd::splat(self.dg))
                >> Simd::splat(16))
            .simd_clamp(Simd::splat(0), Simd::splat(255))
            .cast::<u8>()
            .to_array();
        let b = ((base + Simd::splat(self.cbu) * u + Simd::splat(self.db)) >> Simd::splat(16))
            .simd_clamp(Simd::splat(0), Simd::splat(255))
            .cast::<u8>()
            .to_array();
        for i in 0..8 {
            out[i * 4] = r[i];
            out[i * 4 + 1] = g[i];
            out[i * 4 + 2] = b[i];
            out[i * 4 + 3] = 255;
        }
    }

    fn pixel(&self, out: &mut [u8], y: i32, chroma: (i32, i32, i32)) {
        let base = self.cy * y;
        out[0] = ((base + chroma.0) >> 16).clamp(0, 255) as u8;
        out[1] = ((base + chroma.1) >> 16).clamp(0, 255) as u8;
        out[2] = ((base + chroma.2) >> 16).clamp(0, 255) as u8;
        out[3] = 255;
    }
}

/// One 8-bit row: luma pairs share one chroma sample (4:2:0).
fn write_pairs8(
    coeff: &Coeff,
    y_row: &[u8],
    uv_pairs: impl Iterator<Item = impl AsRef<[u8]>>,
    out_row: &mut [u8],
) {
    let (out_px, _) = out_row.as_chunks_mut::<4>();
    let mut out_px = out_px.iter_mut();
    let (y_pairs, y_rest) = y_row.as_chunks::<2>();
    let mut uv_pairs = uv_pairs;
    for pair in y_pairs {
        let uv = uv_pairs.next().expect("chroma pair");
        let uv = uv.as_ref();
        let chroma = coeff.chroma(i32::from(uv[0]), i32::from(uv[1]));
        coeff.pixel(out_px.next().expect("out row"), i32::from(pair[0]), chroma);
        coeff.pixel(out_px.next().expect("out row"), i32::from(pair[1]), chroma);
    }
    // Odd width: the last pixel takes the last chroma.
    if let Some(&last) = y_rest.first() {
        let uv = uv_pairs.next().expect("chroma pair");
        let uv = uv.as_ref();
        let chroma = coeff.chroma(i32::from(uv[0]), i32::from(uv[1]));
        coeff.pixel(out_px.next().expect("out row"), i32::from(last), chroma);
    }
}

/// One NV12 row, eight pixels per SIMD batch, scalar tail.
fn write_nv12_row(coeff: &Coeff, y_row: &[u8], uv_row: &[u8], out_row: &mut [u8]) {
    use std::simd::Simd;
    use std::simd::num::SimdUint;
    let batches = y_row.len() / 8;
    for batch in 0..batches {
        let y = Simd::<u8, 8>::from_slice(&y_row[batch * 8..]).cast::<i32>();
        let uv = &uv_row[batch * 8..batch * 8 + 8];
        let u = Simd::from_array([
            i32::from(uv[0]),
            i32::from(uv[0]),
            i32::from(uv[2]),
            i32::from(uv[2]),
            i32::from(uv[4]),
            i32::from(uv[4]),
            i32::from(uv[6]),
            i32::from(uv[6]),
        ]);
        let v = Simd::from_array([
            i32::from(uv[1]),
            i32::from(uv[1]),
            i32::from(uv[3]),
            i32::from(uv[3]),
            i32::from(uv[5]),
            i32::from(uv[5]),
            i32::from(uv[7]),
            i32::from(uv[7]),
        ]);
        coeff.pixels8(&mut out_row[batch * 32..batch * 32 + 32], y, u, v);
    }
    let done = batches * 8;
    if done < y_row.len() {
        write_pairs8(
            coeff,
            &y_row[done..],
            uv_row[done..].as_chunks::<2>().0.iter(),
            &mut out_row[done * 4..],
        );
    }
}

/// One P010 row: samples are 10 bits in the high bits of LE u16s.
fn write_pairs10(coeff: &Coeff, y_row: &[u8], uv_row: &[u8], out_row: &mut [u8]) {
    use std::simd::Simd;
    let sample = |bytes: &[u8]| i32::from(u16::from_le_bytes([bytes[0], bytes[1]]) >> 6);
    // Eight pixels per SIMD batch; the scalar path below handles
    // the tail (and odd widths).
    let pixels = y_row.len() / 2;
    let batches = pixels / 8;
    for batch in 0..batches {
        let yb = &y_row[batch * 16..batch * 16 + 16];
        let mut y = [0i32; 8];
        for (i, slot) in y.iter_mut().enumerate() {
            *slot = sample(&yb[i * 2..i * 2 + 2]);
        }
        let uv = &uv_row[batch * 16..batch * 16 + 16];
        let mut u = [0i32; 8];
        let mut v = [0i32; 8];
        for pair in 0..4 {
            let (uu, vv) = (
                sample(&uv[pair * 4..pair * 4 + 2]),
                sample(&uv[pair * 4 + 2..pair * 4 + 4]),
            );
            u[pair * 2] = uu;
            u[pair * 2 + 1] = uu;
            v[pair * 2] = vv;
            v[pair * 2 + 1] = vv;
        }
        coeff.pixels8(
            &mut out_row[batch * 32..batch * 32 + 32],
            Simd::from_array(y),
            Simd::from_array(u),
            Simd::from_array(v),
        );
    }
    let done = batches * 8;
    if done >= pixels {
        return;
    }
    let (y_row, uv_row, out_row) = (
        &y_row[done * 2..],
        &uv_row[done * 2..],
        &mut out_row[done * 4..],
    );
    let (out_px, _) = out_row.as_chunks_mut::<4>();
    let mut out_px = out_px.iter_mut();
    let (y_pairs, y_rest) = y_row.as_chunks::<4>();
    let mut uv_pairs = uv_row.as_chunks::<4>().0.iter();
    for pair in y_pairs {
        let uv = uv_pairs.next().expect("chroma pair");
        let chroma = coeff.chroma(sample(&uv[0..2]), sample(&uv[2..4]));
        coeff.pixel(out_px.next().expect("out row"), sample(&pair[0..2]), chroma);
        coeff.pixel(out_px.next().expect("out row"), sample(&pair[2..4]), chroma);
    }
    if y_rest.len() >= 2 {
        let uv = uv_pairs.next().expect("chroma pair");
        let chroma = coeff.chroma(sample(&uv[0..2]), sample(&uv[2..4]));
        coeff.pixel(
            out_px.next().expect("out row"),
            sample(&y_rest[0..2]),
            chroma,
        );
    }
}

/// Conversion failures.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConvertError {
    /// Protected frames cannot be converted on CPU.
    ProtectedFrame,
    /// GPU-surface frames cannot be converted on CPU; present
    /// them through the import path or download explicitly.
    GpuSurfaceFrame,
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
            Self::GpuSurfaceFrame => write!(f, "GPU surface frame has no CPU pixels"),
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
    fn fast_path_matches_reference_within_one_lsb_and_reuses_buffer() {
        // Odd width/height exercise the chroma tail in every format.
        for format in [PixelFormat::Nv12, PixelFormat::I420, PixelFormat::P010] {
            let layout = FrameLayout::compute(format, Dimensions::new(65, 33).expect("dims"), 1)
                .expect("layout");
            let mut data = vec![0u8; layout.total_len()];
            for (i, byte) in data.iter_mut().enumerate() {
                *byte = ((i * 37 + 11) % 251) as u8;
            }
            let mut out = Vec::with_capacity(1 << 20);
            let capacity = out.capacity();
            for cicp in [
                Cicp::BT709_LIMITED,
                Cicp::BT601_LIMITED,
                Cicp::BT2020_PQ_LIMITED,
                Cicp {
                    range: ColorRange::Full,
                    ..Cicp::BT709_LIMITED
                },
            ] {
                let (w, h) = planes_to_rgba_into(layout, &data, cicp, &mut out).expect("convert");
                assert_eq!((w, h), (65, 33));
                assert_eq!(out.len(), 65 * 33 * 4);
                assert_eq!(out.capacity(), capacity, "buffer must be reused");
                // Compare against the float reference per pixel.
                let sample = |plane: usize, x: usize, y: usize| -> u16 {
                    let p = layout.plane(plane).expect("plane");
                    let bps = format.bytes_per_sample();
                    let offset = p.offset + y * p.stride + x * bps;
                    match bps {
                        1 => u16::from(data[offset]),
                        _ => u16::from_le_bytes([data[offset], data[offset + 1]]) >> 6,
                    }
                };
                for y in 0..33usize {
                    for x in 0..65usize {
                        let (cx, cy) = ((x / 2).min(32), (y / 2).min(16));
                        let (u, v) = match format {
                            PixelFormat::Nv12 | PixelFormat::P010 => {
                                (sample(1, cx * 2, cy), sample(1, cx * 2 + 1, cy))
                            }
                            PixelFormat::I420 => (sample(1, cx, cy), sample(2, cx, cy)),
                        };
                        let want = yuv_to_rgb8(sample(0, x, y), u, v, format.bit_depth(), cicp)
                            .expect("matrix");
                        let got = &out[(y * 65 + x) * 4..][..4];
                        for channel in 0..3 {
                            assert!(
                                got[channel].abs_diff(want[channel]) <= 1,
                                "{format:?} ({x},{y}) ch{channel}: {} vs {}",
                                got[channel],
                                want[channel]
                            );
                        }
                        assert_eq!(got[3], 255);
                    }
                }
            }
            // Error leaves the recycled buffer untouched.
            let before = out.clone();
            assert!(planes_to_rgba_into(layout, &[0u8; 4], Cicp::BT709_LIMITED, &mut out).is_err());
            assert_eq!(out, before);
        }
    }

    /// Manual bench: `forge test --release -p telaneutra-video
    /// bench_convert -- --ignored --nocapture`.
    #[test]
    #[ignore = "manual bench"]
    fn bench_convert_1080p() {
        let layout = FrameLayout::compute(
            PixelFormat::Nv12,
            Dimensions::new(1920, 1080).expect("dims"),
            1,
        )
        .expect("layout");
        let mut data = vec![0u8; layout.total_len()];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        let mut out = Vec::new();
        let start = std::time::Instant::now();
        let frames = 30;
        let mut checksum = 0u64;
        for _ in 0..frames {
            planes_to_rgba_into(layout, &data, Cicp::BT709_LIMITED, &mut out).expect("convert");
            checksum = checksum.wrapping_add(u64::from(out[12345]));
        }
        let per_frame = start.elapsed() / frames;
        println!("convert 1080p NV12: {per_frame:?}/frame checksum={checksum}");
    }

    #[test]
    fn fit_downscale_keeps_solid_color_and_aspect() {
        let (_pool, frame) = solid_frame(PixelFormat::Nv12, 3840, 2160, |data, layout| {
            let y = layout.plane(0).expect("y");
            data[y.offset..y.offset + y.len].fill(63);
            let uv = layout.plane(1).expect("uv");
            for i in 0..uv.len {
                data[uv.offset + i] = if i % 2 == 0 { 102 } else { 240 };
            }
        });
        let layout = frame.layout();
        let data = frame.cpu_data().expect("clear");
        let mut out = Vec::new();
        let dims =
            planes_to_rgba_fit_into(layout, data, Cicp::BT709_LIMITED, [1920, 1080], &mut out)
                .expect("fit");
        assert_eq!(dims, (1920, 1080));
        assert_eq!(out.len(), 1920 * 1080 * 4);
        for px in out.as_chunks::<4>().0 {
            assert_eq!(px, &[255, 1, 0, 255]);
        }
        // Fits already: exact full-size path, no resampling.
        let dims =
            planes_to_rgba_fit_into(layout, data, Cicp::BT709_LIMITED, [3840, 2160], &mut out)
                .expect("full");
        assert_eq!(dims, (3840, 2160));
    }

    /// Manual bench: `forge test --release -p telaneutra-video
    /// bench_convert_4k -- --ignored --nocapture`.
    #[test]
    #[ignore = "manual bench"]
    fn bench_convert_4k_p010_full_vs_fit() {
        let layout = FrameLayout::compute(
            PixelFormat::P010,
            Dimensions::new(3840, 2160).expect("dims"),
            1,
        )
        .expect("layout");
        let mut data = vec![0u8; layout.total_len()];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        // Interleaved A/B: shared-VM load drift hits both arms.
        let mut out = Vec::new();
        let frames = 15;
        let (mut full, mut fit) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        let mut checksum = 0u64;
        for _ in 0..frames {
            let start = std::time::Instant::now();
            planes_to_rgba_fit_into(layout, &data, Cicp::BT709_LIMITED, [3840, 2160], &mut out)
                .expect("full");
            full += start.elapsed();
            checksum = checksum.wrapping_add(u64::from(out[12345]));
            let start = std::time::Instant::now();
            planes_to_rgba_fit_into(layout, &data, Cicp::BT709_LIMITED, [1920, 1080], &mut out)
                .expect("fit");
            fit += start.elapsed();
            checksum = checksum.wrapping_add(u64::from(out[12345]));
        }
        println!(
            "convert 4K P010 full: {:?}/frame fit1080: {:?}/frame checksum={checksum}",
            full / frames,
            fit / frames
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
