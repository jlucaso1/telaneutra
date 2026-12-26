# Torrent TTFF: why Stremio feels slow and qBittorrent fast in the "same swarm"

Status: research + harness design (2026-12-26). No crate was edited
to produce this document. Third-party numbers are labeled by evidence
level; what is inference is stated as inference. The benchmark below is
the instrument for turning the hypotheses into an engine/tuning decision.

## TL;DR

1. **"Same swarm" is almost never the same experiment.** The same
   `infoHash` does not imply the same set of connected peers, the same
   instant, the same metadata, the same `fileIdx`, the same cache, the
   same reachable port, the same upload (reciprocity/choke), or the same
   download objective. qBittorrent optimizes *aggregate throughput of any
   piece*; the player optimizes *the next pieces in order, before a
   deadline*. A client can be downloading at 50 MB/s in rare pieces and
   still not have piece 0.
2. **There is a documentable hard ceiling in Stremio's Default profile.**
   In dumps of `server-settings.json` from the default profile (server
   4.19/4.20.8) there appear `btMaxConnections: 55`,
   `btHandshakeTimeout: 20000`, `btRequestTimeout: 4000`,
   `btDownloadSpeedSoftLimit: 2621440` B/s (2.5 MiB/s ≈ 21 Mbps) and
   `btDownloadSpeedHardLimit: 3670016` B/s (3.5 MiB/s ≈ **29 Mbps**),
   `btMinPeersForStable: 5`. The soft limit, according to Stremio's
   official blog, **stops peer discovery** when reached (if
   `btMinPeersForStable` is satisfied); the hard limit is the speed
   ceiling. That is: on Default, a 40–80 Mbps 4K stream *cannot* stay
   ahead of the playhead, however good the swarm is — and discovery turns
   off early, with few peers. A download plateau glued to ~29 Mbps is
   this profile's fingerprint.
3. **qBittorrent starts from a different baseline**: mature libtorrent,
   reported defaults of 500 global connections / 100 per torrent,
   DHT+PEX+LSD on, TCP+µTP, no speed limit, a warm session (DHT, peers,
   metadata and resume already resolved from previous runs) and, often,
   an open port/UPnP. Comparing Stremio's cold TTFF with qBittorrent's
   warm download is comparing different starts.
4. **Pure sequential is suboptimal for streaming** — libtorrent's own
   documentation says so: piece 0 can get stuck on a slow peer while
   fast peers receive later pieces. The right mechanism is
   *time-critical with per-piece deadlines* (`set_piece_deadline`): the
   most urgent blocks occupy the best queue slots of every peer, with an
   adaptive timeout and duplication (busy requests) when a piece is late.
   The picker that already exists in
   `crates/telaneutra-source/src/picker.rs` (head/tail/critical/
   lookahead/background zones + bitrate-based deadlines) is headed in
   the right direction; what is missing is the engine actually honoring
   deadlines — and that is exactly where libtorrent and rqbit differ
   (see §5).
5. **telaneutra's superior solution is not "more connections"**, it is
   removing stages: a warm, persistent session, parallel discovery from
   all sources, budgeted speculative prefetch (metadata + head/tail)
   before the click, in-process reading with no HTTP loopback hop, a
   deadline picker with a window adaptive to piece size/bitrate, and
   local per-stage telemetry so the user can see *where* they are
   waiting. Details in §6.

## 1. TTFF decomposition (where the time goes)

TTFF is not one number, it is a sum of stages with different owners.
Without a timestamp per stage, any Stremio×qBittorrent comparison is
anecdote.

```text
t0 click
 ├─ t1 stream resolved (addon replied; infoHash/fileIdx/sources known)
 ├─ t2 engine/session ready (streaming server process up, settings)
 ├─ t3 first peer discovered (tracker | DHT | PEX | LSD | peer cache)
 ├─ t4 first peer connected + handshake (TCP/µTP, MSE, extended handshake)
 ├─ t5 metadata complete (magnet/infoHash only: BEP 9 ut_metadata) ─┐
 ├─ t6 file selected (fileIdx resolved; geometry known)────────────┘
 ├─ t7 first useful unchoke (peer that has head/tail and unchokes us)
 ├─ t8 first block received
 ├─ t9 first verified (hash) head piece
 ├─ t10 head+tail present → demux probe can open (moov/cues/index)
 ├─ t11 player initial buffer reached (threshold of seconds/bytes)
 └─ t12 first frame presented  ← perceived TTFF
```

Observations that change the diagnosis:

- qBittorrent has normally **already passed t3–t6** when the user looks
  at the speed: it was opened earlier, the torrent was added with a
  `.torrent` or a magnet with trackers, the DHT is already bootstrapped
  and resume already validated what was on disk. Stremio, in the typical
  flow, starts at cold t0 on every play (engine created on demand by the
  streaming server, discovery from zero).
- t10→t12 is not torrent: it is the player. The demux probe reads the
  head, jumps to the tail (index/`moov`), comes back; then the player
  requires a buffer threshold before the first frame and may transcode
  (HLS/ffmpeg) if the format is not "web ready". A fast torrent with a
  slow transcode looks like a "slow torrent".
