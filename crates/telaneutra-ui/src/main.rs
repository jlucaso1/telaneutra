//! risco shell: window, input translation, drawing. All decisions
//! live in `telaneutra_ui::app`; addon/account IO lives in
//! `telaneutra_ui::worker`; the player pipeline lives in
//! `telaneutra_ui::playback`. This shell routes commands to the two
//! threads, uploads converted frames as a risco texture, acks each
//! presented frame back to the engine, and draws state + HUD.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod clipboard;
mod glyphs;

use std::borrow::Cow;
use std::path::PathBuf;

use clipboard::{Clipboard, SystemClipboard};
use risco::{
    BitmapFont, Camera, Color, Composition, CursorShape, DrawResult, Event as WindowEvent,
    INPUT_QUEUE_CAPACITY, Image, InputEvent, Key, Layer, PointerAxis, PointerButton, Rect, Scene,
    Texture, TexturedBatch, with_window,
};
use telaneutra_ui::app::{Focus, Row, RowKind, Screen};
use telaneutra_ui::i18n::fill;
use telaneutra_ui::layout::{Button, Layout, Pointer};
use telaneutra_ui::playback::{PlaybackCommand, PlaybackConfig, PlaybackEvent};
use telaneutra_ui::worker::WorkerConfig;
use telaneutra_ui::{App, CaretMove, Command, Event, Input};

const BG: Color = [8, 10, 16, 255];
const SIDEBAR: Color = [13, 17, 27, 255];
const PANEL: Color = [24, 32, 48, 255];
const PANEL_FOCUSED: Color = [38, 56, 82, 255];
const ACCENT: Color = [52, 204, 168, 255];
const TEXT: Color = [220, 232, 245, 255];
const MUTED: Color = [140, 156, 178, 255];
const FIELD: Color = [16, 22, 36, 255];

/// On-disk layout: one typed table for every path the shell
/// touches, resolved from the environment at startup. Nothing
/// else in the shell names a file or directory.
struct AppPaths {
    auth: PathBuf,
    preferences: PathBuf,
    cache: PathBuf,
}

impl AppPaths {
    const APP_DIR: &str = "telaneutra";
    const AUTH_FILE: &str = "auth.json";
    const PREFERENCES_FILE: &str = "preferences.json";
    const CACHE_DIR: &str = "cache";

    fn resolve() -> AppPaths {
        let dir = Self::config_dir();
        AppPaths {
            auth: dir.join(Self::AUTH_FILE),
            preferences: dir.join(Self::PREFERENCES_FILE),
            cache: dir.join(Self::CACHE_DIR),
        }
    }

    fn config_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(dir).join(Self::APP_DIR);
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".config").join(Self::APP_DIR);
        }
        PathBuf::from(format!(".{}", Self::APP_DIR))
    }
}

