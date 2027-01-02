//! Incremental directory-watermark refresh, archive-member indexing, and
//! event-driven path reconciliation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use skwir_core::app::App;
use skwir_core::cancel::CancelToken;
use skwir_core::metadata::tag_within;

use crate::archive_index;
use crate::store::{ArchiveHit, ArchiveMember, PoolItem, PoolStore, SearchPreset};

/// Statistics returned by an incremental preset refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshReport {
    pub dirs_scanned: usize,
    pub dirs_skipped: usize,
    pub archives_scanned: usize,
    pub archives_skipped: usize,
    pub added: usize,
    pub removed: usize,
    pub pruned: usize,
}

/// Whether a file at `path` with `tags` satisfies `preset`.
pub fn matches_preset(preset: &SearchPreset, path: &Path, tags: &[String]) -> bool {
    if !path.starts_with(&preset.root_path) {
        return false;
    }
    let Some(file_name) = path.file_name().map(|n| n.to_string_lossy()) else {
        return false;
    };
    if !preset.include_hidden && is_hidden_under(path, &preset.root_path) {
        return false;
    }
    let needle = preset.name_contains.trim().to_lowercase();
    if !needle.is_empty() && !file_name.to_lowercase().contains(&needle) {
        return false;
    }
    if !preset.extensions.is_empty() {
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !preset
            .extensions
            .iter()
            .any(|wanted| wanted.trim_start_matches('.').eq_ignore_ascii_case(&ext))
        {
            return false;
        }
    }
    if !preset.include_tags.is_empty()
        && !preset
            .include_tags
            .iter()
            .all(|wanted| tags.iter().any(|t| tag_within(t, wanted)))
    {
        return false;
    }
    if preset
        .exclude_tags
        .iter()
        .any(|blocked| tags.iter().any(|t| tag_within(t, blocked)))
    {
        return false;
    }
    true
}

fn is_hidden_under(path: &Path, root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.starts_with('.') && s != "." && s != "..")
    })
}

fn mtime_secs_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn item_from_path(app: &App, path: &Path, read_tags: bool) -> Option<PoolItem> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.is_dir() {
        return None;
    }
    let dir_path = path.parent()?.to_path_buf();
    let file_name = path.file_name()?.to_string_lossy().into_owned();
    let kind = if meta.is_symlink() { "symlink" } else { "file" }.to_owned();
    let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    let mtime_secs = mtime_secs_of(&meta);
    let tags = if read_tags {
        app.notes.read_path(path, &app.notes.policy()).tag_names()
    } else {
        Vec::new()
    };
    Some(PoolItem {
        path: path.to_path_buf(),
        dir_path,
        file_name,
        kind,
        size,
        mtime_secs,
        tags,
    })
}

/// Load an archive's image members, re-scanning only when `(mtime_secs, size)`
/// changed since the last scan or when `force` is true.
pub fn ensure_archive_members(
    store: &PoolStore,
    archive_path: &Path,
    mtime_secs: i64,
    size: i64,
    force: bool,
    cancel: &CancelToken,
) -> anyhow::Result<(Vec<ArchiveMember>, bool)> {
    if !force && store.archive_watermark(archive_path)? == Some((mtime_secs, size)) {
        return Ok((store.archive_members(archive_path)?, false));
    }
    if skwir_platform::archive::worker_path().is_none() {
        tracing::warn!(
            path = %archive_path.display(),
            "search_pool: skwir-archive-worker unavailable; leaving archive watermark unset"
        );
        return Ok((Vec::new(), false));
    }
    let members = match archive_index::scan_archive_members(archive_path, cancel) {
        Ok(m) => m,
        Err(err) => {
            tracing::debug!(
                path = %archive_path.display(),
                "search_pool: skip unreadable archive: {err:#}"
            );
            return Ok((Vec::new(), false));
        }
    };
    if cancel.is_cancelled() {
        return Ok((Vec::new(), false));
    }
    store.replace_archive_members(archive_path, mtime_secs, size, &members)?;
    Ok((members, true))
}

fn evaluate_archive_hits(
    preset: &SearchPreset,
    archive_path: &Path,
    archive_tags: &[String],
    members: &[ArchiveMember],
) -> Vec<ArchiveHit> {
    members
        .iter()
        .filter(|m| archive_index::matches_member_preset(preset, archive_path, archive_tags, m))
        .map(|m| ArchiveHit {
            archive_path: archive_path.to_path_buf(),
            member_index: m.member_index,
            member_path: m.member_path.clone(),
            page_num: m.page_num,
        })
        .collect()
}

