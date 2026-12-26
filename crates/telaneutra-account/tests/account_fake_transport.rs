//! Scripted-fake tests: no network, no real login, ever.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use telaneutra_account::{
    AccountClient, AccountSession, ClientConfig, Descriptor, Error, FileStorage, LibraryItem,
    LinkPoll, MemoryStorage, Method, Password, Request, Response, Storage, Transport,
    TransportError, TransportErrorKind, continue_watching, format_rfc3339_ms, parse_rfc3339_ms,
    plan_sync,
};

#[derive(Debug, Clone)]
struct Recorded {
    method: Method,
    url: String,
    body: Option<Value>,
}

#[derive(Default)]
struct FakeTransport {
    script: Mutex<VecDeque<Result<Response, TransportError>>>,
    recorded: Mutex<Vec<Recorded>>,
}

impl FakeTransport {
    fn new() -> Arc<FakeTransport> {
        Arc::new(FakeTransport::default())
    }

    fn push_json(&self, status: u16, value: Value) {
        self.script.lock().unwrap().push_back(Ok(Response {
            status,
            body: serde_json::to_vec(&value).unwrap(),
        }));
    }

    fn push_result(&self, result: Value) {
        self.push_json(200, json!({ "result": result }));
    }

    fn push_error_code(&self, code: i64) {
        self.push_json(
            200,
            json!({ "error": { "code": code, "message": "echo SECRET-echo" } }),
        );
    }

    fn push_transport_error(&self, kind: TransportErrorKind) {
        self.script
            .lock()
            .unwrap()
            .push_back(Err(TransportError::new(kind)));
    }

    fn recorded(&self) -> Vec<Recorded> {
        self.recorded.lock().unwrap().clone()
    }

    fn methods(&self) -> Vec<String> {
        self.recorded()
            .iter()
            .map(|r| r.url.rsplit('/').next().unwrap_or_default().to_owned())
            .collect()
    }
}

impl Transport for FakeTransport {
    fn send(
        &self,
        request: &Request,
        _timeout: Duration,
        _max_bytes: usize,
    ) -> Result<Response, TransportError> {
        self.recorded.lock().unwrap().push(Recorded {
            method: request.method,
            url: request.url.clone(),
            body: request.body.clone(),
        });
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .expect("fake transport script exhausted")
    }
}

fn make_session(fake: &Arc<FakeTransport>) -> (AccountSession, Arc<MemoryStorage>) {
    let storage = Arc::new(MemoryStorage::new());
    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    (AccountSession::new(client, storage.clone()), storage)
}

fn user_json() -> Value {
    json!({
        "_id": "user-1",
        "email": "person@example.invalid",
        "avatar": null,
        "futureField": { "kept": true }
    })
}

fn descriptor_json(id: &str, url: &str) -> Value {
    json!({
        "manifest": {
            "id": id,
            "name": format!("Addon {id}"),
            "version": "1.0.0",
            "resources": ["stream"],
            "types": ["movie"],
            "unknownManifestField": [1, 2, 3]
        },
        "transportUrl": url,
        "flags": { "official": false, "protected": false },
        "unknownDescriptorField": "verbatim"
    })
}

fn item_json(id: &str, mtime_ms: i64, offset: i64) -> Value {
    json!({
        "_id": id,
        "name": format!("Title {id}"),
        "type": "movie",
        "poster": "https://example.invalid/poster.jpg",
        "removed": false,
        "temp": false,
        "_ctime": format_rfc3339_ms(mtime_ms),
        "_mtime": format_rfc3339_ms(mtime_ms),
        "state": {
            "lastWatched": format_rfc3339_ms(mtime_ms),
            "timeWatched": offset,
            "timeOffset": offset,
            "duration": 3_600_000,
            "videoId": id,
            "unknownStateField": true
        },
        "unknownItemField": { "verbatim": 42 }
    })
}

/// Script a full password login + initial pull (addons, library).
fn script_login(fake: &FakeTransport, addons: Vec<Value>, library: Vec<Value>) {
    fake.push_result(json!({ "authKey": "SECRET-auth-key", "user": user_json() }));
    fake.push_result(json!({ "addons": addons, "lastModified": "2026-12-26T00:00:00Z" }));
    fake.push_result(Value::Array(library));
}

