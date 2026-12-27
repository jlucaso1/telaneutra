//! Integrated-GPU device selection for hardware decode.
//!
//! The default FFmpeg device (`av_hwdevice_ctx_create` with a null
//! device string) is whatever the driver stack picks first — on a
//! hybrid machine that can be the discrete GPU, waking it for
//! video decode. This module instead picks an explicit VAAPI
//! render node for an integrated-class GPU and hands FFmpeg that
//! path, so only that device is ever opened.
//!
//! Discovery is sysfs-only: `/sys/class/drm/renderD*/device/{vendor,
//! device,class,boot_vga}` are read as text. No `/dev/dri` node is
//! opened, no ioctl is issued, and no Vulkan instance is created,
//! so enumerating candidates cannot wake a discrete GPU (opening
//! its render node or loading its Vulkan ICD could). PCI vendor
//! and class are cached config-space values; reading them does not
//! runtime-resume the device.
//!
//! Classification is a typed heuristic, not a promise: Intel and
//! AMD display devices are integrated-capable vendors; `boot_vga`
//! (the firmware display device) raises confidence. A discrete
//! Intel Arc or an AMD dGPU driving the display can still classify
//! as integrated-class — but NVIDIA (the usual hybrid dGPU) never
//! does, and when an integrated candidate exists the discrete GPU
//! is never opened. The chosen class is reported in
//! [`crate::HwStats`] so the HUD names what actually decoded.
//!
//! Vulkan Video cannot offer the same guarantee through FFmpeg:
//! its device string is an index or name substring resolved by
//! enumerating every physical device inside `hwcontext_vulkan`,
//! which loads every ICD including the discrete GPU's. Under
//! [`HwDevicePolicy::PreferIntegrated`] a Vulkan request therefore
//! refuses typed instead of enumerating; callers who already
//! enumerated (a presenter) can rank devices with
//! [`select_vulkan_integrated`] and pass the index via
//! [`HwDevicePolicy::Explicit`].

use std::path::PathBuf;

/// PCI vendor ids.
pub mod vendor {
    /// Intel: integrated GPUs (and discrete Arc).
    pub const INTEL: u32 = 0x8086;
    /// AMD: APU integrated GPUs (and discrete Radeon).
    pub const AMD: u32 = 0x1002;
    /// NVIDIA: discrete in every hybrid laptop/desktop this
    /// policy targets; never selected.
    pub const NVIDIA: u32 = 0x10de;
}

/// How integrated a device is believed to be. Ordered: higher is
/// more confidently integrated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum DeviceClass {
    /// Not a display device, or a vendor with no integrated
    /// parts this policy trusts. Never selected.
    Unknown,
    /// Discrete-class vendor (NVIDIA). Never selected while the
    /// policy is [`HwDevicePolicy::PreferIntegrated`].
    Discrete,
    /// Intel/AMD display device: integrated-capable vendor, but
    /// not the firmware display device (could be Arc/Radeon
    /// discrete, or an iGPU that does not drive the display —
    /// the common hybrid case with the monitor on the dGPU).
    IntegratedCandidate,
    /// Intel/AMD display device that firmware chose for display
    /// (`boot_vga`): integrated with high confidence.
    Integrated,
}

impl DeviceClass {
    /// Short label for HUD/logs.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown GPU",
            Self::Discrete => "discrete GPU",
            Self::IntegratedCandidate => "integrated-class GPU",
            Self::Integrated => "iGPU",
        }
    }

    /// Whether [`HwDevicePolicy::PreferIntegrated`] may select it.
    pub const fn selectable(self) -> bool {
        matches!(self, Self::Integrated | Self::IntegratedCandidate)
    }
}

/// One DRM render node as sysfs describes it. Pure data: building
/// these in tests exercises selection without hardware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrmDevice {
    /// Render node path, e.g. `/dev/dri/renderD128`. This is the
    /// device string handed to FFmpeg's VAAPI hwcontext.
    pub render_node: PathBuf,
    /// PCI vendor id (`0x8086` Intel, `0x1002` AMD, ...).
    pub vendor: u32,
    /// PCI device id.
    pub device: u32,
    /// PCI class code; display devices are `0x03xxxx`.
    pub class: u32,
    /// Firmware display device (`boot_vga` sysfs attribute).
    pub boot_vga: bool,
}

