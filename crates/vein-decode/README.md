# vein-decode

Decode-only FFmpeg binding for veinstream. FFmpeg is **dlopen'ed at
runtime** (`libloading` is the only link-time dependency besides
vein-video): building needs no FFmpeg headers, pkg-config, or
libraries, and a missing library is a typed error at load time.

## Licensing gate

`Ffmpeg::load()` probes `avcodec_configuration()` /
`avcodec_license()` and refuses `--enable-gpl` and
`--enable-nonfree` builds before any decoder opens. Distro FFmpeg is
usually GPL and will be refused; ship a selective LGPL decode build
instead, e.g.:

```sh
./configure --prefix=/opt/vein-ffmpeg --enable-shared --disable-static \
  --disable-programs --disable-doc --disable-avdevice --disable-avfilter \
  --disable-avformat --disable-swscale --disable-swresample \
  --disable-encoders --disable-muxers --disable-demuxers \
  --disable-parsers --disable-bsfs --disable-protocols \
  --disable-filters --disable-indevs --disable-outdevs \
  --enable-decoder=h264,hevc,av1,vp9 \
  --enable-hwaccel=h264_vaapi,hevc_vaapi,av1_vaapi,vp9_vaapi
# never: --enable-gpl, --enable-nonfree
```

Point the loader at it with `VEIN_AVCODEC_PATH` / `VEIN_AVUTIL_PATH`,
or `Ffmpeg::load_from(avcodec, avutil)`. Without those, versioned
system sonames are tried newest first.

## Scope

- Decoders: H.264, HEVC, AV1, VP9 (looked up by name).
- Frames: NV12/P010 direct, `yuv420p` → I420, planar 10-bit → P010,
  copied into owned vein-video `FrameLayout` allocations.
- Hwaccel (VAAPI/Vulkan/D3D11VA): probed and declared per decoder
  (`AVCodecHWConfig` enumeration + optional device creation), not yet
  used for decode; `HwPreference::Prefer` falls back explicitly,
  `Require` fails typed.
- ABI: known avcodec/avutil major pairs, FFmpeg 4.4–9.x; only stable
  struct prefixes are read directly.
