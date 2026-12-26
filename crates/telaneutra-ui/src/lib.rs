//! telaneutra UI: a pure app state machine ([`app`]), the worker
//! thread that owns addon/account IO ([`worker`]), and the playback
//! engine thread that owns the player pipeline ([`playback`]). The
//! risco shell in `main.rs` only translates platform input into
//! [`app::Input`], routes [`app::Command`]s to the two threads,
//! drains their events, uploads converted frames as textures, and
//! draws the state. No network or decode ever runs on the UI thread.

#![forbid(unsafe_code)]

pub mod app;
pub mod ffmpeg_provision;
pub mod i18n;
pub mod layout;
pub mod playback;
pub mod stream_meta;
pub mod worker;

pub use app::{
    App, Badge, BadgeKind, CaretMove, Command, Event, FieldView, Focus, Input, PlaybackAction,
    PlaybackState, Row, RowKind, Screen, StreamsPhase, StreamsState, WorkDetail, stream_badges,
};
pub use i18n::{Locale, Strings};
pub use playback::{
    ChoiceSource, EngineDeps, FrameMsg, OpenOptions, PlaybackCommand, PlaybackConfig,
    PlaybackEvent, Snapshot, StreamChoice,
};
