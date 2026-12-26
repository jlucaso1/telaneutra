//! risco shell: window, input translation, drawing. All decisions
//! live in `vein_ui::app`; all IO lives in `vein_ui::worker`.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod glyphs;

use std::path::PathBuf;

use risco::{
    BitmapFont, Color, DrawResult, Event as WindowEvent, INPUT_QUEUE_CAPACITY, InputEvent, Key,
    Scene, with_window,
};
use vein_ui::app::{Focus, RowKind, Screen};
use vein_ui::worker::WorkerConfig;
use vein_ui::{App, Command, Input};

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
        return PathBuf::from(dir).join("veinstream");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".config").join("veinstream");
    }
    PathBuf::from(".veinstream")
}

fn main() -> DrawResult {
    let font = BitmapFont::new(&glyphs::GLYPHS, Some('?'))?;
    let dir = config_dir();
    let mut app = App::new();

    with_window(c"veinstream", [1280, 720], |window, renderer| {
        window.set_close_on_escape(false);
        let wake = window.redraw_handle()?;
        let (commands, events) = vein_ui::worker::spawn(
            WorkerConfig {
                auth_path: dir.join("auth.json"),
                preferences_path: dir.join("preferences.json"),
            },
            move || {
                let _ = wake.request_redraw();
            },
        );
        let _ = commands.send(Command::RestoreSession);
        let _ = commands.send(Command::LoadPreferences);

        let mut scene = Scene::default();
        let mut input = [InputEvent::PointerLeave; INPUT_QUEUE_CAPACITY];
        loop {
            match window.wait()? {
                WindowEvent::Close => break,
                WindowEvent::Idle => {}
                WindowEvent::Redraw { .. } => {
                    while let Ok(event) = events.try_recv() {
                        for command in app.handle_event(event) {
                            let _ = commands.send(command);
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
                            let _ = commands.send(command);
                        }
                    }
                    if exit {
                        break;
                    }
                    let size = window.size().map(|n| n as f32);
                    scene.reset();
                    draw(&mut scene, size, font, &app)?;
                    renderer.present(&scene.composition())?;
                }
            }
        }
        Ok(())
    })
}

/// Platform event -> app input. Text scalars type into fields; Space
/// confirms outside fields and types inside them (the state decides
/// what Confirm/Text mean per row, the shell only routes).
fn translate(event: InputEvent, app: &App) -> Option<Input> {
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
    font.draw(batch, "veinstream", 24., 28., 3., ACCENT)?;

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
        vein_ui::app::LoginPhase::SignedIn { email } => {
            email.clone().unwrap_or_else(|| "signed in".to_owned())
        }
        _ => "local only".to_owned(),
    };
    let account = truncate(font, &account, 2., sidebar_w - 48.);
    font.draw(batch, &account, 24., h - 40., 2., MUTED)?;

    // Content column.
    let x = sidebar_w + 32.;
    let width = (w - x - 32.).max(0.);
    font.draw(batch, app.screen().label(), x, 28., 4., TEXT)?;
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
