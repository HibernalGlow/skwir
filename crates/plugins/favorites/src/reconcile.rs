//! Bidirectional mirror-tag synchronization and reconciliation for favorites.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use skwir_core::CancelToken;
use skwir_core::app::App;
use skwir_core::metadata::same_tag;
use skwir_core::notes::TagChange;
use skwir_core::op::{EntryRef, Plan};
use skwir_core::scheduler::Priority;
use skwir_core::words;

use crate::store;

/// Tracks paths currently undergoing a mirror-tag write initiated by the
/// favorites plugin so `Change::Metadata` observers ignore self-triggered edits.
#[derive(Default)]
pub struct InFlight {
    counts: Mutex<HashMap<PathBuf, usize>>,
}

impl InFlight {
    /// Mark `paths` as in-flight and return an RAII guard that releases them.
    pub fn enter(&self, paths: &[PathBuf]) -> InFlightGuard<'_> {
        let keys: Vec<PathBuf> = paths
            .iter()
            .map(|p| skwir_core::os_path::as_compared(p).into_owned())
            .collect();
        {
            let mut map = self.counts.lock();
            for key in &keys {
                *map.entry(key.clone()).or_insert(0) += 1;
            }
        }
        InFlightGuard { parent: self, keys }
    }

    /// Whether `path` is currently being updated by a favorites mirror-tag plan.
    pub fn contains(&self, path: &Path) -> bool {
        let key = skwir_core::os_path::as_compared(path);
        self.counts.lock().contains_key(key.as_ref())
    }
}

/// RAII release guard for [`InFlight`].
pub struct InFlightGuard<'a> {
    parent: &'a InFlight,
    keys: Vec<PathBuf>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.parent.counts.lock();
        for key in &self.keys {
            if let Some(count) = map.get_mut(key) {
                if *count <= 1 {
                    map.remove(key);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

/// Whether `path` points inside an archive (an ancestor path is an existing
/// regular file rather than a directory) or is otherwise not a direct filesystem
/// entry eligible for sidecar/xattr writes.
pub fn is_archive_member(path: &Path) -> bool {
    let mut current = path.parent();
    while let Some(ancestor) = current {
        if let Ok(meta) = std::fs::symlink_metadata(ancestor) {
            return meta.is_file();
        }
        current = ancestor.parent();
    }
    false
}

/// Whether `path` is eligible for mirror-tag writes (exists on disk and is not
/// an archive member).
pub fn is_mirror_writable(path: &Path) -> bool {
    !is_archive_member(path) && std::fs::symlink_metadata(path).is_ok()
}

/// Best-effort mirror-tag mutation (`add = true` adds the configured mirror tag;
/// `add = false` removes it) across all enabled `NotesStore` backends.
///
/// Silently degrades to centralized-only when mirroring is disabled, no stores
/// are registered, the path is an archive member, or the target is read-only.
pub fn apply_mirror_tag(
    app: &App,
    paths: Vec<PathBuf>,
    add: bool,
    in_flight: &Arc<InFlight>,
    lifetime: &CancelToken,
) {
    let Some(tag) = store::active_mirror_tag(app) else {
        return;
    };
    if paths.is_empty() || app.notes.ids().is_empty() {
        return;
    }
    let run = {
        let weak = app.weak();
        let in_flight = Arc::clone(in_flight);
        move || {
            let Some(app) = weak.upgrade() else { return };
            execute_mirror_tag_blocking(&app, &paths, &tag, add, &in_flight);
        }
    };
    if skwir_core::scheduler::on_window_thread() {
        app.scheduler.spawn(
            Priority::Background,
            "favorites.mirror_tag",
            lifetime.child(),
            run,
        );
    } else {
        run();
    }
}

/// Execute the mirror-tag `Plan` synchronously, swallowing read-only/unwritable
/// errors so centralized favorites always succeed.
pub fn execute_mirror_tag_blocking(
    app: &App,
    paths: &[PathBuf],
    tag: &str,
    add: bool,
    in_flight: &InFlight,
) -> usize {
    if app.notes.ids().is_empty() {
        return 0;
    }
    let writable: Vec<PathBuf> = paths
        .iter()
        .filter(|p| is_mirror_writable(p))
        .cloned()
        .collect();
    if writable.is_empty() {
        return 0;
    }
    let change = if add {
        TagChange {
            add: vec![tag.to_owned()],
            ..Default::default()
        }
    } else {
        TagChange {
            remove: vec![tag.to_owned()],
            ..Default::default()
        }
    };
    let title = if add {
        words!(
            favorites_mirror_add_plan = "mirror favorite tag { $tag }",
            tag = skwir_core::words::Tag::quoted(tag),
            note = "A plan's title when mirroring a favorited file to its configured tag."
        )
    } else {
        words!(
            favorites_mirror_remove_plan = "remove mirrored favorite tag { $tag }",
            tag = skwir_core::words::Tag::quoted(tag),
            note = "A plan's title when removing the mirrored tag from an unfavorited file."
        )
    };
    let mut plan = Plan::new(title);
    for path in &writable {
        if let Some(entry_ref) = EntryRef::from_path(path) {
            plan.push(app.notes.edit(entry_ref).change_tags(change.clone()));
        }
    }
    if plan.is_empty() {
        return 0;
    }
    let _guard = in_flight.enter(&writable);
    let report = app.executor.execute_blocking(&plan, app.lifetime());
    if let Some(error) = report.error {
        tracing::debug!(
            %error,
            "favorites: mirror tag write degraded to centralized-only"
        );
    }
    report.applied
}

/// Whether `path` currently carries `tag` in any enabled `NotesStore`.
pub fn file_has_tag(app: &App, path: &Path, tag: &str) -> bool {
    if app.notes.ids().is_empty() || !is_mirror_writable(path) {
        return false;
    }
    app.notes
        .read_path(path, &app.notes.policy())
        .tag_names()
        .iter()
        .any(|t| same_tag(t, tag))
}

/// Summary returned by `favorites.reconcile`.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ReconcileReport {
    pub online: usize,
    pub offline: usize,
    pub missing: usize,
    pub repaired_tags: usize,
}
