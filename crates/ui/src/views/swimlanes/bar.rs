//! Lightweight top control strip inside the Swimlanes view.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use gpui::{AnyElement, Context, SharedString, div, prelude::*, px};
use skwir_core::Location;
use skwir_core::location::SearchProgress;
use skwir_core::words;
use skwir_core::words::Words;

use crate::shell::Shell;
use crate::sizes::{Scale, TextSizes};
use crate::theme::Theme;
use crate::toolbar;
use crate::views::swimlanes::card::{SWIMLANES_ZOOMS, SwimlanesCardStyle};

pub(super) struct BarState {
    pub(super) multi_folder: bool,
    pub(super) is_search: bool,
    pub(super) folder_grouped: bool,
    pub(super) any_grouped: bool,
    pub(super) column_locations: Vec<Location>,
    pub(super) max_depth: usize,
    pub(super) all_collapsed: bool,
    pub(super) navigation: Option<AnyElement>,
}

fn chip(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    icon: &'static str,
    active: bool,
    tip: SharedString,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    use crate::theme::Chosen;
    let label = label.into();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .aria_toggled(if active {
            gpui::Toggled::True
        } else {
            gpui::Toggled::False
        })
        .px_2()
        .py_1()
        .flex()
        .items_center()
        .gap_1()
        .flex_none()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .text_body()
        .cursor_pointer()
        .when(active, |d| d.chosen(theme))
        .when(!active, |d| {
            d.bg(theme.surface)
                .text_color(theme.text)
                .hover(|s| s.bg(theme.hover))
        })
        .child(crate::controls::glyph(icon, theme.text_muted, 13.))
        .child(label)
        .tooltip(move |_, cx| toolbar::tooltip(tip.clone(), cx))
}

pub(super) fn icon_step_btn(
    id: impl Into<gpui::ElementId>,
    icon: &'static str,
    enabled: bool,
    tip: SharedString,
    theme: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let color = if enabled {
        theme.text
    } else {
        theme.text_muted
    };
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(tip.clone())
        .aria_disabled(!enabled)
        .size(px(22.))
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(theme.hover)))
        .child(crate::controls::glyph(icon, color, 12.))
        .tooltip(move |_, cx| toolbar::tooltip(tip.clone(), cx))
}

pub(super) fn search_label(found: usize, progress: Option<SearchProgress>) -> Words {
    let results = crate::status::searching(found);
    let Some(progress) = progress else {
        return results;
    };
    let seconds = progress.elapsed.as_secs();
    let elapsed = format!("{:02}:{:02}", seconds / 60, seconds % 60);
    let summary = words!(
        swimlanes_search_progress = "{ $results } · { $checked } checked · { $elapsed }",
        results = results,
        checked = progress.checked,
        elapsed = elapsed,
        note = "Live search. results includes the search state and hit count. checked counts candidate checks, elapsed is minutes and seconds."
    );
    match progress.folder.as_deref() {
        Some(folder) => words!(
            swimlanes_search_folder = "{ $summary } · Recent folder: { $folder }",
            summary = summary,
            folder = super::grouping::folder_label(folder),
            note = "Recent folder is a sample from a parallel search, only its last component."
        ),
        None => summary,
    }
}

fn search_status(shell: &Shell, theme: &Theme) -> Option<AnyElement> {
    let pane = shell.pane;
    if !shell.ui().place.search || !crate::loading::pending(shell, pane) {
        return None;
    }
    let (found, progress) = {
        let ws = shell.app.workspace.read();
        let p = ws.pane(pane)?;
        (
            p.found_count().unwrap_or(shell.ui().list.listed.len()),
            p.open.as_ref().and_then(|open| open.search_progress()),
        )
    };
    let label: SharedString = search_label(found, progress).say().into();
    Some(
        div()
            .id(("swimlanes-search-progress", pane.0 as usize))
            .role(gpui::Role::Status)
            .aria_label(label.clone())
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .gap_1()
            .text_small()
            .text_color(theme.text_muted)
            .child(crate::controls::glyph("search", theme.accent, 13.))
            .child(div().min_w_0().text_ellipsis().child(label.clone()))
            .tooltip(move |_, cx| toolbar::tooltip(label.clone(), cx))
            .into_any_element(),
    )
}

