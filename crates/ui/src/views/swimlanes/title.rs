//! A folder name stays still until pointed at. Its own clipped viewport
//! keeps the count, disclosure button and parent path out of the motion.
#[allow(unused_imports)]
use crate::gpui_compat::*;
use gpui::{Animation, AnimationExt, App, ScrollHandle, SharedString, Window, div, prelude::*, px};
use std::time::Duration;

#[derive(IntoElement)]
pub(super) struct FolderTitle {
    pub(super) name: SharedString,
    pub(super) scroll: bool,
}

fn travel(width: f32, room: f32, rtl: bool) -> Option<f32> {
    let excess = (width - room).ceil();
    (room > 0. && excess > 0.).then_some(if rtl { excess } else { -excess })
}

impl RenderOnce for FolderTitle {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let name = self.name;
        let still = || {
            div()
                .w_full()
                .truncate()
                .text_ellipsis_middle()
                .child(name.clone())
        };
        if !self.scroll || cx.reduce_motion() {
            return still().into_any_element();
        }
        // The header's id scopes this state to the lane. Dropping the
        // element (collapse, view change or disabled setting) drops it too.
        let state = window.use_keyed_state(
            crate::elements::known_by("folder-name-motion", &name),
            cx,
            |_, _| None::<f32>,
        );
        let distance = *state.read(cx);
        let viewport = ScrollHandle::new();
        let style = window.text_style();
        let size = style.font_size.to_pixels(window.rem_size());
        let content = if let Some(offset) = distance {
            let duration = Duration::from_secs_f32((offset.abs() / 48.).max(0.6));
            div()
                .flex_none()
                .relative()
                .child(name.clone())
                .with_animation(
                    "folder-name-pan",
                    Animation::new(duration).with_max_fps(30.),
                    move |line, progress| line.left(px(offset * progress)),
                )
                .into_any_element()
        } else {
            still().into_any_element()
        };
        div()
            .id("folder-name")
            .w_full()
            .min_w_0()
            .flex()
            .whitespace_nowrap()
            .overflow_hidden()
            .track_scroll(&viewport)
            .on_hover(move |over, window, cx| {
                // Measure only on entry, using the actual viewport after
                // layout and the same font and scale as the displayed name.
                let next = if *over && !cx.reduce_motion() {
                    let line = window.text_system().shape_line(
                        name.clone(),
                        size,
                        &[style.to_run(name.len())],
                        None,
                    );
                    travel(
                        line.width.into(),
                        viewport.bounds().size.width.into(),
                        viewport.direction().is_rtl(),
                    )
                } else {
                    None
                };
                if next != *state.read(cx) {
                    state.update(cx, |distance, cx| {
                        *distance = next;
                        cx.notify();
                    });
                }
            })
            .child(content)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolls_only_the_overflow_and_stops_at_the_last_glyph() {
        assert_eq!(travel(80., 120., false), None);
        assert_eq!(travel(120., 120., false), None);
        assert_eq!(travel(200., 0., false), None);
        assert_eq!(travel(200.2, 120., false), Some(-81.));
        assert_eq!(travel(200.2, 120., true), Some(81.));
    }
}
