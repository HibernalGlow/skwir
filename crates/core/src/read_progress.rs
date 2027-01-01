//! Tracks opened files and their reading progress for visual indicators across views.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::os_path;

/// Reading state for an opened file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadProgress {
    /// Zero-based last read page index.
    pub page_index: u32,
    /// Total number of pages if known.
    pub page_count: Option<u32>,
    /// Unix timestamp in seconds when this file was last opened or updated.
    pub opened_at: i64,
}

impl ReadProgress {
    /// Progress fraction in `0.0..=1.0` when the file has more than one page.
    #[must_use]
    pub fn fraction(self) -> Option<f32> {
        let total = self.page_count.filter(|&total| total > 1)?;
        let current = self.page_index.saturating_add(1).min(total);
        Some((current as f32 / total as f32).clamp(0.0, 1.0))
    }

    /// Whether the reader reached the final page of a known-length item.
    #[must_use]
    pub fn is_finished(self) -> bool {
        self.page_count
            .is_some_and(|total| total > 0 && self.page_index.saturating_add(1) >= total)
    }
}

/// In-memory store of opened files and reading progress keyed by platform-normalized path.
#[derive(Default)]
pub struct ReadProgressStore {
    entries: RwLock<HashMap<PathBuf, ReadProgress>>,
    revision: AtomicU64,
}

impl ReadProgressStore {
    /// Record or update the reading progress for `path`.
    ///
    /// When `page_index == 0` and `page_count.is_none()`, an existing entry's saved
    /// page progress is preserved so opening a file does not clobber previously
    /// recorded progress before the reader reports its restored page.
    pub fn record(&self, path: &Path, page_index: u32, page_count: Option<u32>) -> bool {
        let key = os_path::as_compared(path).into_owned();
        let now = unix_now_secs();
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let next = match guard.get(&key).copied() {
            Some(existing) if page_index == 0 && page_count.is_none() => ReadProgress {
                page_index: existing.page_index,
                page_count: existing.page_count,
                opened_at: now,
            },
            Some(existing) => ReadProgress {
                page_index,
                page_count: page_count.or(existing.page_count),
                opened_at: now,
            },
            None => ReadProgress {
                page_index,
                page_count,
                opened_at: now,
            },
        };
        let changed = guard.get(&key).is_none_or(|prev| {
            prev.page_index != next.page_index || prev.page_count != next.page_count
        });
        guard.insert(key, next);
        if changed {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        changed
    }

    /// Look up the reading progress for `path`.
    #[must_use]
    pub fn get(&self, path: &Path) -> Option<ReadProgress> {
        let key = os_path::as_compared(path);
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard.get(key.as_ref()).copied()
    }

    /// Bulk-sync reading progress entries (e.g. from external history on startup).
    pub fn sync_many(&self, items: impl IntoIterator<Item = (PathBuf, u32, Option<u32>)>) -> bool {
        let now = unix_now_secs();
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for (path, page_index, page_count) in items {
            let key = os_path::as_compared(&path).into_owned();
            let next = match guard.get(&key).copied() {
                Some(existing) => ReadProgress {
                    page_index: page_index.max(existing.page_index),
                    page_count: page_count.or(existing.page_count),
                    opened_at: existing.opened_at.max(now),
                },
                None => ReadProgress {
                    page_index,
                    page_count,
                    opened_at: now,
                },
            };
            if guard.get(&key).is_none_or(|prev| {
                prev.page_index != next.page_index || prev.page_count != next.page_count
            }) {
                changed = true;
            }
            guard.insert(key, next);
        }
        if changed {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        changed
    }

    /// Monotonically increasing revision bumped whenever stored progress changes.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_preserves_existing_progress_on_bare_open() {
        let store = ReadProgressStore::default();
        let path = Path::new("/library/book.cbz");

        assert!(store.record(path, 11, Some(40)));
        assert_eq!(store.revision(), 1);
        let p = store.get(path).expect("progress recorded");
        assert_eq!(p.page_index, 11);
        assert_eq!(p.page_count, Some(40));
        assert!(!p.is_finished());
        assert!((p.fraction().expect("fraction") - 0.3).abs() < 1e-5);

        // Bare open (page 0, unknown count) must not wipe 12/40.
        assert!(!store.record(path, 0, None));
        let p2 = store.get(path).expect("progress preserved");
        assert_eq!(p2.page_index, 11);
        assert_eq!(p2.page_count, Some(40));
        assert_eq!(store.revision(), 1);

        // Reaching last page marks finished.
        assert!(store.record(path, 39, Some(40)));
        assert!(store.get(path).expect("finished").is_finished());
    }

    #[test]
    fn sync_many_populates_and_merges() {
        let store = ReadProgressStore::default();
        let changed = store.sync_many([
            (PathBuf::from("/library/a.cbz"), 4, Some(20)),
            (PathBuf::from("/library/b.pdf"), 0, None),
        ]);
        assert!(changed);
        assert_eq!(
            store.get(Path::new("/library/a.cbz")).unwrap().page_index,
            4
        );
        assert_eq!(
            store.get(Path::new("/library/a.cbz")).unwrap().page_count,
            Some(20)
        );
        assert_eq!(
            store.get(Path::new("/library/b.pdf")).unwrap().fraction(),
            None
        );
    }
}
