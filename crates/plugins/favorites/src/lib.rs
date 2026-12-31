//! skwir plugin: favorites. Keep a persistent, centralized list of favorite
//! files and folders (`favorites:`), optionally mirrored to a regular tag via
//! `NotesStore` so favorites travel across devices and tools.

#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod reconcile;
pub mod store;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use crossbeam_channel::Receiver;
use parking_lot::{Mutex, MutexGuard};
use skwir_core::CancelToken;
use skwir_core::app::{App, PaneArg};
use skwir_core::command::{Invocation, NoArgs, Outcome, Topic};
use skwir_core::entry::{Entry, EntryId, EntryKind, keys};
use skwir_core::fs::stat::stat_path;
use skwir_core::fs::{Newest, Read, Reading, Tickets, read_paths_newest};
use skwir_core::hashing;
use skwir_core::location::{
    EmptyState, EventSink, ListingEvent, Location, LocationProvider, OpenContext, OpenLocation,
    Verb, Verbs,
};
use skwir_core::metadata::MetadataProviders;
use skwir_core::op::{Change, EntryRef};
use skwir_core::plugin::Plugin;
use skwir_core::registry::{KeyBinding, MenuItem, Place};
use skwir_core::scheduler::Priority;
use skwir_core::words;
use skwir_core::words::Words;
use skwir_core::workspace::PaneId;

use crate::reconcile::{InFlight, ReconcileReport};
use crate::store::{FavoriteItem, FavoriteRecord, FileIdentity};

pub const ID: &str = "favorites";
/// The location scheme of the virtual favorites listing.
pub const SCHEME: &str = "favorites";
/// The count favorites publishes in `App::tallies`.
pub const TALLY: &str = "favorites.items";

fn favorites_title() -> Words {
    words!(
        favorites_title = "Favorites",
        noun,
        note = "Favorites as a place: in the sidebar, its tab, its count in the footer."
    )
}

const SENT_EVERY: usize = 256;

/// Shared state for the favorites plugin.
#[derive(Default)]
struct Favorites {
    state: Mutex<State>,
    tickets: Tickets,
    in_flight: Arc<InFlight>,
}

impl Favorites {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }

    fn persist(&self, app: &App) {
        let (records, lifetime) = {
            let s = self.lock();
            (s.items.records(), s.lifetime.clone())
        };
        if let Some(lifetime) = lifetime {
            store::save_records(app, &records, &lifetime);
        }
    }

    fn restat(&self, moved: Vec<(EntryId, PathBuf)>, metadata: &MetadataProviders) {
        let _reading = Reading::begin(&self.state, |s| &mut s.newest, &self.tickets);
        let mut found: Vec<(EntryId, PathBuf, Option<Entry>, u64)> = moved
            .into_iter()
            .map(|(id, path)| {
                let ticket = self.tickets.take();
                let entry = stat_path(&path);
                (id, path, entry, ticket)
            })
            .collect();
        let mut by_dir: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        for (n, (_, path, entry, _)) in found.iter().enumerate() {
            if let (Some(_), Some(dir)) = (entry, path.parent()) {
                by_dir.entry(dir.to_path_buf()).or_default().push(n);
            }
        }
        for (dir, at) in by_dir {
            let mut entries: Vec<Entry> = at.iter().filter_map(|&n| found[n].2.take()).collect();
            metadata.fill(&dir, &mut entries);
            for (n, entry) in at.into_iter().zip(entries) {
                found[n].2 = Some(entry);
            }
        }
        let mut s = self.lock();
        let s = &mut *s;
        let (mut renamed, mut updated, mut lost) = (Vec::new(), Vec::new(), Vec::new());
        for (old, path, entry, ticket) in found {
            let Some(entry) = entry.filter(|_| s.items.at(old, &path).is_some()) else {
                continue;
            };
            let fid = FileIdentity::of_path(&path);
            if entry.id == old {
                if s.newest.applies(&old, ticket) {
                    if let Some(slot) = s.items.slot_mut(old) {
                        slot.filled |= entry.metadata.is_filled();
                        slot.item.offline = false;
                        if fid.is_some() {
                            slot.item.file_id = fid;
                        }
                    }
                    updated.push(entry);
                }
                continue;
            }
            if s.items.contains(entry.id) {
                lost.push(old);
                continue;
            }
            s.newest.applies(&entry.id, ticket);
            if let Some(slot) = s.items.rekey(old, entry.id) {
                slot.item.kind = entry.kind;
                slot.item.offline = false;
                if fid.is_some() {
                    slot.item.file_id = fid;
                }
                slot.filled = entry.metadata.is_filled();
            }
            renamed.push((old, entry));
        }
        if !renamed.is_empty() {
            s.broadcast(&ListingEvent::Renamed(renamed));
        }
        if !updated.is_empty() {
            s.broadcast(&ListingEvent::Updated(updated));
        }
        s.forget(&lost);
    }

    fn hydrate_now(
        &self,
        items: &[(EntryId, PathBuf)],
        metadata: &MetadataProviders,
        cancel: &CancelToken,
    ) -> Vec<(EntryId, PathBuf)> {
        let _reading = Reading::begin(&self.state, |s| &mut s.newest, &self.tickets);
        let asked: hashing::Map<EntryId, &Path> = items
            .iter()
            .map(|(id, path)| (*id, path.as_path()))
            .collect();
        let (mut reads, mut held, mut behind) = (Vec::new(), 0, Vec::new());
        read_paths_newest(items, metadata, cancel, &self.tickets, |read| {
            held += read.found.len() + read.gone.len() + read.unread.len();
            reads.push(read);
            if held >= SENT_EVERY {
                behind.extend(self.answer(std::mem::take(&mut reads), &asked, cancel));
                held = 0;
            }
        });
        behind.extend(self.answer(reads, &asked, cancel));
        behind
    }

    /// Apply hydration results. Unlike Shelf, missing entries on unmounted
    /// external volumes are preserved as offline/unreadable rather than purged.
    fn answer(
        &self,
        reads: Vec<Read>,
        asked: &hashing::Map<EntryId, &Path>,
        cancel: &CancelToken,
    ) -> Vec<(EntryId, PathBuf)> {
        let mut s = self.lock();
        if cancel.is_cancelled() {
            return Vec::new();
        }
        let s = &mut *s;
        let mut behind = Vec::new();
        let mut stands = |s: &mut State, id: EntryId, ticket: u64| {
            let Some(&path) = asked.get(&id) else {
                return false;
            };
            let Some(filled) = s.items.at(id, path).map(|slot| slot.filled) else {
                return false;
            };
            if s.newest.applies(&id, ticket) {
                return true;
            }
            if !filled {
                behind.push((id, path.to_path_buf()));
            }
            false
        };
        let (mut updated, mut unread) = (Vec::new(), Vec::new());
        for read in reads {
            for (e, ticket) in read.found {
                if stands(s, e.id, ticket) {
                    if let Some(slot) = s.items.slot_mut(e.id) {
                        slot.filled |= e.metadata.is_filled();
                        slot.item.offline = false;
                        slot.item.kind = e.kind;
                    }
                    updated.push(e);
                }
            }
            for (id, ticket) in read.gone {
                if stands(s, id, ticket) {
                    if let Some(slot) = s.items.slot_mut(id) {
                        slot.item.offline = store::is_unmounted_volume(&slot.item.path);
                    }
                    // Never auto-purge persisted favorites during hydration;
                    // mark unreadable so the UI keeps the entry visible.
                    unread.push(id);
                }
            }
            for (id, ticket) in read.unread {
                if stands(s, id, ticket) {
                    unread.push(id);
                }
            }
        }
        if !updated.is_empty() {
            s.broadcast(&ListingEvent::Updated(updated));
        }
        if !unread.is_empty() {
            s.broadcast(&ListingEvent::Unreadable(unread));
        }
        behind
    }
}

