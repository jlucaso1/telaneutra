//! Shell geometry and the pointer state machine: the single source
//! of truth for where nav items, content rows and playback chips
//! are drawn *and* where they are hit. Before this module the draw
//! code owned the only copy of the geometry and the shell dropped
//! every pointer event, so the UI looked clickable and was not.
//!
//! Pure like [`crate::app`]: no risco types, no window. The shell
//! feeds buffer-pixel positions in and routes the returned
//! [`Input`]s to the app; tests drive the same path headlessly.
//!
//! Pointer contract:
//! - Motion/enter only moves the hover highlight (and the cursor
//!   the shell picks from it). It never steals keyboard focus, so
//!   a resting mouse cannot fight D-pad navigation.
//! - A primary press focuses the hit target at once
//!   ([`Input::FocusOn`]); releasing over the same target
//!   activates it ([`Input::Activate`]). Dragging off before the
//!   release cancels the activation, the focus stays where the
//!   press put it. Fields and info rows focus without submitting
//!   (the app decides, see `App::handle_input`).
//! - In playback, press+release on empty video area toggles pause;
//!   chips behave like content rows.
//! - A secondary press is Back. Leave/Reset forgets position,
//!   hover and any in-flight press, so a stuck press is impossible.
//! - The wheel steps the focus in the column under the pointer,
//!   accumulating fractional deltas (trackpads) into whole rows.

use crate::app::{Focus, Input, Screen};

/// Sidebar width in buffer pixels.
pub const SIDEBAR_W: f32 = 208.;
/// First nav item / content row top edge.
pub const TOP: f32 = 88.;
/// Vertical pitch of nav items and content rows.
pub const STEP: f32 = 76.;
/// Drawn nav item height (the hit slot is the full [`STEP`]).
pub const NAV_H: f32 = 48.;
/// Drawn content row height (the hit slot is the full [`STEP`]).
pub const ROW_H: f32 = STEP - 12.;
/// Stream-card pitch on the detail surface: title, badge line and
/// filename each get their own line, never overlapping.
pub const DETAIL_STEP: f32 = 92.;
/// Drawn stream-card height on the detail surface.
pub const DETAIL_ROW_H: f32 = DETAIL_STEP - 10.;
/// Playback chip top edge offset from the window bottom.
pub const CHIP_BOTTOM: f32 = 112.;
/// Playback chip height.
pub const CHIP_H: f32 = 88.;
/// Wheel pixels per focus step.
pub const WHEEL_STEP: f32 = 48.;

/// Axis-aligned rectangle in buffer pixels, +Y down (the same
/// space risco pointer positions and flat-layer drawing use).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

impl Rect {
    /// Centre point; tests click here.
    #[must_use]
    pub const fn center(self) -> [f32; 2] {
        [self.x + self.w / 2., self.y + self.h / 2.]
    }

    /// Half-open containment: shared edges belong to one rect.
    #[must_use]
    pub fn contains(self, [px, py]: [f32; 2]) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Which shell surface a layout describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    /// Sidebar nav plus content column.
    Shell,
    /// Work detail on the left, stream cards on the right.
    Detail,
    /// Full-screen playback: action chips along the bottom.
    Playback,
}

/// Geometry for one frame: window size, row count and the paging
/// window the focus implies. Built fresh per redraw / per pointer
/// event from current app state, so draw and hit can never
/// disagree about a stale frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    size: [f32; 2],
    rows: usize,
    visible: usize,
    start: usize,
    surface: Surface,
}

impl Layout {
    /// Nav + content layout. Paging is deterministic: the page
    /// containing the content focus (page 0 while nav is focused),
    /// matching what the shell has always drawn.
    #[must_use]
    pub fn shell(size: [f32; 2], focus: Focus, rows: usize) -> Self {
        Self::paged(size, focus, rows, Surface::Shell)
    }

    /// Detail layout: no sidebar, detail panel left, stream cards
    /// right. Paging follows the content focus like the shell.
    #[must_use]
    pub fn detail(size: [f32; 2], focus: Focus, rows: usize) -> Self {
        Self::paged(size, focus, rows, Surface::Detail)
    }

    fn paged(size: [f32; 2], focus: Focus, rows: usize, surface: Surface) -> Self {
        let step = match surface {
            Surface::Detail => DETAIL_STEP,
            _ => STEP,
        };
        let visible = (((size[1] - TOP - 48.) / step).floor() as usize).max(1);
        let start = match focus {
            Focus::Content(index) => (index / visible) * visible,
            Focus::Nav(_) => 0,
        };
        Self {
            size,
            rows,
            visible,
            start,
            surface,
        }
    }