fn login(fake: &Arc<FakeTransport>) -> (AccountSession, Arc<MemoryStorage>) {
    let (mut session, storage) = make_session(fake);
    let outcome = session
        .login_password(
            "person@example.invalid",
            Password::new("SECRET-password".to_owned()),
        )
        .unwrap();
    assert!(outcome.pull_error.is_none(), "{:?}", outcome.pull_error);
    (session, storage)
}

// -- secrets -----------------------------------------------------------------

#[test]
fn debug_never_prints_secrets() {
    let fake = FakeTransport::new();
    script_login(
        &fake,
        vec![descriptor_json(
            "a",
            "https://host.invalid/SECRET-config/manifest.json",
        )],
        vec![item_json("tt1", 1_000, 10)],
    );
    let (session, storage) = login(&fake);

    for rendered in [
        format!("{:?}", Password::new("SECRET-password".to_owned())),
        format!("{:?}", session),
        format!("{:?}", session.addons().unwrap()),
        format!("{:?}", session.library()),
        format!("{:?}", storage.load().unwrap().unwrap()),
        format!(
            "{:?}",
            Request {
                method: Method::Post,
                url: "https://link.stremio.com/read?code=SECRET-code".to_owned(),
                body: Some(json!({ "authKey": "SECRET-auth-key" })),
            }
        ),
    ] {
        assert!(!rendered.contains("SECRET"), "leaked in {rendered}");
    }
    assert!(format!("{:?}", Password::new("x".into())).contains("<SENSITIVE>"));
}

#[test]
fn password_is_sent_once_and_never_stored() {
    let fake = FakeTransport::new();
    script_login(&fake, vec![], vec![]);
    let (_session, storage) = login(&fake);

    let recorded = fake.recorded();
    assert_eq!(recorded[0].url, "https://api.strem.io/api/login");
    assert_eq!(recorded[0].method, Method::Post);
    assert_eq!(
        recorded[0].body,
        Some(json!({
            "type": "login",
            "email": "person@example.invalid",
            "password": "SECRET-password",
            "facebook": false
        }))
    );
    // Only the login request carries the password; storage holds the key.
    for request in &recorded[1..] {
        assert!(
            !request
                .body
                .as_ref()
                .unwrap()
                .to_string()
                .contains("SECRET-password"),
            "password leaked into {:?}",
            request.url
        );
    }
    let stored = storage.load().unwrap().unwrap();
    assert_eq!(stored.user_id, "user-1");
    assert_eq!(stored.email.as_deref(), Some("person@example.invalid"));
}

#[test]
fn login_rejections_map_to_typed_errors_without_echo() {
    for (code, expected) in [
        (3, Error::InvalidCredentials),
        (2, Error::InvalidCredentials),
        (1, Error::SessionInvalid),
        (99, Error::Api { code: Some(99) }),
    ] {
        let fake = FakeTransport::new();
        fake.push_error_code(code);
        let (mut session, storage) = make_session(&fake);
        let err = session
            .login_password("a@b.invalid", Password::new("SECRET-password".into()))
            .unwrap_err();
        assert_eq!(err, expected);
        assert!(!err.to_string().contains("SECRET"));
        assert!(!session.is_signed_in());
        assert!(storage.load().unwrap().is_none());
    }
}

#[test]
fn empty_credentials_are_rejected_without_network() {
    let fake = FakeTransport::new();
    let (mut session, _) = make_session(&fake);
    assert!(matches!(
        session.login_password("  ", Password::new("x".into())),
        Err(Error::InvalidInput { .. })
    ));
    assert!(matches!(
        session.login_password("a@b.invalid", Password::new(String::new())),
        Err(Error::InvalidInput { .. })
    ));
    assert!(fake.recorded().is_empty());
}

// -- link flow -----------------------------------------------------------------

#[test]
fn link_create_poll_pending_then_ready() {
    let fake = FakeTransport::new();
    fake.push_json(
        200,
        json!({
            "code": "SECRET-code",
            "link": "https://link.stremio.com/SECRET-code",
            "qrcode": "data:image/png;base64,SECRET"
        }),
    );
    fake.push_result(Value::Null);
    fake.push_error_code(7); // not-yet-linked error envelope = pending
    fake.push_result(json!({ "authKey": "SECRET-auth-key" }));

    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    let link = client.link_create().unwrap();
    assert_eq!(link.code(), "SECRET-code");
    assert!(!format!("{link:?}").contains("SECRET"));

    assert!(matches!(
        client.link_poll(link.code()).unwrap(),
        LinkPoll::Pending
    ));
    assert!(matches!(
        client.link_poll(link.code()).unwrap(),
        LinkPoll::Pending
    ));
    let LinkPoll::Ready(key) = client.link_poll(link.code()).unwrap() else {
        panic!("expected ready");
    };
    assert!(!format!("{key:?}").contains("SECRET"));

    let urls: Vec<String> = fake.recorded().iter().map(|r| r.url.clone()).collect();
    assert_eq!(
        urls[0],
        "https://link.stremio.com/api/v2/create?type=Create"
    );
    assert_eq!(
        urls[1],
        "https://link.stremio.com/api/v2/read?type=Read&code=SECRET-code"
    );
}

