//! `pool:/<preset_id>` virtual location provider backed by `PoolStore`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use crossbeam_channel::Receiver;
use parking_lot::Mutex;
use skwir_core::app::App;
use skwir_core::cancel::CancelToken;
use skwir_core::entry::{Entry, EntryId, EntryKind};
use skwir_core::fs::{Newest, Read, Reading, Tickets};
use skwir_core::location::{
    Crumb, EmptyState, EventSink, ListingEvent, Location, LocationProvider, OpenContext,
    OpenLocation, Trail, escape, unescape,
};
use skwir_core::scheduler::Priority;
use skwir_core::words;
use skwir_core::words::Words;

use crate::archive_index;
use crate::store::PoolStore;

pub const SCHEME: &str = "pool";

pub fn location_of(preset_id: &str) -> Location {
    Location::new(SCHEME, format!("/{}", escape(preset_id.as_bytes())))
}

pub fn preset_id_of(location: &Location) -> Option<String> {
    if &*location.scheme != SCHEME {
        return None;
    }
    let raw = location.rest.trim_start_matches('/');
    let id = String::from_utf8_lossy(&unescape(raw)).into_owned();
    (!id.is_empty()).then_some(id)
}

/// Shared coordinator for all open `pool:` locations.
pub struct PoolLocations {
    pub store: Arc<PoolStore>,
    app: Weak<App>,
    lifetime: CancelToken,
    open: Mutex<Vec<Weak<Open>>>,
    on_refresh: Arc<dyn Fn(&App, &str, bool) + Send + Sync>,
}

impl PoolLocations {
    pub fn new(
        store: Arc<PoolStore>,
        app: &App,
        lifetime: CancelToken,
        on_refresh: Arc<dyn Fn(&App, &str, bool) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            app: app.weak(),
            lifetime,
            open: Mutex::new(Vec::new()),
            on_refresh,
        })
    }

    pub fn touch_preset(self: &Arc<Self>, preset_id: &str) {
        let open: Vec<Arc<Open>> = {
            let mut list = self.open.lock();
            list.retain(|w| w.strong_count() > 0);
            list.iter().filter_map(Weak::upgrade).collect()
        };
        for loc in open {
            if loc.preset_id == preset_id {
                loc.relist_soon();
            }
        }
    }
}

#[derive(Default)]
struct Sent {
    files: HashMap<EntryId, PathBuf>,
    newest: Newest<EntryId>,
    complete: bool,
}

impl Sent {
    fn stands(&mut self, id: EntryId, at: Option<&Path>, ticket: u64) -> bool {
        at.is_some_and(|at| self.files.get(&id).is_some_and(|p| p == at))
            && self.newest.applies(&id, ticket)
    }
}

mod visibility;
use visibility::Relisting;

pub struct Open {
    location: Location,
    preset_id: String,
    rx: Receiver<ListingEvent>,
    sink: EventSink,
    ctx: OpenContext,
    pools: Arc<PoolLocations>,
    sent: Mutex<Sent>,
    tickets: Tickets,
    relisting: Mutex<Relisting>,
    me: Weak<Open>,
}

const SENT_EVERY: usize = 256;

fn entry_at(path: &Path) -> Option<Entry> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let kind = if meta.is_dir() {
        EntryKind::Directory
    } else if meta.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::File
    };
    let id = EntryId::at_path(skwir_core::fs::stat::identity(path, &meta)?, path);
    Some(Entry::new(id, path.file_name()?.to_owned(), kind))
}

impl Open {
    fn relist_soon(&self) {
        if self.relisting.lock().request() {
            self.schedule_listing();
        }
    }

    fn schedule_listing(&self) {
        let Some(me) = self.me.upgrade() else { return };
        self.ctx.scheduler.spawn(
            Priority::Visible,
            "search_pool.list",
            self.ctx.cancel.child(),
            move || loop {
                let next = me.relisting.lock().next(&me.ctx.cancel);
                let Some(cancel) = next else { return };
                me.relist(&cancel);
            },
        );
    }

