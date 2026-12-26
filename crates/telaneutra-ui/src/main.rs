//! risco shell: window, input translation, drawing. All decisions
//! live in `telaneutra_ui::app`; addon/account IO lives in
//! `telaneutra_ui::worker`; the player pipeline lives in
//! `telaneutra_ui::playback`. This shell routes commands to the two
//! threads, uploads converted frames as a risco texture, acks each
//! presented frame back to the engine, and draws state + HUD.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod glyphs;

use std::path::PathBuf;

use risco::{
    BitmapFont, Camera, Color, Composition, CursorShape, DrawResult, Event as WindowEvent,
    INPUT_QUEUE_CAPACITY, Image, InputEvent, Key, Layer, PointerAxis, PointerButton, Rect, Scene,
    Texture, TexturedBatch, with_window,
};
use telaneutra_ui::app::{Focus, RowKind, Screen};
use telaneutra_ui::layout::{Button, Layout, Pointer};
use telaneutra_ui::playback::{PlaybackCommand, PlaybackConfig, PlaybackEvent};
use telaneutra_ui::worker::WorkerConfig;
use telaneutra_ui::{App, Command, Event, Input};

const BG: Color = [8, 10, 16, 255];
const SIDEBAR: Color = [13, 17, 27, 255];
const PANEL: Color = [24, 32, 48, 255];
const PANEL_FOCUSED: Color = [38, 56, 82, 255];
const ACCENT: Color = [52, 204, 168, 255];
const TEXT: Color = [220, 232, 245, 255];
const MUTED: Color = [140, 156, 178, 255];
const FIELD: Color = [16, 22, 36, 255];

fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("telaneutra");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".config").join("telaneutra");
    }
    PathBuf::from(".telaneutra")
}

