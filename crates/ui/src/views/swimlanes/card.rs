//! Card layout styles, zoom steps, metrics, and card rendering for the
//! Swimlanes view, reusing `GridView`'s folder covers, tag mosaics, and
//! archive matched-page covers.

use gpui::{AnyElement, Context, div, prelude::*, px};
use skwir_core::EntryId;
use skwir_core::thumbs::ThumbSize;

use crate::shell::Shell;
use crate::sizes::{Scale, TextSizes};
use crate::theme::Chosen;
use crate::theme::Theme;
use crate::thumbs::ThumbView;
use crate::views::arriving::PillOn;
use crate::views::grid::{self, Caption, GridView};

const MAX_NAME_LINES: u8 = 2;

/// Zoom steps for Swimlanes (`ui.zoom`, persisted in `session.swimlanes_zoom`).
pub const SWIMLANES_ZOOMS: [u32; 5] = [64, 96, 128, 176, 224];
/// Default zoom step: matches the original 36px thumbnail / 48px card height / 240px column width in `Compact`.
pub const DEFAULT_SWIMLANES_ZOOM: u32 = 96;

/// Visual arrangement of a card inside Swimlanes.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SwimlanesCardStyle {
    /// Horizontal row: thumbnail on the left, name and tags on the right.
    #[default]
    Compact,
    /// Vertical gallery card: large thumbnail on top, name and tags below.
    Gallery,
}

impl SwimlanesCardStyle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Gallery => "gallery",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Self::Compact),
            "gallery" => Some(Self::Gallery),
            _ => None,
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::Compact => Self::Gallery,
            Self::Gallery => Self::Compact,
        }
    }
}

/// Geometry metrics for one Swimlanes card style and zoom step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardMetrics {
    pub column_w: f32,
    pub card_w: f32,
    pub card_h: f32,
    pub pic_size: f32,
    pub thumb_size: ThumbSize,
}

pub(super) fn zoom_index(zoom: u32) -> usize {
    SWIMLANES_ZOOMS
        .iter()
        .position(|&z| z == zoom)
        .unwrap_or_else(|| {
            SWIMLANES_ZOOMS
                .iter()
                .position(|&z| z == DEFAULT_SWIMLANES_ZOOM)
                .unwrap_or(1)
        })
}

impl Default for CardMetrics {
    fn default() -> Self {
        Self::for_style(
            SwimlanesCardStyle::Compact,
            DEFAULT_SWIMLANES_ZOOM,
            Scale::ONE,
        )
    }
}

impl CardMetrics {
    pub fn for_style(style: SwimlanesCardStyle, zoom: u32, scale: Scale) -> Self {
        Self::with_captions(style, zoom, scale, 0)
    }

    pub(super) fn with_captions(
        style: SwimlanesCardStyle,
        zoom: u32,
        scale: Scale,
        captions: usize,
    ) -> Self {
        let idx = zoom_index(zoom);
        match style {
            SwimlanesCardStyle::Compact => {
                const PICS: [f32; 5] = [32.0, 36.0, 52.0, 72.0, 96.0];
                const COLS: [f32; 5] = [192.0, 240.0, 272.0, 304.0, 340.0];
                let pic_size = PICS[idx];
                let column_w = scale.f(COLS[idx]);
                let card_h = (pic_size + 12.0).max(scale.f(if idx == 0 { 44.0 } else { 48.0 }));
                let thumb_size = if pic_size > 64.0 {
                    ThumbSize::Large
                } else {
                    ThumbSize::Normal
                };
                Self {
                    column_w,
                    card_w: (column_w - 8.0).max(120.0),
                    card_h,
                    pic_size,
                    thumb_size,
                }
            }
            SwimlanesCardStyle::Gallery => {
                const PICS: [f32; 5] = [96.0, 144.0, 192.0, 240.0, 288.0];
                const COLS: [f32; 5] = [168.0, 216.0, 260.0, 304.0, 352.0];
                let pic_size = PICS[idx];
                let column_w = scale
                    .f(COLS[idx])
                    .max(GridView::tile_width(pic_size as u32, scale) + 10.);
                let card_h =
                    GridView::tile_height(pic_size as u32, MAX_NAME_LINES, captions, scale);
                let thumb_size = if pic_size > 96.0 {
                    ThumbSize::Large
                } else {
                    ThumbSize::Normal
                };
                Self {
                    column_w,
                    card_w: (column_w - 8.0).max(pic_size + 20.0),
                    card_h,
                    pic_size,
                    thumb_size,
                }
            }
        }
    }
}

