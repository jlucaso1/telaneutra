# telaneutra-player

Playback pipeline glue for telaneutra: source range reader
(`telaneutra-source`) -> Matroska demux (`telaneutra-video`) -> decoder trait
(`telaneutra-decode` FFmpeg adapter or fakes) -> vsync scheduler and
audio-master clock (`telaneutra-video`) -> present ticket/feedback.

Typestate playback (`Idle`/`Buffering`/`Playing`/`Paused`/`Seeking`)
with generations invalidating stale present feedback, buffer
thresholds in seconds (startup/resume/seek/target), explicit
hardware-to-software fallback (event + metric, including mid-stream
recovery), and subtitle track selection.

Standalone workspace for now (not a root workspace member):

```sh
forge test --manifest-path crates/telaneutra-player/Cargo.toml
```
