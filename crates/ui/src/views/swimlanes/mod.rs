//! The Swimlanes view (internal id `swimlanes`):
//! - Search results default to a full-width multi-column flat grid (`FlatResults`)
//!   with subfolders collapsed; `ui.swimlanes_search_expand` restores subfolder columns.
//! - Multi-folder listings and search results can group entries by smallest folder
//!   (`ui.swimlanes_group_by_folder` or `GroupBy::Key(SortKey::Folder)`) with upward
//!   merge levels relative to the common ancestor (`ui.swimlanes_folder_merge_level`).
//! - Classic folder/tag boards open subfolder columns in place (up to `MAX_COLUMNS`).
//! - Swimlanes support individual and global collapse to a narrow rail while keeping
//!   drag-and-drop targets active.
//! - Cards support `Compact` (left thumbnail) and `Gallery` (top large thumbnail)
//!   layouts across 5 zoom steps (`SWIMLANES_ZOOMS`), reusing `GridView` cover helpers.

#[allow(unused_imports)]
use crate::gpui_compat::*;
mod bar;
mod card;
mod column;
mod flat;
mod grouping;
mod navigation;
mod packing;
mod title;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{AnyElement, Context, ExternalPaths, ScrollHandle, ScrollStrategy, UniformListScrollHandle, Window, div, prelude::*};
use skwir_core::command::Invocation;
use skwir_core::{EntryId, Location, SortKey};

use crate::elements::uniform_grid::UniformGridScrollHandle;
use crate::elements::zoom_wheel::{self, Zoomed};
use crate::shell::Shell;
use crate::theme::Theme;
use crate::view::{Nav, PaneView};
use crate::views::list::Detail;

pub use card::{CardMetrics, DEFAULT_SWIMLANES_ZOOM, SWIMLANES_ZOOMS, SwimlanesCardStyle};
use grouping::{Column, build_folder_swimlanes, folder_swimlanes_to_columns, group_columns_capped};
pub use grouping::{MAX_COLUMNS, MAX_GROUP_COLUMNS, MAX_MERGE_LEVEL};

/// Width of a collapsed swimlane rail at 100 % scale.
const COLLAPSED_W: f32 = 38.0;
/// Maximum characters displayed vertically on a collapsed rail before ellipsis.
const COLLAPSED_MAX_CHARS: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ViewMode {
    FolderGrouped,
    PaneGrouped,
    FlatResults,
    #[default]
    ClassicColumns,
}

/// A pane's explicit grouping wins over the saved fallback. Turning the
/// effective switch off must clear Folder even when it follows the sort.
pub(crate) fn folder_toggle(
    key: Option<SortKey>,
    saved: bool,
    requested: Option<bool>,
) -> (bool, bool) {
    let active = key.map_or(saved, |key| key == SortKey::Folder);
    let on = requested.unwrap_or(!active);
    let clear = key.is_some_and(|key| (key == SortKey::Folder) != on);
    (on, clear)
}

pub(crate) fn folder_grouped(shell: &Shell) -> bool {
    decide_mode(
        shell.column_applies(Detail::Folder),
        false,
        shell.ui().list.rows.grouped(),
        shell.sort_spec().group_key(),
        shell.prefs.swimlanes_group_by_folder,
        false,
    ) == ViewMode::FolderGrouped
}

/// The saved preference can exceed the depth of the current search.
fn merge_steps(saved: u32, depth: usize) -> (u32, u32) {
    let limit = depth.min(MAX_MERGE_LEVEL as usize) as u32;
    (saved.min(limit), limit)
}

pub(crate) fn folder_merge_steps(shell: &Shell) -> (u32, u32) {
    let ui = shell.ui();
    let depth = ui
        .views
        .get(ui.view_id)
        .and_then(|view| view.folder_merge_depth())
        .unwrap_or(MAX_MERGE_LEVEL as usize);
    merge_steps(shell.prefs.swimlanes_folder_merge_level, depth)
}

