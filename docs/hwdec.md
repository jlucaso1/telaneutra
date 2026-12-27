# Hardware decode in telaneutra-decode

VAAPI and Vulkan Video decode is wired for real in `crates/telaneutra-decode`,
still with no link-time FFmpeg, no headers, and no new dependency
(`libloading` remains the only one besides telaneutra-video). The GPL/nonfree
refusal is unchanged and applies before any decoder, hw or software,
opens.

## How it works

1. The decoder must declare an `AVCodecHWConfig` for the accel with
   `AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX`; otherwise `Prefer`
   records `HwFallback::NotDeclared` and `Require` fails
   `HwDecodeUnsupported`.
2. A device context is created with `av_hwdevice_ctx_create` on
   the device the policy selected (below). Failure (no
   GPU/driver/session) is `HwFallback::DeviceFailed` /
   `HwDeviceFailed`, typed.
3. The device and a recording `get_format` callback are installed in
   the `AVCodecContext` (slot discovery below), then
   `avcodec_open2` runs.
4. `get_format` chooses the GPU surface format (`vaapi`/`vulkan`)
   when offered, otherwise the first CPU format — never another
   vendor's surface. It records what was offered/chosen and the
   bit-depth hint from the offered CPU formats (`yuv420p10le` ⇒
   10-bit).
5. Surface frames download explicitly via
   `av_hwframe_transfer_data` to NV12/P010 CPU frames in telaneutra-video
   layout, marked `DecodedFrame::hw_accel = Some(..)`. The
   zero-copy lease contract now exists in telaneutra-video
   (`gpu` module + `FramePool::acquire_gpu`), but the risco
   presenter cannot import surfaces yet (gap below), so download
   is the production path and is named as such in the HUD. A
   native download in an unmappable format, or an 8-bit result
   for a 10-bit stream, retries once with the depth-appropriate
   format preset; the format that worked is learned and preset
   on later frames, so each surface downloads exactly once
   instead of paying a native+retry pair per frame on drivers
   whose native format is unmappable. Plane copy into the
   recycled layout buffer is one memcpy per plane when source
   and layout strides match. Failure is `HwDownloadFailed`,
   counted, and the frame is not delivered.
6. If hwaccel initialisation fails, FFmpeg retries `get_format`
   without the hw format and produces software frames. The callback
   records that, so the fallback is observed, not believed:
   `Prefer` delivers the frame with `HwStats.fallback =
   HwInitFailed` (or `FormatNotOffered` when hw was never offered)
   and counts it in `software_frames`; `Require` refuses the frame
   with `HwDecodeFailed`. `Decoder::hw_stats()` is the metric
   surface: fallback reason plus exact hw/software/download-failure
   counters.

## Device selection: integrated GPU, discrete left asleep

`DecoderConfig::hw_device` defaults to
`HwDevicePolicy::PreferIntegrated`. The default FFmpeg device is
never used under this policy: it is whatever the driver stack
picks first, which on a hybrid machine can be the discrete GPU.

- **VAAPI**: render nodes are discovered from sysfs text only
  (`/sys/class/drm/renderD*/device/{vendor,device,class,boot_vga}`).
  No `/dev/dri` node is opened and no Vulkan instance is created
  during discovery, so enumeration cannot wake a discrete GPU.
  Intel/AMD display devices classify as integrated (firmware
  `boot_vga`) or integrated-candidate; NVIDIA classifies discrete
  and is never selected. The chosen render node path is the
  `av_hwdevice_ctx_create` device string, so libva opens exactly
  that device. No integrated candidate is
  `HwFallback::NoIntegratedDevice` (Prefer: software; Require:
  typed refusal) — never a silent default-device attempt.
  Classification is a typed heuristic: a discrete Intel Arc or an
  AMD dGPU driving the display can classify integrated-class,
  which is why `HwStats.device` carries the class and node label
  (`iGPU renderD128`, `integrated-class GPU renderD129`) for the
  HUD instead of claiming certainty.
