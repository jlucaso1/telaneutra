//! Fake-ABI hwdec proof: a tiny C stand-in for libavcodec/libavutil
//! (compiled at test time with `cc`, skipped when unavailable) whose
//! "GPU" always works. This exercises the real wiring end to end —
//! runtime slot discovery, device creation, `get_format` choice,
//! surface download, fallback accounting, `Require` refusal — on a
//! machine with no GPU and only a GPL system FFmpeg. What it cannot
//! prove is a real VAAPI/Vulkan driver accepting the surface; that
//! needs hardware (see docs/hwdec.md).
//!
//! Scenarios are selected by a file the fake reads at call time
//! (environment variables do not reach the fake DLL's C runtime on
//! Windows), so they run sequentially in one test.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use telaneutra_decode::{
    DecodeError, DecoderConfig, Ffmpeg, HwAccel, HwDevicePolicy, HwFallback, HwPreference,
    LicenseRejection, Packet, ReceiveOutcome,
};
use telaneutra_video::{Codec, PixelFormat};

const FAKE_C: &str = r#"
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <stdio.h>

/* Scenario flags come from a file, not the environment: on Windows
   Rust set_var (Win32) does not update the C runtime environ copy
   the fake DLL getenv reads, so env scenarios silently never fired
   there. The test rewrites this file before each scenario. */
static int env_on(const char *name) {
    FILE *f = fopen("telaneutra-hwdec-scenario.txt", "r");
    if (!f) return 0;
    char buf[1024];
    size_t n = fread(buf, 1, sizeof buf - 1, f);
    fclose(f);
    buf[n] = 0;
    return strstr(buf, name) != NULL;
}

/* Fake pixel formats (names are the contract, values are ours). */
enum { FMT_VAAPI = 1001, FMT_NV12 = 1002, FMT_P010 = 1003,
       FMT_YUV420P = 1004, FMT_VULKAN = 1005, FMT_BGRA = 1006 };

/* AVFrame prefix offsets (the stable prefix telaneutra-decode reads). */
#define FRAME_DATA 0
#define FRAME_LINESIZE 64
#define FRAME_WIDTH 104
#define FRAME_HEIGHT 108
#define FRAME_FORMAT 116
#define FRAME_PTS 136
static void frame_set_i32(void *f, int off, int v) { memcpy((char *)f + off, &v, 4); }
static int frame_get_i32(void *f, int off) { int v; memcpy(&v, (char *)f + off, 4); return v; }
static void frame_set_ptr(void *f, int off, void *p) { memcpy((char *)f + off, &p, sizeof p); }
static void frame_set_i64(void *f, int off, int64_t v) { memcpy((char *)f + off, &v, 8); }

static unsigned char plane_y[64 * 64];
static unsigned char plane_uv[64 * 32];
static unsigned char plane_u[32 * 32];
static unsigned char plane_v[32 * 32];

static void fill_software_frame(void *frame) {
    memset(plane_y, 0x10, sizeof plane_y);
    memset(plane_u, 0x80, sizeof plane_u);
    memset(plane_v, 0x80, sizeof plane_v);
    frame_set_ptr(frame, FRAME_DATA + 0, plane_y);
    frame_set_ptr(frame, FRAME_DATA + 8, plane_u);
    frame_set_ptr(frame, FRAME_DATA + 16, plane_v);
    frame_set_i32(frame, FRAME_LINESIZE + 0, 64);
    frame_set_i32(frame, FRAME_LINESIZE + 4, 32);
    frame_set_i32(frame, FRAME_LINESIZE + 8, 32);
    frame_set_i32(frame, FRAME_WIDTH, 64);
    frame_set_i32(frame, FRAME_HEIGHT, 64);
    frame_set_i32(frame, FRAME_FORMAT, FMT_YUV420P);
    frame_set_i64(frame, FRAME_PTS, 7);
}