- The piece is the verification unit: with 4–16 MiB pieces (common in
  large releases), t9 requires downloading the whole piece and checking
  the hash before exposing any byte to the demux — even if the first
  64 KiB arrived in 200 ms. Minimum TTFF ≈ time of the largest critical
  piece ÷ useful goodput on it.

## 2. Causes, one by one

### 2.1 Peer discovery: trackers, DHT, PEX, LSD

Four sources with very different latencies and coverage:

| Source | How it works | Typical latency | Typical failure in the Stremio flow |
|---|---|---|---|
| Trackers (UDP/HTTP) | announce → peer list | 1 RTT + DNS; fast if the tracker replies | addon delivers few/no `sources`; dead/slow tracker; tiers tried serially |
| DHT (BEP 5/32) | iterative Kademlia `get_peers` lookup | seconds if the routing table is cold; sub-second warm | cold bootstrap every session; no node persistence; UDP blocked/filtered |
| PEX (BEP 11) | `ut_pex` gossip with already-connected peers | only after the first connection; ~60 s deltas | does not help at startup; forbidden on private torrents (BEP 27) |
| LSD (BEP 14) | multicast on the LAN | instant, LAN only | irrelevant outside the home; may find the user's own qBittorrent |

Fine points:

- In Stremio's addon protocol, the torrent stream is `infoHash` +
  optional `fileIdx` + optional `sources` (`tracker:<url>`,
  `dht:<hash>`). If the addon delivers poor `sources` (or no tracker,
  relying on DHT), Stremio discovers slowly even in a healthy swarm —
  while the same torrent in qBittorrent, added via a full magnet or
  `.torrent`, has the release's tracker list. **This alone explains many
  "same swarm" cases.**
- Stremio's soft limit (§TL;DR) **turns discovery off** on reaching
  ~21 Mbps with ≥5 peers: the peer set freezes early, possibly with
  mediocre peers, and there is no replacement when they choke/drop.
  qBittorrent keeps discovering and doing *peer turnover* (drops the
  worst, dials new ones).
- Private torrent (`private` flag): DHT/PEX/LSD forbidden by spec;
  tracker only. If the streaming client is not on the private tracker's
  allowlist or does not send a passkey, it gets zero peers — while
  qBittorrent (approved client, passkey in the announce) flies. It is
  not slowness, it is exclusion.
- IPv6: a modern swarm has many v6-only or v6-preferring peers; a client
  without DHT v6 (BEP 32) / without a v6 listen sees a smaller, slower
  subset.

### 2.2 Connections, handshake, µTP vs TCP, NAT

- **Connection ceiling**: 55 (Stremio default) vs 100/torrent
  (qBittorrent). Fewer connections ⇒ fewer chances of a fast unchoke and
  less piece diversity; in a thin swarm (few seeds), every slot counts.
- **Slots stuck in handshake**: with a `btHandshakeTimeout` of 20 s,
  dead/NATed peers occupy connection slots for a long time if the
  implementation does not do *connection racing* (dials many in parallel,
  keeps those that reply, cancels the rest). In a public swarm, a large
  fraction of announced addresses is dead or unreachable; whoever dials
  serially or with a low half-open count loses precious TTFF seconds.
- **Inbound reachability**: qBittorrent with a forwarded port/UPnP
  receives inbound connections (including from peers behind NAT that can
  only dial out). The typical streaming server has no open port ⇒
  outbound connections only, a smaller and biased subset of the swarm.
- **µTP (BEP 29, LEDBAT)**: congestion control that yields to
  "foreground" traffic. On a link with bufferbloat or competing with its
  own TCP download, µTP can deliver far less than TCP; in exchange it
  crosses some NATs and does not destroy the home's latency. A TCP-only
  client loses µTP-only peers; a client that always prefers µTP can be
  slow on a congested link. libtorrent has `mixed_mode_algorithm` to
  balance TCP/µTP; simple engines do not have that knob.
- **Reciprocity/choke**: seeds and leechers unchoke whoever uploads most
  to them (tit-for-tat + optimistic unchoke). A streaming client that
  downloads only the playhead window, uploads little and disconnects on
  closing the player is a worse swarm citizen than a qBittorrent that
  has been seeding for hours. In a swarm without plentiful seeds, that
  becomes TTFF.

### 2.3 Piece picker: rarest-first vs sequential vs deadline

Three strategies, three objectives:

- **Rarest-first** (download default): maximizes swarm health and
  aggregate throughput; useless for TTFF (piece 0 can be the last).