    /// Playback layout: `rows` action chips across the bottom.
    #[must_use]
    pub fn playback(size: [f32; 2], rows: usize) -> Self {
        Self {
            size,
            rows,
            visible: rows,
            start: 0,
            surface: Surface::Playback,
        }
    }

    /// Window size this layout was built for.
    #[must_use]
    pub const fn size(self) -> [f32; 2] {
        self.size
    }

    /// Content column left edge and width.
    #[must_use]
    pub fn content(self) -> (f32, f32) {
        match self.surface {
            Surface::Detail => {
                let x = self.detail_width() + 28.;
                (x, (self.size[0] - x - 28.).max(0.))
            }
            _ => {
                let x = SIDEBAR_W + 32.;
                (x, (self.size[0] - x - 32.).max(0.))
            }
        }
    }

    /// Detail panel width: 38% of the window, bounded so stream
    /// cards keep a usable column on small windows.
    #[must_use]
    pub fn detail_width(self) -> f32 {
        (self.size[0] * 0.38).clamp(320., 520.)
    }

    /// Row pitch for this surface.
    #[must_use]
    pub const fn step(self) -> f32 {
        match self.surface {
            Surface::Detail => DETAIL_STEP,
            _ => STEP,
        }
    }

    /// Whether this is the detail (streams) surface.
    #[must_use]
    pub const fn is_detail(self) -> bool {
        matches!(self.surface, Surface::Detail)
    }

    /// Rows per page in the content column.
    #[must_use]
    pub const fn visible(self) -> usize {
        self.visible
    }

    /// First row index of the current page.
    #[must_use]
    pub const fn page_start(self) -> usize {
        self.start
    }

    /// Drawn rect of nav item `index`.
    #[must_use]
    pub fn nav_rect(self, index: usize) -> Rect {
        Rect {
            x: 24.,
            y: TOP + index as f32 * STEP,
            w: SIDEBAR_W - 48.,
            h: NAV_H,
        }
    }

    /// Drawn rect of content row `index`, or `None` when the row
    /// is paged out (not drawn, not hittable).
    #[must_use]
    pub fn row_rect(self, index: usize) -> Option<Rect> {
        if index < self.start || index >= self.start + self.visible || index >= self.rows {
            return None;
        }
        let (x, w) = self.content();
        Some(Rect {
            x,
            y: TOP + (index - self.start) as f32 * self.step(),
            w,
            h: match self.surface {
                Surface::Detail => DETAIL_ROW_H,
                _ => ROW_H,
            },
        })
    }

    /// Drawn rect of playback chip `index`.
    #[must_use]
    pub fn chip_rect(self, index: usize) -> Rect {
        let chip_w = (self.size[0] - 48.) / self.rows.max(1) as f32;
        Rect {
            x: 24. + index as f32 * chip_w + 4.,
            y: self.size[1] - CHIP_BOTTOM,
            w: chip_w - 8.,
            h: CHIP_H,
        }
    }

    /// Hit test one buffer-pixel position. Hit slots are the full
    /// [`STEP`] pitch, so the gap under a drawn row still belongs
    /// to that row; nav slots likewise. Playback hits only chips
    /// (`None` is the video area).
    #[must_use]
    pub fn hit(self, position: [f32; 2]) -> Option<Focus> {
        match self.surface {
            Surface::Playback => (0..self.rows)
                .find(|&index| self.chip_rect(index).contains(position))
                .map(Focus::Content),
            Surface::Detail => {
                let (x, w) = self.content();
                if position[0] < x || position[0] >= x + w || position[1] < TOP {
                    return None;
                }
                let offset = ((position[1] - TOP) / DETAIL_STEP).floor() as usize;
                let index = self.start + offset;
                (offset < self.visible && index < self.rows).then_some(Focus::Content(index))
            }
            Surface::Shell => {
                if position[0] < SIDEBAR_W {
                    let index = ((position[1] - TOP) / STEP).floor();
                    if position[1] >= TOP && index >= 0. && (index as usize) < Screen::ALL.len() {
                        return Some(Focus::Nav(index as usize));
                    }
                    return None;
                }
                let (x, w) = self.content();
                if position[0] < x || position[0] >= x + w || position[1] < TOP {
                    return None;
                }
                let offset = ((position[1] - TOP) / STEP).floor() as usize;
                let index = self.start + offset;
                (offset < self.visible && index < self.rows).then_some(Focus::Content(index))
            }
        }
    }
}