    fn relist(&self, cancel: &CancelToken) {
        let Ok(paths) = self.pools.store.preset_paths(&self.preset_id) else {
            return;
        };
        if cancel.is_cancelled() {
            return;
        }
        let reading = Reading::begin(&self.sent, |s| &mut s.newest, &self.tickets);
        let known: HashSet<PathBuf> = self.sent.lock().files.values().cloned().collect();
        let wanted: HashSet<&PathBuf> = paths.iter().collect();

        let mut matches = None;
        let mut new_files: Vec<(PathBuf, Entry, u64)> = Vec::new();
        let mut missing: Vec<PathBuf> = Vec::new();
        for path in paths.iter().filter(|p| !known.contains(*p)) {
            if cancel.is_cancelled() {
                return;
            }
            let ticket = self.tickets.take();
            match entry_at(path) {
                Some(mut entry) => {
                    if archive_index::is_archive_path(path) {
                        let summaries = matches.get_or_insert_with(|| {
                            self.pools.store.listed_matches(&self.preset_id).unwrap_or_default()
                        });
                        if let Some(&(page, parts)) = summaries.get(path) {
                            archive_index::mark_match(&mut entry, page, parts);
                        }
                    }
                    new_files.push((path.clone(), entry, ticket));
                }
                None => missing.push(path.clone()),
            }
        }
        if cancel.is_cancelled() {
            return;
        }
        if !missing.is_empty() {
            let _ = self.pools.store.prune_paths(&self.preset_id, &missing);
        }

        let mut sent = self.sent.lock();
        if cancel.is_cancelled() {
            return;
        }
        let removed: Vec<EntryId> = sent
            .files
            .iter()
            .filter(|(_, p)| !wanted.contains(p))
            .map(|(id, _)| *id)
            .collect();
        for id in &removed {
            sent.files.remove(id);
        }
        let mut added: Vec<Entry> = Vec::new();
        for (path, entry, ticket) in new_files {
            if sent.files.contains_key(&entry.id) || !sent.newest.applies(&entry.id, ticket) {
                continue;
            }
            sent.files.insert(entry.id, path);
            added.push(entry);
        }
        if !removed.is_empty() {
            self.sink.send(ListingEvent::Removed(removed));
        }
        if !added.is_empty() {
            self.sink.send(ListingEvent::Added(added));
        }
        if !sent.complete {
            sent.complete = true;
            self.sink.send(ListingEvent::Complete);
        }
        drop(sent);
        drop(reading);
    }

    fn hydrate_job(&self, items: &[(EntryId, PathBuf)], cancel: &CancelToken) {
        let asked: HashMap<EntryId, &Path> = items
            .iter()
            .map(|(id, path)| (*id, path.as_path()))
            .collect();
        let _reading = Reading::begin(&self.sent, |s| &mut s.newest, &self.tickets);
        let mut read = Read::default();
        let whole = skwir_core::fs::read_paths_newest(
            items,
            &self.ctx.metadata,
            cancel,
            &self.tickets,
            |mut folder| {
                read.found.append(&mut folder.found);
                read.gone.append(&mut folder.gone);
                read.unread.append(&mut folder.unread);
                if read.found.len() >= SENT_EVERY && !cancel.is_cancelled() {
                    self.apply(std::mem::take(&mut read), &asked);
                }
            },
        );
        if whole {
            self.apply(read, &asked);
        }
    }

    fn apply(&self, mut read: Read, asked: &HashMap<EntryId, &Path>) {
        // path_of() is also called by the UI. Never hold sent while
        // consulting SQLite or extracting a page from an archive.
        if let Some(app) = self.pools.app.upgrade() {
            for (entry, _) in &mut read.found {
                if self.ctx.cancel.is_cancelled() {
                    return;
                }
                if let Some(path) = asked.get(&entry.id).copied()
                    && archive_index::is_archive_path(path)
                    && let Ok(Some((first, parts))) =
                        self.pools.store.first_match(&self.preset_id, path)
                {
                    archive_index::attach_matched_cover(
                        &app, entry, &first, parts, &self.ctx.cancel,
                    );
                }
            }
        }
        let mut sent = self.sent.lock();
        let updated: Vec<Entry> = read
            .found
            .into_iter()
            .filter_map(|(e, ticket)| {
                sent.stands(e.id, asked.get(&e.id).copied(), ticket)
                    .then_some(e)
            })
            .collect();
        let gone: Vec<EntryId> = read
            .gone
            .into_iter()
            .filter_map(|(id, ticket)| {
                sent.stands(id, asked.get(&id).copied(), ticket)
                    .then_some(id)
            })
            .collect();
        for id in &gone {
            sent.files.remove(id);
        }
        let unread: Vec<EntryId> = read
            .unread
            .into_iter()
            .filter_map(|(id, ticket)| {
                sent.stands(id, asked.get(&id).copied(), ticket)
                    .then_some(id)
            })
            .collect();
        if !updated.is_empty() {
            self.sink.send(ListingEvent::Updated(updated));
        }
        if !gone.is_empty() {
            self.sink.send(ListingEvent::Removed(gone));
        }
        if !unread.is_empty() {
            self.sink.send(ListingEvent::Unreadable(unread));
        }
    }
}

impl OpenLocation for Open {
    fn location(&self) -> &Location {
        &self.location
    }

    fn events(&self) -> &Receiver<ListingEvent> {
        &self.rx
    }

