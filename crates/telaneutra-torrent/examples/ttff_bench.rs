//! TTFF benchmark harness: local legal swarm, no public peers.
//!
//! One example binary, zero new dependencies: it only uses crates
//! telaneutra-torrent already depends on optionally (`librqbit` with
//! `default-features = false`, `tokio`), gated behind
//! `required-features = ["librqbit"]`, so the app binary and
//! `--no-default-features` builds never see it. See
//! docs/ttff-results.md for method, numbers and the libtorrent
//! companion (`ttff_libtorrent.cpp`, same JSON contract).
//!
//! Subcommands:
//!   gen    --out DIR [--secs 40] [--mbps 5] [--piece-kib 256]
//!          [--tracker http://127.0.0.1:26969/announce]
//!          ffmpeg synthetic MKV (testsrc2+noise, x264) + .torrent
//!          via librqbit `create_and_serve_torrent`; writes meta.json.
//!   tracker --port 26969          minimal BEP 3 HTTP tracker (UDP egress is blocked in this VM, verified EPERM on sendto; TCP loopback works)
//!   seed   --dir DIR --torrent F --port P [--upload-bps N]
//!          librqbit seeder, DHT/LSD off, TCP only, prints READY
//!   run    --engine rqbit|seq --magnet M --work DIR
//!          --duration-secs S   one measured virtual-player run, JSON
//!   bench  --out DIR [--reps-loopback 5] [--reps-shaped 8]
//!          [--lt-prefix DIR] [--arms rqbit,seq,lt-deadline,lt-seq]
//!          orchestrates tracker+2 seeders+clients, writes
//!          results.jsonl and prints a p50/p95 markdown table.
//!
//! Virtual player (identical load for every arm): metadata, head
//! probe, tail probe, then 1-second-media chunks read as fast as the
//! engine delivers them (arrival timestamps recorded), seek to 50%,
//! seek to 90%. TTFF = max(demux-ready, arrival of the 2nd chunk)
//! i.e. head+tail verified, EBML/Cluster present in head, 2 s of
//! media buffered. Stalls are simulated offline at 1x from chunk
//! arrivals. This measures engine+policy, not a real decoder.

