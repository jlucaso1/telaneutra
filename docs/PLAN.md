# Plan

Neutral client: no bundled content, no preinstalled or curated third-party
addons. Addons are installed only from user-provided URLs. Account sign-in
is optional and local-first state works without it.

## Phases

- P0 contracts: typed domain, addon protocol containment, range/sparse
  readers with deadline piece picking, frame lease + present feedback,
  Matroska demux, risco shell. Gate: workspace tests + CI green.
- P1 player: FFmpeg LGPL selective decode (dynamic, decode-only), hardware
  zero-copy where available with explicit fallback, audio master clock,
  subtitles, library/continue-watching, account sync.
- P2 streaming: torrent engine behind trait (benchmark decides), debrid
  HTTPS direct, HDR10/HLG, overlay/scanout eligibility, TV focus.
- P3 ecosystem: signed WASM addons with capabilities, sync E2EE option,
  store-safe SKU without stream addons/torrent.

## Performance gates

Cold start, scroll frame p99, catalog first result, torrent/debrid TTFF and
seek p50/p95, stalls/hour, copies/frame, RSS/binary size, zero telemetry
by default. Measured on the same device/network/addons as any comparison.