fn decide_mode(
    multi_folder: bool,
    is_search: bool,
    pane_grouped: bool,
    pane_group_key: Option<SortKey>,
    swimlanes_group_by_folder: bool,
    swimlanes_search_expand: bool,
) -> ViewMode {
    if multi_folder
        && (pane_group_key == Some(SortKey::Folder) || (!pane_grouped && swimlanes_group_by_folder))
    {
        ViewMode::FolderGrouped
    } else if pane_grouped {
        ViewMode::PaneGrouped
    } else if is_search && !swimlanes_search_expand {
        ViewMode::FlatResults
    } else {
        ViewMode::ClassicColumns
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DrawnMode {
    #[default]
    Columns,
    FlatGrid,
}

/// A column drawn: its entry, location, cards, and whether it is collapsed.
#[derive(Clone)]
struct DrawnColumn {
    at: Option<EntryId>,
    location: Location,
    ids: Arc<[EntryId]>,
    collapsed: bool,
}

type ColumnsOf = (u64, u64, u64, skwir_core::SortSpec, u64, u64);
type Against = (u64, u64);
type Cards = (crate::views::groups::RowMap, Arc<[EntryId]>);
type DrawnIndex = std::cell::OnceCell<Placed>;
type FolderColumnsOf = (u64, Arc<[EntryId]>, u32, bool, u64);

#[derive(Default)]
struct Placed {
    first: HashMap<EntryId, (usize, Option<usize>)>,
    also: HashMap<EntryId, Vec<(usize, Option<usize>)>>,
}

impl Placed {
    fn put(&mut self, id: EntryId, at: (usize, Option<usize>)) {
        match self.first.entry(id) {
            std::collections::hash_map::Entry::Vacant(first) => {
                first.insert(at);
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                self.also.entry(id).or_default().push(at);
            }
        }
    }

    fn all(&self, id: EntryId) -> impl Iterator<Item = (usize, Option<usize>)> + '_ {
        let also = self.also.get(&id).map_or(&[][..], Vec::as_slice);
        self.first
            .get(&id)
            .copied()
            .into_iter()
            .chain(also.iter().copied())
    }

    fn card_in(&self, id: EntryId, k: usize) -> Option<usize> {
        self.all(id).find(|(at, _)| *at == k)?.1
    }
}

fn index_of_columns(drawn: &[DrawnColumn]) -> Placed {
    let mut index = Placed {
        first: HashMap::with_capacity(drawn.iter().map(|c| c.ids.len() + 1).sum()),
        also: HashMap::new(),
    };
    for (k, col) in drawn.iter().enumerate() {
        for (card, id) in col.ids.iter().enumerate() {
            index.put(*id, (k, Some(card)));
        }
        if let Some(at) = col.at {
            index.put(at, (k, None));
        }
    }
    index
}

fn column_offsets(widths: &[f32]) -> Vec<(f32, f32)> {
    let mut x = 0.0;
    let mut out = Vec::with_capacity(widths.len());
    for &w in widths {
        out.push((x, w));
        x += w;
    }
    out
}

fn collapsed_chars(title: &str) -> Vec<char> {
    let mut chars: Vec<char> = title.chars().collect();
    if chars.len() > COLLAPSED_MAX_CHARS {
        chars.truncate(COLLAPSED_MAX_CHARS);
        chars.push('…');
    }
    chars
}

#[derive(Default)]
pub struct SwimlanesView {
    mode: DrawnMode,
    asked: Option<(Against, Vec<EntryId>)>,
    wanted: Option<(usize, ScrollStrategy)>,
    scrolls: HashMap<Location, UniformListScrollHandle>,
    kept: HashMap<Location, crate::elements::kept::Memory>,
    collapsed: Rc<RefCell<HashSet<Location>>>,
    row: ScrollHandle,
    grab: crate::elements::pan::Grab,
    middle: Rc<std::cell::Cell<Option<(EntryId, gpui::Point<gpui::Pixels>)>>>,
    packing: packing::Packing,
    kept_across: crate::elements::kept::Memory,
    drawn: Rc<[DrawnColumn]>,
    drawn_was: Rc<[DrawnColumn]>,
    drawn_index: Rc<DrawnIndex>,
    order: Arc<[EntryId]>,
    seen: Vec<(String, Location, Option<PathBuf>, Option<usize>)>,
    columns_of: Option<(ColumnsOf, Vec<Column>, Vec<EntryId>, Against)>,
    folder_columns_of: Option<(FolderColumnsOf, Vec<Column>, usize)>,
    groups_of: Option<(Arc<[EntryId]>, (usize, usize, usize), u64, Vec<Column>)>,
    last_max_depth: usize,
    scale: crate::sizes::Scale,
    metrics: CardMetrics,
    captions: Option<Rc<[super::grid::Caption]>>,
    closed_for: Option<u64>,
    arriving: HashMap<Location, (crate::views::groups::RowMap, Vec<usize>)>,
    cards: HashMap<Location, Cards>,
    cards_was: HashMap<Location, Cards>,
    arriving_for: Option<(usize, usize, usize)>,
    flat_grid: UniformGridScrollHandle,
    flat_rows: crate::views::groups::RowMap,
}

impl SwimlanesView {
    fn rows_of(&self, c: &Column) -> crate::views::groups::RowMap {
        self.arriving.get(&c.location).map_or_else(
            || crate::views::groups::RowMap::flat(c.ids.len()),
            |(rows, _)| rows.clone(),
        )
    }

    fn find(&self, id: EntryId) -> Option<(usize, Option<usize>)> {
        self.drawn_index
            .get_or_init(|| index_of_columns(&self.drawn))
            .first
            .get(&id)
            .copied()
    }

    fn scroll_card(&mut self, ix: usize, strategy: ScrollStrategy) {
        let Some(&id) = self.order.get(ix) else {
            return;
        };
        let Some((k, card)) = self.find(id) else {
            return;
        };
        let col = &self.drawn[k];
        if !col.collapsed
            && let (Some(card), Some(scroll)) = (card, self.scrolls.get(&col.location))
        {
            let row = self
                .arriving
                .get(&col.location)
                .map_or(card, |(rows, _)| rows.row_of(card));
            scroll.scroll_to_item(row, strategy);
        }
        self.row.scroll_to_item(self.packing.track[k]);
    }

    fn collapse_expanded_once(&mut self, shell: &Shell) {
        let pane = shell.pane;
        let listing = shell
            .app
            .workspace
            .read()
            .pane(pane)
            .and_then(|p| (!p.expanded().is_empty()).then(|| p.listing.id()));
        if let Some(listing) = listing
            && self.closed_for != Some(listing)
        {
            self.closed_for = Some(listing);
            self.asked = None;
            if let Err(error) = shell.app.dispatch(&Invocation::with_args(
                "expand",
                &serde_json::json!({ "mode": "collapse_all", "pane": pane }),
            )) {
                tracing::debug!("swimlanes: {error:#}");
            }
        }
    }

    fn group_columns(&mut self, shell: &Shell) -> Vec<Column> {
        let list = &shell.ui().list;
        let key = list.rows.key();
        let said = skwir_core::words::revision();
        if let Some((order, at, said_at, columns)) = &self.groups_of
            && Arc::ptr_eq(order, &list.sorted)
            && *at == key
            && *said_at == said
        {
            return columns.clone();
        }
        let columns = group_columns_capped(&list.rows, &list.sorted, MAX_GROUP_COLUMNS);
        self.groups_of = Some((Arc::clone(&list.sorted), key, said, columns.clone()));
        columns
    }

    fn folder_columns(&mut self, shell: &Shell) -> Vec<Column> {
        let list = &shell.ui().list;
        let sort_spec = shell.sort_spec();
        let ascending = sort_spec.groups_ascending();
        let merge_level = shell.prefs.swimlanes_folder_merge_level;
        let said = skwir_core::words::revision();
        let listing_id = list.listing().unwrap_or(0);
        if let Some((key, columns, max_depth)) = &self.folder_columns_of
            && key.0 == listing_id
            && Arc::ptr_eq(&key.1, &list.sorted)
            && key.2 == merge_level
            && key.3 == ascending
            && key.4 == said
        {
            self.last_max_depth = *max_depth;
            return columns.clone();
        }
        let entries: Vec<(EntryId, Option<PathBuf>)> = {
            let ws = shell.app.workspace.read();
            let Some(pane) = ws.pane(shell.pane) else {
                self.last_max_depth = 0;
                return Vec::new();
            };
            list.sorted
                .iter()
                .map(|&id| {
                    let folder = pane.entry(id).and_then(|e| {
                        if e.is_place() {
                            return None;
                        }
                        e.metadata
                            .value(skwir_core::entry::keys::TRASHED_FROM)
                            .and_then(skwir_core::Value::as_str)
                            .map(PathBuf::from)
                            .or_else(|| pane.path_of(id)?.parent().map(Path::to_path_buf))
                    });
                    (id, folder)
                })
                .collect()
        };
        let (lanes, max_depth) =
            build_folder_swimlanes(&entries, merge_level, ascending, MAX_GROUP_COLUMNS);
        let columns = folder_swimlanes_to_columns(lanes);
        self.last_max_depth = max_depth;
        self.folder_columns_of = Some((
            (
                listing_id,
                Arc::clone(&list.sorted),
                merge_level,
                ascending,
                said,
            ),
            columns.clone(),
            max_depth,
        ));
        columns
    }

    fn columns(&mut self, shell: &Shell) -> (Vec<Column>, Vec<EntryId>, Against) {
        let of = {
            let ws = shell.app.workspace.read();
            let Some(pane) = ws.pane(shell.pane) else {
                return (Vec::new(), Vec::new(), (0, 0));
            };
            (
                pane.listing.id(),
                pane.listing.version(),
                pane.tree_version(),
                pane.sort,
                pane.filter_version(),
                shell.app.settings.revision(),
            )
        };
        if let Some((at, columns, missing, against)) = &self.columns_of
            && *at == of
        {
            return (columns.clone(), missing.clone(), *against);
        }
        let worked = self.work_out_columns(shell);
        self.columns_of = Some((of, worked.0.clone(), worked.1.clone(), worked.2));
        worked
    }

    fn work_out_columns(&mut self, shell: &Shell) -> (Vec<Column>, Vec<EntryId>, Against) {
        let ws = shell.app.workspace.read();
        let Some(pane) = ws.pane(shell.pane) else {
            return (Vec::new(), Vec::new(), (0, 0));
        };
        let spec = pane.sorting();
        let top = pane.listing.order_shown(&spec);
        let shown = pane.location().cloned();
        let mut columns = Vec::new();
        let mut missing = Vec::new();
        let mut loose: Vec<EntryId> = Vec::new();
        for &id in top.iter() {
            let Some(e) = pane.entry(id) else { continue };
            if !e.is_dir() || columns.len() >= MAX_COLUMNS {
                loose.push(id);
                continue;
            }
            let (location, path) = if let Some(place) = pane.location_of(id) {
                (place, None)
            } else if let Some(dir) = pane.path_of(id) {
                (Location::from_path(&dir), Some(dir))
            } else {
                loose.push(id);
                continue;
            };
            let color = e
                .metadata
                .value(skwir_core::entry::keys::PLACE_TAG)
                .and_then(skwir_core::Value::as_str)
                .map(|tag| shell.tag_colors.of(tag));
            let opened = pane.expanded().iter().find(|o| o.at == id);
            if opened.is_none() {
                missing.push(id);
            }
            let ids = opened
                .and_then(|o| pane.kept(&o.location))
                .map_or_else(|| Arc::from([]), |listing| listing.order_shown(&spec));
            let shown = if path.is_none() {
                shell.app.tags_shown(&location).into()
            } else {
                Arc::from([])
            };
            let tooltip = path
                .as_deref()
                .map(|p| skwir_core::os_path::from_home(p).controls_shown())
                .unwrap_or_else(|| crate::views::entry::DrawnName::of(e.drawn_name()).to_string());
            columns.push(Column {
                at: Some(id),
                title: grouping::folder_label(e.drawn_name()),
                subtitle: path
                    .as_deref()
                    .and_then(|path| grouping::parent_subtitle(path, None)),
                tooltip,
                location,
                path,
                color,
                shown,
                ids,
                group: None,
                groups: 0..0,
            });
        }
        for c in &columns {
            if !self.seen.iter().any(|(_, l, _, _)| *l == c.location) {
                self.seen
                    .push((c.title.clone(), c.location.clone(), c.path.clone(), c.color));
            }
        }
        for (k, (title, location, path, color)) in self.seen.iter().enumerate() {
            if !columns.iter().any(|c| c.location == *location) {
                let tooltip = path
                    .as_deref()
                    .map(|p| skwir_core::os_path::from_home(p).controls_shown())
                    .unwrap_or_else(|| title.clone());
                columns.insert(
                    k.min(columns.len()),
                    Column {
                        at: None,
                        title: title.clone(),
                        subtitle: path
                            .as_deref()
                            .and_then(|path| grouping::parent_subtitle(path, None)),
                        tooltip,
                        location: location.clone(),
                        path: path.clone(),
                        color: *color,
                        shown: Arc::from([]),
                        ids: Arc::from([]),
                        group: None,
                        groups: 0..0,
                    },
                );
            }
        }
        if let Some(shown) = shown.filter(|_| !loose.is_empty() || columns.is_empty()) {
            let title = shell.app.location_title(&shown).say();
            let tooltip = shown
                .path()
                .as_deref()
                .map(|p| skwir_core::os_path::from_home(p).controls_shown())
                .unwrap_or_else(|| title.clone());
            columns.insert(
                0,
                Column {
                    at: None,
                    title,
                    subtitle: shown
                        .path()
                        .as_deref()
                        .and_then(|path| grouping::parent_subtitle(path, None)),
                    tooltip,
                    path: shown.path(),
                    location: shown,
                    color: None,
                    shown: Arc::from([]),
                    ids: loose.into(),
                    group: None,
                    groups: 0..0,
                },
            );
        }
        (
            columns,
            missing,
            (pane.listing.id(), pane.expanded_version()),
        )
    }
}

fn arriving_columns(
    shell: &Shell,
    columns: &[Column],
    grouped: bool,
) -> HashMap<Location, (crate::views::groups::RowMap, Vec<usize>)> {
    let list = &shell.ui().list;
    let mut mine: Vec<Vec<usize>> = vec![Vec::new(); columns.len()];
    if grouped {
        let mut column_of = vec![None; list.rows.spans().len()];
        for (k, c) in columns.iter().enumerate() {
            for n in c.groups.clone() {
                if let Some(slot) = column_of.get_mut(n) {
                    *slot = Some(k);
                }
            }
        }
        for (i, placed) in list.arriving_placed.iter().enumerate() {
            if let Some(k) = placed
                .group
                .and_then(|n| column_of.get(n).copied().flatten())
            {
                mine[k].push(i);
            }
        }
    } else {
        let column_of: HashMap<PathBuf, usize> = columns
            .iter()
            .enumerate()
            .filter_map(|(k, c)| {
                Some((
                    skwir_core::os_path::as_compared(c.path.as_deref()?).into_owned(),
                    k,
                ))
            })
            .collect();
        for (i, arriving) in list.arriving.iter().enumerate() {
            let folder = skwir_core::os_path::as_compared(arriving.arrival.folder.as_path());
            if let Some(&k) = column_of.get(folder.as_ref()) {
                mine[k].push(i);
            }
        }
    }
    columns
        .iter()
        .zip(mine)
        .map(|(c, mine)| (c.location.clone(), arriving_rows(list, c, mine)))
        .collect()
}

fn arriving_rows(
    list: &crate::list::ListState,
    c: &Column,
    mine: Vec<usize>,
) -> (crate::views::groups::RowMap, Vec<usize>) {
    if mine.is_empty() {
        return (crate::views::groups::RowMap::flat(c.ids.len()), mine);
    }
    let placed: Vec<crate::views::groups::Placed> = mine
        .iter()
        .map(|&i| {
            let at = list.arriving_placed.get(i).map_or(usize::MAX, |p| p.at);
            let slot = c
                .ids
                .partition_point(|id| list.index_of(*id).is_some_and(|ix| ix < at));
            crate::views::groups::Placed {
                at: slot,
                ..Default::default()
            }
        })
        .collect();
    (
        crate::views::groups::RowMap::arriving(Arc::from([]), c.ids.len(), &placed, &[]),
        mine,
    )
}

pub(crate) fn is_search_pane(shell: &Shell) -> bool {
    let ws = shell.app.workspace.read();
    ws.pane(shell.pane).is_some_and(|p| {
        p.shown()
            .is_some_and(|loc| shell.app.is_search_result_location(loc))
            || (p.is_filtered() && p.lens().is_none())
    })
}

impl PaneView for SwimlanesView {
    fn id(&self) -> &'static str {
        crate::view::SWIMLANES
    }

    fn opens_in_place(&self) -> bool {
        true
    }

    fn zooms(&self) -> crate::view::Zooms {
        crate::view::Zooms::Swimlanes
    }

    fn defer_middle(&self, id: EntryId, from: gpui::Point<gpui::Pixels>) -> bool {
        if self.mode == DrawnMode::Columns && self.grab.movable() {
            self.middle.set(Some((id, from)));
            return true;
        }
        false
    }

    fn jump_to_group(&self, key: &str) {
        if self.mode == DrawnMode::Columns
            && let Some(k) = self
                .drawn
                .iter()
                .position(|c| c.location.to_string() == key)
            && let Some(&track) = self.packing.track.get(k)
        {
            self.row.scroll_to_item(track);
        }
    }

    fn folder_merge_depth(&self) -> Option<usize> {
        Some(self.last_max_depth)
    }

    fn visual_order(&self) -> Option<Vec<EntryId>> {
        if self.mode != DrawnMode::Columns || self.drawn.is_empty() {
            return None;
        }
        let mut seen = std::collections::HashSet::new();
        let mut ordered = Vec::new();
        for col in self.drawn.iter() {
            for &id in col.ids.iter() {
                if seen.insert(id) {
                    ordered.push(id);
                }
            }
        }
        (!ordered.is_empty()).then_some(ordered)
    }

    fn scroll_anchor(&self) -> Option<(usize, f32)> {
        if self.mode != DrawnMode::FlatGrid {
            return None;
        }
        let (tile, within) = self.flat_grid.anchor();
        Some((self.flat_rows.entry_of_tile(tile).unwrap_or(tile), within))
    }

    fn at_very_top(&self) -> bool {
        self.mode == DrawnMode::FlatGrid
            && crate::elements::kept::at_top(-self.flat_grid.offset_y())
    }

    fn restore_anchor(&mut self, (ix, within): (usize, f32)) {
        if self.mode == DrawnMode::FlatGrid {
            self.flat_grid
                .scroll_to_anchor((self.flat_rows.tile_of(ix), within));
        } else {
            self.scroll_to(ix);
        }
    }

    fn render(&mut self, shell: &mut Shell, _: &mut Window, cx: &mut Context<Shell>) -> AnyElement {
        let theme = cx.global::<Theme>().clone();
        self.scale = crate::views::list::files_scale(&theme);
        let style = shell.prefs.swimlanes_card_style;
        self.captions =
            (style == SwimlanesCardStyle::Gallery).then(|| shell.grid_captions().into());
        let metrics = CardMetrics::with_captions(
            style,
            shell.swimlanes_zoom,
            self.scale,
            self.captions.as_deref().map_or(0, <[_]>::len),
        );
        self.metrics = metrics;

        let multi_folder = shell.column_applies(Detail::Folder);
        let is_search = is_search_pane(shell);
        let pane_grouped = shell.ui().list.rows.grouped();
        let pane_group_key = shell.sort_spec().group_key();
        let mode = decide_mode(
            multi_folder,
            is_search,
            pane_grouped,
            pane_group_key,
            shell.prefs.swimlanes_group_by_folder,
            shell.prefs.swimlanes_search_expand,
        );

        let pane = shell.pane;
        let wheel = zoom_wheel::overlay(Zoomed::View(pane), cx).into_any_element();

        if mode == ViewMode::FlatResults {
            self.collapse_expanded_once(shell);
            self.last_max_depth = 0;
            let bar = bar::render_bar(
                shell,
                bar::BarState {
                    multi_folder,
                    is_search,
                    folder_grouped: false,
                    any_grouped: false,
                    column_locations: Vec::new(),
                    max_depth: 0,
                    all_collapsed: false,
                    navigation: None,
                },
                Rc::clone(&self.collapsed),
                self.scale,
                &theme,
                cx,
            );
            let body = self.render_flat(shell, metrics, style, cx);
            return div()
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .child(bar)
                .child(div().relative().flex_1().min_h_0().child(body).child(wheel))
                .into_any_element();
        }

        if self.mode == DrawnMode::FlatGrid {
            self.flat_rows = Default::default();
        }
        self.mode = DrawnMode::Columns;
        let (columns, missing, against, arriving_grouped) = match mode {
            ViewMode::FolderGrouped => {
                self.collapse_expanded_once(shell);
                (self.folder_columns(shell), Vec::new(), (0, 0), false)
            }
            ViewMode::PaneGrouped => {
                self.collapse_expanded_once(shell);
                self.last_max_depth = 0;
                (self.group_columns(shell), Vec::new(), (0, 0), true)
            }
            ViewMode::ClassicColumns => {
                self.closed_for = None;
                self.last_max_depth = 0;
                let (cols, missing, against) = self.columns(shell);
                (cols, missing, against, false)
            }
            ViewMode::FlatResults => unreachable!(),
        };

        if !missing.is_empty() && self.asked.as_ref() != Some(&(against, missing.clone())) {
            self.asked = Some((against, missing.clone()));
            if let Err(error) = shell.app.dispatch(&Invocation::with_args(
                "expand",
                &serde_json::json!({ "ids": missing, "mode": "expand", "pane": pane }),
            )) {
                tracing::debug!("swimlanes: {error:#}");
            }
        }

        let collapsed_set = self.collapsed.borrow();
        let column_locations: Vec<Location> = columns.iter().map(|c| c.location.clone()).collect();
        let all_collapsed = !column_locations.is_empty()
            && column_locations
                .iter()
                .all(|loc| collapsed_set.contains(loc));
        let drawn: Vec<DrawnColumn> = columns
            .iter()
            .map(|c| DrawnColumn {
                at: c.at,
                location: c.location.clone(),
                ids: Arc::clone(&c.ids),
                collapsed: collapsed_set.contains(&c.location),
            })
            .collect();
        drop(collapsed_set);

        self.drawn_was = Rc::clone(&self.drawn);
        let same = drawn.len() == self.drawn.len()
            && drawn.iter().zip(self.drawn.iter()).all(|(a, b)| {
                a.at == b.at
                    && a.location == b.location
                    && a.collapsed == b.collapsed
                    && Arc::ptr_eq(&a.ids, &b.ids)
            });
        if !same {
            self.drawn = drawn.into();
            self.drawn_index = Rc::default();
            let shown: HashSet<&Location> = columns.iter().map(|c| &c.location).collect();
            self.scrolls.retain(|location, _| shown.contains(location));
            self.kept.retain(|location, _| shown.contains(location));
        }
        self.order = Arc::clone(&shell.ui().list.sorted);
        for c in &columns {
            self.scrolls.entry(c.location.clone()).or_default();
            self.kept.entry(c.location.clone()).or_default();
        }
        let placed = shell.ui().list.rows.key();
        if !same || self.arriving_for != Some(placed) {
            self.arriving = arriving_columns(shell, &columns, arriving_grouped);
            self.arriving_for = Some(placed);
        }
        self.packing = self.repack(&columns, shell.prefs.swimlanes_show_paths);
        if let Some((ix, strategy)) = self.wanted.take() {
            self.scroll_card(ix, strategy);
        }
        let cards = columns
            .iter()
            .map(|c| (c.location.clone(), (self.rows_of(c), Arc::clone(&c.ids))))
            .collect();
        self.cards_was = std::mem::replace(&mut self.cards, cards);

        let collapsed_w = f32::from(self.scale.px(COLLAPSED_W));
        let widths: Vec<f32> = self
            .packing
            .stacks
            .iter()
            .map(|stack| {
                if self.drawn[stack[0]].collapsed {
                    collapsed_w
                } else {
                    metrics.column_w
                }
            })
            .collect();
        let tracks = self.packing.track.clone();
        let offsets = column_offsets(&widths);
        let mut row = div()
            .id(("swimlanes", pane.0 as usize))
            .size_full()
            .flex()
            .flex_row()
            .overflow_x_scroll()
            .track_scroll(&self.row);
        for stack in &self.packing.stacks {
            let section = |k: usize, cx: &mut Context<Shell>| {
                column::column(
                    shell,
                    self,
                    columns[k].clone(),
                    k,
                    self.drawn[k].collapsed,
                    metrics,
                    &theme,
                    cx,
                )
            };
            if stack.len() == 1 {
                row = row.child(section(stack[0], cx));
                continue;
            }
            let mut track = div()
                .flex_none()
                .flex()
                .flex_col()
                .w(gpui::px(metrics.column_w))
                .h_full();
            for (n, &k) in stack.iter().enumerate() {
                let part = div()
                    .w_full()
                    .min_h_0()
                    .when(n > 0, |d| d.border_t_1().border_color(theme.border))
                    .map(|d| {
                        if n + 1 == stack.len() {
                            d.flex_1()
                        } else {
                            d.flex_none().h(gpui::px(self.packing.heights[k]))
                        }
                    });
                track = track.child(part.child(section(k, cx)));
            }
            row = row.child(track);
        }
        let navigation = navigation::controls(shell, &self.row, &offsets, columns, &theme, cx);
        let across = {
            let (drawn, was) = (Rc::clone(&self.drawn), Rc::clone(&self.drawn_was));
            let index = Rc::clone(&self.drawn_index);
            let shown: Vec<Option<(Cards, UniformListScrollHandle, f32)>> = was
                .iter()
                .map(|col| {
                    if col.collapsed {
                        return None;
                    }
                    Some((
                        self.cards_was.get(&col.location)?.clone(),
                        self.scrolls.get(&col.location)?.clone(),
                        self.kept.get(&col.location)?.drawn_height()?,
                    ))
                })
                .collect();
            let keep = cx.processor(move |this: &mut Shell, (): (), _, _| {
                if drawn.len() != was.len()
                    || !drawn
                        .iter()
                        .zip(was.iter())
                        .all(|(a, b)| a.location == b.location)
                {
                    return Vec::new();
                }
                this.with_pane(pane, |this| {
                    let index = index.get_or_init(|| index_of_columns(&drawn));
                    let mut taken = vec![false; widths.len()];
                    let mut kept = Vec::new();
                    if let Some(cursor) = this.cursor_id() {
                        for (k, _) in index.all(cursor) {
                            if !std::mem::replace(&mut taken[tracks[k]], true) {
                                kept.push(tracks[k]);
                            }
                        }
                    }
                    for (k, col) in shown.iter().enumerate() {
                        let Some(((rows, ids), scroll, height)) = col else {
                            continue;
                        };
                        let holds_kept = |this: &Shell| {
                            !crate::views::kept_rows(
                                this,
                                (rows, ids),
                                scroll,
                                *height,
                                rows,
                                |at, _| Some(at),
                            )
                            .is_empty()
                        };
                        if !taken[tracks[k]] && holds_kept(this) {
                            taken[tracks[k]] = true;
                            kept.push(tracks[k]);
                        }
                    }
                    kept
                })
                .unwrap_or_default()
            });
            crate::elements::kept::across(
                self.row.clone(),
                self.kept_across.clone(),
                move |k| offsets.get(k).copied(),
                move |window, cx| keep((), window, cx),
            )
        };

        let bar = bar::render_bar(
            shell,
            bar::BarState {
                multi_folder,
                is_search,
                folder_grouped: mode == ViewMode::FolderGrouped,
                any_grouped: matches!(mode, ViewMode::FolderGrouped | ViewMode::PaneGrouped),
                column_locations,
                max_depth: self.last_max_depth,
                all_collapsed,
                navigation,
            },
            Rc::clone(&self.collapsed),
            self.scale,
            &theme,
            cx,
        );

        let row = row
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.activate_pane(pane, cx);
                this.drop_external(paths.paths(), window, cx);
            }))
            .on_drop(
                cx.listener(move |this, promised: &crate::gpui_compat::PromisedFiles, window, cx| {
                    this.activate_pane(pane, cx);
                    this.drop_promised_external(promised, window, cx);
                }),
            );

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(packing::measure(self.row.clone()))
                    .child(across)
                    .child(row)
                    .child(crate::elements::pan::layer(
                        &self.grab,
                        crate::elements::pan::Moves::Offset(self.row.clone()),
                        false,
                    ))
                    .child(self.gestures(shell, cx))
                    .child(wheel)
                    .child(crate::elements::scrollbar::horizontal(
                        ("swimlanes-columns-bar", pane.0 as usize),
                        self.row.clone(),
                    )),
            )
            .into_any_element()
    }

    fn scroll_to(&mut self, ix: usize) {
        if self.mode == DrawnMode::FlatGrid {
            self.flat_grid.scroll_to_item(self.flat_rows.tile_of(ix));
        } else {
            self.wanted = Some((ix, ScrollStrategy::Nearest));
        }
    }

    fn scroll_to_middle(&mut self, ix: usize) {
        if self.mode == DrawnMode::FlatGrid {
            self.flat_grid
                .scroll_to_item_middle(self.flat_rows.tile_of(ix));
        } else {
            self.wanted = Some((ix, ScrollStrategy::Center));
        }
    }

    fn nav_delta(&self, nav: Nav, shell: &Shell) -> Option<isize> {
        if self.mode == DrawnMode::FlatGrid {
            let count = shell.ui().list.sorted.len();
            if count == 0 {
                return None;
            }
            let cols = self.flat_grid.cols().max(1) as isize;
            let page = self.flat_grid.rows_visible().max(1) as isize;
            let half = (page / 2).max(1);
            let cursor = shell.cursor_index().filter(|ix| *ix < count);
            let target = match (cursor, nav) {
                (None, Nav::End) => count - 1,
                (None, _) => 0,
                (Some(c), Nav::Left) => c.saturating_sub(1),
                (Some(c), Nav::Right) => (c + 1).min(count - 1),
                (Some(c), Nav::Up) => c.saturating_add_signed(-cols),
                (Some(c), Nav::Down) => (c.saturating_add_signed(cols)).min(count - 1),
                (Some(c), Nav::PageUp) => c.saturating_add_signed(-(page * cols)),
                (Some(c), Nav::PageDown) => (c.saturating_add_signed(page * cols)).min(count - 1),
                (Some(c), Nav::HalfPageUp) => c.saturating_add_signed(-(half * cols)),
                (Some(c), Nav::HalfPageDown) => {
                    (c.saturating_add_signed(half * cols)).min(count - 1)
                }
                (Some(_), Nav::Home) => 0,
                (Some(_), Nav::End) => count - 1,
            };
            return Some(target as isize - cursor.map_or(-1, |c| c as isize));
        }

        let rows = &shell.ui().list;
        let cursor = shell.cursor_id();
        let here = cursor.and_then(|id| rows.index_of(id));
        let (k, card) = cursor.and_then(|id| self.find(id)).unwrap_or((0, None));
        let col = self.drawn.get(k)?;
        let ids = &col.ids;
        let last = ids.len().checked_sub(1);
        let row_h = self.metrics.card_h + 4.0;
        let page = self.scrolls.get(&col.location).map_or(1, |scroll| {
            let height = f32::from(scroll.0.borrow().base_handle.bounds().size.height);
            ((height / row_h) as usize).saturating_sub(1).max(1)
        });
        let along = |by: isize| {
            let to = match card {
                Some(card) => card.saturating_add_signed(by),
                None if by > 0 => 0,
                None => return None,
            };
            last.map(|last| ids[to.min(last)])
        };
        let half = (page / 2).max(1) as isize;
        let target = match nav {
            Nav::Left | Nav::Right => self.beside(k, card.unwrap_or(0), nav == Nav::Left),
            Nav::Up if card == Some(0) => self.adjacent_group(k, false).or_else(|| along(-1)),
            Nav::Down if card == last => self.adjacent_group(k, true).or_else(|| along(1)),
            _ => match nav {
                Nav::Up => along(-1),
                Nav::Down => along(1),
                Nav::PageUp => along(-(page as isize)),
                Nav::PageDown => along(page as isize),
                Nav::HalfPageUp => along(-half),
                Nav::HalfPageDown => along(half),
                Nav::Home => ids.first().copied(),
                _ => ids.last().copied(),
            }
            .or(col.at),
        }?;
        let to = rows.index_of(target)? as isize;
        Some(to - here.map_or(-1, |here| here as isize))
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests;
