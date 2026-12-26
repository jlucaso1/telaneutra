//! The addon client: manifest filtering, SSRF-guarded fetching with manual
//! redirects, size/timeout limits and the circuit breaker, composed.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use crate::breaker::{BreakerConfig, BreakerState, CircuitBreaker, Outcome};
use crate::error::{Error, Result};
use crate::protocol::{
    CatalogExtra, CatalogResponse, ExtraArgs, Manifest, MetaResponse, ResourceKind, StreamResponse,
    SubtitlesExtra, SubtitlesResponse, UnsupportedReason, parse_catalog, parse_manifest,
    parse_meta, parse_streams, parse_subtitles,
};
use crate::ssrf::{Resolver, SsrfPolicy, SystemResolver, check_url};
use crate::transport::{Transport, TransportErrorKind, UreqTransport};
use crate::url::{BaseUrl, Host, MaskedUrl, Scheme, Url, encode_segment};

/// Client limits and containment policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    /// Overall deadline for one resource request, redirect hops included.
    pub timeout: Duration,
    /// Per-connection connect timeout (capped by the remaining deadline).
    pub connect_timeout: Duration,
    /// Maximum response body size; larger responses are rejected, never
    /// truncated into a parse.
    pub max_response_bytes: usize,
    /// Maximum redirect hops followed (each re-checked by the SSRF guard).
    pub max_redirects: u8,
    pub user_agent: String,
    pub ssrf: SsrfPolicy,
    pub breaker: BreakerConfig,
    /// Allow an https addon to redirect to plain http. Off by default: the
    /// redirect target path may carry the configuration secret, and a
    /// downgrade would put it on the wire in cleartext.
    pub allow_https_downgrade: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            timeout: Duration::from_secs(15),
            connect_timeout: Duration::from_secs(5),
            max_response_bytes: 4 * 1024 * 1024,
            max_redirects: 5,
            user_agent: concat!("telaneutra/", env!("CARGO_PKG_VERSION")).to_owned(),
            ssrf: SsrfPolicy::strict(),
            breaker: BreakerConfig::default(),
            allow_https_downgrade: false,
        }
    }
}

impl ClientConfig {
    fn validate(&self) -> Result<()> {
        if self.timeout.is_zero() {
            return Err(Error::InvalidConfig {
                reason: "timeout must be non-zero",
            });
        }
        if self.max_response_bytes == 0 {
            return Err(Error::InvalidConfig {
                reason: "max_response_bytes must be non-zero",
            });
        }
        if self.breaker.failure_threshold > 0 && self.breaker.cooldown.is_zero() {
            return Err(Error::InvalidConfig {
                reason: "breaker cooldown must be non-zero when enabled",
            });
        }
        Ok(())
    }
}

/// Client for one installed addon (one base URL). Thread-safe; share it
/// behind an `Arc`.
///
/// `Debug` prints only the masked URL — the configuration secret in the
/// path never reaches logs through this type.
pub struct AddonClient {
    base: BaseUrl,
    config: ClientConfig,
    transport: Arc<dyn Transport>,
    resolver: Arc<dyn Resolver>,
    breaker: CircuitBreaker,
    manifest: Mutex<Option<Manifest>>,
}

impl AddonClient {
    /// Client with the ureq transport and system resolver. `url` may be the
    /// manifest URL (`…/manifest.json`) or the base URL, with or without a
    /// configuration path prefix.
    pub fn new(url: &str, config: ClientConfig) -> Result<Self> {
        config.validate()?;
        let transport = UreqTransport::new(&config.user_agent, config.connect_timeout);
        Self::with_transport(url, config, Arc::new(transport), Arc::new(SystemResolver))
    }

    /// Client with injected transport/resolver (tests, custom stacks). The
    /// SSRF guard, redirect policy, limits and breaker still apply.
    pub fn with_transport(
        url: &str,
        config: ClientConfig,
        transport: Arc<dyn Transport>,
        resolver: Arc<dyn Resolver>,
    ) -> Result<Self> {
        config.validate()?;
        Ok(AddonClient {
            base: BaseUrl::parse(url)?,
            breaker: CircuitBreaker::new(config.breaker),
            config,
            transport,
            resolver,
            manifest: Mutex::new(None),
        })
    }

    /// Masked base URL, safe for UI and logs: `https://host/…`.
    pub fn masked_url(&self) -> MaskedUrl {
        self.base.masked()
    }

    pub fn breaker_state(&self) -> BreakerState {
        self.breaker.state(Instant::now())
    }

    /// Seed the manifest cache (e.g. restored from storage at startup) so
    /// resource calls can filter without a manifest fetch first.
    pub fn set_manifest(&self, manifest: Manifest) {
        *self.lock_manifest() = Some(manifest);
    }

    pub fn cached_manifest(&self) -> Option<Manifest> {
        self.lock_manifest().clone()
    }