    fn hydrate(&self, ids: &[EntryId], priority: Priority) {
        let items: Vec<(EntryId, PathBuf)> = {
            let sent = self.sent.lock();
            ids.iter()
                .filter_map(|id| sent.files.get(id).map(|p| (*id, p.clone())))
                .collect()
        };
        if items.is_empty() {
            return;
        }
        let Some(me) = self.me.upgrade() else { return };
        let (scheduler, lifetime) = (self.ctx.scheduler.clone(), self.ctx.cancel.clone());
        self.ctx.scheduler.split_reading(
            items,
            |(_, path)| (path.as_path(), None),
            lifetime.child(),
            move |lane, items| {
                for items in items.chunks(skwir_core::fs::HYDRATE_JOB) {
                    let items = items.to_vec();
                    let me = Arc::clone(&me);
                    let cancel = lifetime.child();
                    scheduler.spawn_in(
                        lane,
                        priority,
                        "search_pool.stat",
                        cancel.clone(),
                        move || me.hydrate_job(&items, &cancel),
                    );
                }
            },
        );
    }

    fn path_of(&self, id: EntryId) -> Option<PathBuf> {
        self.sent.lock().files.get(&id).cloned()
    }

    fn refresh(&self) {
        if let Some(app) = self.pools.app.upgrade() {
            (self.pools.on_refresh)(&app, &self.preset_id, true);
        }
        self.relist_soon();
    }

    fn set_host_visible(&self, visible: bool) {
        if self.relisting.lock().show(visible) {
            self.schedule_listing();
        }
    }

    fn close(&self) {
        self.ctx.cancel.cancel();
        if let Some(app) = self.pools.app.upgrade() {
            app.take_back_question(crate::RESUME_PROMPT_OWNER);
        }
    }
}

pub struct Provider {
    pub pools: Arc<PoolLocations>,
}

impl LocationProvider for Provider {
    fn scheme(&self) -> &str {
        SCHEME
    }

    fn open(&self, location: &Location, ctx: OpenContext) -> anyhow::Result<Arc<dyn OpenLocation>> {
        let preset_id = preset_id_of(location)
            .ok_or_else(|| anyhow::anyhow!("invalid search pool location: {location}"))?;
        let (sink, rx) = ctx.channel();
        let open = Arc::new_cyclic(|me| Open {
            location: location.clone(),
            preset_id: preset_id.clone(),
            rx,
            sink,
            ctx,
            pools: Arc::clone(&self.pools),
            sent: Mutex::new(Sent::default()),
            tickets: Tickets::default(),
            relisting: Mutex::new(Relisting::default()),
            me: me.clone(),
        });
        self.pools.open.lock().push(Arc::downgrade(&open));
        open.relist_soon();
        // Trigger a lightweight incremental check in the background and check
        // whether this preset has a saved last-opened item to offer resuming.
        if let Some(app) = self.pools.app.upgrade() {
            let (pools, id) = (Arc::clone(&self.pools), preset_id);
            (pools.on_refresh)(&app, &id, false);
            let weak = app.weak();
            let cancel = pools.lifetime.child();
            app.scheduler.spawn(
                Priority::Visible,
                "search_pool.resume_prompt",
                cancel,
                move || {
                    let Some(app) = weak.upgrade() else { return };
                    let _ = app.dispatch(&skwir_core::command::Invocation::with_args(
                        "pool.resume_prompt",
                        &serde_json::json!({ "preset_id": id }),
                    ));
                },
            );
        }
        Ok(open)
    }

    fn title(&self, location: &Location) -> Option<Words> {
        let id = preset_id_of(location)?;
        let name = self
            .pools
            .store
            .get_preset(&id)
            .ok()
            .flatten()
            .map_or(id, |p| p.name);
        Some(Words::as_written(name))
    }

    fn trail(&self, location: &Location) -> Option<Trail> {
        let id = preset_id_of(location)?;
        let preset = self.pools.store.get_preset(&id).ok().flatten();
        let label = preset.as_ref().map_or_else(
            || Words::as_written(id.clone()),
            |p| Words::as_written(p.name.clone()),
        );
        Some(Trail {
            base: preset.map(|p| p.root_path),
            crumbs: vec![Crumb::new(label, location.clone())],
            filters: Vec::new(),
            toggles: Vec::new(),
            holds_places: false,
            one_folder: false,
            matches: true,
        })
    }

    fn icon(&self, _location: &Location) -> Option<&'static str> {
        Some("search")
    }

    fn empty_state(&self, _location: &Location) -> Option<EmptyState> {
        Some(EmptyState::new(
            words!(search_pool_empty_title = "No matches in this search preset yet"),
            words!(
                search_pool_empty_body = "Press F5 or right-click the sidebar preset to refresh."
            ),
        ))
    }

    fn searchable(&self, _location: &Location) -> bool {
        true
    }
}