/// Pointer buttons the shell distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    /// Left / primary.
    Primary,
    /// Right / secondary: Back.
    Secondary,
    /// Anything else: ignored.
    Other,
}

/// What the pointer is doing, across events. The shell owns one;
/// every transition returns the app inputs to route, in order.
#[derive(Debug, Default)]
pub struct Pointer {
    position: Option<[f32; 2]>,
    hover: Option<Focus>,
    /// Target (or video area, `None` inside `Some`) the primary
    /// button went down on, until it comes back up.
    pressed: Option<Option<Focus>>,
    wheel: f32,
    /// Field row being drag-selected, while primary is down.
    selecting: Option<Focus>,
    /// Last field press (target, when, click count) for
    /// double-click word / triple-click select-all.
    last_press: Option<(Focus, std::time::Instant, u8)>,
}

impl Pointer {
    /// Fresh pointer: nowhere, nothing pressed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Last known position, `None` after leave/reset.
    #[must_use]
    pub const fn position(&self) -> Option<[f32; 2]> {
        self.position
    }

    /// Target under the pointer, for hover highlight and cursor.
    #[must_use]
    pub const fn hover(&self) -> Option<Focus> {
        self.hover
    }

    /// Target the primary button is currently down on, if any.
    #[must_use]
    pub const fn pressed(&self) -> Option<Focus> {
        match self.pressed {
            Some(target) => target,
            None => None,
        }
    }

    /// Enter/motion: update hover only, never focus.
    pub fn motion(&mut self, layout: Layout, position: [f32; 2]) {
        self.position = Some(position);
        self.hover = layout.hit(position);
    }

    /// Field row currently drag-selected, if any.
    #[must_use]
    pub const fn selecting(&self) -> Option<Focus> {
        self.selecting
    }

    /// Leave / input reset: forget everything, cancel any press.
    pub fn leave(&mut self) {
        self.position = None;
        self.hover = None;
        self.pressed = None;
        self.wheel = 0.;
        self.selecting = None;
        self.last_press = None;
    }

    /// Primary press on a text field at a char index: place the
    /// caret and start drag-selection; a second press within
    /// 450 ms selects the word, a third selects all.
    pub fn press_caret(&mut self, target: Focus, index: usize) -> Vec<Input> {
        self.hover = Some(target);
        self.pressed = Some(Some(target));
        self.selecting = Some(target);
        let now = std::time::Instant::now();
        let count = match self.last_press {
            Some((last, when, count))
                if last == target && now.duration_since(when).as_millis() < 450 =>
            {
                count % 3 + 1
            }
            _ => 1,
        };
        self.last_press = Some((target, now, count));
        match count {
            2 => vec![Input::SelectWord {
                focus: target,
                index,
            }],
            3 => vec![Input::FocusOn(target), Input::SelectAll],
            _ => vec![Input::PlaceCaret {
                focus: target,
                index,
                extend: false,
            }],
        }
    }

    /// Motion while drag-selecting a field: extend the selection
    /// to the char index under the pointer (shell-computed from
    /// the field's text metrics, valid even outside the row).
    pub fn drag(&mut self, layout: Layout, position: [f32; 2], index: usize) -> Vec<Input> {
        self.motion(layout, position);
        match self.selecting {
            Some(target) => vec![Input::PlaceCaret {
                focus: target,
                index,
                extend: true,
            }],
            None => Vec::new(),
        }
    }

    /// Button press. Primary focuses the target immediately;
    /// secondary is Back (and cancels any primary press).
    pub fn press(
        &mut self,
        layout: Layout,
        button: Button,
        position: Option<[f32; 2]>,
    ) -> Vec<Input> {
        if let Some(position) = position {
            self.motion(layout, position);
        }
        match button {
            Button::Primary => {
                self.pressed = Some(self.hover);
                self.hover
                    .map_or_else(Vec::new, |target| vec![Input::FocusOn(target)])
            }
            Button::Secondary => {
                self.pressed = None;
                self.selecting = None;
                vec![Input::Back]
            }
            Button::Other => Vec::new(),
        }
    }