#[test]
fn link_wait_honours_cancel_deadline_and_transient_errors() {
    let fake = FakeTransport::new();
    fake.push_transport_error(TransportErrorKind::Timeout);
    fake.push_result(json!({ "authKey": "k" }));
    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    let sleeps = Mutex::new(0);
    let key = client
        .link_wait(
            "code",
            Duration::from_secs(2),
            Duration::from_secs(60),
            &|| false,
            &|_| *sleeps.lock().unwrap() += 1,
        )
        .unwrap();
    assert!(!key.is_empty());
    assert_eq!(*sleeps.lock().unwrap(), 1);

    // Cancel before any poll: no network.
    let fake = FakeTransport::new();
    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    assert_eq!(
        client
            .link_wait(
                "c",
                Duration::from_secs(1),
                Duration::from_secs(9),
                &|| true,
                &|_| {}
            )
            .unwrap_err(),
        Error::Cancelled
    );
    assert!(fake.recorded().is_empty());

    // Deadline: pending forever stops after the budget of sleeps.
    let fake = FakeTransport::new();
    for _ in 0..10 {
        fake.push_result(Value::Null);
    }
    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    assert_eq!(
        client
            .link_wait(
                "c",
                Duration::from_secs(2),
                Duration::from_secs(5),
                &|| false,
                &|_| {}
            )
            .unwrap_err(),
        Error::LinkTimeout
    );
    assert_eq!(fake.recorded().len(), 4); // polls at 0,2,4,6s of sleep budget
}

#[test]
fn link_login_validates_key_then_pulls() {
    let fake = FakeTransport::new();
    fake.push_result(json!({ "authKey": "SECRET-auth-key" })); // link read
    fake.push_result(user_json()); // getUser
    fake.push_result(json!({ "addons": [], "lastModified": null }));
    fake.push_result(json!([]));
    let (mut session, storage) = make_session(&fake);
    let key = match session.client().link_poll("code").unwrap() {
        LinkPoll::Ready(key) => key,
        LinkPoll::Pending => panic!("expected ready"),
    };
    let outcome = session.login_link(key).unwrap();
    assert!(outcome.pull_error.is_none());
    assert_eq!(outcome.user.id(), Some("user-1"));
    assert!(storage.load().unwrap().is_some());
    assert_eq!(
        fake.methods(),
        [
            "read?type=Read&code=code",
            "getUser",
            "addonCollectionGet",
            "datastoreGet"
        ]
    );
}

// -- addon collection guards ---------------------------------------------------

#[test]
fn no_pull_no_addon_write_and_no_network() {
    let fake = FakeTransport::new();
    // Login succeeds, addon pull fails: signed in but locked. The library
    // pull is still attempted (and also fails here).
    fake.push_result(json!({ "authKey": "k", "user": user_json() }));
    fake.push_transport_error(TransportErrorKind::Connect);
    fake.push_transport_error(TransportErrorKind::Connect);
    let (mut session, _) = make_session(&fake);
    let outcome = session
        .login_password("a@b.invalid", Password::new("pw".into()))
        .unwrap();
    assert!(outcome.pull_error.is_some());
    assert!(session.is_signed_in());
    assert!(session.addons().is_none());

    let before = fake.recorded().len();
    let descriptor =
        Descriptor::from_raw(descriptor_json("x", "https://h.invalid/manifest.json")).unwrap();
    assert_eq!(
        session.install_addon(descriptor).unwrap_err(),
        Error::Locked { what: "addon" }
    );
    assert_eq!(
        session
            .uninstall_addon("https://h.invalid/manifest.json", true)
            .unwrap_err(),
        Error::Locked { what: "addon" }
    );
    assert_eq!(
        fake.recorded().len(),
        before,
        "locked write touched network"
    );
}

