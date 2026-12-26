//! Expanded lists and collapsed rails share the same drop target.
use super::*;
use crate::dnd;
use crate::sides::Sides;
use crate::sizes::TextSizes;
use crate::toolbar;
use gpui::{SharedString, px, uniform_list};
use skwir_core::words;
use std::ops::Range;

fn attach_column_drop(
    col: gpui::Stateful<gpui::Div>,
    c: &Column,
    cx: &mut Context<Shell>,
) -> gpui::Stateful<gpui::Div> {
    match (c.group, c.path.clone()) {
        (Some(_), _) => col,
        (None, Some(dir)) => dnd::droppable_dir(col, dir, cx),
        (None, None) if c.location.scheme.as_ref() != "swimlanes-folder" => {
            dnd::droppable_place(col, c.location.clone(), cx)
        }
        (None, None) => col,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "collapsed rail rendering passes shell, column, index, collapse set, scale, theme, and GPUI context"
)]
fn render_collapsed_column(
    shell: &Shell,
    c: Column,
    k: usize,
    collapsed: Rc<RefCell<HashSet<Location>>>,
    scale: crate::sizes::Scale,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let pane = shell.pane;
    let count = c.group.unwrap_or(c.ids.len());
    let tone = c.color.map(|color| theme.tag(color));
    let tip: SharedString = format!("{} ({})", c.tooltip, crate::format::number(count)).into();
    let loc_for_toggle = c.location.clone();
    let chars = collapsed_chars(&c.title);
    let col = div()
        .id(crate::elements::known_by(
            "swimlanes-col-collapsed",
            &c.location,
        ))
        .role(gpui::Role::Button)
        .when(shell.a11y, |d| d.aria_label(tip.clone()))
        .w(scale.px(COLLAPSED_W))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .items_center()
        .gap_2()
        .py_2()
        .cursor_pointer()
        .border_end(px(1.))
        .border_color(theme.border)
        .bg(theme.surface)
        .hover(|s| s.bg(theme.hover))
        .tooltip(move |_, cx| toolbar::tooltip(tip.clone(), cx))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.activate_pane(pane, cx);
            collapsed.borrow_mut().remove(&loc_for_toggle);
            cx.notify();
        }))
        .child(crate::controls::glyph(
            "chevron-right",
            theme.text_muted,
            13.,
        ))
        .children(tone.map(|tone| div().size(px(8.)).rounded_full().bg(tone)))
        .child(
            div()
                .px(px(4.))
                .py(px(1.))
                .rounded_sm()
                .bg(theme.hover)
                .text_small()
                .text_color(theme.text_muted)
                .child(crate::format::number(count)),
        )
        .child(
            div()
                .id(("swimlanes-col-collapsed-label", k))
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .flex()
                .flex_col()
                .items_center()
                .children(chars.into_iter().map(|ch| {
                    div()
                        .text_small()
                        .line_height(px(13.))
                        .text_color(theme.text)
                        .child(ch.to_string())
                })),
        );
    attach_column_drop(col, &c, cx).into_any_element()
}

