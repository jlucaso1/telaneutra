//! Client behavior against a fake transport/resolver: no network, but the
//! real filtering, SSRF guard, redirect loop, limits and breaker.
#![allow(clippy::unwrap_used)] // integration test code

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use telaneutra_addon::{
    AddonClient, BreakerConfig, CatalogExtra, ClientConfig, Error, ExtraArgs, RawResponse,
    Resolver, SsrfPolicy, SsrfReason, SubtitlesExtra, Transport, TransportError,
    TransportErrorKind,
};

const MANIFEST: &[u8] = include_bytes!("fixtures/manifest.json");
const CATALOG: &[u8] = include_bytes!("fixtures/catalog.json");
const SECRET: &str = "s3cr3t-config-token";

#[derive(Default)]
struct FakeTransport {
    responses: Mutex<VecDeque<Result<RawResponse, TransportError>>>,
    requests: Mutex<Vec<String>>,
}

impl FakeTransport {
    fn queue(&self, response: Result<RawResponse, TransportError>) {
        self.responses.lock().unwrap().push_back(response);
    }

    fn queue_ok(&self, body: &[u8]) {
        self.queue(Ok(RawResponse {
            status: 200,
            location: None,
            body: body.to_vec(),
        }));
    }

    fn queue_status(&self, status: u16, location: Option<&str>) {
        self.queue(Ok(RawResponse {
            status,
            location: location.map(str::to_owned),
            body: Vec::new(),
        }));
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Transport for FakeTransport {
    fn get(
        &self,
        url: &str,
        _timeout: Duration,
        _max_bytes: usize,
    ) -> Result<RawResponse, TransportError> {
        self.requests.lock().unwrap().push(url.to_owned());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected request to {url}"))
    }
}

/// Resolver answering a fixed set of IPs for any hostname.
struct FakeResolver(Vec<IpAddr>);

impl Resolver for FakeResolver {
    fn resolve(&self, _host: &str, _port: u16) -> telaneutra_addon::Result<Vec<IpAddr>> {
        Ok(self.0.clone())
    }
}

fn public_resolver() -> Arc<FakeResolver> {
    Arc::new(FakeResolver(vec![IpAddr::V4(Ipv4Addr::new(
        93, 184, 216, 34,
    ))]))
}

fn client_with(
    url: &str,
    config: ClientConfig,
    transport: Arc<FakeTransport>,
    resolver: Arc<FakeResolver>,
) -> AddonClient {
    AddonClient::with_transport(url, config, transport, resolver).unwrap()
}

fn addon_client(transport: Arc<FakeTransport>) -> AddonClient {
    client_with(
        &format!("https://addon.example/{SECRET}/manifest.json"),
        ClientConfig::default(),
        transport,
        public_resolver(),
    )
}

#[test]
fn manifest_then_catalog_with_extra_args() {
    let transport = Arc::new(FakeTransport::default());
    transport.queue_ok(MANIFEST);
    transport.queue_ok(CATALOG);
    let client = addon_client(transport.clone());

    let catalog = client
        .catalog_extra(
            "movie",
            "top",
            CatalogExtra {
                search: Some("the matrix".into()),
                genre: Some("Sci-Fi".into()),
                skip: Some(100),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(catalog.metas.len(), 2);
    assert_eq!(
        transport.requests(),
        [
            format!("https://addon.example/{SECRET}/manifest.json"),
            format!(
                "https://addon.example/{SECRET}/catalog/movie/top/search=the%20matrix&genre=Sci-Fi&skip=100.json"
            ),
        ]
    );
    // Masked everywhere user-visible.
    assert_eq!(client.masked_url().as_str(), "https://addon.example/…");
    assert!(!format!("{client:?}").contains(SECRET));
}

#[test]
fn filtering_blocks_before_network() {
    let transport = Arc::new(FakeTransport::default());
    transport.queue_ok(MANIFEST);
    let client = addon_client(transport.clone());
    client.fetch_manifest().unwrap();
    let before = transport.requests().len();

    // Undeclared type, undeclared id prefix, undeclared catalog, missing
    // required extra: none of these may reach the transport.
    assert!(matches!(
        client.streams("channel", "tt0133093"),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        client.streams("movie", "kitsu:123"),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        client.catalog("movie", "nope", &ExtraArgs::new()),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(
        client.catalog("series", "search", &ExtraArgs::new()),
        Err(Error::MissingExtra { .. })
    ));
    assert_eq!(transport.requests().len(), before);
}

#[test]
fn stream_and_subtitles_paths() {
    let transport = Arc::new(FakeTransport::default());
    transport.queue_ok(MANIFEST);
    transport.queue_ok(include_bytes!("fixtures/stream.json"));
    transport.queue_ok(include_bytes!("fixtures/subtitles.json"));
    let client = addon_client(transport.clone());

    client.streams("series", "tt0903747:1:1").unwrap();
    client
        .subtitles_extra(
            "movie",
            "tt0133093",
            SubtitlesExtra {
                video_hash: Some("abc".into()),
                video_size: Some(42),
                filename: Some("a b.mkv".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let requests = transport.requests();
    assert!(
        requests[1].ends_with("/stream/series/tt0903747:1:1.json"),
        "{requests:?}"
    );
    assert!(
        requests[2].ends_with(
            "/subtitles/movie/tt0133093/videoHash=abc&videoSize=42&filename=a%20b.mkv.json"
        ),
        "{requests:?}"
    );
}

#[test]
fn ssrf_blocks_metadata_loopback_and_private() {
    for (url, reason) in [
        ("https://169.254.169.254/latest", SsrfReason::Metadata),
        ("http://127.0.0.1:7000/manifest.json", SsrfReason::Loopback),
        ("http://2130706433/manifest.json", SsrfReason::Loopback),
        ("http://0x7f000001/manifest.json", SsrfReason::Loopback),
        ("http://localhost:7000/manifest.json", SsrfReason::Loopback),
        ("https://metadata.google.internal/", SsrfReason::Metadata),
        ("http://192.168.1.10:7000/", SsrfReason::Private),
        ("http://addon.local:7000/", SsrfReason::Private),
    ] {
        let transport = Arc::new(FakeTransport::default());
        let client = client_with(
            url,
            ClientConfig::default(),
            transport.clone(),
            public_resolver(),
        );
        let err = client.fetch_manifest().unwrap_err();
        assert!(
            matches!(err, Error::BlockedBySsrf { reason: r, .. } if r == reason),
            "{url}: {err:?}"
        );
        assert!(transport.requests().is_empty(), "{url} reached transport");
    }
}

#[test]
fn ssrf_opt_in_allows_loopback_but_never_metadata() {
    let config = ClientConfig {
        ssrf: SsrfPolicy::allow_local(),
        ..Default::default()
    };
    let transport = Arc::new(FakeTransport::default());
    transport.queue_ok(MANIFEST);
    let client = client_with(
        "http://127.0.0.1:7000/manifest.json",
        config.clone(),
        transport,
        public_resolver(),
    );
    client.fetch_manifest().unwrap();

    let transport = Arc::new(FakeTransport::default());
    let client = client_with(
        "http://169.254.169.254/",
        config,
        transport.clone(),
        public_resolver(),
    );
    assert!(matches!(
        client.fetch_manifest(),
        Err(Error::BlockedBySsrf {
            reason: SsrfReason::Metadata,
            ..
        })
    ));
    assert!(transport.requests().is_empty());
}

#[test]
fn ssrf_blocks_hostname_resolving_to_private() {
    // Mixed public+private answers (rebinding shape) block too.
    let resolver = Arc::new(FakeResolver(vec![
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
    ]));
    let transport = Arc::new(FakeTransport::default());
    let client = client_with(
        "https://addon.example/manifest.json",
        ClientConfig::default(),
        transport.clone(),
        resolver,
    );
    assert!(matches!(
        client.fetch_manifest(),
        Err(Error::BlockedBySsrf {
            reason: SsrfReason::Private,
            ..
        })
    ));
    assert!(transport.requests().is_empty());
}

#[test]
fn redirect_to_metadata_is_blocked_and_counts() {
    let transport = Arc::new(FakeTransport::default());
    transport.queue_status(302, Some("http://169.254.169.254/latest/meta-data/"));
    let client = addon_client(transport.clone());
    let err = client.fetch_manifest().unwrap_err();
    assert!(matches!(err, Error::InvalidRedirect { .. }), "{err:?}");
    assert_eq!(
        transport.requests().len(),
        1,
        "metadata hop never requested"
    );
    assert!(!format!("{err} {err:?}").contains(SECRET));
}

#[test]
fn redirect_chain_and_downgrade() {
    // Relative redirect within the addon works.
    let transport = Arc::new(FakeTransport::default());
    transport.queue_status(301, Some("/moved/manifest.json"));
    transport.queue_ok(MANIFEST);
    let client = addon_client(transport.clone());
    client.fetch_manifest().unwrap();
    assert_eq!(
        transport.requests()[1],
        "https://addon.example/moved/manifest.json"
    );

    // https -> http downgrade refused by default.
    let transport = Arc::new(FakeTransport::default());
    transport.queue_status(302, Some("http://addon.example/manifest.json"));
    let client = addon_client(transport);
    assert!(matches!(
        client.fetch_manifest(),
        Err(Error::InvalidRedirect { .. })
    ));

    // Hop limit enforced.
    let config = ClientConfig {
        max_redirects: 2,
        ..Default::default()
    };
    let transport = Arc::new(FakeTransport::default());
    for _ in 0..3 {
        transport.queue_status(302, Some("/loop.json"));
    }
    let client = client_with(
        "https://addon.example/manifest.json",
        config,
        transport,
        public_resolver(),
    );
    assert!(matches!(
        client.fetch_manifest(),
        Err(Error::TooManyRedirects { .. })
    ));
}

#[test]
fn size_limit_and_status_errors_are_masked() {
    let config = ClientConfig {
        max_response_bytes: 16,
        ..Default::default()
    };
    let transport = Arc::new(FakeTransport::default());
    transport.queue_ok(MANIFEST); // larger than 16 bytes
    let client = client_with(
        &format!("https://addon.example/{SECRET}"),
        config,
        transport,
        public_resolver(),
    );
    let err = client.fetch_manifest().unwrap_err();
    assert!(matches!(err, Error::TooLarge { limit: 16, .. }), "{err:?}");
    assert!(!format!("{err} {err:?}").contains(SECRET));

    let transport = Arc::new(FakeTransport::default());
    transport.queue_status(503, None);
    let client = addon_client(transport);
    let err = client.fetch_manifest().unwrap_err();
    assert!(matches!(err, Error::HttpStatus { status: 503, .. }));
    assert!(!format!("{err} {err:?}").contains(SECRET));
}

#[test]
fn circuit_breaker_opens_and_stops_traffic() {
    let config = ClientConfig {
        breaker: BreakerConfig {
            failure_threshold: 2,
            cooldown: Duration::from_secs(60),
            max_cooldown: Duration::from_secs(60),
        },
        ..Default::default()
    };
    let transport = Arc::new(FakeTransport::default());
    for _ in 0..2 {
        transport.queue(Err(TransportError::new(TransportErrorKind::Timeout)));
    }
    let client = client_with(
        "https://addon.example/manifest.json",
        config,
        transport.clone(),
        public_resolver(),
    );
    assert!(matches!(
        client.fetch_manifest(),
        Err(Error::Transport {
            kind: TransportErrorKind::Timeout,
            ..
        })
    ));
    assert!(client.fetch_manifest().is_err());
    // Third call: breaker open, no request made.
    assert!(matches!(
        client.fetch_manifest(),
        Err(Error::CircuitOpen { .. })
    ));
    assert_eq!(transport.requests().len(), 2);
}

#[test]
fn client_side_errors_do_not_trip_breaker() {
    let config = ClientConfig {
        breaker: BreakerConfig {
            failure_threshold: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let transport = Arc::new(FakeTransport::default());
    transport.queue_ok(MANIFEST);
    transport.queue_status(404, None);
    transport.queue_ok(CATALOG);
    let client = client_with(
        "https://addon.example/manifest.json",
        config,
        transport,
        public_resolver(),
    );
    client.fetch_manifest().unwrap();
    // 404 is neutral even with threshold 1.
    assert!(matches!(
        client.catalog("movie", "top", &ExtraArgs::new()),
        Err(Error::HttpStatus { status: 404, .. })
    ));
    client.catalog("movie", "top", &ExtraArgs::new()).unwrap();
}

/// Resolver that hangs well past the client deadline.
struct SlowResolver;

impl Resolver for SlowResolver {
    fn resolve(&self, _host: &str, _port: u16) -> telaneutra_addon::Result<Vec<IpAddr>> {
        std::thread::sleep(Duration::from_secs(2));
        Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))])
    }
}

#[test]
fn slow_dns_is_bounded_by_deadline() {
    let config = ClientConfig {
        timeout: Duration::from_millis(100),
        ..Default::default()
    };
    let transport = Arc::new(FakeTransport::default());
    let client = AddonClient::with_transport(
        "https://addon.example/manifest.json",
        config,
        transport.clone(),
        Arc::new(SlowResolver),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let err = client.fetch_manifest().unwrap_err();
    assert!(
        matches!(
            err,
            Error::Transport {
                kind: TransportErrorKind::Timeout,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(transport.requests().is_empty());
}
