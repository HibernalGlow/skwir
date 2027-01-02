//! Where a press moves the window, while skwir draws its title bar
//! (`title_bar.rs`, ADR-138): the empty parts of the rows that hold the
//! window's buttons, the frame's gutter above the cards, the bar of its
//! own. Each region listens on the whole window. During bubbling the
//! first hit claims the press, so a control or a nested region (the tab
//! strip) takes precedence over the window behind it.
//!
//! As a title bar does on every desktop: pressed and moved, the window
//! moves; pressed twice, it is maximized or restored (`zooms`); the right
//! button opens the system's menu for the window, where it has one. On
//! Windows the system handles the caption (`WindowControlArea::Drag`).
//! On macOS the press itself starts the move (`AppKit` drags from a
//! press), and a double click follows the system's settings
//! (`titlebar_double_click`).
//! Everywhere, the second press of a double click moves nothing: a move
//! takes the release, and a row whose double click is its own (beside the
//! tabs) needs it for its click.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    HitboxBehavior, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Styled,
    WindowControlArea, canvas,
};

/// The press that moves the window once the pointer moves, one a window:
/// a click that stays where it is moves nothing (a double click maximizes,
/// which a move begun at its first press would swallow).
#[derive(Clone, Default)]
pub struct Press(Rc<Cell<bool>>);

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Move,
    DoubleClick,
    KeepClick,
    Menu,
}

fn action(event: &MouseDownEvent, zooms: bool, hovered: bool, claimed: bool) -> Option<Action> {
    if !hovered || claimed {
        return None;
    }
    match event.button {
        MouseButton::Left if event.click_count == 2 && zooms => Some(Action::DoubleClick),
        MouseButton::Left if event.click_count >= 2 => Some(Action::KeepClick),
        MouseButton::Left => Some(Action::Move),
        MouseButton::Right => Some(Action::Menu),
        _ => None,
    }
}

/// A region over its parent (`relative`), its first child, under what the
/// parent holds. `zooms`: a double click maximizes or restores the window;
/// not where a double click means something of the row's own (beside the
/// tabs, which opens one).
pub fn area(press: &Press, zooms: bool) -> impl IntoElement + use<> {
    let press = press.0.clone();
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            if cfg!(target_os = "windows") {
                window.insert_window_control_hitbox(WindowControlArea::Drag, hitbox);
                return;
            }
            // gpui-fast offers the drag after the finger starts moving.
            let touched = hitbox.clone();
            window.on_mouse_event(move |event: &gpui::TouchDragEvent, phase, window, _| {
                if phase.bubble()
                    && event.phase == gpui::TouchPhase::Started
                    && touched.is_hovered(window)
                    && !window.default_prevented()
                {
                    window.prevent_default();
                    window.start_window_move();
                }
            });
            let armed = press.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if !phase.bubble() {
                    return;
                }
                let Some(action) = action(
                    event,
                    zooms,
                    hitbox.is_hovered(window),
                    window.default_prevented() || window.captured_hitbox().is_some(),
                ) else {
                    return;
                };
                if action == Action::Menu && !window.window_controls().window_menu {
                    return;
                }
                // GPUI resets this flag for each event. Keep bubbling beside
                // the tabs so the strip can pair the press with its release.
                window.prevent_default();
                armed.set(false);
                match action {
                    Action::KeepClick => {}
                    Action::DoubleClick => {
                        cx.stop_propagation();
                        if cfg!(target_os = "macos") {
                            window.titlebar_double_click();
                        } else {
                            window.zoom_window();
                        }
                    }
                    Action::Move if cfg!(target_os = "macos") => window.start_window_move(),
                    Action::Move => armed.set(true),
                    Action::Menu => window.show_window_menu(event.position),
                }
            });
            let armed = press.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
                if !phase.bubble() || !armed.replace(false) {
                    return;
                }
                if event.pressed_button == Some(MouseButton::Left) {
                    window.start_window_move();
                }
            });
            let armed = press.clone();
            window.on_mouse_event(move |_: &MouseUpEvent, _, _, _| armed.set(false));
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left(click_count: usize) -> MouseDownEvent {
        MouseDownEvent {
            button: MouseButton::Left,
            click_count,
            ..Default::default()
        }
    }

    #[test]
    fn content_and_controls_do_not_move_or_zoom_the_window() {
        for press in [left(1), left(2)] {
            assert_eq!(action(&press, true, false, false), None, "outside the bar");
            assert_eq!(action(&press, true, true, true), None, "control above it");
        }
    }

    #[test]
    fn only_the_first_hit_acts_on_each_double_click() {
        // Two overlapping regions, with an unrelated listener ahead of them.
        let mut maximized = false;
        for expected in [true, false] {
            let mut claimed = false;
            let mut count = 0;
            for hovered in [false, true, true] {
                if let Some(next) = action(&left(2), true, hovered, claimed) {
                    claimed = true;
                    assert_eq!(next, Action::DoubleClick);
                    maximized = !maximized;
                    count += 1;
                }
            }
            assert_eq!(count, 1);
            assert_eq!(maximized, expected);
        }
    }

    #[test]
    fn the_tab_strip_keeps_its_double_click_over_the_title_row() {
        let press = left(2);
        let strip = action(&press, false, true, false);
        assert_eq!(strip, Some(Action::KeepClick));
        assert_eq!(action(&press, true, true, strip.is_some()), None);
    }

    #[test]
    fn only_the_second_left_press_requests_a_titlebar_action() {
        assert_eq!(action(&left(1), true, true, false), Some(Action::Move));
        assert_eq!(action(&left(3), true, true, false), Some(Action::KeepClick));
        let mut press = left(2);
        press.button = MouseButton::Right;
        assert_eq!(action(&press, true, true, false), Some(Action::Menu));
        press.button = MouseButton::Middle;
        assert_eq!(action(&press, true, true, false), None);
    }
}
