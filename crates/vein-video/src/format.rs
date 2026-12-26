//! Pixel formats and checked plane layout arithmetic.
//!
//! Supported formats are the ones hardware decoders actually hand back:
//! NV12 and P010 (semi-planar 4:2:0, 8- and 10-bit) and I420 (planar
//! 4:2:0, 8-bit). Layout computation is fully checked: hostile dimensions
//! produce an error, never an overflow or a huge allocation request.

use std::fmt;

/// Largest accepted width or height. Well above 8K, far below overflow.
pub const MAX_DIMENSION: u32 = 32_768;

/// Coded picture dimensions, both non-zero and bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dimensions {
    width: u32,
    height: u32,
}

impl Dimensions {
    /// Validate and build.
    pub fn new(width: u32, height: u32) -> Result<Self, FormatError> {
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(FormatError::InvalidDimensions { width, height });
        }
        Ok(Self { width, height })
    }

    /// Width in pixels.
    pub const fn width(self) -> u32 {
        self.width
    }

    /// Height in pixels.
    pub const fn height(self) -> u32 {
        self.height
    }

    /// Chroma plane width for 4:2:0 (ceil of half).
    pub const fn chroma_width(self) -> u32 {
        self.width.div_ceil(2)
    }

    /// Chroma plane height for 4:2:0 (ceil of half).
    pub const fn chroma_height(self) -> u32 {
        self.height.div_ceil(2)
    }

    /// Total luma pixels.
    pub const fn pixels(self) -> u64 {
        self.width as u64 * self.height as u64
    }
}

/// A decoded-frame pixel format. All are 4:2:0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// Semi-planar 8-bit: Y plane, then interleaved U/V plane.
    Nv12,
    /// Semi-planar 10-bit: like NV12, samples in the high bits of `u16`
    /// little-endian words.
    P010,
    /// Planar 8-bit: Y, U, V planes.
    I420,
}

impl PixelFormat {
    /// Bits per sample (8 or 10).
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::Nv12 | Self::I420 => 8,
            Self::P010 => 10,
        }
    }

    /// Bytes per stored sample (P010 stores 10 bits in 2 bytes).
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::Nv12 | Self::I420 => 1,
            Self::P010 => 2,
        }
    }

    /// Number of planes.
    pub const fn plane_count(self) -> usize {
        match self {
            Self::Nv12 | Self::P010 => 2,
            Self::I420 => 3,
        }
    }

    /// FourCC-style name, for logs.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::P010 => "P010",
            Self::I420 => "I420",
        }
    }
}

/// Layout of one plane inside a contiguous frame allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlaneLayout {
    /// Samples per row (for the NV12/P010 UV plane: interleaved pairs
    /// count as two samples).
    pub width: u32,
    /// Rows.
    pub height: u32,
    /// Bytes between row starts.
    pub stride: usize,
    /// Byte offset of the plane within the frame allocation.
    pub offset: usize,
    /// Total bytes occupied, including stride padding on the last row.
    pub len: usize,
}

/// Full layout of a frame: per-plane geometry plus total size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameLayout {
    format: PixelFormat,
    dimensions: Dimensions,
    planes: [PlaneLayout; 3],
    total_len: usize,
}

impl FrameLayout {
    /// Compute a layout with rows aligned up to `alignment` bytes
    /// (power of two, 1..=4096).
    pub fn compute(
        format: PixelFormat,
        dimensions: Dimensions,
        alignment: usize,
    ) -> Result<Self, FormatError> {
        if alignment == 0 || alignment > 4096 || !alignment.is_power_of_two() {
            return Err(FormatError::InvalidAlignment(alignment));
        }
        let bps = format.bytes_per_sample();
        let (w, h) = (dimensions.width(), dimensions.height());
        let (cw, ch) = (dimensions.chroma_width(), dimensions.chroma_height());
        // (samples per row, rows) per plane.
        let shapes: [(u32, u32); 3] = match format {
            PixelFormat::Nv12 | PixelFormat::P010 => [(w, h), (cw * 2, ch), (0, 0)],
            PixelFormat::I420 => [(w, h), (cw, ch), (cw, ch)],
        };
        let mut planes = [PlaneLayout {
            width: 0,
            height: 0,
            stride: 0,
            offset: 0,
            len: 0,
        }; 3];
        let mut offset = 0usize;
        for (i, &(pw, ph)) in shapes.iter().enumerate().take(format.plane_count()) {
            let row_bytes = (pw as usize)
                .checked_mul(bps)
                .ok_or(FormatError::Overflow)?;
            let stride = align_up(row_bytes, alignment).ok_or(FormatError::Overflow)?;
            let len = stride
                .checked_mul(ph as usize)
                .ok_or(FormatError::Overflow)?;
            planes[i] = PlaneLayout {
                width: pw,
                height: ph,
                stride,
                offset,
                len,
            };
            offset = offset.checked_add(len).ok_or(FormatError::Overflow)?;
        }
        Ok(Self {
            format,
            dimensions,
            planes,
            total_len: offset,
        })
    }

