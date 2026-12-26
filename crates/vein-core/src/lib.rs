//! Typed domain model for veinstream: catalog metadata, stream sources,
//! subtitles, the local-first library and its deterministic merge,
//! preferences, and addon references.
//!
//! Invariants live in the types: identifiers and titles are non-empty,
//! URLs are validated and render masked (they may carry secrets),
//! ratings/speeds/volumes are range-checked, and dates exist. Every
//! type round-trips through serde with validation on the way in, so a
//! value that exists is a value that is valid.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod addon;
mod error;
mod events;
mod library;
mod media;
mod preferences;
mod url;
mod value;

pub use addon::AddonRef;
pub use error::DomainError;
pub use events::{LibraryEvent, LibraryEventKind, LibraryState, Stamp};
pub use library::{
    FINISHED_FRACTION, Library, LibraryItem, MIN_RESUME_SECS, Progress, ProgressOutcome, WatchState,
};
pub use media::{
    MediaType, MetaDetail, MetaPreview, SourceKind, Stream, StreamSource, Subtitle, Video,
};
pub use preferences::{HardwareDecoding, Preferences, Theme};
pub use url::{HttpUrl, TrackerUrl};
pub use value::{
    DeviceId, EventId, InfoHash, LanguageCode, PlaybackSpeed, Rating, SimpleDate, Timestamp, Title,
    Volume, WorkId,
};