fn main() -> DrawResult {
    let font = BitmapFont::new(&glyphs::GLYPHS, Some('?'))?;
    let dir = config_dir();
    let mut app = App::new();

    with_window::<2, _>(c"telaneutra", [1280, 720], |window, renderer| {
        window.set_close_on_escape(false);
        let wake = window.redraw_handle()?;
        let (commands, events) = telaneutra_ui::worker::spawn(
            WorkerConfig {
                auth_path: dir.join("auth.json"),
                preferences_path: dir.join("preferences.json"),
            },
            move || {
                let _ = wake.request_redraw();
            },
        );
        let wake = window.redraw_handle()?;
        let (playback_commands, playback_events) = telaneutra_ui::playback::spawn(
            PlaybackConfig {
                cache_dir: dir.join("cache"),
                // Preferences load after spawn; the cache cap from
                // settings is not wired into the engine yet.
                max_cache_bytes: None,
            },
            move || {
                let _ = wake.request_redraw();
            },
        );
        let route = |command: Command| match command {
            Command::Playback(command) => {
                let _ = playback_commands.send(command);
            }
            other => {
                let _ = commands.send(other);
            }
        };
        let _ = commands.send(Command::RestoreSession);
        let _ = commands.send(Command::LoadPreferences);

        let mut scene = Scene::default();
        let mut textured = TexturedBatch::default();
        let mut video: Option<(Texture, Image)> = None;
        let mut pending_ack: Option<u64> = None;
        let mut input = [InputEvent::PointerLeave; INPUT_QUEUE_CAPACITY];
        let mut pointer = Pointer::new();
        let mut cursor = CursorShape::Default;
        loop {
            match window.wait()? {
                WindowEvent::Close => break,
                WindowEvent::Idle => {}
                WindowEvent::Redraw { .. } => {
                    while let Ok(event) = events.try_recv() {
                        for command in app.handle_event(event) {
                            route(command);
                        }
                    }
                    while let Ok(event) = playback_events.try_recv() {
                        match event {
                            PlaybackEvent::Frame(frame) => {
                                upload_frame(renderer, &mut video, &frame)?;
                                pending_ack = Some(frame.seq);
                            }
                            PlaybackEvent::Snapshot(snapshot) => {
                                for command in app.handle_event(Event::PlaybackSnapshot(snapshot)) {
                                    route(command);
                                }
                            }
                            PlaybackEvent::Ended { title } => {
                                for command in app.handle_event(Event::PlaybackEnded { title }) {
                                    route(command);
                                }
                            }
                            PlaybackEvent::Failed { message } => {
                                for command in app.handle_event(Event::PlaybackFailed { message }) {
                                    route(command);
                                }
                            }
                        }
                    }
                    // Drain until the queue is empty: one batch is
                    // capped at INPUT_QUEUE_CAPACITY and risco
                    // consumes the dirty flag on delivery, so a
                    // remainder left queued would strand until the
                    // next platform event instead of acting now.
                    let mut exit = false;
                    'drain: loop {
                        let count = window.drain_input(&mut input).len();
                        let full = count == INPUT_QUEUE_CAPACITY;
                        // Stack copy: routing below borrows `app`
                        // mutably while events are still being read.
                        let events = input;
                        for event in &events[..count] {
                            let event = *event;
                            for action in translate(event, &app, &mut pointer, window.size()) {
                                if action == Input::Back && matches!(app.focus(), Focus::Nav(_)) {
                                    exit = true;
                                    break 'drain;
                                }
                                for command in app.handle_input(action) {
                                    route(command);
                                }
                            }
                        }
                        if !full {
                            break;
                        }
                    }
                    if exit {
                        break;
                    }
                    let shape = cursor_shape(&app, &pointer);
                    if shape != cursor {
                        cursor = shape;
                        window.set_cursor(shape);
                    }
                    // Leaving playback drops the video texture so a
                    // later stream never flashes the previous frame.
                    if app.screen() != Screen::Playback
                        && let Some((texture, _)) = video.take()
                    {
                        let _ = renderer.destroy_texture(texture);
                        pending_ack = None;
                    }
                    let size = window.size().map(|n| n as f32);
                    scene.reset();
                    textured.clear();
                    if app.screen() == Screen::Playback {
                        scene.clear = [0, 0, 0, 255];
                        if let Some((texture, image)) = &video {
                            textured.draw_image(
                                *texture,
                                fit_rect(size, [image.width(), image.height()]),
                                [255, 255, 255, 255],
                            )?;
                        }
                        draw_playback(&mut scene, size, font, &app, &pointer)?;
                    } else {
                        draw(&mut scene, size, font, &app, &pointer)?;
                    }
                    let presented = renderer.present(&Composition {
                        clear: scene.clear,
                        camera: Camera::default(),
                        layers: [Layer::TexturedFlat(&textured), Layer::Flat(&scene.overlay)],
                    });
                    // Close the present loop either way: the engine
                    // must never wait on an ack for a failed present.
                    if let Some(seq) = pending_ack.take() {
                        let _ = playback_commands.send(PlaybackCommand::PresentAck {
                            seq,
                            presented: presented.is_ok(),
                        });
                    }
                    presented?;
                }
            }
        }
        if let Some((texture, _)) = video {
            let _ = renderer.destroy_texture(texture);
        }
        Ok(())
    })
}

/// Upload one converted frame. risco requires the texture to be
/// updated through the same `Image` it was created from, so the
/// shell keeps one persistent image and rewrites its pixels; a
/// geometry change recreates image and texture together.
fn upload_frame(
    renderer: &mut risco::Renderer<'_, 2>,
    video: &mut Option<(Texture, Image)>,
    frame: &telaneutra_ui::FrameMsg,
) -> DrawResult {
    let dims = [frame.image.width, frame.image.height];
    match video {
        Some((texture, image)) if [image.width(), image.height()] == dims => {
            image.pixels_mut().copy_from_slice(&frame.image.data);
            renderer.update_texture(*texture, image)?;
        }
        _ => {
            let image = Image::from_vec(dims[0], dims[1], frame.image.data.clone())?;
            let texture = renderer.create_texture(&image)?;
            if let Some((old, _)) = video.replace((texture, image)) {
                let _ = renderer.destroy_texture(old);
            }
        }
    }
    Ok(())
}

