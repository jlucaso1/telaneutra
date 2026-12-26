//! Stremio-account compatibility for veinstream: sign-in, addon
//! collection, and library sync. Unofficial client; the account API is an
//! undocumented surface visible in the official open-source
//! `stremio-core` (see `docs/stremio-account-research.md`).
//!
//! - **Login**: link/QR first ([`AccountClient::link_create`] /
//!   [`AccountClient::link_wait`]) so the password never touches this
//!   client; email+password as fallback ([`AccountSession::login_password`]),
//!   consumed once and never stored. Only the `authKey` persists, through
//!   the [`Storage`] trait (OS keychain in production, `0600`
//!   [`FileStorage`] fallback).
//! - **Secrets**: [`AuthKey`]/[`Password`] redact in `Debug`, have no
//!   `Display`, and zero on drop. Errors carry kinds/codes only — never a
//!   credential, a full transport URL, or a raw response body.
//! - **Verbatim JSON**: descriptors, library items and the user object
//!   keep their raw server JSON, so unknown fields round-trip a
//!   pull → push cycle unchanged.
//! - **Guarded writes**: the only public write path is
//!   [`AccountSession`], which refuses addon/library writes until the
//!   corresponding pull succeeded this session, re-pulls before addon
//!   mutations, refuses an unconfirmed empty-collection wipe, and
//!   re-locks after an ambiguous push failure.
//! - **Library sync**: last-writer-wins by `_mtime`
//!   ([`plan_sync`]/[`AccountSession::sync_library`]); continue watching
//!   is derived ([`continue_watching`]), there is no separate endpoint.
//!
//! HTTP goes through ureq behind the [`Transport`] trait (TLS-only, no
//! redirects, no environment proxy, no default features beyond rustls),
//! so everything is testable with a scripted fake and with a stateful
//! fake account server on loopback (in-crate tests only; release builds
//! have fixed endpoints). No test performs a real login.

#[cfg(test)]
mod e2e_tests;

pub mod client;
pub mod error;
pub mod session;
pub mod storage;
pub mod sync;
pub mod transport;
pub mod types;

pub use client::{
    API_URL, AccountClient, AuthOutcome, ClientConfig, LIBRARY_COLLECTION, LINK_API_URL, LinkCode,
    LinkPoll,
};
pub use error::{Error, Result};
pub use session::{AccountSession, LoginOutcome, LogoutOutcome, SyncOutcome};
pub use storage::{FileStorage, MemoryStorage, Storage, StoredAuth};
pub use sync::{
    SyncPlan, TOMBSTONE_SYNC_WINDOW_MS, continue_watching, merge_pulled, plan_sync, should_sync,
};
pub use transport::{
    Method, Request, Response, Transport, TransportError, TransportErrorKind, UreqTransport,
};
pub use types::{
    AddonCollection, AuthKey, Descriptor, LibraryItem, Password, User, format_rfc3339_ms,
    parse_rfc3339_ms,
};
