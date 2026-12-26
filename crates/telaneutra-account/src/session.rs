//! [`AccountSession`]: the guarded state machine over the raw client.
//!
//! The two ways to break a user's account are both write-path bugs —
//! `addonCollectionSet` replaces the whole collection, and a stale
//! `datastorePut` overwrites newer progress — so every write here is
//! gated:
//!
//! - **No pull, no write.** Addon writes require a successful
//!   `addonCollectionGet` in this session; library writes require a
//!   successful initial library pull. A failed or ambiguous push re-locks
//!   writes until a fresh pull succeeds.
//! - **Re-pull, re-apply.** Install/uninstall re-pull the collection and
//!   apply the mutation to the fresh list, so a concurrent edit from
//!   another device is preserved, not overwritten.
//! - **Verbatim.** Unchanged descriptors/items are pushed back as the
//!   exact JSON that was pulled.
//! - **No empty wipe.** Replacing a non-empty collection with an empty
//!   one needs an explicit caller confirmation.
//! - **Fail closed.** On session-invalid the stored key is deleted and
//!   local data is kept read-only; nothing falls back to pushing defaults.

use std::sync::Arc;

use crate::client::{AccountClient, AuthOutcome};
use crate::error::{Error, Result};
use crate::storage::{Storage, StoredAuth};
use crate::sync::{SyncPlan, continue_watching, merge_pulled, plan_sync};
use crate::types::{AddonCollection, AuthKey, Descriptor, LibraryItem, Password, User};

/// Result of a login: who signed in, plus the first pull's outcome. A
/// failed first pull does not undo the login — the session exists but
/// writes stay locked until a pull succeeds — so it is reported here
/// instead of as an `Err` that would look like "not signed in".
#[derive(Debug)]
pub struct LoginOutcome {
    pub user: User,
    pub pull_error: Option<Error>,
}

/// Result of one library sync round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub pulled: usize,
    pub pushed: usize,
    pub plan: SyncPlan,
}

/// Result of logout. Local state is always cleared; `api_error` reports
/// the best-effort server call separately.
#[derive(Debug)]
pub struct LogoutOutcome {
    pub api_error: Option<Error>,
}

pub struct AccountSession {
    client: AccountClient,
    storage: Arc<dyn Storage>,
    auth: Option<StoredAuth>,
    user: Option<User>,
    /// `None` = locked (no successful pull this session, or a push failed
    /// ambiguously since).
    addons: Option<AddonCollection>,
    library: Vec<LibraryItem>,
    library_pulled: bool,
}

impl std::fmt::Debug for AccountSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSession")
            .field("signed_in", &self.auth.is_some())
            .field("user", &self.user)
            .field("addons", &self.addons.as_ref().map(|c| c.addons.len()))
            .field("library_items", &self.library.len())
            .field("library_pulled", &self.library_pulled)
            .finish_non_exhaustive()
    }
}

impl AccountSession {
    pub fn new(client: AccountClient, storage: Arc<dyn Storage>) -> AccountSession {
        AccountSession {
            client,
            storage,
            auth: None,
            user: None,
            addons: None,
            library: Vec::new(),
            library_pulled: false,
        }
    }

    pub fn client(&self) -> &AccountClient {
        &self.client
    }

    pub fn is_signed_in(&self) -> bool {
        self.auth.is_some()
    }

    pub fn user(&self) -> Option<&User> {
        self.user.as_ref()
    }

    /// The pulled addon collection, or `None` while writes are locked
    /// (not pulled yet / pull failed / ambiguous push since).
    pub fn addons(&self) -> Option<&AddonCollection> {
        self.addons.as_ref()
    }

    pub fn library(&self) -> &[LibraryItem] {
        &self.library
    }

    pub fn library_mut(&mut self) -> &mut [LibraryItem] {
        &mut self.library
    }

    pub fn continue_watching(&self) -> Vec<&LibraryItem> {
        continue_watching(&self.library)
    }

    fn auth_key(&self) -> Result<&AuthKey> {
        self.auth
            .as_ref()
            .map(|auth| &auth.auth_key)
            .ok_or(Error::Locked { what: "account" })
    }

    // -- sign-in ------------------------------------------------------------

    /// Email+password fallback login. The password is consumed by the
    /// client call and never stored; only the returned `authKey` persists.
    pub fn login_password(&mut self, email: &str, password: Password) -> Result<LoginOutcome> {
        let outcome = self.client.login(email, password)?;
        self.adopt(outcome)
    }

    /// Finish a link/QR login: validate the polled `authKey` with
    /// `getUser`, persist it, then pull addons + library.
    pub fn login_link(&mut self, auth_key: AuthKey) -> Result<LoginOutcome> {
        let user = self.client.get_user(&auth_key)?;
        self.adopt(AuthOutcome { auth_key, user })
    }