- **Sequential** (`sequential_download` in libtorrent; qBittorrent
  exposes it as "Download in sequential order" + "first and last pieces
  first"): pieces in index order. Simple and keeps queues full, but, in
  the words of the libtorrent docs, it is suboptimal for streaming: the
  critical piece may be requested from a slow peer while fast peers work
  on future pieces — per-peer *head-of-line blocking*. It also hurts the
  swarm if everyone does it (everyone wants the same pieces, nobody has
  rare pieces to trade).
- **Time-critical/deadline** (`set_piece_deadline`): each piece has a
  deadline; the engine orders pieces by deadline and peers by estimated
  *download queue time* (outstanding bytes ÷ the peer's estimated rate),
  requests the most urgent blocks from the peers that deliver sooner,
  ignores the worst 10%, and duplicates requests (busy requests) when a
  piece passes the mean download time + deviation. It is the mechanism
  designed for streaming; sequential is its poor substitute.

Practical corollaries:

- **Too wide a window dilutes bandwidth** (zero-sum, libtorrent docs):
  "any block you request that is not urgent takes away bandwidth from
  urgent pieces". Requesting 32 pieces of 4 MiB at once (128 MiB in
  flight) with 20 Mbps useful means piece 0 competes with 127 MiB of
  future. TTFF wants a narrow critical window and staggered deadlines
  (piece *i* due at `i × piece_time`), not "everything due now".
- **Head+tail first, but without stealing from the head**: the demux
  needs both ends; the tail should have a slightly looser deadline than
  the head so as not to delay the first frame when the index is not
  blocking (MKV with cues at the end vs MP4 with `moov` at the end have
  different urgencies — the demux knows, not the generic picker).
- **Duplication/endgame**: without re-requesting critical-piece blocks
  from another peer after an adaptive timeout, a single slow peer holds
  the frame. With overly aggressive duplication, bandwidth becomes
  redundancy. The right point is measured (§7), not guessed.
- **The block is 16 KiB**; per-peer pipelining (`request_queue_time`,
  `max_out_request_queue`) decides whether a fast peer starves waiting
  for requests. An engine with a shallow per-peer queue does not saturate
  a fast, high-RTT peer.

### 2.4 Cache, disk and verification

- Default cache of **2 GiB** in Stremio: a movie larger than that evicts
  the beginning while downloading the end; seeking back re-downloads.
  "No caching" forces a re-download on every seek/resume. Cache on slow
  disk (TV, USB HDD, card) becomes a write/read and hash bottleneck.
- **Verification on open**: engines based on `torrent-stream` verify
  pieces already on disk (SHA-1 of everything) before `ready`, unless
  `verify: false`. Reopening a partially cached title can cost seconds
  of hashing before any peer — invisible to the user, who only sees a
  spinner.
- Fastresume: qBittorrent/libtorrent and rqbit have resume that avoids
  rehashing; a client without resume pays the full hash on every open.
- Piece cache in RAM vs disk: serving the player from RAM eliminates
  disk seeks and copies; but RAM is the scarce resource on a TV. The
  current telaneutra-source design (byte-capped LRU, head/tail pinned,
  64 MiB default) is the right compromise for desktop; TV wants a
  smaller cap and spill to disk.

### 2.5 Prefetch, streaming server and player

- Stremio interposes a **streaming server** (Node process, port 11470)
  between engine and player: torrent → HTTP Range → player. Each player
  seek becomes a Range request; each Range becomes a piece selection;
  engine/stream cleanup timeouts can drop the session between pauses.
  The hop itself (loopback) is cheap; the cost is the *granularity and
  timing* of the player's requests: players request in bursts, probe
  head/tail, and only then read sequentially. If the engine only reacts
  to the current Range with no lookahead of its own, the buffer never
  grows beyond what the player asked for.
- **The player's buffer threshold** dominates perceived TTFF in a good
  swarm: if the player requires X seconds before presenting, TTFF ≥ the
  time to download X seconds of media, even with piece 0 instant.
- **Transcode**: unsupported format ⇒ ffmpeg in the middle; TTFF becomes
  probe time + first HLS segment, and seek becomes re-transcode.
  Comparing with qBittorrent+local mpv (direct decode) is unfair to the
  torrent.
- **Speculative prefetch** is the lever Stremio does not use and
  telaneutra can: on the detail screen/hover, already resolve metadata
  and download head/tail of the 1–3 most likely streams, with a budget
  and cancellation. Perceived TTFF can fall to ~demux+buffer time if the
  click confirms the prediction. Cost: wasted bandwidth/disk and swarm
  exposure before play — it must be opt-in/budgeted and never for a
  private torrent.

### 2.6 `fileIdx`, season packs and geometry

- Without `fileIdx`, the protocol rule is **largest file in the
  torrent**. In a season pack, that can be another episode; with a wrong
  `fileIdx` from the addon, the client faithfully downloads the wrong
  file and the player waits for pieces that are not the video's (or
  plays the wrong episode "fast").
- Pieces belong to the whole torrent, not the file: a file in the middle
  of the pack has an offset; boundary pieces contain bytes from the
  neighboring file. A picker in file coordinates must translate (the
  current `SparseReader` already does: local indices +
  `first_piece`/`shift` at the engine edge).
- If the engine selects the whole torrent (all files) instead of only
  the played file, bandwidth leaks to other episodes/extras. qBittorrent
  with a single prioritized file has no such leak; a misconfigured
  streaming server does.
- `fileMustInclude` (regex) and "largest video" heuristics are a
  fallback, not truth: when metadata arrives and the `fileIdx` does not
  match a plausible video file, the right thing is to fail fast and try
  the next stream, not wait for the player timeout.

