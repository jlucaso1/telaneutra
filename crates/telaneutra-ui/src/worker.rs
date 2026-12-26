//! Worker thread: the only place network and disk happen. Receives
//! [`Command`]s from the UI thread over a channel, runs them against
//! telaneutra-addon / telaneutra-account, and sends [`Event`]s back. The UI thread
//! never blocks on IO; it drains events each frame and the worker calls
//! the wake closure after every event so a resting window redraws.
//!
//! Link sign-in polls on its own sub-thread (it blocks for minutes);
//! the main worker loop keeps answering commands meanwhile, and
//! [`Command::CancelLinkLogin`] flips the shared cancel flag.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use telaneutra_account::{
    AccountClient, AccountSession, AuthKey, ClientConfig as AccountConfig, FileStorage,
};
use telaneutra_core::{Preferences, Title};

use crate::app::{Command, Event, WorkDetail};
use crate::playback::choice_from_addon_stream;

/// Paths the worker owns. The shell resolves platform dirs; the worker
/// just uses what it is given.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Persisted account auth (0600 file via telaneutra-account).
    pub auth_path: PathBuf,
    /// Persisted preferences JSON.
    pub preferences_path: PathBuf,
}

/// Messages the worker loop blocks on: shell commands (forwarded)
/// plus the link-login thread's completion notice, so the loop
/// never polls for a login resolving.
enum WorkerMessage {
    Command(Command),
    LinkResolved,
}

/// Shared slot for the internal sender. The forwarder clears it
/// when the shell drops its command sender, which closes the
/// internal channel and ends the worker; link threads only clone
/// the sender out at notice time, so they cannot keep it open.
type NotifySlot = Arc<Mutex<Option<Sender<WorkerMessage>>>>;

