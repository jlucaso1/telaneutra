//! Pure app state: screens, deterministic D-pad focus, text fields and
//! the command/event boundary. No risco, no threads, no network — the
//! shell feeds [`Input`] in, sends the returned [`Command`]s over a
//! channel to the worker, and feeds worker [`Event`]s back in. Every
//! transition is therefore unit-testable without a window.
//!
//! Focus model (deterministic, no wrap-around): two columns. `Nav` is
//! the screen list; moving up/down there switches screen immediately.
//! `Right` enters the content column at its first row, `Left`/`Back`
//! returns to nav. Up/down in content clamps at both ends. When a list
//! shrinks under the focus (logout, install), the index clamps to the
//! last row. Text fields are content rows with a real caret and
//! selection: typing inserts, arrows move the caret (Left at the
//! start returns to nav), Shift+arrows and mouse drag select,

use telaneutra_account::{Descriptor, LibraryItem as AccountItem, Password};
use telaneutra_core::{
    AddonRef, HardwareDecoding, LanguageCode, Library, Preferences, Theme, Title, Volume,
};

use crate::audio::AudioStatus;

use crate::i18n::{Locale, Strings, fill};
use telaneutra_video::time::TimeDelta;

use crate::playback::{OpenOptions, PlaybackCommand, Snapshot, StreamChoice};

/// Top-level screens, in nav order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Screen {
    /// Continue-watching rail.
    Home,
    /// Whole library.
    Library,
    /// Installed addons plus install-by-URL.
    Addons,
    /// Preferences.
    Settings,
    /// Account sign-in (link first, password fallback).
    Login,
    /// Stream choices for one work. Overlay screen: reached from a
    /// work row, not from the nav column.
    Streams,
    /// Full-screen playback with HUD. Overlay screen.
    Playback,
}

impl Screen {
    /// Nav order; index is the nav focus position.
    pub const ALL: [Screen; 5] = [
        Screen::Home,
        Screen::Library,
        Screen::Addons,
        Screen::Settings,
        Screen::Login,
    ];

    /// Nav/title label in `locale`.
    #[must_use]
    pub const fn label(self, locale: Locale) -> &'static str {
        let strings = locale.strings();
        match self {
            Screen::Home => strings.home,
            Screen::Library => strings.library,
            Screen::Addons => strings.addons,
            Screen::Settings => strings.settings,
            Screen::Login => strings.login,
            Screen::Streams => strings.streams,
            Screen::Playback => strings.playback,
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }
}

/// Which column owns the focus, and the row inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// Screen list; payload is the index into [`Screen::ALL`].
    Nav(usize),
    /// Content rows of the current screen; payload indexes
    /// [`App::content_rows`].
    Content(usize),
}

/// One user action, already translated from platform input by the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// D-pad up.
    Up,
    /// D-pad down.
    Down,
    /// D-pad left.
    Left,
    /// D-pad right.
    Right,
    /// Confirm / Enter / Space outside a text field.
    Confirm,
    /// Back / Escape.
    Back,
    /// One committed text scalar (typing).
    Text(char),
    /// Insert pasted text at the caret (Ctrl+V, shell-read).
    InsertText(String),
    /// Paste request (Ctrl+V): the shell reads the system
    /// clipboard and answers with [`Input::InsertText`]; the app
    /// itself never touches the clipboard.
    Paste,
    /// Copy selection/field/row to the clipboard (Ctrl+C).
    Copy,
    /// Cut the selection to the clipboard (Ctrl+X).
    Cut,
    /// Select all field text (Ctrl+A).
    SelectAll,
    /// Undo one field edit (Ctrl+Z).
    Undo,
    /// Redo one field edit (Ctrl+Y / Ctrl+Shift+Z).
    Redo,
    /// Backspace in a field.
    Backspace,
    /// Forward delete in a field.
    Delete,
    /// Delete the word before the caret (Ctrl+Backspace).
    WordBackspace,
    /// Delete the word after the caret (Ctrl+Delete).
    WordDelete,
    /// Move the caret; the flag extends the selection (Shift).
    Caret(CaretMove, bool),
    /// Tab / Shift+Tab focus step (`true` = backwards).
    Tab(bool),
    /// Mouse caret placement on a field row; the flag extends the
    /// selection (drag).
    PlaceCaret {
        /// Target row.
        focus: Focus,
        /// Char index in the field text.
        index: usize,
        /// Extend selection from the anchor (drag).
        extend: bool,
    },
    /// Double-click word selection on a field row.
    SelectWord {
        /// Target row.
        focus: Focus,
        /// Char index clicked.
        index: usize,
    },
    /// Pointer press (or wheel column change) on a target: focus
    /// it without confirming. Nav targets switch screen at once,
    /// exactly like D-pad movement in the nav column.
    FocusOn(Focus),
    /// Pointer click on a target: focus it, then confirm it when
    /// it is actionable. Text fields and info rows only take
    /// focus — clicking a field must never submit it.
    Activate(Focus),
    /// Playback: pause/resume toggle (Space/P in the shell).
    TogglePause,
    /// Playback: seek back 10 s (Left in the shell).
    SeekBack,
    /// Playback: seek forward 10 s (Right in the shell).
    SeekForward,
    /// Playback: cycle subtitle track (C in the shell).
    CycleSubtitle,
    /// Playback: cycle audio track (A in the shell).
    CycleAudio,
    /// Playback: mute/unmute (M in the shell).
    ToggleMute,
    /// Playback: volume up (+ in the shell).
    VolumeUp,
    /// Playback: volume down (- in the shell).
    VolumeDown,
    /// Playback: stop and leave the player (S in the shell).
    StopPlayback,
}

/// Work the UI thread must not do itself. Sent over a channel to the
/// worker; results come back as [`Event`]s.
#[derive(Debug)]
pub enum Command {
    /// Restore a persisted account session, if any.
    RestoreSession,
    /// Load persisted preferences, if any.
    LoadPreferences,
    /// Fetch and validate the manifest for this install reference
    /// (telaneutra-addon, SSRF-guarded) and report it back.
    InstallAddon {
        /// User-provided manifest URL; `Debug` renders it masked.
        reference: AddonRef,
    },
    /// Start link/QR sign-in: create a code, poll until linked.
    StartLinkLogin,
    /// Cancel a pending link sign-in.
    CancelLinkLogin,
    /// Email+password fallback. The password is consumed by the worker
    /// call and never stored; state clears its field on submit.
    LoginPassword {
        /// Typed email.
        email: String,
        /// Typed password, redacted in `Debug`, zeroed on drop.
        password: Password,
    },
    /// Sign out (best-effort server call, local state always cleared).
    Logout,
    /// Persist preferences.
    SavePreferences(Preferences),
    /// Ask every installed addon for streams for this work. The
    /// references travel with the command because the worker does not
    /// own the installed-addon list; their `Debug` stays masked.
    LoadStreams {
        /// Catalog work id.
        work_id: String,
        /// Media type (`movie`, `series`, ...).
        media_type: String,
        /// Installed addons to query, in list order.
        addons: Vec<AddonRef>,
    },
    /// Playback engine command. The shell routes these to the
    /// playback thread, not the worker.
    Playback(PlaybackCommand),
    /// Write text to the system clipboard. The shell owns the
    /// clipboard (Wayland/X11/Windows FFI); the worker never sees
    /// this command.
    SetClipboard(String),
    /// Probe whether a usable LGPL FFmpeg exists (pin/cache/system).
    CheckFfmpeg,
    /// Download the pinned LGPL FFmpeg build. Only ever sent from
    /// the explicit download row: that confirm is the consent.
    DownloadFfmpeg,
}

/// Results from the worker, applied to state on the UI thread.
#[derive(Debug)]
pub enum Event {
    /// Preferences loaded from disk (`None`: nothing stored yet).
    PreferencesLoaded(Option<Preferences>),
    /// Manifest fetched and validated; the addon is installed locally.
    AddonInstalled {
        /// Reference with the manifest name attached.
        reference: AddonRef,
        /// Manifest id, e.g. `org.example.addon`.
        manifest_id: String,
        /// Catalogs the manifest declares.
        catalogs: usize,
        /// Honest residue to surface (e.g. account sync not done).
        note: Option<String>,
    },
    /// Install failed; the typed URL stays in the field for fixing.
    AddonInstallFailed {
        /// Masked URL, safe to show.
        masked_url: String,
        /// Failure kind/message, secret-free by construction upstream.
        message: String,
    },
    /// Link sign-in code created; show it and keep waiting.
    LinkCode {
        /// Short code to type on the official page.
        code: String,
        /// Full link embedding the code.
        link: String,
    },
    /// Signed in (link, password or restore) with the first pull.
    SignedIn {
        /// Account email, when the server reported one.
        email: Option<String>,
        /// Pulled addon collection (account descriptors, verbatim).
        addons: Vec<Descriptor>,
        /// Pulled library items (account shape, verbatim).
        library: Vec<AccountItem>,
        /// Non-fatal residue, e.g. a failed first pull.
        note: Option<String>,
    },
    /// No persisted session to restore.
    SessionAbsent,
    /// Sign-in failed or was cancelled.
    LoginFailed {
        /// Failure message, secret-free upstream.
        message: String,
    },
    /// Signed out; account data is gone from state.
    SignedOut,
    /// Preferences persisted.
    PreferencesSaved,
    /// A worker operation failed outside the flows above.
    Failed {
        /// Failure message.
        message: String,
    },
    /// Streams collected from the addons for `work_id`. Stale results
    /// (the user already left or picked another work) are ignored.
    StreamsLoaded {
        /// Work the streams belong to.
        work_id: String,
        /// Playable choices, addon order preserved.
        streams: Vec<StreamChoice>,
        /// Per-addon failures / skipped unplayable streams.
        notes: Vec<String>,
    },
    /// Detail header from addon meta. Stale results (another work
    /// already opened) are ignored like stream results.
    DetailLoaded {
        /// Work the detail belongs to.
        work_id: String,
        /// Parsed detail header.
        detail: WorkDetail,
    },
    /// No addon could be queried at all.
    StreamsFailed {
        /// Work the failure belongs to.
        work_id: String,
        /// Failure message, secret-free.
        message: String,
    },
    /// Playback HUD refresh from the engine.
    PlaybackSnapshot(Box<Snapshot>),
    /// Stream ended on its own.
    PlaybackEnded {
        /// Title that ended.
        title: String,
    },
    /// Playback open/pipeline failure.
    PlaybackFailed {
        /// Failure message, secret-free.
        message: String,
    },
    /// FFmpeg availability probe result.
    FfmpegChecked {
        /// A usable LGPL build exists.
        ready: bool,
        /// Pinned download size when not ready and a build exists
        /// for this platform.
        download_bytes: Option<u64>,
    },
    /// FFmpeg download progress, whole percent.
    FfmpegProgress {
        /// Percent downloaded.
        pct: u8,
    },
    /// FFmpeg downloaded, verified and installed.
    FfmpegDownloaded,
    /// FFmpeg download/install failed.
    FfmpegDownloadFailed {
        /// Failure message, secret-free.
        message: String,
    },
}

/// Whether playback has a usable FFmpeg, and the download offer
/// state when it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FfmpegOffer {
    /// Not probed yet.
    Unknown,
    /// Usable LGPL build present.
    Ready,
    /// No usable build; offer the pinned download.
    Needed {
        /// Download size when a pinned build exists here.
        download_bytes: Option<u64>,
    },
    /// Download in flight.
    Downloading {
        /// Percent downloaded.
        pct: u8,
    },
}

/// Where an installed addon in the list came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddonSource {
    /// Installed by URL on this device.
    Local,
    /// Pulled from the account collection.
    Account,
}

/// One row of the addons list: a core reference plus provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddonEntry {
    /// Core reference (masked URL + manifest name when known).
    pub reference: AddonRef,
    /// Manifest id when known (local install or account descriptor).
    pub manifest_id: Option<String>,
    /// Local install or account pull.
    pub source: AddonSource,
}

/// Sign-in phase shown on the Login screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginPhase {
    /// Not signed in, nothing pending.
    SignedOut,
    /// Link code requested/created, waiting for the user to link.
    WaitingLink {
        /// Code to show, once created.
        code: Option<String>,
        /// Link to show, once created.
        link: Option<String>,
    },
    /// Password login sent, waiting for the worker.
    SigningIn,
    /// Signed in.
    SignedIn {
        /// Account email, when known.
        email: Option<String>,
    },
}