### 2.7 Metadata (magnet/infoHash-only)

- With only an `infoHash`, there is no file list, sizes or piece length
  until the metadata is downloaded via BEP 9 (`ut_metadata`, 16 KiB
  blocks) from some peer — which must be discovered and connected first.
  Large metadata (a pack with thousands of files) = hundreds of blocks;
  a peer that rejects (`reject`) or vanishes midway restarts the clock.
- qBittorrent with a `.torrent` skips this whole phase. A magnet with
  good trackers resolves metadata in ~1 s; a bare infoHash with a cold
  DHT can take tens of seconds — and the user attributes it all to "slow
  download".
- A metadata cache per infoHash (persistent) eliminates t5 on replays and
  on switching streams of the same release. It is cheap and Stremio does
  not expose it as a guarantee.

### 2.8 Summary table: defaults that explain the pain

Stremio values: published `server-settings.json` dumps (default profile,
server 4.19–4.20.8; "fast" and "ultra_fast" from published configs with
those profiles — treat as order of magnitude, not as a closed current
spec). qBittorrent: reported defaults checked against 5.2.4/5.3.1 by
recent guides; confirm on the benchmark's pinned version.

| Knob | Stremio Default | Stremio Fast* | Stremio Ultra Fast* | qBittorrent default |
|---|---|---|---|---|
| Max connections | 55 | 200 | 400 | 500 global / 100 per torrent |
| Soft limit (stops discovery) | 2.5 MiB/s (~21 Mbps) | 4 MiB/s | 8 MiB/s | — (does not stop discovery) |
| Download hard limit | 3.5 MiB/s (~29 Mbps) | 37.5 MiB/s (~315 Mbps) | 75 MiB/s (~629 Mbps) | unlimited |
| Min peers for stable | 5 | 10 | 10 | — |
| Handshake timeout | 20 s | 20 s | 25 s | libtorrent (adaptive) |
| Request timeout | 4 s | 4 s | 6 s | libtorrent (adaptive per piece) |
| Cache | 2 GiB | 2 GiB | 2 GiB | whole disk, fastresume |
| Picker | selection by Range (torrent-stream) | same | same | rarest-first; sequential optional |
| Session | on-demand engine | same | same | warm, persistent DHT |

\* Fast/Ultra Fast profiles per published configs; the point is not the
exact number, it is that **Default is an economy profile** (bandwidth,
connections, TV RAM) being compared with a download client with no
ceiling.

## 3. Why qBittorrent "wins" even without sequential

1. It measures something else: aggregate instantaneous speed and % of the
   torrent. Rarest-first saturates the link with any piece; the user
   sees high MB/s even without any piece playable in order.
2. When the user opens the partial file in the player, minutes of warm
   download have already passed; head/tail have probably already arrived
   (with "first and last pieces first", certainly).
3. Warm session + open port + accumulated upload = better unchokes.
4. No 29 Mbps ceiling, no discovery stop, with 100 connections/torrent.
5. libtorrent: picker, adaptive timeouts, peer turnover, µTP+TCP,
   fastresume, disk cache mature for 15+ years.

Conclusion: telaneutra's target is not "beat qBittorrent's MB/s number",
it is **better TTFF/seek/stall than Stremio in the same swarm and no
worse than a libtorrent well driven by deadlines** — with sequential
qBittorrent as a sanity reference, not as a theoretical ceiling.

## 4. Candidate engines

### 4.1 libtorrent (C++, via FFI)

- For: complete time-critical `set_piece_deadline` (per-peer queue,
  adaptive timeout, busy requests), DHT/PEX/LSD/µTP/IPv6, v1+v2/hybrid,
  fastresume, file priorities, `sequential_download` if wanted, alerts
  for fine telemetry. It is qBittorrent's engine: benchmarking against
  it isolates *policy* (deadlines) from *engine*.
- Against: a large C++ dependency (binary, multiplatform build, unsafe
  FFI at the edge), a huge settings_pack that is easy to tune wrong, BSD
  license (ok), and the risk of importing complexity the project avoids.
  Existing Rust bindings vary in maintenance — evaluate pinning/forking a
  thin one of our own.
- Role in the benchmark: **reference ceiling** and a real candidate.

### 4.2 rqbit / librqbit (Rust)

- For: pure Rust, streaming with Range seek already existing, declared
  BEPs include DHT (5/32), PEX (11), metadata (9), LSD (14), UDP tracker
  (15), private (27), µTP (29), file selection in magnet (53);
  `SessionOptions` exposes DHT, trackers, listen, connect, `peer_limit`,
  fastresume, rate limits. Aligns with the current comment in
  `crates/telaneutra-source/src/torrent.rs` ("librqbit is the planned
  adapter").
- Against/limits to verify in the pinned version: **sequential download
  is the default and the only declared option**; there is no public
  per-piece deadline API comparable to libtorrent's — streaming
  prioritization is internal (stream pieces are prioritized) and the
  order between files is by file priority, not by our picker's
  zone/deadline. That is: our pure picker (head/tail/critical/lookahead/
  background, critical duplication) **cannot be honored** by a thin
  adapter over the current public API; either we accept rqbit's
  internal policy, or we contribute/fork a priority hook, or the
  `TorrentEngine` trait changes contract. Also: v1 only (declared in old
  versions; confirm v2 in the pinned one), the repo's own license (read
  before redistributing).
