//! Decode-only FFmpeg binding for telaneutra, loaded dynamically.
//!
//! Design rules, in order:
//!
//! * **No link-time FFmpeg.** `libavcodec`/`libavutil` are dlopen'ed at
//!   runtime (via `libloading`, the only dependency besides
//!   telaneutra-video). The crate builds and tests with no FFmpeg headers,
//!   pkg-config, or libraries present; a missing library is a typed
//!   [`DecodeError::LibraryNotFound`] at load time, not a loader
//!   failure at process start.
//! * **LGPL only, enforced.** The probe reads
//!   `avcodec_configuration()` and `avcodec_license()` and refuses
//!   `--enable-gpl` / `--enable-nonfree` builds before any decoder
//!   opens ([`DecodeError::LicenseRejected`]). A selective LGPL
//!   decode-only build is the intended deployment; a distro GPL build
//!   is rejected even though it would technically decode. That
//!   refusal is not a dead end: [`availability`] diagnoses it in
//!   plain language and [`provision`] downloads a selective LGPL
//!   build — only with the user's consent, checksum-verified, into
//!   a local cache that [`Ffmpeg::load`] then prefers over the
//!   system libraries. Nothing GPL is bundled or downloaded.
//! * **Decode set, by name.** H.264, HEVC, AV1, and VP9 decoders are
//!   looked up by name (`h264`/`hevc`/`av1`/`vp9`), never by numeric
//!   codec id, and a build missing one reports
//!   [`DecodeError::DecoderNotFound`] instead of failing obscurely.
//! * **Frames land in telaneutra-video types.** NV12/P010 copy directly,
//!   `yuv420p` maps to I420, planar 10-bit converts to P010; anything
//!   else is [`DecodeError::UnsupportedPixelFormat`] naming the
//!   format. Planes are copied into one owned, 64-byte-aligned
//!   [`telaneutra_video::FrameLayout`] allocation.
//! * **Hwaccel is real, and fallback is explicit.** VAAPI/Vulkan
//!   Video (any accel the decoder declares with a device-context
//!   config) decode on the GPU: device context installed,
//!   `get_format` choosing the surface format, each surface
//!   downloaded explicitly to NV12/P010 (the telaneutra-video GPU
//!   lease contract exists, but the risco presenter cannot import
//!   surfaces yet; see `docs/hwdec.md`). Device selection defaults
//!   to [`HwDevicePolicy::PreferIntegrated`]: an integrated-class
//!   VAAPI render node is selected from sysfs and only it is
//!   opened, so a discrete GPU is never woken for decode. The
//!   `AVCodecContext` hw slots are discovered at runtime
//!   and fail closed (see `sys` docs), so no header offsets are
//!   hard-coded. [`HwPreference::Prefer`] falls back to software
//!   with the reason and per-frame counters in
//!   [`Decoder::hw_stats`]; [`HwPreference::Require`] succeeds only
//!   with real hw frames and fails typed otherwise, so no caller
//!   silently believes it got GPU frames.
//! * **ABI-gated struct prefixes.** Only the stable heads of
//!   `AVFrame`/`AVPacket`/`AVCodecParameters` are read directly, and
//!   only for known avcodec/avutil major pairs (FFmpeg 4.4–9.x);
//!   anything else is [`DecodeError::UnsupportedVersion`].
//!
//! ```no_run
//! use telaneutra_decode::{DecoderConfig, Ffmpeg, Packet, ReceiveOutcome, SendOutcome};
//! use telaneutra_video::Codec;
//!
//! let ffmpeg = Ffmpeg::load()?; // typed refusal on GPL/nonfree/missing
//! let mut decoder = ffmpeg.open(DecoderConfig::new(Codec::H264))?;
//! match decoder.send(Some(Packet::new(&[0, 0, 0, 1])))? {
//!     SendOutcome::Accepted => {}
//!     SendOutcome::NeedReceiveFirst => { /* drain, then resend */ }
//! }
//! match decoder.receive()? {
//!     ReceiveOutcome::Frame(frame) => println!("{:?}", frame.dimensions()),
//!     ReceiveOutcome::NeedMoreInput => {}
//!     ReceiveOutcome::EndOfStream => {}
//! }
//! # Ok::<(), telaneutra_decode::DecodeError>(())
//! ```

#![warn(missing_docs)]

mod decoder;
mod device;
mod error;
mod probe;
mod provision;
mod sys;

pub use decoder::{
    DecodedFrame, Decoder, DecoderConfig, Ffmpeg, HwFallback, HwPreference, HwStats, Packet,
    ReceiveOutcome, SendOutcome, probe_from, probe_system,
};
pub use device::{
    DeviceClass, DrmDevice, HwDeviceInfo, HwDevicePolicy, VulkanDeviceType, VulkanPhysicalDevice,
    scan_drm_devices, scan_drm_devices_in, select_integrated, select_vulkan_integrated,
};
pub use error::{DecodeError, LicenseRejection};
pub use probe::{
    DECODE_SET, DecoderInfo, HwAccel, HwConfig, LicenseVerdict, ProbeReport, classify_license,
    decoder_name,
};
pub use provision::{
    ArchiveEntry, ArchiveFormat, ArchiveManifest, Artifact, Availability, Consent, Fetcher,
    FfmpegSource, Manifest, Problem, ProvisionError, ProvisionOutcome, availability, cache_dir,
    cache_root, cached_pair_in, provision, provision_archive, sha256_hex,
};