/// Spawn the worker. `wake` runs on the worker thread after each event
/// is queued (the shell passes risco's `RedrawHandle::request_redraw`).
/// Dropping the command sender ends the worker.
pub fn spawn(
    config: WorkerConfig,
    wake: impl Fn() + Send + Sync + 'static,
) -> (Sender<Command>, Receiver<Event>) {
    let (command_tx, command_rx) = channel::<Command>();
    let (internal_tx, internal_rx) = channel::<WorkerMessage>();
    let (event_tx, event_rx) = channel::<Event>();
    let notify: NotifySlot = Arc::new(Mutex::new(Some(internal_tx)));
    let forward_notify = Arc::clone(&notify);
    std::thread::Builder::new()
        .name("telaneutra-worker-forward".to_owned())
        .spawn(move || {
            while let Ok(command) = command_rx.recv() {
                let sender = forward_notify
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .clone();
                match sender {
                    Some(sender) => {
                        if sender.send(WorkerMessage::Command(command)).is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            // Shell gone: close the internal channel so the worker
            // exits instead of blocking on a sender we retain.
            *forward_notify.lock().unwrap_or_else(|err| err.into_inner()) = None;
        })
        .expect("spawn worker forwarder thread");
    std::thread::Builder::new()
        .name("telaneutra-worker".to_owned())
        .spawn(move || run(config, internal_rx, notify, event_tx, wake))
        .expect("spawn worker thread");
    (command_tx, event_rx)
}

struct PendingLink {
    result: Receiver<Result<AuthKey, String>>,
    cancel: Arc<AtomicBool>,
}

fn run(
    config: WorkerConfig,
    commands: Receiver<WorkerMessage>,
    notify: NotifySlot,
    events: Sender<Event>,
    wake: impl Fn() + Send + Sync + 'static,
) {
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
    let emit = |event: Event| {
        if events.send(event).is_ok() {
            wake();
        }
    };
    let mut session = AccountSession::new(
        AccountClient::new(AccountConfig::default()),
        Arc::new(FileStorage::new(config.auth_path.clone())),
    );
    let mut pending_link: Option<PendingLink> = None;

    loop {
        // Block until a command or the link thread's completion
        // notice: zero wakeups while idle or while a link login
        // polls on its sub-thread (was 10/s for up to 10 minutes).
        let command = match commands.recv() {
            Ok(WorkerMessage::Command(command)) => command,
            Ok(WorkerMessage::LinkResolved) => {
                if let Some(pending) = &pending_link {
                    match pending.result.try_recv() {
                        Ok(Ok(auth_key)) => {
                            pending_link = None;
                            match session.login_link(auth_key) {
                                Ok(outcome) => emit(signed_in_event(
                                    &session,
                                    outcome
                                        .pull_error
                                        .map(|e| format!("first pull failed: {e}")),
                                )),
                                Err(error) => emit(Event::LoginFailed {
                                    message: error.to_string(),
                                }),
                            }
                        }
                        Ok(Err(message)) => {
                            pending_link = None;
                            emit(Event::LoginFailed { message });
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            pending_link = None;
                            emit(Event::LoginFailed {
                                message: "link login thread ended".to_owned(),
                            });
                        }
                        // A stale notice from a cancelled login;
                        // the current one has not resolved yet.
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    }
                }
                continue;
            }
            Err(_) => break,
        };
        match command {
            Command::RestoreSession => match session.restore() {
                Ok(Some(outcome)) => emit(signed_in_event(
                    &session,
                    outcome
                        .pull_error
                        .map(|e| format!("first pull failed: {e}")),
                )),
                Ok(None) => emit(Event::SessionAbsent),
                Err(error) => emit(Event::Failed {
                    message: format!("Session restore failed: {error}"),
                }),
            },
            Command::LoadPreferences => {
                emit(Event::PreferencesLoaded(load_preferences(
                    &config.preferences_path,
                )));
            }
            Command::InstallAddon { reference } => {
                emit(install_addon(reference, session.is_signed_in()));
            }
            Command::StartLinkLogin => {
                if let Some(pending) = pending_link.take() {
                    pending.cancel.store(true, Ordering::Relaxed);
                }
                pending_link = Some(start_link_login(
                    events.clone(),
                    Arc::clone(&wake),
                    Arc::clone(&notify),
                ));
            }
            Command::CancelLinkLogin => {
                if let Some(pending) = pending_link.take() {
                    pending.cancel.store(true, Ordering::Relaxed);
                }
            }
            Command::LoginPassword { email, password } => {
                match session.login_password(&email, password) {
                    Ok(outcome) => emit(signed_in_event(
                        &session,
                        outcome
                            .pull_error
                            .map(|e| format!("first pull failed: {e}")),
                    )),
                    Err(error) => emit(Event::LoginFailed {
                        message: error.to_string(),
                    }),
                }
            }
            Command::Logout => {
                let _ = session.logout();
                emit(Event::SignedOut);
            }
            Command::LoadStreams {
                work_id,
                media_type,
                addons,
            } => {
                // Streams first: the list must not wait on meta.
                // Detail fills the header in a second event.
                emit(load_streams(&work_id, &media_type, &addons));
                if let Some(detail) = load_detail(&media_type, &work_id, &addons) {
                    emit(Event::DetailLoaded {
                        work_id: work_id.clone(),
                        detail,
                    });
                }
            }
            Command::SetClipboard(_) => {
                // Routed to the shell clipboard; reaching the
                // worker is a shell bug, reported not swallowed.
                emit(Event::Failed {
                    message: "clipboard command reached the worker".to_owned(),
                });
            }
            Command::Playback(_) => {
                // Routed to the playback engine by the shell; reaching
                // the worker is a shell bug, reported not swallowed.
                emit(Event::Failed {
                    message: "playback command reached the worker".to_owned(),
                });
            }
            Command::CheckFfmpeg => {
                let (ready, download_bytes) = match telaneutra_decode::availability() {
                    telaneutra_decode::Availability::Ready { .. } => (true, None),
                    _ => (
                        false,
                        crate::ffmpeg_provision::pinned_manifest()
                            .map(|manifest| manifest.archive_bytes),
                    ),
                };
                emit(Event::FfmpegChecked {
                    ready,
                    download_bytes,
                });
            }
            Command::DownloadFfmpeg => {
                // Progress events only on whole-percent change:
                // the download is tens of MiB and the UI redraws
                // per event.
                let mut last_pct: Option<u8> = None;
                let result =
                    crate::ffmpeg_provision::download_pinned_ffmpeg(&mut |downloaded, total| {
                        let pct = downloaded
                            .saturating_mul(100)
                            .checked_div(total)
                            .unwrap_or(0)
                            .min(100) as u8;
                        if last_pct != Some(pct) {
                            last_pct = Some(pct);
                            emit(Event::FfmpegProgress { pct });
                        }
                    });
                match result {
                    Ok(_) => emit(Event::FfmpegDownloaded),
                    Err(message) => emit(Event::FfmpegDownloadFailed { message }),
                }
            }
            Command::SavePreferences(preferences) => {
                match save_preferences(&config.preferences_path, &preferences) {
                    Ok(()) => emit(Event::PreferencesSaved),
                    Err(message) => emit(Event::Failed { message }),
                }
            }
        }
    }
    if let Some(pending) = pending_link {
        pending.cancel.store(true, Ordering::Relaxed);
    }
}

/// Query every installed addon for streams for one work, in list
/// order. Sequential on purpose: addon counts are small, the worker
/// already serializes account work, and parallel fan-out would need
/// its own budget/cancellation story. Per-addon failures become
/// notes (masked URLs only); the event fails outright only when no
/// addon could even be constructed.
fn load_streams(work_id: &str, media_type: &str, addons: &[telaneutra_core::AddonRef]) -> Event {
    /// Bound the list: a hostile addon must not flood the UI state.
    const MAX_STREAMS: usize = 200;
    let mut streams = Vec::new();
    let mut notes = Vec::new();
    let mut queried = 0usize;
    for reference in addons {
        let name = reference
            .name()
            .map_or_else(|| reference.masked_url(), |t| t.as_str().to_owned());
        let client = match telaneutra_addon::AddonClient::new(
            reference.expose_url(),
            telaneutra_addon::ClientConfig::default(),
        ) {
            Ok(client) => client,
            Err(error) => {
                notes.push(format!("{name}: {error}"));
                continue;
            }
        };
        queried += 1;
        match client.streams(media_type, work_id) {
            Ok(response) => {
                let mut skipped = 0usize;
                for stream in &response.streams {
                    match choice_from_addon_stream(stream, &name) {
                        Some(choice) => {
                            if streams.len() < MAX_STREAMS {
                                streams.push(choice);
                            }
                        }
                        None => skipped += 1,
                    }
                }
                if skipped > 0 {
                    notes.push(format!("{name}: {skipped} stream(s) not playable inline"));
                }
            }
            Err(error) => notes.push(format!("{name}: {error}")),
        }
    }
    if queried == 0 {
        return Event::StreamsFailed {
            work_id: work_id.to_owned(),
            message: notes
                .first()
                .cloned()
                .unwrap_or_else(|| "no addons installed".to_owned()),
        };
    }
    Event::StreamsLoaded {
        work_id: work_id.to_owned(),
        streams,
        notes,
    }
}

/// Detail header from the richest addon meta answer. Addons that
/// do not serve meta for this work simply do not contribute; no
/// detail is a normal state (header falls back to the title).
fn load_detail(
    media_type: &str,
    work_id: &str,
    addons: &[telaneutra_core::AddonRef],
) -> Option<WorkDetail> {
    let mut best: Option<(usize, WorkDetail)> = None;
    for reference in addons {
        let Ok(client) = telaneutra_addon::AddonClient::new(
            reference.expose_url(),
            telaneutra_addon::ClientConfig::default(),
        ) else {
            continue;
        };
        let Ok(response) = client.meta(media_type, work_id) else {
            continue;
        };
        let Some(meta) = response.meta else { continue };
        let detail = detail_from_meta(meta);
        let score = usize::from(detail.background.is_some()) * 4
            + usize::from(detail.summary.is_some()) * 3
            + usize::from(detail.logo.is_some()) * 2
            + detail.genres.len().min(4)
            + detail.cast.len().min(4)
            + usize::from(detail.runtime.is_some())
            + usize::from(detail.rating.is_some());
        if best.as_ref().is_none_or(|(current, _)| score > *current) {
            best = Some((score, detail));
        }
    }
    best.map(|(_, detail)| detail)
}

/// Addon meta -> detail header. Text is cleaned to single lines
/// and bounded: a hostile addon must not flood UI state.
fn detail_from_meta(meta: telaneutra_addon::Meta) -> WorkDetail {
    let clean = |text: Option<String>| {
        text.map(|value| crate::stream_meta::clean_line(&value))
            .filter(|value| !value.is_empty())
    };
    let list = |items: Vec<String>, cap: usize| {
        items
            .into_iter()
            .map(|item| crate::stream_meta::clean_line(&item))
            .filter(|item| !item.is_empty())
            .take(cap)
            .collect()
    };
    WorkDetail {
        title: crate::stream_meta::clean_line(&meta.name),
        release_info: clean(meta.release_info).or_else(|| meta.year.map(|year| year.to_string())),
        runtime: clean(meta.runtime),
        rating: meta
            .imdb_rating
            .filter(|rating| rating.is_finite() && *rating > 0.),
        genres: list(meta.genres, 6),
        cast: list(meta.cast, 8),
        director: list(meta.director, 4),
        summary: clean(meta.description).map(|text| text.chars().take(600).collect()),
        background: clean(meta.background),
        logo: clean(meta.logo),
        poster: clean(meta.poster),
    }
}

/// Snapshot the session into a [`Event::SignedIn`]. Addons/library are
/// cloned verbatim from the pull; state merges them with local data.
fn signed_in_event(session: &AccountSession, note: Option<String>) -> Event {
    Event::SignedIn {
        email: session
            .user()
            .and_then(|user| user.email())
            .map(str::to_owned),
        addons: session
            .addons()
            .map(|collection| collection.addons.clone())
            .unwrap_or_default(),
        library: session.library().to_vec(),
        note,
    }
}

/// Fetch + validate the manifest through telaneutra-addon (SSRF guard,
/// deadline, size cap, masked errors). The install is local: pushing
/// the descriptor to the account needs the raw manifest JSON, which
/// telaneutra-addon does not expose yet, and re-serializing the parsed
/// manifest would corrupt its shape for other clients — so when signed
/// in we say so instead of faking a sync.
fn install_addon(reference: telaneutra_core::AddonRef, signed_in: bool) -> Event {
    let masked_url = reference.masked_url();
    let failed = |message: String| Event::AddonInstallFailed {
        masked_url: masked_url.clone(),
        message,
    };
    let client = match telaneutra_addon::AddonClient::new(
        reference.expose_url(),
        telaneutra_addon::ClientConfig::default(),
    ) {
        Ok(client) => client,
        Err(error) => return failed(error.to_string()),
    };
    match client.fetch_manifest() {
        Ok(manifest) => Event::AddonInstalled {
            reference: reference.with_name(Title::new(&manifest.name).ok()),
            manifest_id: manifest.id,
            catalogs: manifest.catalogs.len(),
            note: signed_in.then(|| {
                "Account sync pending: telaneutra-addon does not expose the raw manifest yet"
                    .to_owned()
            }),
        },
        Err(error) => failed(error.to_string()),
    }
}

/// Link poll sub-thread: create the code, report it, then poll with a
/// deadline. Uses its own stateless client; the auth key returns to
/// the main worker, which owns the session.
fn start_link_login(
    events: Sender<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
    notify: NotifySlot,
) -> PendingLink {
    let (result_tx, result_rx) = channel::<Result<AuthKey, String>>();
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = Arc::clone(&cancel);
    std::thread::Builder::new()
        .name("telaneutra-link-login".to_owned())
        .spawn(move || {
            let client = AccountClient::new(AccountConfig::default());
            let outcome = (|| -> Result<AuthKey, String> {
                let code = client.link_create().map_err(|e| e.to_string())?;
                if events
                    .send(Event::LinkCode {
                        code: code.code().to_owned(),
                        link: code.link().to_owned(),
                    })
                    .is_ok()
                {
                    wake();
                }
                client
                    .link_wait(
                        code.code(),
                        Duration::from_secs(3),
                        Duration::from_secs(600),
                        &|| thread_cancel.load(Ordering::Relaxed),
                        &std::thread::sleep,
                    )
                    .map_err(|e| e.to_string())
            })();
            let _ = result_tx.send(outcome);
            let sender = notify.lock().unwrap_or_else(|err| err.into_inner()).clone();
            if let Some(sender) = sender {
                let _ = sender.send(WorkerMessage::LinkResolved);
            }
        })
        .expect("spawn link login thread");
    PendingLink {
        result: result_rx,
        cancel,
    }
}

fn load_preferences(path: &PathBuf) -> Option<Preferences> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_preferences(path: &PathBuf, preferences: &Preferences) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Preferences save failed: {e}"))?;
    }
    let text = serde_json::to_string_pretty(preferences)
        .map_err(|e| format!("Preferences save failed: {e}"))?;
    std::fs::write(path, text).map_err(|e| format!("Preferences save failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use telaneutra_core::AddonRef;

    fn temp_config(tag: &str) -> WorkerConfig {
        let dir =
            std::env::temp_dir().join(format!("telaneutra-ui-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        WorkerConfig {
            auth_path: dir.join("auth.json"),
            preferences_path: dir.join("preferences.json"),
        }
    }

    #[test]
    fn preferences_roundtrip_through_worker_channel() {
        let config = temp_config("prefs");
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let (commands, events) = spawn(config.clone(), move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        commands.send(Command::LoadPreferences).unwrap();
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, Event::PreferencesLoaded(None)));

        let prefs = Preferences {
            telemetry_enabled: true,
            ..Preferences::default()
        };
        commands.send(Command::SavePreferences(prefs)).unwrap();
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, Event::PreferencesSaved));

        commands.send(Command::LoadPreferences).unwrap();
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        let Event::PreferencesLoaded(Some(loaded)) = event else {
            panic!("expected loaded preferences, got {event:?}");
        };
        assert!(loaded.telemetry_enabled);
        // Wake runs after the send, so it can lag the receive by a tick.
        for _ in 0..100 {
            if wakes.load(Ordering::Relaxed) >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(wakes.load(Ordering::Relaxed) >= 3, "wake per event");
        drop(commands);
        let _ = std::fs::remove_dir_all(config.preferences_path.parent().unwrap());
    }

    #[test]
    fn restore_without_stored_session_reports_absent() {
        let config = temp_config("restore");
        let (commands, events) = spawn(config, || {});
        commands.send(Command::RestoreSession).unwrap();
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, Event::SessionAbsent), "{event:?}");
    }

    #[test]
    fn install_of_loopback_url_is_refused_before_network() {
        // SSRF strict policy blocks loopback; no request leaves the box
        // and the failure event carries only the masked URL.
        let reference = AddonRef::new("http://127.0.0.1:9/SECRET/manifest.json").unwrap();
        let event = install_addon(reference, false);
        let Event::AddonInstallFailed {
            masked_url,
            message,
        } = event
        else {
            panic!("expected install failure, got {event:?}");
        };
        assert!(!masked_url.contains("SECRET"), "{masked_url}");
        assert!(!message.contains("SECRET"), "{message}");
    }
}