- Role in the benchmark: a real candidate for Rust ergonomics; it must
  prove TTFF/seek without exposed deadlines.

### 4.3 qBittorrent (reference, not a candidate)

- libtorrent + UI + download defaults. In the benchmark it enters
  headless (`qbittorrent-nox`, WebAPI) in two modes: sequential+first/
  last (what the user would do) and rarest-first (throughput control).
  If telaneutra with deadlines does not beat sequential qBittorrent on
  TTFF/seek in the controlled swarm, the policy is wrong — not the
  engine.

### 4.4 Stremio streaming server (reference for the pain)

- If available in the test environment, it enters as the "current state"
  reference in the Default and Ultra Fast profiles, via HTTP Range as
  the real player does. It is not a candidate; it is the baseline the
  user feels. Current internals are closed: treat it as a measured black
  box, not as a spec.

## 5. What telaneutra-source already has (and what is missing at the edge)

Already exists, in files not necessarily wired into `lib.rs` yet:

- `picker.rs`: a pure, deterministic picker — Head/Tail/Critical/
  Lookahead/Background zones, bitrate-based deadlines
  (`now + (piece_start − playhead)/bitrate`), rarest-first background
  with zero availability last, duplication only critical/old/near-
  deadline, defaults: head/tail 2 pieces, critical 10 s, lookahead 60 s,
  fallback 8/32 MiB, `max_inflight` 32, duplicate after 3 s, slack 5 s,
  max 2 copies.
- `sparse.rs`: `SparseReader` over verified pieces, bitmap+byte-capped
  LRU (64 MiB default), head/tail pinned, seek with generation +
  cancellation, file→torrent translation at the edge.
- `torrent.rs`: `TorrentEngine` trait — only verified pieces exposed,
  advisory deadlines, critical duplication, best-effort cancellation.

Criticisms the benchmark must confirm/refute:

1. `max_inflight: 32` pieces is a huge window with 4–16 MiB pieces
   (128–512 MiB in flight): it dilutes bandwidth and delays the critical
   piece (zero-sum). Inflight should derive from
   `min(critical_window_bytes, estimated BDP)` and the piece length, not
   be a constant.
2. Head/tail and the piece at the playhead with deadline `now` flatten
   urgency: deadlines staggered by piece time
   (`deadline_i = now + i·T_piece`) concentrate bandwidth on the first
   piece and improve t9/t12.
3. Duplicating only after a fixed 3 s is slow when the average piece
   arrives in 300 ms and aggressive when it arrives in 10 s: the timeout
   must be adaptive (mean + deviation of piece time, like libtorrent)
   with a floor/ceiling.
4. Rarest-first background should only spend bandwidth with a healthy
   buffer (e.g. buffered_ahead > lookahead/2 and goodput > 1.5× bitrate);
   otherwise it is stealing bandwidth from the playhead.
5. The trait does not expose: asynchronous metadata/cache, discovery
   sources (trackers/DHT/known peers), file selection/priorities,
   per-peer/transport statistics, connection limits, or stage events
   (t3–t9). Without that, neither TTFF telemetry nor tuning is possible.
   A proposed contract extension is in §6.3 — design, not a crate edit.

## 6. telaneutra's superior solution

Principle: **remove stages and waits, not just speed up the download.**

### 6.1 Warm session, parallel discovery, budgeted prefetch

- One torrent session per process (not per play): DHT with a persisted
  routing table, peer/tracker/metadata cache per infoHash, TCP+µTP
  listen with opt-in UPnP/NAT-PMP, IPv4+IPv6.
- On resolving a title's streams, register candidates; on the detail
  screen (or prolonged hover/focus), budgeted speculative prefetch of
  the top-N: metadata + head/tail only, with a bandwidth/disk ceiling,
  cancellation on leaving the screen, never on a private torrent, and
  respect for metered networks. This moves t3–t10 to before the click.
- Fully parallel discovery: all trackers of all tiers at the same time
  (not serially), immediate DHT `get_peers`, LSD, cached peers dialed
  right away; PEX feeds replacement. Stop discovery by *target buffer
  reached*, never by a soft-limit-style speed ceiling.
- Connection racing: fan-out dialing (generous half-open), handshake
  with a short *attempt* timeout (e.g. 5–8 s) while keeping attempts in
  flight, keep the first ones that complete the extended handshake and
  have useful pieces; continuous peer turnover dropping choked/useless
  peers.

### 6.2 Deadline picker, adaptive window, in-process reading

- Keep the pure picker as policy; the engine (libtorrent) executes
  deadlines or (rqbit) receives equivalent priorities if the hook
  exists. Zones and staggered deadlines; critical window =
  `max(2 pieces, bitrate × 5–10 s)` bounded in bytes; lookahead grows
  only with bandwidth headroom; background only with a full buffer.