struct Slot {
    item: FavoriteItem,
    filled: bool,
}

#[derive(Default)]
struct Items {
    by_order: BTreeMap<u64, Slot>,
    by_id: hashing::Map<EntryId, u64>,
    by_path: HashMap<PathBuf, u64>,
    next: u64,
}

impl Items {
    fn iter(&self) -> impl Iterator<Item = &FavoriteItem> {
        self.by_order.values().map(|slot| &slot.item)
    }

    fn slots_mut(&mut self) -> impl Iterator<Item = &mut Slot> {
        self.by_order.values_mut()
    }

    fn len(&self) -> usize {
        self.by_order.len()
    }

    fn to_vec(&self) -> Vec<FavoriteItem> {
        self.iter().cloned().collect()
    }

    fn records(&self) -> Vec<FavoriteRecord> {
        self.iter().map(FavoriteItem::to_record).collect()
    }

    fn contains(&self, id: EntryId) -> bool {
        self.by_id.contains_key(&id)
    }

    fn contains_path(&self, path: &Path) -> bool {
        let key = skwir_core::os_path::as_compared(path);
        self.by_path.contains_key(key.as_ref())
    }

    fn id_of_path(&self, path: &Path) -> Option<EntryId> {
        let key = skwir_core::os_path::as_compared(path);
        let place = self.by_path.get(key.as_ref())?;
        Some(self.by_order.get(place)?.item.id)
    }

    fn get(&self, id: EntryId) -> Option<&FavoriteItem> {
        Some(&self.by_order.get(self.by_id.get(&id)?)?.item)
    }

    fn slot_mut(&mut self, id: EntryId) -> Option<&mut Slot> {
        self.by_order.get_mut(self.by_id.get(&id)?)
    }

    fn at(&self, id: EntryId, path: &Path) -> Option<&Slot> {
        self.by_order
            .get(self.by_id.get(&id)?)
            .filter(|slot| slot.item.path == path)
    }

    fn push(&mut self, item: FavoriteItem, filled: bool) -> bool {
        let key = skwir_core::os_path::as_compared(&item.path).into_owned();
        if self.by_id.contains_key(&item.id) || self.by_path.contains_key(&key) {
            return false;
        }
        let place = self.next;
        self.next += 1;
        self.by_id.insert(item.id, place);
        self.by_path.insert(key, place);
        self.by_order.insert(place, Slot { item, filled });
        true
    }

    fn remove(&mut self, id: EntryId) -> Option<FavoriteItem> {
        let place = self.by_id.remove(&id)?;
        let slot = self.by_order.remove(&place)?;
        let key = skwir_core::os_path::as_compared(&slot.item.path);
        self.by_path.remove(key.as_ref());
        Some(slot.item)
    }

    fn rekey(&mut self, old: EntryId, id: EntryId) -> Option<&mut Slot> {
        let place = self.by_id.remove(&old)?;
        self.by_id.insert(id, place);
        let slot = self.by_order.get_mut(&place)?;
        slot.item.id = id;
        Some(slot)
    }

    fn rebuild_path_index(&mut self) {
        self.by_path.clear();
        for (&place, slot) in &self.by_order {
            let key = skwir_core::os_path::as_compared(&slot.item.path).into_owned();
            self.by_path.insert(key, place);
        }
    }

    fn clear(&mut self) {
        self.by_order.clear();
        self.by_id.clear();
        self.by_path.clear();
    }
}

#[derive(Default)]
struct State {
    items: Items,
    sinks: Vec<EventSink>,
    app: Weak<App>,
    lifetime: Option<CancelToken>,
    newest: Newest<EntryId>,
}

impl State {
    fn changed(&mut self, ids: impl IntoIterator<Item = EntryId>, tickets: &Tickets) {
        if self.newest.is_idle() {
            return;
        }
        let floor = self.newest.begin(tickets);
        let ticket = tickets.take();
        for id in ids {
            self.newest.applies(&id, ticket);
        }
        self.newest.read_ended(floor);
    }

    fn broadcast(&mut self, event: &ListingEvent) {
        self.sinks.retain(|s| s.send(event.clone()));
    }

