use std::collections::BTreeMap;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::{HttpUrl, MediaType, Rating, Timestamp, Title, WorkId};

/// Below this many seconds in, resuming is noise rather than intent.
pub const MIN_RESUME_SECS: u64 = 10;
/// At or past this fraction watched, a work counts as finished. Credits
/// make 100% unreachable in practice, so the bar sits before them.
pub const FINISHED_FRACTION: f64 = 0.95;

/// Where a work sits in the user's library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WatchState {
    /// Saved for later, not started.
    Planned,
    /// Started, not finished.
    Watching,
    /// Finished.
    Completed,
    /// Abandoned on purpose; distinct from never starting.
    Dropped,
}

/// Playback position inside a work (or one episode of it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    position_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration_secs: Option<NonZeroU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video_id: Option<WorkId>,
}

impl Progress {
    /// Position, clamped to the duration when both are known: players
    /// overshoot at end-of-stream and a position past the end would
    /// poison every fraction computed from it.
    #[must_use]
    pub fn new(
        position_secs: u64,
        duration_secs: Option<NonZeroU64>,
        video_id: Option<WorkId>,
    ) -> Self {
        let position_secs = match duration_secs {
            Some(duration) => position_secs.min(duration.get()),
            None => position_secs,
        };
        Self {
            position_secs,
            duration_secs,
            video_id,
        }
    }

    /// Seconds watched.
    #[must_use]
    pub const fn position_secs(&self) -> u64 {
        self.position_secs
    }

    /// Total seconds, when the player reported it.
    #[must_use]
    pub const fn duration_secs(&self) -> Option<NonZeroU64> {
        self.duration_secs
    }

    /// Episode this position belongs to, for series.
    #[must_use]
    pub fn video_id(&self) -> Option<&WorkId> {
        self.video_id.as_ref()
    }

    /// Fraction watched in `0.0..=1.0`; absent without a duration.
    #[must_use]
    pub fn fraction(&self) -> Option<f64> {
        self.duration_secs.map(|duration| {
            // Why the clamp: a deserialized progress may carry a position
            // past its duration even though `new` never produces one.
            (self.position_secs as f64 / duration.get() as f64).clamp(0.0, 1.0)
        })
    }

    /// Whether the position is far enough in to offer a resume.
    #[must_use]
    pub const fn is_resumable(&self) -> bool {
        self.position_secs >= MIN_RESUME_SECS
    }

    /// Whether this counts as watched to the end. Without a duration
    /// there is no evidence of finishing, so it never counts.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.fraction().is_some_and(|f| f >= FINISHED_FRACTION)
    }
}

/// What recording a progress did to the item, so callers can react
/// (advance to the next episode, celebrate completion) without
/// re-deriving the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressOutcome {
    /// Barely started; nothing to resume yet.
    BarelyStarted,
    /// Mid-work; offer resume / continue-watching.
    Resumable,
    /// Episode finished; the series itself continues.
    FinishedEpisode,
    /// The work itself is done.
    FinishedWork,
}

/// One work in the user's library, materialized from local state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryItem {
    id: WorkId,
    media_type: MediaType,
    name: Title,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    poster: Option<HttpUrl>,
    state: WatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    progress: Option<Progress>,
    #[serde(default)]
    favorite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_rating: Option<Rating>,
    added_at: Timestamp,
    updated_at: Timestamp,
}

impl LibraryItem {
    /// New item in [`WatchState::Planned`].
    #[must_use]
    pub fn new(
        id: WorkId,
        media_type: MediaType,
        name: Title,
        poster: Option<HttpUrl>,
        added_at: Timestamp,
    ) -> Self {
        Self {
            id,
            media_type,
            name,
            poster,
            state: WatchState::Planned,
            progress: None,
            favorite: false,
            user_rating: None,
            added_at,
            updated_at: added_at,
        }
    }

