//! End-to-end tests against a stateful fake account server on loopback,
//! speaking the real wire protocol (envelope, `type`-tagged bodies, link
//! create/read, datastore) over real sockets through the real ureq
//! transport. No real account, no real credential, no traffic off-box:
//! the loopback transport refuses non-loopback URLs and the endpoint
//! override does not exist outside `cfg(test)`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::client::{AccountClient, ClientConfig, LinkPoll};
use crate::error::Error;
use crate::session::AccountSession;
use crate::storage::{FileStorage, MemoryStorage, Storage};
use crate::types::{Descriptor, LibraryItem, Password, format_rfc3339_ms, parse_rfc3339_ms};

const EMAIL: &str = "person@example.invalid";
const SECRET_PASSWORD: &str = "SECRET-password-1";
const SECRET_URL: &str = "https://addons.example.invalid/SECRET-token/manifest.json";

fn user_json() -> Value {
    json!({"_id": "user-1", "email": EMAIL, "avatar": null, "futureField": {"kept": true}})
}

fn descriptor_json(id: &str, url: &str) -> Value {
    json!({
        "manifest": {"id": id, "name": format!("Addon {id}"), "version": "1.0.0",
                     "resources": ["stream"], "types": ["movie"],
                     "unknownManifestField": [1, 2, 3]},
        "transportUrl": url,
        "flags": {"official": false, "protected": false},
        "unknownDescriptorField": "verbatim"
    })
}

fn item_json(id: &str, mtime_ms: i64, offset: i64) -> Value {
    json!({
        "_id": id, "name": format!("Title {id}"), "type": "movie",
        "poster": null, "posterShape": "poster", "removed": false, "temp": false,
        "_ctime": format_rfc3339_ms(mtime_ms - 1000),
        "_mtime": format_rfc3339_ms(mtime_ms),
        "state": {"lastWatched": format_rfc3339_ms(mtime_ms), "timeWatched": offset,
                  "timeOffset": offset, "overallTimeWatched": offset, "timesWatched": 0,
                  "flaggedWatched": 0, "duration": 3_600_000, "videoId": id,
                  "watched": "", "noNotif": false},
        "behaviorHints": {"defaultVideoId": null, "featuredVideoId": null},
        "unknownItemField": {"verbatim": true}
    })
}

#[derive(Default)]
struct LinkState {
    auth_key: Option<String>,
    expired: bool,
    polls: usize,
}

#[derive(Default)]
struct State {
    sessions: HashSet<String>,
    next_session: usize,
    next_code: usize,
    links: HashMap<String, LinkState>,
    addons: Vec<Value>,
    library: Vec<Value>,
    /// (method, path, body) for every request, in order.
    log: Vec<(String, String, Option<Value>)>,
    /// One-shot raw response for the next request whose path contains the
    /// substring: (path_substr, status, extra_headers, body).
    fail_route: Option<(String, u16, String, String)>,
    /// Error envelopes echo request secrets in `message`, like a hostile
    /// or sloppy server; the client must never surface them.
    echo_secrets: bool,
}

struct FakeServer {
    base: String,
    state: Arc<Mutex<State>>,
}