/// Incrementally refresh `preset` using per-directory `mtime` watermarks and
/// per-archive `(mtime, size)` watermarks.
///
/// Directories whose `mtime` has not changed since the last scan are skipped
/// (unless `force` is `true`), while subdirectories are still walked because a
/// directory's `mtime` only changes when its direct entries change.
pub fn incremental_refresh_preset(
    app: &App,
    store: &PoolStore,
    preset: &SearchPreset,
    force: bool,
    cancel: &CancelToken,
) -> anyhow::Result<RefreshReport> {
    let mut report = RefreshReport::default();
    if !preset.root_path.exists() {
        let existing = store.preset_paths(&preset.preset_id)?;
        report.pruned = store.prune_paths(&preset.preset_id, &existing)?;
        store.mark_refreshed(&preset.preset_id)?;
        return Ok(report);
    }

    let watermarks = store.dir_watermarks(&preset.preset_id)?;
    let needs_tags = !preset.include_tags.is_empty() || !preset.exclude_tags.is_empty();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut dir_stack: Vec<PathBuf> = vec![preset.root_path.clone()];

    while let Some(dir) = dir_stack.pop() {
        if cancel.is_cancelled() {
            return Ok(report);
        }
        let Ok(dir_meta) = std::fs::metadata(&dir) else {
            continue;
        };
        if !dir_meta.is_dir() {
            continue;
        }
        seen_dirs.insert(dir.clone());
        let dir_mtime = mtime_secs_of(&dir_meta);
        let unchanged = !force && watermarks.get(&dir).copied() == Some(dir_mtime);

        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut matched_items: Vec<PoolItem> = Vec::new();
        let mut archive_hits_to_save: Vec<(PathBuf, Vec<ArchiveHit>)> = Vec::new();
        for entry in entries.flatten() {
            if cancel.is_cancelled() {
                return Ok(report);
            }
            let path = entry.path();
            if !preset.include_hidden && is_hidden_under(&path, &preset.root_path) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                dir_stack.push(path);
                continue;
            }
            if unchanged {
                continue;
            }
            let Some(item) = item_from_path(app, &path, needs_tags) else {
                continue;
            };
            let direct_match = matches_preset(preset, &item.path, &item.tags);
            if archive_index::is_archive_path(&item.path) {
                let (members, scanned) = ensure_archive_members(
                    store,
                    &item.path,
                    item.mtime_secs,
                    item.size,
                    force,
                    cancel,
                )?;
                if scanned {
                    report.archives_scanned += 1;
                } else {
                    report.archives_skipped += 1;
                }
                let hits = evaluate_archive_hits(preset, &item.path, &item.tags, &members);
                let has_hits = !hits.is_empty();
                archive_hits_to_save.push((item.path.clone(), hits));
                if direct_match || has_hits {
                    matched_items.push(item);
                }
            } else if direct_match {
                matched_items.push(item);
            }
        }

        if unchanged {
            report.dirs_skipped += 1;
        } else {
            report.dirs_scanned += 1;
            let (added, removed) =
                store.replace_dir_items(&preset.preset_id, &dir, dir_mtime, &matched_items)?;
            for (arch_path, hits) in archive_hits_to_save {
                store.replace_preset_archive_hits(&preset.preset_id, &arch_path, &hits)?;
            }
            report.added += added;
            report.removed += removed;
        }
    }

    let stale_dirs: Vec<PathBuf> = watermarks
        .keys()
        .filter(|dir| !seen_dirs.contains(*dir))
        .cloned()
        .collect();
    report.removed += store.remove_stale_dirs(&preset.preset_id, &stale_dirs)?;

    // Lightweight liveness check on existing pool paths (catches out-of-band deletions).
    let missing: Vec<PathBuf> = store
        .preset_paths(&preset.preset_id)?
        .into_iter()
        .filter(|p| !p.exists())
        .collect();
    report.pruned = store.prune_paths(&preset.preset_id, &missing)?;
    store.mark_refreshed(&preset.preset_id)?;
    Ok(report)
}

