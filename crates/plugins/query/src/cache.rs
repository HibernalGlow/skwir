//! Persisted result cache for saved searches and search presets.
//!
//! When a search or search preset is saved, the matches already found in the
//! pane are kept on disk (beside `data.toml`) keyed by normalized criteria and
//! root folder. Opening a saved search or applying a preset to a folder seeds
//! the listing from those retained paths immediately and then runs the walk in
//! place (ADR-166) to refresh metadata, add new matches, remove stale ones,
//! and write the updated set back. File operations executed through Skwir also
//! reconcile retained entries incrementally even while the search is closed.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use skwir_core::fs::file::{read_regular, take_place};
use skwir_core::op::{Change, Follow};
use skwir_core::os_path::as_compared;

use crate::lang::{self, Query};
use crate::saved::SavedQuery;

const CACHE_VERSION: u32 = 1;
const CACHE_FILE: &str = "query-results.json";
const MAX_CACHED_PATHS: usize = 20_000;
const MAX_CACHED_BUCKETS: usize = 128;
const CACHE_FILE_LIMIT: u64 = 16 * 1024 * 1024;

fn path_key(path: &Path) -> OsString {
    as_compared(path).into_owned().into_os_string()
}

/// File beside `data.toml` where retained saved-search and preset results live.
pub fn cache_path(data_path: Option<&Path>) -> Option<PathBuf> {
    data_path.map(|p| p.with_file_name(CACHE_FILE))
}

/// Normalized criteria expression without `in:` or `within:` scope.
pub fn criteria_expr(query: &Query) -> Option<String> {
    query.expr.as_ref()?;
    Some(
        Query {
            root_given: false,
            within: None,
            ..query.clone()
        }
        .to_string(),
    )
}