- **Vulkan Video**: FFmpeg resolves its device string (index or
  name substring) by enumerating every physical device inside
  `hwcontext_vulkan`, loading every ICD including a sleeping
  discrete GPU's. That cannot honour "never wake the dGPU", so
  `PreferIntegrated` + Vulkan refuses typed
  (`HwFallback::Unsupported`). A presenter that already
  enumerated can rank devices with `select_vulkan_integrated`
  (first `VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU`, discrete never
  selected) and pass `HwDevicePolicy::Explicit(index)`.
- `Explicit(String)` and `DefaultDevice` remain available; both
  are the caller's responsibility and are labelled as such in
  stats.

The player adapter reports the live backend from
`hw_active()`/`hw_fallback()` (hardware only while a hw session
is active), records a mid-stream hw→software transition once as
a fallback event/metric, and surfaces `HwStats.device` +
download format through `Metrics.hw_device`. The HUD backend
label is e.g. `VAAPI iGPU renderD128, download nv12, CPU RGBA
present`, or `CPU decode (fallback from Vaapi)`.

## Zero-copy lease contract and the exact risco gap

telaneutra-video now types the zero-copy path end to end:
`GpuSurfaceDescriptor` (NV12/P010 only, kind
dma-buf/Vulkan-image/VAAPI/D3D11, DRM modifier, per-plane
offset/stride), `StorageKind::Gpu`, `FramePool::acquire_gpu`
(handle + `GpuSurfaceKeepalive` ownership token), the existing
typestate/fence lifecycle (keepalive drops only at finish with a
signaled fence; the pool never recycles a surface), CPU
conversion refusing GPU frames typed, and
`negotiate_present_path(PresenterGpuCaps, format) -> PresentPath`
naming the CPU-download reason.

risco at pin `094f58ae` cannot consume it. Audited surface:

- Textures are CPU RGBA8 only: `Image` (straight RGBA bytes),
  `Renderer::create_texture(&Image)` / `update_texture(Texture,
  &Image)`; Vulkan formats used are `R8G8B8A8_UNORM` (textures)
  and `R8_UNORM` (font coverage atlases only, not a generic
  single-channel texture API). No NV12/P010 format, no
  `VK_KHR_sampler_ycbcr_conversion`.
- No external image import: no dma-buf
  (`VK_EXT_external_memory_dma_buf` /
  `VK_EXT_image_drm_format_modifier`), no Vulkan image/memory
  import, no external semaphore/fence fd. `Texture` is an opaque
  renderer-owned slot with no import constructor.
- No borrowed-pixel texture update: updating a texture requires
  the same `Image` it was created from, so the shell copies each
  converted RGBA frame into the persistent image before upload —
  one extra full-frame CPU copy per frame.
- No device selection or query: the Vulkan renderer connects the
  first enumerated physical device that works
  (`for physical in ctx.devices() { if ctx.connect(physical) }`),
  with no integrated preference and no public API to ask which
  GPU it chose. On a hybrid machine risco itself may therefore
  render on (and wake) the discrete GPU regardless of decode.
  The `embed` feature's `BorrowedVulkan` (host-owned handles) is
  not enabled by telaneutra and still provides no surface import.

What risco needs for zero-copy, in dependency order: integrated
device preference + device query; external dma-buf import with
DRM modifiers (or shared-device Vulkan image import); NV12/P010
YCbCr sampler textures; external fence/semaphore synchronisation
with the decoder. Until then `PresenterGpuCaps::RISCO_094F58AE`
negotiates `CpuDownload { PresenterNoExternalImport }` and the
production path is iGPU decode → single NV12/P010 download →
CPU YUV→RGBA → RGBA upload.

## `AVCodecContext` slot discovery (no hard-coded offsets)

`hw_device_ctx` and `get_format` are not in the stable struct prefix
this crate otherwise restricts itself to, and their offsets move
between majors. Both are discovered per context at runtime, failing
closed (hw refused typed, software unaffected):

- `get_format` is initialised to the exported
  `avcodec_default_get_format`. Scanning pointer slots below the
  `hwaccel_flags` option offset for that address must yield exactly
  one hit.