/// What a card shows, read under the workspace lock.
pub(super) struct Card {
    pub(super) ix: Option<usize>,
    /// Its place among the ids it was read from.
    pub(super) at: usize,
    pub(super) row: crate::views::list::RowData,
}

fn card_picture(
    shell: &mut Shell,
    look: &crate::views::entry::Look,
    metrics: CardMetrics,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let pic_size = metrics.pic_size;
    let (pictures, matched_cover) = shell
        .app
        .workspace
        .read()
        .pane(shell.pane)
        .and_then(|pane| pane.drawn_entry(look.id))
        .map(|entry| (grid::mosaic_of(entry), grid::matched_cover_of(entry)))
        .unwrap_or_default();
    let thumb = match shell.thumb_or_cover(look.id, metrics.thumb_size) {
        ThumbView::Pending if look.is_dir => ThumbView::Unavailable,
        thumb => thumb,
    };
    let cover = look.is_dir && matches!(thumb, ThumbView::Ready(_));
    let side = if cover {
        pic_size - 2. * grid::COVER_FRAME
    } else {
        pic_size
    };
    let fallback: AnyElement = match thumb {
        ThumbView::Ready(thumb) => div()
            .size(px(side))
            .flex_none()
            .overflow_hidden()
            .rounded_sm()
            .child(
                thumb
                    .img(theme)
                    .size_full()
                    .object_fit(gpui::ObjectFit::Cover),
            )
            .into_any_element(),
        ThumbView::Pending => div()
            .size(px(pic_size))
            .flex_none()
            .rounded_sm()
            .bg(theme.placeholder)
            .into_any_element(),
        ThumbView::Unavailable => crate::icons::entry_picture(
            &look.icon,
            look.is_dir,
            pic_size,
            crate::icons::Mark::None,
            look.on_selection(),
            theme,
        ),
    };
    let fallback = if cover {
        grid::covered(fallback, &look.icon, pic_size, look.on_selection(), theme)
    } else {
        fallback
    };
    let inner = match &look.place {
        Some((_, Some(color))) if !pictures.is_empty() => {
            grid::mosaic(shell, pictures, pic_size, metrics.thumb_size, *color, theme)
        }
        None if !look.is_dir && matched_cover.is_some() => grid::archive_match_cover(
            shell,
            look.id,
            matched_cover.unwrap(),
            pic_size,
            metrics.thumb_size,
            theme,
            fallback,
            cx,
        ),
        _ => fallback,
    };
    crate::icons::marked(inner, pic_size, look.mark(), theme)
}

