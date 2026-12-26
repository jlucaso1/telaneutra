use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    DeviceId, EventId, HttpUrl, Library, LibraryItem, MediaType, Progress, Rating, Timestamp,
    Title, WatchState, WorkId,
};

/// Ordering key of one write: when, then which device, then which event.
///
/// Timestamp alone cannot order two devices writing in the same
/// millisecond, and device alone cannot order one device writing twice;
/// the triple is a total order every replica computes identically, which
/// is what makes merge converge without a coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Stamp {
    /// Wall-clock time of the write.
    pub at: Timestamp,
    /// Device that wrote.
    pub device: DeviceId,
    /// Event that carried the write.
    pub event: EventId,
}

/// One field-level change to one library item. Events are the sync unit:
/// a device appends them locally first and ships them whenever a peer or
/// account service is reachable; order of arrival does not matter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryEvent {
    id: EventId,
    device: DeviceId,
    at: Timestamp,
    work_id: WorkId,
    kind: LibraryEventKind,
}

impl LibraryEvent {
    /// Assemble an event from its parts.
    #[must_use]
    pub fn new(
        id: EventId,
        device: DeviceId,
        at: Timestamp,
        work_id: WorkId,
        kind: LibraryEventKind,
    ) -> Self {
        Self {
            id,
            device,
            at,
            work_id,
            kind,
        }
    }

    /// Event identity.
    #[must_use]
    pub fn id(&self) -> &EventId {
        &self.id
    }

    /// Originating device.
    #[must_use]
    pub fn device(&self) -> &DeviceId {
        &self.device
    }

    /// When the change happened on that device.
    #[must_use]
    pub fn at(&self) -> Timestamp {
        self.at
    }

    /// Item the change applies to.
    #[must_use]
    pub fn work_id(&self) -> &WorkId {
        &self.work_id
    }

    /// The change itself.
    #[must_use]
    pub fn kind(&self) -> &LibraryEventKind {
        &self.kind
    }

    /// This event's merge ordering key.
    #[must_use]
    pub fn stamp(&self) -> Stamp {
        Stamp {
            at: self.at,
            device: self.device.clone(),
            event: self.id.clone(),
        }
    }
}