impl FakeServer {
    fn start() -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            addons: vec![descriptor_json("org.example.one", SECRET_URL)],
            library: vec![item_json("tt0000001", 1_700_000_000_000, 60_000)],
            ..State::default()
        }));
        let server_state = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let state = Arc::clone(&server_state);
                std::thread::spawn(move || handle(&mut stream, &state));
            }
        });
        FakeServer { base, state }
    }

    fn client(&self) -> AccountClient {
        AccountClient::with_loopback_endpoints(ClientConfig::default(), &self.base)
    }

    fn session(&self) -> (AccountSession, Arc<MemoryStorage>) {
        let storage = Arc::new(MemoryStorage::new());
        (AccountSession::new(self.client(), storage.clone()), storage)
    }

    fn approve_link(&self, code: &str) {
        let mut state = self.state.lock().unwrap();
        let key = state.new_session();
        state.links.get_mut(code).unwrap().auth_key = Some(key);
    }

    fn expire_link(&self, code: &str) {
        self.state
            .lock()
            .unwrap()
            .links
            .get_mut(code)
            .unwrap()
            .expired = true;
    }

    fn link_polls(&self, code: &str) -> usize {
        self.state.lock().unwrap().links[code].polls
    }

    fn revoke_all_sessions(&self) {
        self.state.lock().unwrap().sessions.clear();
    }

    fn fail_next(&self, path_substr: &str, status: u16, headers: &str, body: &str) {
        self.state.lock().unwrap().fail_route = Some((
            path_substr.to_owned(),
            status,
            headers.to_owned(),
            body.to_owned(),
        ));
    }

    fn log(&self) -> Vec<(String, String, Option<Value>)> {
        self.state.lock().unwrap().log.clone()
    }

    fn paths(&self) -> Vec<String> {
        self.log().into_iter().map(|(_, path, _)| path).collect()
    }
}

impl State {
    fn new_session(&mut self) -> String {
        self.next_session += 1;
        let key = format!("SECRET-authkey-{}", self.next_session);
        self.sessions.insert(key.clone());
        key
    }

    fn authed(&self, body: &Value) -> bool {
        body.get("authKey")
            .and_then(Value::as_str)
            .is_some_and(|key| self.sessions.contains(key))
    }

    fn error(&self, code: i64, echo: &str) -> Value {
        let message = if self.echo_secrets {
            format!("echo {echo}")
        } else {
            "error".to_owned()
        };
        json!({"error": {"code": code, "message": message}})
    }
}