    fn publish_count(&self) {
        if let Some(app) = self.app.upgrade() {
            app.tallies.set(
                ID,
                TALLY,
                skwir_core::tally::Tally {
                    label: favorites_title(),
                    count: self.items.len() as u64,
                    open: Some(Invocation::new("favorites.open")),
                },
            );
            app.wake();
        }
    }

    fn forget(&mut self, ids: &[EntryId]) -> Vec<PathBuf> {
        let mut removed_ids = Vec::new();
        let mut removed_paths = Vec::new();
        for &id in ids {
            if let Some(item) = self.items.remove(id) {
                removed_ids.push(id);
                removed_paths.push(item.path);
            }
        }
        if !removed_ids.is_empty() {
            self.broadcast(&ListingEvent::Removed(removed_ids));
            self.publish_count();
        }
        removed_paths
    }
}

/// The favorites plugin.
#[derive(Default)]
pub struct FavoritesPlugin {
    state: Arc<Favorites>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct TargetArgs {
    #[serde(default)]
    pane: Option<PaneId>,
    /// Entries to act on by id; the pane's selection when omitted.
    #[serde(default)]
    ids: Vec<EntryId>,
    /// Files to act on by path (dropped, pasted, or passed by scripts/agents).
    #[serde(default)]
    entries: Vec<skwir_core::op::EntryArg>,
}

impl FavoritesPlugin {
    /// Current favorite items, in insertion order.
    pub fn items(&self) -> Vec<FavoriteItem> {
        self.state.lock().items.to_vec()
    }

    /// Add `new` items to the centralized list, returning the newly added paths.
    fn add_internal(state: &Favorites, new: Vec<(FavoriteItem, Option<Entry>)>) -> Vec<PathBuf> {
        let mut s = state.lock();
        let mut added_entries = Vec::new();
        let mut added_paths = Vec::new();
        for (item, entry) in new {
            if s.items.contains_path(&item.path) {
                continue;
            }
            let path = item.path.clone();
            let entry = entry.unwrap_or_else(|| item.entry());
            if s.items.push(item, entry.metadata.is_filled()) {
                added_entries.push(entry);
                added_paths.push(path);
            }
        }
        if !added_entries.is_empty() {
            s.changed(added_entries.iter().map(|e| e.id), &state.tickets);
            s.broadcast(&ListingEvent::Added(added_entries));
            s.publish_count();
        }
        added_paths
    }