    /// Restore a persisted session (if any) and pull. Returns `Ok(None)`
    /// when nothing is stored. A stored key the server rejects is deleted
    /// and reported as [`Error::SessionInvalid`]; local data from any
    /// previous account is never carried across.
    pub fn restore(&mut self) -> Result<Option<LoginOutcome>> {
        let Some(stored) = self.storage.load()? else {
            return Ok(None);
        };
        match self.client.get_user(&stored.auth_key) {
            Ok(user) => {
                let outcome = self.adopt(AuthOutcome {
                    auth_key: stored.auth_key,
                    user,
                })?;
                Ok(Some(outcome))
            }
            Err(Error::SessionInvalid) => {
                self.clear_local();
                let _ = self.storage.clear();
                Err(Error::SessionInvalid)
            }
            Err(other) => Err(other),
        }
    }

    fn adopt(&mut self, outcome: AuthOutcome) -> Result<LoginOutcome> {
        // Account switch isolation: nothing from a previous account (or a
        // guest library) leaks into this one.
        self.clear_local();
        let stored = StoredAuth {
            user_id: outcome.user.id().unwrap_or_default().to_owned(),
            email: outcome.user.email().map(str::to_owned),
            auth_key: outcome.auth_key,
        };
        // Clear first: if saving the new key fails, a previous account's
        // key must not resurrect on the next restore.
        self.storage.clear()?;
        self.storage.save(&stored)?;
        self.auth = Some(stored);
        self.user = Some(outcome.user.clone());
        let pull_error = self.pull_all().err();
        Ok(LoginOutcome {
            user: outcome.user,
            pull_error,
        })
    }

    fn clear_local(&mut self) {
        self.auth = None;
        self.user = None;
        self.addons = None;
        self.library = Vec::new();
        self.library_pulled = false;
    }

    // -- pulls --------------------------------------------------------------

    pub fn pull_addons(&mut self) -> Result<&AddonCollection> {
        let collection = match self.client.addon_collection_get(self.auth_key()?) {
            Ok(collection) => collection,
            Err(error) => {
                self.note_error(&error);
                return Err(error);
            }
        };
        self.addons = Some(collection);
        self.addons.as_ref().ok_or(Error::Locked { what: "addon" })
    }

    /// Initial library pull: replace the local set with the account's
    /// items (a guest library never silently merges into an account).
    pub fn pull_library(&mut self) -> Result<usize> {
        let items = match self.client.datastore_get(self.auth_key()?, &[], true) {
            Ok(items) => items,
            Err(error) => {
                self.note_error(&error);
                return Err(error);
            }
        };
        let count = items.len();
        self.library = items;
        self.library_pulled = true;
        Ok(count)
    }

    fn pull_all(&mut self) -> Result<()> {
        // Attempt both pulls even when the first fails, so one broken
        // endpoint does not leave the other half unattempted; report the
        // first error.
        let addons = self.pull_addons().map(|_| ());
        let library = self.pull_library().map(|_| ());
        addons.and(library)
    }

    /// A session the server no longer accepts is dead everywhere: drop
    /// the stored key and the signed-in state so no further write is
    /// attempted with it, but keep the pulled cache readable until the
    /// user signs in again (research §7).
    fn note_error(&mut self, error: &Error) {
        if matches!(error, Error::SessionInvalid) && self.auth.is_some() {
            self.auth = None;
            let _ = self.storage.clear();
        }
    }

    // -- addon writes (guarded) ----------------------------------------------

    /// Install (or replace, same `transportUrl`) one descriptor. Re-pulls
    /// first and applies onto the fresh collection; a no-op install sends
    /// no write. Returns whether a push happened.
    pub fn install_addon(&mut self, descriptor: Descriptor) -> Result<bool> {
        let url = descriptor
            .transport_url()
            .ok_or(Error::InvalidInput {
                reason: "descriptor has no transportUrl",
            })?
            .to_owned();
        self.mutate_addons(false, |collection| {
            match collection
                .addons
                .iter_mut()
                .find(|existing| existing.transport_url() == Some(url.as_str()))
            {
                Some(existing) if *existing == descriptor => false,
                Some(existing) => {
                    *existing = descriptor;
                    true
                }
                None => {
                    collection.addons.push(descriptor);
                    true
                }
            }
        })
    }