#ifdef FAKE_AVUTIL
unsigned avutil_version(void) { return (61u << 16) | (19u << 8) | 100u; }
void *av_frame_alloc(void) { return calloc(1, 512); }
void av_frame_free(void **p) { free(*p); *p = NULL; }
void av_frame_unref(void *f) { if (f) memset(f, 0, 512); }
const char *av_get_pix_fmt_name(int fmt) {
    switch (fmt) {
    case FMT_VAAPI: return "vaapi";
    case FMT_NV12: return "nv12";
    case FMT_P010: return "p010le";
    case FMT_YUV420P: return "yuv420p";
    case FMT_VULKAN: return "vulkan";
    case FMT_BGRA: return "bgra";
    default: return NULL;
    }
}
int av_get_pix_fmt(const char *name) {
    if (!strcmp(name, "vaapi")) return FMT_VAAPI;
    if (!strcmp(name, "nv12")) return FMT_NV12;
    if (!strcmp(name, "p010le")) return FMT_P010;
    if (!strcmp(name, "yuv420p")) return FMT_YUV420P;
    if (!strcmp(name, "vulkan")) return FMT_VULKAN;
    if (!strcmp(name, "bgra")) return FMT_BGRA;
    return -1;
}
int av_strerror(int code, char *buf, size_t size) {
    (void)code; snprintf(buf, size, "fake ffmpeg error"); return 0;
}
static int transfer_count;
int av_hwdevice_ctx_create(void **dev, int type, const char *device, void *opts, int flags) {
    (void)type; (void)opts; (void)flags;
    if (env_on("FAKE_RESET_TRANSFERS")) transfer_count = 0;
    /* Record the device string so tests prove which GPU would be
       opened (explicit render node vs FFmpeg default). */
    FILE *f = fopen("telaneutra-hwdec-device.txt", "w");
    if (f) { fprintf(f, "%s", device ? device : "<null>"); fclose(f); }
    if (env_on("FAKE_HW_DEVICE_FAIL")) return -19; /* ENODEV */
    *dev = calloc(1, 16);
    return *dev ? 0 : -12;
}
void *av_buffer_ref(void *p) { return p; }
void av_buffer_unref(void **p) { *p = NULL; }
void *av_mallocz(size_t size) { return calloc(1, size); }

/* AVOption: name@0, help@8, offset@16, type@20, then padding to 64. */
struct FakeOption { const char *name; const char *help; int offset; int type; char pad[40]; };
static struct FakeOption options[4];
const void *av_opt_next(const void *obj, const void *prev) {
    (void)obj;
    options[0] = (struct FakeOption){"pixel_format", "", 136, 13, {0}};
    options[1] = (struct FakeOption){"hwaccel_flags", "",
        env_on("FAKE_ABI_BROKEN") ? 570 : 568, 1, {0}};
    options[2] = (struct FakeOption){"extra_hw_frames", "", 572, 2, {0}};
    options[3] = (struct FakeOption){NULL, NULL, 0, 0, {0}};
    if (!prev) return &options[0];
    const struct FakeOption *next = (const struct FakeOption *)prev + 1;
    return next->name ? next : NULL;
}

