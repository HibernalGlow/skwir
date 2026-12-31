//! Place each panel once. Floating panels are siblings of the file area,
//! below menus and dialogs, so their own popovers can still defer normally.

use gpui::{AnyElement, Context, Window, div, prelude::*, px};

use super::Shell;
use crate::panel_layout::{Panels, Space};
use crate::sides::Sides;
use crate::sizes::Scale;
use crate::theme::Theme;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Edge {
    Start,
    End,
    Bottom,
}

impl Shell {
    /// Host layout hint only. Leave the persisted dock preferences alone.
    pub fn set_compact_panels(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact_panels != compact {
            self.compact_panels = compact;
            cx.notify();
        }
    }

    fn panel_space(&self, width: f32) -> Space {
        Space {
            width,
            across: self.panes_across(),
            compact: self.compact_panels,
            pins: self.pins,
        }
    }

    pub(crate) fn panels(&self, window: &Window) -> Panels {
        let scale = Scale::of(window);
        self.panel_space(f32::from(crate::title_bar::body(window).size.width))
            .resolve(
                self.preview.panel_open() && !self.layout.bottom(),
                self.sidebar_hidden,
                self.sidebar_requested,
                scale.f(self.sidebar_width),
                scale.f(2. * crate::address::PANE_ROW_HEIGHT),
            )
    }

    pub(crate) fn dismiss_sidebar_overlay(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_requested {
            self.sidebar_requested = false;
            self.ringed = None;
            cx.notify();
        }
    }

    /// Move an existing panel out of the flex row. Its solid ground and
    /// hitbox cover only the panel, leaving the file view live beside it.
    pub(super) fn floating_panel(
        &self,
        content: AnyElement,
        edge: Edge,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inset = self.frame_inset(theme, window);
        div()
            .absolute()
            .when(edge != Edge::Bottom, |d| d.top(px(inset.top)))
            .bottom(px(inset.bottom))
            .when(edge == Edge::Start, |d| {
                d.inset_start(px(0.)).on_mouse_down_out(cx.listener(
                    |this, _: &gpui::MouseDownEvent, window, cx| {
                        // Menus and dialogs anchored here own their outside presses.
                        if !this.modal_open() && this.toolbar_menu.is_none() && !this.preview.peek {
                            this.dismiss_sidebar_overlay(cx);
                            if this.sidebar_keys.focus.contains_focused(window, cx) {
                                window.focus(&this.ui().focus, cx);
                            }
                        }
                    },
                ))
            })
            .when(edge == Edge::End, |d| d.inset_end(px(0.)))
            .when(edge == Edge::Bottom, |d| {
                let left = if self.panels(window).sidebar == crate::panel_layout::Placement::Docked
                {
                    self.sidebar_drawn
                } else {
                    0.
                };
                d.inset_start(px(left)).inset_end(px(0.)).flex_col()
            })
            .flex()
            .max_w_full()
            .overflow_hidden()
            .occlude()
            .bg(theme.bar)
            .child(content)
            .into_any_element()
    }
}
