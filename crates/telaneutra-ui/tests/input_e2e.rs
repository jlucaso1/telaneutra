//! Headless interaction proof: pointer motion/press/release at
//! the exact rects the shell draws must change app state and
//! screen. This drives the same `Pointer` + `Layout` + `App`
//! path `main.rs` routes risco events through; only the window
//! and the present are absent. Regression test for "nothing
//! clicks, everything is static": the shell used to drop every
//! pointer event in translation.

use telaneutra_ui::app::{Focus, Screen};
use telaneutra_ui::layout::{Button, Layout, Pointer};
use telaneutra_ui::{App, Command, Input};

const SIZE: [f32; 2] = [1280., 720.];

/// One shell frame's worth of routing for a full click at
/// `position`: motion, press, release, each input applied to the
/// app in order. Returns every command the click produced.
fn click(app: &mut App, pointer: &mut Pointer, position: [f32; 2]) -> Vec<Command> {
    let mut commands = Vec::new();
    let layout = |app: &App| Layout::shell(SIZE, app.focus(), app.content_rows().len());
    pointer.motion(layout(app), position);
    for input in pointer.press(layout(app), Button::Primary, None) {
        commands.extend(app.handle_input(input));
    }
    for input in pointer.release(layout(app), Button::Primary, None) {
        commands.extend(app.handle_input(input));
    }
    commands
}

fn nav_center(index: usize) -> [f32; 2] {
    Layout::shell(SIZE, Focus::Nav(0), 0)
        .nav_rect(index)
        .center()
}

fn row_center(app: &App, index: usize) -> [f32; 2] {
    Layout::shell(SIZE, app.focus(), app.content_rows().len())
        .row_rect(index)
        .expect("row is on the visible page")
        .center()
}

#[test]
fn clicking_nav_switches_screen_and_focus() {
    let mut app = App::new();
    let mut pointer = Pointer::new();
    assert_eq!(app.screen(), Screen::Home);

    // Settings is nav index 3, Login 4, back to Home 0.
    click(&mut app, &mut pointer, nav_center(3));
    assert_eq!(app.screen(), Screen::Settings);
    assert_eq!(app.focus(), Focus::Nav(3));

    click(&mut app, &mut pointer, nav_center(4));
    assert_eq!(app.screen(), Screen::Login);
    assert_eq!(app.focus(), Focus::Nav(4));

    click(&mut app, &mut pointer, nav_center(0));
    assert_eq!(app.screen(), Screen::Home);
    assert_eq!(app.focus(), Focus::Nav(0));
}

#[test]
fn clicking_a_setting_row_toggles_it_and_emits_save() {
    let mut app = App::new();
    let mut pointer = Pointer::new();
    click(&mut app, &mut pointer, nav_center(3)); // Settings
    let before = app.preferences().subtitles_enabled;

    // Row 1 is the subtitles toggle.
    let commands = {
        let pos = row_center(&app, 1);
        click(&mut app, &mut pointer, pos)
    };
    assert_eq!(app.focus(), Focus::Content(1));
    assert_eq!(app.preferences().subtitles_enabled, !before);
    assert!(
        matches!(commands.as_slice(), [Command::SavePreferences(_)]),
        "expected one SavePreferences, got {commands:?}"
    );

    // Clicking again toggles back.
    {
        let pos = row_center(&app, 1);
        click(&mut app, &mut pointer, pos)
    };
    assert_eq!(app.preferences().subtitles_enabled, before);
}

#[test]
fn clicking_a_field_focuses_without_submitting_then_typing_lands() {
    let mut app = App::new();
    let mut pointer = Pointer::new();
    click(&mut app, &mut pointer, nav_center(2)); // Addons

    // Row 0 is the URL field: click takes focus, emits nothing,
    // and does not run the install submit.
    let commands = {
        let pos = row_center(&app, 0);
        click(&mut app, &mut pointer, pos)
    };
    assert!(commands.is_empty(), "field click submitted: {commands:?}");
    assert_eq!(app.focus(), Focus::Content(0));
    assert!(app.is_editing());
    assert_eq!(app.status(), None);

    for ch in "https://example.com/manifest.json".chars() {
        app.handle_input(Input::Text(ch));
    }
    assert_eq!(
        app.content_rows()[0].label,
        "https://example.com/manifest.json"
    );

    // Row 1 is Install: clicking it now submits the typed URL.
    let commands = {
        let pos = row_center(&app, 1);
        click(&mut app, &mut pointer, pos)
    };
    assert!(
        matches!(commands.as_slice(), [Command::InstallAddon { .. }]),
        "expected InstallAddon, got {commands:?}"
    );
    assert!(app.installing());
}