    /// Fetch `manifest.json` from the network and cache it.
    pub fn fetch_manifest(&self) -> Result<Manifest> {
        let url = self.base.join_segments(&["manifest.json".to_owned()]);
        let manifest = self.execute(url, parse_manifest)?;
        *self.lock_manifest() = Some(manifest.clone());
        Ok(manifest)
    }

    /// Cached manifest, fetching it first when absent.
    pub fn manifest(&self) -> Result<Manifest> {
        if let Some(manifest) = self.cached_manifest() {
            return Ok(manifest);
        }
        self.fetch_manifest()
    }

    /// `GET /catalog/{type}/{id}[/{extra}].json`, after checking the
    /// manifest declares the catalog and all required extras are present.
    pub fn catalog(
        &self,
        media_type: &str,
        catalog_id: &str,
        extra: &ExtraArgs,
    ) -> Result<CatalogResponse> {
        let manifest = self.manifest()?;
        manifest
            .check_support(&ResourceKind::Catalog, media_type, None)
            .map_err(|reason| unsupported(ResourceKind::Catalog, media_type, reason))?;
        let catalog = manifest.catalog(media_type, catalog_id).ok_or_else(|| {
            unsupported(
                ResourceKind::Catalog,
                media_type,
                UnsupportedReason::CatalogNotDeclared,
            )
        })?;
        for required in catalog.required_extras() {
            if extra.get(required).is_none() {
                return Err(Error::MissingExtra {
                    catalog_id: catalog_id.to_owned(),
                    extra: required.to_owned(),
                });
            }
        }
        let url = self.resource_url(&["catalog", media_type, catalog_id], extra);
        self.execute(url, parse_catalog)
    }

    pub fn catalog_extra(
        &self,
        media_type: &str,
        catalog_id: &str,
        extra: CatalogExtra,
    ) -> Result<CatalogResponse> {
        self.catalog(media_type, catalog_id, &ExtraArgs::from(extra))
    }

    /// `GET /meta/{type}/{id}.json`.
    pub fn meta(&self, media_type: &str, id: &str) -> Result<MetaResponse> {
        self.check(ResourceKind::Meta, media_type, id)?;
        let url = self.resource_url(&["meta", media_type, id], &ExtraArgs::new());
        self.execute(url, parse_meta)
    }

    /// `GET /stream/{type}/{id}.json`. Series episode ids keep their
    /// colons: `tt1234567:1:2`.
    pub fn streams(&self, media_type: &str, id: &str) -> Result<StreamResponse> {
        self.check(ResourceKind::Stream, media_type, id)?;
        let url = self.resource_url(&["stream", media_type, id], &ExtraArgs::new());
        self.execute(url, parse_streams)
    }

    /// `GET /subtitles/{type}/{id}[/{extra}].json`.
    pub fn subtitles(
        &self,
        media_type: &str,
        id: &str,
        extra: &ExtraArgs,
    ) -> Result<SubtitlesResponse> {
        self.check(ResourceKind::Subtitles, media_type, id)?;
        let url = self.resource_url(&["subtitles", media_type, id], extra);
        self.execute(url, parse_subtitles)
    }

    pub fn subtitles_extra(
        &self,
        media_type: &str,
        id: &str,
        extra: SubtitlesExtra,
    ) -> Result<SubtitlesResponse> {
        self.subtitles(media_type, id, &ExtraArgs::from(extra))
    }

    fn check(&self, kind: ResourceKind, media_type: &str, id: &str) -> Result<()> {
        self.manifest()?
            .check_support(&kind, media_type, Some(id))
            .map_err(|reason| unsupported(kind, media_type, reason))
    }

    /// Build `{base}/{resource}/{type}/{id}[/{extra}].json` with each
    /// segment percent-encoded (colons in ids stay literal).
    fn resource_url(&self, segments: &[&str; 3], extra: &ExtraArgs) -> Url {
        let mut encoded: Vec<String> = segments.iter().map(|s| encode_segment(s)).collect();
        if extra.is_empty() {
            if let Some(last) = encoded.last_mut() {
                last.push_str(".json");
            }
        } else {
            encoded.push(format!("{}.json", extra.encode()));
        }
        self.base.join_segments(&encoded)
    }

    /// One logical request: breaker permit, then fetch+parse, then record
    /// the outcome exactly once.
    fn execute<T>(&self, url: Url, parse: fn(&[u8]) -> Result<T>) -> Result<T> {
        let permit = self
            .breaker
            .try_acquire(Instant::now())
            .map_err(|retry_after| Error::CircuitOpen { retry_after })?;
        let result = self.fetch(url).and_then(|body| parse(&body));
        let outcome = match &result {
            Ok(_) => Outcome::Success,
            Err(err) if err.counts_toward_breaker() => Outcome::Failure,
            Err(_) => Outcome::Neutral,
        };
        self.breaker.record(permit, outcome, Instant::now());
        result
    }