// Benchmark harness only: complex result tuples and a large session
// variant are fine here and never reach the app binary.
#![allow(clippy::type_complexity, clippy::large_enum_variant)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, CreateTorrentOptions, ListenerMode,
    ListenerOptions, ManagedTorrent, Session, SessionOptions,
};
use telaneutra_source::RangeReader;
use telaneutra_torrent::{
    CacheConfig, FileSelection, RqbitSession, TorrentConfig, TorrentHandle, TorrentInput,
    TorrentSession,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

type BoxErr = Box<dyn std::error::Error>;
type Res<T> = Result<T, BoxErr>;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn arg_or(args: &[String], name: &str, default: &str) -> String {
    arg(args, name).unwrap_or_else(|| default.to_string())
}

fn parse<T: std::str::FromStr>(s: &str, what: &str) -> Res<T> {
    s.parse::<T>()
        .map_err(|_| format!("invalid {what}: {s}").into())
}

fn ms(t: Instant, start: Instant) -> f64 {
    t.duration_since(start).as_secs_f64() * 1000.0
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Extract `"key":number` from our own flat JSON lines.
fn json_num(line: &str, key: &str) -> Option<f64> {
    let pat = format!("\"{key}\":");
    let rest = &line[line.find(&pat)? + pat.len()..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn json_str(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let rest = &line[line.find(&pat)? + pat.len()..];
    Some(rest[..rest.find('"')?].to_string())
}

// ---------------------------------------------------------------- gen

fn gen_media(args: &[String]) -> Res<()> {
    let out = PathBuf::from(arg_or(args, "--out", "/tmp/telaneutra-ttff"));
    let secs: u64 = parse(&arg_or(args, "--secs", "40"), "secs")?;
    let mbps: f64 = parse(&arg_or(args, "--mbps", "5"), "mbps")?;
    let piece_kib: u32 = parse(&arg_or(args, "--piece-kib", "256"), "piece-kib")?;
    let tracker = arg_or(args, "--tracker", "http://127.0.0.1:26969/announce");
    std::fs::create_dir_all(&out)?;
    let mkv = out.join("movie.mkv");
    if !mkv.exists() {
        let bitrate = format!("{}k", (mbps * 1000.0) as u64);
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=1280x720:rate=30:duration={secs}"),
                "-vf",
                "noise=alls=42:allf=t",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-b:v",
                &bitrate,
                "-maxrate",
                &bitrate,
                "-bufsize",
                &format!("{}k", (mbps * 2000.0) as u64),
                "-g",
                "60",
                "-an",
                "-f",
                "matroska",
            ])
            .arg(&mkv)
            .status()?;
        if !status.success() {
            return Err("ffmpeg failed".into());
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (magnet, torrent_bytes, info_hash) = runtime.block_on(async {
        let session = Session::new_with_opts(out.clone(), controlled_options(None, None)).await?;
        let (created, _handle) = session
            .create_and_serve_torrent(
                &mkv,
                CreateTorrentOptions {
                    name: Some("movie.mkv"),
                    trackers: vec![tracker.clone()],
                    piece_length: Some(piece_kib * 1024),
                },
            )
            .await
            .map_err(|e| -> BoxErr { e.to_string().into() })?;
        let bytes = created
            .as_bytes()
            .map_err(|e| -> BoxErr { e.to_string().into() })?;
        // Id20 has no Display; magnet built by hand, tracker percent-encoded.
        let hash = hex(&created.info_hash().0);
        let magnet = format!(
            "magnet:?xt=urn:btih:{hash}&dn=movie.mkv&tr={}",
            percent_encode(&tracker)
        );
        Ok::<_, BoxErr>((magnet, bytes, hash))
    })?;
    std::fs::write(out.join("movie.torrent"), &torrent_bytes)?;
    let len = std::fs::metadata(&mkv)?.len();
    let meta = format!(
        "{{\"file\":\"movie.mkv\",\"len\":{len},\"duration_secs\":{secs},\
         \"target_mbps\":{mbps},\"piece_len\":{},\"info_hash\":\"{info_hash}\",\
         \"magnet\":\"{}\",\"tracker\":\"{}\"}}\n",
        piece_kib * 1024,
        json_escape(&magnet),
        json_escape(&tracker),
    );
    std::fs::write(out.join("meta.json"), &meta)?;
    print!("{meta}");
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Session options for seeders / sequential client: no DHT, no LSD,
/// TCP-only listen on loopback. Discovery is the local tracker only.
fn controlled_options(listen_port: Option<u16>, upload_bps: Option<u32>) -> SessionOptions {
    SessionOptions {
        dht: None,
        disable_local_service_discovery: true,
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpOnly,
            listen_addr: SocketAddr::from(([127, 0, 0, 1], listen_port.unwrap_or(0))),
            // Without this, librqbit announces port 4240 to trackers
            // regardless of the real listen port (session.rs fallback),
            // and peers dial a dead port. Verified in this harness.
            announce_port: listen_port,
            ..ListenerOptions::default()
        }),
        ratelimits: LimitsConfig {
            download_bps: None,
            upload_bps: upload_bps.and_then(NonZeroU32::new),
        },
        ..SessionOptions::default()
    }
}

// ------------------------------------------------------------ tracker

struct Peer {
    addr: SocketAddr,
    left: u64,
    seen: Instant,
}

/// Minimal BEP 3 HTTP tracker over TCP loopback. (UDP tracker/DHT
/// cannot work in this VM: UDP sendto returns EPERM, verified; TCP
/// loopback works. HTTP announce is what both engines speak anyway.)
/// Compact peers, entries expire after 20 s without announce.
fn tracker_loop(port: u16) -> Res<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let swarms: Arc<Mutex<HashMap<Vec<u8>, HashMap<Vec<u8>, Peer>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        let swarms = swarms.clone();
        std::thread::spawn(move || {
            let _ = handle_announce(&mut stream, &swarms);
        });
    }
    Ok(())
}

fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    out
}

