//! Cover discovery belongs to the grid's visible range, independent of
//! metadata needed for ordering or filtering. Only workers touch the disk.
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use skwir_core::CancelToken;
use skwir_core::entry::{Entry, EntryId, LinkTarget, Value, keys};
use skwir_core::fs::reach::Reads;
use skwir_core::hashing::Map;
use skwir_core::metadata::MetadataProvider;
use skwir_core::op::EntryRef;
use skwir_core::scheduler::{Lane, Priority};

use crate::shell::Shell;

const COVERS: &str = "thumbnails.folder_covers";
const CACHED_COVERS: usize = 256;
// Keep local scans bounded without occupying workers waiting for a permit.
// Remote reads always retain the scheduler's own lane for their mount.
const LOCAL: Lane = Lane::keyed(u64::from_be_bytes(*b"dircover"));
type Pictures = Vec<(EntryRef, Option<SystemTime>)>;

struct Slot {
    cancel: CancelToken,
    answer: Arc<OnceLock<Pictures>>,
    modified: Option<SystemTime>,
    target: Option<LinkTarget>,
    shown: bool,
    last_seen: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Slot {
    fn new(lifetime: &CancelToken, entry: &Entry) -> Self {
        Self {
            cancel: lifetime.child(),
            answer: Arc::default(),
            modified: modified(entry),
            target: entry.target.clone(),
            shown: true,
            last_seen: 0,
        }
    }

    fn keep(&mut self, entry: &Entry) -> bool {
        let now = modified(entry);
        if self.cancel.is_cancelled()
            || self.target != entry.target
            || self.modified.is_some() && self.modified != now
        {
            return false;
        }
        // Hydration learning a timestamp for the first time is not a write.
        self.modified = now;
        self.shown = true;
        true
    }
}

fn modified(entry: &Entry) -> Option<SystemTime> {
    entry
        .metadata
        .value(keys::MODIFIED)
        .and_then(Value::as_time)
}

#[derive(Default)]
pub(crate) struct VisibleCovers {
    listing: Option<u64>,
    provider: Option<Arc<dyn MetadataProvider>>,
    slots: Map<EntryId, Slot>,
    clock: u64,
}

impl VisibleCovers {
    pub(crate) fn pictures(&self, id: EntryId) -> Pictures {
        self.slots
            .get(&id)
            .and_then(|slot| slot.answer.get())
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn sync(&mut self, shell: &Shell, ids: &[EntryId]) {
        let app = &shell.app;
        let Some(provider) = app
            .metadata
            .visible(COVERS)
            .filter(|_| app.settings.get::<bool>(COVERS).unwrap_or(true))
        else {
            *self = Self::default();
            return;
        };
        let ws = app.workspace.read();
        // During navigation the previous rows may still be drawn. Their
        // paths no longer belong to this pane (ADR-163).
        let Some(pane) = ws
            .pane(shell.pane)
            .filter(|pane| shell.ui().list.listing() == Some(pane.listing.id()))
        else {
            *self = Self::default();
            return;
        };
        if self.listing != Some(pane.listing.id())
            || !self
                .provider
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, &provider))
        {
            self.slots.clear();
            self.listing = Some(pane.listing.id());
            self.provider = Some(provider.clone());
        }
        let mut jobs = Vec::new();
        let mut lifetime = None;
        self.clock = self.clock.wrapping_add(1);
        let seen = self.clock;
        for slot in self.slots.values_mut() {
            slot.shown = false;
        }
        for &id in ids {
            let Some(e) = pane.entry(id) else { continue };
            if !e.is_dir()
                || e.is_place()
                || e.metadata.value(keys::PLACE_PICTURES).is_some()
                || e.is_link() && e.target.as_ref().and_then(|t| t.path.as_ref()).is_none()
            {
                continue;
            }
            if let Some(slot) = self.slots.get_mut(&id) {
                if slot.keep(e) {
                    slot.last_seen = seen;
                    continue;
                }
            }
            let Some(path) = pane.path_of(id) else {
                continue;
            };
            let Some(opens) = e.content(&path) else {
                continue;
            };
            let mut slot = Slot::new(
                lifetime.get_or_insert_with(|| pane.folder_read_lifetime()),
                e,
            );
            slot.last_seen = seen;
            jobs.push((id, path, opens, e.clone()));
            self.slots.insert(id, slot);
        }
        // Keep completed results across ordinary scrolling. Pending work is
        // still canceled as soon as its folder leaves the visible range.
        self.prune();
        drop(ws);
        for (id, path, opens, entry) in jobs {
            self.request(shell, &self.slots[&id], path, opens, entry);
        }
    }

