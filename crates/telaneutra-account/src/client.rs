//! The account API client: link/QR login, email+password login, user,
//! addon collection and library datastore calls.
//!
//! The account API is an undocumented compatibility surface (visible in
//! the official open-source `stremio-core`): `POST https://api.strem.io/api/<method>`
//! with a `type`-tagged JSON body and a `{result}` / `{error}` envelope,
//! plus the link flow at `https://link.stremio.com`. Endpoints are fixed
//! constants — a user-configurable account endpoint would be a
//! credential-harvesting feature, so there is deliberately no such knob.
//!
//! Write methods (`addonCollectionSet`, `datastorePut`) are crate-private:
//! the only public write path is [`crate::AccountSession`], which enforces
//! the pull-before-push guards.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::transport::{Method, Request, Transport, UreqTransport};
use crate::types::{AddonCollection, AuthKey, Descriptor, LibraryItem, Password, User};

/// Account service endpoints: one typed table, deliberately not
/// user-configurable (see module docs: a configurable account
/// endpoint would be a credential-harvesting feature). This is
/// the only service address in the product; addons and content
/// come exclusively from URLs the user provides or their account
/// already holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoints {
    /// Account API base (`POST {api}/api/<method>`).
    pub api: &'static str,
    /// Link/QR login base.
    pub link: &'static str,
}

impl Endpoints {
    /// The Stremio account service, for login compatibility.
    pub const STREMIO: Endpoints = Endpoints {
        api: "https://api.strem.io",
        link: "https://link.stremio.com",
    };
}

pub const LIBRARY_COLLECTION: &str = "libraryItem";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub timeout: Duration,
    pub connect_timeout: Duration,
    /// Cap on one response body. Library pulls can be large; anything past
    /// this is rejected, never truncated into a parse.
    pub max_response_bytes: usize,
    pub user_agent: String,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            max_response_bytes: 32 * 1024 * 1024,
            user_agent: concat!("telaneutra/", env!("CARGO_PKG_VERSION")).to_owned(),
        }
    }
}

/// A freshly created link-login code. Show `link`/`qrcode`/`code` to the
/// user; `Debug` redacts all three (the link embeds the code).
#[derive(Clone, PartialEq, Eq)]
pub struct LinkCode {
    code: String,
    link: String,
    qrcode: String,
}

impl LinkCode {
    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn link(&self) -> &str {
        &self.link
    }

    /// QR payload as returned by the server (image data or URL, verbatim).
    pub fn qrcode(&self) -> &str {
        &self.qrcode
    }
}

impl std::fmt::Debug for LinkCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkCode")
            .field("code", &"<SENSITIVE>")
            .field("link", &"<SENSITIVE>")
            .field("qrcode", &"<SENSITIVE>")
            .finish()
    }
}

/// One link-code poll.
#[derive(Debug)]
pub enum LinkPoll {
    /// The user has not finished authenticating on the official page yet.
    Pending,
    Ready(AuthKey),
}

/// Successful authentication: the session token plus the user object.
#[derive(Debug)]
pub struct AuthOutcome {
    pub auth_key: AuthKey,
    pub user: User,
}

pub struct AccountClient {
    config: ClientConfig,
    transport: Arc<dyn Transport>,
    api_url: String,
    link_url: String,
}