fn handle_announce(
    stream: &mut std::net::TcpStream,
    swarms: &Arc<Mutex<HashMap<Vec<u8>, HashMap<Vec<u8>, Peer>>>>,
) -> Res<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    // Drain headers.
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
    }
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let query = target.split('?').nth(1).unwrap_or("");
    let mut params: HashMap<String, String> = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            params.insert(k.to_string(), v.to_string());
        }
    }
    let info_hash = percent_decode_bytes(params.get("info_hash").map(|s| s.as_str()).unwrap_or(""));
    let peer_id = percent_decode_bytes(params.get("peer_id").map(|s| s.as_str()).unwrap_or(""));
    let port: u16 = params.get("port").and_then(|v| v.parse().ok()).unwrap_or(0);
    let left: u64 = params.get("left").and_then(|v| v.parse().ok()).unwrap_or(0);
    let event = params.get("event").cloned().unwrap_or_default();
    let from_ip = stream
        .peer_addr()
        .map(|a| a.ip())
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    if std::env::var_os("TTFF_TRACKER_LOG").is_some() {
        eprintln!("tracker announce port={port} left={left} event={event}");
    }
    let (seeders, leechers, peers_compact) = {
        let mut swarms = swarms.lock().unwrap_or_else(|e| e.into_inner());
        let swarm = swarms.entry(info_hash).or_default();
        if event == "stopped" {
            swarm.remove(&peer_id);
        } else if port != 0 {
            swarm.insert(
                peer_id.clone(),
                Peer {
                    addr: SocketAddr::new(from_ip, port),
                    left,
                    seen: Instant::now(),
                },
            );
        }
        swarm.retain(|_, p| p.seen.elapsed() < Duration::from_secs(20));
        let seeders = swarm.values().filter(|p| p.left == 0).count();
        let leechers = swarm.len() - seeders;
        let mut compact = Vec::new();
        for (id, peer) in swarm.iter() {
            if *id == peer_id {
                continue;
            }
            if let SocketAddr::V4(v4) = peer.addr {
                compact.extend_from_slice(&v4.ip().octets());
                compact.extend_from_slice(&v4.port().to_be_bytes());
            }
        }
        (seeders, leechers, compact)
    };
    let mut body = format!(
        "d8:completei{seeders}e10:incompletei{leechers}e8:intervali5e5:peers{}:",
        peers_compact.len()
    )
    .into_bytes();
    body.extend_from_slice(&peers_compact);
    body.push(b'e');
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    Ok(())
}

// --------------------------------------------------------------- seed

fn seed(args: &[String]) -> Res<()> {
    let dir = PathBuf::from(arg_or(args, "--dir", ""));
    let torrent = PathBuf::from(arg_or(args, "--torrent", ""));
    let port: u16 = parse(&arg_or(args, "--port", "0"), "port")?;
    let upload_bps: Option<u32> = match arg(args, "--upload-bps") {
        Some(v) => Some(parse(&v, "upload-bps")?),
        None => None,
    };
    let bytes = std::fs::read(&torrent)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let session =
            Session::new_with_opts(dir.clone(), controlled_options(Some(port), upload_bps)).await?;
        let added = session
            .add_torrent(
                AddTorrent::TorrentFileBytes(bytes.into()),
                Some(AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(dir.to_string_lossy().into_owned()),
                    force_tracker_interval: Some(Duration::from_secs(5)),
                    ..Default::default()
                }),
            )
            .await?;
        let handle = added
            .into_handle()
            .ok_or::<BoxErr>("seed add returned listing".into())?;
        // Wait until the local file is checked and we are seeding.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let stats = handle.stats();
            if stats.finished {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!("seed not finished: {stats}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        println!(
            "READY {{\"port\":{port},\"upload_bps\":{}}}",
            upload_bps.unwrap_or(0)
        );
        std::io::stdout().flush()?;
        std::future::pending::<()>().await;
        Ok::<_, BoxErr>(())
    })
}

// ---------------------------------------------------------------- run

enum Client {
    /// Current telaneutra adapter (picker zones -> anchor streams).
    Adapter {
        reader: telaneutra_torrent::TorrentReader,
        handle: Arc<dyn TorrentHandle>,
        _session: RqbitSession,
    },
    /// Baseline: one librqbit stream, sequential reads, no picker,
    /// no head/tail anchors beyond the player's own probe reads.
    Seq {
        tx: tokio::sync::mpsc::UnboundedSender<SeqCmd>,
        managed: Arc<ManagedTorrent>,
        _runtime: tokio::runtime::Runtime,
        _session: Arc<Session>,
    },
}