fn main() -> DrawResult {
    let font = BitmapFont::new(&glyphs::GLYPHS, Some('?'))?;
    let paths = AppPaths::resolve();
    let mut app = App::new();

    with_window::<2, _>(c"telaneutra", [1280, 720], |window, renderer| {
        window.set_close_on_escape(false);
        let wake = window.redraw_handle()?;
        let (commands, events) = telaneutra_ui::worker::spawn(
            WorkerConfig {
                auth_path: paths.auth.clone(),
                preferences_path: paths.preferences.clone(),
            },
            move || {
                let _ = wake.request_redraw();
            },
        );
        let wake = window.redraw_handle()?;
        let (playback_commands, playback_events) = telaneutra_ui::playback::spawn(
            PlaybackConfig {
                cache_dir: paths.cache.clone(),
                // Preferences load after spawn; the cache cap from
                // settings is not wired into the engine yet.
                max_cache_bytes: None,
            },
            move || {
                let _ = wake.request_redraw();
            },
        );
        let system_clipboard = SystemClipboard::new(window.native_handle());
        let _ = commands.send(Command::RestoreSession);
        let _ = commands.send(Command::CheckFfmpeg);
        let _ = commands.send(Command::LoadPreferences);

        let mut scene = Scene::default();
        let mut textured = TexturedBatch::default();
        let mut video: Option<(Texture, Image)> = None;
        let mut pending_ack: Option<(u64, Vec<u8>)> = None;
        let mut input = [InputEvent::PointerLeave; INPUT_QUEUE_CAPACITY];
        let mut pointer = Pointer::new();
        let mut modifiers = Modifiers::default();
        let mut cursor = CursorShape::Default;
        // Content rows are rebuilt only when app state can have
        // changed (worker/playback event or an input action), not
        // per redraw: hover motion over a 200-row stream list used
        // to rebuild every row label/detail to redraw the same list.
        let mut rows: Vec<Row> = Vec::new();
        let mut rows_dirty = true;
        let mut display_size_sent = [0u32; 2];
        loop {
            match window.wait()? {
                WindowEvent::Close => break,
                WindowEvent::Idle => {}
                WindowEvent::Redraw { .. } => {
                    while let Ok(event) = events.try_recv() {
                        rows_dirty = true;
                        for command in app.handle_event(event) {
                            route_command(
                                command,
                                &system_clipboard,
                                &commands,
                                &playback_commands,
                                &mut app,
                            );
                        }
                    }
                    while let Ok(event) = playback_events.try_recv() {
                        match event {
                            PlaybackEvent::Frame(frame) => {
                                upload_frame(renderer, &mut video, &frame)?;
                                // Keep the RGBA buffer to return it
                                // with the ack for conversion reuse.
                                pending_ack = Some((frame.seq, frame.image.data));
                            }
                            PlaybackEvent::Snapshot(snapshot) => {
                                rows_dirty = true;
                                for command in app.handle_event(Event::PlaybackSnapshot(snapshot)) {
                                    route_command(
                                        command,
                                        &system_clipboard,
                                        &commands,
                                        &playback_commands,
                                        &mut app,
                                    );
                                }
                            }
                            PlaybackEvent::Ended { title } => {
                                rows_dirty = true;
                                for command in app.handle_event(Event::PlaybackEnded { title }) {
                                    route_command(
                                        command,
                                        &system_clipboard,
                                        &commands,
                                        &playback_commands,
                                        &mut app,
                                    );
                                }
                            }
                            PlaybackEvent::Failed { message } => {
                                rows_dirty = true;
                                for command in app.handle_event(Event::PlaybackFailed { message }) {
                                    route_command(
                                        command,
                                        &system_clipboard,
                                        &commands,
                                        &playback_commands,
                                        &mut app,
                                    );
                                }
                            }
                        }
                    }
                    let buffer_now = window.size().map(|n| n.max(0) as u32);
                    if buffer_now != display_size_sent {
                        display_size_sent = buffer_now;
                        let _ = playback_commands.send(
                            telaneutra_ui::playback::PlaybackCommand::SetDisplaySize {
                                size: buffer_now,
                            },
                        );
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
                            for action in translate(
                                event,
                                &app,
                                &mut pointer,
                                &mut modifiers,
                                Viewport::new(
                                    window.size(),
                                    window.logical_size(),
                                    window.buffer_scale(),
                                ),
                            ) {
                                if action == Input::Back && matches!(app.focus(), Focus::Nav(_)) {
                                    exit = true;
                                    break 'drain;
                                }
                                // Paste is shell work: read the
                                // clipboard, feed text to the app.
                                let action = if action == Input::Paste {
                                    match system_clipboard.paste() {
                                        Some(text) => Input::InsertText(text),
                                        None => {
                                            app.handle_event(Event::Failed {
                                                message: app
                                                    .locale()
                                                    .strings()
                                                    .clipboard_empty
                                                    .to_owned(),
                                            });
                                            continue;
                                        }
                                    }
                                } else {
                                    action
                                };
                                rows_dirty = true;
                                for command in app.handle_input(action) {
                                    route_command(
                                        command,
                                        &system_clipboard,
                                        &commands,
                                        &playback_commands,
                                        &mut app,
                                    );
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
                    if rows_dirty {
                        rows = app.content_rows();
                        rows_dirty = false;
                    }
                    let buffer_size = window.size().map(|n| n as f32);
                    let viewport =
                        Viewport::new(window.size(), window.logical_size(), window.buffer_scale());
                    let size = viewport.logical;
                    scene.reset();
                    textured.clear();
                    if app.screen() == Screen::Playback {
                        scene.clear = [0, 0, 0, 255];
                        if let Some((texture, image)) = &video {
                            textured.draw_image(
                                *texture,
                                fit_rect(buffer_size, [image.width(), image.height()]),
                                [255, 255, 255, 255],
                            )?;
                        }
                        draw_playback(&mut scene, size, font, &app, &pointer, &rows)?;
                    } else {
                        draw(&mut scene, size, font, &app, &pointer, &rows)?;
                    }
                    viewport.scale_overlay(&mut scene);
                    let presented = renderer.present(&Composition {
                        clear: scene.clear,
                        camera: Camera::default(),
                        layers: [Layer::TexturedFlat(&textured), Layer::Flat(&scene.overlay)],
                    });
                    // Close the present loop either way: the engine
                    // must never wait on an ack for a failed present.
                    if let Some((seq, recycle)) = pending_ack.take() {
                        let _ = playback_commands.send(PlaybackCommand::PresentAck {
                            seq,
                            presented: presented.is_ok(),
                            recycle,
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

/// Route one app command: playback to the engine, clipboard to
/// the shell clipboard, everything else to the worker. A failed
/// clipboard write surfaces as status instead of silent loss.
fn route_command(
    command: Command,
    clipboard: &dyn Clipboard,
    commands: &std::sync::mpsc::Sender<Command>,
    playback_commands: &std::sync::mpsc::Sender<PlaybackCommand>,
    app: &mut App,
) {
    match command {
        Command::Playback(command) => {
            let _ = playback_commands.send(command);
        }
        Command::SetClipboard(text) => {
            if !clipboard.copy(&text) {
                app.handle_event(Event::Failed {
                    message: app.locale().strings().clipboard_unavailable.to_owned(),
                });
            }
        }
        other => {
            let _ = commands.send(other);
        }
    }
}

/// Modifier state tracked from key events (risco reports keys,
/// not modifier snapshots). Cleared on focus leave / reset so a
/// stuck Ctrl can never swallow typing.
#[derive(Debug, Default, Clone, Copy)]
struct Modifiers {
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
}

impl Modifiers {
    fn track(&mut self, key: Key, pressed: bool) -> bool {
        match key {
            Key::LEFT_CONTROL | Key::RIGHT_CONTROL => self.ctrl = pressed,
            Key::LEFT_SHIFT | Key::RIGHT_SHIFT => self.shift = pressed,
            Key::LEFT_ALT | Key::RIGHT_ALT => self.alt = pressed,
            Key::LEFT_META | Key::RIGHT_META => self.meta = pressed,
            _ => return false,
        }
        true
    }
}

/// Platform event -> app inputs, in order. Keyboard/text map
/// one-to-one; pointer events go through the [`Pointer`] state
/// machine against a layout built from the current frame state,
/// so a click hit-tests exactly what was last drawn. Text
/// scalars type into fields; Space confirms outside fields and
/// types inside them (the state decides what Confirm/Text mean
/// per row, the shell only routes).
/// Field text window: first visible char index so the caret stays
/// on screen in a one-line field. Shared by draw and mouse mapping
/// so click and caret can never disagree.
fn field_window(caret: usize, text_chars: usize, max_chars: usize) -> usize {
    if text_chars <= max_chars {
        0
    } else if caret >= max_chars {
        (caret + 1).saturating_sub(max_chars)
    } else {
        0
    }
}

/// Char index in a field row for a pointer x, from the same
/// geometry draw uses (label at rect.x+20, scale-2 advance 12).
fn field_caret_index(
    app: &App,
    layout: Layout,
    target: Focus,
    position: [f32; 2],
) -> Option<usize> {
    let Focus::Content(index) = target else {
        return None;
    };
    let view = app.field_view(index)?;
    if view.placeholder {
        return Some(0);
    }
    let rect = layout.row_rect(index)?;
    let max_chars = (((rect.w - 40.) / 12.).floor() as usize).max(1);
    let chars = view.display.chars().count();
    let start = field_window(view.caret, chars, max_chars);
    let offset = ((position[0] - (rect.x + 20.)) / 12.).round().max(0.) as usize;
    Some((start + offset).min(chars))
}

/// Logical UI units vs buffer pixels. Layout, drawing and hit
/// testing all live in logical units (the geometry constants were
/// designed at 1x); risco reports pointer positions in buffer
/// pixels and presents buffer-sized frames. Conversion happens
/// only at this shell boundary: input divided by `factor`,
/// overlay vertices multiplied by it. At 1x both are identity.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Viewport {
    logical: [f32; 2],
    factor: [f32; 2],
}

impl Viewport {
    fn new(buffer: [i32; 2], logical: [i32; 2], buffer_scale: f32) -> Self {
        let buffer = buffer.map(|n| n.max(1) as f32);
        let logical = if logical[0] > 0 && logical[1] > 0 {
            logical.map(|n| n as f32)
        } else if buffer_scale > 0. {
            buffer.map(|n| n / buffer_scale)
        } else {
            buffer
        };
        Self {
            logical,
            factor: [buffer[0] / logical[0], buffer[1] / logical[1]],
        }
    }

    fn to_logical(self, position: [f32; 2]) -> [f32; 2] {
        [position[0] / self.factor[0], position[1] / self.factor[1]]
    }

    fn scale_overlay(self, scene: &mut Scene) {
        if self.factor == [1., 1.] {
            return;
        }
        for vertex in scene.overlay.vertices_mut() {
            vertex.position[0] *= self.factor[0];
            vertex.position[1] *= self.factor[1];
        }
    }
}

fn translate(
    event: InputEvent,
    app: &App,
    pointer: &mut Pointer,
    modifiers: &mut Modifiers,
    viewport: Viewport,
) -> Vec<Input> {
    let layout = |app: &App| {
        let size = viewport.logical;
        if app.screen() == Screen::Playback {
            Layout::playback(size, app.row_count())
        } else if app.screen() == Screen::Streams {
            Layout::detail(size, app.focus(), app.row_count())
        } else {
            Layout::shell(size, app.focus(), app.row_count())
        }
    };
    match event {
        InputEvent::PointerEnter { position } | InputEvent::PointerMotion { position } => {
            let position = viewport.to_logical(position);
            let layout = layout(app);
            if let Some(target) = pointer.selecting() {
                let index = field_caret_index(app, layout, target, position).unwrap_or(0);
                pointer.drag(layout, position, index)
            } else {
                pointer.motion(layout, position);
                Vec::new()
            }
        }
        InputEvent::PointerLeave | InputEvent::Reset => {
            pointer.leave();
            *modifiers = Modifiers::default();
            Vec::new()
        }
        InputEvent::KeyboardLeave => {
            *modifiers = Modifiers::default();
            Vec::new()
        }
        InputEvent::HeldKey { key } => {
            modifiers.track(key, true);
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
            let layout = layout(app);
            // Re-hit-test at the press point against the current
            // layout: hover was computed under whatever screen,
            // size or row count was live at the last motion, and
            // entering playback (or a resize) without moving the
            // mouse left it pointing at the previous screen's
            // target -- the playback chips activated offset.
            let position = pointer.position();
            if let Some(position) = position {
                pointer.motion(layout, position);
            }
            if pressed && button == Button::Primary {
                if let (Some(target), Some(position)) = (pointer.hover(), position)
                    && let Some(index) = field_caret_index(app, layout, target, position)
                {
                    return pointer.press_caret(target, index);
                }
                pointer.press(layout, button, position)
            } else if pressed {
                pointer.press(layout, button, position)
            } else {
                pointer.release(layout, button, position)
            }
        }
        InputEvent::PointerAxis { axis, value } => {
            if axis == PointerAxis::VERTICAL {
                pointer.wheel(value / viewport.factor[1], app.focus())
            } else {
                Vec::new()
            }
        }
        InputEvent::Key { key, pressed } => {
            if modifiers.track(key, pressed) {
                return Vec::new();
            }
            if !pressed {
                return Vec::new();
            }
            let ctrl = modifiers.ctrl && !modifiers.alt && !modifiers.meta;
            let shift = modifiers.shift;
            let editing = app.is_editing();
            // Clipboard/editing shortcuts win on every screen;
            // playback keeps its transport keys otherwise.
            if ctrl {
                let action = match key {
                    Key::C => Some(Input::Copy),
                    Key::X if editing => Some(Input::Cut),
                    Key::V if editing => Some(Input::Paste),
                    Key::A if editing => Some(Input::SelectAll),
                    Key::Z if editing && shift => Some(Input::Redo),
                    Key::Z if editing => Some(Input::Undo),
                    Key::Y if editing => Some(Input::Redo),
                    Key::INSERT => Some(Input::Copy),
                    Key::LEFT if editing => Some(Input::Caret(CaretMove::WordLeft, shift)),
                    Key::RIGHT if editing => Some(Input::Caret(CaretMove::WordRight, shift)),
                    Key::HOME if editing => Some(Input::Caret(CaretMove::Home, shift)),
                    Key::END if editing => Some(Input::Caret(CaretMove::End, shift)),
                    Key::BACKSPACE if editing => Some(Input::WordBackspace),
                    Key::DELETE if editing => Some(Input::WordDelete),
                    _ => None,
                };
                if action.is_some() {
                    return action.into_iter().collect();
                }
                // Other Ctrl combos are not text and not transport.
                return Vec::new();
            }
            if modifiers.alt || modifiers.meta {
                return Vec::new();
            }
            if shift && key == Key::INSERT && editing {
                return vec![Input::Paste];
            }
            let action = if app.screen() == Screen::Playback {
                match key {
                    Key::SPACE | Key::P => Some(Input::TogglePause),
                    Key::LEFT => Some(Input::SeekBack),
                    Key::RIGHT => Some(Input::SeekForward),
                    Key::UP => Some(Input::Up),
                    Key::DOWN => Some(Input::Down),
                    Key::C => Some(Input::CycleSubtitle),
                    Key::A => Some(Input::CycleAudio),
                    Key::M => Some(Input::ToggleMute),
                    Key::S => Some(Input::StopPlayback),
                    Key::ENTER => Some(Input::Confirm),
                    Key::ESCAPE => Some(Input::Back),
                    Key::TAB => Some(Input::Tab(shift)),
                    _ => None,
                }
            } else if editing && shift {
                match key {
                    Key::LEFT => Some(Input::Caret(CaretMove::Left, true)),
                    Key::RIGHT => Some(Input::Caret(CaretMove::Right, true)),
                    Key::HOME => Some(Input::Caret(CaretMove::Home, true)),
                    Key::END => Some(Input::Caret(CaretMove::End, true)),
                    Key::TAB => Some(Input::Tab(true)),
                    Key::UP => Some(Input::Up),
                    Key::DOWN => Some(Input::Down),
                    Key::ENTER => Some(Input::Confirm),
                    Key::ESCAPE => Some(Input::Back),
                    _ => None,
                }
            } else {
                match key {
                    Key::UP => Some(Input::Up),
                    Key::DOWN => Some(Input::Down),
                    Key::LEFT => Some(Input::Left),
                    Key::RIGHT => Some(Input::Right),
                    Key::TAB => Some(Input::Tab(shift)),
                    Key::HOME if editing => Some(Input::Caret(CaretMove::Home, false)),
                    Key::END if editing => Some(Input::Caret(CaretMove::End, false)),
                    Key::ENTER => Some(Input::Confirm),
                    Key::SPACE if !editing => Some(Input::Confirm),
                    Key::ESCAPE => Some(Input::Back),
                    Key::BACKSPACE => Some(Input::Backspace),
                    Key::DELETE => Some(Input::Delete),
                    _ => None,
                }
            };
            action.into_iter().collect()
        }
        // Volume keys arrive as text: '+'/'-' are layout
        // characters, not stable key identities.
        InputEvent::Text(ch) if app.screen() == Screen::Playback => match ch {
            '+' | '=' => vec![Input::VolumeUp],
            '-' | '_' => vec![Input::VolumeDown],
            _ => Vec::new(),
        },
        InputEvent::Text(ch)
            if !ch.is_control()
                && !modifiers.ctrl
                && !modifiers.alt
                && !modifiers.meta
                && app.screen() != Screen::Playback =>
        {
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
        Some(Focus::Content(index)) if index < app.row_count() => {
            if app.is_field_row(index) {
                CursorShape::Text
            } else {
                CursorShape::Pointer
            }
        }
        Some(Focus::Content(_)) => CursorShape::Default,
        Some(Focus::Nav(_)) => CursorShape::Pointer,
        None if app.screen() == Screen::Playback && pointer.position().is_some() => {
            CursorShape::Pointer
        }
        None => CursorShape::Default,
    }
}

/// Fixed bitmap advance: every glyph is 5 cells + 1 gap, so width
/// is exact arithmetic, no measuring pass per string.
fn text_width(text: &str, scale: f32) -> f32 {
    let chars = text.chars().count();
    if chars == 0 {
        0.
    } else {
        chars as f32 * 6. * scale - scale
    }
}

/// One-line display text: collapse whitespace, drop characters the
/// bitmap table cannot draw (emoji became `?` confetti), fold a few
/// Latin letters the table lacks to their base letter. Already-clean
/// text (the common case per redraw) borrows instead of allocating.
fn sanitize(text: &str) -> Cow<'_, str> {
    if is_sanitized(text) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        let ch = match ch {
            'ñ' | 'Ñ' => 'n',
            'ü' | 'Ü' => 'u',
            'ö' | 'Ö' => 'o',
            'ä' | 'Ä' => 'a',
            'ë' | 'Ë' => 'e',
            'ï' | 'Ï' => 'i',
            'ß' => 's',
            'ø' | 'Ø' => 'o',
            'å' | 'Å' => 'a',
            'æ' | 'Æ' => 'a',
            'œ' | 'Œ' => 'o',
            other => other,
        };
        if ch.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if glyphs::GLYPHS
            .binary_search_by_key(&ch, |glyph| glyph.ch)
            .is_err()
        {
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(ch);
    }
    Cow::Owned(out)
}

/// Whether `sanitize` would return `text` unchanged.
fn is_sanitized(text: &str) -> bool {
    let mut prev_space = true; // leading space would be dropped
    for ch in text.chars() {
        if matches!(
            ch,
            'ñ' | 'Ñ'
                | 'ü'
                | 'Ü'
                | 'ö'
                | 'Ö'
                | 'ä'
                | 'Ä'
                | 'ë'
                | 'Ë'
                | 'ï'
                | 'Ï'
                | 'ß'
                | 'ø'
                | 'Ø'
                | 'å'
                | 'Å'
                | 'æ'
                | 'Æ'
                | 'œ'
                | 'Œ'
        ) {
            return false;
        }
        if ch.is_whitespace() {
            // Only single interior spaces survive sanitize.
            if ch != ' ' || prev_space {
                return false;
            }
            prev_space = true;
            continue;
        }
        if glyphs::GLYPHS
            .binary_search_by_key(&ch, |glyph| glyph.ch)
            .is_err()
        {
            return false;
        }
        prev_space = false;
    }
    !prev_space || text.is_empty()
}

/// Truncate to `max_width` with a single ellipsis glyph, cutting
/// at a word boundary when one is near the end.
fn truncate(text: &str, scale: f32, max_width: f32) -> Cow<'_, str> {
    let text = sanitize(text);
    if text_width(&text, scale) <= max_width {
        return text;
    }
    let advance = 6. * scale;
    let keep = ((max_width - advance) / advance).floor().max(0.) as usize;
    let mut cut: String = text.chars().take(keep).collect();
    if let Some(space) = cut.rfind(' ')
        && space > keep * 2 / 3
    {
        cut.truncate(space);
    }
    Cow::Owned(format!("{}…", cut.trim_end()))
}

/// Word-wrap sanitized text to `max_width`, at most `max_lines`
/// lines; the last line ellipsizes when text remains.
fn wrap(text: &str, scale: f32, max_width: f32, max_lines: usize) -> Vec<String> {
    let text = sanitize(text);
    let advance = 6. * scale;
    let per_line = (max_width / advance).floor().max(1.) as usize;
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        if word.is_empty() {
            continue;
        }
        let needed = if line.is_empty() {
            word.chars().count()
        } else {
            line.chars().count() + 1 + word.chars().count()
        };
        if needed > per_line && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            if lines.len() == max_lines {
                break;
            }
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if lines.len() < max_lines && !line.is_empty() {
        lines.push(line);
    }
    if let Some(last) = lines.last_mut()
        && text_width(last, scale) > max_width
    {
        *last = truncate(last, scale, max_width).into_owned();
    }
    lines
}

/// Draw one sanitized, ellipsized line; returns its drawn width.
/// Coordinates, scale, colour and bound are the drawing primitive's
/// whole contract, hence the argument count.
#[allow(clippy::too_many_arguments)]
fn draw_line(
    batch: &mut risco::Batch,
    font: BitmapFont<'_>,
    text: &str,
    x: f32,
    y: f32,
    scale: f32,
    color: Color,
    max_width: f32,
) -> DrawResult<f32> {
    let text = truncate(text, scale, max_width);
    let width = text_width(&text, scale);
    if !text.is_empty() {
        font.draw(batch, &text, x, y, scale, color)?;
    }
    Ok(width)
}

/// Outline in a given colour/weight (cards, hover).
fn outline_color(
    batch: &mut risco::Batch,
    rect: telaneutra_ui::layout::Rect,
    weight: f32,
    color: Color,
) -> DrawResult {
    batch.rect(rect.x, rect.y, rect.w, weight, color)?;
    batch.rect(rect.x, rect.y + rect.h - weight, rect.w, weight, color)?;
    batch.rect(rect.x, rect.y, weight, rect.h, color)?;
    batch.rect(rect.x + rect.w - weight, rect.y, weight, rect.h, color)
}

const BORDER: Color = [42, 54, 76, 255];
const CHIP_BG: Color = [30, 40, 58, 255];
const HDR_BG: Color = [74, 52, 128, 255];
const VOICE_BG: Color = [18, 74, 66, 255];

/// Mini flag colour blocks for a language chip: identity without
/// an emoji font or image assets.
fn flag_blocks(batch: &mut risco::Batch, code: &str, x: f32, y: f32) -> DrawResult {
    // Brazil is not horizontal stripes: green field, yellow
    // diamond, blue disc. Stripes read as another flag entirely
    // at chip size.
    if code == "PT-BR" {
        const GREEN: Color = [0, 156, 59, 255];
        const YELLOW: Color = [255, 223, 0, 255];
        const BLUE: Color = [0, 39, 118, 255];
        batch.rect(x, y, 16., 12., GREEN)?;
        // Diamond as stacked rows, widest at the middle.
        for (row, half) in [(0., 1.), (2., 3.), (4., 5.), (6., 5.), (8., 3.), (10., 1.)] {
            batch.rect(x + 8. - half, y + row, half * 2., 2., YELLOW)?;
        }
        batch.rect(x + 6., y + 4., 4., 4., BLUE)?;
        return Ok(());
    }
    let stripes: &[Color] = match code {
        "EN" => &[[178, 34, 52, 255], [245, 245, 245, 255], [60, 59, 110, 255]],
        "ES" => &[[170, 21, 27, 255], [241, 191, 0, 255], [170, 21, 27, 255]],
        "FR" => &[[0, 85, 164, 255], [245, 245, 245, 255], [239, 65, 53, 255]],
        "DE" => &[[20, 20, 20, 255], [221, 0, 0, 255], [255, 206, 0, 255]],
        "IT" => &[[0, 140, 69, 255], [245, 245, 245, 255], [205, 33, 42, 255]],
        "JA" => &[
            [245, 245, 245, 255],
            [188, 0, 45, 255],
            [245, 245, 245, 255],
        ],
        "KO" => &[[245, 245, 245, 255], [205, 46, 58, 255], [0, 71, 160, 255]],
        _ => &[[90, 104, 128, 255]],
    };
    let stripe_h = 12. / stripes.len() as f32;
    for (index, color) in stripes.iter().enumerate() {
        batch.rect(x, y + index as f32 * stripe_h, 16., stripe_h, *color)?;
    }
    Ok(())
}

/// Draw badge chips left to right until `max_x`; returns x after
/// the last chip. Overflow collapses into a `+n` chip.
fn draw_badges(
    batch: &mut risco::Batch,
    font: BitmapFont<'_>,
    badges: &[telaneutra_ui::Badge],
    mut x: f32,
    y: f32,
    max_x: f32,
) -> DrawResult<f32> {
    const SCALE: f32 = 1.25;
    for (index, badge) in badges.iter().enumerate() {
        let flag = matches!(badge.kind, telaneutra_ui::BadgeKind::Language(_));
        let label = sanitize(&badge.label);
        let chip_w = text_width(&label, SCALE) + if flag { 34. } else { 18. };
        if x + chip_w > max_x {
            let more = format!("+{}", badges.len() - index);
            let more_w = text_width(&more, SCALE) + 18.;
            if x + more_w <= max_x {
                batch.rect(x, y, more_w, 20., CHIP_BG)?;
                font.draw(batch, &more, x + 9., y + 5., SCALE, MUTED)?;
                x += more_w + 6.;
            }
            break;
        }
        let (bg, fg) = match badge.kind {
            telaneutra_ui::BadgeKind::Quality => (ACCENT, BG),
            telaneutra_ui::BadgeKind::Hdr => (HDR_BG, TEXT),
            telaneutra_ui::BadgeKind::Voice => (VOICE_BG, TEXT),
            _ => (CHIP_BG, TEXT),
        };
        batch.rect(x, y, chip_w, 20., bg)?;
        let mut text_x = x + 9.;
        if let telaneutra_ui::BadgeKind::Language(code) = badge.kind {
            flag_blocks(batch, code, x + 7., y + 4.)?;
            text_x = x + 28.;
        }
        font.draw(batch, &label, text_x, y + 5., SCALE, fg)?;
        x += chip_w + 6.;
    }
    Ok(x)
}

fn draw(
    scene: &mut Scene,
    size: [f32; 2],
    font: BitmapFont<'_>,
    app: &App,
    pointer: &Pointer,
    rows: &[Row],
) -> DrawResult {
    if app.screen() == Screen::Streams {
        return draw_detail(scene, size, font, app, pointer, rows);
    }
    let [w, h] = size;
    scene.clear = BG;
    let batch = &mut scene.overlay;
    let layout = Layout::shell(size, app.focus(), rows.len());
    batch.rect(0., 0., telaneutra_ui::layout::SIDEBAR_W, h, SIDEBAR)?;
    font.draw(batch, "telaneutra", 24., 26., 2., ACCENT)?;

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
            outline_color(batch, rect, 1., ACCENT)?;
        }
        let text_color = if color == ACCENT { BG } else { TEXT };
        font.draw(
            batch,
            screen.label(app.locale()),
            rect.x + 16.,
            rect.y + 15.,
            2.,
            text_color,
        )?;
    }
    let account = match app.login_phase() {
        telaneutra_ui::app::LoginPhase::SignedIn { email } => email
            .clone()
            .unwrap_or_else(|| app.locale().strings().signed_in.to_owned()),
        _ => app.locale().strings().local_only.to_owned(),
    };
    draw_line(
        batch,
        font,
        &account,
        24.,
        h - 36.,
        1.5,
        MUTED,
        telaneutra_ui::layout::SIDEBAR_W - 48.,
    )?;

    // Content column. Geometry and paging come from the same
    // Layout the pointer hit-tests against.
    let (x, width) = layout.content();
    draw_line(
        batch,
        font,
        app.screen().label(app.locale()),
        x,
        26.,
        3.,
        TEXT,
        width,
    )?;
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
        outline_color(batch, rect, 1., BORDER)?;
        if pointer.hover() == Some(Focus::Content(offset)) && !is_focused {
            outline_color(batch, rect, 1., ACCENT)?;
        }
        if is_focused {
            batch.rect(rect.x, rect.y, 4., rect.h, ACCENT)?;
        }
        let label_color = if color == ACCENT { BG } else { TEXT };
        let detail_color = if color == ACCENT { BG } else { MUTED };
        // Settings carry their value as a right-aligned chip; the
        // label then centres vertically in the card.
        if matches!(row.kind, RowKind::Setting(_)) && !row.detail.is_empty() {
            let chip_w = text_width(&sanitize(&row.detail), 1.25) + 20.;
            let chip_x = rect.x + rect.w - chip_w - 16.;
            batch.rect(chip_x, rect.y + 20., chip_w, 24., CHIP_BG)?;
            draw_line(
                batch,
                font,
                &row.detail,
                chip_x + 10.,
                rect.y + 26.,
                1.25,
                ACCENT,
                chip_w - 16.,
            )?;
            draw_line(
                batch,
                font,
                &row.label,
                x + 20.,
                rect.y + 22.,
                2.,
                label_color,
                width - chip_w - 56.,
            )?;
            continue;
        }
        if let Some(view) = app.field_view_for(&row.kind, offset) {
            // Field: placeholder muted, selection highlighted,
            // caret at its real position, text windowed so the
            // caret never leaves the card.
            if view.focused {
                outline_color(batch, rect, 1., ACCENT)?;
            }
            let max_chars = (((width - 40.) / 12.).floor() as usize).max(1);
            let chars = view.display.chars().count();
            let start = if view.placeholder {
                0
            } else {
                field_window(view.caret, chars, max_chars)
            };
            let visible: String = view.display.chars().skip(start).take(max_chars).collect();
            if let Some((sel_start, sel_end)) = view.selection {
                let from = sel_start.max(start);
                let to = sel_end.min(start + max_chars);
                if from < to {
                    batch.rect(
                        x + 18. + (from - start) as f32 * 12.,
                        rect.y + 8.,
                        (to - from) as f32 * 12.,
                        24.,
                        [32, 92, 80, 255],
                    )?;
                }
            }
            let field_color = if view.placeholder { MUTED } else { label_color };
            draw_line(
                batch,
                font,
                &visible,
                x + 20.,
                rect.y + 11.,
                2.,
                field_color,
                width - 40.,
            )?;
            if view.focused {
                let caret_x = x + 19. + (view.caret - start) as f32 * 12.;
                batch.rect(caret_x, rect.y + 10., 3., 20., ACCENT)?;
            }
        } else {
            draw_line(
                batch,
                font,
                &row.label,
                x + 20.,
                rect.y + 11.,
                2.,
                label_color,
                width - 40.,
            )?;
        }
        if !row.detail.is_empty() {
            draw_line(
                batch,
                font,
                &row.detail,
                x + 20.,
                rect.y + 38.,
                1.5,
                detail_color,
                width - 40.,
            )?;
        }
    }

    if let Some(status) = app.status() {
        draw_line(batch, font, status, x, h - 36., 1.5, ACCENT, width)?;
    }
    let _ = w;
    Ok(())
}

/// Deterministic backdrop palette from the title: a generated
/// gradient stands in for the backdrop image until an image
/// decoder lands, so the detail header never looks broken and no
/// third-party asset ships with the app.
fn backdrop_palette(title: &str) -> (Color, Color) {
    let mut hash: u32 = 2_166_136_261;
    for byte in title.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    let palettes: [(Color, Color); 6] = [
        ([64, 32, 18, 255], [16, 12, 24, 255]),
        ([18, 48, 64, 255], [10, 14, 28, 255]),
        ([42, 18, 64, 255], [14, 10, 26, 255]),
        ([16, 58, 44, 255], [10, 18, 22, 255]),
        ([70, 44, 16, 255], [22, 14, 10, 255]),
        ([24, 34, 78, 255], [10, 12, 30, 255]),
    ];
    palettes[(hash % 6) as usize]
}

/// Streams screen as a detail page: work header on the left
/// (backdrop gradient, logo title, year/runtime/rating, genres,
/// summary, cast), stream cards on the right with seeders/size
/// right-aligned and badge/flag chips under the title.
fn draw_detail(
    scene: &mut Scene,
    size: [f32; 2],
    font: BitmapFont<'_>,
    app: &App,
    pointer: &Pointer,
    rows: &[Row],
) -> DrawResult {
    let [w, h] = size;
    scene.clear = BG;
    let batch = &mut scene.overlay;
    let layout = Layout::detail(size, app.focus(), rows.len());
    let detail_w = layout.detail_width();
    let streams = app.streams();
    let detail = streams.and_then(|state| state.detail.as_ref());
    let title = detail
        .map(|detail| detail.title.clone())
        .or_else(|| streams.map(|state| state.title.clone()))
        .unwrap_or_else(|| app.locale().strings().streams.to_owned());

    // Backdrop gradient, top-lit, fading into the background.
    let (top_color, bottom_color) = backdrop_palette(&title);
    let bands = 48;
    for band in 0..bands {
        let t = band as f32 / bands as f32;
        let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t) as u8;
        batch.rect(
            0.,
            h * t,
            detail_w,
            h / bands as f32 + 1.,
            [
                mix(top_color[0], bottom_color[0]),
                mix(top_color[1], bottom_color[1]),
                mix(top_color[2], bottom_color[2]),
                255,
            ],
        )?;
    }
    batch.rect(detail_w - 1., 0., 1., h, BORDER)?;

    let pad = 28.;
    let inner = detail_w - pad * 2.;
    let mut y = (h * 0.30).max(36.);
    // Logo title, up to two lines.
    for line in wrap(&title, 3., inner, 2) {
        font.draw(batch, &line, pad, y, 3., TEXT)?;
        y += 34.;
    }
    y += 8.;
    if let Some(detail) = detail {
        let mut meta_line = String::new();
        if let Some(release) = &detail.release_info {
            meta_line.push_str(release);
        }
        if let Some(runtime) = &detail.runtime {
            if !meta_line.is_empty() {
                meta_line.push_str("  •  ");
            }
            meta_line.push_str(runtime);
        }
        if let Some(rating) = detail.rating {
            if !meta_line.is_empty() {
                meta_line.push_str("  •  ");
            }
            meta_line.push_str(&format!("★ {rating:.1}"));
        }
        if !meta_line.is_empty() {
            draw_line(batch, font, &meta_line, pad, y, 1.5, ACCENT, inner)?;
            y += 28.;
        }
        if !detail.genres.is_empty() {
            draw_line(
                batch,
                font,
                &detail.genres.join("  •  "),
                pad,
                y,
                1.5,
                MUTED,
                inner,
            )?;
            y += 32.;
        }
        if let Some(summary) = &detail.summary {
            for line in wrap(summary, 1.5, inner, 8) {
                font.draw(batch, &line, pad, y, 1.5, TEXT)?;
                y += 21.;
            }
            y += 14.;
        }
        if !detail.director.is_empty() {
            draw_line(
                batch,
                font,
                app.locale().strings().director,
                pad,
                y,
                1.25,
                MUTED,
                inner,
            )?;
            y += 19.;
            for line in wrap(&detail.director.join(", "), 1.5, inner, 2) {
                font.draw(batch, &line, pad, y, 1.5, TEXT)?;
                y += 21.;
            }
            y += 10.;
        }
        if !detail.cast.is_empty() {
            draw_line(
                batch,
                font,
                app.locale().strings().cast,
                pad,
                y,
                1.25,
                MUTED,
                inner,
            )?;
            y += 19.;
            for line in wrap(&detail.cast.join(", "), 1.5, inner, 3) {
                font.draw(batch, &line, pad, y, 1.5, TEXT)?;
                y += 21.;
            }
        }
    } else {
        draw_line(
            batch,
            font,
            app.locale().strings().loading_details,
            pad,
            y,
            1.5,
            MUTED,
            inner,
        )?;
    }

    // Stream cards, right column.
    let (x, width) = layout.content();
    let count = match streams.map(|state| &state.phase) {
        Some(telaneutra_ui::StreamsPhase::Loaded { streams, .. }) => streams.len(),
        _ => 0,
    };
    draw_line(
        batch,
        font,
        app.locale().strings().streams,
        x,
        26.,
        3.,
        TEXT,
        width,
    )?;
    if count > 0 {
        let label = fill(
            app.locale().strings().stream_options,
            &[("count", &count.to_string())],
        );
        let label_w = text_width(&label, 1.5);
        draw_line(
            batch,
            font,
            &label,
            x + width - label_w,
            34.,
            1.5,
            MUTED,
            label_w + 4.,
        )?;
    }
    let focused = match app.focus() {
        Focus::Content(index) => Some(index),
        Focus::Nav(_) => None,
    };
    let choices = match streams.map(|state| &state.phase) {
        Some(telaneutra_ui::StreamsPhase::Loaded { streams, .. }) => Some(streams),
        _ => None,
    };
    for (offset, row) in rows
        .iter()
        .enumerate()
        .skip(layout.page_start())
        .take(layout.visible())
    {
        let rect = layout.row_rect(offset).expect("visible row has a rect");
        let is_focused = focused == Some(offset);
        let color = if pointer.pressed() == Some(Focus::Content(offset)) {
            ACCENT
        } else if is_focused || pointer.hover() == Some(Focus::Content(offset)) {
            PANEL_FOCUSED
        } else {
            PANEL
        };
        batch.rect(rect.x, rect.y, rect.w, rect.h, color)?;
        outline_color(batch, rect, 1., BORDER)?;
        if pointer.hover() == Some(Focus::Content(offset)) && !is_focused {
            outline_color(batch, rect, 1., ACCENT)?;
        }
        if is_focused {
            batch.rect(rect.x, rect.y, 4., rect.h, ACCENT)?;
        }
        let label_color = if color == ACCENT { BG } else { TEXT };
        let detail_color = if color == ACCENT { BG } else { MUTED };
        let choice = match row.kind {
            RowKind::Stream(index) => choices.and_then(|list| list.get(index)),
            _ => None,
        };
        // Seeders + size right-aligned on the title line.
        let mut title_max = width - 40.;
        if let Some(choice) = choice {
            let mut right = String::new();
            if let Some(seeders) = choice.meta.seeders {
                right.push_str(&fill(
                    app.locale().strings().seeds,
                    &[("count", &seeders.to_string())],
                ));
            }
            if let Some(size) = choice.meta.size_label() {
                if !right.is_empty() {
                    right.push_str("  •  ");
                }
                right.push_str(&size);
            }
            if !right.is_empty() {
                let right_w = text_width(&right, 1.5);
                draw_line(
                    batch,
                    font,
                    &right,
                    rect.x + rect.w - right_w - 18.,
                    rect.y + 13.,
                    1.5,
                    if color == ACCENT { BG } else { ACCENT },
                    right_w + 4.,
                )?;
                title_max -= right_w + 24.;
            }
        }
        draw_line(
            batch,
            font,
            &row.label,
            x + 20.,
            rect.y + 10.,
            2.,
            label_color,
            title_max,
        )?;
        if let Some(choice) = choice {
            let badges: Vec<_> = telaneutra_ui::stream_badges(choice, app.locale())
                .into_iter()
                .filter(|badge| {
                    badge.kind != telaneutra_ui::BadgeKind::Swarm
                        || choice
                            .meta
                            .source
                            .as_deref()
                            .is_some_and(|source| badge.label == source)
                })
                .collect();
            draw_badges(
                batch,
                font,
                &badges,
                x + 20.,
                rect.y + 36.,
                rect.x + rect.w - 16.,
            )?;
        }
        if !row.detail.is_empty() {
            draw_line(
                batch,
                font,
                &row.detail,
                x + 20.,
                rect.y + 62.,
                1.25,
                detail_color,
                width - 40.,
            )?;
        }
    }
    if let Some(status) = app.status() {
        draw_line(batch, font, status, x, h - 36., 1.5, ACCENT, width)?;
    } else {
        draw_line(
            batch,
            font,
            app.locale().strings().esc_back,
            x,
            h - 36.,
            1.25,
            MUTED,
            width,
        )?;
    }
    let _ = w;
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
    rows: &[Row],
) -> DrawResult {
    let batch = &mut scene.overlay;
    let snapshot = app.playback().and_then(|p| p.snapshot.as_ref());
    let title = app
        .playback()
        .map(|p| p.title.clone())
        .unwrap_or_else(|| app.locale().strings().playback.to_owned());

    // Top HUD bar.
    batch.rect(0., 0., w, 108., [8, 10, 16, 210])?;
    let title = truncate(&title, 2., w - 48.);
    font.draw(batch, &title, 24., 14., 2., TEXT)?;
    let (state_line, metrics_line, torrent_line) = match snapshot {
        Some(snap) => {
            let state = format!(
                "{}  {} / {}  {}",
                snap.state.name(),
                clock(snap.position.as_secs_f64()),
                snap.duration
                    .map(|d| clock(d.as_secs_f64()))
                    .unwrap_or_else(|| "--:--".to_owned()),
                fill(
                    app.locale().strings().buffered,
                    &[(
                        "seconds",
                        &format!("{:.1}", snap.buffered.as_nanos() as f64 / 1e9),
                    )],
                ),
            );
            let ttff = snap
                .metrics
                .ttff
                .map(|t| format!("{}ms", t.as_nanos() / 1_000_000))
                .unwrap_or_else(|| "-".to_owned());
            let backend = telaneutra_ui::playback::backend_label(&snap.metrics);
            let metrics = fill(
                app.locale().strings().hud_metrics,
                &[
                    ("ttff", &ttff),
                    ("stalls", &snap.metrics.stalls.to_string()),
                    (
                        "seconds",
                        &format!("{:.1}", snap.metrics.stall_duration.as_nanos() as f64 / 1e9),
                    ),
                    ("frames", &snap.metrics.frames_presented.to_string()),
                    (
                        "dropped",
                        &(snap.metrics.frames_dropped_late
                            + snap.metrics.frames_dropped_by_presenter
                            + snap.convert_errors)
                            .to_string(),
                    ),
                    ("backend", &backend),
                ],
            );
            let torrent = snap.torrent.map(|stats| {
                fill(
                    app.locale().strings().hud_torrent,
                    &[
                        ("peers", &stats.peers_connected.to_string()),
                        ("rate", &format!("{:.1}", stats.download_bps as f64 / 1e6)),
                        ("pct", &format!("{:.0}", stats.progress_fraction() * 100.0)),
                        ("have", &stats.pieces_have.to_string()),
                        ("total", &stats.pieces_total.to_string()),
                    ],
                )
            });
            (state, metrics, torrent)
        }
        None => (
            app.locale().strings().opening.to_owned(),
            app.locale().strings().buffering.to_owned(),
            None,
        ),
    };
    let state_line = truncate(&state_line, 1.5, w - 48.);
    font.draw(batch, &state_line, 24., 42., 1.5, ACCENT)?;
    let metrics_line = truncate(&metrics_line, 1.5, w - 48.);
    font.draw(batch, &metrics_line, 24., 64., 1.5, MUTED)?;
    if let Some(torrent_line) = torrent_line {
        let torrent_line = truncate(&torrent_line, 1.5, w - 48.);
        font.draw(batch, &torrent_line, 24., 86., 1.5, MUTED)?;
    }
    if let Some(notice) = snapshot.and_then(|snap| snap.notice.as_deref()) {
        let notice = truncate(notice, 1.5, w - 48.);
        let notice_w = text_width(&notice, 1.5);
        font.draw(
            batch,
            &notice,
            (w - notice_w - 24.).max(24.),
            14.,
            1.5,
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
        let strings = app.locale().strings();
        let label = if snap.state == telaneutra_player::StateKind::Seeking {
            strings.seeking
        } else {
            strings.buffering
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
            let line = truncate(line, 2., w - 96.);
            let line_w = text_width(&line, 2.);
            let x = (w - line_w) / 2.;
            let y = cue_y + index as f32 * 28.;
            batch.rect(x - 10., y - 4., line_w + 20., 28., [0, 0, 0, 180])?;
            font.draw(batch, &line, x, y, 2., TEXT)?;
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
            outline_color(batch, rect, 1., ACCENT)?;
        }
        if focused == Some(index) {
            batch.rect(rect.x, rect.y, rect.w, 5., ACCENT)?;
        }
        let label = truncate(&row.label, 2., rect.w - 20.);
        let label_color = if color == ACCENT { BG } else { TEXT };
        font.draw(batch, &label, rect.x + 12., rect.y + 14., 2., label_color)?;
        if !row.detail.is_empty() {
            let detail = truncate(&row.detail, 1.25, rect.w - 20.);
            font.draw(batch, &detail, rect.x + 12., rect.y + 42., 1.25, MUTED)?;
        }
    }
    let hint = app.locale().strings().playback_hint;
    let hint = truncate(hint, 1.25, w - 48.);
    font.draw(batch, &hint, 24., h - 20., 1.25, MUTED)?;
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
        let mut modifiers = Modifiers::default();
        let size = Viewport::new([1280, 720], [1280, 720], 1.);

        let mut before = Scene::default();
        draw(
            &mut before,
            [1280., 720.],
            font,
            &app,
            &pointer,
            &app.content_rows(),
        )
        .unwrap();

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
            for action in translate(event, &app, &mut pointer, &mut modifiers, size) {
                app.handle_input(action);
            }
        }
        assert_eq!(app.screen(), Screen::Settings);
        assert_eq!(app.focus(), Focus::Nav(3));

        let mut after = Scene::default();
        draw(
            &mut after,
            [1280., 720.],
            font,
            &app,
            &pointer,
            &app.content_rows(),
        )
        .unwrap();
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
            &mut modifiers,
            size,
        );
        assert_eq!(app.focus(), Focus::Nav(3));
        draw(
            &mut hovered,
            [1280., 720.],
            font,
            &app,
            &pointer,
            &app.content_rows(),
        )
        .unwrap();
        assert_ne!(after.overlay.vertices(), hovered.overlay.vertices());
        assert_eq!(cursor_shape(&app, &pointer), CursorShape::Pointer);
    }

    #[test]
    fn scaled_pointer_hits_logical_layout_and_overlay_scales() {
        // 150% Wayland: buffer 1920x1080, logical 1280x720.
        // Risco reports buffer px; layout/drawing are logical.
        let viewport = Viewport::new([1920, 1080], [1280, 720], 1.5);
        assert_eq!(viewport.factor, [1.5, 1.5]);
        let mut app = App::new();
        let mut pointer = Pointer::new();
        let mut modifiers = Modifiers::default();
        let logical = Layout::shell([1280., 720.], app.focus(), app.content_rows().len())
            .nav_rect(3)
            .center();
        let buffer = [logical[0] * 1.5, logical[1] * 1.5];
        for event in [
            InputEvent::PointerMotion { position: buffer },
            InputEvent::PointerButton {
                button: PointerButton::LEFT,
                pressed: true,
            },
            InputEvent::PointerButton {
                button: PointerButton::LEFT,
                pressed: false,
            },
        ] {
            for action in translate(event, &app, &mut pointer, &mut modifiers, viewport) {
                app.handle_input(action);
            }
        }
        assert_eq!(app.screen(), Screen::Settings);
        assert_eq!(pointer.position(), Some(logical));

        // Overlay vertices scale back to buffer space; 1x is identity.
        let font = BitmapFont::new(&glyphs::GLYPHS, Some('?')).unwrap();
        let mut scene = Scene::default();
        draw(
            &mut scene,
            [1280., 720.],
            font,
            &app,
            &pointer,
            &app.content_rows(),
        )
        .unwrap();
        let before: Vec<_> = scene.overlay.vertices().to_vec();
        viewport.scale_overlay(&mut scene);
        for (scaled, original) in scene.overlay.vertices().iter().zip(&before) {
            assert_eq!(scaled.position[0], original.position[0] * 1.5);
            assert_eq!(scaled.position[1], original.position[1] * 1.5);
        }
        let mut identity = Scene::default();
        draw(
            &mut identity,
            [1280., 720.],
            font,
            &app,
            &pointer,
            &app.content_rows(),
        )
        .unwrap();
        let copy = identity.overlay.vertices().to_vec();
        Viewport::new([1280, 720], [1280, 720], 1.).scale_overlay(&mut identity);
        assert_eq!(identity.overlay.vertices(), copy.as_slice());
    }

    #[test]
    fn brazil_flag_is_diamond_not_stripes() {
        let mut batch = risco::Batch::default();
        flag_blocks(&mut batch, "PT-BR", 0., 0.).unwrap();
        let vertices = batch.vertices();
        // Green field first, full 16x12.
        assert!(vertices[..4].iter().all(|v| v.color == [0, 156, 59, 255]));
        // No full-width yellow or blue stripe (that reads as
        // another flag); yellow/blue stay inside the diamond/disc.
        for vertex in vertices {
            if vertex.color == [255, 223, 0, 255] || vertex.color == [0, 39, 118, 255] {
                assert!(vertex.position[0] > 0. && vertex.position[0] < 16.);
            }
        }
        assert!(vertices.iter().any(|v| v.color == [255, 223, 0, 255]));
        assert!(vertices.iter().any(|v| v.color == [0, 39, 118, 255]));
    }

    #[test]
    fn fake_clipboard_paste_copy_cut_through_translate_and_route() {
        // Headless interaction: exact risco key events in, fake
        // clipboard as the system boundary, app state out.
        let mut app = App::new();
        let mut pointer = Pointer::new();
        let mut modifiers = Modifiers::default();
        let size = Viewport::new([1280, 720], [1280, 720], 1.);
        let fake = clipboard::FakeClipboard::with_text("https://addons.example.com/manifest.json");
        let (commands, _worker_rx) = std::sync::mpsc::channel::<Command>();
        let (playback_commands, _playback_rx) = std::sync::mpsc::channel::<PlaybackCommand>();
        let drive =
            |app: &mut App, modifiers: &mut Modifiers, pointer: &mut Pointer, event: InputEvent| {
                for action in translate(event, app, pointer, modifiers, size) {
                    let action = if action == Input::Paste {
                        Input::InsertText(fake.paste().unwrap())
                    } else {
                        action
                    };
                    for command in app.handle_input(action) {
                        route_command(command, &fake, &commands, &playback_commands, app);
                    }
                }
            };
        // Nav: Home -> Library -> Addons, Right into the field.
        for key in [Key::DOWN, Key::DOWN, Key::RIGHT] {
            drive(
                &mut app,
                &mut modifiers,
                &mut pointer,
                InputEvent::Key { key, pressed: true },
            );
        }
        assert!(app.is_editing());
        let chord = |key: Key| {
            [
                InputEvent::Key {
                    key: Key::LEFT_CONTROL,
                    pressed: true,
                },
                InputEvent::Key { key, pressed: true },
                InputEvent::Text('v'),
                InputEvent::Key {
                    key: Key::LEFT_CONTROL,
                    pressed: false,
                },
            ]
        };
        // Ctrl+V pastes; the Text('v') chord echo is suppressed.
        for event in chord(Key::V) {
            drive(&mut app, &mut modifiers, &mut pointer, event);
        }
        assert_eq!(
            app.content_rows()[0].label,
            "https://addons.example.com/manifest.json"
        );
        // Ctrl+A + Ctrl+C copies the whole field to the fake.
        for event in chord(Key::A).into_iter().chain(chord(Key::C)) {
            drive(&mut app, &mut modifiers, &mut pointer, event);
        }
        assert_eq!(
            fake.paste().as_deref(),
            Some("https://addons.example.com/manifest.json")
        );
        // Ctrl+X cuts the selection, clipboard keeps the text.
        for event in chord(Key::X) {
            drive(&mut app, &mut modifiers, &mut pointer, event);
        }
        assert_eq!(app.content_rows()[0].label, "Paste the addon URL (Ctrl+V)");
        assert_eq!(
            fake.paste().as_deref(),
            Some("https://addons.example.com/manifest.json")
        );
        // Focus leave clears modifiers: typing works again.
        drive(
            &mut app,
            &mut modifiers,
            &mut pointer,
            InputEvent::Key {
                key: Key::LEFT_CONTROL,
                pressed: true,
            },
        );
        drive(
            &mut app,
            &mut modifiers,
            &mut pointer,
            InputEvent::KeyboardLeave,
        );
        drive(
            &mut app,
            &mut modifiers,
            &mut pointer,
            InputEvent::Text('x'),
        );
        assert_eq!(app.content_rows()[0].label, "x");
    }

    #[test]
    fn glyph_table_is_valid_and_covers_typed_urls_and_email() {
        // BitmapFont::new validates ascending order and row shapes.
        let font = BitmapFont::new(&glyphs::GLYPHS, Some('?')).unwrap();
        for text in [
            "https://addons.example.com/a_b-c~d/manifest.json?x=1&y=2#frag",
            "user+tag@example.com",
            "Library - heart, apple",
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

    #[test]
    fn streams_screenshot_headless() {
        // Proof harness: TELANEUTRA_SCREENSHOT=/path/out.ppm renders the
        // streams list through risco's CPU renderer, no window/GPU.
        let Some(path) = std::env::var_os("TELANEUTRA_SCREENSHOT") else {
            return;
        };
        let font = BitmapFont::new(&glyphs::GLYPHS, Some('?')).unwrap();
        let app = App::streams_preview(
            "Example Movie (2024)",
            telaneutra_ui::playback::preview_choices(),
            Some(telaneutra_ui::playback::preview_detail()),
        );
        let pointer = Pointer::new();
        let mut scene = Scene::default();
        draw(
            &mut scene,
            [1280., 720.],
            font,
            &app,
            &pointer,
            &app.content_rows(),
        )
        .unwrap();
        let textured = TexturedBatch::default();
        let mut offscreen = risco::Offscreen::new(1280, 720).unwrap();
        offscreen
            .draw_composition(&Composition {
                clear: scene.clear,
                camera: Camera::default(),
                layers: [Layer::TexturedFlat(&textured), Layer::Flat(&scene.overlay)],
            })
            .unwrap();
        let mut ppm = b"P6\n1280 720\n255\n".to_vec();
        for px in offscreen.pixels().as_chunks::<4>().0 {
            ppm.extend_from_slice(&px[..3]);
        }
        std::fs::write(path, ppm).unwrap();
    }
}