/// Aspect-fit `dims` into the window, letterboxed and centered.
fn fit_rect([w, h]: [f32; 2], dims: [u32; 2]) -> Rect {
    let (vw, vh) = (dims[0].max(1) as f32, dims[1].max(1) as f32);
    let scale = (w / vw).min(h / vh);
    let (width, height) = (vw * scale, vh * scale);
    Rect::new((w - width) / 2., (h - height) / 2., width, height)
}

/// Platform event -> app inputs, in order. Keyboard/text map
/// one-to-one; pointer events go through the [`Pointer`] state
/// machine against a layout built from the current frame state,
/// so a click hit-tests exactly what was last drawn. Text
/// scalars type into fields; Space confirms outside fields and
/// types inside them (the state decides what Confirm/Text mean
/// per row, the shell only routes).
fn translate(event: InputEvent, app: &App, pointer: &mut Pointer, size: [i32; 2]) -> Vec<Input> {
    let layout = |app: &App| {
        let size = size.map(|n| n as f32);
        if app.screen() == Screen::Playback {
            Layout::playback(size, app.content_rows().len())
        } else {
            Layout::shell(size, app.focus(), app.content_rows().len())
        }
    };
    match event {
        InputEvent::PointerEnter { position } | InputEvent::PointerMotion { position } => {
            pointer.motion(layout(app), position);
            Vec::new()
        }
        InputEvent::PointerLeave | InputEvent::Reset => {
            pointer.leave();
            Vec::new()
        }
        InputEvent::PointerButton { button, pressed } => {
            let button = match button {
                PointerButton::LEFT => Button::Primary,
                PointerButton::RIGHT => Button::Secondary,
                _ => Button::Other,
            };
            // risco button events carry no position; the last
            // motion position is the press point. A press with no
            // prior motion (touch-style) still records the press
            // against the current hover (none) and activates
            // nothing rather than guessing a target.
            if pressed {
                pointer.press(layout(app), button, None)
            } else {
                pointer.release(layout(app), button, None)
            }
        }
        InputEvent::PointerAxis { axis, value } => {
            if axis == PointerAxis::VERTICAL {
                pointer.wheel(value, app.focus())
            } else {
                Vec::new()
            }
        }
        InputEvent::Key { key, pressed: true } => {
            let action = if app.screen() == Screen::Playback {
                match key {
                    Key::SPACE | Key::P => Some(Input::TogglePause),
                    Key::LEFT => Some(Input::SeekBack),
                    Key::RIGHT => Some(Input::SeekForward),
                    Key::UP => Some(Input::Up),
                    Key::DOWN => Some(Input::Down),
                    Key::C => Some(Input::CycleSubtitle),
                    Key::S => Some(Input::StopPlayback),
                    Key::ENTER => Some(Input::Confirm),
                    Key::ESCAPE => Some(Input::Back),
                    _ => None,
                }
            } else {
                match key {
                    Key::UP => Some(Input::Up),
                    Key::DOWN => Some(Input::Down),
                    Key::LEFT => Some(Input::Left),
                    Key::RIGHT | Key::TAB => Some(Input::Right),
                    Key::ENTER => Some(Input::Confirm),
                    Key::SPACE if !app.is_editing() => Some(Input::Confirm),
                    Key::ESCAPE => Some(Input::Back),
                    // No caret: Delete removes the last scalar,
                    // same as Backspace.
                    Key::BACKSPACE | Key::DELETE => Some(Input::Backspace),
                    _ => None,
                }
            };
            action.into_iter().collect()
        }
        InputEvent::Text(ch) if !ch.is_control() && app.screen() != Screen::Playback => {
            vec![Input::Text(ch)]
        }
        _ => Vec::new(),
    }
}