struct SeqCmd {
    offset: u64,
    len: usize,
    reply: std::sync::mpsc::Sender<Result<Vec<u8>, String>>,
}

impl Client {
    fn read_exact(&self, offset: u64, buf: &mut [u8]) -> Res<()> {
        match self {
            Client::Adapter { reader, .. } => reader
                .read_exact_at(offset, buf)
                .map_err(|e| e.to_string().into()),
            Client::Seq { tx, .. } => {
                let (reply, rx) = std::sync::mpsc::channel();
                tx.send(SeqCmd {
                    offset,
                    len: buf.len(),
                    reply,
                })
                .map_err(|_| -> BoxErr { "seq stream task gone".into() })?;
                let data = rx
                    .recv_timeout(Duration::from_secs(90))
                    .map_err(|e| -> BoxErr { format!("seq read timeout: {e}").into() })?
                    .map_err(|e| -> BoxErr { e.into() })?;
                buf.copy_from_slice(&data);
                Ok(())
            }
        }
    }

    fn seek(&self, offset: u64) {
        if let Client::Adapter { reader, .. } = self {
            let _ = reader.seek(offset);
        }
        // Seq: the next read's stream seek is the seek.
    }

    fn progress_peers(&self) -> (u64, usize) {
        match self {
            Client::Adapter { handle, .. } => {
                let s = handle.stats();
                (s.progress_bytes, s.peers_connected)
            }
            Client::Seq { managed, .. } => {
                let s = managed.stats();
                let peers = s
                    .live
                    .as_ref()
                    .map(|l| l.snapshot.peer_stats.live as usize)
                    .unwrap_or(0);
                (s.progress_bytes, peers)
            }
        }
    }
}

fn open_adapter(magnet: &str, work: &Path, bitrate_bps: u64) -> Res<(Client, u64)> {
    let mut config = TorrentConfig::new(CacheConfig::new(work.join("cache")));
    config.metadata_timeout = Duration::from_secs(60);
    config.sparse.read_timeout_ms = 60_000;
    config.sparse.bitrate_bps = bitrate_bps;
    let session = RqbitSession::new(config)?;
    let input = TorrentInput::parse(magnet)?;
    let handle = session.add(&input, &FileSelection::LargestVideo)?;
    let reader = handle.open_reader()?;
    reader.set_bitrate_bps(bitrate_bps);
    let len = reader.len();
    Ok((
        Client::Adapter {
            reader,
            handle,
            _session: session,
        },
        len,
    ))
}

fn open_seq(magnet: &str, work: &Path) -> Res<(Client, u64)> {
    std::fs::create_dir_all(work)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let magnet = magnet.to_string();
    let work_buf = work.to_path_buf();
    let (session, managed, len) = runtime.block_on(async {
        let session =
            Session::new_with_opts(work_buf.clone(), controlled_options(Some(26990), None)).await?;
        let listed = match session
            .add_torrent(
                AddTorrent::from_url(magnet.as_str()),
                Some(AddTorrentOptions {
                    list_only: true,
                    ..Default::default()
                }),
            )
            .await?
        {
            AddTorrentResponse::ListOnly(listed) => listed,
            _other => return Err::<_, BoxErr>("list_only returned non-listing".to_string().into()),
        };
        let len = listed.info.lengths().total_length();
        let added = session
            .add_torrent(
                AddTorrent::TorrentFileBytes(listed.torrent_bytes),
                Some(AddTorrentOptions {
                    only_files: Some(vec![0]),
                    output_folder: Some(work_buf.to_string_lossy().into_owned()),
                    overwrite: true,
                    initial_peers: Some(listed.seen_peers),
                    force_tracker_interval: Some(Duration::from_secs(5)),
                    ..Default::default()
                }),
            )
            .await?;
        let managed = added
            .into_handle()
            .ok_or::<BoxErr>("seq add returned listing".into())?;
        Ok::<_, BoxErr>((session, managed, len))
    })?;
    // Stream-owning task: FileStream's type is not nameable outside
    // librqbit, so reads go through a channel (same trick as the
    // adapter's anchor task).
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SeqCmd>();
    let stream_managed = managed.clone();
    runtime.spawn(async move {
        let mut stream = match stream_managed.stream(0).await {
            Ok(s) => s,
            Err(_) => return,
        };
        while let Some(cmd) = rx.recv().await {
            let result = async {
                stream.seek(SeekFrom::Start(cmd.offset)).await?;
                let mut buf = vec![0u8; cmd.len];
                stream.read_exact(&mut buf).await?;
                Ok::<Vec<u8>, std::io::Error>(buf)
            }
            .await
            .map_err(|e| e.to_string());
            let _ = cmd.reply.send(result);
        }
    });
    Ok((
        Client::Seq {
            tx,
            managed,
            _runtime: runtime,
            _session: session,
        },
        len,
    ))
}

