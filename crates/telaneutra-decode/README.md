# telaneutra-decode

Decode-only FFmpeg binding for telaneutra. FFmpeg is **dlopen'ed at
runtime** (`libloading` is the only link-time dependency besides
telaneutra-video): building needs no FFmpeg headers, pkg-config, or
libraries, and a missing library is a typed error at load time.

## Licensing gate

`Ffmpeg::load()` probes `avcodec_configuration()` /
`avcodec_license()` and refuses `--enable-gpl` and
`--enable-nonfree` builds before any decoder opens. Distro FFmpeg is
usually GPL and will be refused; ship a selective LGPL decode build
instead, e.g.:

```sh
./configure --prefix=/opt/telaneutra-ffmpeg --enable-shared --disable-static \
  --disable-programs --disable-doc --disable-avdevice --disable-avfilter \
  --disable-avformat --disable-swscale --disable-swresample \
  --disable-encoders --disable-muxers --disable-demuxers \
  --disable-parsers --disable-bsfs --disable-protocols \
  --disable-filters --disable-indevs --disable-outdevs \
  --enable-decoder=h264,hevc,av1,vp9,aac,ac3,eac3,dca,opus,flac,mp3 \
  --enable-vaapi --enable-vulkan \
  --enable-hwaccel=h264_vaapi,hevc_vaapi,av1_vaapi,vp9_vaapi,\
h264_vulkan,hevc_vulkan,av1_vulkan,vp9_vulkan
# never: --enable-gpl, --enable-nonfree
```

Point the loader at it with `TELANEUTRA_AVCODEC_PATH` / `TELANEUTRA_AVUTIL_PATH`,
or `Ffmpeg::load_from(avcodec, avutil)`. Without those, versioned
system sonames are tried newest first.

## Scope

- Decoders: H.264, HEVC, AV1, VP9 (looked up by name). The same
  build serves telaneutra-audio, whose decode set is AAC, AC-3,
  E-AC-3, DTS (`dca`), Opus, FLAC and MP3 — all LGPL native
  decoders, included in the configure line above.
- Frames: NV12/P010 direct, `yuv420p` → I420, planar 10-bit → P010,
  copied into owned telaneutra-video `FrameLayout` allocations.
- Hwaccel (VAAPI/Vulkan Video, any accel declared with a
  device-context config): real GPU decode. Device context created
  and installed, `get_format` chooses the surface format, surfaces
  download explicitly to NV12/P010 (`DecodedFrame::hw_accel` marks
  them; telaneutra-video has no GPU lease type, so no zero-copy is
  pretended). The `AVCodecContext` hw slots are discovered at
  runtime and fail closed — no hard-coded header offsets.
  `HwPreference::Prefer` falls back to software with the reason and
  per-frame counters in `Decoder::hw_stats()`; `Require` succeeds
  only with real hw frames and fails typed otherwise, including
  mid-stream fallback. See `docs/hwdec.md` for the ABI discovery,
  local probe evidence, and what only real hardware can prove.
- ABI: known avcodec/avutil major pairs, FFmpeg 4.4–9.x; only stable
  struct prefixes are read directly.