pub(super) fn render_bar(
    shell: &Shell,
    state: BarState,
    collapsed: Rc<RefCell<HashSet<Location>>>,
    scale: Scale,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let pane = shell.pane;
    let mut left = div().flex().items_center().gap(px(6.)).flex_none();

    if state.multi_folder {
        let on = state.folder_grouped;
        let tip: SharedString = words!(
            swimlanes_group_by_folder_tip =
                "Group entries into swimlanes by their smallest parent folder"
        )
        .say()
        .into();
        let label = words!(
            swimlanes_group_by_folder = "Group by folder",
            note = "Toggle button in the Swimlanes bar: group entries into folder swimlanes."
        )
        .say();
        left = left.child(
            chip(
                ("swimlanes-bar-group-folder", pane.0 as usize),
                label,
                "folder",
                on,
                tip,
                theme,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.activate_pane(pane, cx);
                this.run(
                    "ui.swimlanes_group_by_folder",
                    serde_json::json!({ "on": !on }),
                    window,
                    cx,
                );
            })),
        );

        if on && state.max_depth > 0 {
            let (effective, limit) =
                super::merge_steps(shell.prefs.swimlanes_folder_merge_level, state.max_depth);
            let can_down = effective > 0;
            let can_up = effective < limit;
            let merge_label = if effective == 0 {
                words!(
                    swimlanes_merge_smallest = "Smallest",
                    note = "Merge level label in Swimlanes bar when set to 0 (no upward merge)."
                )
                .say()
            } else {
                words!(
                    swimlanes_merge_level_n = "Merge { $level }",
                    level = effective,
                    note = "Merge level label in Swimlanes bar when merging upward by N levels."
                )
                .say()
            };
            let merge_tip: SharedString = words!(
                swimlanes_merge_level_tip =
                    "{ $lanes } swimlanes shown. Increase to merge subfolders into their parent.",
                lanes = state.column_locations.len(),
                note = "Tooltip describing the current swimlane count and folder merge stepper."
            )
            .say()
            .into();
            let down_tip: SharedString =
                words!(swimlanes_merge_down_tip = "Split swimlanes into smaller subfolders")
                    .say()
                    .into();
            let up_tip: SharedString = words!(
                swimlanes_merge_up_tip = "Merge sibling subfolders into their parent swimlane"
            )
            .say()
            .into();
            left = left.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(
                        icon_step_btn(
                            ("swimlanes-bar-merge-down", pane.0 as usize),
                            "minus",
                            can_down,
                            down_tip,
                            theme,
                        )
                        .when(can_down, |d| {
                            d.on_click(cx.listener(move |this, _, window, cx| {
                                this.activate_pane(pane, cx);
                                this.run(
                                    "ui.swimlanes_folder_merge",
                                    serde_json::json!({ "dir": "down" }),
                                    window,
                                    cx,
                                );
                            }))
                        }),
                    )
                    .child(
                        div()
                            .id(("swimlanes-bar-merge-label", pane.0 as usize))
                            .px(px(6.))
                            .h(px(22.))
                            .flex()
                            .items_center()
                            .rounded_sm()
                            .text_small()
                            .text_color(theme.text_muted)
                            .tooltip(move |_, cx| toolbar::tooltip(merge_tip.clone(), cx))
                            .child(merge_label),
                    )
                    .child(
                        icon_step_btn(
                            ("swimlanes-bar-merge-up", pane.0 as usize),
                            "plus",
                            can_up,
                            up_tip,
                            theme,
                        )
                        .when(can_up, |d| {
                            d.on_click(cx.listener(move |this, _, window, cx| {
                                this.activate_pane(pane, cx);
                                this.run(
                                    "ui.swimlanes_folder_merge",
                                    serde_json::json!({ "dir": "up" }),
                                    window,
                                    cx,
                                );
                            }))
                        }),
                    ),
            );
        }
    }

    if state.is_search && !state.any_grouped {
        let expanded = shell.prefs.swimlanes_search_expand;
        let tip: SharedString = if expanded {
            words!(
                swimlanes_search_expand_on_tip = "Subfolders are expanded as columns. Turn off to lay only search matches flat across the full width."
            )
            .say()
            .into()
        } else {
            words!(
                swimlanes_search_expand_off_tip = "Showing only search results across the full width. Turn on to expand matched subfolders into columns."
            )
            .say()
            .into()
        };
        let label = words!(
            swimlanes_search_expand = "Expand subfolders",
            note = "Toggle button in the Swimlanes bar for search results."
        )
        .say();
        left = left.child(
            chip(
                ("swimlanes-bar-search-expand", pane.0 as usize),
                label,
                "columns",
                expanded,
                tip,
                theme,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.activate_pane(pane, cx);
                this.run(
                    "ui.swimlanes_search_expand",
                    serde_json::json!({ "on": !expanded }),
                    window,
                    cx,
                );
            })),
        );
    }

    if state.column_locations.len() >= 2 {
        let all_collapsed = state.all_collapsed;
        let (icon, label, tip) = if all_collapsed {
            (
                "unfold",
                words!(swimlanes_expand_all = "Expand all").say(),
                SharedString::from(
                    words!(swimlanes_expand_all_tip = "Expand every collapsed swimlane").say(),
                ),
            )
        } else {
            (
                "fold",
                words!(swimlanes_collapse_all = "Collapse all").say(),
                SharedString::from(
                    words!(swimlanes_collapse_all_tip = "Collapse every swimlane to a narrow rail")
                        .say(),
                ),
            )
        };
        let locs = state.column_locations;
        left = left.child(
            chip(
                ("swimlanes-bar-collapse-all", pane.0 as usize),
                label,
                icon,
                false,
                tip,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.activate_pane(pane, cx);
                let mut set = collapsed.borrow_mut();
                if all_collapsed {
                    for loc in &locs {
                        set.remove(loc);
                    }
                } else {
                    for loc in &locs {
                        set.insert(loc.clone());
                    }
                }
                drop(set);
                cx.notify();
            })),
        );
    }

    let style = shell.prefs.swimlanes_card_style;
    let compact_tip: SharedString =
        words!(swimlanes_style_compact_tip = "Compact horizontal cards with thumbnail on the left")
            .say()
            .into();
    let gallery_tip: SharedString =
        words!(swimlanes_style_gallery_tip = "Large gallery cards with thumbnail on top")
            .say()
            .into();
    let can_zoom_out = shell.swimlanes_zoom > SWIMLANES_ZOOMS[0];
    let can_zoom_in = shell.swimlanes_zoom < SWIMLANES_ZOOMS[SWIMLANES_ZOOMS.len() - 1];
    let zoom_out_tip: SharedString =
        words!(swimlanes_zoom_out_tip = "Smaller cards (or Ctrl and the wheel)")
            .say()
            .into();
    let zoom_in_tip: SharedString =
        words!(swimlanes_zoom_in_tip = "Larger cards (or Ctrl and the wheel)")
            .say()
            .into();

    let right = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .flex_none()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .child(
                    chip(
                        ("swimlanes-bar-style-compact", pane.0 as usize),
                        words!(swimlanes_style_compact = "List").say(),
                        "list",
                        style == SwimlanesCardStyle::Compact,
                        compact_tip,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_pane(pane, cx);
                        this.run(
                            "ui.swimlanes_card_style",
                            serde_json::json!({ "style": "compact" }),
                            window,
                            cx,
                        );
                    })),
                )
                .child(
                    chip(
                        ("swimlanes-bar-style-gallery", pane.0 as usize),
                        words!(swimlanes_style_gallery = "Gallery").say(),
                        "grid",
                        style == SwimlanesCardStyle::Gallery,
                        gallery_tip,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_pane(pane, cx);
                        this.run(
                            "ui.swimlanes_card_style",
                            serde_json::json!({ "style": "gallery" }),
                            window,
                            cx,
                        );
                    })),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .child(
                    icon_step_btn(
                        ("swimlanes-bar-zoom-out", pane.0 as usize),
                        "minus",
                        can_zoom_out,
                        zoom_out_tip,
                        theme,
                    )
                    .when(can_zoom_out, |d| {
                        d.on_click(cx.listener(move |this, _, window, cx| {
                            this.activate_pane(pane, cx);
                            this.run("ui.zoom", serde_json::json!({ "dir": "out" }), window, cx);
                        }))
                    }),
                )
                .child(
                    icon_step_btn(
                        ("swimlanes-bar-zoom-in", pane.0 as usize),
                        "plus",
                        can_zoom_in,
                        zoom_in_tip,
                        theme,
                    )
                    .when(can_zoom_in, |d| {
                        d.on_click(cx.listener(move |this, _, window, cx| {
                            this.activate_pane(pane, cx);
                            this.run("ui.zoom", serde_json::json!({ "dir": "in" }), window, cx);
                        }))
                    }),
                ),
        );

    div()
        .id(("swimlanes-bar", pane.0 as usize))
        .flex_none()
        .min_h(scale.px(32.))
        .whitespace_nowrap()
        .px_2()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .overflow_x_scroll()
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .child(left)
        .children(state.navigation)
        .children(search_status(shell, theme))
        .child(right)
        .into_any_element()
}