/// Offline 1x stall simulation from chunk arrival times (ms).
/// Playback starts at `start_ms` with the first `buffered` chunks in
/// hand; chunk i (0-based, i >= buffered) is due at
/// start + (i - buffered + 1) seconds. Late arrival = stall until it
/// lands, and the schedule slips by the stall (player clock pauses).
fn simulate_stalls(arrivals_ms: &[f64], start_ms: f64, buffered: usize) -> (u32, f64) {
    let mut stalls = 0u32;
    let mut stall_ms = 0.0f64;
    let mut slip = 0.0f64;
    for (i, arrival) in arrivals_ms.iter().enumerate().skip(buffered) {
        let due = start_ms + slip + (i - buffered + 1) as f64 * 1000.0;
        if *arrival > due {
            stalls += 1;
            stall_ms += arrival - due;
            slip += arrival - due;
        }
    }
    (stalls, stall_ms)
}

fn run(args: &[String]) -> Res<()> {
    let engine = arg_or(args, "--engine", "rqbit");
    let magnet = arg_or(args, "--magnet", "");
    let work = PathBuf::from(arg_or(args, "--work", ""));
    let duration_secs: u64 = parse(&arg_or(args, "--duration-secs", "40"), "duration")?;
    std::fs::create_dir_all(&work)?;

    let start = Instant::now();
    // Bitrate unknown until metadata; chunk size derives from file
    // length / duration after add, adapter gets a nominal 5 Mbps.
    let (client, len) = match engine.as_str() {
        "rqbit" => open_adapter(&magnet, &work, 5_000_000)?,
        "seq" => open_seq(&magnet, &work)?,
        other => return Err(format!("unknown engine {other}").into()),
    };
    let metadata_ms = ms(Instant::now(), start);
    let chunk = (len / duration_secs.max(1)) as usize;

    // Head probe (256 KiB: EBML header + first Cluster must be here).
    let mut head = vec![0u8; 256 * 1024];
    client.read_exact(0, &mut head)?;
    let head_ms = ms(Instant::now(), start);
    let ebml = head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]);
    let cluster = head.windows(4).any(|w| w == [0x1F, 0x43, 0xB6, 0x75]);

    // Tail probe (MKV cues live at the end).
    let mut tail = vec![0u8; 64 * 1024];
    client.read_exact(len - tail.len() as u64, &mut tail)?;
    let tail_ms = ms(Instant::now(), start);
    let demux_ms = if ebml && cluster { tail_ms } else { f64::NAN };

    // Phase A: 8 one-second chunks from 0.
    let read_chunks = |client: &Client, offset: u64, count: usize| -> Res<Vec<f64>> {
        let mut arrivals = Vec::new();
        let mut buf = vec![0u8; chunk];
        for i in 0..count {
            client.read_exact(offset + (i * chunk) as u64, &mut buf)?;
            arrivals.push(ms(Instant::now(), start));
        }
        Ok(arrivals)
    };
    client.seek(0);
    let phase_a = read_chunks(&client, 0, 8)?;
    let ttff_ms = demux_ms.max(phase_a[1]);
    let (stalls_a, stall_a_ms) = simulate_stalls(&phase_a, ttff_ms, 2);

    // Seeks: first byte (64 KiB) and 2 s rebuffer.
    let seek_phase = |frac: f64, chunks: usize| -> Res<(f64, f64, u32, f64)> {
        let offset = (len as f64 * frac) as u64;
        let seek_start = Instant::now();
        client.seek(offset);
        let mut first = vec![0u8; 64 * 1024];
        client.read_exact(offset, &mut first)?;
        let first_ms = ms(Instant::now(), seek_start);
        let arrivals = read_chunks(&client, offset, chunks)?;
        let buffer_ms = ms(Instant::now(), seek_start);
        // Arrivals are absolute; rebase for the stall simulation.
        let base = ms(seek_start, start);
        let rel: Vec<f64> = arrivals.iter().map(|a| a - base).collect();
        let (stalls, stall_ms) = simulate_stalls(&rel, rel[1], 2);
        Ok((first_ms, buffer_ms, stalls, stall_ms))
    };
    let (seek50_first, seek50_buffer, stalls_50, stall_50_ms) = seek_phase(0.5, 4)?;
    let (seek90_first, seek90_buffer, stalls_90, stall_90_ms) = seek_phase(0.9, 3)?;

    let total_ms = ms(Instant::now(), start);
    let (progress, peers) = client.progress_peers();
    let throughput_bps = progress as f64 * 8.0 / (total_ms / 1000.0);
    println!(
        "{{\"engine\":\"{engine}\",\"metadata_ms\":{metadata_ms:.1},\
         \"head_ms\":{head_ms:.1},\"tail_ms\":{tail_ms:.1},\"demux_ms\":{demux_ms:.1},\
         \"ttff_ms\":{ttff_ms:.1},\"seek50_first_ms\":{seek50_first:.1},\
         \"seek50_buffer_ms\":{seek50_buffer:.1},\"seek90_first_ms\":{seek90_first:.1},\
         \"seek90_buffer_ms\":{seek90_buffer:.1},\"stalls\":{},\
         \"stall_ms\":{:.1},\"throughput_bps\":{throughput_bps:.0},\
         \"progress_bytes\":{progress},\"peers\":{peers},\"total_ms\":{total_ms:.1},\
         \"file_len\":{len},\"chunk_bytes\":{chunk}}}",
        stalls_a + stalls_50 + stalls_90,
        stall_a_ms + stall_50_ms + stall_90_ms,
    );
    Ok(())
}