#[test]
fn install_preserves_verbatim_and_repulls_before_push() {
    let existing = descriptor_json("a", "https://a.invalid/SECRET-config/manifest.json");
    let fake = FakeTransport::new();
    script_login(&fake, vec![existing.clone()], vec![]);
    let (mut session, _) = login(&fake);

    // Another device installed "b" since our pull; the re-pull must see it
    // and the push must preserve both descriptors byte-for-byte (as JSON).
    let other = descriptor_json("b", "https://b.invalid/manifest.json");
    fake.push_result(json!({ "addons": [existing.clone(), other.clone()], "lastModified": 2 }));
    fake.push_result(Value::Null); // addonCollectionSet
    let mine = descriptor_json("c", "https://c.invalid/manifest.json");
    assert!(
        session
            .install_addon(Descriptor::from_raw(mine.clone()).unwrap())
            .unwrap()
    );

    let recorded = fake.recorded();
    let set = recorded.last().unwrap();
    assert_eq!(set.url, "https://api.strem.io/api/addonCollectionSet");
    assert_eq!(
        set.body.as_ref().unwrap()["addons"],
        json!([existing, other, mine]),
        "unknown fields / order must round-trip verbatim"
    );
    assert_eq!(session.addons().unwrap().addons.len(), 3);
}

#[test]
fn install_noop_and_uninstall_empty_guard() {
    let only = descriptor_json("a", "https://a.invalid/manifest.json");
    let fake = FakeTransport::new();
    script_login(&fake, vec![only.clone()], vec![]);
    let (mut session, _) = login(&fake);

    // Re-installing the identical descriptor: re-pull, no push.
    fake.push_result(json!({ "addons": [only.clone()], "lastModified": 1 }));
    assert!(
        !session
            .install_addon(Descriptor::from_raw(only.clone()).unwrap())
            .unwrap()
    );
    assert!(!fake.methods().iter().any(|m| m == "addonCollectionSet"));

    // Removing the last addon without confirmation: refused, nothing sent.
    fake.push_result(json!({ "addons": [only.clone()], "lastModified": 1 }));
    assert_eq!(
        session
            .uninstall_addon("https://a.invalid/manifest.json", false)
            .unwrap_err(),
        Error::EmptyCollectionRefused
    );
    assert!(!fake.methods().iter().any(|m| m == "addonCollectionSet"));
    assert_eq!(session.addons().unwrap().addons.len(), 1);

    // With confirmation it pushes the empty collection.
    fake.push_result(json!({ "addons": [only], "lastModified": 1 }));
    fake.push_result(Value::Null);
    assert!(
        session
            .uninstall_addon("https://a.invalid/manifest.json", true)
            .unwrap()
    );
    let set = fake.recorded().pop().unwrap();
    assert_eq!(set.body.unwrap()["addons"], json!([]));
}

#[test]
fn ambiguous_addon_push_failure_relocks_until_pull() {
    let fake = FakeTransport::new();
    script_login(&fake, vec![], vec![]);
    let (mut session, _) = login(&fake);

    fake.push_result(json!({ "addons": [], "lastModified": 1 })); // re-pull
    fake.push_transport_error(TransportErrorKind::Timeout); // set: ambiguous
    let descriptor =
        Descriptor::from_raw(descriptor_json("x", "https://h.invalid/manifest.json")).unwrap();
    assert!(session.install_addon(descriptor.clone()).is_err());
    assert!(
        session.addons().is_none(),
        "must re-lock after ambiguous push"
    );

    let before = fake.recorded().len();
    assert_eq!(
        session.install_addon(descriptor.clone()).unwrap_err(),
        Error::Locked { what: "addon" }
    );
    assert_eq!(fake.recorded().len(), before);

    // Fresh pull unlocks.
    fake.push_result(json!({ "addons": [], "lastModified": 1 }));
    session.pull_addons().unwrap();
    fake.push_result(json!({ "addons": [], "lastModified": 1 }));
    fake.push_result(Value::Null);
    assert!(session.install_addon(descriptor).unwrap());
}

// -- library sync ----------------------------------------------------------------