    fn remove_internal(state: &Favorites, ids: &[EntryId]) -> Vec<PathBuf> {
        state.lock().forget(ids)
    }
}

/// Follow file operations (move/rename/trash/delete) and external tag edits
/// (`Change::Metadata` on `keys::TAGS`).
fn observe_changes(state: &Arc<Favorites>, changes: &[Change], app: &App) {
    let mut s = state.lock();
    let mut gone = Vec::new();
    let mut renamed = Vec::new();
    let mut moved = Vec::new();
    let follow = skwir_core::op::Follow::new(changes);
    let mut path_changed = false;
    for slot in s.items.slots_mut() {
        let item = &mut slot.item;
        let Some(path) = follow.through(&item.path).at else {
            gone.push(item.id);
            continue;
        };
        if path != item.path {
            path_changed = true;
            if let Some(name) = path.file_name().filter(|n| *n != item.name) {
                item.name = name.to_owned();
                renamed.push(item.entry());
                slot.filled = false;
            }
            slot.item.path.clone_from(&path);
            moved.push((slot.item.id, path));
        }
    }
    if path_changed {
        s.items.rebuild_path_index();
    }
    s.changed(moved.iter().map(|(id, _)| *id), &state.tickets);
    let removed_paths = s.forget(&gone);
    if !renamed.is_empty() {
        s.broadcast(&ListingEvent::Added(renamed));
    }
    let lifetime = s.lifetime.clone();
    drop(s);

    if path_changed || !removed_paths.is_empty() {
        state.persist(app);
    }

    // Restat moved items to update EntryId/metadata.
    if !moved.is_empty() {
        let (state_cl, metadata) = (Arc::clone(state), Arc::clone(&app.metadata));
        let (scheduler, life) = (app.scheduler.clone(), app.lifetime().child());
        app.scheduler.split_reading(
            moved,
            |(_, path)| (path.as_path(), None),
            life.child(),
            move |lane, moved| {
                let (state_cl, metadata) = (Arc::clone(&state_cl), Arc::clone(&metadata));
                scheduler.spawn_in(
                    lane,
                    Priority::Normal,
                    "favorites.follow",
                    life.child(),
                    move || {
                        state_cl.restat(moved, &metadata);
                    },
                );
            },
        );
    }

    // Bidirectional mirror-tag sync: react to external `keys::TAGS` edits.
    let Some(tag) = store::active_mirror_tag(app) else {
        return;
    };
    let mut tag_paths: Vec<PathBuf> = Vec::new();
    let mut seen = HashSet::new();
    for change in changes {
        if let Change::Metadata { path, field, .. } = change
            && field == keys::TAGS
            && !state.in_flight.contains(path)
        {
            let resolved = follow.through(path).at.unwrap_or_else(|| path.clone());
            let key = skwir_core::os_path::as_compared(&resolved).into_owned();
            if seen.insert(key) {
                tag_paths.push(resolved);
            }
        }
    }
    if tag_paths.is_empty() {
        return;
    }
    let sync = {
        let state_cl = Arc::clone(state);
        let weak = app.weak();
        move || {
            let Some(app) = weak.upgrade() else { return };
            sync_from_tag_changes(&state_cl, &app, &tag_paths, &tag);
        }
    };
    if skwir_core::scheduler::on_window_thread() {
        if let Some(life) = lifetime {
            app.scheduler.spawn(
                Priority::Background,
                "favorites.tag_sync",
                life.child(),
                sync,
            );
        }
    } else {
        sync();
    }
}

fn sync_from_tag_changes(state: &Arc<Favorites>, app: &App, paths: &[PathBuf], tag: &str) {
    let mut to_add = Vec::new();
    let mut to_remove = Vec::new();
    for path in paths {
        if !reconcile::is_mirror_writable(path) {
            continue;
        }
        let has = reconcile::file_has_tag(app, path, tag);
        let existing_id = state.lock().items.id_of_path(path);
        match (has, existing_id) {
            (true, None) => {
                let record = FavoriteRecord {
                    path: path.clone(),
                    added_at: store::now_unix_secs(),
                    file_id: FileIdentity::of_path(path),
                };
                to_add.push((FavoriteItem::from_record(record), None));
            }
            (false, Some(id)) => {
                to_remove.push(id);
            }
            _ => {}
        }
    }
    let added = if to_add.is_empty() {
        Vec::new()
    } else {
        FavoritesPlugin::add_internal(state, to_add)
    };
    let removed = if to_remove.is_empty() {
        Vec::new()
    } else {
        FavoritesPlugin::remove_internal(state, &to_remove)
    };
    if !added.is_empty() || !removed.is_empty() {
        state.persist(app);
    }
}

fn resolve_targets(
    app: &App,
    a: &TargetArgs,
) -> anyhow::Result<Vec<(FavoriteItem, Option<Entry>)>> {
    if !a.entries.is_empty() {
        let refs = skwir_core::op::EntryArg::refs(a.entries.clone())?;
        return Ok(refs.iter().map(item_from_ref).collect());
    }
    let pane = app.pane_or_active(a.pane);
    let ws = app.workspace.read();
    let p = ws
        .pane(pane)
        .ok_or_else(|| anyhow::Error::from(words!(favorites_no_such_pane = "no such pane")))?;
    anyhow::ensure!(
        p.open.is_some(),
        words!(favorites_pane_not_open = "pane has no open location")
    );
    let chosen: Vec<EntryId> = if a.ids.is_empty() {
        skwir_core::app::chosen(p).iter().collect()
    } else {
        a.ids.clone()
    };
    if chosen.is_empty() {
        return Err(skwir_core::command::NothingSelected.into());
    }
    let now = store::now_unix_secs();
    Ok(chosen
        .into_iter()
        .filter_map(|id| {
            let path = p.path_of(id)?;
            let entry = p.entry(id).cloned();
            let name = entry.as_ref().map_or_else(
                || store::display_name(&path),
                |e| e.name.as_os_str().to_owned(),
            );
            let kind = entry.as_ref().map_or(EntryKind::Unknown, |e| e.kind);
            let file_id = FileIdentity::of_path(&path);
            Some((
                FavoriteItem {
                    id,
                    path,
                    name,
                    added_at: now,
                    file_id,
                    offline: false,
                    kind,
                },
                entry,
            ))
        })
        .collect())
}

fn item_from_ref(entry: &EntryRef) -> (FavoriteItem, Option<Entry>) {
    let record = FavoriteRecord {
        path: entry.path.clone(),
        added_at: store::now_unix_secs(),
        file_id: FileIdentity::of_path(&entry.path),
    };
    (FavoriteItem::from_record(record), None)
}

fn reconcile_all(state: &Arc<Favorites>, app: &App) -> ReconcileReport {
    let mut report = ReconcileReport::default();
    let snapshot: Vec<(EntryId, PathBuf)> = {
        let s = state.lock();
        s.items
            .iter()
            .map(|item| (item.id, item.path.clone()))
            .collect()
    };
    let mut repair_paths = Vec::new();
    let mirror = store::active_mirror_tag(app);
    for (id, path) in snapshot {
        if path.exists() {
            report.online += 1;
            let fid = FileIdentity::of_path(&path);
            let stat = stat_path(&path);
            {
                let mut s = state.lock();
                if let Some(slot) = s.items.slot_mut(id) {
                    slot.item.offline = false;
                    if let Some(entry) = stat {
                        slot.item.kind = entry.kind;
                    }
                    if fid.is_some() {
                        slot.item.file_id = fid;
                    }
                }
            }
            if let Some(ref tag) = mirror
                && reconcile::is_mirror_writable(&path)
                && !reconcile::file_has_tag(app, &path, tag)
            {
                repair_paths.push(path);
            }
        } else if store::is_unmounted_volume(&path) {
            report.offline += 1;
            let mut s = state.lock();
            if let Some(slot) = s.items.slot_mut(id) {
                slot.item.offline = true;
            }
        } else {
            report.missing += 1;
        }
    }
    if let Some(tag) = mirror
        && !repair_paths.is_empty()
    {
        report.repaired_tags = reconcile::execute_mirror_tag_blocking(
            app,
            &repair_paths,
            &tag,
            true,
            &state.in_flight,
        );
    }
    state.persist(app);
    report
}

// ------------------------------------------------------------------ location

struct FavoritesLocation {
    location: Location,
    rx: Receiver<ListingEvent>,
    ctx: OpenContext,
    state: Arc<Favorites>,
    sink: EventSink,
}

impl FavoritesLocation {
    fn list(&self) {
        let s = self.state.lock();
        let entries: Vec<Entry> = s.items.iter().map(FavoriteItem::entry).collect();
        if !entries.is_empty() {
            self.sink.send(ListingEvent::Added(entries));
        }
        self.sink.send(ListingEvent::Complete);
    }
}

impl OpenLocation for FavoritesLocation {
    fn location(&self) -> &Location {
        &self.location
    }

    fn events(&self) -> &Receiver<ListingEvent> {
        &self.rx
    }

    fn hydrate(&self, ids: &[EntryId], priority: Priority) {
        let items: Vec<(EntryId, PathBuf)> = {
            let s = self.state.lock();
            ids.iter()
                .filter_map(|id| Some((*id, s.items.get(*id)?.path.clone())))
                .collect()
        };
        if items.is_empty() {
            return;
        }
        let (scheduler, metadata) = (self.ctx.scheduler.clone(), Arc::clone(&self.ctx.metadata));
        let (state, lifetime) = (Arc::clone(&self.state), self.ctx.cancel.clone());
        self.ctx.scheduler.split_reading(
            items,
            |(_, path)| (path.as_path(), None),
            lifetime.child(),
            move |lane, items| {
                for items in items.chunks(skwir_core::fs::HYDRATE_JOB) {
                    let items = items.to_vec();
                    let metadata = Arc::clone(&metadata);
                    let state = Arc::clone(&state);
                    let cancel = lifetime.child();
                    scheduler.spawn_in(
                        lane,
                        priority,
                        "favorites.stat",
                        cancel.clone(),
                        move || {
                            let mut items = items;
                            while !items.is_empty() && !cancel.is_cancelled() {
                                items = state.hydrate_now(&items, &metadata, &cancel);
                            }
                        },
                    );
                }
            },
        );
    }

