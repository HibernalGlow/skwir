//! Move the viewport without moving the file cursor.
#[allow(unused_imports)]
use crate::gpui_compat::*;
use super::{Column, SwimlanesView, bar::icon_step_btn};
use crate::{elements::pan, shell::Shell, sizes::TextSizes, theme::Theme};
use gpui::{AnyElement, Context, MouseButton, MouseDownEvent, MouseUpEvent, ScrollEvent, ScrollHandle, div, point, prelude::*, px};
use skwir_core::words;

fn sideways(x: f32, y: f32, shift: bool, tall: bool, rtl: bool) -> Option<f32> {
    if x.abs() > y.abs() {
        Some(x)
    } else if shift || !tall {
        Some(if rtl { -y } else { y })
    } else {
        None
    }
}

struct Stops {
    first: usize,
    end: usize,
    back: Option<f32>,
    next: Option<f32>,
}

// Physical tracks include narrow folded rails. Several groups may share one track.
fn stops(offsets: &[(f32, f32)], start: f32, width: f32) -> Option<Stops> {
    let &(last, size) = offsets.last()?;
    let limit = last + size - width;
    if width <= 0. || limit <= 0.5 {
        return None;
    }
    let start = start.clamp(0., limit);
    let first = offsets
        .partition_point(|(x, w)| x + w <= start + 0.5)
        .min(offsets.len() - 1);
    let end = offsets
        .partition_point(|(x, _)| *x < start + width - 0.5)
        .max(first + 1);
    let back = offsets
        .iter()
        .rev()
        .find(|(x, _)| *x < start - 0.5)
        .map(|p| p.0);
    let next =
        (start + 0.5 < limit).then(|| offsets.get(first + 1).map_or(limit, |p| p.0.min(limit)));
    Some(Stops {
        first,
        end,
        back,
        next,
    })
}

impl SwimlanesView {
    pub(super) fn gestures(&self, shell: &Shell, cx: &mut Context<Shell>) -> AnyElement {
        let pane = shell.pane;
        let shell = cx.weak_entity();
        let row = self.row.clone();
        let grab = self.grab.clone();
        let pending = self.middle.clone();
        let lists: Vec<_> = self
            .drawn
            .iter()
            .filter(|c| !c.collapsed)
            .filter_map(|c| self.scrolls.get(&c.location))
            .map(|s| s.0.borrow().base_handle.clone())
            .collect();
        gpui::canvas(
            |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
            move |_, hit, window, _| {
                let clear = pending.clone();
                window.on_mouse_event(move |e: &MouseDownEvent, phase, _, _| {
                    if phase.capture() && e.button == MouseButton::Middle {
                        clear.set(None);
                    }
                });
                // Inspect the drag before the pan layer releases it on bubble.
                window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                    if phase.capture()
                        && e.button == MouseButton::Middle
                        && let Some((id, from)) = pending.take()
                        && !grab.dragged()
                        && !pan::past_click(from, e.position)
                    {
                        shell
                            .update(cx, |this, cx| {
                                if this.pane == pane {
                                    this.open_in_tab(id, window, cx);
                                }
                            })
                            .ok();
                    }
                });
                window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
                    if !phase.capture()
                        || crate::keymap::secondary(&e.modifiers)
                        || !hit.should_handle_scroll(window)
                        || row.max_offset().x <= px(0.5)
                    {
                        return;
                    }
                    let d = e.delta.pixel_delta(window.line_height());
                    let tall = lists
                        .iter()
                        .any(|s| s.bounds().contains(&e.position) && s.max_offset().y > px(0.5));
                    if let Some(dx) = sideways(
                        d.x.into(),
                        d.y.into(),
                        e.modifiers.shift,
                        tall,
                        row.direction().is_rtl(),
                    ) {
                        if pan::Moves::Offset(row.clone()).by(point(px(dx), px(0.))) {
                            window.refresh();
                        }
                        cx.stop_propagation();
                    }
                });
            },
        )
        .absolute()
        .size_full()
        .into_any_element()
    }
}

pub(super) fn controls(
    shell: &Shell,
    row: &ScrollHandle,
    offsets: &[(f32, f32)],
    columns: Vec<Column>,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> Option<AnyElement> {
    let stops = stops(
        offsets,
        f32::from(row.offset().x).abs(),
        row.bounds().size.width.into(),
    )?;
    let pane = shell.pane;
    let rtl = row.direction().is_rtl();
    let step = |next: bool, target: Option<f32>, cx: &mut Context<Shell>| {
        let (id, tip) = if next {
            ("swimlanes-next", words!(swimlanes_next = "Next column"))
        } else {
            (
                "swimlanes-back",
                words!(swimlanes_previous = "Previous column"),
            )
        };
        let row = row.clone();
        icon_step_btn(
            (id, pane.0 as usize),
            if next != rtl { "right" } else { "left" },
            target.is_some(),
            tip.say().into(),
            theme,
        )
        .when_some(target, |d, x| {
            d.on_click(cx.listener(move |_, _, _, cx| {
                row.set_offset(point(px(if rtl { x } else { -x }), px(0.)));
                cx.notify();
            }))
        })
    };
    let title = words!(swimlanes_jump = "Go to a swimlane").say();
    let label = words!(
        swimlanes_position = "{ $first }–{ $last } / { $total }",
        first = stops.first + 1,
        last = stops.end,
        total = offsets.len(),
        note = "First and last visible columns and the total column count."
    )
    .say();
    Some(
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .child(step(false, stops.back, cx))
            .child(
                div()
                    .id(("swimlanes-choose", pane.0 as usize))
                    .role(gpui::Role::Button)
                    .aria_label(title.clone())
                    .cursor_pointer()
                    .text_small()
                    .text_color(theme.text)
                    .rounded_sm()
                    .px_1()
                    .hover(|s| s.bg(theme.hover))
                    .child(label)
                    .tooltip({
                        let title = title.clone();
                        move |_, cx| crate::toolbar::tooltip(title.clone().into(), cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_pane(pane, cx);
                        let choices: Vec<_> = columns
                            .iter()
                            .map(|c| {
                                serde_json::json!({
                                    "title": c.title,
                                    "detail": c.tooltip,
                                    "command": {
                                        "name": "ui.swimlanes_jump",
                                        "args": {"key": c.location.to_string()}
                                    }
                                })
                            })
                            .collect();
                        this.open_choose(
                            &serde_json::json!({"title":title,"choices":choices}),
                            window,
                            cx,
                        );
                    })),
            )
            .child(step(true, stops.next, cx))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_long_lists_keep_the_vertical_wheel_unless_shift_is_held() {
        assert_eq!(sideways(1., -9., false, true, false), None);
        assert_eq!(sideways(1., -9., false, false, false), Some(-9.));
        assert_eq!(sideways(1., -9., true, true, true), Some(9.));
        assert_eq!(sideways(-9., 1., false, true, true), Some(-9.));
    }
    #[test]
    fn steps_respect_rails_partial_columns_and_the_end_of_the_row() {
        let cols = super::super::column_offsets(&[200., 38., 200., 200.]);
        assert!(stops(&cols, 0., 638.).is_none());
        let a = stops(&cols, 0., 230.).unwrap();
        assert_eq!((a.first, a.end, a.back, a.next), (0, 2, None, Some(200.)));
        let b = stops(&cols, 205., 230.).unwrap();
        assert_eq!(
            (b.first, b.end, b.back, b.next),
            (1, 3, Some(200.), Some(238.))
        );
        let c = stops(&cols, 408., 230.).unwrap();
        assert_eq!((c.first, c.end, c.back, c.next), (2, 4, Some(238.), None));
    }
}