int av_hwframe_transfer_data(void *dst, const void *src, int flags) {
    (void)flags;
    transfer_count++;
    FILE *f = fopen("telaneutra-hwdec-transfers.txt", "w");
    if (f) { fprintf(f, "%d", transfer_count); fclose(f); }
    if (env_on("FAKE_TRANSFER_FAIL")) return -5; /* EIO */
    int preset = frame_get_i32(dst, FRAME_FORMAT);
    int width = frame_get_i32((void *)src, FRAME_WIDTH);
    int height = frame_get_i32((void *)src, FRAME_HEIGHT);
    if (preset != FMT_NV12 && preset != FMT_P010 && env_on("FAKE_TRANSFER_NATIVE_BGRA")) {
        frame_set_i32(dst, FRAME_FORMAT, FMT_BGRA);
        frame_set_i32(dst, FRAME_WIDTH, width);
        frame_set_i32(dst, FRAME_HEIGHT, height);
        return 0;
    }
    memset(plane_y, 0x10, sizeof plane_y);
    memset(plane_uv, 0x80, sizeof plane_uv);
    frame_set_ptr(dst, FRAME_DATA + 0, plane_y);
    frame_set_ptr(dst, FRAME_DATA + 8, plane_uv);
    if (preset == FMT_P010) {
        frame_set_i32(dst, FRAME_LINESIZE + 0, 128);
        frame_set_i32(dst, FRAME_LINESIZE + 4, 128);
        frame_set_i32(dst, FRAME_FORMAT, FMT_P010);
    } else {
        frame_set_i32(dst, FRAME_LINESIZE + 0, 64);
        frame_set_i32(dst, FRAME_LINESIZE + 4, 64);
        frame_set_i32(dst, FRAME_FORMAT, FMT_NV12);
    }
    frame_set_i32(dst, FRAME_WIDTH, width);
    frame_set_i32(dst, FRAME_HEIGHT, height);
    frame_set_i64(dst, FRAME_PTS, 7);
    return 0;
}
#endif /* FAKE_AVUTIL */

#ifdef FAKE_AVCODEC
unsigned avcodec_version(void) { return (63u << 16) | (24u << 8) | 100u; }
const char *avcodec_configuration(void) {
    return env_on("FAKE_GPL")
        ? "--prefix=/fake --enable-gpl --enable-shared"
        : "--prefix=/fake --enable-shared --enable-decoder=h264,hevc,av1,vp9";
}
const char *avcodec_license(void) {
    return env_on("FAKE_GPL") ? "GPL version 2 or later" : "LGPL version 2.1 or later";
}
static int decoder_token;
const void *avcodec_find_decoder_by_name(const char *name) {
    if (!strcmp(name, "h264") || !strcmp(name, "hevc") ||
        !strcmp(name, "av1") || !strcmp(name, "vp9"))
        return &decoder_token;
    return NULL;
}
struct FakeHwConfig { int pix_fmt; int methods; int device_type; };
static struct FakeHwConfig hw_config;
const void *avcodec_get_hw_config(const void *codec, int index) {
    (void)codec;
    if (index != 0 || env_on("FAKE_HW_NOT_DECLARED")) return NULL;
    if (env_on("FAKE_HW_VULKAN"))
        hw_config = (struct FakeHwConfig){FMT_VULKAN, 0x1, 11};
    else
        hw_config = (struct FakeHwConfig){FMT_VAAPI, 0xb, 3};
    return &hw_config;
}
int avcodec_default_get_format(void *ctx, const int *fmts) {
    (void)ctx;
    int last = -1;
    while (*fmts != -1) last = *fmts++;
    return last;
}
/* Context layout the discovery must find: get_format@192,
   hw_device_ctx@560 (= hwaccel_flags 568 - 8). Scratch state at 600+. */
