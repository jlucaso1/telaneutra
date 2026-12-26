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
2. A device context is created with `av_hwdevice_ctx_create`
   (default device). Failure (no GPU/driver/session) is
   `HwFallback::DeviceFailed` / `HwDeviceFailed`, typed.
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
   layout, marked `DecodedFrame::hw_accel = Some(..)`. telaneutra-video
   has no GPU-surface lease type, so there is no zero-copy path;
   adding one is a telaneutra-video/presenter contract change, not a
   decode change. A native download in an unmappable format, or an
   8-bit result for a 10-bit stream, retries once with the
   depth-appropriate format preset; failure is `HwDownloadFailed`,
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
  download, preset-format retry, typed Require failures (device,
  undeclared, broken ABI discovery, open, format-not-offered,
  download), Prefer fallbacks with reasons and counters, mid-stream
  hw-init fallback, and GPL refusal. Pure decision/discovery logic
  is unit-tested in `sys.rs`.

## What only real hardware can prove

- A VAAPI driver (Intel/AMD) or Vulkan Video driver accepting the
  device, profile, and resolution, and producing surfaces whose
  native download is NV12/P010 at the expected depth.
- Vulkan Video specifically: the local build has no Vulkan hwaccel,
  so that path is proven only against the fake ABI plus the shared
  wiring VAAPI exercises.
- Performance: download cost vs software decode, and whether a
  future GPU lease (zero-copy to the presenter) is worth its
  contract change.
- Profile/resolution edges where the hw format is not offered
  (e.g. 10-bit H.264 on VAAPI) hitting `FormatNotOffered` in the
  wild.

Known follow-up outside this crate's scope: telaneutra-player still
reports `DecodeBackend::Software { fallback_from }` at open; with
hw active that now understates the backend. It should consume
`hw_active()`/`hw_stats()` (and a hw backend variant) in its own
front.