/// What confirming a content row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    /// Display only (empty states, account summary).
    Info,
    /// A work from the library/continue-watching. Confirming loads
    /// its streams from the installed addons.
    Work {
        /// Catalog work id.
        id: String,
        /// Media type for the stream query.
        media_type: String,
    },
    /// One playable stream (index into the loaded choices).
    Stream(usize),
    /// One playback control row.
    PlaybackAction(PlaybackAction),
    /// The install-by-URL text field.
    UrlField,
    /// Submit the URL field.
    InstallButton,
    /// An installed addon (index into [`App::addons`]).
    Addon(usize),
    /// A preference row.
    Setting(Setting),
    /// Start link sign-in.
    LinkButton,
    /// Email text field.
    EmailField,
    /// Password text field (rendered masked).
    PasswordField,
    /// Submit email+password.
    LoginButton,
    /// Sign out.
    LogoutButton,
    /// Download the pinned LGPL FFmpeg build (explicit consent).
    FfmpegDownload,
}

/// Playback control rows, in focus order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackAction {
    /// Pause/resume.
    TogglePause,
    /// Seek back 10 s.
    SeekBack,
    /// Seek forward 10 s.
    SeekForward,
    /// Cycle subtitle track.
    CycleSubtitle,
    /// Cycle audio track.
    CycleAudio,
    /// Mute/unmute.
    ToggleMute,
    /// Stop and return to the stream list.
    Stop,
}

/// Stream-list state for one work.
#[derive(Debug)]
pub struct StreamsState {
    /// Work id being queried.
    pub work_id: String,
    /// Work title for the header.
    pub title: String,
    /// Detail header, once addon meta arrives (streams render
    /// first; detail fills in without blocking the list).
    pub detail: Option<WorkDetail>,
    /// Loading, loaded choices, or failure.
    pub phase: StreamsPhase,
}

/// Phase of a stream query.
#[derive(Debug)]
pub enum StreamsPhase {
    /// Worker is querying the addons.
    Loading,
    /// Choices ready (possibly empty, with notes explaining why).
    Loaded {
        /// Playable choices.
        streams: Vec<StreamChoice>,
        /// Per-addon failures / skipped streams.
        notes: Vec<String>,
    },
    /// Query failed outright.
    Failed(String),
}

/// Detail header for the streams screen, from addon meta (the
/// Stremio detail experience without its assets): backdrop/logo
/// URLs are kept for the image pipeline, text fields render now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkDetail {
    /// Work title (logo text until a logo image can decode).
    pub title: String,
    /// Release year / range as the addon wrote it.
    pub release_info: Option<String>,
    /// Runtime as written (`2h 46min`).
    pub runtime: Option<String>,
    /// IMDb-style rating, when reported.
    pub rating: Option<f64>,
    /// Genres, addon order.
    pub genres: Vec<String>,
    /// Cast names, addon order.
    pub cast: Vec<String>,
    /// Directors, addon order.
    pub director: Vec<String>,
    /// Summary text (wrapped by the shell, never raw-drawn).
    pub summary: Option<String>,
    /// Backdrop image URL, when the addon provides one.
    pub background: Option<String>,
    /// Logo image URL, when provided.
    pub logo: Option<String>,
    /// Poster image URL, when provided.
    pub poster: Option<String>,
}

/// One badge chip on a stream card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    /// Chip text (`1080p`, `1240 seeds`, `PT-BR`, ...).
    pub label: String,
    /// Visual tone / flag identity.
    pub kind: BadgeKind,
}

/// Badge tone: quality and HDR stand out, languages carry a flag
/// code the shell draws as colour blocks (no emoji font needed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeKind {
    /// Resolution tier.
    Quality,
    /// HDR / Dolby Vision.
    Hdr,
    /// Codec / audio.
    Format,
    /// Seeders / size / source.
    Swarm,
    /// Language code chip (`PT-BR`, `EN`, ...).
    Language(&'static str),
    /// Dubbed/subtitled claim.
    Voice,
}

/// Badges for one stream card, in reading order: quality, HDR,
/// codec, audio, dubbed/subtitled, languages, seeders, size,
/// source. Absent metadata renders no chip.
#[must_use]
pub fn stream_badges(choice: &StreamChoice, locale: Locale) -> Vec<Badge> {
    let strings = locale.strings();
    let meta = &choice.meta;
    let mut badges: Vec<Badge> = Vec::new();
    let mut seen_languages = std::collections::HashSet::new();
    let mut push = |label: String, kind: BadgeKind| badges.push(Badge { label, kind });
    if let Some(quality) = meta.quality {
        push(quality.label().to_owned(), BadgeKind::Quality);
    }
    if let Some(hdr) = meta.hdr {
        push(hdr.label().to_owned(), BadgeKind::Hdr);
    }
    if let Some(codec) = meta.codec {
        push(codec.to_owned(), BadgeKind::Format);
    }
    if let Some(audio) = &meta.audio {
        push(audio.clone(), BadgeKind::Format);
    }
    if meta.dubbed {
        push(strings.dubbed.to_owned(), BadgeKind::Voice);
    }
    if meta.subtitled {
        push(strings.subtitled.to_owned(), BadgeKind::Voice);
    }
    for code in meta
        .audio_languages
        .iter()
        .chain(meta.subtitle_languages.iter())
    {
        // Language codes are deduped in the meta lists; audio and
        // subtitle lists may repeat one, checked via a seen set
        // the closure does not borrow.
        if seen_languages.insert(code) {
            push((*code).to_owned(), BadgeKind::Language(code));
        }
    }
    if let Some(seeders) = meta.seeders {
        push(
            fill(strings.seeds, &[("count", &seeders.to_string())]),
            BadgeKind::Swarm,
        );
    }
    if let Some(size) = meta.size_label() {
        push(size, BadgeKind::Swarm);
    }
    if let Some(source) = &meta.source {
        push(source.clone(), BadgeKind::Swarm);
    }
    badges
}

/// Playback screen state: title plus the engine's latest snapshot.
#[derive(Debug)]
pub struct PlaybackState {
    /// Stream title.
    pub title: String,
    /// Latest HUD snapshot, once the engine reports one.
    pub snapshot: Option<Snapshot>,
}

/// Preference rows on the Settings screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    /// Cycle interface language.
    Language,
    /// Cycle theme system/light/dark.
    Theme,
    /// Toggle subtitles.
    Subtitles,
    /// Toggle autoplay next episode.
    Autoplay,
    /// Cycle hardware decoding auto/on/off.
    HardwareDecoding,
    /// Toggle telemetry (off by default).
    Telemetry,
}

/// One content row: what the shell draws and what Confirm acts on.
/// Built fresh from state, so focus indexes and rendering can never
/// disagree about the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Primary text.
    pub label: String,
    /// Secondary text (may be empty).
    pub detail: String,
    /// Confirm behavior.
    pub kind: RowKind,
}

/// One editable text field: text, caret, selection anchor and a
/// bounded undo/redo history. Positions are char indexes, so
/// multi-byte text can never split a scalar. Pure state: the shell
/// owns the system clipboard, this owns editing semantics.
#[derive(Debug, Clone, Default)]
pub struct TextField {
    text: String,
    caret: usize,
    anchor: Option<usize>,
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
}

/// Caret movement inside a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaretMove {
    /// One char left.
    Left,
    /// One char right.
    Right,
    /// To the previous word boundary.
    WordLeft,
    /// To the next word boundary.
    WordRight,
    /// To the start.
    Home,
    /// To the end.
    End,
}

impl TextField {
    fn len(&self) -> usize {
        self.text.chars().count()
    }

    /// Whether the field holds no text (placeholder shows).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Current text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Caret char index.
    #[must_use]
    pub const fn caret(&self) -> usize {
        self.caret
    }

    /// Selection char range `(start, end)`, when non-empty.
    #[must_use]
    pub fn selection(&self) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        let (start, end) = if anchor <= self.caret {
            (anchor, self.caret)
        } else {
            (self.caret, anchor)
        };
        (start < end).then_some((start, end))
    }

    /// Selected text, when a selection exists.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selection()?;
        Some(self.text.chars().skip(start).take(end - start).collect())
    }

    fn byte_index(&self, char_index: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_index)
            .map_or(self.text.len(), |(index, _)| index)
    }

    fn snapshot(&mut self) {
        self.undo.push((self.text.clone(), self.caret));
        if self.undo.len() > 64 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection() else {
            return false;
        };
        let (from, to) = (self.byte_index(start), self.byte_index(end));
        self.text.drain(from..to);
        self.caret = start;
        self.anchor = None;
        true
    }

    /// Insert text at the caret, replacing any selection. Control
    /// chars (paste newlines/tabs included) become single spaces:
    /// these are one-line fields. Returns chars actually inserted
    /// under the field's cap.
    pub fn insert(&mut self, text: &str, max_chars: usize) -> usize {
        let cleaned: String = text
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        if cleaned.is_empty() {
            return 0;
        }
        self.snapshot();
        self.delete_selection();
        let room = max_chars.saturating_sub(self.len());
        let inserted: String = cleaned.chars().take(room).collect();
        let count = inserted.chars().count();
        let at = self.byte_index(self.caret);
        self.text.insert_str(at, &inserted);
        self.caret += count;
        self.anchor = None;
        count
    }

    /// Backspace: selection, else the char before the caret.
    pub fn backspace(&mut self) {
        if self.selection().is_none() && self.caret == 0 {
            return;
        }
        self.snapshot();
        if !self.delete_selection() {
            let from = self.byte_index(self.caret - 1);
            let to = self.byte_index(self.caret);
            self.text.drain(from..to);
            self.caret -= 1;
        }
    }

    /// Delete: selection, else the char after the caret.
    pub fn delete(&mut self) {
        if self.selection().is_none() && self.caret >= self.len() {
            return;
        }
        self.snapshot();
        if !self.delete_selection() {
            let from = self.byte_index(self.caret);
            let to = self.byte_index(self.caret + 1);
            self.text.drain(from..to);
        }
    }

    /// Delete the word before (`back`) or after the caret.
    pub fn delete_word(&mut self, back: bool) {
        if self.selection().is_some() {
            self.snapshot();
            self.delete_selection();
            return;
        }
        let target = self.word_boundary(back);
        if target == self.caret {
            return;
        }
        self.snapshot();
        let (start, end) = if back {
            (target, self.caret)
        } else {
            (self.caret, target)
        };
        let (from, to) = (self.byte_index(start), self.byte_index(end));
        self.text.drain(from..to);
        self.caret = start;
        self.anchor = None;
    }

    fn word_boundary(&self, back: bool) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut index = self.caret.min(chars.len());
        if back {
            while index > 0 && !chars[index - 1].is_alphanumeric() {
                index -= 1;
            }
            while index > 0 && chars[index - 1].is_alphanumeric() {
                index -= 1;
            }
        } else {
            while index < chars.len() && !chars[index].is_alphanumeric() {
                index += 1;
            }
            while index < chars.len() && chars[index].is_alphanumeric() {
                index += 1;
            }
        }
        index
    }

    /// Move the caret; `extend` grows/shrinks the selection from
    /// its anchor instead of collapsing it.
    pub fn move_caret(&mut self, movement: CaretMove, extend: bool) {
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.caret);
        }
        // Plain Left/Right collapse a selection to its edge first,
        // the desktop convention.
        if !extend
            && let Some((start, end)) = self.selection()
            && matches!(movement, CaretMove::Left | CaretMove::Right)
        {
            self.caret = if movement == CaretMove::Left {
                start
            } else {
                end
            };
            self.anchor = None;
            return;
        }
        self.caret = match movement {
            CaretMove::Left => self.caret.saturating_sub(1),
            CaretMove::Right => (self.caret + 1).min(self.len()),
            CaretMove::WordLeft => self.word_boundary(true),
            CaretMove::WordRight => self.word_boundary(false),
            CaretMove::Home => 0,
            CaretMove::End => self.len(),
        };
        if !extend {
            self.anchor = None;
        }
    }

    /// Place the caret at a char index (mouse), optionally
    /// extending the selection from its anchor.
    pub fn place_caret(&mut self, index: usize, extend: bool) {
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.caret);
        }
        self.caret = index.min(self.len());
        if !extend {
            self.anchor = None;
        }
    }

    /// Select the word at a char index (double click); whitespace
    /// selects just itself.
    pub fn select_word_at(&mut self, index: usize) {
        let chars: Vec<char> = self.text.chars().collect();
        if chars.is_empty() {
            return;
        }
        let index = index.min(chars.len() - 1);
        let word = chars[index].is_alphanumeric();
        let mut start = index;
        while start > 0 && chars[start - 1].is_alphanumeric() == word {
            start -= 1;
        }
        let mut end = index + 1;
        while end < chars.len() && chars[end].is_alphanumeric() == word {
            end += 1;
        }
        self.anchor = Some(start);
        self.caret = end;
    }

    /// Select everything.
    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.caret = self.len();
    }

    /// Clear selection, keeping the caret.
    pub fn clear_selection(&mut self) {
        self.anchor = None;
    }

    /// Cut the selection; returns the removed text.
    pub fn cut(&mut self) -> Option<String> {
        let selected = self.selected_text()?;
        self.snapshot();
        self.delete_selection();
        Some(selected)
    }

    /// Undo one edit.
    pub fn undo(&mut self) {
        if let Some((text, caret)) = self.undo.pop() {
            self.redo
                .push((std::mem::replace(&mut self.text, text), self.caret));
            self.caret = caret.min(self.len());
            self.anchor = None;
        }
    }

    /// Redo one undone edit.
    pub fn redo(&mut self) {
        if let Some((text, caret)) = self.redo.pop() {
            self.undo
                .push((std::mem::replace(&mut self.text, text), self.caret));
            self.caret = caret.min(self.len());
            self.anchor = None;
        }
    }

    /// Empty the field (submit/install success), caret home.
    pub fn clear(&mut self) {
        self.text.clear();
        self.caret = 0;
        self.anchor = None;
        self.undo.clear();
        self.redo.clear();
    }

    /// Take the text out (password submit), leaving it empty.
    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.clear();
        text
    }
}