impl DrmDevice {
    /// Classify by vendor/class/boot_vga. See module docs for
    /// what this can and cannot prove.
    pub const fn class(&self) -> DeviceClass {
        if self.class >> 16 != 0x03 {
            return DeviceClass::Unknown;
        }
        match self.vendor {
            vendor::INTEL | vendor::AMD => {
                if self.boot_vga {
                    DeviceClass::Integrated
                } else {
                    DeviceClass::IntegratedCandidate
                }
            }
            vendor::NVIDIA => DeviceClass::Discrete,
            _ => DeviceClass::Unknown,
        }
    }

    /// Human label naming the node and class, for HUD/logs:
    /// `iGPU renderD128`, `integrated-class GPU renderD129`.
    pub fn label(&self) -> String {
        let node = self
            .render_node
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.render_node.display().to_string());
        format!("{} {node}", self.class().label())
    }
}

/// Pick the best integrated-class device: highest class wins,
/// lowest render node breaks ties (stable across boots on the
/// same machine). Discrete/unknown devices are never returned.
pub fn select_integrated(devices: &[DrmDevice]) -> Option<&DrmDevice> {
    devices
        .iter()
        .filter(|device| device.class().selectable())
        .max_by(|a, b| {
            a.class()
                .cmp(&b.class())
                .then_with(|| b.render_node.cmp(&a.render_node))
        })
}

/// Scan `/sys/class/drm` for render nodes. Read-only sysfs text;
/// opens no device node. Empty on non-Linux or when sysfs has no
/// DRM class (containers, VMs without GPU passthrough).
pub fn scan_drm_devices() -> Vec<DrmDevice> {
    scan_drm_devices_in(std::path::Path::new("/sys/class/drm"))
}

/// [`scan_drm_devices`] over an explicit sysfs root (test seam).
pub fn scan_drm_devices_in(root: &std::path::Path) -> Vec<DrmDevice> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // Render nodes only: card* nodes are modeset devices and
        // opening one needs master; VAAPI decode wants renderD*.
        if !name.starts_with("renderD") {
            continue;
        }
        let device_dir = entry.path().join("device");
        let read_hex = |file: &str| -> Option<u32> {
            let text = std::fs::read_to_string(device_dir.join(file)).ok()?;
            u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
        };
        let (Some(vendor), Some(device), Some(class)) =
            (read_hex("vendor"), read_hex("device"), read_hex("class"))
        else {
            continue;
        };
        let boot_vga = std::fs::read_to_string(device_dir.join("boot_vga"))
            .is_ok_and(|text| text.trim() == "1");
        devices.push(DrmDevice {
            render_node: PathBuf::from("/dev/dri").join(name),
            vendor,
            device,
            class,
            boot_vga,
        });
    }
    devices.sort_by(|a, b| a.render_node.cmp(&b.render_node));
    devices
}

/// Which hardware device a decoder may open.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HwDevicePolicy {
    /// Select an integrated-class GPU explicitly (VAAPI render
    /// node from sysfs) and open only it. No integrated candidate
    /// is a typed fallback, never the default device: the default
    /// might be the discrete GPU. This is the default policy.
    #[default]
    PreferIntegrated,
    /// Open exactly this device string (a VAAPI render node path,
    /// a Vulkan index/name). The caller's responsibility: naming
    /// a discrete GPU wakes it.
    Explicit(String),
    /// FFmpeg's default device (null device string). Pre-policy
    /// behaviour; may select and wake a discrete GPU.
    DefaultDevice,
}

/// The device a hw session actually opened, for stats/HUD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwDeviceInfo {
    /// Believed class of the opened device.
    pub class: DeviceClass,
    /// Label naming the device (`iGPU renderD128`, or the
    /// explicit/default device string).
    pub label: String,
}

/// `VkPhysicalDeviceType` values this policy ranks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VulkanDeviceType {
    /// `VK_PHYSICAL_DEVICE_TYPE_OTHER` (0) or unrecognised.
    Other,
    /// `VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU` (1).
    Integrated,
    /// `VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU` (2).
    Discrete,
    /// `VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU` (3).
    Virtual,
    /// `VK_PHYSICAL_DEVICE_TYPE_CPU` (4).
    Cpu,
}

impl VulkanDeviceType {
    /// Map a raw `VkPhysicalDeviceType`.
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            1 => Self::Integrated,
            2 => Self::Discrete,
            3 => Self::Virtual,
            4 => Self::Cpu,
            _ => Self::Other,
        }
    }
}

