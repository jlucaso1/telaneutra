//! veinstream UI: a pure app state machine ([`app`]) plus the worker
//! thread that owns all network/disk IO ([`worker`]). The risco shell
//! in `main.rs` only translates platform input into [`app::Input`],
//! forwards [`app::Command`]s over a channel, drains [`app::Event`]s,
//! and draws the state — rectangles plus `BitmapFont` text (glyphs in
//! `glyphs.rs`, vendored from risco's example table since risco ships
//! no font). No network ever runs on the UI thread.

#![forbid(unsafe_code)]

pub mod app;
pub mod worker;

pub use app::{App, Command, Event, Focus, Input, Row, RowKind, Screen};