/// Render a card in either `Compact` (left thumbnail, right text) or `Gallery`
/// (large top thumbnail, text below) layout.
pub(super) fn card_element(
    shell: &mut Shell,
    card: &Card,
    seat: crate::views::entry::Seat,
    captions: Option<&[Caption]>,
    metrics: CardMetrics,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let look = &card.row.look;
    let el =
        if let Some(captions) = captions {
            grid::tile(
                shell,
                theme,
                &card.row,
                metrics.pic_size as u32,
                GridView::name_lines(&look.name, metrics.pic_size as u32, MAX_NAME_LINES, cx),
                captions,
                cx,
            )
        } else {
            let scale = crate::views::list::files_scale(theme);
            let picture = card_picture(shell, look, metrics, theme, cx);
            let act = card
                .ix
                .map(|_| Shell::tag_act(shell.pane, Some(look.id), false, cx));
            let base = div()
                .id(crate::elements::known_by("card", look.id))
                .relative()
                .h(px(metrics.card_h))
                .flex_1()
                .min_w_0()
                .rounded_md()
                .border_1()
                .border_color(match (look.cursor, look.ring) {
                    (true, _) if look.on_selection() => theme.selection_text,
                    (true, _) => theme.accent,
                    (false, Some(ring)) => theme.tag(ring),
                    (false, None) => theme.border,
                })
                .map(|d| match (look.selected, look.quiet, look.ring) {
                    (true, false, _) => d.chosen(theme),
                    (true, true, _) => d.bg(theme.highlight),
                    (false, _, Some(ring)) => d.bg(theme.tag_fill(ring)),
                    (false, _, None) => d.bg(theme.surface),
                })
                .when(!look.selected, |d| d.hover(|s| s.bg(theme.hover)));

            base.px_2()
                .flex()
                .items_center()
                .gap_2()
                .child(picture)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(crate::views::entry::name(
                                    div().id("card-name").text_body(),
                                    look,
                                ))
                                .children(
                                    look.writing
                                        .then(|| {
                                            crate::views::arriving::writing_pill(PillOn::Row, theme)
                                        })
                                        .or_else(|| {
                                            look.read_progress.map(|p| {
                                                crate::views::arriving::read_progress_pill(
                                                    p,
                                                    PillOn::Row,
                                                    theme,
                                                )
                                            })
                                        }),
                                ),
                        )
                        .when(!look.tags.is_empty(), |d| {
                            d.child(
                                div()
                                    .flex()
                                    .w_full()
                                    .h(scale.px(crate::tags::CHIP_HEIGHT))
                                    .child(crate::views::entry::tags(
                                        look,
                                        crate::tags::StripOn::Row {
                                            selected: look.on_selection(),
                                        },
                                        theme,
                                        act,
                                    )),
                            )
                        }),
                )
        };

    let el = if card.ix.is_some() {
        crate::views::entry::behave(el, look, seat, shell, cx)
    } else {
        el.role(gpui::Role::ListBoxOption).when(shell.a11y, |d| {
            d.aria_label(look.name.clone())
                .when_some(crate::tags::said(&look.tags, look.rating), |d, said| {
                    d.aria_description(said)
                })
                .aria_position_in_set(seat.index)
        })
    };
    frame(el, metrics)
}

/// An arriving item rendered as a card (ADR-135).
pub(super) fn arriving_card(
    shell: &mut Shell,
    i: Option<usize>,
    captions: Option<&[Caption]>,
    metrics: CardMetrics,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let Some(arriving) = i.and_then(|i| shell.ui().list.arriving.get(i).cloned()) else {
        return div().into_any_element();
    };
    let i = i.unwrap_or_default();
    let pic_size = metrics.pic_size;
    if let Some(captions) = captions {
        let zoom = pic_size as u32;
        let rows = shell.arriving_data(
            std::iter::once(i),
            GridView::icon(zoom).1,
            grid::caption_columns(captions),
        );
        let Some((_, row)) = rows.first() else {
            return div().into_any_element();
        };
        return frame(
            grid::arriving_cell(
                shell,
                theme,
                row,
                &arriving,
                i,
                zoom,
                GridView::name_lines(&row.look.name, zoom, MAX_NAME_LINES, cx),
                captions,
                cx,
            ),
            metrics,
        );
    }
    let look = shell.arriving_look(&arriving, pic_size as u16);
    let dim = crate::views::arriving::OPACITY;
    let base = div()
        .id(("arriving-card", i))
        .relative()
        .h(px(metrics.card_h))
        .flex_1()
        .min_w_0()
        .rounded_md()
        .overflow_hidden()
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .child(crate::views::arriving::tint(&arriving, theme));
    let el = base
        .px_2()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_none()
                .opacity(dim)
                .child(look.picture(pic_size, theme)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_1()
                .child(crate::views::entry::name(
                    div().id("arriving-card-name").text_body().opacity(dim),
                    &look,
                ))
                .child(crate::views::arriving::pill(&arriving, PillOn::Row, theme)),
        );
    let el = crate::views::arriving::acting(el, &arriving, shell, cx);
    let el = crate::views::arriving::expose(el, &look.name, &arriving, shell.a11y);
    frame(el, metrics)
}

