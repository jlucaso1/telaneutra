//! Typed GPU-surface lease contract: the zero-copy present path.
//!
//! A hardware decoder produces NV12/P010 surfaces that live on the
//! GPU. Presenting one without a CPU download needs three things to
//! agree: the surface description (format, tiling modifier, plane
//! geometry), an ownership token that keeps the surface alive until
//! the presenter fence signals, and a presenter that can import the
//! surface and sample it with YCbCr conversion. This module types
//! all three so the negotiation is explicit instead of assumed.
//!
//! Current state: the risco presenter (pin `094f58ae`) exposes only
//! CPU RGBA texture upload (`Image`/`create_texture`/
//! `update_texture`) plus single-channel font-atlas uploads. It has
//! no external-image/dmabuf import, no NV12/P010 or YCbCr-sampler
//! texture, no borrowed-pixel texture update, and no integrated-GPU
//! device selection or query (it connects the first enumerated
//! Vulkan physical device that works). [`negotiate_present_path`]
//! therefore returns [`PresentPath::CpuDownload`] for
//! [`PresenterGpuCaps::RISCO_094F58AE`], and production frames take
//! the explicit NV12/P010 download + CPU conversion path. When
//! risco grows an import API, the lease below is what decode hands
//! over; nothing in the frame lifecycle changes.

use std::sync::Arc;

use crate::format::{Dimensions, PixelFormat};

/// How a GPU surface is shared with the presenter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GpuSurfaceKind {
    /// Linux dma-buf (VAAPI surface exported via DRM PRIME).
    DmaBuf,
    /// Vulkan image in the presenter's own `VkDevice`
    /// (Vulkan Video decode on a shared/derived device).
    VulkanImage,
    /// VAAPI surface id, presenter on the same VA display.
    VaapiSurface,
    /// Direct3D 11 texture (Windows).
    D3d11Texture,
}

/// Geometry of one plane inside a GPU surface allocation. Offsets
/// and strides are the surface's own (tiling included), not a CPU
/// layout's: the presenter needs them verbatim for import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GpuPlane {
    /// Byte offset of the plane within the allocation.
    pub offset: u64,
    /// Bytes between row starts in the surface's tiling.
    pub stride: u32,
}

/// Everything a presenter needs to import one decoded surface.
/// Only NV12/P010 are representable: those are what hardware
/// decoders hand back and what YCbCr samplers accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GpuSurfaceDescriptor {
    /// NV12 or P010 (validated by [`Self::new`]).
    pub format: PixelFormat,
    /// Coded dimensions.
    pub dimensions: Dimensions,
    /// Sharing mechanism.
    pub kind: GpuSurfaceKind,
    /// DRM format modifier (`DRM_FORMAT_MOD_*`); 0 is linear.
    /// Meaningful for [`GpuSurfaceKind::DmaBuf`], ignored otherwise.
    pub modifier: u64,
    /// Luma and interleaved-chroma plane geometry.
    pub planes: [GpuPlane; 2],
}

impl GpuSurfaceDescriptor {
    /// Validate and build. I420 is refused: no hardware decoder or
    /// YCbCr sampler produces/consumes planar 4:2:0 surfaces.
    pub fn new(
        format: PixelFormat,
        dimensions: Dimensions,
        kind: GpuSurfaceKind,
        modifier: u64,
        planes: [GpuPlane; 2],
    ) -> Result<Self, GpuSurfaceError> {
        if !matches!(format, PixelFormat::Nv12 | PixelFormat::P010) {
            return Err(GpuSurfaceError::UnsupportedFormat(format));
        }
        if planes.iter().any(|plane| plane.stride == 0) {
            return Err(GpuSurfaceError::ZeroStride);
        }
        Ok(Self {
            format,
            dimensions,
            kind,
            modifier,
            planes,
        })
    }
}

/// Opaque surface handle, meaningful only to the layer that minted
/// it (a dma-buf fd, a `VkImage`, a VA surface id, ...). The lease
/// never dereferences it; the presenter import call does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GpuSurfaceHandle(pub u64);

/// Ownership token keeping a GPU surface alive. Decode wraps
/// whatever owns the surface (an `AVFrame` reference, a dup'ed fd
/// owner, a Vulkan image owner) in an `Arc`; dropping the last
/// clone releases the surface back to the decoder pool. The frame
/// lease holds it until the presenter fence signals, so a surface
/// is never recycled while the GPU may still sample it.
pub type GpuSurfaceKeepalive = Arc<dyn Send + Sync>;

/// Why a frame cannot stay on the GPU and must be downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CpuFallbackReason {
    /// Presenter cannot import external surfaces at all.
    PresenterNoExternalImport,
    /// Presenter imports surfaces but cannot sample this format
    /// with YCbCr conversion.
    PresenterNoYcbcrSampler,
    /// Decode and present devices differ and the surface kind
    /// cannot cross devices.
    DeviceMismatch,
}

/// How one frame reaches the display, decided by negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresentPath {
    /// Surface imported and sampled on the GPU: no CPU download,
    /// no CPU colour conversion.
    GpuZeroCopy,
    /// Explicit NV12/P010 download plus CPU conversion. Typed and
    /// counted, never a silent pretence of zero-copy.
    CpuDownload {
        /// Why zero-copy was refused.
        reason: CpuFallbackReason,
    },
}