#define CTX_GET_FORMAT 192
#define CTX_HW_DEVICE 560
#define CTX_PENDING 600
#define CTX_DRAINED 604
#define CTX_GF_CALLS 608
void *avcodec_alloc_context3(const void *codec) {
    (void)codec;
    void *ctx = calloc(1, 1024);
    if (ctx) frame_set_ptr(ctx, CTX_GET_FORMAT, (void *)avcodec_default_get_format);
    return ctx;
}
int avcodec_open2(void *ctx, const void *codec, void *opts) {
    (void)codec; (void)opts;
    void *device = NULL;
    memcpy(&device, (char *)ctx + CTX_HW_DEVICE, sizeof device);
    if (device && env_on("FAKE_HW_OPEN_FAIL")) return -22; /* EINVAL */
    return 0;
}
void avcodec_free_context(void **p) { free(*p); *p = NULL; }
void avcodec_flush_buffers(void *ctx) { (void)ctx; }
void *avcodec_parameters_alloc(void) { return calloc(1, 128); }
void avcodec_parameters_free(void **p) { free(*p); *p = NULL; }
int avcodec_parameters_to_context(void *ctx, const void *par) { (void)ctx; (void)par; return 0; }
void *av_packet_alloc(void) { return calloc(1, 128); }
void av_packet_free(void **p) { free(*p); *p = NULL; }
void av_packet_unref(void *p) { (void)p; }
int avcodec_send_packet(void *ctx, const void *pkt) {
    if (pkt) frame_set_i32(ctx, CTX_PENDING, 1);
    else frame_set_i32(ctx, CTX_DRAINED, 1);
    return 0;
}
int avcodec_receive_frame(void *ctx, void *frame) {
    if (!frame_get_i32(ctx, CTX_PENDING))
        return frame_get_i32(ctx, CTX_DRAINED) ? -541478725 : -11;
    frame_set_i32(ctx, CTX_PENDING, 0);
    void *device = NULL;
    memcpy(&device, (char *)ctx + CTX_HW_DEVICE, sizeof device);
    if (!device) { fill_software_frame(frame); return 0; }
    int (*get_format)(void *, const int *) = NULL;
    memcpy(&get_format, (char *)ctx + CTX_GET_FORMAT, sizeof get_format);
    int surface = env_on("FAKE_HW_VULKAN") ? FMT_VULKAN : FMT_VAAPI;
    int calls = frame_get_i32(ctx, CTX_GF_CALLS);
    frame_set_i32(ctx, CTX_GF_CALLS, calls + 1);
    int offered_hw[] = {surface, FMT_YUV420P, -1};
    int offered_sw[] = {FMT_YUV420P, -1};
    const int *offered = offered_hw;
    if (env_on("FAKE_HW_NOT_OFFERED")) offered = offered_sw;
    int picked = get_format(ctx, offered);
    if (picked == surface && env_on("FAKE_HW_INIT_FAIL")) {
        /* FFmpeg retries get_format without the hw format. */
        picked = get_format(ctx, offered_sw);
    }
    if (picked == surface) {
        frame_set_ptr(frame, FRAME_DATA + 0, (void *)(uintptr_t)0x1000);
        frame_set_i32(frame, FRAME_WIDTH, 64);
        frame_set_i32(frame, FRAME_HEIGHT, 64);
        frame_set_i32(frame, FRAME_FORMAT, surface);
        frame_set_i64(frame, FRAME_PTS, 7);
    } else {
        fill_software_frame(frame);
    }
    return 0;
}
#endif /* FAKE_AVCODEC */
"#;