    fn prune(&mut self) {
        self.slots
            .retain(|_, slot| slot.shown || slot.answer.get().is_some());
        let mut cached: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, slot)| !slot.shown && slot.answer.get().is_some())
            .map(|(id, slot)| (slot.last_seen, *id))
            .collect();
        if cached.len() > CACHED_COVERS {
            cached.sort_unstable_by_key(|(last_seen, _)| *last_seen);
            let evict = cached.len() - CACHED_COVERS;
            for (_, id) in cached.into_iter().take(evict) {
                self.slots.remove(&id);
            }
        }
    }

    fn request(
        &self,
        shell: &Shell,
        slot: &Slot,
        mut path: PathBuf,
        opens: EntryRef,
        mut entry: Entry,
    ) {
        let provider = self.provider.as_ref().unwrap().clone();
        let wake = shell.waker();
        let answer = Arc::clone(&slot.answer);
        let cancel = slot.cancel.clone();
        path.pop();
        shell.app.scheduler.spawn_reading_or(
            Reads::content(&opens),
            LOCAL,
            Priority::Visible,
            "folder-cover",
            cancel.clone(),
            move || {
                provider.fill(&path, std::slice::from_mut(&mut entry));
                if !cancel.is_cancelled() {
                    // A late worker can only fill its own detached slot.
                    let _ = answer.set(super::mosaic_of(&entry));
                    wake();
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::entry::{EntryKind, FileId, Provenance};

    #[test]
    fn scrolling_keeps_completed_answers_and_cancels_pending_work() {
        let life = CancelToken::new();
        let id = EntryId::at_path(FileId::new(1, 2), "/album".as_ref());
        let entry = Entry::new(id, "album", EntryKind::Directory);
        let mut covers = VisibleCovers::default();
        let mut completed = Slot::new(&life, &entry);
        completed
            .answer
            .set(vec![(EntryRef::new(id.file, "/cover.jpg"), None)])
            .unwrap();
        completed.shown = false;
        covers.slots.insert(id, completed);
        let pending_id = EntryId::at_path(FileId::new(1, 3), "/pending".as_ref());
        let pending = Slot::new(
            &life,
            &Entry::new(pending_id, "pending", EntryKind::Directory),
        );
        let pending_token = pending.cancel.clone();
        covers.slots.insert(pending_id, pending);
        covers.prune();
        assert!(!pending_token.is_cancelled());
        // The next visible range no longer includes the pending folder.
        covers.slots.get_mut(&pending_id).unwrap().shown = false;
        covers.prune();
        assert_eq!(covers.pictures(id).len(), 1);
        assert!(!covers.slots.contains_key(&pending_id));
        assert!(pending_token.is_cancelled());
        let cached = covers.slots.get_mut(&id).unwrap();
        assert!(cached.keep(&entry));
        assert_eq!(cached.answer.get().unwrap().len(), 1);
        life.cancel();
        assert!(!covers.slots.get_mut(&id).unwrap().keep(&entry));
    }

    #[test]
    fn completed_answers_are_evicted_by_oldest_visibility() {
        let life = CancelToken::new();
        let mut covers = VisibleCovers::default();
        let mut ids = Vec::new();
        for index in 0..=CACHED_COVERS {
            let id = EntryId::at_path(
                FileId::new(4, index as u64 + 1),
                format!("/folder-{index}").as_ref(),
            );
            let mut slot = Slot::new(
                &life,
                &Entry::new(id, format!("folder-{index}"), EntryKind::Directory),
            );
            slot.answer.set(Vec::new()).unwrap();
            slot.shown = false;
            slot.last_seen = index as u64;
            covers.slots.insert(id, slot);
            ids.push(id);
        }
        covers.prune();
        assert_eq!(covers.slots.len(), CACHED_COVERS);
        assert!(!covers.slots.contains_key(&ids[0]));
        assert!(covers.slots.contains_key(ids.last().unwrap()));
    }

    #[test]
    fn initial_hydration_keeps_a_request_and_a_write_replaces_it() {
        let id = EntryId::at_path(FileId::new(1, 2), "/album".as_ref());
        let mut entry = Entry::new(id, "album", EntryKind::Directory);
        let mut slot = Slot::new(&CancelToken::new(), &entry);
        for n in 1..=2 {
            let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(n);
            entry
                .metadata
                .set(keys::MODIFIED, Value::Time(time), Provenance::User);
            assert_eq!(slot.keep(&entry), n == 1);
        }
    }
}
