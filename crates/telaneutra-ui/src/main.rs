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
    BitmapFont, Camera, Color, Composition, DrawResult, Event as WindowEvent, INPUT_QUEUE_CAPACITY,
    Image, InputEvent, Key, Layer, Rect, Scene, Texture, TexturedBatch, with_window,
};
use telaneutra_ui::app::{Focus, RowKind, Screen};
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
                    let mut exit = false;
                    for event in window.drain_input(&mut input) {
                        let Some(action) = translate(*event, &app) else {
                            continue;
                        };
                        if action == Input::Back && matches!(app.focus(), Focus::Nav(_)) {
                            exit = true;
                            break;
                        }
                        for command in app.handle_input(action) {
                            route(command);
                        }
                    }
                    if exit {
                        break;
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
                        draw_playback(&mut scene, size, font, &app)?;
                    } else {
                        draw(&mut scene, size, font, &app)?;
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

/// Platform event -> app input. Text scalars type into fields; Space
/// confirms outside fields and types inside them (the state decides
/// what Confirm/Text mean per row, the shell only routes).
fn translate(event: InputEvent, app: &App) -> Option<Input> {
    if app.screen() == Screen::Playback {
        return match event {
            InputEvent::Key { key, pressed: true } => match key {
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
            },
            _ => None,
        };
    }
    match event {
        InputEvent::Key { key, pressed: true } => match key {
            Key::UP => Some(Input::Up),
            Key::DOWN => Some(Input::Down),
            Key::LEFT => Some(Input::Left),
            Key::RIGHT | Key::TAB => Some(Input::Right),
            Key::ENTER => Some(Input::Confirm),
            Key::SPACE if !app.is_editing() => Some(Input::Confirm),
            Key::ESCAPE => Some(Input::Back),
            Key::BACKSPACE => Some(Input::Backspace),
            _ => None,
        },
        InputEvent::Text(ch) if !ch.is_control() => Some(Input::Text(ch)),
        _ => None,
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

fn draw(scene: &mut Scene, [w, h]: [f32; 2], font: BitmapFont<'_>, app: &App) -> DrawResult {
    scene.clear = BG;
    let batch = &mut scene.overlay;
    let sidebar_w = 220.;
    batch.rect(0., 0., sidebar_w, h, SIDEBAR)?;
    font.draw(batch, "telaneutra", 24., 28., 3., ACCENT)?;

    // Nav column.
    for (index, screen) in Screen::ALL.iter().enumerate() {
        let y = 96. + index as f32 * 64.;
        let focused = app.focus() == Focus::Nav(index);
        let current = *screen == app.screen();
        let color = if focused {
            ACCENT
        } else if current {
            PANEL_FOCUSED
        } else {
            PANEL
        };
        batch.rect(24., y, sidebar_w - 48., 44., color)?;
        let text_color = if focused { BG } else { TEXT };
        font.draw(batch, screen.label(), 40., y + 10., 3., text_color)?;
    }
    let account = match app.login_phase() {
        telaneutra_ui::app::LoginPhase::SignedIn { email } => {
            email.clone().unwrap_or_else(|| "signed in".to_owned())
        }
        _ => "local only".to_owned(),
    };
    let account = truncate(font, &account, 2., sidebar_w - 48.);
    font.draw(batch, &account, 24., h - 40., 2., MUTED)?;

    // Content column.
    let x = sidebar_w + 32.;
    let width = (w - x - 32.).max(0.);
    let title = match (app.screen(), app.streams()) {
        (Screen::Streams, Some(streams)) => streams.title.clone(),
        _ => app.screen().label().to_owned(),
    };
    let title = truncate(font, &title, 4., width);
    font.draw(batch, &title, x, 28., 4., TEXT)?;
    let rows = app.content_rows();
    let row_h = 64.;
    let top = 96.;
    let visible = (((h - top - 56.) / row_h).floor() as usize).max(1);
    let focused = match app.focus() {
        Focus::Content(index) => Some(index),
        Focus::Nav(_) => None,
    };
    // Deterministic paging: the page containing the focus.
    let start = focused.map_or(0, |index| (index / visible) * visible);
    for (offset, row) in rows.iter().enumerate().skip(start).take(visible) {
        let y = top + (offset - start) as f32 * row_h;
        let is_focused = focused == Some(offset);
        let is_field = matches!(
            row.kind,
            RowKind::UrlField | RowKind::EmailField | RowKind::PasswordField
        );
        let color = if is_focused {
            PANEL_FOCUSED
        } else if is_field {
            FIELD
        } else {
            PANEL
        };
        batch.rect(x, y, width, row_h - 10., color)?;
        if is_focused {
            batch.rect(x, y, 5., row_h - 10., ACCENT)?;
        }
        let label = truncate(font, &row.label, 3., width - 40.);
        font.draw(batch, &label, x + 20., y + 8., 3., TEXT)?;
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

    // Action rows as bottom chips, focus highlighted.
    let rows = app.content_rows();
    let focused = match app.focus() {
        Focus::Content(index) => Some(index),
        Focus::Nav(_) => None,
    };
    let chip_w = (w - 48.) / rows.len().max(1) as f32;
    for (index, row) in rows.iter().enumerate() {
        let x = 24. + index as f32 * chip_w;
        let color = if focused == Some(index) {
            PANEL_FOCUSED
        } else {
            PANEL
        };
        batch.rect(x + 4., h - 112., chip_w - 8., 88., color)?;
        if focused == Some(index) {
            batch.rect(x + 4., h - 112., chip_w - 8., 5., ACCENT)?;
        }
        let label = truncate(font, &row.label, 3., chip_w - 28.);
        font.draw(batch, &label, x + 16., h - 96., 3., TEXT)?;
        if !row.detail.is_empty() {
            let detail = truncate(font, &row.detail, 2., chip_w - 28.);
            font.draw(batch, &detail, x + 16., h - 64., 2., MUTED)?;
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
