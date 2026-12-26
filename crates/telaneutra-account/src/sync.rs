//! Library sync planning: last-writer-wins by `_mtime` at whole-item
//! granularity, mirroring `stremio-core`'s `plan_sync_with_api`.
//!
//! The plan is a pure function of local items + remote `[id, mtime]`
//! metadata, so every conflict shape is unit-testable without a network.

use std::collections::HashMap;

use crate::types::LibraryItem;

/// How long a removal tombstone keeps syncing so other devices learn of
/// it (core keeps recently-removed items syncing for a year).
pub const TOMBSTONE_SYNC_WINDOW_MS: i64 = 365 * 24 * 60 * 60 * 1000;

/// Whether a local item is eligible to push at all: everything except an
/// old tombstone whose removal every device has had a year to learn.
pub fn should_sync(item: &LibraryItem, now_ms: i64) -> bool {
    if !item.removed() || item.temp() {
        return true;
    }
    match item.mtime_ms() {
        Some(mtime) => mtime > now_ms.saturating_sub(TOMBSTONE_SYNC_WINDOW_MS),
        // An unparseable _mtime cannot prove the tombstone is recent.
        None => false,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncPlan {
    /// Ids to fetch with `datastoreGet` (remote newer or unknown locally).
    pub pull_ids: Vec<String>,
    /// Ids to send with `datastorePut` (local newer or unknown remotely,
    /// and [`should_sync`]).
    pub push_ids: Vec<String>,
}

impl SyncPlan {
    pub fn is_empty(&self) -> bool {
        self.pull_ids.is_empty() && self.push_ids.is_empty()
    }
}

/// Plan one sync round. Equal `_mtime` is neither pulled nor pushed (the
/// items are assumed identical; re-sending would only risk overwriting).
/// A local item with an unparseable `_mtime` never pushes — it cannot
/// prove it is newer — and pulls when the remote knows the id.
pub fn plan_sync(local: &[LibraryItem], remote_meta: &[(String, i64)], now_ms: i64) -> SyncPlan {
    let local_by_id: HashMap<&str, &LibraryItem> = local
        .iter()
        .filter_map(|item| item.id().map(|id| (id, item)))
        .collect();
    let remote_by_id: HashMap<&str, i64> = remote_meta
        .iter()
        .map(|(id, mtime)| (id.as_str(), *mtime))
        .collect();

    let mut plan = SyncPlan::default();
    for (id, remote_mtime) in remote_meta {
        match local_by_id.get(id.as_str()) {
            None => plan.pull_ids.push(id.clone()),
            Some(item) => match item.mtime_ms() {
                Some(local_mtime) if local_mtime >= *remote_mtime => {}
                _ => plan.pull_ids.push(id.clone()),
            },
        }
    }
    for item in local {
        let Some(id) = item.id() else { continue };
        if !should_sync(item, now_ms) {
            continue;
        }
        let Some(local_mtime) = item.mtime_ms() else {
            continue;
        };
        match remote_by_id.get(id) {
            None => plan.push_ids.push(id.to_owned()),
            Some(remote_mtime) if local_mtime > *remote_mtime => plan.push_ids.push(id.to_owned()),
            Some(_) => {}
        }
    }
    plan
}

/// Merge pulled items into the local set, last-writer-wins: a pulled item
/// replaces the local one only when its `_mtime` is newer (or the local
/// `_mtime` is unparseable); a locally-newer item survives a stale pull.
/// Returns how many items were inserted or replaced.
pub fn merge_pulled(local: &mut Vec<LibraryItem>, pulled: Vec<LibraryItem>) -> usize {
    let mut changed = 0;
    for item in pulled {
        let Some(id) = item.id().map(str::to_owned) else {
            continue;
        };
        match local
            .iter_mut()
            .find(|existing| existing.id() == Some(id.as_str()))
        {
            Some(existing) => {
                let replace = match (existing.mtime_ms(), item.mtime_ms()) {
                    (Some(local_mtime), Some(remote_mtime)) => remote_mtime > local_mtime,
                    (None, Some(_)) => true,
                    _ => false,
                };
                if replace {
                    *existing = item;
                    changed += 1;
                }
            }
            None => {
                local.push(item);
                changed += 1;
            }
        }
    }
    changed
}

/// Continue watching, derived from the library (there is no separate
/// endpoint): in-progress, non-removed (or temp) titles, most recently
/// watched first. Ties break by id so the order is stable.
pub fn continue_watching(items: &[LibraryItem]) -> Vec<&LibraryItem> {
    let mut watching: Vec<&LibraryItem> = items
        .iter()
        .filter(|item| item.is_continue_watching())
        .collect();
    watching.sort_by(|a, b| {
        b.recency_ms()
            .cmp(&a.recency_ms())
            .then_with(|| a.id().cmp(&b.id()))
    });
    watching
}