/// Incrementally reconcile specific filesystem changes reported by Skwir's
/// operation executor. Returns the IDs of presets whose pools changed.
pub fn reconcile_changes(
    app: &App,
    store: &PoolStore,
    changed_paths: &[PathBuf],
    moves: &[(PathBuf, Option<PathBuf>)],
) -> anyhow::Result<Vec<String>> {
    let presets = store.list_presets()?;
    if presets.is_empty() {
        return Ok(Vec::new());
    }
    let mut affected: HashSet<String> = HashSet::new();
    let mut to_eval: Vec<PathBuf> = changed_paths.to_vec();

    for (from, to) in moves {
        for preset_id in store.remove_path(from)? {
            affected.insert(preset_id);
        }
        if let Some(dest) = to {
            to_eval.push(dest.clone());
        }
    }

    to_eval.sort();
    to_eval.dedup();

    let cancel = CancelToken::new();
    let mut tag_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
    for path in to_eval {
        let candidates: Vec<&SearchPreset> = presets
            .iter()
            .filter(|p| path.starts_with(&p.root_path))
            .collect();
        if candidates.is_empty() {
            continue;
        }
        if !path.exists() {
            for preset_id in store.remove_path(&path)? {
                affected.insert(preset_id);
            }
            continue;
        }
        let needs_tags = candidates
            .iter()
            .any(|p| !p.include_tags.is_empty() || !p.exclude_tags.is_empty());
        let Some(mut item) = item_from_path(app, &path, false) else {
            continue;
        };
        if needs_tags {
            let tags = tag_cache
                .entry(path.clone())
                .or_insert_with(|| app.notes.read_path(&path, &app.notes.policy()).tag_names())
                .clone();
            item.tags = tags;
        }
        let archive_members = if archive_index::is_archive_path(&item.path) {
            Some(
                ensure_archive_members(
                    store,
                    &item.path,
                    item.mtime_secs,
                    item.size,
                    false,
                    &cancel,
                )?
                .0,
            )
        } else {
            None
        };
        let mut matched = Vec::new();
        let mut unmatched = Vec::new();
        let mut hits_updates: Vec<(String, Vec<ArchiveHit>)> = Vec::new();
        for preset in candidates {
            let direct = matches_preset(preset, &item.path, &item.tags);
            let hits = archive_members
                .as_deref()
                .map(|m| evaluate_archive_hits(preset, &item.path, &item.tags, m))
                .unwrap_or_default();
            if direct || !hits.is_empty() {
                matched.push(preset.preset_id.clone());
                affected.insert(preset.preset_id.clone());
            } else {
                unmatched.push(preset.preset_id.clone());
                affected.insert(preset.preset_id.clone());
            }
            if archive_members.is_some() {
                hits_updates.push((preset.preset_id.clone(), hits));
            }
        }
        store.reconcile_item(&item, &matched, &unmatched)?;
        for (preset_id, hits) in hits_updates {
            store.replace_preset_archive_hits(&preset_id, &item.path, &hits)?;
        }
    }

    Ok(affected.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::app::AppConfig;

    #[test]
    fn incremental_refresh_skips_unchanged_dirs_and_picks_up_new_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("lib");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let a = root.join("alpha_01.avif");
        let b = sub.join("alpha_02.png");
        let c = sub.join("beta.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        std::fs::write(&c, b"c").unwrap();

        let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
        let store = PoolStore::open_in_memory().unwrap();
        let preset = SearchPreset {
            preset_id: "alpha-images".into(),
            name: "Alpha 图片".into(),
            root_path: root.clone(),
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            name_contains: "alpha".into(),
            extensions: vec!["avif".into(), "png".into()],
            include_hidden: false,
            last_refresh_at: 0,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_preset(&preset).unwrap();

        let cancel = CancelToken::new();
        let first = incremental_refresh_preset(&app, &store, &preset, false, &cancel).unwrap();
        assert_eq!(first.dirs_scanned, 2);
        assert_eq!(first.dirs_skipped, 0);
        assert_eq!(first.added, 2);
        assert_eq!(store.preset_paths("alpha-images").unwrap().len(), 2);

        // Second run without changes skips both directories via mtime watermarks.
        let second = incremental_refresh_preset(&app, &store, &preset, false, &cancel).unwrap();
        assert_eq!(second.dirs_scanned, 0);
        assert_eq!(second.dirs_skipped, 2);
        assert_eq!(second.added, 0);

        // Incremental single-path reconciliation adds a new matching file immediately.
        let d = sub.join("alpha_03.avif");
        std::fs::write(&d, b"d").unwrap();
        let affected = reconcile_changes(&app, &store, std::slice::from_ref(&d), &[]).unwrap();
        assert_eq!(affected, ["alpha-images"]);
        assert_eq!(store.preset_paths("alpha-images").unwrap().len(), 3);

        // Removing the file reconciles it out immediately.
        std::fs::remove_file(&d).unwrap();
        let affected = reconcile_changes(&app, &store, &[], &[(d, None)]).unwrap();
        assert_eq!(affected, ["alpha-images"]);
        assert_eq!(store.preset_paths("alpha-images").unwrap().len(), 2);
    }

    #[test]
    fn refresh_indexes_tar_archive_per_page_tags_and_skips_unchanged_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("manga");
        std::fs::create_dir_all(&root).unwrap();

        // Build a minimal tar archive containing 3 images + TagSpaces .ts sidecars.
        let src = tmp.path().join("src_book");
        std::fs::create_dir_all(src.join(".ts")).unwrap();
        std::fs::write(src.join("001.png"), b"img1").unwrap();
        std::fs::write(src.join("002.png"), b"img2").unwrap();
        std::fs::write(src.join("003.png"), b"img3").unwrap();
        std::fs::write(
            src.join(".ts/001.png.json"),
            br#"{"tags":[{"title":"alpha"}]}"#,
        )
        .unwrap();
        std::fs::write(
            src.join(".ts/002.png.json"),
            br#"{"tags":[{"title":"beta"}]}"#,
        )
        .unwrap();
        std::fs::write(
            src.join(".ts/003.png.json"),
            br#"{"tags":[{"title":"alpha"},{"title":"beta"}]}"#,
        )
        .unwrap();

        let archive_path = root.join("vol01.tar");
        let status = skwir_platform::process::command("tar")
            .arg("-cf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .status()
            .expect("tar command available");
        assert!(status.success());

        let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
        let store = PoolStore::open_in_memory().unwrap();
        let preset = SearchPreset {
            preset_id: "combo".into(),
            name: "Alpha+Beta".into(),
            root_path: root.clone(),
            include_tags: vec!["alpha".into(), "beta".into()],
            exclude_tags: Vec::new(),
            name_contains: String::new(),
            extensions: Vec::new(),
            include_hidden: false,
            last_refresh_at: 0,
            created_at: 1,
            updated_at: 1,
        };
        store.upsert_preset(&preset).unwrap();

        let cancel = CancelToken::new();
        let report = incremental_refresh_preset(&app, &store, &preset, false, &cancel).unwrap();
        assert_eq!(report.archives_scanned, 1);
        assert_eq!(report.added, 1);
        assert_eq!(
            store.preset_paths("combo").unwrap(),
            vec![archive_path.clone()]
        );

        let hits = store
            .preset_archive_hits_for("combo", &archive_path)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].page_num, 3);
        assert!(hits[0].member_path.ends_with("003.png"));

        // The official match and the picture must describe the same page.
        use skwir_core::entry::{Entry, EntryId, EntryKind, Value, keys};
        use skwir_core::fields::{Matched, Part};
        let mut entry = Entry::new(EntryId::UNKNOWN, "vol01.tar", EntryKind::File);
        let (first, parts) = store.first_match("combo", &archive_path).unwrap().unwrap();
        archive_index::mark_match(&mut entry, first.page_num, parts);
        assert!(entry.metadata.value(keys::MATCHED_PICTURE).is_none());
        assert_eq!(Matched::of(&entry.metadata).unwrap().part, 3);
        archive_index::attach_matched_cover(&app, &mut entry, &first, parts, &cancel);
        let hit = Matched::of(&entry.metadata).unwrap();
        assert_eq!((hit.part, hit.parts, hit.kind), (3, 1, Part::Page));
        let Some(Value::List(picture)) = entry.metadata.value(keys::MATCHED_PICTURE) else {
            panic!("missing matched picture");
        };
        assert_eq!(picture.len(), 4);
        assert_eq!(
            std::fs::read(picture[0].as_str().unwrap()).unwrap(),
            b"img3"
        );
    }
}