/// Whether `(criteria, root)` is currently tracked by any saved search or
/// folder-agnostic search preset.
pub fn is_tracked(saved: &[SavedQuery], criteria: &str, root: &Path) -> bool {
    let root_key = as_compared(root);
    saved.iter().any(|entry| {
        if entry.at.is_some() {
            return false;
        }
        let Ok(parsed) = lang::parse(&entry.expr) else {
            return false;
        };
        let Some(entry_criteria) = criteria_expr(&parsed) else {
            return false;
        };
        if entry_criteria != criteria {
            return false;
        }
        entry.preset || as_compared(&parsed.root) == root_key
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    expr: String,
    root: OsString,
}

impl CacheKey {
    fn new(expr: &str, root: &Path) -> Self {
        Self {
            expr: expr.to_owned(),
            root: path_key(root),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CachedBucket {
    expr: String,
    root: PathBuf,
    paths: Vec<PathBuf>,
    #[serde(default)]
    generation: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DiskCache {
    version: u32,
    entries: Vec<CachedBucket>,
}

#[derive(Default, Debug)]
struct CacheState {
    buckets: HashMap<CacheKey, CachedBucket>,
    next_generation: u64,
}

impl CacheState {
    fn bump_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.saturating_add(1);
        self.next_generation
    }

    fn evict_excess(&mut self) {
        while self.buckets.len() > MAX_CACHED_BUCKETS {
            let Some(oldest) = self
                .buckets
                .iter()
                .min_by_key(|(_, b)| b.generation)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.buckets.remove(&oldest);
        }
    }

    fn to_disk(&self) -> DiskCache {
        let mut entries: Vec<CachedBucket> = self.buckets.values().cloned().collect();
        entries.sort_by_key(|a| std::cmp::Reverse(a.generation));
        DiskCache {
            version: CACHE_VERSION,
            entries,
        }
    }
}

/// Candidate paths under a cached `(expr, root)` that changed and should be
/// re-evaluated against `expr` on a background worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRecheck {
    pub expr: String,
    pub root: PathBuf,
    pub paths: Vec<PathBuf>,
}

/// Thread-safe retained result store for saved searches and presets.
#[derive(Debug)]
pub struct ResultCache {
    path: Option<PathBuf>,
    state: Mutex<CacheState>,
}

impl Default for ResultCache {
    fn default() -> Self {
        Self::open(None)
    }
}

impl ResultCache {
    /// Load retained results from `path` (if given and readable), or start empty.
    pub fn open(path: Option<PathBuf>) -> Self {
        let mut state = CacheState::default();
        if let Some(file) = path.as_deref()
            && let Ok(bytes) = read_regular(file, CACHE_FILE_LIMIT)
            && let Ok(disk) = serde_json::from_slice::<DiskCache>(&bytes)
            && disk.version == CACHE_VERSION
        {
            for mut bucket in disk.entries {
                bucket.paths = dedup_paths(bucket.paths);
                state.next_generation = state.next_generation.max(bucket.generation);
                let key = CacheKey::new(&bucket.expr, &bucket.root);
                state.buckets.insert(key, bucket);
            }
            state.evict_excess();
        }
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    /// Retained paths for `(expr, root)`, if any were stored.
    pub fn get(&self, expr: &str, root: &Path) -> Option<Vec<PathBuf>> {
        let key = CacheKey::new(expr, root);
        let state = self.state.lock();
        state.buckets.get(&key).map(|b| b.paths.clone())
    }

    /// Replace the retained paths for `(expr, root)` and persist if changed.
    pub fn put(&self, expr: &str, root: &Path, paths: Vec<PathBuf>) {
        let paths = dedup_paths(paths);
        let key = CacheKey::new(expr, root);
        let snapshot = {
            let mut state = self.state.lock();
            if state.buckets.get(&key).is_some_and(|b| b.paths == paths) {
                return;
            }
            let generation = state.bump_generation();
            state.buckets.insert(
                key,
                CachedBucket {
                    expr: expr.to_owned(),
                    root: root.to_path_buf(),
                    paths,
                    generation,
                },
            );
            state.evict_excess();
            self.path.is_some().then(|| state.to_disk())
        };
        if let Some(disk) = snapshot {
            self.write_disk(&disk);
        }
    }

    /// Remove cached buckets that no remaining entry in `saved` references.
    pub fn retain_saved(&self, saved: &[SavedQuery]) {
        let snapshot = {
            let mut state = self.state.lock();
            let before = state.buckets.len();
            state
                .buckets
                .retain(|_, bucket| is_tracked(saved, &bucket.expr, &bucket.root));
            if state.buckets.len() == before {
                return;
            }
            self.path.is_some().then(|| state.to_disk())
        };
        if let Some(disk) = snapshot {
            self.write_disk(&disk);
        }
    }

    /// Drop every cached bucket for `expr` (e.g. when a saved search or preset's
    /// criteria are edited so stale results from the old criteria are never
    /// shown).
    pub fn invalidate_expr(&self, expr: &str) {
        let snapshot = {
            let mut state = self.state.lock();
            let before = state.buckets.len();
            state.buckets.retain(|k, _| k.expr != expr);
            if state.buckets.len() == before {
                return;
            }
            self.path.is_some().then(|| state.to_disk())
        };
        if let Some(disk) = snapshot {
            self.write_disk(&disk);
        }
    }

    /// Incrementally reconcile retained paths against executed file operations.
    ///
    /// - Deleted/trashed/removed paths are pruned immediately.
    /// - Renamed/moved paths are followed to their new location (or dropped if
    ///   moved outside the bucket's root).
    /// - Changed/copied/restored/moved-in paths under a bucket's root are
    ///   returned as [`PendingRecheck`] so a background worker can evaluate them
    ///   against the bucket's query and update the cache incrementally.
    pub fn reconcile(&self, changes: &[Change]) -> Vec<PendingRecheck> {
        if changes.is_empty() {
            return Vec::new();
        }
        let follow = Follow::new(changes);
        let touched = candidate_paths(changes);
        let mut pending = Vec::new();
        let snapshot = {
            let mut state = self.state.lock();
            let mut dirty = false;
            for bucket in state.buckets.values_mut() {
                let mut updated = Vec::with_capacity(bucket.paths.len());
                let mut seen = HashSet::with_capacity(bucket.paths.len());
                let mut bucket_dirty = false;
                for path in &bucket.paths {
                    match follow.through(path).at {
                        None => {
                            bucket_dirty = true;
                        }
                        Some(next) => {
                            if !path_under(&next, &bucket.root) {
                                bucket_dirty = true;
                                continue;
                            }
                            if next != *path {
                                bucket_dirty = true;
                            }
                            if seen.insert(path_key(&next)) {
                                updated.push(next);
                            } else {
                                bucket_dirty = true;
                            }
                        }
                    }
                }
                if bucket_dirty {
                    bucket.paths = updated;
                    dirty = true;
                }
                let under_root: Vec<PathBuf> = touched
                    .iter()
                    .filter(|p| path_under(p, &bucket.root))
                    .cloned()
                    .collect();
                if !under_root.is_empty() {
                    pending.push(PendingRecheck {
                        expr: bucket.expr.clone(),
                        root: bucket.root.clone(),
                        paths: under_root,
                    });
                }
            }
            (dirty && self.path.is_some()).then(|| state.to_disk())
        };
        if let Some(disk) = snapshot {
            self.write_disk(&disk);
        }
        pending
    }

    /// Apply single-path incremental re-evaluation results to a cached bucket.
    pub fn apply_delta(&self, expr: &str, root: &Path, add: &[PathBuf], remove: &[PathBuf]) {
        if add.is_empty() && remove.is_empty() {
            return;
        }
        let key = CacheKey::new(expr, root);
        let remove_keys: HashSet<OsString> = remove.iter().map(|p| path_key(p)).collect();
        let snapshot = {
            let mut state = self.state.lock();
            let Some(bucket) = state.buckets.get_mut(&key) else {
                return;
            };
            let before = bucket.paths.len();
            if !remove_keys.is_empty() {
                bucket.paths.retain(|p| !remove_keys.contains(&path_key(p)));
            }
            let mut changed = bucket.paths.len() != before;
            let mut existing: HashSet<OsString> =
                bucket.paths.iter().map(|p| path_key(p)).collect();
            for path in add {
                if bucket.paths.len() >= MAX_CACHED_PATHS {
                    break;
                }
                if path_under(path, &bucket.root) && existing.insert(path_key(path)) {
                    bucket.paths.push(path.clone());
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            let generation = state.bump_generation();
            if let Some(bucket) = state.buckets.get_mut(&key) {
                bucket.generation = generation;
            }
            self.path.is_some().then(|| state.to_disk())
        };
        if let Some(disk) = snapshot {
            self.write_disk(&disk);
        }
    }

    fn write_disk(&self, disk: &DiskCache) {
        let Some(target) = self.path.as_deref() else {
            return;
        };
        let Some(parent) = target.parent() else {
            return;
        };
        if let Err(err) = std::fs::create_dir_all(parent) {
            tracing::warn!(?target, %err, "query: could not create cache folder");
            return;
        }
        let Ok(mut tmp) = tempfile::NamedTempFile::new_in(parent) else {
            tracing::warn!(?target, "query: could not stage cache file");
            return;
        };
        if let Err(err) = serde_json::to_writer(&mut tmp, disk)
            .and_then(|()| tmp.flush().map_err(serde_json::Error::io))
        {
            tracing::warn!(?target, %err, "query: could not serialize result cache");
            return;
        }
        if let Err(err) = take_place(tmp, target) {
            tracing::warn!(?target, %err, "query: could not persist result cache");
        }
    }
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::with_capacity(paths.len().min(MAX_CACHED_PATHS));
    let mut out = Vec::with_capacity(paths.len().min(MAX_CACHED_PATHS));
    for path in paths {
        if out.len() >= MAX_CACHED_PATHS {
            break;
        }
        if seen.insert(path_key(&path)) {
            out.push(path);
        }
    }
    out
}

fn path_under(path: &Path, root: &Path) -> bool {
    if path.starts_with(root) {
        return true;
    }
    let root_cmp = as_compared(root);
    path.ancestors().any(|a| as_compared(a) == root_cmp)
}

fn candidate_paths(changes: &[Change]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for change in changes {
        match change {
            Change::Metadata { path, .. }
            | Change::Restore { path }
            | Change::Copy { to: path, .. } => {
                if seen.insert(as_compared(path)) {
                    out.push(path.clone());
                }
            }
            Change::Rename { to, .. } | Change::Move { to, .. } => {
                if seen.insert(as_compared(to)) {
                    out.push(to.clone());
                }
            }
            Change::Swap { a, b } => {
                for path in [a, b] {
                    if seen.insert(as_compared(path)) {
                        out.push(path.clone());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_and_disk_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(CACHE_FILE);
        let root = tmp.path().join("docs");
        let a = root.join("alpha.pdf");
        let b = root.join("beta.pdf");

        let cache = ResultCache::open(Some(file.clone()));
        cache.put("ext:pdf", &root, vec![a.clone(), b.clone(), a.clone()]);
        assert_eq!(
            cache.get("ext:pdf", &root),
            Some(vec![a.clone(), b.clone()])
        );

        // Reload from disk.
        let reloaded = ResultCache::open(Some(file));
        assert_eq!(reloaded.get("ext:pdf", &root), Some(vec![a, b]));
    }

    #[test]
    fn reconcile_follows_renames_drops_deletes_and_reports_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        let other = tmp.path().join("elsewhere");
        let a = root.join("a.pdf");
        let b = root.join("b.pdf");
        let c = root.join("c.pdf");
        let a_renamed = root.join("a_renamed.pdf");
        let b_moved_out = other.join("b.pdf");
        let created = root.join("new.pdf");

        let cache = ResultCache::open(None);
        cache.put("ext:pdf", &root, vec![a.clone(), b.clone(), c.clone()]);

        let pending = cache.reconcile(&[
            Change::Rename {
                from: a,
                to: a_renamed.clone(),
            },
            Change::Move {
                from: b,
                to: b_moved_out,
            },
            Change::Delete { path: c },
            Change::Copy {
                from: other.join("src.pdf"),
                to: created.clone(),
            },
        ]);

        assert_eq!(cache.get("ext:pdf", &root), Some(vec![a_renamed.clone()]));
        assert_eq!(pending.len(), 1);
        assert!(pending[0].paths.contains(&a_renamed));
        assert!(pending[0].paths.contains(&created));

        cache.apply_delta("ext:pdf", &root, std::slice::from_ref(&created), &[]);
        assert_eq!(cache.get("ext:pdf", &root), Some(vec![a_renamed, created]));
    }

    #[test]
    fn retain_saved_and_invalidate_expr_prune_untracked_buckets() {
        let tmp = tempfile::tempdir().unwrap();
        let docs = tmp.path().join("docs");
        let pics = tmp.path().join("pics");
        let cache = ResultCache::open(None);
        cache.put("ext:pdf", &docs, vec![docs.join("a.pdf")]);
        cache.put("ext:png", &pics, vec![pics.join("cat.png")]);

        let saved = vec![SavedQuery {
            name: "PDFs".into(),
            expr: "ext:pdf".into(),
            at: None,
            preset: true,
            folds: crate::saved::SavedFolds::default(),
            default_on_search: false,
            folded: None,
        }];
        cache.retain_saved(&saved);
        assert!(cache.get("ext:pdf", &docs).is_some());
        assert!(cache.get("ext:png", &pics).is_none());

        cache.invalidate_expr("ext:pdf");
        assert!(cache.get("ext:pdf", &docs).is_none());
    }
}