- No HTTP hop: the demux reads from the in-process
  `RangeReader`/`SparseReader`. Demux probing becomes explicit head/tail
  requests with deadlines, not Range requests the engine must
  reinterpret. Seek = new generation + immediate cancellation of the old
  deadlines (already designed).
- Only verified pieces to the demux (current contract). *Partial-piece
  streaming* (delivering blocks before the hash) would cut t9, but
  breaks the integrity contract and can feed garbage to the decoder;
  only reconsider with proof of a large gain in the benchmark and
  decoder isolation — default: no.
- Cache: RAM LRU for the hot window + disk spill with fastresume and
  metadata cache; per-platform cap (desktop ≥ 512 MiB–2 GiB configurable,
  TV smaller), head/tail pinned, eviction that never evicts the playhead
  window. "No caching" must not mean re-downloading on every seek within
  the session.
- Citizen upload: serve pieces from the window/cache with reasonable
  slots while playing (reciprocity improves unchoke); stop on close,
  without hidden seeding.

### 6.3 Required engine contract (design)

Beyond the current trait, the adapter must expose — in a typed way and
without leaking the engine upward:

```text
add(info_hash, sources{trackers, dht_nodes, peers}, file_idx|file_must_include)
metadata() -> Pending | Ready{files, piece_len}   // with persistent cache
select_file(idx) / set_file_priorities(...)
request(pieces[{idx, deadline, duplicate}], generation) / cancel(generation)
availability() -> per-piece counts (background rarest-first)
stats() -> peers{connected, unchoked, by_source, by_transport},
           rates{down, up, redundant}, stage_timestamps{t3..t9}
set_limits(connections, half_open, upload_slots, rate_caps?)
events: MetadataReady, PeerConnected, FirstUnchoke, PieceVerified(idx)
```

If the chosen engine does not honor `deadline`/`duplicate`, that must be
explicit in the type (capability), not a comment — so the picker adapts
the window instead of pretending to have control it does not have.

### 6.4 Telemetry the user sees

Diagnostic overlay (opt-in): current stage ("looking for peers via DHT",
"metadata 62%", "waiting for the initial piece — 14 peers, 3 unchoked"),
buffered-ahead in seconds, goodput vs bitrate, and the likely cause when
it stalls (few peers / profile ceiling / metadata / transcode). Half of
the "slow Stremio" pain is a spinner with no explanation; the other half
is the 29 Mbps ceiling.

## 7. Tuning: connections and deadlines (values to test, not dogma)

Profiles proposed as benchmark starting points; the final default comes
from the data, per platform.

| Knob | Desktop (starting point) | TV / weak network | Why |
|---|---|---|---|
| Connections/torrent | 100–200 | 55–100 | unchoke diversity without crushing router/CPU |
| Half-open / racing | 50–100 attempts in flight | 25–50 | dead peers do not occupy a slot |
| Handshake timeout (attempt) | 5–8 s | 8–12 s | high RTT exists; a stuck slot must not |
| Request timeout | adaptive: mean piece + ½ deviation, floor 2 s ceiling 15 s | same | fixed 4 s is short for a large piece, long for a small piece |
| Upload slots | 4–8/torrent, rate-based if available | 2–4 | reciprocity without saturating the uplink |
| Download rate cap | none; stop discovery by target buffer | optional user cap | Stremio-style soft limit is the anti-pattern |
| Critical window | bitrate×8 s, min. 2 pieces, max. 64 MiB | bitrate×12 s | absorbs jitter without diluting |
| Lookahead | bitrate×60 s with bandwidth headroom | bitrate×45 s | buffer grows only if bandwidth is spare |
| Deadlines | staggered: `now + i·(piece_bytes/bitrate)`; tail = head + 1–2 s | same | concentrates on the first piece |
| Duplication | after adaptive timeout, max. 2–3 copies, critical only | max. 2 | rescues head-of-line without large redundancy |
| `max_inflight` | derived: critical_window_bytes/piece_len + margin | same | constant 32 dilutes with a large piece |
| Background | only if buffered > lookahead/2 and goodput > 1.5×bitrate | off | swarm health without stealing from the playhead |

Interactions to respect: too many connections on weak Wi-Fi/router worsen
loss and latency (µTP yields, TCP retransmits); too tight a deadline on
every piece = no deadline (the engine falls back to sequential);
duplication + wide window = redundancy the benchmark must measure in
bytes, not in feeling.

## 8. Reproducible benchmark: libtorrent vs rqbit vs qBittorrent

Objective: decide engine and tuning by TTFF/seek/stall in a controlled
swarm, not by full-download throughput.

### 8.1 Legal, deterministic test media

Primary (generated by us, no third-party rights):

- Synthetic video via ffmpeg (`testsrc2`/noise for incompressibility) in
  MKV and MP4, bitrates 5 / 20 / 50 Mbps, durations 10 min and 60 min;
  `moov` at the start vs end variants, MKV with cues at the end.
- Multi-file pack: 8 synthetic episodes + extras + subtitles, to test
  `fileIdx` in the middle of the pack and leakage to other files.
