#![cfg_attr(windows, windows_subsystem = "windows")]

use risco::{Control, Rect, run};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Home,
    Library,
    Addons,
    Settings,
}

fn main() -> risco::DrawResult {
    let mut screen = Screen::Home;
    run(c"veinstream", [1280, 720], |frame, scene| {
        if frame.space_pressed {
            screen = match screen {
                Screen::Home => Screen::Library,
                Screen::Library => Screen::Addons,
                Screen::Addons => Screen::Settings,
                Screen::Settings => Screen::Home,
            };
        }
        let [w, h] = frame.size;
        scene.clear = [8, 10, 16, 255];
        scene.overlay.reserve_triangles(64)?;
        let mut canvas = scene.overlay.canvas();
        canvas.rect(Rect::new(0., 0., 220., h), [13, 17, 27, 255])?;
        for (index, item) in [
            Screen::Home,
            Screen::Library,
            Screen::Addons,
            Screen::Settings,
        ]
        .iter()
        .enumerate()
        {
            let y = 96. + index as f32 * 64.;
            let color = if *item == screen {
                [52, 204, 168, 255]
            } else {
                [38, 48, 68, 255]
            };
            canvas.rect(Rect::new(24., y, 172., 44.), color)?;
        }
        let cols = ((w - 260.) / 196.).max(1.) as usize;
        for row in 0..3 {
            for col in 0..cols {
                let x = 252. + col as f32 * 196.;
                let y = 96. + row as f32 * 264.;
                if y + 240. > h {
                    continue;
                }
                canvas.rect(Rect::new(x, y, 176., 240.), [24, 32, 48, 255])?;
            }
        }
        Ok(Control::Wait)
    })
}
