//! Extract matched archive pages along with their TagSpaces `.ts/*.json`
//! sidecars into a new sibling folder without modifying the source archive.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::anyhow;
use skwir_core::cancel::CancelToken;
use skwir_platform::archive;
use skwir_platform::inspection::limits::Bounds;
use skwir_plugin_search_pool::ArchiveHit;

fn normalize_rel(raw: &str) -> String {
    raw.replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_owned()
}

fn safe_rel_path(rel: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// Build the set of lowercase TagSpaces sidecar paths that belong to `matched_paths`:
/// - `dir/.ts/<filename>.json`
/// - `dir/.ts/tsm.json`
pub(crate) fn needed_sidecar_paths(matched_paths: &[String]) -> HashSet<String> {
    let mut wanted = HashSet::new();
    for raw in matched_paths {
        let norm = normalize_rel(raw);
        let (dir, name) = match norm.rsplit_once('/') {
            Some((d, n)) => (d, n),
            None => ("", norm.as_str()),
        };
        let ts_dir = if dir.is_empty() {
            ".ts".to_owned()
        } else {
            format!("{dir}/.ts")
        };
        wanted.insert(format!("{ts_dir}/{name}.json").to_ascii_lowercase());
        wanted.insert(format!("{ts_dir}/tsm.json").to_ascii_lowercase());
    }
    wanted
}

fn unique_dest_dir(archive_path: &Path) -> PathBuf {
    let parent = archive_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = archive_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "archive".to_owned());
    let base = parent.join(format!("{stem} (matched)"));
    if !base.exists() {
        return base;
    }
    for n in 2..=9999 {
        let candidate = parent.join(format!("{stem} (matched) {n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

/// Extract only the pages listed in `hits` plus their matching TagSpaces
/// `.ts/*.json` sidecars into a new sibling folder (`<stem> (matched)`).
///
/// Returns `(destination_dir, extracted_page_count)`.
pub fn copy_matched_pages_to_folder(
    archive_path: &Path,
    hits: &[ArchiveHit],
    cancel: &CancelToken,
) -> anyhow::Result<(PathBuf, usize)> {
    if hits.is_empty() {
        return Err(anyhow!("no matched pages to copy"));
    }
    let hit_indices: HashSet<u64> = hits.iter().map(|h| h.member_index).collect();
    let hit_paths: HashSet<String> = hits
        .iter()
        .map(|h| normalize_rel(&h.member_path).to_ascii_lowercase())
        .collect();
    let hit_raw_paths: Vec<String> = hits.iter().map(|h| h.member_path.clone()).collect();
    let sidecars = needed_sidecar_paths(&hit_raw_paths);

    let session = archive::Session::open(archive_path.to_path_buf(), cancel)?;
    let listing = session.list(Bounds::WHOLE, cancel)?;

    let mut wanted_members = Vec::new();
    let mut page_count = 0usize;
    for member in &listing.members {
        if !member.regular || member.encrypted {
            continue;
        }
        let norm_lower = normalize_rel(&member.name).to_ascii_lowercase();
        let is_page = hit_indices.contains(&member.index) || hit_paths.contains(&norm_lower);
        let is_sidecar = sidecars.contains(&norm_lower);
        if is_page || is_sidecar {
            if is_page {
                page_count += 1;
            }
            wanted_members.push(member.clone());
        }
    }

    if page_count == 0 {
        return Err(anyhow!("no matched archive members found"));
    }

    let dest_dir = unique_dest_dir(archive_path);
    fs::create_dir_all(&dest_dir)?;

    let mut write_err: Option<anyhow::Error> = None;
    session.read(&wanted_members, Bounds::WHOLE, cancel, |member, bytes| {
        if write_err.is_some() {
            return;
        }
        let norm = normalize_rel(&member.name);
        let Some(rel) = safe_rel_path(&norm) else {
            return;
        };
        let target = dest_dir.join(rel);
        if let Some(parent) = target.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            write_err = Some(err.into());
            return;
        }
        if let Err(err) = fs::write(&target, bytes) {
            write_err = Some(err.into());
        }
    })?;

    if let Some(err) = write_err {
        return Err(err);
    }

    Ok((dest_dir, page_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_sidecar_paths_for_root_and_nested_hits() {
        let wanted = needed_sidecar_paths(&[
            "./003.avif".to_owned(),
            "ch1/008.webp".to_owned(),
        ]);
        assert!(wanted.contains(".ts/003.avif.json"));
        assert!(wanted.contains(".ts/tsm.json"));
        assert!(wanted.contains("ch1/.ts/008.webp.json"));
        assert!(wanted.contains("ch1/.ts/tsm.json"));
    }

    #[test]
    fn rejects_parent_traversal_in_safe_rel_path() {
        assert!(safe_rel_path("../evil.png").is_none());
        assert!(safe_rel_path("/etc/passwd").is_none());
        assert_eq!(
            safe_rel_path("ch1/.ts/001.png.json"),
            Some(PathBuf::from("ch1/.ts/001.png.json"))
        );
    }
}