- Torrents created by the harness with piece length 256 KiB / 1 MiB /
  4 MiB, private flag on/off, announce only to the local tracker. Hashes
  and files versioned by generation seed; no public swarm in the primary
  measurement.

Secondary (realism, still legal): Big Buck Bunny / Sintel (Blender,
CC BY 3.0; public WebTorrent torrents) **seeded by us** in the controlled
swarm — same real content, our network. Public swarm only as separate
qualitative sanity, never as a decision number (it is not reproducible
nor the "same swarm" between runs).

### 8.2 Controlled swarm

- Peers in isolated containers/netns, one process per peer, roles:
  complete seeds, partial leechers with a known availability matrix
  (e.g. rare head, tail on only 1 peer, hole in the middle), slow/fast
  peers, a peer that chokes after X s, churn (joins/leaves at scripted
  times).
- Network shaped with `tc netem`/`tbf` per peer: per-peer upload rate
  (0.5 / 2 / 10 Mbps), RTT (5 / 50 / 150 ms), loss (0 / 0.5 / 2 %),
  jitter. Pure loopback is forbidden as a decision scenario (too fast,
  hides picker/timeout).
- Local tracker (UDP+HTTP) and local/controlled-bootstrap DHT; discovery
  scenarios separate from picker scenarios:
  - **Isolated picker**: injected peer list (`x.pe`/add_peer), known
    metadata (`.torrent`), discovery off. Measures picker/deadline.
  - **Discovery**: tracker only / cold DHT only / warm DHT only /
    addon-style poor sources (no tracker) / private tracker-only.
  - **Metadata**: magnet without metadata, small metadata vs large pack.
- NAT: closed-port scenario (outbound only) vs open, to quantify the
  reachability gain instead of attributing it to the engine.

### 8.3 Clients under test (same load, same driver)

A single **virtual player driver** commands everyone: head→tail→head
probe, sequential consumption at the bitrate rate, initial threshold
(2 s of media), scripted seeks (10 % / 50 % / 90 %, and back),
pause/resume. Whoever does not have the piece when the virtual clock
reaches it records a stall.

| Client | How it enters | Modes |
|---|---|---|
| libtorrent (harness external to the repo, pinned binary) | our picker's deadlines via `set_piece_deadline` | deadline / sequential / rarest (control) |
| rqbit/librqbit (pinned version) | library/HTTP Range stream, `only_files` = target file | default / varied peer_limit |
| qBittorrent-nox (pinned version) | WebAPI, prioritized file, reading the partial file | sequential+first/last / rarest |
| Stremio server (if available) | HTTP Range as the real player | Default / Ultra Fast (reference) |
| telaneutra (future) | in-process `RangeReader` | current picker / tuned picker |

Fairness of the comparison: same `fileIdx` and only that file selected,
cold cache (new directories) unless an explicit warm scenario, same
upload ceiling, same port/NAT, same initial peer set, the harness's
monotonic clock. Where the interface differs (HTTP Range vs direct
reading), measure both modes and report the hop cost separately — do not
hide it in TTFF.

### 8.4 Scenarios (minimum matrix)

1. Healthy swarm: 20 seeds × 2 Mbps, RTT 50 ms, 1 MiB piece, 20 Mbps.
2. Thin swarm: 3 seeds × 1 Mbps + 10 partial leechers (5 Mbps bitrate).
3. Rare/slow head: piece 0 only on a 0.5 Mbps peer; the rest fast.
4. Large piece: 4 MiB, 50 Mbps bitrate (4K), 50 peers.
5. Cold discovery: magnet, no tracker, cold vs warm DHT.
6. Large metadata: 8-file pack, magnet.
7. Seek: play 60 s, seek 50 %, play 60 s, seek 90 %, back to 10 %.
8. Stall/recovery: seeds vanish for 20 s midway; continuous churn.
9. Warm cache: immediate second play; play after restart (fastresume).
10. Limited profile: 29 Mbps ceiling + 55 connections (Default replica)
    on any engine — proves the profile effect isolated from the engine.

### 8.5 Metrics (closed definitions)

- **TTFF per stage** t0–t12 (§1), with t12 = the virtual player's first
  frame (threshold reached + demux ready). Report p50/p95 and failures
  (120 s timeout = censored, counted, never discarded).
- **Seek latency**: command → first byte of the new point; → frame
  (rebuffer threshold); per seek target.
- **Stalls**: count, total duration, largest stall, stalls/media hour,
  buffered-ahead p5 during playback.
- **Efficiency**: useful goodput, redundant bytes
  (duplication/cancelled), bytes from other files (`fileIdx` leakage),
  total upload.
- **Discovery**: time to 1/5/20 connected and unchoked peers, per source
  (tracker/DHT/PEX/LSD/cache) and transport (TCP/µTP).
- **Cost**: mean/peak CPU, RSS, bytes written to disk, attempted/accepted
  connections. Engine binary/size reported separately.
- Output: JSONL per run (full config + seed + versions + per-stage
  timestamps) + aggregate summary generated by script; charts only from
  the JSONL, never a hand-typed number.

### 8.6 Statistics and reproducibility