#[allow(
    clippy::too_many_arguments,
    reason = "column rendering passes shell, view state, column data, layout metrics, theme, and GPUI context"
)]
pub(super) fn column(
    shell: &Shell,
    view: &SwimlanesView,
    c: Column,
    k: usize,
    is_collapsed: bool,
    metrics: CardMetrics,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    if is_collapsed {
        return render_collapsed_column(
            shell,
            c,
            k,
            Rc::clone(&view.collapsed),
            view.scale,
            theme,
            cx,
        );
    }
    let captions = view.captions.clone();
    let pane = shell.pane;
    let scroll = view.scrolls.get(&c.location).cloned().unwrap_or_default();
    let covers = view
        .col_covers
        .get(&c.location)
        .cloned()
        .unwrap_or_else(|| Rc::new(RefCell::new(VisibleCovers::default())));
    let ids = Arc::clone(&c.ids);
    let shown = Arc::clone(&c.shown);
    let (rows, arriving) = view
        .arriving
        .get(&c.location)
        .cloned()
        .unwrap_or_else(|| (crate::views::groups::RowMap::flat(ids.len()), Vec::new()));
    let count = rows.len();
    let kept = {
        let height = metrics.card_h + 4.;
        let drawn = view.cards_was.get(&c.location).cloned();
        let (now, index, columns) = (
            rows.clone(),
            Rc::clone(&view.drawn_index),
            Rc::clone(&view.drawn),
        );
        let was = scroll.clone();
        let keep = cx.processor(move |this: &mut Shell, drawn_height: f32, _, _| {
            let Some((rows, ids)) = &drawn else {
                return Vec::new();
            };
            this.with_pane(pane, |this| {
                let index = index.get_or_init(|| index_of_columns(&columns));
                crate::views::kept_rows(this, (rows, ids), &was, drawn_height, &now, |_, id| {
                    index.card_in(id, k)
                })
            })
            .unwrap_or_default()
        });
        crate::elements::kept::rows(
            scroll.clone(),
            view.kept.get(&c.location).cloned().unwrap_or_default(),
            (count, height, 0.),
            move |drawn_height, window, cx| keep(drawn_height, window, cx),
        )
    };
    let list = uniform_list(
        crate::elements::known_by("swimlanes-column", &c.location),
        count,
        cx.processor(move |this: &mut Shell, range: Range<usize>, _, cx| {
            this.with_pane(pane, |this| {
                let theme = cx.global::<Theme>().clone();
                let held = rows.entries_in(range.clone());
                let slice = &ids[held.clone()];
                let mut covers = covers.borrow_mut();
                covers.sync(this, slice);
                let mut cards = card::read_cards(this, slice, metrics, captions.as_deref());
                for card in &mut cards {
                    card.row.look.tags.retain(|(tag, _)| {
                        !shown.iter().any(|s| skwir_core::metadata::same_tag(s, tag))
                    });
                }
                let mut cards = cards.into_iter().peekable();
                range
                    .map(|at| match rows.at(at) {
                        Some(crate::views::groups::Row::Arriving(j)) => card::arriving_card(
                            this,
                            arriving.get(j).copied(),
                            captions.as_deref(),
                            metrics,
                            &theme,
                            cx,
                        ),
                        Some(crate::views::groups::Row::Entry(card_at)) => {
                            match cards.next_if(|card| held.start + card.at == card_at) {
                                Some(card) => {
                                    let seat = crate::views::entry::Seat {
                                        index: card_at,
                                        tree: None,
                                        group: None,
                                    };
                                    card::card_element(
                                        this,
                                        &covers,
                                        &card,
                                        seat,
                                        captions.as_deref(),
                                        metrics,
                                        &theme,
                                        cx,
                                    )
                                }
                                None => div().into_any_element(),
                            }
                        }
                        _ => div().into_any_element(),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
        }),
    )
    .track_scroll(&scroll)
    .size_full();
    let total_count = c.group.unwrap_or(c.ids.len());
    let tone = c.color.map(|color| theme.tag(color));
    let header_tip: SharedString = c.tooltip.clone().into();
    let collapsed = Rc::clone(&view.collapsed);
    let loc_for_collapse = c.location.clone();
    let collapse_tip: SharedString = words!(swimlanes_collapse_lane_tip = "Collapse this swimlane")
        .say()
        .into();
    let subtitle = c
        .subtitle
        .as_ref()
        .filter(|_| shell.prefs.swimlanes_show_paths);
    let header = div()
        .id(crate::elements::known_by("swimlanes-header", &c.location))
        .flex_none()
        .h(px(packing::header_height(view.scale, subtitle.is_some())))
        .py_1()
        .whitespace_nowrap()
        .px_2()
        .flex()
        .items_center()
        .gap(px(6.))
        .border_b_1()
        .border_color(theme.border)
        .tooltip(move |_, cx| toolbar::tooltip(header_tip.clone(), cx))
        .child(
            div()
                .id(("swimlanes-col-collapse", k))
                .role(gpui::Role::Button)
                .aria_label(collapse_tip.clone())
                .size(px(20.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .tooltip(move |_, cx| toolbar::tooltip(collapse_tip.clone(), cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.activate_pane(pane, cx);
                    collapsed.borrow_mut().insert(loc_for_collapse.clone());
                    cx.notify();
                }))
                .child(crate::controls::glyph("chevron", theme.text_muted, 12.)),
        )
        .children(tone.map(|tone| div().size(px(10.)).flex_none().rounded_full().bg(tone)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .text_body()
                .child(super::title::FolderTitle {
                    name: c.title.clone().into(),
                    scroll: c.path.is_some() && shell.prefs.swimlanes_scroll_names,
                })
                .children(subtitle.map(|sub| {
                    div()
                        .w_full()
                        .truncate()
                        .text_ellipsis_middle()
                        .text_small()
                        .text_color(theme.text_muted)
                        .child(sub.clone())
                })),
        )
        .child(
            div()
                .flex_none()
                .text_small()
                .text_color(theme.text_muted)
                .child(crate::format::number(total_count)),
        );
    let col = div()
        .id(crate::elements::known_by("swimlanes-col", &c.location))
        .role(gpui::Role::ListBox)
        .when(shell.a11y, |d| {
            d.aria_label(c.tooltip.clone())
                .aria_size_of_set(c.ids.len())
        })
        .relative()
        .w(px(metrics.column_w))
        .h_full()
        .flex_none()
        .flex()
        .flex_col()
        .border_end(px(1.))
        .border_color(theme.border)
        .child(header)
        .child(
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(kept)
                .child(list)
                .child(
                    crate::elements::scrollbar::vertical(
                        ("swimlanes-scrollbar", k),
                        crate::elements::scrollbar::Scrolls::Offset(
                            scroll.0.borrow().base_handle.clone(),
                        ),
                    )
                    .across(view.row.clone()),
                ),
        );
    attach_column_drop(col, &c, cx).into_any_element()
}