    /// The pixel format.
    pub const fn format(self) -> PixelFormat {
        self.format
    }

    /// Coded dimensions.
    pub const fn dimensions(self) -> Dimensions {
        self.dimensions
    }

    /// Layout of plane `index`, if it exists.
    pub fn plane(self, index: usize) -> Option<PlaneLayout> {
        if index < self.format.plane_count() {
            Some(self.planes[index])
        } else {
            None
        }
    }

    /// All plane layouts, in order.
    pub fn planes(self) -> impl Iterator<Item = PlaneLayout> {
        let n = self.format.plane_count();
        self.planes.into_iter().take(n)
    }

    /// Total bytes of a contiguous allocation for this frame.
    pub const fn total_len(self) -> usize {
        self.total_len
    }
}

fn align_up(value: usize, alignment: usize) -> Option<usize> {
    value
        .checked_add(alignment - 1)
        .map(|v| v & !(alignment - 1))
}

/// A borrowed view of one plane's bytes.
#[derive(Debug, Clone, Copy)]
pub struct PlaneView<'a> {
    /// The plane's bytes, stride padding included.
    pub data: &'a [u8],
    /// The plane's layout.
    pub layout: PlaneLayout,
    /// Bytes per stored sample.
    pub bytes_per_sample: usize,
}

impl<'a> PlaneView<'a> {
    /// Row `y` without stride padding, if in range.
    pub fn row(&self, y: u32) -> Option<&'a [u8]> {
        if y >= self.layout.height {
            return None;
        }
        let start = y as usize * self.layout.stride;
        let row_bytes = self.layout.width as usize * self.bytes_per_sample;
        self.data.get(start..start + row_bytes)
    }
}

/// Layout computation failures.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FormatError {
    /// Zero or over-limit dimensions.
    InvalidDimensions {
        /// Requested width.
        width: u32,
        /// Requested height.
        height: u32,
    },
    /// Alignment was not a power of two in 1..=4096.
    InvalidAlignment(usize),
    /// Size arithmetic overflowed.
    Overflow,
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => {
                write!(f, "invalid dimensions {width}x{height}")
            }
            Self::InvalidAlignment(a) => write!(f, "invalid alignment {a}"),
            Self::Overflow => write!(f, "frame layout size overflow"),
        }
    }
}

impl std::error::Error for FormatError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_layout_1080p() {
        let dims = Dimensions::new(1920, 1080).expect("valid");
        let layout = FrameLayout::compute(PixelFormat::Nv12, dims, 64).expect("valid");
        let y = layout.plane(0).expect("y");
        assert_eq!((y.width, y.height, y.stride), (1920, 1080, 1920));
        let uv = layout.plane(1).expect("uv");
        assert_eq!((uv.width, uv.height), (1920, 540));
        assert_eq!(layout.total_len(), 1920 * 1080 + 1920 * 540);
        assert!(layout.plane(2).is_none());
    }

    #[test]
    fn odd_dimensions_and_p010() {
        let dims = Dimensions::new(719, 479).expect("valid");
        assert_eq!((dims.chroma_width(), dims.chroma_height()), (360, 240));
        let layout = FrameLayout::compute(PixelFormat::P010, dims, 1).expect("valid");
        let y = layout.plane(0).expect("y");
        assert_eq!(y.stride, 719 * 2);
        let uv = layout.plane(1).expect("uv");
        assert_eq!(uv.width, 720);
        assert_eq!(uv.stride, 720 * 2);
    }

    #[test]
    fn i420_planes() {
        let dims = Dimensions::new(640, 480).expect("valid");
        let layout = FrameLayout::compute(PixelFormat::I420, dims, 16).expect("valid");
        assert_eq!(layout.planes().count(), 3);
        assert_eq!(layout.total_len(), 640 * 480 + 2 * 320 * 240);
    }

    #[test]
    fn rejects_hostile_geometry() {
        assert!(Dimensions::new(0, 1080).is_err());
        assert!(Dimensions::new(u32::MAX, u32::MAX).is_err());
        let dims = Dimensions::new(1920, 1080).expect("valid");
        assert!(FrameLayout::compute(PixelFormat::Nv12, dims, 3).is_err());
        assert!(FrameLayout::compute(PixelFormat::Nv12, dims, 0).is_err());
    }
}