fn fake_libs() -> Option<(PathBuf, PathBuf)> {
    static LIBS: OnceLock<Option<(PathBuf, PathBuf)>> = OnceLock::new();
    LIBS.get_or_init(|| {
        let dir =
            std::env::temp_dir().join(format!("telaneutra-hwdec-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let src = dir.join("fake.c");
        std::fs::write(&src, FAKE_C).ok()?;
        let mut paths = Vec::new();
        for (define, name) in [
            ("FAKE_AVCODEC", "libavcodec.so.63"),
            ("FAKE_AVUTIL", "libavutil.so.61"),
        ] {
            let out = dir.join(name);
            let status = Command::new("cc")
                .args(["-shared", "-fPIC", "-O1", &format!("-D{define}")])
                .arg(&src)
                .arg("-o")
                .arg(&out)
                .status()
                .ok()?;
            if !status.success() {
                return None;
            }
            paths.push(out);
        }
        Some((paths[0].clone(), paths[1].clone()))
    })
    .clone()
}

/// Set exactly the given scenario vars. Single-threaded test, and
/// the fake reads them at call time in this same process.
fn scenario(vars: &[&str]) {
    // The fake reads this file at call time (see env_on in FAKE_C);
    // env vars do not reach the fake DLL's C runtime on Windows.
    std::fs::write("telaneutra-hwdec-scenario.txt", vars.join("\n")).expect("write scenario file");
}

fn load() -> Ffmpeg {
    let (avcodec, avutil) = fake_libs().expect("checked by caller");
    Ffmpeg::load_from(&avcodec, &avutil).expect("fake LGPL build accepted")
}

fn open(hw: HwPreference) -> Result<telaneutra_decode::Decoder, DecodeError> {
    // Explicit device: deterministic on any machine (the default
    // PreferIntegrated policy scans real sysfs; tested separately).
    open_with(hw, HwDevicePolicy::Explicit("/dev/dri/renderD128".into()))
}

fn open_with(
    hw: HwPreference,
    policy: HwDevicePolicy,
) -> Result<telaneutra_decode::Decoder, DecodeError> {
    let mut config = DecoderConfig::new(Codec::H264);
    config.hw = hw;
    config.hw_device = policy;
    load().open(config)
}

fn recorded_device() -> String {
    std::fs::read_to_string("telaneutra-hwdec-device.txt").unwrap_or_default()
}

fn transfer_count() -> u64 {
    std::fs::read_to_string("telaneutra-hwdec-transfers.txt")
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

fn decode_one(
    decoder: &mut telaneutra_decode::Decoder,
) -> Result<telaneutra_decode::DecodedFrame, DecodeError> {
    let mut packet = Packet::new(&[0, 0, 0, 1, 0x67]);
    packet.pts = Some(7);
    decoder.send(Some(packet))?;
    match decoder.receive()? {
        ReceiveOutcome::Frame(frame) => Ok(*frame),
        other => panic!("expected a frame, got {other:?}"),
    }
}

#[test]
fn hwdec_fake_abi_scenarios() {
    if fake_libs().is_none() {
        eprintln!("skipping: cc unavailable to build the fake FFmpeg ABI");
        return;
    }

    // Require + working VAAPI: real hw frame, downloaded to NV12.
    scenario(&[]);
    let mut decoder = open(HwPreference::Require(HwAccel::Vaapi)).expect("hw opens");
    assert_eq!(decoder.hw_active(), Some(HwAccel::Vaapi));
    assert_eq!(decoder.hw_fallback(), None);
    let frame = decode_one(&mut decoder).expect("hw frame");
    assert_eq!(frame.format(), PixelFormat::Nv12);
    assert_eq!(frame.hw_accel, Some(HwAccel::Vaapi));
    assert_eq!(frame.pts_ticks, Some(7));
    assert_eq!(
        (frame.dimensions().width(), frame.dimensions().height()),
        (64, 64)
    );
    let stats = decoder.hw_stats();
    assert!(stats.active && stats.fallback.is_none());
    assert_eq!((stats.hw_frames, stats.software_frames), (1, 0));
    assert!(stats.get_format_calls >= 1);
    assert_eq!(recorded_device(), "/dev/dri/renderD128");
    assert_eq!(
        stats.device.map(|device| device.label),
        Some("/dev/dri/renderD128".to_owned())
    );
    assert_eq!(stats.download_format, Some("nv12"));
    drop(decoder);

    // Require + Vulkan Video surface, same wiring.
    scenario(&["FAKE_HW_VULKAN"]);
    let mut decoder = open(HwPreference::Require(HwAccel::Vulkan)).expect("vulkan opens");
    let frame = decode_one(&mut decoder).expect("vulkan frame");
    assert_eq!(frame.hw_accel, Some(HwAccel::Vulkan));
    assert_eq!(frame.format(), PixelFormat::Nv12);
    drop(decoder);

    // Native download in an unmappable format: preset retry to
    // NV12 on the first frame (two transfers), then the learned
    // preset downloads each later surface exactly once.
    scenario(&["FAKE_TRANSFER_NATIVE_BGRA", "FAKE_RESET_TRANSFERS"]);
    let mut decoder = open(HwPreference::Require(HwAccel::Vaapi)).expect("hw opens");
    let before = 0;
    let frame = decode_one(&mut decoder).expect("preset download");
    assert_eq!(frame.format(), PixelFormat::Nv12);
    assert_eq!(frame.hw_accel, Some(HwAccel::Vaapi));
    assert_eq!(transfer_count() - before, 2, "native + preset retry");
    let before = transfer_count();
    let frame = decode_one(&mut decoder).expect("learned preset download");
    assert_eq!(frame.format(), PixelFormat::Nv12);
    assert_eq!(transfer_count() - before, 1, "learned preset: one transfer");
    drop(decoder);

    // Require failures are typed, never silent software.
    scenario(&["FAKE_HW_DEVICE_FAIL"]);
    assert!(matches!(
        open(HwPreference::Require(HwAccel::Vaapi)),
        Err(DecodeError::HwDeviceFailed { .. })
    ));
    scenario(&["FAKE_HW_NOT_DECLARED"]);
    assert!(matches!(
        open(HwPreference::Require(HwAccel::Vaapi)),
        Err(DecodeError::HwDecodeUnsupported { .. })
    ));
    scenario(&["FAKE_ABI_BROKEN"]);
    assert!(matches!(
        open(HwPreference::Require(HwAccel::Vaapi)),
        Err(DecodeError::HwDecodeUnsupported { .. })
    ));
    scenario(&["FAKE_HW_OPEN_FAIL"]);
    assert!(matches!(
        open(HwPreference::Require(HwAccel::Vaapi)),
        Err(DecodeError::OpenFailed { .. })
    ));

    // Require + hw format never offered: opens, receive refuses the
    // software frame typed and records the reason.
    scenario(&["FAKE_HW_NOT_OFFERED"]);
    let mut decoder = open(HwPreference::Require(HwAccel::Vaapi)).expect("hw opens");
    let mut packet = Packet::new(&[0, 0, 0, 1]);
    packet.pts = Some(7);
    decoder.send(Some(packet)).unwrap();
    assert!(matches!(
        decoder.receive(),
        Err(DecodeError::HwDecodeFailed { .. })
    ));
    assert_eq!(
        decoder.hw_stats().fallback,
        Some(HwFallback::FormatNotOffered)
    );
    drop(decoder);

    // Require + download failure: typed, counted.
    scenario(&["FAKE_TRANSFER_FAIL"]);
    let mut decoder = open(HwPreference::Require(HwAccel::Vaapi)).expect("hw opens");
    let mut packet = Packet::new(&[0, 0, 0, 1]);
    packet.pts = Some(7);
    decoder.send(Some(packet)).unwrap();
    assert!(matches!(
        decoder.receive(),
        Err(DecodeError::HwDownloadFailed { .. })
    ));
    assert_eq!(decoder.hw_stats().download_failures, 1);
    drop(decoder);

    // Prefer fallbacks: explicit reason, software frame delivered.
    for (vars, reason) in [
        (vec!["FAKE_HW_DEVICE_FAIL"], "device"),
        (vec!["FAKE_HW_NOT_DECLARED"], "declared"),
        (vec!["FAKE_ABI_BROKEN"], "abi"),
        (vec!["FAKE_HW_OPEN_FAIL"], "open"),
    ] {
        scenario(&vars);
        let mut decoder = open(HwPreference::Prefer(HwAccel::Vaapi))
            .unwrap_or_else(|e| panic!("prefer falls back ({reason}): {e}"));
        assert_eq!(decoder.hw_active(), None, "{reason}");
        assert_eq!(decoder.hw_fallback(), Some(HwAccel::Vaapi), "{reason}");
        assert!(decoder.hw_stats().fallback.is_some(), "{reason}");
        let frame = decode_one(&mut decoder).expect("software frame");
        assert_eq!(frame.hw_accel, None, "{reason}");
        assert_eq!(frame.format(), PixelFormat::I420, "{reason}");
        assert_eq!(decoder.hw_stats().software_frames, 1, "{reason}");
        drop(decoder);
    }

    // Prefer + hwaccel init failure mid-stream: FFmpeg's retry is
    // observed, frame delivered, fallback counted with its reason.
    scenario(&["FAKE_HW_INIT_FAIL"]);
    let mut decoder = open(HwPreference::Prefer(HwAccel::Vaapi)).expect("hw opens");
    assert_eq!(decoder.hw_active(), Some(HwAccel::Vaapi));
    let frame = decode_one(&mut decoder).expect("fallback frame");
    assert_eq!(frame.hw_accel, None);
    let stats = decoder.hw_stats();
    assert_eq!(stats.fallback, Some(HwFallback::HwInitFailed));
    assert_eq!((stats.hw_frames, stats.software_frames), (0, 1));
    assert_eq!(decoder.hw_active(), None);
    assert_eq!(decoder.hw_fallback(), Some(HwAccel::Vaapi));
    drop(decoder);

    // PreferIntegrated + Vulkan: refused typed, because FFmpeg
    // resolves Vulkan devices by enumerating all of them (loading
    // a sleeping discrete GPU's ICD). Explicit index is the route.
    scenario(&["FAKE_HW_VULKAN"]);
    assert!(matches!(
        open_with(
            HwPreference::Require(HwAccel::Vulkan),
            HwDevicePolicy::PreferIntegrated
        ),
        Err(DecodeError::HwDecodeUnsupported { .. })
    ));
    let mut decoder = open_with(
        HwPreference::Prefer(HwAccel::Vulkan),
        HwDevicePolicy::PreferIntegrated,
    )
    .expect("prefer falls back");
    assert!(matches!(
        decoder.hw_stats().fallback,
        Some(HwFallback::Unsupported(_))
    ));
    let frame = decode_one(&mut decoder).expect("software frame");
    assert_eq!(frame.hw_accel, None);
    drop(decoder);

    // PreferIntegrated + VAAPI: sysfs scan decides. With an
    // integrated-class render node the fake device creation must
    // receive exactly that node; without one, typed fallback and
    // the default device is never opened.
    scenario(&[]);
    let devices = telaneutra_decode::scan_drm_devices();
    match telaneutra_decode::select_integrated(&devices) {
        Some(chosen) => {
            let mut decoder = open_with(
                HwPreference::Require(HwAccel::Vaapi),
                HwDevicePolicy::PreferIntegrated,
            )
            .expect("integrated hw opens");
            assert_eq!(recorded_device(), chosen.render_node.display().to_string());
            assert_eq!(
                decoder.hw_stats().device.map(|device| device.label),
                Some(chosen.label())
            );
            let frame = decode_one(&mut decoder).expect("hw frame");
            assert_eq!(frame.hw_accel, Some(HwAccel::Vaapi));
            drop(decoder);
        }
        None => {
            assert!(matches!(
                open_with(
                    HwPreference::Require(HwAccel::Vaapi),
                    HwDevicePolicy::PreferIntegrated
                ),
                Err(DecodeError::HwDecodeUnsupported { .. })
            ));
            let mut decoder = open_with(
                HwPreference::Prefer(HwAccel::Vaapi),
                HwDevicePolicy::PreferIntegrated,
            )
            .expect("prefer falls back");
            assert_eq!(
                decoder.hw_stats().fallback,
                Some(HwFallback::NoIntegratedDevice)
            );
            let frame = decode_one(&mut decoder).expect("software frame");
            assert_eq!(frame.hw_accel, None);
            assert_eq!(decoder.hw_stats().software_frames, 1);
            drop(decoder);
        }
    }

    // The licensing gate is not weakened for hw: a GPL fake build is
    // refused before any decoder (hw or software) opens.
    scenario(&["FAKE_GPL"]);
    let (avcodec, avutil) = fake_libs().unwrap();
    assert!(matches!(
        Ffmpeg::load_from(&avcodec, &avutil),
        Err(DecodeError::LicenseRejected {
            reason: LicenseRejection::Gpl,
            ..
        })
    ));

    scenario(&[]);
    let _ = std::fs::remove_file("telaneutra-hwdec-device.txt");
    let _ = std::fs::remove_file("telaneutra-hwdec-transfers.txt");
}