#[test]
fn hover_alone_never_steals_focus_and_drag_off_does_not_activate() {
    let mut app = App::new();
    let mut pointer = Pointer::new();
    let layout = Layout::shell(SIZE, app.focus(), app.content_rows().len());

    // Motion over Settings: hover only, screen/focus untouched.
    pointer.motion(layout, nav_center(3));
    assert_eq!(pointer.hover(), Some(Focus::Nav(3)));
    assert_eq!(app.screen(), Screen::Home);
    assert_eq!(app.focus(), Focus::Nav(0));

    // Press on the subtitles row after navigating by keyboard,
    // drag off, release: focus moved on press, toggle did not run.
    click(&mut app, &mut pointer, nav_center(3));
    let before = app.preferences().subtitles_enabled;
    let layout = Layout::shell(SIZE, app.focus(), app.content_rows().len());
    pointer.motion(layout, row_center(&app, 1));
    for input in pointer.press(layout, Button::Primary, None) {
        app.handle_input(input);
    }
    assert_eq!(app.focus(), Focus::Content(1));
    pointer.motion(layout, [640., 40.]); // title bar, no target
    for input in pointer.release(layout, Button::Primary, None) {
        app.handle_input(input);
    }
    assert_eq!(app.preferences().subtitles_enabled, before);
}

#[test]
fn wheel_over_content_steps_content_focus() {
    let mut app = App::new();
    let mut pointer = Pointer::new();
    click(&mut app, &mut pointer, nav_center(3)); // Settings, nav focus
    let layout = Layout::shell(SIZE, app.focus(), app.content_rows().len());
    pointer.motion(layout, row_center(&app, 0));
    for input in pointer.wheel(96., app.focus()) {
        app.handle_input(input);
    }
    // Focused the hovered row, then stepped down two.
    assert_eq!(app.focus(), Focus::Content(2));
    for input in pointer.wheel(-48., app.focus()) {
        app.handle_input(input);
    }
    assert_eq!(app.focus(), Focus::Content(1));
}

#[test]
fn secondary_click_is_back() {
    let mut app = App::new();
    let mut pointer = Pointer::new();
    click(&mut app, &mut pointer, nav_center(3));
    {
        let pos = row_center(&app, 0);
        click(&mut app, &mut pointer, pos)
    };
    assert_eq!(app.focus(), Focus::Content(0));

    let layout = Layout::shell(SIZE, app.focus(), app.content_rows().len());
    for input in pointer.press(layout, Button::Secondary, None) {
        app.handle_input(input);
    }
    assert_eq!(app.focus(), Focus::Nav(3));
    assert_eq!(app.screen(), Screen::Settings);
}

#[test]
fn clicking_a_stream_card_on_the_detail_page_opens_playback() {
    let mut app = App::streams_preview(
        "Duna: Parte Dois (2024)",
        telaneutra_ui::playback::preview_choices(),
        Some(telaneutra_ui::playback::preview_detail()),
    );
    // Sorted best-first: 4K card on top, seeders break quality ties.
    let rows = app.content_rows();
    assert!(rows[0].label.contains("2160p"), "{}", rows[0].label);
    assert!(!rows.iter().any(|row| row.label.contains('\n')));
    let mut pointer = Pointer::new();
    let layout = Layout::detail(SIZE, app.focus(), rows.len());
    let position = layout.row_rect(1).unwrap().center();
    pointer.motion(layout, position);
    for input in pointer.press(layout, Button::Primary, None) {
        app.handle_input(input);
    }
    let mut commands = Vec::new();
    for input in pointer.release(layout, Button::Primary, None) {
        commands.extend(app.handle_input(input));
    }
    assert_eq!(app.screen(), Screen::Playback);
    assert!(matches!(
        commands.as_slice(),
        [Command::Playback(
            telaneutra_ui::PlaybackCommand::Open { .. }
        )]
    ));
}