fn frame(el: impl IntoElement, metrics: CardMetrics) -> AnyElement {
    div()
        .w_full()
        .h(px(metrics.card_h + 4.))
        .px_1()
        .py(px(2.))
        .flex()
        .child(el)
        .into_any_element()
}

/// Read what cards for `ids` show, under the workspace lock.
pub(super) fn read_cards(
    shell: &mut Shell,
    ids: &[EntryId],
    metrics: CardMetrics,
    captions: Option<&[Caption]>,
) -> Vec<Card> {
    let pic_size = if captions.is_some() {
        GridView::icon(metrics.pic_size as u32).1
    } else {
        metrics.pic_size as u16
    };
    let columns = grid::caption_columns(captions.unwrap_or_default());
    let date = shell.dates_said(columns);
    let index: std::collections::HashMap<EntryId, usize> = ids
        .iter()
        .filter_map(|id| Some((*id, shell.ui().list.index_of(*id)?)))
        .collect();
    let app = std::sync::Arc::clone(&shell.app);
    let ws = app.workspace.read();
    let Some(pane) = ws.pane(shell.pane) else {
        return Vec::new();
    };
    let out: Vec<Card> = ids
        .iter()
        .enumerate()
        .filter_map(|(at, &id)| {
            let ix = index.get(&id).copied();
            let look = shell.look(pane, id, pic_size)?;
            let folder = || pane.path_of(id)?.parent().map(ToOwned::to_owned);
            let row = shell.row_data(
                pane.drawn_entry(id)?,
                look,
                ix.unwrap_or(at),
                columns,
                &date,
                &folder,
            );
            Some(Card { ix, at, row })
        })
        .collect();
    drop(ws);
    shell.request_hydrate(ids.to_vec());
    shell.type_names.request(&app);
    shell.icons.request(&app);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sizes::Scale;

    #[test]
    fn card_metrics_scale_monotonically_and_preserve_default_compact_dimensions() {
        let scale = Scale::ONE;
        let default_compact =
            CardMetrics::for_style(SwimlanesCardStyle::Compact, DEFAULT_SWIMLANES_ZOOM, scale);
        assert_eq!(default_compact.pic_size, 36.0);
        assert_eq!(default_compact.card_h, 48.0);
        assert_eq!(default_compact.column_w, 240.0);
        assert_eq!(default_compact.thumb_size, ThumbSize::Normal);

        for style in [SwimlanesCardStyle::Compact, SwimlanesCardStyle::Gallery] {
            let metrics: Vec<_> = SWIMLANES_ZOOMS
                .into_iter()
                .map(|zoom| CardMetrics::for_style(style, zoom, scale))
                .collect();
            for pair in metrics.windows(2) {
                assert!(pair[1].pic_size > pair[0].pic_size);
                assert!(pair[1].column_w > pair[0].column_w);
                assert!(pair[1].card_h > pair[0].card_h);
            }
        }
        assert_eq!(
            CardMetrics::for_style(SwimlanesCardStyle::Compact, 176, scale).thumb_size,
            ThumbSize::Large
        );
        assert_eq!(
            CardMetrics::for_style(SwimlanesCardStyle::Gallery, 96, scale).thumb_size,
            ThumbSize::Large
        );
        assert_eq!(
            CardMetrics::for_style(SwimlanesCardStyle::Gallery, 64, scale).thumb_size,
            ThumbSize::Normal
        );
    }

    #[test]
    fn card_style_roundtrip_and_toggle() {
        assert_eq!(
            SwimlanesCardStyle::parse("compact"),
            Some(SwimlanesCardStyle::Compact)
        );
        assert_eq!(
            SwimlanesCardStyle::parse("Gallery"),
            Some(SwimlanesCardStyle::Gallery)
        );
        assert_eq!(SwimlanesCardStyle::parse("invalid"), None);
        assert_eq!(
            SwimlanesCardStyle::Compact.toggle(),
            SwimlanesCardStyle::Gallery
        );
        assert_eq!(
            SwimlanesCardStyle::Gallery.toggle(),
            SwimlanesCardStyle::Compact
        );
    }
}