/// What a presenter can do with GPU surfaces. All-false is a
/// CPU-upload-only presenter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PresenterGpuCaps {
    /// Imports dma-buf / external-memory images.
    pub external_import: bool,
    /// Samples NV12 with a YCbCr conversion sampler.
    pub nv12_ycbcr_sampler: bool,
    /// Samples P010 with a YCbCr conversion sampler.
    pub p010_ycbcr_sampler: bool,
    /// Presents on the integrated GPU decode used, so surfaces do
    /// not cross devices (and the discrete GPU stays asleep).
    pub same_device_as_decode: bool,
}

impl PresenterGpuCaps {
    /// risco at pin `094f58ae`: RGBA CPU upload only, first
    /// enumerated Vulkan device, no import, no YCbCr sampler.
    pub const RISCO_094F58AE: Self = Self {
        external_import: false,
        nv12_ycbcr_sampler: false,
        p010_ycbcr_sampler: false,
        same_device_as_decode: false,
    };
}

/// Decide the present path for one surface format. Pure: the same
/// caps always yield the same path, so HUD/metrics can name the
/// fallback reason before the first frame.
pub const fn negotiate_present_path(caps: PresenterGpuCaps, format: PixelFormat) -> PresentPath {
    if !caps.external_import {
        return PresentPath::CpuDownload {
            reason: CpuFallbackReason::PresenterNoExternalImport,
        };
    }
    let sampler = match format {
        PixelFormat::Nv12 => caps.nv12_ycbcr_sampler,
        PixelFormat::P010 => caps.p010_ycbcr_sampler,
        PixelFormat::I420 => false,
    };
    if !sampler {
        return PresentPath::CpuDownload {
            reason: CpuFallbackReason::PresenterNoYcbcrSampler,
        };
    }
    if !caps.same_device_as_decode {
        return PresentPath::CpuDownload {
            reason: CpuFallbackReason::DeviceMismatch,
        };
    }
    PresentPath::GpuZeroCopy
}

/// GPU surface descriptor failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GpuSurfaceError {
    /// Only NV12/P010 surfaces exist on this contract.
    UnsupportedFormat(PixelFormat),
    /// A plane stride of zero cannot describe a surface.
    ZeroStride,
}

impl std::fmt::Display for GpuSurfaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedFormat(format) => {
                write!(f, "GPU surface format {} unsupported", format.name())
            }
            Self::ZeroStride => f.write_str("GPU surface plane stride is zero"),
        }
    }
}

impl std::error::Error for GpuSurfaceError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(format: PixelFormat) -> Result<GpuSurfaceDescriptor, GpuSurfaceError> {
        GpuSurfaceDescriptor::new(
            format,
            Dimensions::new(1920, 1080).expect("dims"),
            GpuSurfaceKind::DmaBuf,
            0,
            [
                GpuPlane {
                    offset: 0,
                    stride: 1920,
                },
                GpuPlane {
                    offset: 1920 * 1080,
                    stride: 1920,
                },
            ],
        )
    }

    #[test]
    fn descriptor_accepts_nv12_p010_refuses_i420() {
        assert!(descriptor(PixelFormat::Nv12).is_ok());
        assert!(descriptor(PixelFormat::P010).is_ok());
        assert_eq!(
            descriptor(PixelFormat::I420),
            Err(GpuSurfaceError::UnsupportedFormat(PixelFormat::I420))
        );
    }

    #[test]
    fn risco_pin_negotiates_typed_cpu_download() {
        for format in [PixelFormat::Nv12, PixelFormat::P010] {
            assert_eq!(
                negotiate_present_path(PresenterGpuCaps::RISCO_094F58AE, format),
                PresentPath::CpuDownload {
                    reason: CpuFallbackReason::PresenterNoExternalImport
                }
            );
        }
    }

    #[test]
    fn negotiation_names_each_missing_piece() {
        let full = PresenterGpuCaps {
            external_import: true,
            nv12_ycbcr_sampler: true,
            p010_ycbcr_sampler: true,
            same_device_as_decode: true,
        };
        assert_eq!(
            negotiate_present_path(full, PixelFormat::P010),
            PresentPath::GpuZeroCopy
        );
        let no_p010 = PresenterGpuCaps {
            p010_ycbcr_sampler: false,
            ..full
        };
        assert_eq!(
            negotiate_present_path(no_p010, PixelFormat::P010),
            PresentPath::CpuDownload {
                reason: CpuFallbackReason::PresenterNoYcbcrSampler
            }
        );
        assert_eq!(
            negotiate_present_path(no_p010, PixelFormat::Nv12),
            PresentPath::GpuZeroCopy
        );
        let cross_device = PresenterGpuCaps {
            same_device_as_decode: false,
            ..full
        };
        assert_eq!(
            negotiate_present_path(cross_device, PixelFormat::Nv12),
            PresentPath::CpuDownload {
                reason: CpuFallbackReason::DeviceMismatch
            }
        );
    }
}