/// What the shell needs to draw one field row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldView {
    /// Text to draw (placeholder or masked password included).
    pub display: String,
    /// Display is the placeholder, not typed text.
    pub placeholder: bool,
    /// Caret char index.
    pub caret: usize,
    /// Selection char range, when non-empty.
    pub selection: Option<(usize, usize)>,
    /// This field holds focus.
    pub focused: bool,
}

const MAX_URL_CHARS: usize = 2048;
const MAX_EMAIL_CHARS: usize = 254;
const MAX_PASSWORD_CHARS: usize = 256;

/// Playback action chips: toggle, seek back/forward, subtitles,
/// audio, mute, stop. Single source for draw and hit-test counts.
pub const PLAYBACK_ACTION_COUNT: usize = 7;

/// The whole UI state.
#[derive(Debug)]
pub struct App {
    screen: Screen,
    focus: Focus,
    status: Option<String>,
    preferences: Preferences,
    library: Library,
    account_library: Vec<AccountItem>,
    addons: Vec<AddonEntry>,
    url_field: TextField,
    installing: bool,
    streams: Option<StreamsState>,
    playback: Option<PlaybackState>,
    /// Session mute state (not persisted; volume is).
    muted: bool,
    return_screen: Screen,
    email_field: TextField,
    password_field: TextField,
    login: LoginPhase,
    ffmpeg_offer: FfmpegOffer,
    last_choice: Option<(StreamChoice, OpenOptions)>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    /// Fresh state: Home, nav focused, defaults, nothing loaded yet.
    /// The shell follows with [`Command::RestoreSession`] and
    /// [`Command::LoadPreferences`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            screen: Screen::Home,
            focus: Focus::Nav(Screen::Home.index()),
            status: None,
            preferences: Preferences::default(),
            library: Library::new(),
            account_library: Vec::new(),
            addons: Vec::new(),
            url_field: TextField::default(),
            installing: false,
            streams: None,
            playback: None,
            muted: false,
            return_screen: Screen::Home,
            email_field: TextField::default(),
            password_field: TextField::default(),
            login: LoginPhase::SignedOut,
            ffmpeg_offer: FfmpegOffer::Unknown,
            last_choice: None,
        }
    }

    /// Stream list with ready choices, for headless screenshot and
    /// layout proof without a worker or network. Not a user flow:
    /// confirming a row still routes through the normal commands.
    #[cfg(feature = "preview")]
    #[doc(hidden)]
    #[must_use]
    pub fn streams_preview(
        title: &str,
        mut choices: Vec<StreamChoice>,
        detail: Option<WorkDetail>,
    ) -> Self {
        let mut app = Self::new();
        app.screen = Screen::Streams;
        app.focus = Focus::Content(0);
        crate::playback::sort_choices(&mut choices);
        app.streams = Some(StreamsState {
            work_id: "preview".to_owned(),
            title: title.to_owned(),
            detail,
            phase: StreamsPhase::Loaded {
                streams: choices,
                notes: Vec::new(),
            },
        });
        app
    }

    /// Current screen.
    #[must_use]
    pub const fn screen(&self) -> Screen {
        self.screen
    }

    /// Current focus.
    #[must_use]
    pub const fn focus(&self) -> Focus {
        self.focus
    }

    /// Status line text, if any.
    #[must_use]
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    /// Preferences in effect.
    #[must_use]
    pub fn preferences(&self) -> &Preferences {
        &self.preferences
    }

    /// Interface locale in effect (English unless preferences
    /// select a language with a table).
    #[must_use]
    pub fn locale(&self) -> Locale {
        Locale::from_language_code(&self.preferences.language)
    }

    fn strings(&self) -> &'static Strings {
        self.locale().strings()
    }

    /// Local (telaneutra-core) library.
    #[must_use]
    pub fn library(&self) -> &Library {
        &self.library
    }

    /// Account library items as pulled.
    #[must_use]
    pub fn account_library(&self) -> &[AccountItem] {
        &self.account_library
    }

    /// Installed addons, local and account merged, insertion order.
    #[must_use]
    pub fn addons(&self) -> &[AddonEntry] {
        &self.addons
    }

    /// Sign-in phase.
    #[must_use]
    pub fn login_phase(&self) -> &LoginPhase {
        &self.login
    }

    /// Stream-list state, when a work was opened.
    #[must_use]
    pub fn streams(&self) -> Option<&StreamsState> {
        self.streams.as_ref()
    }

    /// Playback state, while the playback screen is up.
    #[must_use]
    pub fn playback(&self) -> Option<&PlaybackState> {
        self.playback.as_ref()
    }

    /// Whether an install fetch is in flight.
    #[must_use]
    pub const fn installing(&self) -> bool {
        self.installing
    }

    /// Field rendering state for a content row: display text
    /// (masked for password, placeholder when empty), whether it
    /// is a placeholder, caret and selection char ranges. `None`
    /// for non-field rows. The shell draws caret/selection from
    /// this and maps mouse x back to a char index with it.
    #[must_use]
    pub fn field_view(&self, row_index: usize) -> Option<FieldView> {
        let row = self.content_rows().into_iter().nth(row_index)?;
        self.field_view_for(&row.kind, row_index)
    }

    /// [`App::field_view`] for a row the caller already holds:
    /// drawing must not rebuild every row (all labels/details)
    /// once per visible field per frame.
    #[must_use]
    pub fn field_view_for(&self, kind: &RowKind, row_index: usize) -> Option<FieldView> {
        let strings = self.strings();
        let (field, placeholder, masked) = match kind {
            RowKind::UrlField => (&self.url_field, strings.paste_addon_url, false),
            RowKind::EmailField => (&self.email_field, strings.email_placeholder, false),
            RowKind::PasswordField => (&self.password_field, strings.password_placeholder, true),
            _ => return None,
        };
        let empty = field.is_empty();
        Some(FieldView {
            display: if empty {
                placeholder.to_owned()
            } else if masked {
                "*".repeat(field.text().chars().count())
            } else {
                field.text().to_owned()
            },
            placeholder: empty,
            caret: field.caret(),
            selection: field.selection(),
            focused: self.focus == Focus::Content(row_index),
        })
    }

    /// Whether the focused row is a text field (shell routes Space as
    /// text instead of Confirm while this holds).
    #[must_use]
    pub fn is_editing(&self) -> bool {
        matches!(
            self.focused_row().map(|row| row.kind),
            Some(RowKind::UrlField | RowKind::EmailField | RowKind::PasswordField)
        )
    }

    /// Replace the local library (startup load / local edits upstream).
    pub fn set_library(&mut self, library: Library) {
        self.library = library;
        self.clamp_focus();
    }

    fn focused_row(&self) -> Option<Row> {
        match self.focus {
            Focus::Content(index) => self.content_rows().into_iter().nth(index),
            Focus::Nav(_) => None,
        }
    }

    fn clamp_focus(&mut self) {
        if let Focus::Content(index) = self.focus {
            let len = self.content_rows().len();
            self.focus = if len == 0 {
                Focus::Nav(self.screen.index())
            } else {
                Focus::Content(index.min(len - 1))
            };
        }
    }

    /// Content rows for the current screen, in focus order.
    #[must_use]
    pub fn content_rows(&self) -> Vec<Row> {
        let mut rows = self.content_rows_raw();
        // One line per row, always: addon/account text carries
        // newlines and emoji, and a second drawn line overlaps the
        // detail line below it (the addon listing bug). Fields
        // keep their typed text verbatim.
        for row in &mut rows {
            if !matches!(
                row.kind,
                RowKind::UrlField | RowKind::EmailField | RowKind::PasswordField
            ) {
                if !crate::stream_meta::is_clean_line(&row.label) {
                    row.label = crate::stream_meta::clean_line(&row.label);
                }
                if !crate::stream_meta::is_clean_line(&row.detail) {
                    row.detail = crate::stream_meta::clean_line(&row.detail);
                }
            }
        }
        rows
    }

    /// Row count without building any row text: layout and
    /// pointer hit-testing run per input event and must not
    /// allocate the whole list to learn its length. Must match
    /// `content_rows().len()` (pinned by test).
    #[must_use]
    pub fn row_count(&self) -> usize {
        match self.screen {
            Screen::Home => self.work_row_count(true),
            Screen::Library => self.work_row_count(false),
            Screen::Addons => 2 + self.addons.len().max(1),
            Screen::Settings => 6,
            Screen::Login => match self.login {
                LoginPhase::SignedIn { .. } | LoginPhase::WaitingLink { .. } => 2,
                LoginPhase::SigningIn => 1,
                LoginPhase::SignedOut => 4,
            },
            Screen::Streams => {
                let offer = usize::from(matches!(
                    self.ffmpeg_offer,
                    FfmpegOffer::Needed { .. } | FfmpegOffer::Downloading { .. }
                ));
                match &self.streams {
                    None => 1,
                    Some(streams) => {
                        offer
                            + match &streams.phase {
                                StreamsPhase::Loading | StreamsPhase::Failed(_) => 1,
                                StreamsPhase::Loaded { streams, notes } => {
                                    streams.len().max(1) + notes.len()
                                }
                            }
                    }
                }
            }
            // Must equal playback_rows().len(): draw uses the
            // rows, hit-testing uses this count, and a mismatch
            // offsets every chip (7 drawn vs 5 hit was the bug).
            Screen::Playback => PLAYBACK_ACTION_COUNT,
        }
    }

    /// Whether a content row is a text field, without building
    /// rows (cursor shape runs per frame).
    #[must_use]
    pub fn is_field_row(&self, index: usize) -> bool {
        match self.screen {
            Screen::Addons => index == 0,
            Screen::Login => matches!(self.login, LoginPhase::SignedOut) && matches!(index, 1 | 2),
            _ => false,
        }
    }

    fn work_row_count(&self, continue_only: bool) -> usize {
        let mut seen: Vec<&str> = Vec::new();
        let mut count = 0;
        for item in &self.account_library {
            if item.removed() || (continue_only && !item.is_continue_watching()) {
                continue;
            }
            if let Some(id) = item.id() {
                seen.push(id);
                count += 1;
            }
        }
        let local: Vec<&telaneutra_core::LibraryItem> = if continue_only {
            self.library.continue_watching()
        } else {
            self.library.items().collect()
        };
        let local_new = local
            .iter()
            .filter(|item| !seen.contains(&item.id().as_str()))
            .count();
        (count + local_new).max(1)
    }

    fn content_rows_raw(&self) -> Vec<Row> {
        match self.screen {
            Screen::Home => self.work_rows(true),
            Screen::Library => self.work_rows(false),
            Screen::Addons => self.addon_rows(),
            Screen::Settings => self.setting_rows(),
            Screen::Login => self.login_rows(),
            Screen::Streams => self.stream_rows(),
            Screen::Playback => self.playback_rows(),
        }
    }

    /// Library/continue-watching rows merging account items (telaneutra-account
    /// shape, recency order for continue-watching) with local items
    /// (telaneutra-core, id order). Account wins on duplicate id; tombstones
    /// never render.
    fn work_rows(&self, continue_only: bool) -> Vec<Row> {
        let strings = self.strings();
        let mut rows = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let account: Vec<&AccountItem> = if continue_only {
            telaneutra_account::continue_watching(&self.account_library)
        } else {
            self.account_library
                .iter()
                .filter(|item| !item.removed())
                .collect()
        };
        for item in account {
            let Some(id) = item.id() else { continue };
            seen.push(id.to_owned());
            let mut detail = item.media_type().unwrap_or("").to_owned();
            if item.duration_ms() > 0 {
                let pct = (item.time_offset_ms().max(0) * 100 / item.duration_ms()).min(100);
                if !detail.is_empty() {
                    detail.push_str(" - ");
                }
                detail.push_str(&fill(strings.watched, &[("pct", &pct.to_string())]));
            }
            rows.push(Row {
                label: item.name().unwrap_or(id).to_owned(),
                detail,
                kind: RowKind::Work {
                    id: id.to_owned(),
                    media_type: item.media_type().unwrap_or("movie").to_owned(),
                },
            });
        }
        let local: Vec<&telaneutra_core::LibraryItem> = if continue_only {
            self.library.continue_watching()
        } else {
            self.library.items().collect()
        };
        for item in local {
            if seen.iter().any(|id| id == item.id().as_str()) {
                continue;
            }
            let mut detail = item.media_type().as_str().to_owned();
            if let Some(fraction) = item.progress().and_then(|p| p.fraction()) {
                detail.push_str(" - ");
                detail.push_str(&fill(
                    strings.watched,
                    &[("pct", &((fraction * 100.0) as u32).to_string())],
                ));
            }
            rows.push(Row {
                label: item.name().as_str().to_owned(),
                detail,
                kind: RowKind::Work {
                    id: item.id().as_str().to_owned(),
                    media_type: item.media_type().as_str().to_owned(),
                },
            });
        }
        if rows.is_empty() {
            rows.push(Row {
                label: if continue_only {
                    strings.nothing_to_continue.to_owned()
                } else {
                    strings.library_empty.to_owned()
                },
                detail: strings.install_or_sign_in.to_owned(),
                kind: RowKind::Info,
            });
        }
        rows
    }

    fn addon_rows(&self) -> Vec<Row> {
        let strings = self.strings();
        let mut rows = vec![
            Row {
                label: if self.url_field.is_empty() {
                    strings.paste_addon_url.to_owned()
                } else {
                    self.url_field.text().to_owned()
                },
                detail: strings.paste_manifest_url.to_owned(),
                kind: RowKind::UrlField,
            },
            Row {
                label: if self.installing {
                    strings.installing.to_owned()
                } else {
                    strings.install_addon.to_owned()
                },
                detail: String::new(),
                kind: RowKind::InstallButton,
            },
        ];
        if self.addons.is_empty() {
            rows.push(Row {
                label: strings.no_addons.to_owned(),
                detail: strings.addons_only_your_urls.to_owned(),
                kind: RowKind::Info,
            });
        }
        for (index, entry) in self.addons.iter().enumerate() {
            let name = entry
                .reference
                .name()
                .map(|title| title.as_str().to_owned())
                .or_else(|| entry.manifest_id.clone())
                .unwrap_or_else(|| strings.addon.to_owned());
            let source = match entry.source {
                AddonSource::Local => strings.local,
                AddonSource::Account => strings.account,
            };
            rows.push(Row {
                label: name,
                detail: format!("{} - {source}", entry.reference.masked_url()),
                kind: RowKind::Addon(index),
            });
        }
        rows
    }

    fn setting_rows(&self) -> Vec<Row> {
        let prefs = &self.preferences;
        let strings = self.strings();
        let on_off = |value: bool| if value { strings.on } else { strings.off }.to_owned();
        vec![
            Row {
                label: strings.language.to_owned(),
                detail: self.locale().native_name().to_owned(),
                kind: RowKind::Setting(Setting::Language),
            },
            Row {
                label: strings.theme.to_owned(),
                detail: match prefs.theme {
                    Theme::System => strings.theme_system.to_owned(),
                    Theme::Light => strings.theme_light.to_owned(),
                    Theme::Dark => strings.theme_dark.to_owned(),
                    _ => strings.theme_system.to_owned(),
                },
                kind: RowKind::Setting(Setting::Theme),
            },
            Row {
                label: strings.subtitles.to_owned(),
                detail: on_off(prefs.subtitles_enabled),
                kind: RowKind::Setting(Setting::Subtitles),
            },
            Row {
                label: strings.autoplay_next.to_owned(),
                detail: on_off(prefs.autoplay_next),
                kind: RowKind::Setting(Setting::Autoplay),
            },
            Row {
                label: strings.hardware_decoding.to_owned(),
                detail: match prefs.hardware_decoding {
                    HardwareDecoding::Auto => strings.auto.to_owned(),
                    HardwareDecoding::On => strings.on.to_owned(),
                    HardwareDecoding::Off => strings.off.to_owned(),
                    _ => strings.auto.to_owned(),
                },
                kind: RowKind::Setting(Setting::HardwareDecoding),
            },
            Row {
                label: strings.telemetry.to_owned(),
                detail: on_off(prefs.telemetry_enabled),
                kind: RowKind::Setting(Setting::Telemetry),
            },
        ]
    }

    fn login_rows(&self) -> Vec<Row> {
        let strings = self.strings();
        match &self.login {
            LoginPhase::SignedIn { email } => vec![
                Row {
                    label: email
                        .clone()
                        .unwrap_or_else(|| strings.signed_in.to_owned()),
                    detail: fill(
                        strings.account_summary,
                        &[
                            (
                                "addons",
                                &self
                                    .addons
                                    .iter()
                                    .filter(|a| a.source == AddonSource::Account)
                                    .count()
                                    .to_string(),
                            ),
                            (
                                "items",
                                &self
                                    .account_library
                                    .iter()
                                    .filter(|i| !i.removed())
                                    .count()
                                    .to_string(),
                            ),
                        ],
                    ),
                    kind: RowKind::Info,
                },
                Row {
                    label: strings.sign_out.to_owned(),
                    detail: String::new(),
                    kind: RowKind::LogoutButton,
                },
            ],
            LoginPhase::WaitingLink { code, link } => vec![
                Row {
                    label: match code {
                        Some(code) => fill(strings.link_code, &[("code", code)]),
                        None => strings.creating_link_code.to_owned(),
                    },
                    detail: link.clone().unwrap_or_default(),
                    kind: RowKind::Info,
                },
                Row {
                    label: strings.cancel.to_owned(),
                    detail: strings.back_also_cancels.to_owned(),
                    kind: RowKind::LinkButton,
                },
            ],
            LoginPhase::SigningIn => vec![Row {
                label: strings.signing_in.to_owned(),
                detail: String::new(),
                kind: RowKind::Info,
            }],
            LoginPhase::SignedOut => vec![
                Row {
                    label: strings.sign_in_link.to_owned(),
                    detail: strings.sign_in_link_detail.to_owned(),
                    kind: RowKind::LinkButton,
                },
                Row {
                    label: if self.email_field.is_empty() {
                        strings.email_placeholder.to_owned()
                    } else {
                        self.email_field.text().to_owned()
                    },
                    detail: strings.email_detail.to_owned(),
                    kind: RowKind::EmailField,
                },
                Row {
                    label: if self.password_field.is_empty() {
                        strings.password_placeholder.to_owned()
                    } else {
                        "*".repeat(self.password_field.text().chars().count())
                    },
                    detail: strings.password_detail.to_owned(),
                    kind: RowKind::PasswordField,
                },
                Row {
                    label: strings.sign_in_password.to_owned(),
                    detail: String::new(),
                    kind: RowKind::LoginButton,
                },
            ],
        }
    }

    fn stream_rows(&self) -> Vec<Row> {
        let strings = self.strings();
        let Some(streams) = &self.streams else {
            return vec![Row {
                label: strings.no_work_selected.to_owned(),
                detail: String::new(),
                kind: RowKind::Info,
            }];
        };
        let mut offer_rows: Vec<Row> = Vec::new();
        match self.ffmpeg_offer {
            FfmpegOffer::Needed { download_bytes } => {
                let mb =
                    download_bytes.map_or_else(|| "?".to_owned(), |b| (b / 1_000_000).to_string());
                offer_rows.push(Row {
                    label: fill(strings.ffmpeg_download, &[("mb", &mb)]),
                    detail: strings.ffmpeg_download_detail.to_owned(),
                    kind: RowKind::FfmpegDownload,
                });
            }
            FfmpegOffer::Downloading { pct } => {
                offer_rows.push(Row {
                    label: fill(strings.ffmpeg_downloading, &[("pct", &pct.to_string())]),
                    detail: strings.ffmpeg_download_detail.to_owned(),
                    kind: RowKind::Info,
                });
            }
            FfmpegOffer::Unknown | FfmpegOffer::Ready => {}
        }
        let mut rows = match &streams.phase {
            StreamsPhase::Loading => vec![Row {
                label: fill(strings.loading_streams, &[("title", &streams.title)]),
                detail: strings.asking_addons.to_owned(),
                kind: RowKind::Info,
            }],
            StreamsPhase::Failed(message) => vec![Row {
                label: strings.could_not_load_streams.to_owned(),
                detail: message.clone(),
                kind: RowKind::Info,
            }],
            StreamsPhase::Loaded {
                streams: choices,
                notes,
            } => {
                let mut rows: Vec<Row> = choices
                    .iter()
                    .enumerate()
                    .map(|(index, choice)| Row {
                        label: choice.title.clone(),
                        detail: if choice.detail.is_empty() {
                            choice.kind_label().to_owned()
                        } else {
                            choice.detail.clone()
                        },
                        kind: RowKind::Stream(index),
                    })
                    .collect();
                if rows.is_empty() {
                    rows.push(Row {
                        label: strings.no_playable_streams.to_owned(),
                        detail: strings.addons_returned_nothing.to_owned(),
                        kind: RowKind::Info,
                    });
                }
                for note in notes {
                    rows.push(Row {
                        label: note.clone(),
                        detail: String::new(),
                        kind: RowKind::Info,
                    });
                }
                rows
            }
        };
        offer_rows.append(&mut rows);
        offer_rows
    }

    fn playback_rows(&self) -> Vec<Row> {
        let strings = self.strings();
        let snapshot = self.playback.as_ref().and_then(|p| p.snapshot.as_ref());
        let (toggle_label, state_detail) = match snapshot {
            Some(snap) => {
                let playing = snap.state == telaneutra_player::StateKind::Playing;
                (
                    if playing { strings.pause } else { strings.play }.to_owned(),
                    format!(
                        "{} {} / {}",
                        snap.state.name(),
                        fmt_clock(snap.position.as_secs_f64()),
                        snap.duration
                            .map(|d| fmt_clock(d.as_secs_f64()))
                            .unwrap_or_else(|| "--:--".to_owned())
                    ),
                )
            }
            None => (strings.play.to_owned(), strings.opening.to_owned()),
        };
        let buffered_detail = snapshot.map_or_else(String::new, |snap| {
            fill(
                strings.buffered,
                &[(
                    "seconds",
                    &format!("{:.1}", snap.buffered.as_nanos() as f64 / 1e9),
                )],
            )
        });
        let metrics_detail = snapshot.map_or_else(String::new, |snap| {
            let ttff = snap
                .metrics
                .ttff
                .map(|t| format!("ttff {}ms", t.as_nanos() / 1_000_000))
                .unwrap_or_else(|| "ttff -".to_owned());
            fill(
                strings.metrics,
                &[
                    ("ttff", &ttff),
                    ("stalls", &snap.metrics.stalls.to_string()),
                    (
                        "seconds",
                        &format!("{:.1}", snap.metrics.stall_duration.as_nanos() as f64 / 1e9),
                    ),
                    ("frames", &snap.metrics.frames_presented.to_string()),
                ],
            )
        });
        let subtitle_detail = snapshot.map_or_else(String::new, |snap| match snap.subtitle_track {
            Some(track) => {
                let language = snap
                    .subtitle_tracks
                    .iter()
                    .find(|t| t.number == track)
                    .and_then(|t| t.language.clone())
                    .unwrap_or_default();
                fill(
                    strings.subtitle_track,
                    &[("track", &track.to_string()), ("language", &language)],
                )
            }
            None if snap.subtitle_tracks.is_empty() => strings.no_subtitle_tracks.to_owned(),
            None => strings.off.to_owned(),
        });
        let audio_detail = snapshot.map_or_else(String::new, |snap| match &snap.audio {
            Some(AudioStatus::Playing {
                track,
                codec,
                backend,
            }) => {
                let language = snap
                    .audio_tracks
                    .iter()
                    .find(|t| t.number == *track)
                    .and_then(|t| t.language.clone())
                    .unwrap_or_default();
                format!(
                    "track {track} {language} {} via {}",
                    codec.name(),
                    backend.name()
                )
            }
            Some(AudioStatus::Unavailable(notice)) => notice.to_string(),
            None if snap.audio_tracks.is_empty() => strings.no_audio_tracks.to_owned(),
            None => strings.off.to_owned(),
        });
        let volume_detail = if self.muted {
            strings.off.to_owned()
        } else {
            format!(
                "{}%",
                (self.preferences.volume.get() * 100.0).round() as i32
            )
        };
        let stop_detail = snapshot
            .and_then(|snap| snap.notice.clone())
            .unwrap_or_default();
        let rows = vec![
            Row {
                label: toggle_label,
                detail: state_detail,
                kind: RowKind::PlaybackAction(PlaybackAction::TogglePause),
            },
            Row {
                label: strings.back_10s.to_owned(),
                detail: buffered_detail,
                kind: RowKind::PlaybackAction(PlaybackAction::SeekBack),
            },
            Row {
                label: strings.forward_10s.to_owned(),
                detail: metrics_detail,
                kind: RowKind::PlaybackAction(PlaybackAction::SeekForward),
            },
            Row {
                label: strings.subtitles.to_owned(),
                detail: subtitle_detail,
                kind: RowKind::PlaybackAction(PlaybackAction::CycleSubtitle),
            },
            Row {
                label: strings.audio.to_owned(),
                detail: audio_detail,
                kind: RowKind::PlaybackAction(PlaybackAction::CycleAudio),
            },
            Row {
                label: if self.muted {
                    strings.unmute.to_owned()
                } else {
                    strings.mute.to_owned()
                },
                detail: volume_detail,
                kind: RowKind::PlaybackAction(PlaybackAction::ToggleMute),
            },
            Row {
                label: strings.stop.to_owned(),
                detail: stop_detail,
                kind: RowKind::PlaybackAction(PlaybackAction::Stop),
            },
        ];
        debug_assert_eq!(rows.len(), PLAYBACK_ACTION_COUNT);
        rows
    }

    /// Apply one user action; returns commands for the worker.
    pub fn handle_input(&mut self, input: Input) -> Vec<Command> {
        if self.screen == Screen::Playback {
            return self.handle_playback_input(input);
        }
        match input {
            Input::Text(ch) => {
                if !ch.is_control() {
                    self.insert_text(&ch.to_string());
                }
                Vec::new()
            }
            Input::InsertText(text) => {
                self.insert_text(&text);
                Vec::new()
            }
            // The shell intercepts Paste and answers InsertText.
            Input::Paste => Vec::new(),
            Input::Copy => self.copy(),
            Input::Cut => self.cut(),
            Input::SelectAll => {
                if let Some(field) = self.focused_field() {
                    field.select_all();
                }
                Vec::new()
            }
            Input::Undo => {
                if let Some(field) = self.focused_field() {
                    field.undo();
                }
                Vec::new()
            }
            Input::Redo => {
                if let Some(field) = self.focused_field() {
                    field.redo();
                }
                Vec::new()
            }
            Input::Backspace => {
                if let Some(field) = self.focused_field() {
                    field.backspace();
                }
                Vec::new()
            }
            Input::Delete => {
                if let Some(field) = self.focused_field() {
                    field.delete();
                }
                Vec::new()
            }
            Input::WordBackspace => {
                if let Some(field) = self.focused_field() {
                    field.delete_word(true);
                }
                Vec::new()
            }
            Input::WordDelete => {
                if let Some(field) = self.focused_field() {
                    field.delete_word(false);
                }
                Vec::new()
            }
            Input::Caret(movement, extend) => {
                if let Some(field) = self.focused_field() {
                    field.move_caret(movement, extend);
                }
                Vec::new()
            }
            Input::Tab(back) => {
                self.tab(back);
                Vec::new()
            }
            Input::PlaceCaret {
                focus,
                index,
                extend,
            } => {
                self.focus_on(focus);
                if self.focus == focus
                    && let Some(field) = self.focused_field()
                {
                    field.place_caret(index, extend);
                }
                Vec::new()
            }
            Input::SelectWord { focus, index } => {
                self.focus_on(focus);
                if self.focus == focus
                    && let Some(field) = self.focused_field()
                {
                    field.select_word_at(index);
                }
                Vec::new()
            }
            Input::Up | Input::Down => {
                self.move_vertical(matches!(input, Input::Down));
                Vec::new()
            }
            Input::Right => {
                if self.is_editing() {
                    if let Some(field) = self.focused_field() {
                        field.move_caret(CaretMove::Right, false);
                    }
                } else if matches!(self.focus, Focus::Nav(_)) && !self.content_rows().is_empty() {
                    self.focus = Focus::Content(0);
                }
                Vec::new()
            }
            Input::Left => {
                if self.screen == Screen::Streams {
                    return self.back();
                }
                if self.is_editing() {
                    // Caret first; Left at the very start (no
                    // selection) is the D-pad escape to nav.
                    let at_start = self
                        .focused_field()
                        .is_some_and(|field| field.caret() == 0 && field.selection().is_none());
                    if at_start {
                        self.focus = Focus::Nav(self.screen.index());
                    } else if let Some(field) = self.focused_field() {
                        field.move_caret(CaretMove::Left, false);
                    }
                } else if let Focus::Content(_) = self.focus {
                    self.focus = Focus::Nav(self.screen.index());
                }
                Vec::new()
            }
            Input::Back => {
                // Esc first clears a selection, then navigates.
                if let Some(field) = self.focused_field()
                    && field.selection().is_some()
                {
                    field.clear_selection();
                    return Vec::new();
                }
                self.back()
            }
            Input::Confirm => self.confirm(),
            Input::FocusOn(target) => {
                self.focus_on(target);
                Vec::new()
            }
            Input::Activate(target) => self.activate(target),
            // Playback-only inputs are inert elsewhere.
            Input::TogglePause
            | Input::SeekBack
            | Input::SeekForward
            | Input::CycleSubtitle
            | Input::CycleAudio
            | Input::ToggleMute
            | Input::VolumeUp
            | Input::VolumeDown
            | Input::StopPlayback => Vec::new(),
        }
    }

    fn toggle_mute(&mut self) -> Vec<Command> {
        self.muted = !self.muted;
        vec![Command::Playback(PlaybackCommand::SetVolume {
            volume: self.preferences.volume.get(),
            muted: self.muted,
        })]
    }

    fn adjust_volume(&mut self, delta: f32) -> Vec<Command> {
        let volume = (self.preferences.volume.get() + delta).clamp(0.0, 1.0);
        if let Ok(volume) = Volume::new(volume) {
            self.preferences.volume = volume;
        }
        // Adjusting volume unmutes: the user asked to hear it.
        self.muted = false;
        vec![
            Command::Playback(PlaybackCommand::SetVolume {
                volume: self.preferences.volume.get(),
                muted: false,
            }),
            Command::SavePreferences(self.preferences.clone()),
        ]
    }

    fn handle_playback_input(&mut self, input: Input) -> Vec<Command> {
        match input {
            Input::Up | Input::Down => {
                self.move_vertical(matches!(input, Input::Down));
                Vec::new()
            }
            Input::Confirm => self.confirm(),
            Input::Copy => self.copy(),
            Input::Tab(back) => {
                self.move_vertical(!back);
                Vec::new()
            }
            Input::TogglePause => vec![Command::Playback(PlaybackCommand::TogglePause)],
            Input::Left | Input::SeekBack => vec![Command::Playback(PlaybackCommand::SeekBy {
                delta: TimeDelta::from_secs(-10),
            })],
            Input::Right | Input::SeekForward => vec![Command::Playback(PlaybackCommand::SeekBy {
                delta: TimeDelta::from_secs(10),
            })],
            Input::CycleSubtitle => {
                vec![Command::Playback(PlaybackCommand::CycleSubtitle)]
            }
            Input::CycleAudio => {
                vec![Command::Playback(PlaybackCommand::CycleAudio)]
            }
            Input::ToggleMute => self.toggle_mute(),
            Input::VolumeUp => self.adjust_volume(0.05),
            Input::VolumeDown => self.adjust_volume(-0.05),
            Input::StopPlayback | Input::Back => self.leave_playback(),
            // Chips are content rows; nav targets do not exist on
            // the playback surface and are ignored.
            Input::FocusOn(target @ Focus::Content(_)) => {
                self.focus_on(target);
                Vec::new()
            }
            Input::Activate(target @ Focus::Content(_)) => self.activate(target),
            Input::FocusOn(Focus::Nav(_)) | Input::Activate(Focus::Nav(_)) => Vec::new(),
            Input::Text(_)
            | Input::InsertText(_)
            | Input::Paste
            | Input::Cut
            | Input::SelectAll
            | Input::Undo
            | Input::Redo
            | Input::Backspace
            | Input::Delete
            | Input::WordBackspace
            | Input::WordDelete
            | Input::Caret(..)
            | Input::PlaceCaret { .. }
            | Input::SelectWord { .. } => Vec::new(),
        }
    }

    /// Insert into the focused field under its cap; status reports
    /// a paste that did not fit whole instead of truncating silently.
    fn insert_text(&mut self, text: &str) {
        let max = match self.focused_row().map(|row| row.kind) {
            Some(RowKind::UrlField) => MAX_URL_CHARS,
            Some(RowKind::EmailField) => MAX_EMAIL_CHARS,
            Some(RowKind::PasswordField) => MAX_PASSWORD_CHARS,
            _ => return,
        };
        let wanted = text.chars().count();
        if let Some(field) = self.focused_field() {
            let inserted = field.insert(text, max);
            if inserted < wanted {
                self.status = Some(fill(
                    self.strings().text_truncated,
                    &[("max", &max.to_string())],
                ));
            }
        }
    }

    /// Ctrl+C: selection, else whole field, else the focused row's
    /// text (link code, stream title, addon). Password never copies.
    fn copy(&mut self) -> Vec<Command> {
        let Some(row) = self.focused_row() else {
            return Vec::new();
        };
        if row.kind == RowKind::PasswordField {
            self.status = Some(self.strings().copy_disabled_password.to_owned());
            return Vec::new();
        }
        let text = if matches!(row.kind, RowKind::UrlField | RowKind::EmailField) {
            let field = self.focused_field().expect("field row");
            field
                .selected_text()
                .unwrap_or_else(|| field.text().to_owned())
        } else if row.detail.is_empty() {
            row.label.clone()
        } else {
            format!("{}\n{}", row.label, row.detail)
        };
        if text.trim().is_empty() {
            self.status = Some(self.strings().nothing_to_copy.to_owned());
            return Vec::new();
        }
        self.status = Some(self.strings().copied.to_owned());
        vec![Command::SetClipboard(text)]
    }

    /// Ctrl+X: cut the selection. Password cut deletes without
    /// copying, like every password field.
    fn cut(&mut self) -> Vec<Command> {
        let Some(row) = self.focused_row() else {
            return Vec::new();
        };
        if !matches!(
            row.kind,
            RowKind::UrlField | RowKind::EmailField | RowKind::PasswordField
        ) {
            return Vec::new();
        }
        let password = row.kind == RowKind::PasswordField;
        let Some(field) = self.focused_field() else {
            return Vec::new();
        };
        match field.cut() {
            Some(text) if !password => {
                self.status = Some(self.strings().cut_done.to_owned());
                vec![Command::SetClipboard(text)]
            }
            Some(_) => {
                self.status = Some(self.strings().selection_deleted.to_owned());
                Vec::new()
            }
            None => {
                self.status = Some(self.strings().select_text_to_cut.to_owned());
                Vec::new()
            }
        }
    }

    /// Tab steps focus through content rows (wrapping), Shift+Tab
    /// backwards; from nav it enters content / steps the screen.
    fn tab(&mut self, back: bool) {
        match self.focus {
            Focus::Nav(index) => {
                if back {
                    let next = if index == 0 {
                        Screen::ALL.len() - 1
                    } else {
                        index - 1
                    };
                    self.focus = Focus::Nav(next);
                    self.screen = Screen::ALL[next];
                } else if !self.content_rows().is_empty() {
                    self.focus = Focus::Content(0);
                }
            }
            Focus::Content(index) => {
                let len = self.content_rows().len();
                if len == 0 {
                    return;
                }
                let next = if back {
                    if index == 0 { len - 1 } else { index - 1 }
                } else {
                    (index + 1) % len
                };
                self.focus = Focus::Content(next);
            }
        }
    }

    /// Move focus to a pointer target. Out-of-range targets (a
    /// list that shrank between press and release) are ignored
    /// rather than clamped onto a row the user did not point at.
    fn focus_on(&mut self, target: Focus) {
        match target {
            Focus::Nav(index) => {
                if let Some(screen) = Screen::ALL.get(index) {
                    self.screen = *screen;
                    self.focus = Focus::Nav(index);
                }
            }
            Focus::Content(index) => {
                if index < self.content_rows().len() {
                    self.focus = Focus::Content(index);
                }
            }
        }
    }

    /// Click semantics: focus, then confirm actionable rows.
    /// Nav clicks only switch screen (entering content stays a
    /// deliberate Right/Confirm or a click on a row); fields and
    /// info rows only take focus.
    fn activate(&mut self, target: Focus) -> Vec<Command> {
        self.focus_on(target);
        if self.focus != target {
            return Vec::new();
        }
        match self.focused_row().map(|row| row.kind) {
            None
            | Some(
                RowKind::Info | RowKind::UrlField | RowKind::EmailField | RowKind::PasswordField,
            ) => Vec::new(),
            Some(_) => self.confirm(),
        }
    }

    /// Stop the engine and return to the stream list (or wherever the
    /// work was opened from when there is no list).
    fn leave_playback(&mut self) -> Vec<Command> {
        self.playback = None;
        if self.streams.is_some() {
            self.screen = Screen::Streams;
            self.focus = Focus::Content(0);
            self.clamp_focus();
        } else {
            self.screen = self.return_screen;
            self.focus = Focus::Nav(self.return_screen.index());
        }
        vec![Command::Playback(PlaybackCommand::Stop)]
    }

    fn move_vertical(&mut self, down: bool) {
        match self.focus {
            Focus::Nav(index) => {
                let next = if down {
                    (index + 1).min(Screen::ALL.len() - 1)
                } else {
                    index.saturating_sub(1)
                };
                self.focus = Focus::Nav(next);
                self.screen = Screen::ALL[next];
            }
            Focus::Content(index) => {
                let len = self.content_rows().len();
                if len == 0 {
                    self.focus = Focus::Nav(self.screen.index());
                    return;
                }
                let next = if down {
                    (index + 1).min(len - 1)
                } else {
                    index.saturating_sub(1)
                };
                self.focus = Focus::Content(next);
            }
        }
    }

    fn back(&mut self) -> Vec<Command> {
        if self.screen == Screen::Streams {
            self.screen = self.return_screen;
            self.focus = Focus::Nav(self.return_screen.index());
            return Vec::new();
        }
        if matches!(self.login, LoginPhase::WaitingLink { .. }) && self.screen == Screen::Login {
            self.login = LoginPhase::SignedOut;
            self.status = Some(self.strings().link_cancelled.to_owned());
            self.focus = Focus::Content(0);
            return vec![Command::CancelLinkLogin];
        }
        if let Focus::Content(_) = self.focus {
            self.focus = Focus::Nav(self.screen.index());
        }
        Vec::new()
    }

    fn focused_field(&mut self) -> Option<&mut TextField> {
        match self.focused_row()?.kind {
            RowKind::UrlField => Some(&mut self.url_field),
            RowKind::EmailField => Some(&mut self.email_field),
            RowKind::PasswordField => Some(&mut self.password_field),
            _ => None,
        }
    }

    fn confirm(&mut self) -> Vec<Command> {
        let Some(row) = self.focused_row() else {
            // Confirm in nav enters content, same as Right.
            return self.handle_input(Input::Right);
        };
        match row.kind {
            RowKind::Info => Vec::new(),
            RowKind::Work { id, media_type } => {
                if self.addons.is_empty() {
                    self.status = Some(self.strings().install_addon_first.to_owned());
                    return Vec::new();
                }
                self.return_screen = self.screen;
                self.streams = Some(StreamsState {
                    work_id: id.clone(),
                    title: row.label.clone(),
                    detail: None,
                    phase: StreamsPhase::Loading,
                });
                self.screen = Screen::Streams;
                self.focus = Focus::Content(0);
                self.status = None;
                vec![Command::LoadStreams {
                    work_id: id,
                    media_type,
                    addons: self
                        .addons
                        .iter()
                        .map(|entry| entry.reference.clone())
                        .collect(),
                }]
            }
            RowKind::Stream(index) => {
                let Some(choice) = self
                    .streams
                    .as_ref()
                    .and_then(|streams| match &streams.phase {
                        StreamsPhase::Loaded { streams, .. } => streams.get(index).cloned(),
                        _ => None,
                    })
                else {
                    return Vec::new();
                };
                let options = OpenOptions {
                    subtitles_enabled: self.preferences.subtitles_enabled,
                    subtitle_language: Some(
                        self.preferences
                            .subtitle_language
                            .as_ref()
                            .unwrap_or(&self.preferences.language)
                            .as_str()
                            .to_owned(),
                    ),
                    // Audio follows the interface language
                    // preference (dubbed track when the release
                    // carries one); decodability still outranks it
                    // in the player's selection.
                    audio_language: Some(self.preferences.language.as_str().to_owned()),
                    volume: self.preferences.volume.get(),
                    hardware: self.preferences.hardware_decoding,
                };
                self.muted = false;
                self.last_choice = Some((choice.clone(), options.clone()));
                self.playback = Some(PlaybackState {
                    title: choice.title.clone(),
                    snapshot: None,
                });
                self.screen = Screen::Playback;
                self.focus = Focus::Content(0);
                self.status = None;
                vec![Command::Playback(PlaybackCommand::Open { choice, options })]
            }
            RowKind::PlaybackAction(action) => match action {
                PlaybackAction::TogglePause => {
                    vec![Command::Playback(PlaybackCommand::TogglePause)]
                }
                PlaybackAction::SeekBack => vec![Command::Playback(PlaybackCommand::SeekBy {
                    delta: TimeDelta::from_secs(-10),
                })],
                PlaybackAction::SeekForward => vec![Command::Playback(PlaybackCommand::SeekBy {
                    delta: TimeDelta::from_secs(10),
                })],
                PlaybackAction::CycleSubtitle => {
                    vec![Command::Playback(PlaybackCommand::CycleSubtitle)]
                }
                PlaybackAction::CycleAudio => {
                    vec![Command::Playback(PlaybackCommand::CycleAudio)]
                }
                PlaybackAction::ToggleMute => self.toggle_mute(),
                PlaybackAction::Stop => self.leave_playback(),
            },
            RowKind::UrlField | RowKind::InstallButton => self.submit_install(),
            RowKind::Addon(index) => {
                if let Some(entry) = self.addons.get(index) {
                    self.status = Some(format!(
                        "{} - {}",
                        entry.reference.name().map_or("Addon", Title::as_str),
                        entry.reference.masked_url()
                    ));
                }
                Vec::new()
            }
            RowKind::Setting(setting) => self.apply_setting(setting),
            RowKind::LinkButton => {
                if matches!(self.login, LoginPhase::WaitingLink { .. }) {
                    self.back()
                } else {
                    self.login = LoginPhase::WaitingLink {
                        code: None,
                        link: None,
                    };
                    self.status = None;
                    self.focus = Focus::Content(0);
                    vec![Command::StartLinkLogin]
                }
            }
            RowKind::EmailField => {
                // Advance to the password field (next row).
                if let Focus::Content(index) = self.focus {
                    self.focus = Focus::Content(index + 1);
                    self.clamp_focus();
                }
                Vec::new()
            }
            RowKind::PasswordField | RowKind::LoginButton => self.submit_password_login(),
            RowKind::FfmpegDownload => {
                if matches!(self.ffmpeg_offer, FfmpegOffer::Needed { .. }) {
                    self.ffmpeg_offer = FfmpegOffer::Downloading { pct: 0 };
                    vec![Command::DownloadFfmpeg]
                } else {
                    Vec::new()
                }
            }
            RowKind::LogoutButton => {
                self.status = Some(self.strings().signing_out.to_owned());
                vec![Command::Logout]
            }
        }
    }

    fn submit_install(&mut self) -> Vec<Command> {
        if self.installing {
            self.status = Some(self.strings().install_in_progress.to_owned());
            return Vec::new();
        }
        let typed = self.url_field.text().trim();
        if typed.is_empty() {
            self.status = Some(self.strings().paste_or_type_url_first.to_owned());
            return Vec::new();
        }
        let reference = match AddonRef::new(typed) {
            Ok(reference) => reference,
            Err(error) => {
                self.status = Some(fill(
                    self.strings().invalid_addon_url,
                    &[("error", &error.to_string())],
                ));
                return Vec::new();
            }
        };
        if self
            .addons
            .iter()
            .any(|entry| entry.reference.expose_url() == reference.expose_url())
        {
            self.status = Some(fill(
                self.strings().already_installed,
                &[("url", &reference.masked_url())],
            ));
            return Vec::new();
        }
        self.installing = true;
        self.status = Some(fill(
            self.strings().installing_url,
            &[("url", &reference.masked_url())],
        ));
        vec![Command::InstallAddon { reference }]
    }

    fn submit_password_login(&mut self) -> Vec<Command> {
        let email = self.email_field.text().trim().to_owned();
        let valid_email = email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !email.chars().any(char::is_whitespace)
        });
        if !valid_email || self.password_field.is_empty() {
            let strings = self.strings();
            self.status = Some(if self.password_field.is_empty() {
                strings.enter_email_password.to_owned()
            } else {
                strings.invalid_email.to_owned()
            });
            return Vec::new();
        }
        let password = Password::new(self.password_field.take());
        self.login = LoginPhase::SigningIn;
        self.status = None;
        self.focus = Focus::Content(0);
        vec![Command::LoginPassword { email, password }]
    }

    fn apply_setting(&mut self, setting: Setting) -> Vec<Command> {
        let prefs = &mut self.preferences;
        match setting {
            Setting::Language => {
                let next = Locale::from_language_code(&prefs.language).next();
                prefs.language =
                    LanguageCode::parse(next.code()).expect("static locale tag parses");
            }
            Setting::Theme => {
                prefs.theme = match prefs.theme {
                    Theme::System => Theme::Light,
                    Theme::Light => Theme::Dark,
                    _ => Theme::System,
                }
            }
            Setting::Subtitles => prefs.subtitles_enabled = !prefs.subtitles_enabled,
            Setting::Autoplay => prefs.autoplay_next = !prefs.autoplay_next,
            Setting::HardwareDecoding => {
                prefs.hardware_decoding = match prefs.hardware_decoding {
                    HardwareDecoding::Auto => HardwareDecoding::On,
                    HardwareDecoding::On => HardwareDecoding::Off,
                    _ => HardwareDecoding::Auto,
                }
            }
            Setting::Telemetry => prefs.telemetry_enabled = !prefs.telemetry_enabled,
        }
        vec![Command::SavePreferences(self.preferences.clone())]
    }

    /// Apply one worker event; returns follow-up commands (currently
    /// none — the worker owns multi-step flows like link polling).
    pub fn handle_event(&mut self, event: Event) -> Vec<Command> {
        match event {
            Event::PreferencesLoaded(Some(preferences)) => {
                self.preferences = preferences;
            }
            Event::PreferencesLoaded(None) | Event::PreferencesSaved => {}
            Event::AddonInstalled {
                reference,
                manifest_id,
                catalogs,
                note,
            } => {
                self.installing = false;
                self.url_field.clear();
                let name = reference
                    .name()
                    .map_or_else(|| manifest_id.clone(), |t| t.as_str().to_owned());
                self.upsert_addon(AddonEntry {
                    reference,
                    manifest_id: Some(manifest_id),
                    source: AddonSource::Local,
                });
                let installed = fill(
                    self.strings().installed,
                    &[("name", &name), ("catalogs", &catalogs.to_string())],
                );
                self.status = Some(match note {
                    Some(note) => format!("{installed}. {note}"),
                    None => installed,
                });
            }
            Event::AddonInstallFailed {
                masked_url,
                message,
            } => {
                self.installing = false;
                self.status = Some(fill(
                    self.strings().install_failed,
                    &[("url", &masked_url), ("message", &message)],
                ));
            }
            Event::LinkCode { code, link } => {
                if matches!(self.login, LoginPhase::WaitingLink { .. }) {
                    self.login = LoginPhase::WaitingLink {
                        code: Some(code),
                        link: Some(link),
                    };
                }
            }
            Event::SignedIn {
                email,
                addons,
                library,
                note,
            } => {
                self.login = LoginPhase::SignedIn {
                    email: email.clone(),
                };
                self.account_library = library;
                // Account pull replaces account-sourced entries; local
                // installs survive, and an account copy of a local URL
                // upgrades its provenance instead of duplicating it.
                self.addons
                    .retain(|entry| entry.source == AddonSource::Local);
                for descriptor in &addons {
                    if let Some(entry) = entry_from_descriptor(descriptor) {
                        self.upsert_addon(entry);
                    }
                }
                let strings = self.strings();
                self.status = Some(match (email, note) {
                    (Some(email), Some(note)) => {
                        format!(
                            "{}. {note}",
                            fill(strings.signed_in_as, &[("email", &email)])
                        )
                    }
                    (Some(email), None) => fill(strings.signed_in_as, &[("email", &email)]),
                    (None, Some(note)) => format!("{}. {note}", strings.signed_in),
                    (None, None) => strings.signed_in.to_owned(),
                });
                if self.screen == Screen::Login {
                    self.screen = Screen::Home;
                    self.focus = Focus::Nav(Screen::Home.index());
                }
            }
            Event::SessionAbsent => {}
            Event::LoginFailed { message } => {
                self.login = LoginPhase::SignedOut;
                self.status = Some(fill(
                    self.strings().sign_in_failed,
                    &[("message", &message)],
                ));
            }
            Event::SignedOut => {
                self.login = LoginPhase::SignedOut;
                self.account_library.clear();
                self.addons
                    .retain(|entry| entry.source == AddonSource::Local);
                self.status = Some(self.strings().signed_out.to_owned());
            }
            Event::Failed { message } => {
                self.status = Some(message);
            }
            Event::DetailLoaded { work_id, detail } => {
                if let Some(state) = &mut self.streams
                    && state.work_id == work_id
                {
                    state.title = detail.title.clone();
                    state.detail = Some(detail);
                }
            }
            Event::StreamsLoaded {
                work_id,
                mut streams,
                notes,
            } => {
                crate::playback::sort_choices(&mut streams);
                if let Some(state) = &mut self.streams
                    && state.work_id == work_id
                {
                    state.phase = StreamsPhase::Loaded { streams, notes };
                    if self.screen == Screen::Streams {
                        self.focus = Focus::Content(0);
                    }
                }
            }
            Event::StreamsFailed { work_id, message } => {
                if let Some(state) = &mut self.streams
                    && state.work_id == work_id
                {
                    state.phase = StreamsPhase::Failed(message);
                }
            }
            Event::PlaybackSnapshot(snapshot) => {
                if let Some(playback) = &mut self.playback {
                    playback.snapshot = Some(*snapshot);
                }
            }
            Event::PlaybackEnded { title } => {
                if self.screen == Screen::Playback {
                    self.status = Some(fill(self.strings().finished, &[("title", &title)]));
                    // Engine already closed the session; no Stop needed.
                    self.playback = None;
                    if self.streams.is_some() {
                        self.screen = Screen::Streams;
                        self.focus = Focus::Content(0);
                    } else {
                        self.screen = self.return_screen;
                        self.focus = Focus::Nav(self.return_screen.index());
                    }
                }
            }
            Event::PlaybackFailed { message } => {
                self.status = Some(message);
                if self.screen == Screen::Playback {
                    self.playback = None;
                    if self.streams.is_some() {
                        self.screen = Screen::Streams;
                        // The download row is first when FFmpeg is
                        // the blocker; focus lands on the remedy.
                        self.focus = Focus::Content(0);
                    } else {
                        self.screen = self.return_screen;
                        self.focus = Focus::Nav(self.return_screen.index());
                    }
                }
            }
            Event::FfmpegChecked {
                ready,
                download_bytes,
            } => {
                self.ffmpeg_offer = if ready {
                    FfmpegOffer::Ready
                } else {
                    FfmpegOffer::Needed { download_bytes }
                };
            }
            Event::FfmpegProgress { pct } => {
                if matches!(self.ffmpeg_offer, FfmpegOffer::Downloading { .. }) {
                    self.ffmpeg_offer = FfmpegOffer::Downloading { pct };
                    self.status = Some(fill(
                        self.strings().ffmpeg_downloading,
                        &[("pct", &pct.to_string())],
                    ));
                }
            }
            Event::FfmpegDownloaded => {
                self.ffmpeg_offer = FfmpegOffer::Ready;
                self.status = Some(self.strings().ffmpeg_ready.to_owned());
                // Reopen the stream the user already picked: the
                // download was the only thing between them and it.
                if self.screen == Screen::Streams
                    && let Some((choice, options)) = self.last_choice.clone()
                {
                    self.playback = Some(PlaybackState {
                        title: choice.title.clone(),
                        snapshot: None,
                    });
                    self.screen = Screen::Playback;
                    self.focus = Focus::Content(0);
                    return vec![Command::Playback(PlaybackCommand::Open { choice, options })];
                }
            }
            Event::FfmpegDownloadFailed { message } => {
                self.ffmpeg_offer = FfmpegOffer::Needed {
                    download_bytes: crate::ffmpeg_provision::pinned_manifest()
                        .map(|manifest| manifest.archive_bytes),
                };
                self.status = Some(fill(
                    self.strings().ffmpeg_download_failed,
                    &[("message", &message)],
                ));
            }
        }
        self.clamp_focus();
        Vec::new()
    }

    fn upsert_addon(&mut self, entry: AddonEntry) {
        match self
            .addons
            .iter_mut()
            .find(|existing| existing.reference.expose_url() == entry.reference.expose_url())
        {
            Some(existing) => *existing = entry,
            None => self.addons.push(entry),
        }
    }
}