/// Cursor for the current hover: text caret over fields, hand
/// over anything clickable (including the playback video area,
/// where a click toggles pause), arrow elsewhere.
fn cursor_shape(app: &App, pointer: &Pointer) -> CursorShape {
    match pointer.hover() {
        Some(Focus::Content(index)) => match app.content_rows().get(index).map(|row| &row.kind) {
            Some(RowKind::UrlField | RowKind::EmailField | RowKind::PasswordField) => {
                CursorShape::Text
            }
            Some(_) => CursorShape::Pointer,
            None => CursorShape::Default,
        },
        Some(Focus::Nav(_)) => CursorShape::Pointer,
        None if app.screen() == Screen::Playback && pointer.position().is_some() => {
            CursorShape::Pointer
        }
        None => CursorShape::Default,
    }
}

fn truncate(font: BitmapFont<'_>, text: &str, scale: f32, max_width: f32) -> String {
    if font.measure(text, scale).map_or(0., |s| s.width) <= max_width {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let candidate = format!("{out}{ch}...");
        if font.measure(&candidate, scale).map_or(0., |s| s.width) > max_width {
            break;
        }
        out.push(ch);
    }
    format!("{out}...")
}

/// Accent outline around a hovered target.
fn outline(batch: &mut risco::Batch, rect: telaneutra_ui::layout::Rect) -> DrawResult {
    batch.rect(rect.x, rect.y, rect.w, 2., ACCENT)?;
    batch.rect(rect.x, rect.y + rect.h - 2., rect.w, 2., ACCENT)?;
    batch.rect(rect.x, rect.y, 2., rect.h, ACCENT)?;
    batch.rect(rect.x + rect.w - 2., rect.y, 2., rect.h, ACCENT)
}

fn draw(
    scene: &mut Scene,
    [w, h]: [f32; 2],
    font: BitmapFont<'_>,
    app: &App,
    pointer: &Pointer,
) -> DrawResult {
    scene.clear = BG;
    let batch = &mut scene.overlay;
    let rows = app.content_rows();
    let layout = Layout::shell([w, h], app.focus(), rows.len());
    batch.rect(0., 0., telaneutra_ui::layout::SIDEBAR_W, h, SIDEBAR)?;
    font.draw(batch, "telaneutra", 24., 28., 3., ACCENT)?;

    // Nav column.
    for (index, screen) in Screen::ALL.iter().enumerate() {
        let rect = layout.nav_rect(index);
        let focused = app.focus() == Focus::Nav(index);
        let current = *screen == app.screen();
        let color = if focused || pointer.pressed() == Some(Focus::Nav(index)) {
            ACCENT
        } else if current || pointer.hover() == Some(Focus::Nav(index)) {
            PANEL_FOCUSED
        } else {
            PANEL
        };
        batch.rect(rect.x, rect.y, rect.w, rect.h, color)?;
        if pointer.hover() == Some(Focus::Nav(index)) && !focused {
            outline(batch, rect)?;
        }
        let text_color = if color == ACCENT { BG } else { TEXT };
        font.draw(batch, screen.label(), 40., rect.y + 10., 3., text_color)?;
    }
    let account = match app.login_phase() {
        telaneutra_ui::app::LoginPhase::SignedIn { email } => {
            email.clone().unwrap_or_else(|| "signed in".to_owned())
        }
        _ => "local only".to_owned(),
    };
    let account = truncate(font, &account, 2., telaneutra_ui::layout::SIDEBAR_W - 48.);
    font.draw(batch, &account, 24., h - 40., 2., MUTED)?;

    // Content column. Geometry and paging come from the same
    // Layout the pointer hit-tests against.
    let (x, width) = layout.content();
    let title = match (app.screen(), app.streams()) {
        (Screen::Streams, Some(streams)) => streams.title.clone(),
        _ => app.screen().label().to_owned(),
    };
    let title = truncate(font, &title, 4., width);
    font.draw(batch, &title, x, 28., 4., TEXT)?;
    let focused = match app.focus() {
        Focus::Content(index) => Some(index),
        Focus::Nav(_) => None,
    };
    for (offset, row) in rows
        .iter()
        .enumerate()
        .skip(layout.page_start())
        .take(layout.visible())
    {
        let rect = layout.row_rect(offset).expect("visible row has a rect");
        let y = rect.y;
        let is_focused = focused == Some(offset);
        let is_field = matches!(
            row.kind,
            RowKind::UrlField | RowKind::EmailField | RowKind::PasswordField
        );
        let color = if pointer.pressed() == Some(Focus::Content(offset)) {
            ACCENT
        } else if is_focused || pointer.hover() == Some(Focus::Content(offset)) {
            PANEL_FOCUSED
        } else if is_field {
            FIELD
        } else {
            PANEL
        };
        batch.rect(rect.x, rect.y, rect.w, rect.h, color)?;
        if pointer.hover() == Some(Focus::Content(offset)) && !is_focused {
            outline(batch, rect)?;
        }
        if is_focused {
            batch.rect(rect.x, rect.y, 5., rect.h, ACCENT)?;
        }
        let label = truncate(font, &row.label, 3., width - 40.);
        let label_color = if color == ACCENT { BG } else { TEXT };
        font.draw(batch, &label, x + 20., y + 8., 3., label_color)?;
        if is_focused && is_field {
            let label_w = font.measure(&label, 3.).map_or(0., |s| s.width);
            batch.rect(x + 24. + label_w, y + 10., 3., 20., ACCENT)?;
        }
        if !row.detail.is_empty() {
            let detail = truncate(font, &row.detail, 2., width - 40.);
            font.draw(batch, &detail, x + 20., y + 36., 2., MUTED)?;
        }
    }

    if let Some(status) = app.status() {
        let status = truncate(font, status, 2., width);
        font.draw(batch, &status, x, h - 40., 2., ACCENT)?;
    }
    Ok(())
}