    // Why crate-private: materializing replicated registers must not
    // re-run the progress state machine, but no outside caller should
    // assemble an item field-by-field and bypass it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_registers(
        id: WorkId,
        media_type: MediaType,
        name: Title,
        poster: Option<HttpUrl>,
        state: WatchState,
        progress: Option<Progress>,
        favorite: bool,
        user_rating: Option<Rating>,
        added_at: Timestamp,
        updated_at: Timestamp,
    ) -> Self {
        Self {
            id,
            media_type,
            name,
            poster,
            state,
            progress,
            favorite,
            user_rating,
            added_at,
            updated_at,
        }
    }

    /// Work identity.
    #[must_use]
    pub fn id(&self) -> &WorkId {
        &self.id
    }

    /// Kind of work.
    #[must_use]
    pub fn media_type(&self) -> &MediaType {
        &self.media_type
    }

    /// Display name.
    #[must_use]
    pub fn name(&self) -> &Title {
        &self.name
    }

    /// Poster artwork.
    #[must_use]
    pub fn poster(&self) -> Option<&HttpUrl> {
        self.poster.as_ref()
    }

    /// Library state.
    #[must_use]
    pub const fn state(&self) -> WatchState {
        self.state
    }

    /// Last playback position.
    #[must_use]
    pub fn progress(&self) -> Option<&Progress> {
        self.progress.as_ref()
    }

    /// Whether the user favorited it.
    #[must_use]
    pub const fn favorite(&self) -> bool {
        self.favorite
    }

    /// The user's own rating, distinct from the catalog rating.
    #[must_use]
    pub fn user_rating(&self) -> Option<Rating> {
        self.user_rating
    }

    /// When it entered the library.
    #[must_use]
    pub const fn added_at(&self) -> Timestamp {
        self.added_at
    }

    /// When any field last changed.
    #[must_use]
    pub const fn updated_at(&self) -> Timestamp {
        self.updated_at
    }

    /// Whether it belongs on the continue-watching rail: actively
    /// watching, with either a resumable position or a finished episode
    /// whose series continues. Planned/completed/dropped never qualify,
    /// however much progress they carry.
    #[must_use]
    pub fn continue_watching(&self) -> bool {
        if self.state != WatchState::Watching {
            return false;
        }
        match &self.progress {
            Some(progress) => progress.is_resumable(),
            None => false,
        }
    }

    /// Record a playback position and fold it into the state machine.
    pub fn record_progress(&mut self, progress: Progress, at: Timestamp) -> ProgressOutcome {
        let outcome = if progress.is_finished() {
            if self.media_type.is_series() {
                // Why not Completed: finishing an episode says nothing
                // about the series, and completing it would drop the
                // show from continue-watching between episodes.
                self.state = WatchState::Watching;
                ProgressOutcome::FinishedEpisode
            } else {
                self.state = WatchState::Completed;
                ProgressOutcome::FinishedWork
            }
        } else if progress.is_resumable() {
            self.state = WatchState::Watching;
            ProgressOutcome::Resumable
        } else {
            if self.state == WatchState::Planned {
                self.state = WatchState::Watching;
            }
            ProgressOutcome::BarelyStarted
        };
        self.progress = Some(progress);
        self.updated_at = self.updated_at.max(at);
        outcome
    }

    /// Set state explicitly (user action), stamping the change.
    pub fn set_state(&mut self, state: WatchState, at: Timestamp) {
        self.state = state;
        self.updated_at = self.updated_at.max(at);
    }

    /// Set favorite flag, stamping the change.
    pub fn set_favorite(&mut self, favorite: bool, at: Timestamp) {
        self.favorite = favorite;
        self.updated_at = self.updated_at.max(at);
    }

    /// Set the user's rating, stamping the change.
    pub fn set_user_rating(&mut self, rating: Option<Rating>, at: Timestamp) {
        self.user_rating = rating;
        self.updated_at = self.updated_at.max(at);
    }
}

/// The materialized library: items keyed by work, iterated in id order
/// so every derived list is deterministic before explicit sorting.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Library {
    items: BTreeMap<WorkId, LibraryItem>,
}

impl Library {
    /// Empty library.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace an item; returns the previous one.
    pub fn upsert(&mut self, item: LibraryItem) -> Option<LibraryItem> {
        self.items.insert(item.id.clone(), item)
    }

    /// Remove an item; returns it if present.
    pub fn remove(&mut self, id: &WorkId) -> Option<LibraryItem> {
        self.items.remove(id)
    }

    /// Look up an item.
    #[must_use]
    pub fn get(&self, id: &WorkId) -> Option<&LibraryItem> {
        self.items.get(id)
    }

    /// Mutable lookup, for recording progress in place.
    pub fn get_mut(&mut self, id: &WorkId) -> Option<&mut LibraryItem> {
        self.items.get_mut(id)
    }

    /// Whether the work is in the library.
    #[must_use]
    pub fn contains(&self, id: &WorkId) -> bool {
        self.items.contains_key(id)
    }

    /// Number of items.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the library is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// All items, in work-id order.
    pub fn items(&self) -> impl Iterator<Item = &LibraryItem> {
        self.items.values()
    }