/// One enumerated Vulkan physical device, as a presenter that
/// already created a Vulkan instance would report it. This crate
/// never enumerates Vulkan itself (that loads every ICD,
/// including a sleeping discrete GPU's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VulkanPhysicalDevice {
    /// Index in enumeration order: the FFmpeg Vulkan device
    /// string for this device.
    pub index: u32,
    /// `VkPhysicalDeviceType` of the device.
    pub device_type: VulkanDeviceType,
    /// `deviceName`, for labels.
    pub name: String,
}

/// Rank enumerated Vulkan devices for decode: the first
/// integrated GPU wins; discrete/virtual/CPU devices are never
/// selected. `None` means no integrated device was enumerated —
/// typed fallback, not "use the discrete one".
pub fn select_vulkan_integrated(devices: &[VulkanPhysicalDevice]) -> Option<&VulkanPhysicalDevice> {
    devices
        .iter()
        .find(|device| device.device_type == VulkanDeviceType::Integrated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(node: &str, vendor: u32, boot_vga: bool) -> DrmDevice {
        DrmDevice {
            render_node: PathBuf::from("/dev/dri").join(node),
            vendor,
            device: 0x1234,
            class: 0x030000,
            boot_vga,
        }
    }

    #[test]
    fn hybrid_machine_selects_intel_never_nvidia() {
        // Monitor on the RTX (boot_vga), Intel iGPU headless.
        let devices = [
            device("renderD128", vendor::NVIDIA, true),
            device("renderD129", vendor::INTEL, false),
        ];
        let chosen = select_integrated(&devices).expect("intel selected");
        assert_eq!(chosen.vendor, vendor::INTEL);
        assert_eq!(chosen.class(), DeviceClass::IntegratedCandidate);
        assert_eq!(chosen.label(), "integrated-class GPU renderD129");
    }

    #[test]
    fn boot_vga_integrated_beats_candidate() {
        let devices = [
            device("renderD128", vendor::AMD, false),
            device("renderD129", vendor::INTEL, true),
        ];
        let chosen = select_integrated(&devices).expect("selected");
        assert_eq!(chosen.class(), DeviceClass::Integrated);
        assert_eq!(chosen.label(), "iGPU renderD129");
    }

    #[test]
    fn discrete_only_and_unknown_select_nothing() {
        let devices = [
            device("renderD128", vendor::NVIDIA, true),
            device("renderD129", 0x1234, false),
        ];
        assert!(select_integrated(&devices).is_none());
        assert!(select_integrated(&[]).is_none());
    }

    #[test]
    fn non_display_class_is_unknown() {
        let mut audio = device("renderD128", vendor::INTEL, true);
        audio.class = 0x040300;
        assert_eq!(audio.class(), DeviceClass::Unknown);
        assert!(select_integrated(&[audio]).is_none());
    }

    #[test]
    fn scan_reads_sysfs_shape_without_opening_nodes() {
        let root = std::env::temp_dir().join(format!("telaneutra-drm-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (node, vendor_hex, boot) in [
            ("renderD128", "0x10de", "1"),
            ("renderD129", "0x8086", "0"),
            ("card0", "0x8086", "0"),
        ] {
            let dir = root.join(node).join("device");
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(dir.join("vendor"), format!("{vendor_hex}\n")).expect("vendor");
            std::fs::write(dir.join("device"), "0x1234\n").expect("device");
            std::fs::write(dir.join("class"), "0x030000\n").expect("class");
            std::fs::write(dir.join("boot_vga"), format!("{boot}\n")).expect("boot_vga");
        }
        let devices = scan_drm_devices_in(&root);
        assert_eq!(devices.len(), 2, "card0 is not a render node");
        let chosen = select_integrated(&devices).expect("intel");
        assert_eq!(chosen.render_node, PathBuf::from("/dev/dri/renderD129"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vulkan_selector_takes_integrated_only() {
        let devices = [
            VulkanPhysicalDevice {
                index: 0,
                device_type: VulkanDeviceType::Discrete,
                name: "discrete".into(),
            },
            VulkanPhysicalDevice {
                index: 1,
                device_type: VulkanDeviceType::Integrated,
                name: "integrated".into(),
            },
        ];
        assert_eq!(select_vulkan_integrated(&devices).map(|d| d.index), Some(1));
        assert!(select_vulkan_integrated(&devices[..1]).is_none());
        assert_eq!(VulkanDeviceType::from_raw(1), VulkanDeviceType::Integrated);
        assert_eq!(VulkanDeviceType::from_raw(99), VulkanDeviceType::Other);
    }
}