fn handle(stream: &mut std::net::TcpStream, state: &Arc<Mutex<State>>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let header_end = loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if raw.len() > 1_000_000 {
            return;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut parts = head.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let content_length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    while raw.len() - header_end < content_length {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
    let body: Option<Value> = if content_length > 0 {
        serde_json::from_slice(&raw[header_end..header_end + content_length]).ok()
    } else {
        None
    };

    let (status, extra_headers, payload) = {
        let mut state = state.lock().unwrap();
        state.log.push((method.clone(), path.clone(), body.clone()));
        if let Some((substr, status, headers, payload)) = state.fail_route.clone()
            && path.contains(&substr)
        {
            state.fail_route = None;
            (status, headers, payload)
        } else {
            let (status, value) = route(&mut state, &method, &path, body.as_ref());
            (status, String::new(), value.to_string())
        }
    };
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

fn route(state: &mut State, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let param = |name: &str| {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| value.to_owned())
        })
    };
    match (method, route) {
        ("GET", "/api/v2/create") => {
            state.next_code += 1;
            let code = format!("LINK{}", state.next_code);
            state.links.insert(code.clone(), LinkState::default());
            (
                200,
                json!({"result": {
                    "code": code,
                    "link": format!("https://link.example.invalid/{code}"),
                    "qrcode": format!("data:image/png;base64,QR-{code}")
                }}),
            )
        }
        ("GET", "/api/v2/read") => {
            let code = param("code").unwrap_or_default();
            match state.links.get_mut(&code) {
                Some(link) => {
                    link.polls += 1;
                    if link.expired {
                        (200, state.error(9, &code))
                    } else if let Some(key) = &link.auth_key {
                        (200, json!({"result": {"authKey": key}}))
                    } else {
                        (200, json!({"result": {}}))
                    }
                }
                None => (200, state.error(9, &code)),
            }
        }
        ("POST", "/api/login") => {
            let body = body.cloned().unwrap_or_default();
            let email = body
                .get("email")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let password = body
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if email != EMAIL {
                (200, state.error(2, password))
            } else if password != SECRET_PASSWORD {
                (200, state.error(3, password))
            } else {
                let key = state.new_session();
                (
                    200,
                    json!({"result": {"authKey": key, "user": user_json()}}),
                )
            }
        }
        ("POST", _) => {
            let body = body.cloned().unwrap_or_default();
            if !state.authed(&body) {
                let echo = body
                    .get("authKey")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                return (200, state.error(1, &echo));
            }
            match route {
                "/api/getUser" => (200, json!({"result": user_json()})),
                "/api/logout" => {
                    if let Some(key) = body.get("authKey").and_then(Value::as_str) {
                        state.sessions.remove(key);
                    }
                    (200, json!({"result": {}}))
                }
                "/api/addonCollectionGet" => (
                    200,
                    json!({"result": {"addons": state.addons, "lastModified": 42}}),
                ),
                "/api/addonCollectionSet" => {
                    state.addons = body
                        .get("addons")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    (200, json!({"result": {}}))
                }
                "/api/datastoreMeta" => {
                    let meta: Vec<Value> = state
                        .library
                        .iter()
                        .map(|item| {
                            json!([
                                item.get("_id").and_then(Value::as_str).unwrap_or_default(),
                                item.get("_mtime")
                                    .and_then(Value::as_str)
                                    .and_then(parse_rfc3339_ms)
                                    .unwrap_or_default()
                            ])
                        })
                        .collect();
                    (200, json!({"result": meta}))
                }
                "/api/datastoreGet" => {
                    let all = body.get("all").and_then(Value::as_bool).unwrap_or(false);
                    let ids: Vec<&str> = body
                        .get("ids")
                        .and_then(Value::as_array)
                        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let items: Vec<Value> = state
                        .library
                        .iter()
                        .filter(|item| {
                            all || item
                                .get("_id")
                                .and_then(Value::as_str)
                                .is_some_and(|id| ids.contains(&id))
                        })
                        .cloned()
                        .collect();
                    (200, json!({"result": items}))
                }
                "/api/datastorePut" => {
                    for change in body
                        .get("changes")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                    {
                        let id = change.get("_id").and_then(Value::as_str).map(str::to_owned);
                        match state
                            .library
                            .iter_mut()
                            .find(|item| item.get("_id").and_then(Value::as_str) == id.as_deref())
                        {
                            Some(existing) => *existing = change,
                            None => state.library.push(change),
                        }
                    }
                    (200, json!({"result": {}}))
                }
                _ => (404, json!({"error": {"code": 404, "message": "no route"}})),
            }
        }
        _ => (404, json!({"error": {"code": 404, "message": "no route"}})),
    }
}

fn assert_no_secrets(text: &str) {
    for secret in [SECRET_PASSWORD, "SECRET-authkey", "SECRET-token", "LINK1"] {
        assert!(!text.contains(secret), "leaked {secret} in: {text}");
    }
}

