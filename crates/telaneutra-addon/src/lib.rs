//! Stremio-compatible addon protocol client, with containment.
//!
//! An addon is a remote HTTP service the user installs by URL. It may be
//! broken or hostile, and its URL may carry a configuration secret in a
//! path segment. This crate is the boundary:
//!
//! - **Protocol** ([`protocol`]): `manifest.json` plus the `catalog`,
//!   `meta`, `stream` and `subtitles` resources, with tolerant parsing
//!   (unknown fields ignored, numbers-as-strings, legacy spellings,
//!   malformed list entries skipped) and pure parse functions testable
//!   against JSON fixtures. Requests are filtered against the manifest's
//!   `resources`/`types`/`idPrefixes` (per-resource overrides included)
//!   before any network traffic; catalog required extras are enforced.
//! - **Containment** ([`ssrf`], [`client`]): every request and every
//!   redirect hop passes an SSRF guard (metadata/link-local/reserved always
//!   blocked; loopback/private only on explicit opt-in), one deadline and
//!   one body-size cap cover the whole redirect chain, https→http
//!   downgrades are refused, and a circuit breaker stops a dead addon from
//!   costing a timeout on every screen.
//! - **Secrets**: the base URL's path is never rendered. Errors, `Debug`
//!   and [`AddonClient::masked_url`] show `scheme://host/…` only, error
//!   bodies are discarded unread, and transport/schema errors are reduced
//!   to kinds/positions so a server echoing the URL cannot leak it.
//!
//! HTTP goes through ureq behind the [`Transport`] trait, so the client is
//! fully testable with a fake transport and resolver. Types are this
//! crate's own; nothing depends on `telaneutra-core`.
//!
//! ```no_run
//! use telaneutra_addon::{AddonClient, CatalogExtra, ClientConfig};
//!
//! let client = AddonClient::new(
//!     "https://addon.example/secret-config/manifest.json",
//!     ClientConfig::default(),
//! )?;
//! let manifest = client.fetch_manifest()?;
//! let catalog = client.catalog_extra("movie", "top", CatalogExtra {
//!     search: Some("the matrix".into()),
//!     ..Default::default()
//! })?;
//! # Ok::<(), telaneutra_addon::Error>(())
//! ```

#![forbid(unsafe_code)]

pub mod breaker;
pub mod client;
pub mod error;
pub mod protocol;
pub mod ssrf;
pub mod transport;
mod url;

pub use breaker::{BreakerConfig, BreakerState, CircuitBreaker, Outcome, Permit};
pub use client::{AddonClient, ClientConfig};
pub use error::{Error, Result};
pub use protocol::{
    CatalogDef, CatalogExtra, CatalogResponse, ConfigField, ExtraArgs, ExtraDef, Manifest,
    ManifestBehaviorHints, Meta, MetaBehaviorHints, MetaLink, MetaPreview, MetaResponse,
    ProxyHeaders, ResourceDef, ResourceKind, Stream, StreamBehaviorHints, StreamResponse, Subtitle,
    SubtitlesExtra, SubtitlesResponse, Trailer, UnsupportedReason, Video, parse_catalog,
    parse_manifest, parse_meta, parse_streams, parse_subtitles,
};
pub use ssrf::{IpClass, Resolver, SsrfPolicy, SsrfReason, SystemResolver, check_ip, classify_ip};
pub use transport::{RawResponse, Transport, TransportError, TransportErrorKind, UreqTransport};
pub use url::MaskedUrl;