    /// Continue-watching rail: most recently updated first, work id as
    /// the tie-break so equal timestamps never shuffle between runs.
    #[must_use]
    pub fn continue_watching(&self) -> Vec<&LibraryItem> {
        let mut rail: Vec<&LibraryItem> = self
            .items
            .values()
            .filter(|item| item.continue_watching())
            .collect();
        rail.sort_by(|a, b| {
            b.updated_at()
                .cmp(&a.updated_at())
                .then_with(|| a.id().cmp(b.id()))
        });
        rail
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(millis: i64) -> Timestamp {
        Timestamp::from_millis(millis).unwrap()
    }

    fn item(id: &str, media_type: MediaType) -> LibraryItem {
        LibraryItem::new(
            WorkId::new(id).unwrap(),
            media_type,
            Title::new(id).unwrap(),
            None,
            ts(1000),
        )
    }

    fn progress(position: u64, duration: u64) -> Progress {
        Progress::new(position, NonZeroU64::new(duration), None)
    }

    #[test]
    fn progress_clamps_and_fractions() {
        let over = progress(9999, 3600);
        assert_eq!(over.position_secs(), 3600);
        assert_eq!(over.fraction(), Some(1.0));
        assert!(over.is_finished());
        assert_eq!(progress(1800, 3600).fraction(), Some(0.5));
        assert_eq!(Progress::new(10, None, None).fraction(), None);
        assert!(!Progress::new(99999, None, None).is_finished());
        assert!(!progress(3419, 3600).is_finished());
        assert!(progress(3420, 3600).is_finished());
    }

    #[test]
    fn movie_progress_state_machine() {
        let mut movie = item("tt1", MediaType::Movie);
        assert_eq!(
            movie.record_progress(progress(5, 3600), ts(2000)),
            ProgressOutcome::BarelyStarted
        );
        assert_eq!(movie.state(), WatchState::Watching);
        assert!(!movie.continue_watching());
        assert_eq!(
            movie.record_progress(progress(1800, 3600), ts(3000)),
            ProgressOutcome::Resumable
        );
        assert!(movie.continue_watching());
        assert_eq!(
            movie.record_progress(progress(3600, 3600), ts(4000)),
            ProgressOutcome::FinishedWork
        );
        assert_eq!(movie.state(), WatchState::Completed);
        assert!(!movie.continue_watching());
        assert_eq!(movie.updated_at(), ts(4000));
    }

    #[test]
    fn finished_episode_keeps_series_on_rail() {
        let mut show = item("tt2", MediaType::Series);
        let episode = Progress::new(
            2700,
            NonZeroU64::new(2700),
            Some(WorkId::new("tt2:1:1").unwrap()),
        );
        assert_eq!(
            show.record_progress(episode, ts(2000)),
            ProgressOutcome::FinishedEpisode
        );
        assert_eq!(show.state(), WatchState::Watching);
        assert!(show.continue_watching());
    }

    #[test]
    fn rail_orders_by_recency_then_id() {
        let mut library = Library::new();
        for (id, at) in [("b", 5000), ("a", 5000), ("c", 9000), ("d", 1000)] {
            let mut entry = item(id, MediaType::Movie);
            entry.record_progress(progress(600, 3600), ts(at));
            library.upsert(entry);
        }
        let mut dropped = item("e", MediaType::Movie);
        dropped.record_progress(progress(600, 3600), ts(9999));
        dropped.set_state(WatchState::Dropped, ts(9999));
        library.upsert(dropped);

        let rail: Vec<&str> = library
            .continue_watching()
            .iter()
            .map(|i| i.id().as_str())
            .collect();
        assert_eq!(rail, ["c", "a", "b", "d"]);
        assert_eq!(library.len(), 5);
        assert!(library.remove(&WorkId::new("e").unwrap()).is_some());
        assert!(!library.contains(&WorkId::new("e").unwrap()));
    }

    #[test]
    fn library_serde_roundtrip() {
        let mut library = Library::new();
        let mut entry = item("tt1", MediaType::Movie);
        entry.record_progress(progress(600, 3600), ts(2000));
        entry.set_favorite(true, ts(2100));
        entry.set_user_rating(Some(Rating::new(8.5).unwrap()), ts(2200));
        library.upsert(entry);
        let json = serde_json::to_string(&library).unwrap();
        assert_eq!(serde_json::from_str::<Library>(&json).unwrap(), library);
    }
}