    fn path_of(&self, id: EntryId) -> Option<PathBuf> {
        let s = self.state.lock();
        s.items.get(id).map(|i| i.path.clone())
    }

    fn refresh(&self) {
        self.list();
    }

    fn close(&self) {
        self.ctx.cancel.cancel();
    }
}

struct FavoritesProvider {
    state: Arc<Favorites>,
}

impl LocationProvider for FavoritesProvider {
    fn scheme(&self) -> &str {
        SCHEME
    }

    fn title(&self, _location: &Location) -> Option<Words> {
        Some(favorites_title())
    }

    fn icon(&self, _location: &Location) -> Option<&'static str> {
        Some("star")
    }

    fn empty_state(&self, _location: &Location) -> Option<EmptyState> {
        Some(EmptyState::new(
            words!(favorites_empty = "No favorites yet"),
            words!(
                favorites_empty_detail =
                    "Star files or folders with Toggle Favorite to keep them here across sessions.",
                note = "Under \"No favorites yet\", in the empty favorites view. Toggle Favorite is a menu item's words."
            ),
        ))
    }

    /// Favorites holds pointers to files kept where they are: Delete removes
    /// them from Favorites without touching the files on disk, and dropped or
    /// pasted files are added to Favorites.
    fn verbs(&self, _location: &Location) -> Verbs {
        Verbs {
            drop: Some(Invocation::new("favorites.add")),
            remove: Some(Verb::new(
                words!(
                    favorites_remove_verb = "Remove from Favorites",
                    note = "What Delete does in Favorites, as its menu item says it."
                ),
                Invocation::new("favorites.remove"),
            )),
            ..Verbs::default()
        }
    }

    fn open(&self, location: &Location, ctx: OpenContext) -> anyhow::Result<Arc<dyn OpenLocation>> {
        let (sink, rx) = ctx.channel();
        self.state.lock().sinks.push(sink.clone());
        let loc = Arc::new(FavoritesLocation {
            location: location.clone(),
            rx,
            ctx,
            state: Arc::clone(&self.state),
            sink,
        });
        loc.list();
        Ok(loc)
    }
}

// ------------------------------------------------------------------ plugin

const BINDINGS: &[(&str, &str, Option<&str>)] = &[(
    "ctrl-shift-d",
    "favorites.toggle",
    Some("pane selection !place"),
)];