- `hw_device_ctx` immediately precedes `hwaccel_flags` in the
  hwaccel field block present in every supported major. The option
  offset comes from `av_opt_next` enumeration; the slot
  (`offset - 8`) is validated null and pointer-aligned before use.
  Anchor options (`pixel_format`, `hwaccel_flags`,
  `extra_hw_frames`) must exist, proving the `AVOption` layout read.

Measured against the real libraries on the dev machine (ctypes
probe, uninitialised VAAPI device installed at the discovered slot;
hwaccel initialisation was attempted, proving the slot):

| libavcodec | `get_format` slot | `hwaccel_flags` | `hw_device_ctx` slot |
|---|---|---|---|
| 60 (FFmpeg 6.x) | 152 | 872 | 864 |
| 63 (FFmpeg 9.1) | 192 | 568 | 560 |

The same probe confirmed the fallback behaviour the callback relies
on: with a device whose VAAPI display is invalid, FFmpeg logs
"Failed setup for format vaapi", retries `get_format` with the hw
format removed, and decodes in software. A callback that keeps
returning the removed format loops on "Invalid return from
get_format()", which is why the choice logic is pure and unit-tested.

## Local evidence (no GPU on this machine)

- `/dev/dri` is absent. System FFmpeg 9.1 (libavcodec 63.24.100,
  libavutil 61.19.100) is a GPL distro build: `probe_system()`
  reports VAAPI declared for h264/hevc/av1/vp9 (methods `0xb`),
  no Vulkan config (not compiled in; `ffmpeg -hwaccels` lists
  vdpau/cuda/vaapi/qsv/drm/opencl), and `Ffmpeg::load()` refuses it
  typed. Device creation against it fails typed for every accel
  (vaapi/qsv `AVERROR_EXTERNAL`, vulkan `ENOMEM` — not compiled,
  drm `EFAULT`, opencl `ENODEV`, cuda `EPERM`).
- `tests/hwdec_fake.rs` compiles a fake libavcodec/libavutil ABI
  stand-in with `cc` at test time (skipped without `cc`) and drives
  the real wiring: Require VAAPI and Vulkan success with NV12
  download, preset-format retry plus learned-preset single
  transfer on the next frame (transfer count asserted), typed
  Require failures (device, undeclared, broken ABI discovery,
  open, format-not-offered, download), Prefer fallbacks with
  reasons and counters, mid-stream hw-init fallback, GPL refusal,
  the exact device string handed to `av_hwdevice_ctx_create`
  (explicit render node; under `PreferIntegrated`, the sysfs-
  selected integrated node or typed `NoIntegratedDevice` with no
  default-device attempt), and `PreferIntegrated` + Vulkan typed
  refusal. Pure decision/discovery logic is unit-tested in
  `sys.rs`; device classification/selection and the sysfs scan
  shape are unit-tested in `device.rs` against synthetic sysfs;
  the GPU lease lifecycle (keepalive held until fence signals)
  and present-path negotiation are unit-tested in
  telaneutra-video.

## What only real hardware can prove

- A VAAPI driver (Intel/AMD) accepting the selected render node,
  profile, and resolution, and producing surfaces whose native
  download is NV12/P010 at the expected depth. On the hybrid
  reference machine: HUD shows the Intel node, decode load stays
  on the iGPU, and the discrete GPU stays idle/asleep (runtime
  PM state, not just utilisation) across open/seek/reopen.
- Which GPU risco renders on (first enumerated device wins; no
  query API) and its memory footprint there.
- Vulkan Video specifically: the local build has no Vulkan hwaccel,
  so that path is proven only against the fake ABI plus the shared
  wiring VAAPI exercises.
- Performance: download + CPU conversion cost vs software decode
  at real resolutions/frame rates, and the CPU share left after
  the learned-preset download.
- Profile/resolution edges where the hw format is not offered
  (e.g. 10-bit H.264 on VAAPI) hitting `FormatNotOffered` in the
  wild.