// -------------------------------------------------------------- bench

struct SeedProc {
    child: Child,
}

fn spawn_seed(
    exe: &Path,
    dir: &Path,
    torrent: &Path,
    port: u16,
    upload_bps: Option<u32>,
) -> Res<SeedProc> {
    std::fs::create_dir_all(dir)?;
    // Hardlink the media into the seeder dir (copy fallback).
    let dst = dir.join("movie.mkv");
    if !dst.exists() {
        let src = torrent
            .parent()
            .ok_or::<BoxErr>("torrent has no parent".into())?
            .join("movie.mkv");
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::copy(&src, &dst)?;
        }
    }
    let mut cmd = Command::new(exe);
    cmd.args(["seed", "--dir"])
        .arg(dir)
        .args(["--torrent"])
        .arg(torrent)
        .args(["--port", &port.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(rate) = upload_bps {
        cmd.args(["--upload-bps", &rate.to_string()]);
    }
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().ok_or::<BoxErr>("seed stdout".into())?;
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        if let Some(Ok(line)) = lines.next() {
            let _ = tx.send(line);
        }
        // Drain the rest so the pipe never blocks the seeder.
        for _ in lines {}
    });
    let ready = rx
        .recv_timeout(Duration::from_secs(90))
        .map_err(|_| -> BoxErr { format!("seeder on {port} not ready").into() })?;
    if !ready.starts_with("READY") {
        return Err(format!("seeder on {port}: {ready}").into());
    }
    Ok(SeedProc { child })
}