#[test]
fn full_link_journey_pull_guarded_push_sync_logout() {
    let server = FakeServer::start();
    let (mut session, storage) = server.session();
    let client = server.client();

    // Link create → pending → approved on the "official page" → ready.
    let code = client.link_create().unwrap();
    assert!(code.qrcode().contains("QR-"));
    assert_no_secrets(&format!("{code:?}"));
    assert!(matches!(
        client.link_poll(code.code()).unwrap(),
        LinkPoll::Pending
    ));
    server.approve_link(code.code());
    let auth_key = client
        .link_wait(
            code.code(),
            Duration::from_millis(1),
            Duration::from_secs(5),
            &|| false,
            &|_| {},
        )
        .unwrap();

    // Login validates the key and pulls addons + library.
    let outcome = session.login_link(auth_key).unwrap();
    assert!(outcome.pull_error.is_none(), "{:?}", outcome.pull_error);
    assert_eq!(outcome.user.email(), Some(EMAIL));
    assert_eq!(session.addons().unwrap().addons.len(), 1);
    assert_eq!(session.library().len(), 1);
    assert_eq!(session.continue_watching().len(), 1);
    assert!(storage.load().unwrap().is_some());
    assert_no_secrets(&format!("{session:?} {outcome:?}"));

    // Guarded addon push: install a second addon; the pulled descriptor
    // round-trips verbatim, unknown fields included.
    let second = Descriptor::from_raw(descriptor_json(
        "org.example.two",
        "https://two.example.invalid/manifest.json",
    ))
    .unwrap();
    assert!(session.install_addon(second).unwrap());
    {
        let state = server.state.lock().unwrap();
        assert_eq!(state.addons.len(), 2);
        assert_eq!(
            state.addons[0],
            descriptor_json("org.example.one", SECRET_URL)
        );
    }

    // Library sync push: local progress newer than remote wins.
    let mut item = session.library()[0].clone();
    assert!(item.apply_progress(None, 120_000, 3_600_000, 1_700_000_100_000));
    session.upsert_local(item);
    let sync = session.sync_library(1_700_000_100_000).unwrap();
    assert_eq!(sync.pushed, 1);
    {
        let state = server.state.lock().unwrap();
        assert_eq!(state.library[0]["state"]["timeOffset"], 120_000);
        assert_eq!(state.library[0]["unknownItemField"]["verbatim"], true);
    }

    // Library sync pull: another device wrote something newer.
    {
        let mut state = server.state.lock().unwrap();
        state.library[0] = item_json("tt0000001", 1_700_000_200_000, 240_000);
        state
            .library
            .push(item_json("tt0000002", 1_700_000_200_000, 0));
    }
    let sync = session.sync_library(1_700_000_200_000).unwrap();
    assert_eq!(sync.pulled, 2);
    assert_eq!(sync.pushed, 0);
    assert_eq!(session.library().len(), 2);

    // Logout: server session invalidated, local key deleted.
    let stored_key = storage.load().unwrap().unwrap().auth_key;
    let outcome = session.logout();
    assert!(outcome.api_error.is_none());
    assert!(!session.is_signed_in());
    assert!(storage.load().unwrap().is_none());
    assert!(matches!(
        client.get_user(&stored_key),
        Err(Error::SessionInvalid)
    ));

    // Wire hygiene: the authKey never rides in a URL, and the link flow
    // never sent a password.
    for (_, path, body) in server.log() {
        assert!(!path.contains("SECRET"), "secret in path {path}");
        let body_text = body.map(|b| b.to_string()).unwrap_or_default();
        assert!(!body_text.contains(SECRET_PASSWORD));
    }
}