    /// Button release. Primary activates only when it comes up
    /// over the same target it went down on; in playback, a
    /// press+release pair on empty video toggles pause.
    pub fn release(
        &mut self,
        layout: Layout,
        button: Button,
        position: Option<[f32; 2]>,
    ) -> Vec<Input> {
        if let Some(position) = position {
            self.motion(layout, position);
        }
        if button != Button::Primary {
            return Vec::new();
        }
        self.selecting = None;
        let Some(down) = self.pressed.take() else {
            return Vec::new();
        };
        match (down, self.hover) {
            (Some(target), Some(up)) if target == up => vec![Input::Activate(target)],
            (None, None) if layout.surface == Surface::Playback => vec![Input::TogglePause],
            _ => Vec::new(),
        }
    }

    /// Vertical wheel delta in buffer pixels (positive = down).
    /// Fractional deltas accumulate; each whole [`WHEEL_STEP`]
    /// steps the focus once, in the column under the pointer.
    pub fn wheel(&mut self, delta: f32, focus: Focus) -> Vec<Input> {
        if !delta.is_finite() || delta == 0. {
            return Vec::new();
        }
        // Direction change starts a fresh accumulation, so a
        // trackpad wiggle cannot bank steps against the user.
        if self.wheel != 0. && self.wheel.signum() != delta.signum() {
            self.wheel = 0.;
        }
        self.wheel += delta;
        let steps = (self.wheel / WHEEL_STEP).trunc() as i32;
        if steps == 0 {
            return Vec::new();
        }
        self.wheel -= steps as f32 * WHEEL_STEP;
        let mut inputs = Vec::new();
        // Stepping applies to the column under the pointer: if it
        // is not the focused column, focus the hovered target
        // first instead of scrolling the other column unseen.
        if let Some(target) = self.hover
            && std::mem::discriminant(&target) != std::mem::discriminant(&focus)
        {
            inputs.push(Input::FocusOn(target));
        }
        let step = if steps > 0 { Input::Down } else { Input::Up };
        inputs.extend(std::iter::repeat_n(step, steps.unsigned_abs() as usize));
        inputs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: [f32; 2] = [1280., 720.];

    #[test]
    fn hit_matches_drawn_geometry() {
        let layout = Layout::shell(SIZE, Focus::Nav(0), 5);
        for index in 0..Screen::ALL.len() {
            assert_eq!(
                layout.hit(layout.nav_rect(index).center()),
                Some(Focus::Nav(index))
            );
        }
        for index in 0..5 {
            let rect = layout.row_rect(index).unwrap();
            assert_eq!(layout.hit(rect.center()), Some(Focus::Content(index)));
            // The gap below the drawn row is still its slot.
            assert_eq!(
                layout.hit([rect.center()[0], rect.y + ROW_H + 5.]),
                Some(Focus::Content(index))
            );
        }
        // Title bar, sidebar dead space and past the last row miss.
        assert_eq!(layout.hit([640., 40.]), None);
        assert_eq!(layout.hit([100., 40.]), None);
        assert_eq!(layout.hit([640., TOP + 5. * STEP + 1.]), None);
        assert_eq!(layout.hit([SIZE[0] - 4., TOP + 1.]), None);
    }

    #[test]
    fn paging_bounds_hits_to_the_visible_page() {
        // 720px: (720-88-48)/76 = 7 visible rows.
        let layout = Layout::shell(SIZE, Focus::Content(9), 20);
        assert_eq!(layout.visible(), 7);
        assert_eq!(layout.page_start(), 7);
        assert!(layout.row_rect(6).is_none());
        assert!(layout.row_rect(7).is_some());
        assert_eq!(
            layout.hit(layout.row_rect(9).unwrap().center()),
            Some(Focus::Content(9))
        );
    }

    #[test]
    fn detail_hits_stream_cards_only_on_the_right() {
        let layout = Layout::detail(SIZE, Focus::Content(0), 5);
        assert!(layout.is_detail());
        for index in 0..5 {
            let rect = layout.row_rect(index).unwrap();
            assert!(rect.x > layout.detail_width(), "cards sit right of detail");
            assert_eq!(layout.hit(rect.center()), Some(Focus::Content(index)));
        }
        // Detail panel and header miss: no nav on this surface.
        assert_eq!(layout.hit([120., 300.]), None);
        assert_eq!(layout.hit([900., 40.]), None);
    }

    #[test]
    fn playback_hits_chips_only() {
        let layout = Layout::playback(SIZE, 5);
        for index in 0..5 {
            assert_eq!(
                layout.hit(layout.chip_rect(index).center()),
                Some(Focus::Content(index))
            );
        }
        assert_eq!(layout.hit([640., 300.]), None);
    }

    #[test]
    fn press_focuses_release_activates_drag_off_cancels() {
        let layout = Layout::shell(SIZE, Focus::Nav(0), 5);
        let mut pointer = Pointer::new();
        let target = layout.nav_rect(2).center();
        pointer.motion(layout, target);
        assert_eq!(pointer.hover(), Some(Focus::Nav(2)));
        assert_eq!(
            pointer.press(layout, Button::Primary, None),
            vec![Input::FocusOn(Focus::Nav(2))]
        );
        assert_eq!(pointer.pressed(), Some(Focus::Nav(2)));
        // Drag off, release elsewhere: no activation.
        pointer.motion(layout, layout.nav_rect(3).center());
        assert!(pointer.release(layout, Button::Primary, None).is_empty());
        assert_eq!(pointer.pressed(), None);
        // Clean click activates.
        pointer.motion(layout, target);
        pointer.press(layout, Button::Primary, None);
        assert_eq!(
            pointer.release(layout, Button::Primary, None),
            vec![Input::Activate(Focus::Nav(2))]
        );
        // Release without press, secondary, leave mid-press.
        assert!(pointer.release(layout, Button::Primary, None).is_empty());
        assert_eq!(
            pointer.press(layout, Button::Secondary, None),
            vec![Input::Back]
        );
        pointer.press(layout, Button::Primary, None);
        pointer.leave();
        assert_eq!(pointer.hover(), None);
        assert!(pointer.release(layout, Button::Primary, None).is_empty());
    }

    #[test]
    fn playback_video_click_toggles_pause_chip_click_activates() {
        let layout = Layout::playback(SIZE, 5);
        let mut pointer = Pointer::new();
        pointer.motion(layout, [640., 300.]);
        assert!(pointer.press(layout, Button::Primary, None).is_empty());
        assert_eq!(
            pointer.release(layout, Button::Primary, None),
            vec![Input::TogglePause]
        );
        let chip = layout.chip_rect(1).center();
        pointer.motion(layout, chip);
        assert_eq!(
            pointer.press(layout, Button::Primary, None),
            vec![Input::FocusOn(Focus::Content(1))]
        );
        assert_eq!(
            pointer.release(layout, Button::Primary, None),
            vec![Input::Activate(Focus::Content(1))]
        );
        // Press on video, release on chip: nothing.
        pointer.motion(layout, [640., 300.]);
        pointer.press(layout, Button::Primary, None);
        pointer.motion(layout, chip);
        assert!(pointer.release(layout, Button::Primary, None).is_empty());
    }

    #[test]
    fn press_rehit_tests_when_screen_changed_without_motion() {
        // Regression: entering playback without moving the mouse
        // left hover on the previous screen's row; the press must
        // hit the chip under the pointer, not the stale target.
        let shell = Layout::shell(SIZE, Focus::Content(0), 5);
        let playback = Layout::playback(SIZE, 5);
        let chip = playback.chip_rect(2).center();
        let mut pointer = Pointer::new();
        pointer.motion(shell, chip);
        assert_ne!(pointer.hover(), Some(Focus::Content(2)));
        assert_eq!(
            pointer.press(playback, Button::Primary, pointer.position()),
            vec![Input::FocusOn(Focus::Content(2))]
        );
        assert_eq!(
            pointer.release(playback, Button::Primary, pointer.position()),
            vec![Input::Activate(Focus::Content(2))]
        );
    }

    #[test]
    fn wheel_accumulates_fractional_deltas_and_targets_hovered_column() {
        let layout = Layout::shell(SIZE, Focus::Nav(0), 5);
        let mut pointer = Pointer::new();
        pointer.motion(layout, layout.row_rect(1).unwrap().center());
        // Two half-steps bank into one, focusing content first.
        assert!(pointer.wheel(24., Focus::Nav(0)).is_empty());
        assert_eq!(
            pointer.wheel(24., Focus::Nav(0)),
            vec![Input::FocusOn(Focus::Content(1)), Input::Down]
        );
        // Already in the column: plain steps, both directions.
        assert_eq!(
            pointer.wheel(100., Focus::Content(2)),
            vec![Input::Down, Input::Down]
        );
        assert_eq!(pointer.wheel(-50., Focus::Content(4)), vec![Input::Up]);
        assert!(pointer.wheel(f32::NAN, Focus::Content(4)).is_empty());
    }
}
