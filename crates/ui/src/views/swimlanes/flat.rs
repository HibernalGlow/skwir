//! The ungrouped search grid. Arrivals and selection stay in pane order.
use super::*;
use crate::elements::uniform_grid::{TileHeights, uniform_grid};
use crate::views::groups::Tile;
use gpui::{px, size};
use std::ops::Range;

impl SwimlanesView {
    pub(super) fn render_flat(
        &mut self,
        shell: &mut Shell,
        metrics: CardMetrics,
        style: SwimlanesCardStyle,
        cx: &mut Context<Shell>,
    ) -> AnyElement {
        self.col_covers.clear();
        self.mode = DrawnMode::FlatGrid;
        let pane = shell.pane;
        let list = &shell.ui().list;
        let captions = self.captions.clone();
        let sorted = Arc::clone(&list.sorted);
        let entries = sorted.len();
        // FlatResults has no headings. Reuse the list's arriving tiles and
        // preserve the cursor or first visible selection across grid reflow.
        let rows = list.rows.clone();
        let keeps = {
            let drawn = self.flat_rows.clone();
            let order = Arc::clone(&self.order);
            let rows = rows.clone();
            let scroll = self.flat_grid.clone();
            cx.processor(move |this: &mut Shell, (): (), _, _| {
                this.with_pane(pane, |this| {
                    let (tiles, shown): (Vec<_>, Vec<_>) = scroll
                        .shown()
                        .filter_map(|tile| match drawn.at_tile(tile)? {
                            Tile::Entry(at) => Some((tile, *order.get(at)?)),
                            Tile::Arriving(_) => None,
                        })
                        .unzip();
                    let list = &this.ui().list;
                    crate::views::kept(this, &shown)
                        .into_iter()
                        .filter_map(|at| Some((tiles[at], rows.tile_of(list.index_of(shown[at])?))))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
            })
        };
        let count = rows.tiles();
        self.flat_rows = rows.clone();
        self.order = Arc::clone(&sorted);
        if let Some((ix, _)) = self.wanted.take() {
            self.flat_grid.scroll_to_item(rows.tile_of(ix));
        }

        let covers = Rc::clone(&self.flat_covers);
        let drawn_rows = rows.clone();
        let render = cx.processor(
            move |this: &mut Shell, (range, _cols): (Range<usize>, usize), _, cx| {
                this.with_pane(pane, |this| {
                    let theme = cx.global::<Theme>().clone();
                    let held = drawn_rows.entries_in_tiles(range.clone());
                    let ids = &sorted[held.clone()];
                    let mut covers = covers.borrow_mut();
                    covers.sync(this, ids);
                    let mut cards = card::read_cards(this, ids, metrics, captions.as_deref())
                        .into_iter()
                        .peekable();
                    range
                        .map(|tile| match drawn_rows.at_tile(tile) {
                            Some(Tile::Entry(ix)) => {
                                match cards.next_if(|card| held.start + card.at == ix) {
                                    Some(card) => {
                                        let seat = crate::views::entry::Seat {
                                            index: ix,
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
                            Some(Tile::Arriving(i)) => card::arriving_card(
                                this,
                                Some(i),
                                captions.as_deref(),
                                metrics,
                                &theme,
                                cx,
                            ),
                            None => div().into_any_element(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
            },
        );
        let tile_h = metrics.card_h + 4.0;
        let revision = (style as u64)
            ^ ((metrics.card_w.to_bits() as u64) << 8)
            ^ ((tile_h.to_bits() as u64) << 24);
        let grid = uniform_grid(
            ("swimlanes-flat-grid", pane.0 as usize),
            count,
            px(metrics.card_w),
            TileHeights {
                revision,
                of: Rc::new(move |_| tile_h),
            },
            move |range, cols, window, cx| render((range, cols), window, cx),
        )
        .gap(size(px(8.0), px(6.0)))
        .max_gap(px(24.0))
        .track_scroll(self.flat_grid.clone())
        .keeps(move |window, cx| keeps((), window, cx))
        .size_full()
        .px_2()
        .py_1();

        let marquee = crate::elements::marquee::Marquee {
            pane,
            shell: cx.weak_entity(),
            source: crate::elements::marquee::Source::Grid(self.flat_grid.clone(), rows),
            count: entries,
            scroll: self.flat_grid.0.borrow().base_handle.clone(),
            drag: shell.marquee.clone(),
            elsewhere: None,
        };
        div()
            .id(("swimlanes-flat", pane.0 as usize))
            .relative()
            .size_full()
            .child(grid)
            .child(marquee)
            .child(crate::elements::scrollbar::vertical(
                ("swimlanes-flat-scrollbar", pane.0 as usize),
                crate::elements::scrollbar::Scrolls::Offset(
                    self.flat_grid.0.borrow().base_handle.clone(),
                ),
            ))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.activate_pane(pane, cx);
                this.drop_external(paths.paths(), window, cx);
            }))
            .on_drop(
                cx.listener(move |this, promised: &gpui::PromisedFiles, window, cx| {
                    this.activate_pane(pane, cx);
                    this.drop_promised_external(promised, window, cx);
                }),
            )
            .into_any_element()
    }
}