    /// Uninstall by `transportUrl`. Removing the last addon (pushing an
    /// empty collection) requires `confirm_empty`.
    pub fn uninstall_addon(&mut self, transport_url: &str, confirm_empty: bool) -> Result<bool> {
        let url = transport_url.to_owned();
        self.mutate_addons(confirm_empty, |collection| {
            let before = collection.addons.len();
            collection
                .addons
                .retain(|existing| existing.transport_url() != Some(url.as_str()));
            collection.addons.len() != before
        })
    }

    fn mutate_addons(
        &mut self,
        confirm_empty: bool,
        mutate: impl FnOnce(&mut AddonCollection) -> bool,
    ) -> Result<bool> {
        // Guard 1: no successful pull this session, no write — and no
        // network traffic at all, so a locked session cannot even race.
        if self.addons.is_none() {
            return Err(Error::Locked { what: "addon" });
        }
        // Guard 2: re-pull and re-apply onto the fresh list.
        let mut fresh = match self.client.addon_collection_get(self.auth_key()?) {
            Ok(fresh) => fresh,
            Err(error) => {
                self.note_error(&error);
                return Err(error);
            }
        };
        let pulled = fresh.clone();
        if !mutate(&mut fresh) {
            self.addons = Some(fresh);
            return Ok(false);
        }
        if !pulled.addons.is_empty() && fresh.addons.is_empty() && !confirm_empty {
            // Nothing was sent; local state stays the pulled collection.
            self.addons = Some(pulled);
            return Err(Error::EmptyCollectionRefused);
        }
        match self.client.addon_collection_set(self.auth_key()?, &fresh) {
            Ok(()) => {
                self.addons = Some(fresh);
                Ok(true)
            }
            Err(err) => {
                // Ambiguous: the server may have applied it. Re-lock until
                // a fresh pull proves the actual state.
                self.addons = None;
                self.note_error(&err);
                Err(err)
            }
        }
    }

    // -- library sync (guarded) ------------------------------------------------

    /// One sync round: plan against remote metadata, pull newer remote
    /// items, push newer local items (last-writer-wins by `_mtime`).
    /// Requires the initial library pull; a failed push re-locks writes
    /// until [`AccountSession::pull_library`] succeeds again.
    pub fn sync_library(&mut self, now_ms: i64) -> Result<SyncOutcome> {
        if !self.library_pulled {
            return Err(Error::Locked { what: "library" });
        }
        let auth_key = self.auth_key()?.clone();
        let remote_meta = match self.client.datastore_meta(&auth_key) {
            Ok(meta) => meta,
            Err(error) => {
                self.note_error(&error);
                return Err(error);
            }
        };
        let plan = plan_sync(&self.library, &remote_meta, now_ms);

        let mut pulled = 0;
        if !plan.pull_ids.is_empty() {
            let items = match self.client.datastore_get(&auth_key, &plan.pull_ids, false) {
                Ok(items) => items,
                Err(error) => {
                    self.note_error(&error);
                    return Err(error);
                }
            };
            pulled = merge_pulled(&mut self.library, items);
        }

        let mut pushed = 0;
        if !plan.push_ids.is_empty() {
            // Re-check against what the pull just merged: an item the pull
            // replaced with a newer remote copy must not be pushed back.
            let changes: Vec<LibraryItem> = self
                .library
                .iter()
                .filter(|item| {
                    item.id()
                        .is_some_and(|id| plan.push_ids.iter().any(|push| push == id))
                })
                .cloned()
                .collect();
            match self.client.datastore_put(&auth_key, &changes) {
                Ok(()) => pushed = changes.len(),
                Err(err) => {
                    self.library_pulled = false;
                    self.note_error(&err);
                    return Err(err);
                }
            }
        }
        Ok(SyncOutcome {
            pulled,
            pushed,
            plan,
        })
    }

    /// Insert or replace a local library item (e.g. a temp item created
    /// when playback starts). Local only; [`AccountSession::sync_library`]
    /// decides what pushes, by `_mtime`.
    pub fn upsert_local(&mut self, item: LibraryItem) {
        if let Some(id) = item.id().map(str::to_owned) {
            if let Some(existing) = self
                .library
                .iter_mut()
                .find(|existing| existing.id() == Some(id.as_str()))
            {
                *existing = item;
            } else {
                self.library.push(item);
            }
        }
    }

    // -- sign-out ---------------------------------------------------------------

    /// Best-effort API logout, then always delete the stored key and clear
    /// local account state — even when the network call fails. Other
    /// devices stay signed in (no documented logout-everywhere).
    pub fn logout(&mut self) -> LogoutOutcome {
        let api_error = match &self.auth {
            Some(auth) => self.client.logout(&auth.auth_key).err(),
            None => None,
        };
        self.clear_local();
        let storage_error = self.storage.clear().err();
        LogoutOutcome {
            api_error: api_error.or(storage_error),
        }
    }
}