#[test]
fn password_journey_rejections_and_no_echo() {
    let server = FakeServer::start();
    server.state.lock().unwrap().echo_secrets = true;
    let (mut session, storage) = server.session();

    let err = session
        .login_password(EMAIL, Password::new("wrong-SECRET".to_owned()))
        .unwrap_err();
    assert_eq!(err, Error::InvalidCredentials);
    assert_no_secrets(&format!("{err} {err:?}"));
    assert!(!format!("{err}").contains("wrong-SECRET"));

    let err = session
        .login_password(
            "nobody@example.invalid",
            Password::new(SECRET_PASSWORD.to_owned()),
        )
        .unwrap_err();
    assert_eq!(err, Error::InvalidCredentials);
    assert_no_secrets(&format!("{err} {err:?}"));
    assert!(!session.is_signed_in());
    assert!(storage.load().unwrap().is_none());

    let outcome = session
        .login_password(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap();
    assert!(outcome.pull_error.is_none());
    assert!(session.is_signed_in());

    // The password crossed the wire exactly once (the successful login;
    // the rejected attempts carried their own typed values), and it is
    // nowhere in storage.
    let stored = storage.load().unwrap().unwrap();
    assert_no_secrets(&format!("{stored:?}"));
    let login_bodies: Vec<Value> = server
        .log()
        .into_iter()
        .filter(|(_, path, _)| path == "/api/login")
        .filter_map(|(_, _, body)| body)
        .collect();
    assert_eq!(login_bodies.len(), 3);
    assert_eq!(
        login_bodies
            .iter()
            .filter(|body| body["password"] == SECRET_PASSWORD)
            .count(),
        2,
        "unknown-user attempt + successful login, never re-sent after"
    );
    for (_, path, _) in server.log() {
        assert!(!path.contains("SECRET"));
    }
}

#[test]
fn link_expire_times_out_and_cancel_stops_polling() {
    let server = FakeServer::start();
    let client = server.client();

    // Expired code: server answers an error envelope; polling is bounded
    // by the deadline and surfaces as LinkTimeout, never a hang.
    let code = client.link_create().unwrap();
    server.expire_link(code.code());
    let err = client
        .link_wait(
            code.code(),
            Duration::from_millis(10),
            Duration::from_millis(30),
            &|| false,
            &|_| {},
        )
        .unwrap_err();
    assert_eq!(err, Error::LinkTimeout);
    let polls = server.link_polls(code.code());
    assert!((3..=6).contains(&polls), "bounded polls, got {polls}");

    // Unknown code behaves the same (no oracle for code validity).
    assert!(matches!(
        client.link_poll("NOPE").unwrap(),
        LinkPoll::Pending
    ));

    // Cancel: stops before the next poll.
    let code = client.link_create().unwrap();
    let checks = std::cell::Cell::new(0usize);
    let err = client
        .link_wait(
            code.code(),
            Duration::from_millis(1),
            Duration::from_secs(60),
            &|| {
                checks.set(checks.get() + 1);
                checks.get() > 2
            },
            &|_| {},
        )
        .unwrap_err();
    assert_eq!(err, Error::Cancelled);
    assert_eq!(server.link_polls(code.code()), 2);
}

#[test]
fn session_expired_mid_session_drops_key_keeps_cache_locks_writes() {
    let server = FakeServer::start();
    let (mut session, storage) = server.session();
    session
        .login_password(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap();
    assert_eq!(session.library().len(), 1);

    // Server-side session dies (logout elsewhere, expiry, revocation).
    server.revoke_all_sessions();
    let err = session.pull_addons().unwrap_err();
    assert_eq!(err, Error::SessionInvalid);
    assert!(!session.is_signed_in(), "dead session is not signed in");
    assert!(storage.load().unwrap().is_none(), "stored key deleted");
    assert_eq!(session.library().len(), 1, "cache kept readable");

    // Writes are locked locally: no request leaves with the dead key.
    let requests_before = server.log().len();
    let descriptor = Descriptor::from_raw(descriptor_json(
        "org.example.two",
        "https://two.example.invalid/manifest.json",
    ))
    .unwrap();
    assert!(matches!(
        session.install_addon(descriptor),
        Err(Error::Locked { .. })
    ));
    assert!(matches!(
        session.sync_library(1_700_000_100_000),
        Err(Error::Locked { .. })
    ));
    assert_eq!(server.log().len(), requests_before);
}

#[test]
fn guarded_push_refuses_until_pull_and_empty_wipe_needs_confirm() {
    let server = FakeServer::start();
    let (mut session, _storage) = server.session();
    // First addon pull fails: login still succeeds, writes stay locked,
    // and the library pull is still attempted.
    server.fail_next("addonCollectionGet", 500, "", "SECRET-boom");
    let outcome = session
        .login_password(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap();
    assert_eq!(outcome.pull_error, Some(Error::Http { status: 500 }));
    assert_eq!(session.library().len(), 1, "library pull still attempted");
    assert!(session.addons().is_none());

    let descriptor = Descriptor::from_raw(descriptor_json(
        "org.example.two",
        "https://two.example.invalid/manifest.json",
    ))
    .unwrap();
    assert!(matches!(
        session.install_addon(descriptor),
        Err(Error::Locked { .. })
    ));
    assert!(
        !server
            .paths()
            .iter()
            .any(|p| p.contains("addonCollectionSet")),
        "locked session sent a write"
    );
    assert_eq!(server.state.lock().unwrap().addons.len(), 1);

    // Fresh pull unlocks; emptying the collection needs explicit confirm.
    session.pull_addons().unwrap();
    assert!(matches!(
        session.uninstall_addon(SECRET_URL, false),
        Err(Error::EmptyCollectionRefused)
    ));
    assert_eq!(server.state.lock().unwrap().addons.len(), 1);
    assert!(session.uninstall_addon(SECRET_URL, true).unwrap());
    assert!(server.state.lock().unwrap().addons.is_empty());
}

#[test]
fn http_and_envelope_errors_never_echo_secrets() {
    let server = FakeServer::start();
    server.state.lock().unwrap().echo_secrets = true;
    let client = server.client();

    // 5xx with a secret-bearing body: status only, transient.
    server.fail_next("login", 503, "", "SECRET-body");
    let err = client
        .login(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap_err();
    assert_eq!(err, Error::Http { status: 503 });
    assert!(err.is_transient());
    assert_no_secrets(&format!("{err} {err:?}"));

    // Redirect is not followed (it could carry the request off-host).
    server.fail_next(
        "login",
        302,
        "Location: https://evil.example.invalid/\r\n",
        "",
    );
    let before = server.log().len();
    let err = client
        .login(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap_err();
    assert_eq!(err, Error::Http { status: 302 });
    assert_eq!(server.log().len(), before + 1, "redirect was followed");

    // Malformed JSON: position only.
    server.fail_next("login", 200, "", "{SECRET-not-json");
    let err = client
        .login(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap_err();
    assert!(matches!(err, Error::Schema { .. }), "{err:?}");
    assert_no_secrets(&format!("{err} {err:?}"));

    // Unknown envelope code: code only, message dropped.
    server.fail_next(
        "login",
        200,
        "",
        &json!({"error": {"code": 77, "message": "echo SECRET-password-1"}}).to_string(),
    );
    let err = client
        .login(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap_err();
    assert_eq!(err, Error::Api { code: Some(77) });
    assert_no_secrets(&format!("{err} {err:?}"));

    // Oversized body: refused, not truncated into a parse.
    let small = AccountClient::with_loopback_endpoints(
        ClientConfig {
            max_response_bytes: 32,
            ..ClientConfig::default()
        },
        &server.base,
    );
    let err = small
        .login(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap_err();
    assert_eq!(
        err,
        Error::Transport {
            kind: crate::transport::TransportErrorKind::TooLarge
        }
    );
    assert!(!err.is_transient());
}

#[test]
fn restore_roundtrip_through_file_storage_and_revocation() {
    let server = FakeServer::start();
    let dir = std::env::temp_dir().join(format!("telaneutra-account-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("auth.json");
    let storage = Arc::new(FileStorage::new(path.clone()));

    let mut session = AccountSession::new(server.client(), storage.clone());
    session
        .login_password(EMAIL, Password::new(SECRET_PASSWORD.to_owned()))
        .unwrap();
    drop(session);

    // A fresh process restores from the 0600 file and pulls.
    let mut session = AccountSession::new(server.client(), storage.clone());
    let outcome = session.restore().unwrap().expect("stored session");
    assert!(outcome.pull_error.is_none());
    assert_eq!(session.library().len(), 1);
    drop(session);

    // Revoked server-side: restore reports SessionInvalid and the file
    // is gone, so the next launch starts signed out instead of looping.
    server.revoke_all_sessions();
    let mut session = AccountSession::new(server.client(), storage.clone());
    assert_eq!(session.restore().unwrap_err(), Error::SessionInvalid);
    assert!(!path.exists());
    assert!(session.restore().unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn library_item_debug_and_session_debug_redact() {
    let item = LibraryItem::from_raw(item_json("tt0000001", 1_700_000_000_000, 1)).unwrap();
    assert_no_secrets(&format!("{item:?}"));
}