impl std::fmt::Debug for AccountClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountClient")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AccountClient {
    /// Client with the ureq transport (TLS-only, no redirects, no proxy).
    pub fn new(config: ClientConfig) -> AccountClient {
        let transport = UreqTransport::new(&config.user_agent, config.connect_timeout);
        AccountClient::with_transport(config, Arc::new(transport))
    }

    /// Client with an injected transport (tests use a scripted fake; no
    /// test ever performs a real login).
    pub fn with_transport(config: ClientConfig, transport: Arc<dyn Transport>) -> AccountClient {
        AccountClient {
            config,
            transport,
            api_url: Endpoints::STREMIO.api.to_owned(),
            link_url: Endpoints::STREMIO.link.to_owned(),
        }
    }

    /// Point the client at the in-crate fake account server. Test-only:
    /// release builds have fixed endpoints, because a configurable account
    /// endpoint is a credential-harvesting feature.
    #[cfg(test)]
    pub(crate) fn with_loopback_endpoints(config: ClientConfig, base: &str) -> AccountClient {
        let transport =
            UreqTransport::new_loopback_test(&config.user_agent, config.connect_timeout);
        AccountClient {
            config,
            transport: Arc::new(transport),
            api_url: base.to_owned(),
            link_url: base.to_owned(),
        }
    }

    // -- link / QR login (preferred: the password never touches us) ------

    pub fn link_create(&self) -> Result<LinkCode> {
        let result = self.call(
            Method::Get,
            &format!("{}/api/v2/create?type=Create", self.link_url),
            None,
            "link create",
        )?;
        let field = |name: &str| {
            result
                .get(name)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or(Error::Schema {
                    what: "link create",
                    line: 0,
                    column: 0,
                })
        };
        Ok(LinkCode {
            code: field("code")?,
            link: field("link")?,
            qrcode: field("qrcode").unwrap_or_default(),
        })
    }

    /// Poll once. A not-yet-linked code answers with an empty/null result
    /// or an error envelope depending on server mood; both are `Pending`
    /// here (the caller's deadline bounds the wait), while transport and
    /// 5xx failures surface so polling can back off or stop.
    pub fn link_poll(&self, code: &str) -> Result<LinkPoll> {
        if code.is_empty() {
            return Err(Error::InvalidInput {
                reason: "link code must not be empty",
            });
        }
        let url = format!(
            "{}/api/v2/read?type=Read&code={}",
            self.link_url,
            percent_encode(code)
        );
        match self.call(Method::Get, &url, None, "link read") {
            Ok(result) => match result.get("authKey").and_then(Value::as_str) {
                Some(key) if !key.is_empty() => Ok(LinkPoll::Ready(AuthKey::new(key.to_owned()))),
                _ => Ok(LinkPoll::Pending),
            },
            Err(Error::Api { .. } | Error::SessionInvalid | Error::InvalidCredentials) => {
                Ok(LinkPoll::Pending)
            }
            Err(other) => Err(other),
        }
    }

    /// Poll until ready, cancelled, or `deadline` of accumulated sleep has
    /// passed. `sleep` is injected so tests (and the UI loop) control
    /// pacing; production passes `std::thread::sleep` with a 2–3 s
    /// interval. Transient transport errors count as a pending round
    /// rather than aborting a login the user is mid-way through.
    pub fn link_wait(
        &self,
        code: &str,
        interval: Duration,
        deadline: Duration,
        cancelled: &dyn Fn() -> bool,
        sleep: &dyn Fn(Duration),
    ) -> Result<AuthKey> {
        let mut waited = Duration::ZERO;
        loop {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            match self.link_poll(code) {
                Ok(LinkPoll::Ready(key)) => return Ok(key),
                Ok(LinkPoll::Pending) => {}
                Err(err) if err.is_transient() => {}
                Err(err) => return Err(err),
            }
            if waited >= deadline {
                return Err(Error::LinkTimeout);
            }
            sleep(interval);
            waited += interval;
        }
    }

    // -- email + password login (fallback) --------------------------------

    /// Log in with email + password. The password is consumed, sent once
    /// over TLS to the fixed account host, and zeroized with the request
    /// body; it is never stored or logged by this crate.
    pub fn login(&self, email: &str, password: Password) -> Result<AuthOutcome> {
        if email.trim().is_empty() {
            return Err(Error::InvalidInput {
                reason: "email must not be empty",
            });
        }
        if password.is_empty() {
            return Err(Error::InvalidInput {
                reason: "password must not be empty",
            });
        }
        let mut body = json!({
            "type": "login",
            "email": email,
            "password": password.as_str(),
            "facebook": false,
        });
        let outcome = self.api_call("login", body.clone(), "login");
        scrub(&mut body);
        drop(password);
        let result = outcome?;
        parse_auth_outcome(result)
    }

    pub fn get_user(&self, auth_key: &AuthKey) -> Result<User> {
        let result = self.api_call(
            "getUser",
            json!({ "type": "getUser", "authKey": auth_key.as_str() }),
            "getUser",
        )?;
        // Some shapes nest the user; accept both, keep it verbatim.
        let raw = result.get("user").cloned().unwrap_or(result);
        if raw.as_object().is_none() {
            return Err(Error::Schema {
                what: "getUser",
                line: 0,
                column: 0,
            });
        }
        Ok(User::from_raw(raw))
    }

    /// Best-effort server-side session invalidation. Local credential
    /// deletion is the caller's job and must happen regardless.
    pub fn logout(&self, auth_key: &AuthKey) -> Result<()> {
        self.api_call(
            "logout",
            json!({ "type": "logout", "authKey": auth_key.as_str() }),
            "logout",
        )?;
        Ok(())
    }

    // -- addon collection ---------------------------------------------------

    pub fn addon_collection_get(&self, auth_key: &AuthKey) -> Result<AddonCollection> {
        let result = self.api_call(
            "addonCollectionGet",
            json!({
                "type": "addonCollectionGet",
                "authKey": auth_key.as_str(),
                "update": true,
            }),
            "addonCollectionGet",
        )?;
        let addons = result
            .get("addons")
            .and_then(Value::as_array)
            .ok_or(Error::Schema {
                what: "addonCollectionGet",
                line: 0,
                column: 0,
            })?;
        Ok(AddonCollection {
            addons: addons
                .iter()
                .cloned()
                .map(Descriptor::from_server)
                .collect(),
            last_modified: result.get("lastModified").cloned(),
        })
    }

    /// Full-collection replacement. Crate-private: only the session's
    /// guarded path may call this.
    pub(crate) fn addon_collection_set(
        &self,
        auth_key: &AuthKey,
        collection: &AddonCollection,
    ) -> Result<()> {
        let addons: Vec<Value> = collection
            .addons
            .iter()
            .map(|descriptor| descriptor.raw().clone())
            .collect();
        self.api_call(
            "addonCollectionSet",
            json!({
                "type": "addonCollectionSet",
                "authKey": auth_key.as_str(),
                "addons": addons,
            }),
            "addonCollectionSet",
        )?;
        Ok(())
    }

    // -- library datastore ----------------------------------------------------

    /// Remote `[id, mtimeMs]` pairs for the library collection.
    pub(crate) fn datastore_meta(&self, auth_key: &AuthKey) -> Result<Vec<(String, i64)>> {
        let result = self.api_call(
            "datastoreMeta",
            json!({
                "type": "datastoreMeta",
                "authKey": auth_key.as_str(),
                "collection": LIBRARY_COLLECTION,
            }),
            "datastoreMeta",
        )?;
        let pairs = result.as_array().ok_or(Error::Schema {
            what: "datastoreMeta",
            line: 0,
            column: 0,
        })?;
        let mut meta = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let Some(pair) = pair.as_array() else {
                continue;
            };
            let (Some(id), Some(mtime)) = (
                pair.first().and_then(Value::as_str),
                pair.get(1).and_then(Value::as_i64),
            ) else {
                continue;
            };
            meta.push((id.to_owned(), mtime));
        }
        Ok(meta)
    }

    /// Fetch library items: all of them, or the given ids. Items without a
    /// usable `_id` are skipped (mirroring core), never fatal.
    pub(crate) fn datastore_get(
        &self,
        auth_key: &AuthKey,
        ids: &[String],
        all: bool,
    ) -> Result<Vec<LibraryItem>> {
        let result = self.api_call(
            "datastoreGet",
            json!({
                "type": "datastoreGet",
                "authKey": auth_key.as_str(),
                "collection": LIBRARY_COLLECTION,
                "ids": ids,
                "all": all,
            }),
            "datastoreGet",
        )?;
        let items = result.as_array().ok_or(Error::Schema {
            what: "datastoreGet",
            line: 0,
            column: 0,
        })?;
        Ok(items
            .iter()
            .cloned()
            .filter_map(LibraryItem::from_raw)
            .collect())
    }

    pub(crate) fn datastore_put(&self, auth_key: &AuthKey, changes: &[LibraryItem]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let changes: Vec<Value> = changes.iter().map(|item| item.raw().clone()).collect();
        self.api_call(
            "datastorePut",
            json!({
                "type": "datastorePut",
                "authKey": auth_key.as_str(),
                "collection": LIBRARY_COLLECTION,
                "changes": changes,
            }),
            "datastorePut",
        )?;
        Ok(())
    }

    // -- plumbing -------------------------------------------------------------

    fn api_call(&self, method: &str, body: Value, what: &'static str) -> Result<Value> {
        self.call(
            Method::Post,
            &format!("{}/api/{method}", self.api_url),
            Some(body),
            what,
        )
    }

    /// Send one request and unwrap the `{result}` / `{error}` envelope.
    /// Bare (unenveloped) JSON is also accepted for the link endpoints.
    /// The envelope is parsed regardless of HTTP status; a non-2xx status
    /// without an envelope is an [`Error::Http`]. Raw bodies and server
    /// error messages are never surfaced.
    fn call(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
        what: &'static str,
    ) -> Result<Value> {
        let request = Request {
            method,
            url: url.to_owned(),
            body,
        };
        let response = self
            .transport
            .send(
                &request,
                self.config.timeout,
                self.config.max_response_bytes,
            )
            .map_err(|err| Error::Transport { kind: err.kind })?;
        if response.body.is_empty() {
            return if (200..300).contains(&response.status) {
                Ok(Value::Null)
            } else {
                Err(Error::Http {
                    status: response.status,
                })
            };
        }
        let value: Value = match serde_json::from_slice(&response.body) {
            Ok(value) => value,
            // A non-2xx without an envelope is an HTTP error whatever the
            // body looks like (proxy HTML, plain text); only a 2xx with an
            // unparseable body is a schema violation.
            Err(_) if !(200..300).contains(&response.status) => {
                return Err(Error::Http {
                    status: response.status,
                });
            }
            Err(err) => {
                return Err(Error::Schema {
                    what,
                    line: err.line(),
                    column: err.column(),
                });
            }
        };
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            let code = error.get("code").and_then(Value::as_i64);
            return Err(Error::from_api_code(code));
        }
        if let Some(result) = value.get("result") {
            return Ok(result.clone());
        }
        if (200..300).contains(&response.status) {
            Ok(value)
        } else {
            Err(Error::Http {
                status: response.status,
            })
        }
    }
}

fn parse_auth_outcome(result: Value) -> Result<AuthOutcome> {
    let key = result
        .get("authKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or(Error::Schema {
            what: "login",
            line: 0,
            column: 0,
        })?
        .to_owned();
    let user = result.get("user").cloned().unwrap_or(Value::Null);
    if user.as_object().is_none() {
        return Err(Error::Schema {
            what: "login",
            line: 0,
            column: 0,
        });
    }
    Ok(AuthOutcome {
        auth_key: AuthKey::new(key),
        user: User::from_raw(user),
    })
}

/// Overwrite every string in a request body before it is dropped, so the
/// password copy inside the JSON value does not linger in freed memory.
fn scrub(value: &mut Value) {
    match value {
        Value::String(text) => {
            // SAFETY: NUL fill keeps the buffer valid UTF-8, same length.
            unsafe {
                for byte in text.as_bytes_mut() {
                    *byte = 0;
                }
            }
            text.clear();
        }
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::Object(object) => object.values_mut().for_each(scrub),
        _ => {}
    }
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