/// Playback HUD over the video texture: title/state, metrics line
/// (buffered, TTFF, stalls, frames, backend), torrent line, subtitle
/// cue, progress bar, and the focusable action rows. The video itself
/// is the textured layer under this overlay.
fn draw_playback(
    scene: &mut Scene,
    [w, h]: [f32; 2],
    font: BitmapFont<'_>,
    app: &App,
    pointer: &Pointer,
) -> DrawResult {
    let batch = &mut scene.overlay;
    let snapshot = app.playback().and_then(|p| p.snapshot.as_ref());
    let title = app
        .playback()
        .map(|p| p.title.clone())
        .unwrap_or_else(|| "Playback".to_owned());

    // Top HUD bar.
    batch.rect(0., 0., w, 108., [8, 10, 16, 210])?;
    let title = truncate(font, &title, 3., w - 48.);
    font.draw(batch, &title, 24., 16., 3., TEXT)?;
    let (state_line, metrics_line, torrent_line) = match snapshot {
        Some(snap) => {
            let state = format!(
                "{}  {} / {}  buffered {:.1}s",
                snap.state.name(),
                clock(snap.position.as_secs_f64()),
                snap.duration
                    .map(|d| clock(d.as_secs_f64()))
                    .unwrap_or_else(|| "--:--".to_owned()),
                snap.buffered.as_nanos() as f64 / 1e9,
            );
            let ttff = snap
                .metrics
                .ttff
                .map(|t| format!("{}ms", t.as_nanos() / 1_000_000))
                .unwrap_or_else(|| "-".to_owned());
            let backend = snap
                .metrics
                .backend
                .map(|b| format!("{b:?}"))
                .unwrap_or_else(|| "-".to_owned());
            let metrics = format!(
                "ttff {ttff}  stalls {} ({:.1}s)  frames {} dropped {}  {backend}",
                snap.metrics.stalls,
                snap.metrics.stall_duration.as_nanos() as f64 / 1e9,
                snap.metrics.frames_presented,
                snap.metrics.frames_dropped_late
                    + snap.metrics.frames_dropped_by_presenter
                    + snap.convert_errors,
            );
            let torrent = snap.torrent.map(|stats| {
                format!(
                    "peers {}  down {:.1} MB/s  {:.0}%  pieces {}/{}",
                    stats.peers_connected,
                    stats.download_bps as f64 / 1e6,
                    stats.progress_fraction() * 100.0,
                    stats.pieces_have,
                    stats.pieces_total,
                )
            });
            (state, metrics, torrent)
        }
        None => ("opening...".to_owned(), "buffering".to_owned(), None),
    };
    let state_line = truncate(font, &state_line, 2., w - 48.);
    font.draw(batch, &state_line, 24., 48., 2., ACCENT)?;
    let metrics_line = truncate(font, &metrics_line, 2., w - 48.);
    font.draw(batch, &metrics_line, 24., 72., 2., MUTED)?;
    if let Some(torrent_line) = torrent_line {
        let torrent_line = truncate(font, &torrent_line, 2., w - 48.);
        font.draw(batch, &torrent_line, 24., 92., 2., MUTED)?;
    }
    if let Some(notice) = snapshot.and_then(|snap| snap.notice.as_deref()) {
        let notice = truncate(font, notice, 2., w - 48.);
        let notice_w = font.measure(&notice, 2.).map_or(0., |s| s.width);
        font.draw(
            batch,
            &notice,
            (w - notice_w - 24.).max(24.),
            16.,
            2.,
            ACCENT,
        )?;
    }

    // Center state when nothing is presenting yet.
    if let Some(snap) = snapshot
        && matches!(
            snap.state,
            telaneutra_player::StateKind::Buffering | telaneutra_player::StateKind::Seeking
        )
    {
        let label = if snap.state == telaneutra_player::StateKind::Seeking {
            "Seeking..."
        } else {
            "Buffering..."
        };
        let label_w = font.measure(label, 4.).map_or(0., |s| s.width);
        font.draw(batch, label, (w - label_w) / 2., h / 2. - 16., 4., TEXT)?;
    }

    // Subtitle cue, centered above the action rows.
    if let Some(cue) = snapshot.and_then(|snap| snap.cue.as_deref()) {
        let lines: Vec<&str> = cue.lines().take(2).collect();
        let cue_h = lines.len() as f32 * 28. + 12.;
        let cue_y = h - 150. - cue_h;
        for (index, line) in lines.iter().enumerate() {
            let line = truncate(font, line, 3., w - 96.);
            let line_w = font.measure(&line, 3.).map_or(0., |s| s.width);
            let x = (w - line_w) / 2.;
            let y = cue_y + index as f32 * 28.;
            batch.rect(x - 10., y - 4., line_w + 20., 28., [0, 0, 0, 180])?;
            font.draw(batch, &line, x, y, 3., TEXT)?;
        }
    }

    // Progress bar: buffered ahead (muted) under playhead (accent).
    let bar_y = h - 132.;
    batch.rect(24., bar_y, w - 48., 6., PANEL)?;
    if let Some(snap) = snapshot
        && let Some(duration) = snap.duration
        && duration.as_nanos() > 0
    {
        let total = duration.as_nanos() as f32;
        let buffered_end = (snap.position.as_nanos() + snap.buffered.as_nanos()) as f32 / total;
        let position = snap.position.as_nanos() as f32 / total;
        batch.rect(
            24.,
            bar_y,
            (w - 48.) * buffered_end.clamp(0., 1.),
            6.,
            MUTED,
        )?;
        batch.rect(24., bar_y, (w - 48.) * position.clamp(0., 1.), 6., ACCENT)?;
    }

    // Action rows as bottom chips, focus highlighted. Geometry
    // from the same Layout the pointer hit-tests against.
    let rows = app.content_rows();
    let layout = Layout::playback([w, h], rows.len());
    let focused = match app.focus() {
        Focus::Content(index) => Some(index),
        Focus::Nav(_) => None,
    };
    for (index, row) in rows.iter().enumerate() {
        let rect = layout.chip_rect(index);
        let color = if pointer.pressed() == Some(Focus::Content(index)) {
            ACCENT
        } else if focused == Some(index) || pointer.hover() == Some(Focus::Content(index)) {
            PANEL_FOCUSED
        } else {
            PANEL
        };
        batch.rect(rect.x, rect.y, rect.w, rect.h, color)?;
        if pointer.hover() == Some(Focus::Content(index)) && focused != Some(index) {
            outline(batch, rect)?;
        }
        if focused == Some(index) {
            batch.rect(rect.x, rect.y, rect.w, 5., ACCENT)?;
        }
        let label = truncate(font, &row.label, 3., rect.w - 20.);
        let label_color = if color == ACCENT { BG } else { TEXT };
        font.draw(batch, &label, rect.x + 12., rect.y + 16., 3., label_color)?;
        if !row.detail.is_empty() {
            let detail = truncate(font, &row.detail, 2., rect.w - 20.);
            font.draw(batch, &detail, rect.x + 12., rect.y + 48., 2., MUTED)?;
        }
    }
    let hint = "Space play/pause  Left/Right seek  C subtitles  S stop  Esc back";
    let hint = truncate(font, hint, 2., w - 48.);
    font.draw(batch, &hint, 24., h - 20., 2., MUTED)?;
    Ok(())
}