#[test]
fn plan_sync_last_writer_wins_matrix() {
    let now = 10_000_000_000i64;
    let local = vec![
        LibraryItem::from_raw(item_json("equal", 5_000, 0)).unwrap(),
        LibraryItem::from_raw(item_json("local-newer", 6_000, 0)).unwrap(),
        LibraryItem::from_raw(item_json("remote-newer", 4_000, 0)).unwrap(),
        LibraryItem::from_raw(item_json("local-only", 6_000, 0)).unwrap(),
    ];
    let remote = vec![
        ("equal".to_owned(), 5_000),
        ("local-newer".to_owned(), 5_000),
        ("remote-newer".to_owned(), 5_000),
        ("remote-only".to_owned(), 5_000),
    ];
    let plan = plan_sync(&local, &remote, now);
    assert_eq!(plan.pull_ids, ["remote-newer", "remote-only"]);
    assert_eq!(plan.push_ids, ["local-newer", "local-only"]);
}

#[test]
fn plan_sync_tombstone_window_and_unparseable_mtime() {
    let now = parse_rfc3339_ms("2026-12-26T00:00:00Z").unwrap();
    let mut recent = item_json("recent-removed", now - 1_000, 0);
    recent["removed"] = json!(true);
    let mut old = item_json(
        "old-removed",
        now - telaneutra_account::TOMBSTONE_SYNC_WINDOW_MS - 1_000,
        0,
    );
    old["removed"] = json!(true);
    let mut broken = item_json("broken", now, 0);
    broken["_mtime"] = json!("not-a-date");
    let local: Vec<LibraryItem> = [recent, old, broken]
        .into_iter()
        .map(|v| LibraryItem::from_raw(v).unwrap())
        .collect();
    let plan = plan_sync(&local, &[("broken".to_owned(), now)], now);
    assert_eq!(plan.push_ids, ["recent-removed"]);
    assert_eq!(plan.pull_ids, ["broken"]);
}

#[test]
fn sync_library_pulls_pushes_and_derives_continue_watching() {
    let fake = FakeTransport::new();
    script_login(
        &fake,
        vec![],
        vec![
            item_json("tt-old", 1_000, 100),
            item_json("tt-equal", 2_000, 0),
        ],
    );
    let (mut session, _) = login(&fake);

    // Local progress edit on tt-old (newer), remote has newer tt-new.
    let mut edited = session.library()[0].clone();
    assert!(edited.apply_progress(Some("tt-old"), 500, 3_600_000, 9_000));
    session.upsert_local(edited);

    fake.push_result(json!([
        ["tt-old", 1_000],
        ["tt-equal", 2_000],
        ["tt-new", 8_000]
    ]));
    fake.push_result(json!([item_json("tt-new", 8_000, 700)])); // datastoreGet
    fake.push_result(Value::Null); // datastorePut
    let outcome = session.sync_library(10_000).unwrap();
    assert_eq!(outcome.pulled, 1);
    assert_eq!(outcome.pushed, 1);
    assert_eq!(outcome.plan.pull_ids, ["tt-new"]);
    assert_eq!(outcome.plan.push_ids, ["tt-old"]);

    let recorded = fake.recorded();
    let get = &recorded[recorded.len() - 2];
    assert_eq!(get.body.as_ref().unwrap()["ids"], json!(["tt-new"]));
    assert_eq!(get.body.as_ref().unwrap()["all"], json!(false));
    let put = recorded.last().unwrap();
    let changes = &put.body.as_ref().unwrap()["changes"];
    assert_eq!(changes.as_array().unwrap().len(), 1);
    assert_eq!(changes[0]["_id"], "tt-old");
    assert_eq!(changes[0]["state"]["timeOffset"], 500);
    assert_eq!(changes[0]["unknownItemField"], json!({ "verbatim": 42 }));

    let watching: Vec<&str> = session
        .continue_watching()
        .iter()
        .map(|item| item.id().unwrap())
        .collect();
    assert_eq!(watching, ["tt-old", "tt-new"]); // recency: 9000 > 8000
}