/// The change an event carries. Each variant writes exactly the fields it
/// names, so concurrent edits to different fields both survive merge;
/// only same-field writes compete, last writer wins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum LibraryEventKind {
    /// Item entered (or re-entered) the library. Also clears the
    /// tombstone at this stamp, so a re-add newer than a removal
    /// resurrects the item while a replayed old add cannot.
    Added {
        /// Kind of work.
        media_type: MediaType,
        /// Display name.
        name: Title,
        /// Poster artwork.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        poster: Option<HttpUrl>,
    },
    /// Display name changed.
    NameChanged {
        /// New name.
        name: Title,
    },
    /// Poster changed.
    PosterChanged {
        /// New poster, or absent to clear.
        poster: Option<HttpUrl>,
    },
    /// Kind of work corrected.
    MediaTypeChanged {
        /// New kind.
        media_type: MediaType,
    },
    /// Watch state changed.
    StateChanged {
        /// New state.
        state: WatchState,
    },
    /// Playback position changed.
    ProgressChanged {
        /// New position, or absent to clear.
        progress: Option<Progress>,
    },
    /// Favorite flag changed.
    FavoriteChanged {
        /// New flag.
        favorite: bool,
    },
    /// User rating changed.
    RatingChanged {
        /// New rating, or absent to clear.
        rating: Option<Rating>,
    },
    /// Tombstone set or cleared. Removal is a field, not a deletion, so
    /// it merges like everything else and stale writes cannot undo it.
    RemovedChanged {
        /// Whether the item is removed.
        removed: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Stamped<T> {
    value: T,
    stamp: Stamp,
}

fn merge_register<T>(slot: &mut Option<Stamped<T>>, incoming: Stamped<T>) -> bool
where
    T: PartialEq + Serialize,
{
    match slot {
        None => {
            *slot = Some(incoming);
            true
        }
        Some(current) if incoming.stamp > current.stamp => {
            *slot = Some(incoming);
            true
        }
        Some(current) if incoming.stamp == current.stamp && incoming.value != current.value => {
            // Why compare serialized values: equal stamps mean the same
            // event id carried two values (a bug or a forged replay).
            // Picking by arrival order would diverge replicas; picking
            // the greater serialization converges them anyway.
            let incoming_json = serde_json::to_string(&incoming.value).unwrap_or_default();
            let current_json = serde_json::to_string(&current.value).unwrap_or_default();
            if incoming_json > current_json {
                *slot = Some(incoming);
                true
            } else {
                false
            }
        }
        Some(_) => false,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct ItemRegisters {
    media_type: Option<Stamped<MediaType>>,
    name: Option<Stamped<Title>>,
    poster: Option<Stamped<Option<HttpUrl>>>,
    state: Option<Stamped<WatchState>>,
    progress: Option<Stamped<Option<Progress>>>,
    favorite: Option<Stamped<bool>>,
    rating: Option<Stamped<Option<Rating>>>,
    removed: Option<Stamped<bool>>,
    added_at: Option<Stamped<Timestamp>>,
}

impl ItemRegisters {
    fn apply(&mut self, event: &LibraryEvent) -> bool {
        let stamp = event.stamp();
        let mut changed = false;
        match &event.kind {
            LibraryEventKind::Added {
                media_type,
                name,
                poster,
            } => {
                changed |= merge_register(
                    &mut self.media_type,
                    Stamped {
                        value: media_type.clone(),
                        stamp: stamp.clone(),
                    },
                );
                changed |= merge_register(
                    &mut self.name,
                    Stamped {
                        value: name.clone(),
                        stamp: stamp.clone(),
                    },
                );
                changed |= merge_register(
                    &mut self.poster,
                    Stamped {
                        value: poster.clone(),
                        stamp: stamp.clone(),
                    },
                );
                changed |= merge_register(
                    &mut self.removed,
                    Stamped {
                        value: false,
                        stamp: stamp.clone(),
                    },
                );
                changed |= merge_register(
                    &mut self.added_at,
                    Stamped {
                        value: event.at,
                        stamp,
                    },
                );
            }
            LibraryEventKind::NameChanged { name } => {
                changed |= merge_register(
                    &mut self.name,
                    Stamped {
                        value: name.clone(),
                        stamp,
                    },
                );
            }
            LibraryEventKind::PosterChanged { poster } => {
                changed |= merge_register(
                    &mut self.poster,
                    Stamped {
                        value: poster.clone(),
                        stamp,
                    },
                );
            }
            LibraryEventKind::MediaTypeChanged { media_type } => {
                changed |= merge_register(
                    &mut self.media_type,
                    Stamped {
                        value: media_type.clone(),
                        stamp,
                    },
                );
            }
            LibraryEventKind::StateChanged { state } => {
                changed |= merge_register(
                    &mut self.state,
                    Stamped {
                        value: *state,
                        stamp,
                    },
                );
            }
            LibraryEventKind::ProgressChanged { progress } => {
                changed |= merge_register(
                    &mut self.progress,
                    Stamped {
                        value: progress.clone(),
                        stamp,
                    },
                );
            }
            LibraryEventKind::FavoriteChanged { favorite } => {
                changed |= merge_register(
                    &mut self.favorite,
                    Stamped {
                        value: *favorite,
                        stamp,
                    },
                );
            }
            LibraryEventKind::RatingChanged { rating } => {
                changed |= merge_register(
                    &mut self.rating,
                    Stamped {
                        value: *rating,
                        stamp,
                    },
                );
            }
            LibraryEventKind::RemovedChanged { removed } => {
                changed |= merge_register(
                    &mut self.removed,
                    Stamped {
                        value: *removed,
                        stamp,
                    },
                );
            }
        }
        changed
    }

    fn merge(&mut self, other: &Self) -> usize {
        let mut changed = 0;
        macro_rules! merge_field {
            ($field:ident) => {
                if let Some(incoming) = &other.$field {
                    if merge_register(&mut self.$field, incoming.clone()) {
                        changed += 1;
                    }
                }
            };
        }
        merge_field!(media_type);
        merge_field!(name);
        merge_field!(poster);
        merge_field!(state);
        merge_field!(progress);
        merge_field!(favorite);
        merge_field!(rating);
        merge_field!(removed);
        merge_field!(added_at);
        changed
    }

    fn stamps(&self) -> impl Iterator<Item = &Stamp> {
        [
            self.media_type.as_ref().map(|s| &s.stamp),
            self.name.as_ref().map(|s| &s.stamp),
            self.poster.as_ref().map(|s| &s.stamp),
            self.state.as_ref().map(|s| &s.stamp),
            self.progress.as_ref().map(|s| &s.stamp),
            self.favorite.as_ref().map(|s| &s.stamp),
            self.rating.as_ref().map(|s| &s.stamp),
            self.removed.as_ref().map(|s| &s.stamp),
            self.added_at.as_ref().map(|s| &s.stamp),
        ]
        .into_iter()
        .flatten()
    }

    fn is_removed(&self) -> bool {
        self.removed.as_ref().is_some_and(|r| r.value)
    }

    fn materialize(&self, id: &WorkId) -> Option<LibraryItem> {
        if self.is_removed() {
            return None;
        }
        let media_type = self.media_type.as_ref()?.value.clone();
        let name = self.name.as_ref()?.value.clone();
        let updated_at = self
            .stamps()
            .map(|s| s.at)
            .max()
            .unwrap_or(Timestamp::EPOCH);
        let added_at = self.added_at.as_ref().map_or_else(
            || {
                self.stamps()
                    .map(|s| s.at)
                    .min()
                    .unwrap_or(Timestamp::EPOCH)
            },
            |s| s.value,
        );
        Some(LibraryItem::from_registers(
            id.clone(),
            media_type,
            name,
            self.poster.as_ref().and_then(|p| p.value.clone()),
            self.state.as_ref().map_or(WatchState::Planned, |s| s.value),
            self.progress.as_ref().and_then(|p| p.value.clone()),
            self.favorite.as_ref().is_some_and(|f| f.value),
            self.rating.as_ref().and_then(|r| r.value),
            added_at,
            updated_at,
        ))
    }
}

/// Replicated library state: per-item, per-field last-writer registers.
///
/// Merge is commutative, associative and idempotent, so replicas that
/// have seen the same events — in any order, with duplicates — hold
/// identical state. Tombstones are retained until
/// [`LibraryState::prune_tombstones`] is told every replica has passed
/// a horizon.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LibraryState {
    items: BTreeMap<WorkId, ItemRegisters>,
}

impl LibraryState {
    /// Empty state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one event; returns whether any field changed. Stale and
    /// duplicate events are no-ops, which is what makes redelivery safe.
    pub fn apply(&mut self, event: &LibraryEvent) -> bool {
        self.items
            .entry(event.work_id.clone())
            .or_default()
            .apply(event)
    }

    /// Apply a batch; returns how many events changed something.
    pub fn apply_all<'a>(&mut self, events: impl IntoIterator<Item = &'a LibraryEvent>) -> usize {
        events.into_iter().filter(|event| self.apply(event)).count()
    }

    /// Merge another replica's state field by field; returns how many
    /// fields changed.
    pub fn merge(&mut self, other: &Self) -> usize {
        let mut changed = 0;
        for (id, registers) in &other.items {
            changed += self.items.entry(id.clone()).or_default().merge(registers);
        }
        changed
    }

    /// Materialize one item; absent if unknown, incomplete (its `Added`
    /// has not arrived yet) or tombstoned.
    #[must_use]
    pub fn item(&self, id: &WorkId) -> Option<LibraryItem> {
        self.items.get(id).and_then(|r| r.materialize(id))
    }

    /// Materialize the whole library.
    #[must_use]
    pub fn library(&self) -> Library {
        let mut library = Library::new();
        for (id, registers) in &self.items {
            if let Some(item) = registers.materialize(id) {
                library.upsert(item);
            }
        }
        library
    }

    /// Continue-watching rail, most recently updated first.
    #[must_use]
    pub fn continue_watching(&self) -> Vec<LibraryItem> {
        self.library()
            .continue_watching()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Items known to the replica, including tombstones and incomplete
    /// entries whose `Added` has not arrived.
    #[must_use]
    pub fn known_items(&self) -> usize {
        self.items.len()
    }

    /// Drop tombstones whose every write predates `acknowledged_before`.
    ///
    /// Only safe once every replica is known to have passed that
    /// horizon: afterwards a replayed pre-removal event would resurrect
    /// the item, because the tombstone that outranked it is gone.
    pub fn prune_tombstones(&mut self, acknowledged_before: Timestamp) -> usize {
        let before = self.items.len();
        self.items.retain(|_, registers| {
            !(registers.is_removed()
                && registers
                    .stamps()
                    .all(|stamp| stamp.at < acknowledged_before))
        });
        before - self.items.len()
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use super::*;

    fn ts(millis: i64) -> Timestamp {
        Timestamp::from_millis(millis).unwrap()
    }

    fn event(id: &str, device: &str, at: i64, work: &str, kind: LibraryEventKind) -> LibraryEvent {
        LibraryEvent::new(
            EventId::new(id).unwrap(),
            DeviceId::new(device).unwrap(),
            ts(at),
            WorkId::new(work).unwrap(),
            kind,
        )
    }

    fn added(id: &str, device: &str, at: i64, work: &str, name: &str) -> LibraryEvent {
        event(
            id,
            device,
            at,
            work,
            LibraryEventKind::Added {
                media_type: MediaType::Movie,
                name: Title::new(name).unwrap(),
                poster: None,
            },
        )
    }

    fn progress(position: u64) -> Option<Progress> {
        Some(Progress::new(position, NonZeroU64::new(3600), None))
    }

    fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.len() <= 1 {
            return vec![items.to_vec()];
        }
        let mut out = Vec::new();
        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let head = rest.remove(i);
            for mut tail in permutations(&rest) {
                let mut perm = vec![head.clone()];
                perm.append(&mut tail);
                out.push(perm);
            }
        }
        out
    }

    #[test]
    fn every_arrival_order_converges() {
        let events = vec![
            added("e1", "phone", 1000, "tt1", "Old Name"),
            event(
                "e2",
                "phone",
                2000,
                "tt1",
                LibraryEventKind::ProgressChanged {
                    progress: progress(600),
                },
            ),
            event(
                "e3",
                "tv",
                3000,
                "tt1",
                LibraryEventKind::FavoriteChanged { favorite: true },
            ),
            event(
                "e4",
                "tv",
                2500,
                "tt1",
                LibraryEventKind::ProgressChanged {
                    progress: progress(900),
                },
            ),
            event(
                "e5",
                "phone",
                4000,
                "tt1",
                LibraryEventKind::NameChanged {
                    name: Title::new("New Name").unwrap(),
                },
            ),
            event(
                "e6",
                "tv",
                3500,
                "tt1",
                LibraryEventKind::StateChanged {
                    state: WatchState::Watching,
                },
            ),
        ];
        let mut reference = LibraryState::new();
        reference.apply_all(&events);
        for perm in permutations(&events) {
            let mut state = LibraryState::new();
            state.apply_all(&perm);
            // Duplicates must not disturb convergence either.
            state.apply_all(&perm);
            assert_eq!(state, reference);
        }
        let item = reference.item(&WorkId::new("tt1").unwrap()).unwrap();
        assert_eq!(item.name().as_str(), "New Name");
        assert_eq!(item.progress().unwrap().position_secs(), 900);
        assert!(item.favorite());
        assert_eq!(item.state(), WatchState::Watching);
        assert!(item.continue_watching());
        assert_eq!(item.added_at(), ts(1000));
        assert_eq!(item.updated_at(), ts(4000));
    }

    #[test]
    fn concurrent_different_fields_both_survive() {
        let mut state = LibraryState::new();
        state.apply(&added("e1", "phone", 1000, "tt1", "Film"));
        // Same millisecond, different devices, different fields.
        state.apply(&event(
            "e2",
            "phone",
            2000,
            "tt1",
            LibraryEventKind::ProgressChanged {
                progress: progress(1200),
            },
        ));
        state.apply(&event(
            "e3",
            "tv",
            2000,
            "tt1",
            LibraryEventKind::RatingChanged {
                rating: Some(Rating::new(9.0).unwrap()),
            },
        ));
        let item = state.item(&WorkId::new("tt1").unwrap()).unwrap();
        assert_eq!(item.progress().unwrap().position_secs(), 1200);
        assert_eq!(item.user_rating().unwrap().get(), 9.0);
    }

    #[test]
    fn same_field_tie_breaks_by_device_then_event() {
        let write = |id: &str, device: &str, name: &str| {
            event(
                id,
                device,
                2000,
                "tt1",
                LibraryEventKind::NameChanged {
                    name: Title::new(name).unwrap(),
                },
            )
        };
        for order in [
            vec![write("e2", "phone", "Phone"), write("e3", "tv", "Tv")],
            vec![write("e3", "tv", "Tv"), write("e2", "phone", "Phone")],
        ] {
            let mut state = LibraryState::new();
            state.apply(&added("e1", "phone", 1000, "tt1", "Film"));
            state.apply_all(&order);
            assert_eq!(
                state
                    .item(&WorkId::new("tt1").unwrap())
                    .unwrap()
                    .name()
                    .as_str(),
                "Tv"
            );
        }
    }

    #[test]
    fn duplicate_event_id_with_conflicting_values_still_converges() {
        let a = event(
            "e2",
            "phone",
            2000,
            "tt1",
            LibraryEventKind::FavoriteChanged { favorite: true },
        );
        let b = event(
            "e2",
            "phone",
            2000,
            "tt1",
            LibraryEventKind::FavoriteChanged { favorite: false },
        );
        let mut first = LibraryState::new();
        first.apply(&added("e1", "phone", 1000, "tt1", "Film"));
        first.apply(&a);
        first.apply(&b);
        let mut second = LibraryState::new();
        second.apply(&added("e1", "phone", 1000, "tt1", "Film"));
        second.apply(&b);
        second.apply(&a);
        assert_eq!(first, second);
    }

    #[test]
    fn tombstone_blocks_stale_replay_but_not_readd() {
        let mut state = LibraryState::new();
        let add = added("e1", "phone", 1000, "tt1", "Film");
        state.apply(&add);
        state.apply(&event(
            "e2",
            "phone",
            2000,
            "tt1",
            LibraryEventKind::ProgressChanged {
                progress: progress(600),
            },
        ));
        state.apply(&event(
            "e3",
            "tv",
            3000,
            "tt1",
            LibraryEventKind::RemovedChanged { removed: true },
        ));
        assert!(state.item(&WorkId::new("tt1").unwrap()).is_none());
        assert!(!state.apply(&add));
        assert!(state.item(&WorkId::new("tt1").unwrap()).is_none());

        state.apply(&added("e4", "tv", 4000, "tt1", "Film"));
        let item = state.item(&WorkId::new("tt1").unwrap()).unwrap();
        // History survives removal/re-add: progress was never cleared.
        assert_eq!(item.progress().unwrap().position_secs(), 600);
    }

    #[test]
    fn fields_arriving_before_added_are_kept() {
        let mut state = LibraryState::new();
        state.apply(&event(
            "e2",
            "tv",
            2000,
            "tt1",
            LibraryEventKind::ProgressChanged {
                progress: progress(600),
            },
        ));
        assert!(state.item(&WorkId::new("tt1").unwrap()).is_none());
        assert_eq!(state.known_items(), 1);
        state.apply(&added("e1", "phone", 1000, "tt1", "Film"));
        let item = state.item(&WorkId::new("tt1").unwrap()).unwrap();
        assert_eq!(item.progress().unwrap().position_secs(), 600);
        assert_eq!(item.added_at(), ts(1000));
    }

    #[test]
    fn merge_is_commutative_and_idempotent() {
        let mut phone = LibraryState::new();
        phone.apply(&added("e1", "phone", 1000, "tt1", "Film"));
        phone.apply(&event(
            "e2",
            "phone",
            3000,
            "tt1",
            LibraryEventKind::ProgressChanged {
                progress: progress(600),
            },
        ));
        let mut tv = LibraryState::new();
        tv.apply(&added("e3", "tv", 1000, "tt1", "Film"));
        tv.apply(&event(
            "e4",
            "tv",
            2000,
            "tt1",
            LibraryEventKind::FavoriteChanged { favorite: true },
        ));

        let mut a = phone.clone();
        assert!(a.merge(&tv) > 0);
        let mut b = tv.clone();
        b.merge(&phone);
        assert_eq!(a, b);
        assert_eq!(a.merge(&a.clone()), 0);
        let item = a.item(&WorkId::new("tt1").unwrap()).unwrap();
        assert!(item.favorite());
        assert_eq!(item.progress().unwrap().position_secs(), 600);
    }

    #[test]
    fn prune_only_old_tombstones() {
        let mut state = LibraryState::new();
        state.apply(&added("e1", "phone", 1000, "tt1", "Film"));
        state.apply(&event(
            "e2",
            "phone",
            2000,
            "tt1",
            LibraryEventKind::RemovedChanged { removed: true },
        ));
        state.apply(&added("e3", "phone", 1000, "tt2", "Kept"));
        assert_eq!(state.prune_tombstones(ts(2000)), 0);
        assert_eq!(state.prune_tombstones(ts(2001)), 1);
        assert_eq!(state.known_items(), 1);
        assert!(state.item(&WorkId::new("tt2").unwrap()).is_some());
    }

    #[test]
    fn state_and_event_serde_roundtrip_masked() {
        let mut state = LibraryState::new();
        let add = event(
            "e1",
            "phone",
            1000,
            "tt1",
            LibraryEventKind::Added {
                media_type: MediaType::Movie,
                name: Title::new("Film").unwrap(),
                poster: Some(HttpUrl::parse("https://img.example.com/p.jpg?k=SECRET").unwrap()),
            },
        );
        state.apply(&add);
        assert!(!format!("{state:?}").contains("SECRET"));
        assert!(!format!("{add:?}").contains("SECRET"));
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(serde_json::from_str::<LibraryState>(&json).unwrap(), state);
        let json = serde_json::to_string(&add).unwrap();
        assert_eq!(serde_json::from_str::<LibraryEvent>(&json).unwrap(), add);
    }
}
