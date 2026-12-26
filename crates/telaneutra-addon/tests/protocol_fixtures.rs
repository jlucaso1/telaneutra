//! Pure parsing against JSON fixtures: no network involved.
#![allow(clippy::unwrap_used)] // integration test code

use telaneutra_addon::{
    ResourceKind, parse_catalog, parse_manifest, parse_meta, parse_streams, parse_subtitles,
};

const MANIFEST: &[u8] = include_bytes!("fixtures/manifest.json");
const CATALOG: &[u8] = include_bytes!("fixtures/catalog.json");
const META: &[u8] = include_bytes!("fixtures/meta.json");
const STREAM: &[u8] = include_bytes!("fixtures/stream.json");
const SUBTITLES: &[u8] = include_bytes!("fixtures/subtitles.json");

#[test]
fn manifest_fixture() {
    let manifest = parse_manifest(MANIFEST).unwrap();
    assert_eq!(manifest.id, "org.example.addon");
    assert_eq!(manifest.version, "1.2.3");
    assert!(manifest.behavior_hints.configurable);
    assert!(!manifest.behavior_hints.configuration_required);

    // String and object resources, unknown resource preserved.
    assert_eq!(manifest.resources.len(), 5);
    assert!(manifest.resource(&ResourceKind::Catalog).is_some());
    assert!(
        manifest
            .resource(&ResourceKind::Other("future-resource".into()))
            .is_some()
    );

    // Catalog without id skipped; extras parsed with options/limit.
    assert_eq!(manifest.catalogs.len(), 3);
    let top = manifest.catalog("movie", "top").unwrap();
    assert!(top.supports_extra("search"));
    assert!(top.supports_extra("genre"));
    let genre = top.extra.iter().find(|e| e.name == "genre").unwrap();
    assert_eq!(genre.options, ["Action", "Drama"]);
    assert_eq!(genre.options_limit, Some(1));

    // Legacy extraSupported/extraRequired unified into extra defs.
    let legacy = manifest.catalog("movie", "legacy").unwrap();
    assert_eq!(legacy.required_extras().collect::<Vec<_>>(), ["search"]);

    // Config field without key skipped.
    assert_eq!(manifest.config.len(), 2);
    assert_eq!(manifest.config[0].key, "apiKey");
    assert!(manifest.config[0].required);

    // Filtering: declared combos pass, others do not.
    assert!(manifest.supports(&ResourceKind::Stream, "movie", Some("tt0133093")));
    assert!(!manifest.supports(&ResourceKind::Stream, "channel", Some("tt0133093")));
    assert!(!manifest.supports(&ResourceKind::Stream, "movie", Some("kitsu:123")));
    assert!(manifest.supports(&ResourceKind::Subtitles, "series", Some("tt0903747:1:1")));
}

#[test]
fn catalog_fixture_tolerates_deviations() {
    let catalog = parse_catalog(CATALOG).unwrap();
    // Entries without id / not objects are skipped, not fatal.
    assert_eq!(catalog.metas.len(), 2);

    let matrix = &catalog.metas[0];
    assert_eq!(matrix.imdb_rating, Some(8.7)); // string number
    assert_eq!(matrix.year, Some(1999)); // derived from releaseInfo
    assert_eq!(matrix.genres, ["Action", "Sci-Fi"]);
    assert_eq!(
        matrix.behavior_hints.default_video_id.as_deref(),
        Some("tt0133093")
    );

    let breaking_bad = &catalog.metas[1];
    assert_eq!(breaking_bad.year, Some(2008));
    assert_eq!(breaking_bad.genres, ["Drama"]); // singular `genre`, string form
    assert_eq!(breaking_bad.cast, ["Bryan Cranston"]); // string, not array
}

#[test]
fn meta_fixture() {
    let meta = parse_meta(META).unwrap().meta.unwrap();
    assert_eq!(meta.year, Some(2008)); // leading year of "2008-2013"
    assert_eq!(meta.videos.len(), 1); // video without id skipped
    let pilot = &meta.videos[0];
    assert_eq!(pilot.id, "tt0903747:1:1");
    assert_eq!(pilot.episode, Some(1)); // string number
    assert_eq!(meta.trailers.len(), 2); // object and bare-string forms
    assert_eq!(meta.links[0].category.as_deref(), Some("imdb"));
}

#[test]
fn stream_fixture() {
    let streams = parse_streams(STREAM).unwrap().streams;
    assert_eq!(streams.len(), 3); // unplayable entry skipped

    let torrent = &streams[0];
    assert_eq!(torrent.file_idx, Some(2)); // string number
    assert!(torrent.behavior_hints.not_web_ready);
    assert_eq!(torrent.behavior_hints.video_size, Some(1_503_238_553));

    let direct = &streams[1];
    assert_eq!(direct.title.as_deref(), Some("Direct HTTPS stream")); // description fallback
    let proxy = direct.behavior_hints.proxy_headers.as_ref().unwrap();
    assert_eq!(
        proxy.request,
        [("Referer".to_owned(), "https://addon.example/".to_owned())]
    );
    assert_eq!(direct.subtitles.len(), 1);

    // Stream URL tokens never reach Debug output.
    let debug = format!("{direct:?}");
    assert!(!debug.contains("stream-secret"), "{debug}");
    assert!(debug.contains("cdn.example"), "{debug}");
}

#[test]
fn subtitles_fixture() {
    let subtitles = parse_subtitles(SUBTITLES).unwrap().subtitles;
    assert_eq!(subtitles.len(), 2); // entry without url skipped
    assert_eq!(subtitles[0].lang.as_deref(), Some("por"));
    assert_eq!(subtitles[1].id, None);
}