impl Drop for SeedProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_client(
    exe: &Path,
    lt_bin: Option<&Path>,
    arm: &str,
    magnet: &str,
    work: &Path,
    duration_secs: u64,
) -> Res<String> {
    let mut cmd = match arm {
        "rqbit" | "seq" => {
            let mut c = Command::new(exe);
            c.args(["run", "--engine", arm]);
            c
        }
        "lt-deadline" | "lt-seq" => {
            let bin = lt_bin.ok_or::<BoxErr>("libtorrent binary not built".into())?;
            let mut c = Command::new(bin);
            c.args([
                "--mode",
                if arm == "lt-deadline" {
                    "deadline"
                } else {
                    "seq"
                },
            ]);
            c
        }
        other => return Err(format!("unknown arm {other}").into()),
    };
    let mut child = cmd
        .args(["--magnet", magnet, "--work"])
        .arg(work)
        .args(["--duration-secs", &duration_secs.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match child.try_wait()? {
            Some(status) => {
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = stdout.read_to_string(&mut out);
                }
                let line = out.lines().last().unwrap_or("").to_string();
                if !status.success() || !line.starts_with('{') {
                    return Err(format!("arm {arm} failed ({status}): {out}").into());
                }
                return Ok(line);
            }
            None => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    return Err(format!("arm {arm} timed out after 120 s").into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let idx = ((sorted.len() as f64) * p).ceil() as usize;
    sorted[idx.saturating_sub(1).min(sorted.len() - 1)]
}

fn build_libtorrent(out: &Path, prefix: &Path) -> Res<PathBuf> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/ttff_libtorrent.cpp");
    let bin = out.join("ttff_libtorrent");
    let libdir = prefix.join("usr/lib/x86_64-linux-gnu");
    let status = Command::new("g++")
        .args(["-O2", "-std=c++17", "-fexceptions"])
        .arg(format!("-I{}", prefix.join("usr/include").display()))
        .args([
            "-DTORRENT_LINKING_SHARED",
            "-DBOOST_ASIO_ENABLE_CANCELIO",
            "-DBOOST_ASIO_NO_DEPRECATED",
            "-DTORRENT_USE_OPENSSL",
            "-DTORRENT_USE_LIBCRYPTO",
            "-DTORRENT_SSL_PEERS",
            "-DOPENSSL_NO_SSL2",
        ])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .arg(format!("-L{}", libdir.display()))
        .args(["-ltorrent-rasterbar", "-lssl", "-lcrypto"])
        .arg(format!("-Wl,-rpath,{}", libdir.display()))
        .status()?;
    if !status.success() {
        return Err("g++ libtorrent harness failed".into());
    }
    Ok(bin)
}

fn bench(args: &[String]) -> Res<()> {
    let out = PathBuf::from(arg_or(args, "--out", "/tmp/telaneutra-ttff"));
    let reps_loopback: usize = parse(&arg_or(args, "--reps-loopback", "5"), "reps")?;
    let reps_shaped: usize = parse(&arg_or(args, "--reps-shaped", "8"), "reps")?;
    let arms: Vec<String> = arg_or(args, "--arms", "rqbit,seq,lt-deadline,lt-seq")
        .split(',')
        .map(|s| s.trim().to_string())
        .collect();
    std::fs::create_dir_all(&out)?;
    let exe = std::env::current_exe()?;

    // Media + torrent (gen is idempotent; tracker port is baked in).
    if !out.join("meta.json").exists() {
        gen_media(&["--out".into(), out.to_string_lossy().into_owned()])?;
    }
    let meta = std::fs::read_to_string(out.join("meta.json"))?;
    let magnet = json_str(&meta, "magnet").ok_or::<BoxErr>("meta magnet".into())?;
    let duration_secs = json_num(&meta, "duration_secs").unwrap_or(40.0) as u64;
    let torrent = out.join("movie.torrent");

    // libtorrent arm: built only when a prefix (extracted .debs or a
    // system install laid out as usr/...) is given; otherwise the
    // arms are recorded as skipped, never faked.
    let lt_bin = match arg(args, "--lt-prefix") {
        Some(prefix) => Some(build_libtorrent(&out, Path::new(&prefix))?),
        None => None,
    };
    let arms: Vec<String> = arms
        .into_iter()
        .filter(|a| {
            let keep = lt_bin.is_some() || !a.starts_with("lt-");
            if !keep {
                eprintln!("skipping {a}: no --lt-prefix (libtorrent not available)");
            }
            keep
        })
        .collect();

    std::thread::spawn(|| {
        let _ = tracker_loop(26969);
    });
    std::thread::sleep(Duration::from_millis(200));

    // (name, per-seeder upload cap B/s, reps). Shaped total is
    // 2 x 468750 B/s = 7.5 Mbps against 5 Mbps media (1.5x).
    let scenarios: Vec<(&str, Option<u32>, usize)> = vec![
        ("loopback", None, reps_loopback),
        ("shaped-7.5mbps", Some(468_750), reps_shaped),
    ];
    let mut jsonl = String::new();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for (scenario, upload_bps, reps) in &scenarios {
        let mut seeders = Vec::new();
        for i in 0..2 {
            seeders.push(spawn_seed(
                &exe,
                &out.join(format!("seed{i}")),
                &torrent,
                26980 + i as u16,
                *upload_bps,
            )?);
        }
        for rep in 0..*reps {
            // Rotate arm order per rep (drift cancellation).
            let mut order = arms.clone();
            if !order.is_empty() {
                let rot = rep % order.len();
                order.rotate_left(rot);
            }
            for arm in &order {
                let work = out.join(format!("run-{scenario}-{arm}-{rep}"));
                let _ = std::fs::remove_dir_all(&work);
                let line = run_client(&exe, lt_bin.as_deref(), arm, &magnet, &work, duration_secs)?;
                let tagged = format!(
                    "{{\"scenario\":\"{scenario}\",\"arm\":\"{arm}\",\"rep\":{rep},\"ts\":{stamp},{}",
                    &line[1..]
                );
                eprintln!("{tagged}");
                jsonl.push_str(&tagged);
                jsonl.push('\n');
                let _ = std::fs::remove_dir_all(&work);
            }
        }
        drop(seeders);
        // Let tracker peer entries expire before the next scenario.
        std::thread::sleep(Duration::from_secs(2));
    }
    std::fs::write(out.join("results.jsonl"), &jsonl)?;

    // Aggregate p50/p95 markdown table.
    let metrics = [
        ("metadata_ms", "metadata"),
        ("head_ms", "head piece"),
        ("demux_ms", "demux"),
        ("ttff_ms", "TTFF"),
        ("seek50_buffer_ms", "seek50+2s"),
        ("seek90_buffer_ms", "seek90+2s"),
        ("stall_ms", "stall total"),
        ("throughput_bps", "throughput"),
    ];
    println!("| scenario | arm | n | metric | p50 | p95 |");
    println!("|---|---|---|---|---|---|");
    for (scenario, _, _) in &scenarios {
        for arm in &arms {
            let lines: Vec<&str> = jsonl
                .lines()
                .filter(|l| {
                    json_str(l, "scenario").as_deref() == Some(scenario)
                        && json_str(l, "arm").as_deref() == Some(arm.as_str())
                })
                .collect();
            if lines.is_empty() {
                continue;
            }
            for (key, label) in &metrics {
                let mut values: Vec<f64> = lines.iter().filter_map(|l| json_num(l, key)).collect();
                values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let scale = if *key == "throughput_bps" { 1e6 } else { 1.0 };
                let unit = if *key == "throughput_bps" {
                    "Mbps"
                } else {
                    "ms"
                };
                println!(
                    "| {scenario} | {arm} | {} | {label} | {:.1} {unit} | {:.1} {unit} |",
                    values.len(),
                    percentile(&values, 0.5) / scale,
                    percentile(&values, 0.95) / scale,
                );
            }
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(|s| s.as_str()) {
        Some("gen") => gen_media(&args[2..]),
        Some("tracker") => {
            let port: u16 = arg_or(&args[2..], "--port", "26969")
                .parse()
                .unwrap_or(26969);
            tracker_loop(port)
        }
        Some("seed") => seed(&args[2..]),
        Some("run") => run(&args[2..]),
        Some("bench") => bench(&args[2..]),
        _ => Err("usage: ttff_bench gen|tracker|seed|run|bench [--help in source]".into()),
    };
    if let Err(err) = result {
        eprintln!("ttff_bench: {err}");
        std::process::exit(1);
    }
}