/// `m:ss` / `h:mm:ss` clock for HUD rows.
fn fmt_clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (h, m, sec) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

/// Account descriptor -> list entry. Descriptors whose transport URL is
/// not a valid http(s) URL are skipped rather than rendered raw: the
/// URL may carry a configuration secret and only the masked core
/// reference is safe to show.
fn entry_from_descriptor(descriptor: &Descriptor) -> Option<AddonEntry> {
    let url = descriptor.transport_url()?;
    let name = descriptor
        .manifest_name()
        .and_then(|name| Title::new(name).ok());
    Some(AddonEntry {
        reference: AddonRef::new(url).ok()?.with_name(name),
        manifest_id: descriptor.manifest_id().map(str::to_owned),
        source: AddonSource::Account,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use telaneutra_core::{LibraryItem, MediaType, Progress, Timestamp, WorkId};

    fn goto(app: &mut App, screen: Screen) {
        // Nav focus, then walk deterministically to the screen.
        app.handle_input(Input::Left);
        let target = screen.index();
        loop {
            let Focus::Nav(index) = app.focus() else {
                panic!("expected nav focus")
            };
            if index == target {
                break;
            }
            app.handle_input(if index < target {
                Input::Down
            } else {
                Input::Up
            });
        }
        assert_eq!(app.screen(), screen);
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.handle_input(Input::Text(ch));
        }
    }

    #[test]
    fn nav_moves_switch_screen_and_clamp_without_wrap() {
        let mut app = App::new();
        assert_eq!(app.screen(), Screen::Home);
        assert_eq!(app.focus(), Focus::Nav(0));
        app.handle_input(Input::Up);
        assert_eq!(app.focus(), Focus::Nav(0), "clamps at top, no wrap");
        for screen in [
            Screen::Library,
            Screen::Addons,
            Screen::Settings,
            Screen::Login,
        ] {
            app.handle_input(Input::Down);
            assert_eq!(app.screen(), screen);
        }
        app.handle_input(Input::Down);
        assert_eq!(app.screen(), Screen::Login, "clamps at bottom");
        assert_eq!(app.focus(), Focus::Nav(4));
    }

    #[test]
    fn right_enters_content_left_and_back_return_to_nav() {
        let mut app = App::new();
        app.handle_input(Input::Right);
        assert_eq!(app.focus(), Focus::Content(0));
        app.handle_input(Input::Down);
        assert_eq!(app.focus(), Focus::Content(0), "one empty-state row");
        app.handle_input(Input::Left);
        assert_eq!(app.focus(), Focus::Nav(0));
        app.handle_input(Input::Confirm);
        assert_eq!(app.focus(), Focus::Content(0), "confirm in nav enters");
        app.handle_input(Input::Back);
        assert_eq!(app.focus(), Focus::Nav(0));
    }

    #[test]
    fn install_by_typed_url_emits_command_then_event_adds_addon() {
        let mut app = App::new();
        goto(&mut app, Screen::Addons);
        app.handle_input(Input::Right);
        assert!(app.is_editing());
        type_text(&mut app, "https://addons.example.com/SECRET/manifest.json");
        let commands = app.handle_input(Input::Confirm);
        assert!(app.installing());
        let [Command::InstallAddon { reference }] = commands.as_slice() else {
            panic!("expected InstallAddon, got {commands:?}");
        };
        assert_eq!(
            reference.expose_url(),
            "https://addons.example.com/SECRET/manifest.json"
        );
        assert!(!format!("{reference:?}").contains("SECRET"));
        // Second submit while in flight is refused without a command.
        assert!(app.handle_input(Input::Confirm).is_empty());

        let reference = reference
            .clone()
            .with_name(Some(Title::new("Example").unwrap()));
        app.handle_event(Event::AddonInstalled {
            reference,
            manifest_id: "org.example".to_owned(),
            catalogs: 2,
            note: None,
        });
        assert!(!app.installing());
        assert_eq!(app.addons().len(), 1);
        assert_eq!(app.addons()[0].source, AddonSource::Local);
        let rows = app.content_rows();
        assert_eq!(rows[2].label, "Example");
        assert!(!rows[2].detail.contains("SECRET"), "{}", rows[2].detail);
        assert!(app.status().unwrap().contains("Installed Example"));
    }

    #[test]
    fn invalid_and_duplicate_urls_emit_no_command() {
        let mut app = App::new();
        goto(&mut app, Screen::Addons);
        app.handle_input(Input::Right);
        type_text(&mut app, "not a url");
        assert!(app.handle_input(Input::Confirm).is_empty());
        assert!(!app.installing());
        assert!(app.status().unwrap().contains("Invalid addon URL"));

        app.handle_event(Event::AddonInstalled {
            reference: AddonRef::new("https://a.example/manifest.json").unwrap(),
            manifest_id: "org.a".to_owned(),
            catalogs: 0,
            note: None,
        });
        // Field was cleared by the install; retyping the same URL is a
        // duplicate, refused in state before any network command.
        type_text(&mut app, "https://a.example/manifest.json");
        assert!(app.handle_input(Input::Confirm).is_empty());
        assert!(app.status().unwrap().contains("Already installed"));
        assert_eq!(app.addons().len(), 1);
    }

    #[test]
    fn install_failure_keeps_typed_url_and_clears_busy() {
        let mut app = App::new();
        goto(&mut app, Screen::Addons);
        app.handle_input(Input::Right);
        type_text(&mut app, "https://down.example/manifest.json");
        assert_eq!(app.handle_input(Input::Confirm).len(), 1);
        app.handle_event(Event::AddonInstallFailed {
            masked_url: "https://down.example/…/manifest.json".to_owned(),
            message: "timeout".to_owned(),
        });
        assert!(!app.installing());
        assert_eq!(
            app.content_rows()[0].label,
            "https://down.example/manifest.json"
        );
        assert!(app.status().unwrap().contains("Install failed"));
    }

    fn descriptor(url: &str, id: &str, name: &str) -> Descriptor {
        Descriptor::from_raw(serde_json::json!({
            "transportUrl": url,
            "manifest": {"id": id, "name": name},
            "flags": {"official": false, "protected": false}
        }))
        .unwrap()
    }

    fn account_item(id: &str, name: &str, offset_ms: i64, duration_ms: i64) -> AccountItem {
        AccountItem::from_raw(serde_json::json!({
            "_id": id,
            "name": name,
            "type": "movie",
            "state": {"timeOffset": offset_ms, "duration": duration_ms},
            "_mtime": "2026-12-26T00:00:00.000Z"
        }))
        .unwrap()
    }

    #[test]
    fn signed_in_merges_account_addons_and_library_without_duplicates() {
        let mut app = App::new();
        // Pre-existing local install of the same URL the account has.
        app.handle_event(Event::AddonInstalled {
            reference: AddonRef::new("https://a.example/manifest.json").unwrap(),
            manifest_id: "org.a".to_owned(),
            catalogs: 1,
            note: None,
        });
        goto(&mut app, Screen::Login);
        app.handle_event(Event::SignedIn {
            email: Some("user@example.com".to_owned()),
            addons: vec![
                descriptor("https://a.example/manifest.json", "org.a", "A"),
                descriptor("https://b.example/SECRET/manifest.json", "org.b", "B"),
            ],
            library: vec![account_item("tt1", "Film", 600_000, 3_600_000)],
            note: None,
        });
        assert_eq!(app.screen(), Screen::Home, "login lands on Home");
        assert_eq!(app.addons().len(), 2, "local copy upgraded, not duplicated");
        assert!(
            app.addons()
                .iter()
                .all(|a| a.source == AddonSource::Account)
        );
        let home = app.content_rows();
        assert_eq!(home[0].label, "Film");
        assert!(home[0].detail.contains("16% watched"), "{}", home[0].detail);

        // Logout drops account data, keeps nothing account-sourced.
        app.handle_event(Event::SignedOut);
        assert!(app.addons().is_empty());
        assert!(app.account_library().is_empty());
        assert_eq!(app.login_phase(), &LoginPhase::SignedOut);
    }

    #[test]
    fn link_login_flow_and_cancel() {
        let mut app = App::new();
        goto(&mut app, Screen::Login);
        app.handle_input(Input::Right);
        let commands = app.handle_input(Input::Confirm);
        assert!(matches!(commands.as_slice(), [Command::StartLinkLogin]));
        assert!(matches!(
            app.login_phase(),
            LoginPhase::WaitingLink { code: None, .. }
        ));
        app.handle_event(Event::LinkCode {
            code: "ABCD".to_owned(),
            link: "https://link.example/ABCD".to_owned(),
        });
        assert_eq!(app.content_rows()[0].label, "Link code: ABCD");
        let commands = app.handle_input(Input::Back);
        assert!(matches!(commands.as_slice(), [Command::CancelLinkLogin]));
        assert_eq!(app.login_phase(), &LoginPhase::SignedOut);
        // A late LinkCode after cancel does not resurrect the wait.
        app.handle_event(Event::LinkCode {
            code: "LATE".to_owned(),
            link: String::new(),
        });
        assert_eq!(app.login_phase(), &LoginPhase::SignedOut);
    }

    #[test]
    fn password_login_clears_field_and_masks_row() {
        let mut app = App::new();
        goto(&mut app, Screen::Login);
        app.handle_input(Input::Right);
        app.handle_input(Input::Down); // email
        type_text(&mut app, "user@example.com");
        app.handle_input(Input::Confirm); // advance to password
        type_text(&mut app, "hunter2");
        assert_eq!(app.content_rows()[2].label, "*******");
        let commands = app.handle_input(Input::Confirm);
        let [Command::LoginPassword { email, password }] = commands.as_slice() else {
            panic!("expected LoginPassword, got {commands:?}");
        };
        assert_eq!(email, "user@example.com");
        assert!(!password.is_empty());
        assert!(!format!("{password:?}").contains("hunter2"));
        assert_eq!(app.login_phase(), &LoginPhase::SigningIn);
        app.handle_event(Event::LoginFailed {
            message: "invalid credentials".to_owned(),
        });
        assert_eq!(app.login_phase(), &LoginPhase::SignedOut);
        assert_eq!(
            app.content_rows()[2].label,
            "Password (Ctrl+V pastes)",
            "field stayed cleared"
        );
    }

    #[test]
    fn row_count_matches_content_rows_on_every_screen() {
        let mut app = App::new();
        for screen in Screen::ALL {
            goto(&mut app, screen);
            assert_eq!(app.row_count(), app.content_rows().len(), "{screen:?}");
        }
        // Overlay screens are not in ALL; playback chips are drawn
        // from content_rows but hit-tested from row_count, so a
        // mismatch offsets every button (7 drawn vs 5 hit).
        app.screen = Screen::Playback;
        assert_eq!(app.row_count(), PLAYBACK_ACTION_COUNT);
        assert_eq!(app.row_count(), app.content_rows().len());
        app.screen = Screen::Streams;
        assert_eq!(app.row_count(), app.content_rows().len());
    }

    #[test]
    fn settings_confirm_toggles_and_emits_save() {
        let mut app = App::new();
        goto(&mut app, Screen::Settings);
        app.handle_input(Input::Right);
        // English by default; language row cycles to Portuguese
        // and the whole screen follows immediately.
        assert_eq!(app.locale(), Locale::En);
        assert_eq!(app.content_rows()[0].label, "Language");
        assert_eq!(app.content_rows()[0].detail, "English");
        let commands = app.handle_input(Input::Confirm);
        let [Command::SavePreferences(prefs)] = commands.as_slice() else {
            panic!("expected SavePreferences, got {commands:?}");
        };
        assert_eq!(prefs.language.as_str(), "pt-BR");
        assert_eq!(app.locale(), Locale::Pt);
        assert_eq!(app.content_rows()[0].label, "Idioma");
        assert_eq!(app.content_rows()[0].detail, "Português");
        assert_eq!(Screen::Settings.label(app.locale()), "Configurações");
        // Back to English, then theme cycles system -> light.
        app.handle_input(Input::Confirm);
        assert_eq!(app.locale(), Locale::En);
        app.handle_input(Input::Down);
        let commands = app.handle_input(Input::Confirm);
        let [Command::SavePreferences(prefs)] = commands.as_slice() else {
            panic!("expected SavePreferences, got {commands:?}");
        };
        assert_eq!(prefs.theme, Theme::Light);
        assert_eq!(app.content_rows()[1].detail, "light");
        // Telemetry is the last row; clamp keeps focus there.
        for _ in 0..10 {
            app.handle_input(Input::Down);
        }
        assert_eq!(app.focus(), Focus::Content(5));
        app.handle_input(Input::Confirm);
        assert!(app.preferences().telemetry_enabled);
    }

    #[test]
    fn home_merges_core_continue_watching_and_clamps_focus_on_shrink() {
        let mut app = App::new();
        let mut library = Library::new();
        let mut item = LibraryItem::new(
            WorkId::new("tt9").unwrap(),
            MediaType::Movie,
            Title::new("Local Film").unwrap(),
            None,
            Timestamp::EPOCH,
        );
        item.record_progress(
            Progress::new(1800, std::num::NonZeroU64::new(3600), None),
            Timestamp::EPOCH,
        );
        library.upsert(item);
        app.set_library(library);
        let home = app.content_rows();
        assert_eq!(home.len(), 1);
        assert_eq!(home[0].label, "Local Film");
        assert!(home[0].detail.contains("50% watched"), "{}", home[0].detail);

        // Focus deep in Login rows, then sign-in shrinks the list:
        // focus must clamp, never dangle past the end.
        goto(&mut app, Screen::Login);
        app.handle_input(Input::Right);
        for _ in 0..3 {
            app.handle_input(Input::Down);
        }
        assert_eq!(app.focus(), Focus::Content(3));
        app.handle_event(Event::SignedIn {
            email: None,
            addons: Vec::new(),
            library: Vec::new(),
            note: None,
        });
        // SignedIn also navigates Home with nav focus.
        assert_eq!(app.focus(), Focus::Nav(0));
    }

    #[test]
    fn work_opens_streams_then_playback_controls_and_stop_returns() {
        use crate::playback::{ChoiceSource, StreamChoice};

        let mut app = App::new();
        let mut library = Library::new();
        library.upsert(LibraryItem::new(
            WorkId::new("tt9").unwrap(),
            MediaType::Movie,
            Title::new("Local Film").unwrap(),
            None,
            Timestamp::EPOCH,
        ));
        app.set_library(library);
        goto(&mut app, Screen::Library);
        app.handle_input(Input::Right);

        // No addon installed: confirming explains instead of querying.
        let commands = app.handle_input(Input::Confirm);
        assert!(commands.is_empty());
        assert!(app.status().unwrap().contains("Install an addon"));

        app.addons.push(AddonEntry {
            reference: AddonRef::new("https://addons.example.com/manifest.json").unwrap(),
            manifest_id: Some("org.example".to_owned()),
            source: AddonSource::Local,
        });
        let commands = app.handle_input(Input::Confirm);
        assert_eq!(app.screen(), Screen::Streams);
        let [
            Command::LoadStreams {
                work_id,
                media_type,
                addons,
            },
        ] = commands.as_slice()
        else {
            panic!("expected LoadStreams, got {commands:?}");
        };
        assert_eq!(work_id, "tt9");
        assert_eq!(media_type, "movie");
        assert_eq!(addons.len(), 1);
        assert!(app.content_rows()[0].label.contains("Loading streams"));

        // Stale result for another work is ignored.
        app.handle_event(Event::StreamsLoaded {
            work_id: "tt-other".to_owned(),
            streams: Vec::new(),
            notes: Vec::new(),
        });
        assert!(matches!(
            app.streams().unwrap().phase,
            StreamsPhase::Loading
        ));

        app.handle_event(Event::StreamsLoaded {
            work_id: "tt9".to_owned(),
            streams: vec![StreamChoice {
                title: "1080p".to_owned(),
                detail: "movie.mkv".to_owned(),
                meta: Default::default(),
                source: ChoiceSource::Torrent {
                    info_hash: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                    file_idx: None,
                    filename: None,
                    sources: Vec::new(),
                },
            }],
            notes: vec!["OtherAddon: timeout".to_owned()],
        });
        let rows = app.content_rows();
        assert_eq!(rows[0].label, "1080p");
        assert_eq!(rows[0].detail, "movie.mkv");
        assert_eq!(rows[1].label, "OtherAddon: timeout");

        let commands = app.handle_input(Input::Confirm);
        assert_eq!(app.screen(), Screen::Playback);
        assert!(matches!(
            commands.as_slice(),
            [Command::Playback(PlaybackCommand::Open { .. })]
        ));
        // Pause, seek back/forward, subtitles, audio, mute, stop.
        assert_eq!(app.content_rows().len(), 7);

        // Direct playback inputs map to engine commands.
        assert!(matches!(
            app.handle_input(Input::TogglePause).as_slice(),
            [Command::Playback(PlaybackCommand::TogglePause)]
        ));
        assert!(matches!(
            app.handle_input(Input::SeekForward).as_slice(),
            [Command::Playback(PlaybackCommand::SeekBy { .. })]
        ));
        assert!(matches!(
            app.handle_input(Input::CycleSubtitle).as_slice(),
            [Command::Playback(PlaybackCommand::CycleSubtitle)]
        ));
        assert!(matches!(
            app.handle_input(Input::CycleAudio).as_slice(),
            [Command::Playback(PlaybackCommand::CycleAudio)]
        ));
        assert!(matches!(
            app.handle_input(Input::ToggleMute).as_slice(),
            [Command::Playback(PlaybackCommand::SetVolume {
                muted: true,
                ..
            })]
        ));
        // Volume adjust unmutes, persists, and reaches the engine.
        let commands = app.handle_input(Input::VolumeDown);
        assert!(matches!(
            commands.as_slice(),
            [
                Command::Playback(PlaybackCommand::SetVolume { muted: false, .. }),
                Command::SavePreferences(_)
            ]
        ));
        assert!((app.preferences.volume.get() - 0.95).abs() < 0.001);

        // Stop returns to the stream list; Back returns to Library.
        let commands = app.handle_input(Input::StopPlayback);
        assert!(matches!(
            commands.as_slice(),
            [Command::Playback(PlaybackCommand::Stop)]
        ));
        assert_eq!(app.screen(), Screen::Streams);
        app.handle_input(Input::Back);
        assert_eq!(app.screen(), Screen::Library);
        assert_eq!(app.focus(), Focus::Nav(Screen::Library.index()));
    }
}