    /// GET with manual redirects: every hop passes the SSRF guard, the
    /// whole chain shares one deadline, and bodies are size-capped.
    fn fetch(&self, start: Url) -> Result<Vec<u8>> {
        let deadline = Instant::now() + self.config.timeout;
        let mut url = start;
        let mut hop = 0u8;
        loop {
            let remaining = self.remaining(deadline, &url)?;
            if hop == 0 {
                // A blocked base URL is a configuration problem: surfaced
                // as-is and neutral for the breaker.
                self.check_destination(&url, remaining)?;
            } else {
                // The addon chose this destination; a blocked redirect is
                // addon misbehavior and counts toward the breaker.
                self.check_destination(&url, remaining)
                    .map_err(|err| match err {
                        Error::BlockedBySsrf { .. } => Error::InvalidRedirect {
                            url: url.masked(),
                            reason: "redirect target blocked by SSRF policy",
                        },
                        other => other,
                    })?;
            }
            let remaining = self.remaining(deadline, &url)?;

            let response = self
                .transport
                .get(&url.as_string(), remaining, self.config.max_response_bytes)
                .map_err(|err| match err.kind {
                    TransportErrorKind::TooLarge => Error::TooLarge {
                        url: url.masked(),
                        limit: self.config.max_response_bytes,
                    },
                    kind => Error::Transport {
                        url: url.masked(),
                        kind,
                    },
                })?;

            match response.status {
                200..=299 => {
                    // Defense in depth against a transport that ignores
                    // the cap it was given.
                    if response.body.len() > self.config.max_response_bytes {
                        return Err(Error::TooLarge {
                            url: url.masked(),
                            limit: self.config.max_response_bytes,
                        });
                    }
                    return Ok(response.body);
                }
                301 | 302 | 303 | 307 | 308 => {
                    if hop >= self.config.max_redirects {
                        return Err(Error::TooManyRedirects { url: url.masked() });
                    }
                    let location = response.location.ok_or_else(|| Error::InvalidRedirect {
                        url: url.masked(),
                        reason: "redirect without Location header",
                    })?;
                    let next =
                        url.resolve_location(&location)
                            .map_err(|_| Error::InvalidRedirect {
                                url: url.masked(),
                                reason: "unparseable redirect Location",
                            })?;
                    if url.scheme == Scheme::Https
                        && next.scheme == Scheme::Http
                        && !self.config.allow_https_downgrade
                    {
                        return Err(Error::InvalidRedirect {
                            url: url.masked(),
                            reason: "https to http downgrade",
                        });
                    }
                    url = next;
                    hop += 1;
                }
                status => {
                    return Err(Error::HttpStatus {
                        url: url.masked(),
                        status,
                    });
                }
            }
        }
    }

    fn remaining(&self, deadline: Instant, url: &Url) -> Result<Duration> {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| Error::Transport {
                url: url.masked(),
                kind: TransportErrorKind::Timeout,
            })
    }

    /// SSRF check bounded by the request deadline. Hostname resolution goes
    /// through `getaddrinfo`, which has no timeout API, so it runs on a
    /// detached thread: on timeout the request fails and the thread is
    /// abandoned until the OS resolver returns. Literal IPs need no DNS and
    /// are checked inline.
    fn check_destination(&self, url: &Url, budget: Duration) -> Result<()> {
        if matches!(url.host, Host::Ip(_)) {
            return check_url(url, self.config.ssrf, self.resolver.as_ref());
        }
        let (tx, rx) = mpsc::channel();
        let owned_url = url.clone();
        let policy = self.config.ssrf;
        let resolver = Arc::clone(&self.resolver);
        std::thread::Builder::new()
            .name("telaneutra-addon-resolve".to_owned())
            .spawn(move || {
                let _ = tx.send(check_url(&owned_url, policy, resolver.as_ref()));
            })
            .map_err(|_| Error::Transport {
                url: url.masked(),
                kind: TransportErrorKind::Other,
            })?;
        match rx.recv_timeout(budget) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::Transport {
                url: url.masked(),
                kind: TransportErrorKind::Timeout,
            }),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::Dns {
                host: url.host.bare(),
            }),
        }
    }

    fn lock_manifest(&self) -> MutexGuard<'_, Option<Manifest>> {
        self.manifest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl fmt::Debug for AddonClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddonClient")
            .field("url", &self.base.masked())
            .field("breaker", &self.breaker_state())
            .finish_non_exhaustive()
    }
}

fn unsupported(kind: ResourceKind, media_type: &str, reason: UnsupportedReason) -> Error {
    Error::Unsupported {
        resource: kind,
        media_type: media_type.to_owned(),
        reason,
    }
}