#[test]
fn sync_requires_initial_pull_and_relocks_on_push_failure() {
    let fake = FakeTransport::new();
    fake.push_result(json!({ "authKey": "k", "user": user_json() }));
    fake.push_result(json!({ "addons": [], "lastModified": null }));
    fake.push_transport_error(TransportErrorKind::Connect); // library pull fails
    let (mut session, _) = make_session(&fake);
    let outcome = session
        .login_password("a@b.invalid", Password::new("pw".into()))
        .unwrap();
    assert!(outcome.pull_error.is_some());

    let before = fake.recorded().len();
    assert_eq!(
        session.sync_library(1_000).unwrap_err(),
        Error::Locked { what: "library" }
    );
    assert_eq!(fake.recorded().len(), before, "locked sync touched network");

    // Pull, edit, push fails ambiguously: re-locked.
    fake.push_result(json!([item_json("tt1", 1_000, 0)]));
    session.pull_library().unwrap();
    let mut edited = session.library()[0].clone();
    assert!(edited.apply_progress(None, 42, 0, 5_000));
    session.upsert_local(edited);
    fake.push_result(json!([["tt1", 1_000]])); // meta
    fake.push_transport_error(TransportErrorKind::Timeout); // put
    assert!(session.sync_library(6_000).is_err());
    assert_eq!(
        session.sync_library(6_000).unwrap_err(),
        Error::Locked { what: "library" }
    );
}

#[test]
fn continue_watching_filters_and_orders() {
    let mut removed = item_json("removed", 9_000, 100);
    removed["removed"] = json!(true);
    let mut temp_removed = item_json("temp", 8_000, 100);
    temp_removed["removed"] = json!(true);
    temp_removed["temp"] = json!(true);
    let mut other = item_json("other", 9_500, 100);
    other["type"] = json!("other");
    let items: Vec<LibraryItem> = [
        item_json("a", 1_000, 100),
        item_json("b", 3_000, 100),
        item_json("finished", 9_900, 0),
        removed,
        temp_removed,
        other,
    ]
    .into_iter()
    .map(|v| LibraryItem::from_raw(v).unwrap())
    .collect();
    let ids: Vec<&str> = continue_watching(&items)
        .iter()
        .map(|item| item.id().unwrap())
        .collect();
    assert_eq!(ids, ["temp", "b", "a"]);
}

#[test]
fn progress_noop_does_not_bump_mtime() {
    let mut item = LibraryItem::from_raw(item_json("tt1", 1_000, 500)).unwrap();
    assert!(!item.apply_progress(Some("tt1"), 500, 3_600_000, 9_999));
    assert_eq!(item.mtime_ms(), Some(1_000));
    assert!(item.apply_progress(Some("tt1"), 501, 3_600_000, 9_999));
    assert_eq!(item.mtime_ms(), Some(9_999));
    assert_eq!(item.last_watched_ms(), Some(9_999));

    assert!(item.set_removed(true, 10_000));
    assert!(item.removed() && !item.temp());
    assert!(!item.set_removed(true, 11_000));
    assert_eq!(item.mtime_ms(), Some(10_000));
}

// -- envelope / schema robustness -------------------------------------------------

#[test]
fn envelope_http_and_schema_errors_never_echo_body() {
    // Error envelope on a 4xx still maps by code.
    let fake = FakeTransport::new();
    fake.push_json(401, json!({ "error": { "code": 1, "message": "SECRET" } }));
    let (mut session, _) = make_session(&fake);
    assert_eq!(
        session
            .login_password("a@b.invalid", Password::new("pw".into()))
            .unwrap_err(),
        Error::SessionInvalid
    );

    // Non-envelope 500.
    let fake = FakeTransport::new();
    fake.push_json(500, json!({ "oops": "SECRET" }));
    let (mut session, _) = make_session(&fake);
    let err = session
        .login_password("a@b.invalid", Password::new("pw".into()))
        .unwrap_err();
    assert_eq!(err, Error::Http { status: 500 });
    assert!(err.is_transient());
    assert!(!err.to_string().contains("SECRET"));

    // Malformed JSON: position only.
    let fake = FakeTransport::new();
    fake.script.lock().unwrap().push_back(Ok(Response {
        status: 200,
        body: b"{\"authKey\": SECRET".to_vec(),
    }));
    let (mut session, _) = make_session(&fake);
    let err = session
        .login_password("a@b.invalid", Password::new("pw".into()))
        .unwrap_err();
    assert!(matches!(err, Error::Schema { .. }));
    assert!(!format!("{err:?}").contains("SECRET"));

    // Result missing authKey: schema error, not a panic / empty session.
    let fake = FakeTransport::new();
    fake.push_result(json!({ "user": user_json() }));
    let (mut session, _) = make_session(&fake);
    assert!(matches!(
        session.login_password("a@b.invalid", Password::new("pw".into())),
        Err(Error::Schema { .. })
    ));
    assert!(!session.is_signed_in());
}

