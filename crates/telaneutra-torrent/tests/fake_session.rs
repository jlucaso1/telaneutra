#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! End-to-end over the fake session: magnet in, streaming reads out.
//! No network, no disk cache, deterministic piece arrival.

use telaneutra_source::{InfoHash, RangeReader, Zone};
use telaneutra_torrent::{
    CacheConfig, FakeSession, FakeTorrent, FileSelection, TorrentConfig, TorrentInput,
    TorrentSession,
};

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn session_with_pack() -> (FakeSession, Vec<u8>) {
    let movie: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let mut torrent = FakeTorrent::new(
        16_384,
        vec![
            ("pack/readme.txt".into(), vec![b'r'; 1_000]),
            ("pack/sample.mkv".into(), vec![b's'; 20_000]),
            ("pack/movie.mkv".into(), movie.clone()),
            ("pack/movie.srt".into(), vec![b't'; 2_000]),
        ],
    );
    torrent.peers_connected = 7;
    torrent.download_bps = 5_000_000;
    let config = TorrentConfig::new(CacheConfig::new("/tmp/telaneutra-torrent-fake-unused"));
    let session = FakeSession::new(config);
    session.register(InfoHash::parse(HASH).unwrap(), torrent);
    (session, movie)
}

#[test]
fn magnet_to_streaming_reader_head_tail_and_seek() {
    let (session, movie) = session_with_pack();
    let input = TorrentInput::parse(&format!("magnet:?xt=urn:btih:{HASH}&dn=pack")).unwrap();
    let handle = session.add(&input, &FileSelection::LargestVideo).unwrap();
    assert_eq!(handle.selected_file(), 2, "largest video, not the sample");

    let stats = handle.stats();
    assert_eq!(stats.peers_connected, 7);
    assert_eq!(stats.download_bps, 5_000_000);
    assert_eq!(stats.total_bytes, movie.len() as u64);

    let reader = handle.open_reader().unwrap();
    assert_eq!(reader.len(), movie.len() as u64);

    // Head (demux probe) then tail (moov/cues), then a mid-file seek.
    let mut head = [0u8; 4096];
    reader.read_exact_at(0, &mut head).unwrap();
    assert_eq!(&head, &movie[..4096]);

    let tail_at = movie.len() as u64 - 4096;
    let mut tail = [0u8; 4096];
    reader.read_exact_at(tail_at, &mut tail).unwrap();
    assert_eq!(&tail, &movie[movie.len() - 4096..]);

    let mut mid = [0u8; 8192];
    reader.read_exact_at(150_000, &mut mid).unwrap();
    assert_eq!(&mid, &movie[150_000..158_192]);

    // Short read only at EOF.
    let mut buf = [0u8; 100];
    assert_eq!(
        reader.read_at(movie.len() as u64 - 10, &mut buf).unwrap(),
        10
    );
    assert_eq!(reader.read_at(movie.len() as u64, &mut buf).unwrap(), 0);
}

#[test]
fn first_requests_prioritise_head_and_tail() {
    let (session, _movie) = session_with_pack();
    let input = TorrentInput::parse(HASH).unwrap();
    let handle = session.add(&input, &FileSelection::Index(2)).unwrap();
    let reader = handle.open_reader().unwrap();
    let mut buf = [0u8; 1024];
    reader.read_exact_at(0, &mut buf).unwrap();

    let plan = reader.priority_plan(0, 0).unwrap();
    assert_eq!(plan.head.start, 0);
    assert_eq!(plan.tail.end, plan.local_pieces);
    let first_zones: Vec<Zone> = plan.requests.iter().take(2).map(|r| r.zone).collect();
    assert!(
        first_zones.contains(&Zone::Head) || first_zones.contains(&Zone::Tail),
        "cold plan must start with head/tail, got {first_zones:?}"
    );
}

#[test]
fn unknown_info_hash_is_metadata_timeout_not_a_hang() {
    let (session, _movie) = session_with_pack();
    let input = TorrentInput::parse("ffffffffffffffffffffffffffffffffffffffff").unwrap();
    match session.add(&input, &FileSelection::LargestVideo) {
        Err(telaneutra_torrent::TorrentError::MetadataTimeout { .. }) => {}
        Err(other) => panic!("expected MetadataTimeout, got {other:?}"),
        Ok(_) => panic!("expected MetadataTimeout, got a handle"),
    }
}

#[test]
fn explicit_index_and_name_selection() {
    let (session, _movie) = session_with_pack();
    let input = TorrentInput::parse(HASH).unwrap();
    let by_name = session
        .add(&input, &FileSelection::NameContains("SAMPLE".into()))
        .unwrap();
    assert_eq!(by_name.selected_file(), 1);
    assert!(session.add(&input, &FileSelection::Index(99)).is_err());
}

#[test]
fn remove_ends_the_swarm_and_absent_remove_is_a_no_op() {
    let (session, _movie) = session_with_pack();
    let input = TorrentInput::parse(HASH).unwrap();
    let hash = InfoHash::parse(HASH).unwrap();

    // Removing what was never added: teardown paths stay
    // unconditional, so this is Ok and still counted.
    session.remove(hash).unwrap();
    assert_eq!(session.remove_count(), 1);
    assert_eq!(session.active_count(), 0);

    let _handle = session.add(&input, &FileSelection::LargestVideo).unwrap();
    assert_eq!(session.add_count(), 1);
    assert_eq!(session.active_count(), 1);

    session.remove(hash).unwrap();
    assert_eq!(session.active_count(), 0, "no live swarm after remove");
    assert_eq!(session.remove_count(), 2);
}