- ≥30 repetitions per main cell (or until the bootstrap CI of the TTFF
  p50 is < 10 % of the value), randomized/ABBA order between clients to
  cancel machine drift, seeds paired between clients (same churn/netem
  script).
- Pinned versions (engine, qBittorrent, rqbit, ffmpeg, kernel/netem),
  configs in a versioned file, one command reproduces the matrix and
  another generates the report. Reference environment described (CPU,
  RAM, disk, OS).
- Comparison by median/p95 with CI; "won" requires a non-overlapping CI
  or a paired test — a mean difference with a huge tail does not decide.
- Threats to validity declared in the report: same host for seeds and
  client (shared CPU), netem approximates a real network, seeds that
  unchoke everyone hide reciprocity (hence a tit-for-tat choke scenario),
  synthetic media has more regular keyframes/bitrate than a real release
  (hence the secondary CC media).

### 8.7 Proposed acceptance gates (for telaneutra)

Against the best of libtorrent-deadline and sequential qBittorrent, in
the controlled swarm:

- TTFF p50 ≤ best reference; p95 ≤ 1.25× best reference.
- Seek p95 ≤ 1.25× best reference; zero stalls in the healthy scenario
  after start; total stall ≤ reference in the thin scenario.
- Redundant bytes ≤ 5 % of useful; leakage to other files = 0.
- No profile ceiling: sustained goodput ≥ 2× bitrate when the swarm
  offers it, in any default profile.
- If rqbit without exposed deadlines falls >25 % behind on TTFF/seek p95
  in scenarios 3/4/7, the decision is libtorrent (or an upstream hook in
  rqbit) — recorded with the JSONL, not by language preference.

## 9. Quick diagnosis of a real "slow Stremio, fast qBittorrent" case

1. Is Stremio's profile Default? A download glued to ~29 Mbps confirms
   the ceiling. What does switching to Ultra Fast and cache ≥10 GiB
   change?
2. Same `infoHash` **and** same `fileIdx`? Did the addon deliver
   `sources` with trackers, or only an infoHash? In qBittorrent was it a
   full magnet/`.torrent`?
3. How many connected/unchoked peers in each in the same minute? Is
   qBittorrent's port open and the streaming server's closed?
4. Did qBittorrent already have metadata/pieces (resume) and Stremio
   start cold?
5. Is it transcode in Stremio (non-web-ready format) vs local direct
   decode?
6. Large piece (≥4 MiB) + high bitrate + few seeds: the physical minimum
   TTFF is already high; no client fixes it, only prefetch/cache does.
7. Private torrent: is the streaming client approved on the tracker?

## 10. What was not verified

- Current internals of Stremio's closed streaming server (exact picker,
  racing, verify on/off, cleanup timeouts): inferred from published
  settings, the addon protocol and the enginefs/`torrent-stream`
  lineage; measure as a black box in the benchmark.
- Exact current values of the Fast/Ultra Fast and Default profiles on
  all platforms (TV may differ): confirm on the target version before
  citing as spec.
- librqbit's priority/deadline API in the version that would be pinned,
  v2 support and license terms for redistribution.
- Rust libtorrent bindings maintained enough for a thin pin/fork, and
  binary/build cost per platform.

## References

- libtorrent, *Streaming implementation* (sequential vs time-critical,
  download queue time, adaptive timeouts, zero-sum):
  https://www.libtorrent.org/streaming.html
- libtorrent, `torrent_flags.hpp` ("Sequential mode is not ideal for
  streaming media. For that, see set_piece_deadline() instead"):
  https://www.libtorrent.org/include/libtorrent/torrent_flags.hpp
- Stremio (official blog), *Modify BitTorrent settings* (soft limit
  stops discovery; hard limit is the ceiling):
  https://blog.stremio.com/modify-bittorrent-settings/
- stremio-core, streaming server settings fixture (default profile:
  55 connections, soft 2621440, hard 3670016, min peers 5):
  https://stremio.github.io/stremio-core/src/stremio_core/types/streaming_server/response.rs.html
- Stremio Addon SDK, *Stream Object* (`infoHash`, absent `fileIdx` =
  largest file, tracker/DHT `sources`):
  https://stremio.github.io/stremio-addon-sdk/api/responses/stream.html
- rqbit (docs.rs, features/BEPs/streaming; sequential as the only option):
  https://docs.rs/crate/rqbit/9.0.0-rc.0
- librqbit, `SessionOptions` (DHT, trackers, listen/connect, peer_limit,
  fastresume): https://docs.rs/librqbit/latest/librqbit/struct.SessionOptions.html
- qBittorrent reported/checked defaults (500/100 connections,
  DHT/PEX/LSD, TCP+µTP): https://www.androidhire.com/guide-to-qbittorrent-best-settings
- BEP index (5 DHT, 9 metadata, 11 PEX, 14 LSD, 27 private, 29 µTP):
  https://bittorrent.org/beps/bep_0000.html
- Legal test media (Big Buck Bunny/Sintel, CC BY 3.0, WebTorrent
  torrents): https://wiki.pulsedmedia.com/wiki/Streaming_Your_First_Film_with_Jellyfin_on_a_Seedbox