#[test]
fn invalid_library_items_are_skipped_not_fatal() {
    let fake = FakeTransport::new();
    script_login(
        &fake,
        vec![],
        vec![
            json!({ "name": "no id" }),
            item_json("tt1", 1_000, 0),
            json!(42),
        ],
    );
    let (session, _) = login(&fake);
    assert_eq!(session.library().len(), 1);
    assert_eq!(session.library()[0].id(), Some("tt1"));
}

// -- storage ------------------------------------------------------------------------

#[test]
fn file_storage_is_0600_atomic_and_clears() {
    let dir = std::env::temp_dir().join(format!("telaneutra-account-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("nested").join("auth.json");
    let storage = FileStorage::new(&path);

    assert!(storage.load().unwrap().is_none());
    storage.clear().unwrap(); // clearing nothing is fine

    let fake = FakeTransport::new();
    script_login(&fake, vec![], vec![]);
    let client = AccountClient::with_transport(ClientConfig::default(), fake);
    let mut session = AccountSession::new(client, Arc::new(FileStorage::new(&path)));
    session
        .login_password(
            "person@example.invalid",
            Password::new("SECRET-password".into()),
        )
        .unwrap();

    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(contents.contains("SECRET-auth-key"));
    assert!(!contents.contains("SECRET-password"), "password persisted!");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
    }
    assert!(
        !path.with_extension("tmp").exists(),
        "temp file left behind"
    );

    let loaded = storage.load().unwrap().unwrap();
    assert_eq!(loaded.user_id, "user-1");

    // A file left world-readable is tightened on load.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        storage.load().unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    storage.clear().unwrap();
    assert!(!path.exists());
    assert!(storage.load().unwrap().is_none());

    // Corrupt contents are a typed error, never a panic or partial auth.
    std::fs::write(&path, b"{not json").unwrap();
    assert_eq!(storage.load().unwrap_err(), Error::StorageCorrupt);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restore_validates_and_session_invalid_deletes_key() {
    let fake = FakeTransport::new();
    script_login(&fake, vec![], vec![item_json("tt1", 1_000, 5)]);
    let (session, storage) = login(&fake);
    drop(session);

    // Restore: getUser + pull, no password anywhere.
    fake.push_result(user_json());
    fake.push_result(json!({ "addons": [], "lastModified": null }));
    fake.push_result(json!([item_json("tt1", 1_000, 5)]));
    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    let mut restored = AccountSession::new(client, storage.clone());
    let outcome = restored.restore().unwrap().unwrap();
    assert!(outcome.pull_error.is_none());
    assert_eq!(restored.library().len(), 1);

    // Server now rejects the key: restore deletes it and clears local.
    fake.push_error_code(1);
    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    let mut restored = AccountSession::new(client, storage.clone());
    assert_eq!(restored.restore().unwrap_err(), Error::SessionInvalid);
    assert!(storage.load().unwrap().is_none());
    assert!(!restored.is_signed_in());

    // Nothing stored: Ok(None), no network.
    let before = fake.recorded().len();
    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    let mut empty = AccountSession::new(client, storage);
    assert!(empty.restore().unwrap().is_none());
    assert_eq!(fake.recorded().len(), before);
}

#[test]
fn logout_clears_local_even_when_api_fails() {
    let fake = FakeTransport::new();
    script_login(&fake, vec![], vec![item_json("tt1", 1_000, 5)]);
    let (mut session, storage) = login(&fake);

    fake.push_transport_error(TransportErrorKind::Connect);
    let outcome = session.logout();
    assert!(outcome.api_error.is_some());
    assert!(!session.is_signed_in());
    assert!(session.library().is_empty());
    assert!(session.addons().is_none());
    assert!(storage.load().unwrap().is_none());

    // Logout while signed out: no network, no error.
    let before = fake.recorded().len();
    assert!(session.logout().api_error.is_none());
    assert_eq!(fake.recorded().len(), before);
}

#[test]
fn account_switch_does_not_leak_previous_library() {
    let fake = FakeTransport::new();
    script_login(&fake, vec![], vec![item_json("tt1", 1_000, 5)]);
    let (mut session, _) = login(&fake);
    assert_eq!(session.library().len(), 1);

    // Second login whose pull fails: previous account data must be gone,
    // not presented as the new account's.
    fake.push_result(json!({ "authKey": "k2", "user": user_json() }));
    // Both pulls are attempted even when the first fails.
    fake.push_transport_error(TransportErrorKind::Connect);
    fake.push_transport_error(TransportErrorKind::Connect);
    let outcome = session
        .login_password("other@example.invalid", Password::new("pw".into()))
        .unwrap();
    assert!(outcome.pull_error.is_some());
    assert!(session.library().is_empty());
    assert!(session.addons().is_none());
}

// -- timestamps ------------------------------------------------------------------------

#[test]
fn rfc3339_parse_format_round_trip() {
    for (text, ms) in [
        ("1970-01-01T00:00:00Z", 0),
        ("1970-01-01T00:00:00.500Z", 500),
        ("2026-12-26T14:40:05.123Z", 1_798_296_005_123),
        ("2026-12-26T11:40:05-03:00", 1_798_296_005_000),
        ("2026-12-26T20:10:05+05:30", 1_798_296_005_000),
    ] {
        assert_eq!(parse_rfc3339_ms(text), Some(ms), "{text}");
    }
    assert_eq!(
        format_rfc3339_ms(1_798_296_005_123),
        "2026-12-26T14:40:05.123Z"
    );
    assert_eq!(format_rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
    for bad in [
        "",
        "2026-13-01T00:00:00Z",
        "2026-12-26",
        "2026-12-26T25:00:00Z",
        "x",
    ] {
        assert_eq!(parse_rfc3339_ms(bad), None, "{bad}");
    }
    // Round-trip across a leap day.
    let ms = parse_rfc3339_ms("2028-02-29T23:59:59.999Z").unwrap();
    assert_eq!(format_rfc3339_ms(ms), "2028-02-29T23:59:59.999Z");
}

#[cfg(unix)]
#[test]
fn file_storage_refuses_symlinks() {
    let dir =
        std::env::temp_dir().join(format!("telaneutra-account-symlink-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("target.json");
    std::fs::write(&target, b"{}").unwrap();
    let path = dir.join("auth.json");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let storage = FileStorage::new(&path);
    // Load refuses to follow (and chmod) the symlink target.
    assert_eq!(storage.load().unwrap_err(), Error::StorageCorrupt);
    assert_eq!(std::fs::read(&target).unwrap(), b"{}");

    // A pre-planted symlink at the temp path fails the save instead of
    // redirecting the key into its target.
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&target, path.with_extension("tmp")).unwrap();
    let fake = FakeTransport::new();
    fake.push_result(json!({ "authKey": "SECRET-key", "user": user_json() }));
    let client = AccountClient::with_transport(ClientConfig::default(), fake);
    let mut session = AccountSession::new(client, Arc::new(FileStorage::new(&path)));
    assert!(
        session
            .login_password("person@example.invalid", Password::new("pw".into()))
            .is_err()
    );
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"{}",
        "key written through symlink"
    );
    assert!(!path.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn login_save_failure_does_not_resurrect_previous_account() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct FlakyStorage {
        inner: MemoryStorage,
        fail_save: AtomicBool,
    }
    impl Storage for FlakyStorage {
        fn load(&self) -> telaneutra_account::Result<Option<telaneutra_account::StoredAuth>> {
            self.inner.load()
        }
        fn save(&self, auth: &telaneutra_account::StoredAuth) -> telaneutra_account::Result<()> {
            if self.fail_save.load(Ordering::Relaxed) {
                return Err(Error::Storage {
                    kind: std::io::ErrorKind::PermissionDenied,
                });
            }
            self.inner.save(auth)
        }
        fn clear(&self) -> telaneutra_account::Result<()> {
            self.inner.clear()
        }
    }

    let fake = FakeTransport::new();
    let storage = Arc::new(FlakyStorage {
        inner: MemoryStorage::new(),
        fail_save: AtomicBool::new(false),
    });
    script_login(&fake, vec![], vec![]);
    let client = AccountClient::with_transport(ClientConfig::default(), fake.clone());
    let mut session = AccountSession::new(client, storage.clone());
    session
        .login_password("person@example.invalid", Password::new("pw".into()))
        .unwrap();
    assert!(storage.load().unwrap().is_some());

    // Account switch whose save fails: the previous key is already gone,
    // so a later restore cannot silently resurrect the old account.
    storage.fail_save.store(true, Ordering::Relaxed);
    fake.push_result(json!({ "authKey": "k2", "user": user_json() }));
    assert!(matches!(
        session.login_password("other@example.invalid", Password::new("pw".into())),
        Err(Error::Storage { .. })
    ));
    assert!(storage.load().unwrap().is_none());
    assert!(!session.is_signed_in());
}