fn clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (h, m, sec) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_click_through_translate_switches_screen_and_redraws() {
        // The exact risco events a click produces, routed the way
        // the loop routes them. Regression: translate used to
        // drop every pointer event, so the UI never reacted.
        let font = BitmapFont::new(&glyphs::GLYPHS, Some('?')).unwrap();
        let mut app = App::new();
        let mut pointer = Pointer::new();
        let size = [1280, 720];

        let mut before = Scene::default();
        draw(&mut before, [1280., 720.], font, &app, &pointer).unwrap();

        // Settings nav item centre, from the drawn layout.
        let position = Layout::shell([1280., 720.], app.focus(), app.content_rows().len())
            .nav_rect(3)
            .center();
        for event in [
            InputEvent::PointerMotion { position },
            InputEvent::PointerButton {
                button: PointerButton::LEFT,
                pressed: true,
            },
            InputEvent::PointerButton {
                button: PointerButton::LEFT,
                pressed: false,
            },
        ] {
            for action in translate(event, &app, &mut pointer, size) {
                app.handle_input(action);
            }
        }
        assert_eq!(app.screen(), Screen::Settings);
        assert_eq!(app.focus(), Focus::Nav(3));

        let mut after = Scene::default();
        draw(&mut after, [1280., 720.], font, &app, &pointer).unwrap();
        assert_ne!(before.overlay.vertices(), after.overlay.vertices());

        // Hover alone redraws differently (outline) without
        // touching focus.
        let mut hovered = Scene::default();
        let position = Layout::shell([1280., 720.], app.focus(), app.content_rows().len())
            .row_rect(0)
            .unwrap()
            .center();
        translate(
            InputEvent::PointerMotion { position },
            &app,
            &mut pointer,
            size,
        );
        assert_eq!(app.focus(), Focus::Nav(3));
        draw(&mut hovered, [1280., 720.], font, &app, &pointer).unwrap();
        assert_ne!(after.overlay.vertices(), hovered.overlay.vertices());
        assert_eq!(cursor_shape(&app, &pointer), CursorShape::Pointer);
    }

    #[test]
    fn glyph_table_is_valid_and_covers_typed_urls_and_email() {
        // BitmapFont::new validates ascending order and row shapes.
        let font = BitmapFont::new(&glyphs::GLYPHS, Some('?')).unwrap();
        for text in [
            "https://addons.example.com/a_b-c~d/manifest.json?x=1&y=2#frag",
            "user+tag@example.com",
            "Biblioteca - coração, maçã",
        ] {
            let mut batch = risco::Batch::default();
            font.draw(&mut batch, text, 0., 0., 2., TEXT).unwrap();
            assert!(!batch.vertices().is_empty(), "{text}");
        }
        // The punctuation drawn for this shell is not the '?' fallback:
        // same cell count, different pixels.
        let mut drawn = risco::Batch::default();
        font.draw(&mut drawn, "@_~", 0., 0., 1., TEXT).unwrap();
        let mut fallback = risco::Batch::default();
        font.draw(&mut fallback, "???", 0., 0., 1., TEXT).unwrap();
        assert_ne!(drawn.vertices(), fallback.vertices());
    }
}
