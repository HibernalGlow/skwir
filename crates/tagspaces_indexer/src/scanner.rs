use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::archive::{is_supported_archive_ext, scan_zip_members};
use crate::export::{emit_tsft_jsonl, emit_tsi_json};
use crate::parser::load_entry_metadata;
use crate::store::{EntryUpsert, IndexStore};

const DEFAULT_IGNORED_NAMES: &[&str] = &[".ts", ".git", ".DS_Store", "node_modules", "target"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanOptions {
    pub archives: bool,
    pub archive_meta: bool,
    pub fulltext: bool,
    pub emit_tsi: bool,
    pub force: bool,
    pub ignore_patterns: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    pub root_path: String,
    pub dirs_scanned: usize,
    pub dirs_skipped: usize,
    pub entries_upserted: usize,
    pub entries_removed: usize,
    pub corrupt_sidecars: usize,
    pub archives_scanned: usize,
    pub archives_skipped: usize,
    pub members_indexed: usize,
    pub tsi_emitted: bool,
    pub tsft_emitted: bool,
    pub cancelled: bool,
    pub elapsed_ms: u64,
}

fn system_time_to_ns(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn mtime_ns(path: &Path) -> Option<i64> {
    fs::metadata(path).ok()?.modified().ok().map(system_time_to_ns)
}

fn is_ignored(name: &str, rel_path: &str, custom: &[String]) -> bool {
    if DEFAULT_IGNORED_NAMES.contains(&name) {
        return true;
    }
    for pat in custom {
        let p = pat.trim();
        if p.is_empty() {
            continue;
        }
        if let Some(suffix) = p.strip_prefix('*') {
            if name.ends_with(suffix) || rel_path.ends_with(suffix) {
                return true;
            }
        } else if let Some(prefix) = p.strip_suffix('*') {
            if name.starts_with(prefix) || rel_path.starts_with(prefix) {
                return true;
            }
        } else if name == p || rel_path == p {
            return true;
        }
    }
    false
}

/// Normalize a root directory path into a canonical string key.
pub fn canonical_root_string(root: &Path) -> Result<String> {
    let canon = fs::canonicalize(root)
        .with_context(|| format!("root directory does not exist: {}", root.display()))?;
    Ok(canon.to_string_lossy().into_owned())
}

/// Scan or incrementally update a single root directory into `store`.
pub fn scan_root(store: &mut IndexStore, root: &Path, opts: &ScanOptions) -> Result<ScanReport> {
    scan_root_with_cancel(store, root, opts, || false)
}

/// Scan or incrementally update a single root directory with cooperative cancellation support.
pub fn scan_root_with_cancel<F>(
    store: &mut IndexStore,
    root: &Path,
    opts: &ScanOptions,
    mut is_cancelled: F,
) -> Result<ScanReport>
where
    F: FnMut() -> bool,
{
    let started = Instant::now();
    let canon_root = fs::canonicalize(root)
        .with_context(|| format!("root directory does not exist: {}", root.display()))?;
    anyhow::ensure!(
        canon_root.is_dir(),
        "scan target is not a directory: {}",
        canon_root.display()
    );
    let root_str = canon_root.to_string_lossy().into_owned();
    let root_id = store.ensure_root(&root_str, opts.archives, opts.fulltext)?;
    let watermarks = store.load_watermarks(root_id)?;

    let mut report = ScanReport {
        root_path: root_str.clone(),
        ..Default::default()
    };

    let mut live_dirs: HashSet<String> = HashSet::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(canon_root.clone(), String::new())];
    let scanned_at = now_secs();

    while let Some((abs_dir, rel_dir)) = stack.pop() {
        if is_cancelled() {
            report.cancelled = true;
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            return Ok(report);
        }
        live_dirs.insert(rel_dir.clone());
        let dir_mtime = mtime_ns(&abs_dir).unwrap_or(0);
        let ts_mtime = mtime_ns(&abs_dir.join(".ts"));

        let unchanged = !opts.force
            && watermarks
                .get(&rel_dir)
                .is_some_and(|wm| wm.dir_mtime_ns == dir_mtime && wm.ts_mtime_ns == ts_mtime);

        let Ok(read_dir) = fs::read_dir(&abs_dir) else {
            continue;
        };

        let mut dir_entries: Vec<EntryUpsert> = Vec::new();
        for item in read_dir.flatten() {
            let file_name = item.file_name().to_string_lossy().into_owned();
            let rel_path = if rel_dir.is_empty() {
                file_name.clone()
            } else {
                format!("{rel_dir}/{file_name}")
            };
            if is_ignored(&file_name, &rel_path, &opts.ignore_patterns) {
                continue;
            }
            let Ok(ft) = item.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let abs_path = item.path();
            if ft.is_dir() {
                stack.push((abs_path.clone(), rel_path.clone()));
            }
            if unchanged {
                continue;
            }

            let Ok(meta_fs) = item.metadata() else {
                continue;
            };
            let is_dir = ft.is_dir();
            let ext = if is_dir {
                String::new()
            } else {
                file_name
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_lowercase())
                    .unwrap_or_default()
            };
            let is_archive = !is_dir && is_supported_archive_ext(&ext);
            let parsed = load_entry_metadata(&abs_path, &file_name, is_dir);
            if parsed.sidecar_corrupt {
                report.corrupt_sidecars += 1;
            }
            dir_entries.push(EntryUpsert {
                rel_path,
                rel_dir: rel_dir.clone(),
                name: file_name,
                ext,
                is_dir,
                size_bytes: if is_dir {
                    0
                } else {
                    i64::try_from(meta_fs.len()).unwrap_or(i64::MAX)
                },
                mtime_ns: meta_fs.modified().ok().map(system_time_to_ns).unwrap_or(0),
                sidecar_id: parsed.sidecar_id,
                description: parsed.description,
                rating_half: parsed.rating_half,
                is_archive,
                tags: parsed.tags,
            });
        }

        if unchanged {
            report.dirs_skipped += 1;
        } else {
            let (upserted, removed) = store.sync_dir_entries(root_id, &rel_dir, &dir_entries)?;
            store.upsert_watermark(root_id, &rel_dir, dir_mtime, ts_mtime, scanned_at)?;
            report.dirs_scanned += 1;
            report.entries_upserted += upserted;
            report.entries_removed += removed;
        }
    }

    report.entries_removed += store.remove_watermarks_not_in(root_id, &live_dirs)?;

    // Optional read-only archive extension pass.
    if opts.archives {
        let archives = store.list_archive_entries(root_id)?;
        for arch in archives {
            if is_cancelled() {
                report.cancelled = true;
                report.elapsed_ms = started.elapsed().as_millis() as u64;
                return Ok(report);
            }
            let up_to_date = !opts.force
                && arch.archive_scan_mtime_ns == Some(arch.mtime_ns)
                && arch.archive_scan_size == Some(arch.size_bytes);
            if up_to_date {
                report.archives_skipped += 1;
                continue;
            }
            let abs_arch = canon_root.join(&arch.rel_path);
            if let Ok(members) = scan_zip_members(&abs_arch, &arch.rel_path, opts.archive_meta) {
                report.members_indexed += members.len();
                store.replace_archive_members(
                    arch.entry_id,
                    arch.mtime_ns,
                    arch.size_bytes,
                    &members,
                )?;
                report.archives_scanned += 1;
            }
        }
    }

    store.touch_root_scan_time(root_id, scanned_at)?;

    if opts.emit_tsi {
        let physical = store.list_physical_entries(root_id)?;
        emit_tsi_json(&canon_root, &physical)?;
        report.tsi_emitted = true;
        if opts.fulltext {
            emit_tsft_jsonl(&canon_root, &physical)?;
            report.tsft_emitted = true;
        }
    }

    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::QueryOptions;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn incremental_scan_detects_sidecar_only_change_and_skips_unchanged_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let sub_a = tmp.path().join("a");
        let sub_b = tmp.path().join("b");
        fs::create_dir_all(sub_a.join(".ts")).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        fs::write(sub_a.join("pic.avif"), b"img").unwrap();
        fs::write(sub_b.join("other.avif"), b"img2").unwrap();

        let mut store = IndexStore::open_in_memory().unwrap();
        let r1 = scan_root(&mut store, tmp.path(), &ScanOptions::default()).unwrap();
        assert_eq!(r1.dirs_scanned, 3);
        assert_eq!(r1.dirs_skipped, 0);

        // Second scan with no changes skips all 3 directories.
        let r2 = scan_root(&mut store, tmp.path(), &ScanOptions::default()).unwrap();
        assert_eq!(r2.dirs_scanned, 0);
        assert_eq!(r2.dirs_skipped, 3);

        // Adding a sidecar inside `a/.ts/` updates `ts_mtime_ns` without changing `a` dir mtime.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            sub_a.join(".ts/pic.avif.json"),
            r#"{"tags":[{"title":"artist:glow"}],"rating":5}"#,
        )
        .unwrap();

        let r3 = scan_root(&mut store, tmp.path(), &ScanOptions::default()).unwrap();
        assert_eq!(r3.dirs_scanned, 1);
        assert_eq!(r3.dirs_skipped, 2);

        let root_id = store
            .get_root_id(&canonical_root_string(tmp.path()).unwrap())
            .unwrap()
            .unwrap();
        let hits = store
            .query(
                root_id,
                &QueryOptions {
                    query: "+artist:glow".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "a/pic.avif");
        assert_eq!(hits[0].rating_half, Some(10));
    }

    #[test]
    fn archives_disabled_by_default_and_readonly_indexed_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("book.cbz");
        {
            let f = fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("001.avif", SimpleFileOptions::default()).unwrap();
            zw.write_all(b"page1").unwrap();
            zw.finish().unwrap();
        }
        fs::create_dir_all(tmp.path().join(".ts")).unwrap();
        fs::write(
            tmp.path().join(".ts/book.cbz.json"),
            r#"{"tags":[{"title":"copyright:original"}]}"#,
        )
        .unwrap();

        let mut store = IndexStore::open_in_memory().unwrap();
        let r_default = scan_root(&mut store, tmp.path(), &ScanOptions::default()).unwrap();
        assert_eq!(r_default.archives_scanned, 0);
        assert_eq!(r_default.members_indexed, 0);

        let r_arch = scan_root(
            &mut store,
            tmp.path(),
            &ScanOptions {
                archives: true,
                emit_tsi: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r_arch.archives_scanned, 1);
        assert_eq!(r_arch.members_indexed, 1);
        assert!(r_arch.tsi_emitted);

        // Ensure `.ts/tsi.json` does NOT contain virtual archive member paths.
        let tsi_raw = fs::read_to_string(tmp.path().join(".ts/tsi.json")).unwrap();
        assert!(tsi_raw.contains("book.cbz"));
        assert!(!tsi_raw.contains("book.cbz!/"));

        // Second run with `--archives` skips unchanged archive.
        let r_arch2 = scan_root(
            &mut store,
            tmp.path(),
            &ScanOptions {
                archives: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r_arch2.archives_scanned, 0);
        assert_eq!(r_arch2.archives_skipped, 1);
    }
}