impl Plugin for FavoritesPlugin {
    fn id(&self) -> &'static str {
        ID
    }

    fn title(&self) -> Words {
        words!(favorites_plugin_title = "Favorites")
    }

    fn description(&self) -> Words {
        words!(
            favorites_plugin_description = "Keep a persistent list of favorite files and folders, optionally mirrored to a tag"
        )
    }

    fn group(&self) -> Option<skwir_core::plugin::Group> {
        Some(skwir_core::plugin::Group::Tools)
    }

    fn capabilities(&self) -> skwir_core::permissions::Capabilities {
        use skwir_core::permissions::Capability;
        skwir_core::permissions::Capabilities::of(&[Capability::Read, Capability::Write])
    }

    #[allow(
        clippy::too_many_lines,
        reason = "single plugin registration function, read top to bottom"
    )]
    fn register(&self, app: &App) {
        store::declare_settings(app);
        let lifetime = app.lifetime().child();
        {
            let mut s = self.state.lock();
            if let Some(prev) = s.lifetime.replace(lifetime.clone()) {
                prev.cancel();
            }
            s.items.clear();
            for record in store::load_records(app) {
                let item = FavoriteItem::from_record(record);
                s.items.push(item, false);
            }
            s.app = app.weak();
            s.publish_count();
        }

        let st = Arc::clone(&self.state);
        let weak = app.weak();
        app.executor.observe(
            ID,
            Arc::new(move |changes| {
                if let Some(app) = weak.upgrade() {
                    observe_changes(&st, changes, &app);
                }
            }),
        );

        app.register_provider(
            ID,
            Arc::new(FavoritesProvider {
                state: Arc::clone(&self.state),
            }),
        );

        let st = Arc::clone(&self.state);
        let life = lifetime.clone();
        app.commands
            .register::<TargetArgs, _>(
                ID,
                Topic::Files,
                "favorites.add",
                words!(favorites_add = "Add to favorites"),
                words!(
                    favorites_add_description =
                        "Add the selection (or the given entries) to favorites"
                ),
                move |a, app| {
                    let targets = resolve_targets(app, &a)?;
                    let added = FavoritesPlugin::add_internal(&st, targets);
                    if !added.is_empty() {
                        st.persist(app);
                        reconcile::apply_mirror_tag(app, added.clone(), true, &st.in_flight, &life);
                    }
                    Ok(Outcome::Value(serde_json::json!({ "added": added.len() })))
                },
            )
            .in_dialogs();

        let st = Arc::clone(&self.state);
        let life = lifetime.clone();
        app.commands
            .register::<TargetArgs, _>(
                ID,
                Topic::Files,
                "favorites.remove",
                words!(favorites_remove = "Remove from favorites"),
                words!(
                    favorites_remove_description =
                        "Remove entries from favorites without deleting the files on disk"
                ),
                move |a, app| {
                    let ids: Vec<EntryId> = if !a.entries.is_empty() {
                        let refs = skwir_core::op::EntryArg::refs(a.entries)?;
                        let s = st.lock();
                        refs.iter()
                            .filter_map(|r| s.items.id_of_path(&r.path))
                            .collect()
                    } else if !a.ids.is_empty() {
                        a.ids
                    } else {
                        let pane = app.pane_or_active(a.pane);
                        let ws = app.workspace.read();
                        let p = ws.pane(pane).ok_or_else(|| {
                            anyhow::Error::from(words!(favorites_no_such_pane = "no such pane"))
                        })?;
                        let chosen = skwir_core::app::chosen(p);
                        let s = st.lock();
                        chosen
                            .iter()
                            .filter_map(|id| {
                                if s.items.contains(id) {
                                    Some(id)
                                } else {
                                    p.path_of(id).and_then(|path| s.items.id_of_path(&path))
                                }
                            })
                            .collect()
                    };
                    let removed = FavoritesPlugin::remove_internal(&st, &ids);
                    if !removed.is_empty() {
                        st.persist(app);
                        reconcile::apply_mirror_tag(
                            app,
                            removed.clone(),
                            false,
                            &st.in_flight,
                            &life,
                        );
                    }
                    Ok(Outcome::Value(
                        serde_json::json!({ "removed": removed.len() }),
                    ))
                },
            )
            .in_dialogs();

        let st = Arc::clone(&self.state);
        let life = lifetime.clone();
        app.commands
            .register::<TargetArgs, _>(
                ID,
                Topic::Files,
                "favorites.toggle",
                words!(favorites_toggle = "Toggle favorite"),
                words!(
                    favorites_toggle_description =
                        "Favorite the selection (or the given entries), or unfavorite them when all are already favorited"
                ),
                move |a, app| {
                    let targets = resolve_targets(app, &a)?;
                    let all_favorited = {
                        let s = st.lock();
                        targets
                            .iter()
                            .all(|(item, _)| s.items.contains_path(&item.path))
                    };
                    if all_favorited {
                        let ids: Vec<EntryId> = {
                            let s = st.lock();
                            targets
                                .iter()
                                .filter_map(|(item, _)| s.items.id_of_path(&item.path))
                                .collect()
                        };
                        let removed = FavoritesPlugin::remove_internal(&st, &ids);
                        if !removed.is_empty() {
                            st.persist(app);
                            reconcile::apply_mirror_tag(
                                app,
                                removed.clone(),
                                false,
                                &st.in_flight,
                                &life,
                            );
                        }
                        Ok(Outcome::Value(serde_json::json!({
                            "added": 0,
                            "removed": removed.len(),
                            "favorited": false
                        })))
                    } else {
                        let added = FavoritesPlugin::add_internal(&st, targets);
                        if !added.is_empty() {
                            st.persist(app);
                            reconcile::apply_mirror_tag(
                                app,
                                added.clone(),
                                true,
                                &st.in_flight,
                                &life,
                            );
                        }
                        Ok(Outcome::Value(serde_json::json!({
                            "added": added.len(),
                            "removed": 0,
                            "favorited": true
                        })))
                    }
                },
            )
            .in_dialogs();

        app.commands
            .register::<PaneArg, _>(
                ID,
                Topic::Files,
                "favorites.open",
                words!(favorites_open = "Open favorites"),
                words!(favorites_open_description = "Show favorites in the pane"),
                |a, app| {
                    app.navigate(app.pane_or_active(a.pane), &Location::parse("favorites:"))?;
                    Ok(Outcome::Done)
                },
            )
            .in_dialogs()
            .shows();

        let st = Arc::clone(&self.state);
        app.commands
            .register::<NoArgs, _>(
                ID,
                Topic::Files,
                "favorites.list",
                words!(favorites_list = "List favorites"),
                words!(favorites_list_description = "Return the favorited entries"),
                move |_, _| {
                    let items = st.lock().items.to_vec();
                    Ok(Outcome::Value(serde_json::to_value(items)?))
                },
            )
            .data();

        let st = Arc::clone(&self.state);
        app.commands
            .register::<NoArgs, _>(
                ID,
                Topic::Files,
                "favorites.reconcile",
                words!(favorites_reconcile = "Reconcile favorites"),
                words!(
                    favorites_reconcile_description =
                        "Check favorite paths, preserve unmounted external volumes as offline, and repair missing mirror tags"
                ),
                move |_, app| {
                    let report = reconcile_all(&st, app);
                    Ok(Outcome::Value(serde_json::to_value(report)?))
                },
            )
            .data();

        app.registry.places.add(
            ID,
            Place::new(
                skwir_core::registry::groups::PLACES.id,
                favorites_title(),
                "star",
                Location::parse("favorites:"),
            ),
        );
        for (keys, command, when) in BINDINGS {
            app.registry.keymap.add(
                ID,
                KeyBinding {
                    keys: (*keys).into(),
                    command: Invocation::new(*command),
                    when: when.map(str::to_owned),
                },
            );
        }
        app.registry.menus.add(
            ID,
            MenuItem::new(
                "context",
                words!(favorites_toggle_menu = "Toggle Favorite"),
                "star",
                135,
                Invocation::new("favorites.toggle"),
            )
            .when("selection !place"),
        );
    }

    fn on_disable(&self, _app: &App) {
        let mut s = self.state.lock();
        if let Some(lifetime) = s.lifetime.take() {
            lifetime.cancel();
        }
        s.items.clear();
        s.sinks.clear();
        s.app = Weak::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::app::AppConfig;
    use skwir_core::metadata::Listed;
    use skwir_core::notes::raw::RawKey;
    use skwir_core::notes::{Holds, Kept, Notes, NotesStore, Probe, Tag, Write, Wrote};
    use skwir_core::op::Plan;
    use std::time::Duration;

    /// In-memory `NotesStore` for cross-platform mirror-tag tests (works on
    /// macOS, Linux, and Windows/Wine without requiring OS xattrs).
    #[derive(Default)]
    struct MemoryNotesStore {
        map: Mutex<HashMap<PathBuf, Vec<String>>>,
        read_only: Mutex<HashSet<PathBuf>>,
    }

    impl MemoryNotesStore {
        fn tags(&self, path: &Path) -> Vec<String> {
            self.map.lock().get(path).cloned().unwrap_or_default()
        }

        fn set_read_only(&self, path: PathBuf) {
            self.read_only.lock().insert(path);
        }
    }

    impl NotesStore for MemoryNotesStore {
        fn id(&self) -> &'static str {
            "test-mem"
        }

        fn title(&self) -> Words {
            Words::as_written("Memory")
        }

        fn kept(&self) -> Kept {
            Kept::Beside
        }

        fn holds(&self) -> Holds {
            Holds {
                tags: true,
                ..Holds::default()
            }
        }

        fn default_write(&self) -> Write {
            Write::Create
        }

        fn read(
            &self,
            _dir: &Path,
            files: &[Probe<'_>],
            _listed: Option<&Listed<'_>>,
        ) -> Vec<Option<Notes>> {
            let map = self.map.lock();
            files
                .iter()
                .map(|probe| {
                    let tags = map.get(probe.path)?;
                    if tags.is_empty() {
                        return None;
                    }
                    Some(Notes {
                        tags: tags.iter().map(Tag::named).collect(),
                        ..Notes::default()
                    })
                })
                .collect()
        }

        fn keys(&self, _file: &Probe<'_>, _create: bool) -> Vec<RawKey> {
            Vec::new()
        }

        fn write(&self, file: &Probe<'_>, notes: &Notes, _create: bool) -> std::io::Result<Wrote> {
            if self.read_only.lock().contains(file.path) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "read-only filesystem",
                ));
            }
            let names = notes.tag_names();
            let mut map = self.map.lock();
            if names.is_empty() {
                map.remove(file.path);
            } else {
                map.insert(file.path.to_path_buf(), names);
            }
            Ok(Wrote::Written)
        }
    }

    fn home_tempdir() -> tempfile::TempDir {
        let base = dirs::home_dir().unwrap().join(".cache").join("skwir-tests");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new()
            .prefix("favorites-")
            .tempdir_in(base)
            .unwrap()
    }

    fn value(o: Outcome) -> serde_json::Value {
        match o {
            Outcome::Value(v) => v,
            other => panic!("expected value, got {other:?}"),
        }
    }

    fn make_app(state_dir: &Path, store: Option<Arc<MemoryNotesStore>>) -> Arc<App> {
        let mut cfg = AppConfig::ephemeral(state_dir);
        cfg.settings_path = Some(state_dir.join("settings.toml"));
        cfg.data_path = Some(state_dir.join("data.toml"));
        let app = App::new(cfg).unwrap();
        if let Some(store) = store {
            app.register_notes_store("test", store);
        }
        app.plugins.add(Arc::new(FavoritesPlugin::default()), &app);
        app
    }

    #[test]
    fn persists_across_restart_and_deduplicates() {
        let tmp = home_tempdir();
        let state = tmp.path().join("state");
        let dir = tmp.path().join("files");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("l'été.txt");
        let b = dir.join("it's b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let app1 = make_app(&state, None);
        let entries = serde_json::json!([
            EntryRef::from_path(&a).unwrap(),
            EntryRef::from_path(&b).unwrap(),
        ]);
        let added = value(
            app1.dispatch(&Invocation::with_args(
                "favorites.add",
                &serde_json::json!({ "entries": entries }),
            ))
            .unwrap(),
        );
        assert_eq!(added["added"], 2);
        // Adding again is deduplicated.
        let again = value(
            app1.dispatch(&Invocation::with_args(
                "favorites.add",
                &serde_json::json!({ "entries": entries }),
            ))
            .unwrap(),
        );
        assert_eq!(again["added"], 0);
        assert_eq!(app1.tallies.get(TALLY), Some(2));
        drop(app1);

        // Fresh App instance loads persisted favorites from data.toml.
        let app2 = make_app(&state, None);
        let list = value(app2.dispatch(&Invocation::new("favorites.list")).unwrap());
        let names: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["l'été.txt", "it's b.txt"]);
        assert_eq!(app2.tallies.get(TALLY), Some(2));
    }

    #[test]
    fn mirror_tag_add_remove_and_disable() {
        let tmp = home_tempdir();
        let state = tmp.path().join("state");
        let dir = tmp.path().join("files");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        std::fs::write(&a, b"a").unwrap();

        let notes = Arc::new(MemoryNotesStore::default());
        let app = make_app(&state, Some(Arc::clone(&notes)));
        let entries = serde_json::json!([EntryRef::from_path(&a).unwrap()]);

        // Toggle on -> adds favorite and mirrors default "favorite" tag.
        let on = value(
            app.dispatch(&Invocation::with_args(
                "favorites.toggle",
                &serde_json::json!({ "entries": entries }),
            ))
            .unwrap(),
        );
        assert_eq!(on["favorited"], true);
        assert_eq!(notes.tags(&a), ["favorite"]);

        // Toggle off -> removes favorite and removes mirrored tag.
        let off = value(
            app.dispatch(&Invocation::with_args(
                "favorites.toggle",
                &serde_json::json!({ "entries": entries }),
            ))
            .unwrap(),
        );
        assert_eq!(off["favorited"], false);
        assert!(notes.tags(&a).is_empty());

        // Disable mirror tag -> favoriting does not write tags.
        app.settings
            .set(store::MIRROR_TAG_ENABLED, toml::Value::Boolean(false));
        app.dispatch(&Invocation::with_args(
            "favorites.add",
            &serde_json::json!({ "entries": entries }),
        ))
        .unwrap();
        assert!(notes.tags(&a).is_empty());
        assert_eq!(app.tallies.get(TALLY), Some(1));
    }

    #[test]
    fn read_only_and_archive_member_degrade_silently() {
        let tmp = home_tempdir();
        let state = tmp.path().join("state");
        let dir = tmp.path().join("files");
        std::fs::create_dir_all(&dir).unwrap();
        let ro = dir.join("readonly.txt");
        let archive = dir.join("bundle.zip");
        std::fs::write(&ro, b"ro").unwrap();
        std::fs::write(&archive, b"PK\x03\x04").unwrap();
        let member = archive.join("inside.jpg");

        let notes = Arc::new(MemoryNotesStore::default());
        notes.set_read_only(ro.clone());
        let app = make_app(&state, Some(Arc::clone(&notes)));

        let ro_res = value(
            app.dispatch(&Invocation::with_args(
                "favorites.add",
                &serde_json::json!({ "entries": [EntryRef::from_path(&ro).unwrap()] }),
            ))
            .unwrap(),
        );
        assert_eq!(ro_res["added"], 1);
        assert!(notes.tags(&ro).is_empty());

        assert!(reconcile::is_archive_member(&member));
        assert!(!reconcile::is_mirror_writable(&member));
        let mem_ref = EntryRef::new(skwir_core::FileId::new(0, 99), member.clone());
        let member_outcome = value(
            app.dispatch(&Invocation::with_args(
                "favorites.add",
                &serde_json::json!({ "entries": [mem_ref] }),
            ))
            .unwrap(),
        );
        assert_eq!(member_outcome["added"], 1);
        assert!(notes.tags(&member).is_empty());
    }

    #[test]
    fn follows_rename_and_bidirectional_tag_sync_without_loop() {
        let tmp = home_tempdir();
        let state = tmp.path().join("state");
        let dir = tmp.path().join("files");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let notes = Arc::new(MemoryNotesStore::default());
        let app = make_app(&state, Some(Arc::clone(&notes)));

        // External tag edit adding "favorite" to b.txt automatically adds it to favorites.
        let mut plan = Plan::new(Words::as_written("add favorite tag"));
        plan.push(
            app.notes
                .edit(EntryRef::from_path(&b).unwrap())
                .change_tags(skwir_core::notes::TagChange {
                    add: vec!["favorite".into()],
                    ..Default::default()
                }),
        );
        let rep = app.executor.execute_blocking(&plan, app.lifetime());
        assert!(rep.error.is_none());
        assert_eq!(app.tallies.get(TALLY), Some(1));

        // Rename b.txt -> renamed.txt; favorites follows the new path.
        let mut rename_plan = Plan::new(Words::as_written("rename"));
        rename_plan.push(skwir_core::op::Rename {
            entry: EntryRef::from_path(&b).unwrap(),
            new_name: "renamed.txt".into(),
        });
        let rep = app.executor.execute_blocking(&rename_plan, app.lifetime());
        assert!(rep.error.is_none());
        let renamed = dir.join("renamed.txt");
        let list = value(app.dispatch(&Invocation::new("favorites.list")).unwrap());
        assert_eq!(list[0]["path"].as_str().unwrap(), renamed.to_str().unwrap());

        // External tag edit removing "favorite" from renamed.txt removes it from favorites.
        let mut rm_plan = Plan::new(Words::as_written("remove favorite tag"));
        rm_plan.push(
            app.notes
                .edit(EntryRef::from_path(&renamed).unwrap())
                .change_tags(skwir_core::notes::TagChange {
                    remove: vec!["favorite".into()],
                    ..Default::default()
                }),
        );
        let rep = app.executor.execute_blocking(&rm_plan, app.lifetime());
        assert!(rep.error.is_none());
        assert_eq!(app.tallies.get(TALLY), Some(0));
    }

    #[test]
    fn delete_in_favorites_removes_entry_without_deleting_file() {
        let tmp = home_tempdir();
        let state = tmp.path().join("state");
        let dir = tmp.path().join("files");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("keep.txt");
        std::fs::write(&a, b"keep").unwrap();

        let app = make_app(&state, None);
        let pane = app.workspace.read().active_id();
        app.dispatch(&Invocation::with_args(
            "favorites.add",
            &serde_json::json!({ "entries": [EntryRef::from_path(&a).unwrap()] }),
        ))
        .unwrap();
        app.navigate(pane, &Location::parse("favorites:")).unwrap();
        assert!(app.pump_until_complete(pane, Duration::from_secs(5)));
        app.dispatch(&Invocation::with_args(
            "select",
            &serde_json::json!({ "names": ["keep.txt"] }),
        ))
        .unwrap();
        let v = value(app.dispatch(&Invocation::new("take_out")).unwrap());
        assert_eq!(v["removed"], 1);
        assert!(a.exists(), "physical file MUST stay intact on disk");
        assert_eq!(app.tallies.get(TALLY), Some(0));
    }

    #[test]
    fn unmounted_volume_entries_are_preserved_during_reconcile() {
        let tmp = home_tempdir();
        let state = tmp.path().join("state");
        let app = make_app(&state, None);
        #[cfg(target_os = "macos")]
        let offline_path = PathBuf::from("/Volumes/SkwirNonExistentDrive999/photo.avif");
        #[cfg(target_os = "linux")]
        let offline_path = PathBuf::from("/mnt/SkwirNonExistentDrive999/photo.avif");
        #[cfg(windows)]
        let offline_path = PathBuf::from(r"Z:\SkwirNonExistentDrive999\photo.avif");

        let entry_ref = EntryRef::new(skwir_core::FileId::new(9, 42), offline_path.clone());
        app.dispatch(&Invocation::with_args(
            "favorites.add",
            &serde_json::json!({ "entries": [entry_ref] }),
        ))
        .unwrap();
        let report: ReconcileReport = serde_json::from_value(value(
            app.dispatch(&Invocation::new("favorites.reconcile"))
                .unwrap(),
        ))
        .unwrap();
        assert_eq!(report.offline, 1);
        assert_eq!(app.tallies.get(TALLY), Some(1));
        let list = value(app.dispatch(&Invocation::new("favorites.list")).unwrap());
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["offline"], true);
    }

    #[test]
    fn disable_withdraws_everything_without_losing_data() {
        let tmp = home_tempdir();
        let state = tmp.path().join("state");
        let app = make_app(&state, None);
        assert!(app.provider("favorites").is_some());
        assert!(app.commands.get("favorites.toggle").is_some());
        app.plugins.set_enabled("favorites", false, &app);
        assert!(app.provider("favorites").is_none());
        assert!(app.commands.get("favorites.toggle").is_none());
        assert!(
            app.registry
                .places
                .all()
                .iter()
                .all(|p| p.title.english() != "Favorites")
        );
    }
}
