use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::parser::rating_half_to_json;
use crate::store::{IndexStore, StoredEntry};

const MAX_FULLTEXT_BYTES: u64 = 1024 * 1024;
const FULLTEXT_EXTS: &[&str] = &["txt", "md", "markdown", "json", "toml", "yaml", "yml", "csv", "log"];
const TS_SPECIAL_FILES: &[&str] = &["tsm.json", "tsi.json", "tsl.json", "tsft.jsonl"];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub root_path: String,
    pub orphan_sidecars: Vec<String>,
    pub corrupt_sidecars: Vec<String>,
    pub missing_indexed_paths: Vec<String>,
    pub tsi_exists: bool,
    pub tsi_entry_count: Option<usize>,
}

/// Emit standard TagSpaces `.ts/tsi.json` containing strictly physical entries (never virtual archive paths).
pub fn emit_tsi_json(root: &Path, physical_entries: &[StoredEntry]) -> Result<()> {
    let ts_dir = root.join(".ts");
    fs::create_dir_all(&ts_dir)
        .with_context(|| format!("failed to create {}", ts_dir.display()))?;

    let mut out = Vec::with_capacity(physical_entries.len());
    for e in physical_entries {
        let tags_json: Vec<Value> = e
            .tags
            .iter()
            .map(|t| json!({ "title": t, "type": "sidecar" }))
            .collect();
        let mut meta = serde_json::Map::new();
        if let Some(id) = &e.sidecar_id {
            meta.insert("id".into(), Value::String(id.clone()));
        }
        if let Some(desc) = &e.description {
            meta.insert("description".into(), Value::String(desc.clone()));
        }
        if let Some(r) = e.rating_half.and_then(rating_half_to_json) {
            meta.insert("rating".into(), r);
        }
        if !tags_json.is_empty() {
            meta.insert("tags".into(), Value::Array(tags_json.clone()));
        }

        let mut item = serde_json::Map::new();
        item.insert("name".into(), Value::String(e.name.clone()));
        item.insert("isFile".into(), Value::Bool(!e.is_dir));
        item.insert("path".into(), Value::String(e.rel_path.clone()));
        item.insert("size".into(), Value::from(e.size_bytes));
        item.insert("lmdt".into(), Value::from(e.mtime_ns / 1_000_000));
        item.insert("tags".into(), Value::Array(tags_json));
        if !meta.is_empty() {
            item.insert("meta".into(), Value::Object(meta));
        }
        out.push(Value::Object(item));
    }

    let tmp_path = ts_dir.join(".tsi.json.tmp");
    let final_path = ts_dir.join("tsi.json");
    let bytes = serde_json::to_vec_pretty(&out)?;
    fs::write(&tmp_path, bytes)?;
    fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// Emit optional TagSpaces `.ts/tsft.jsonl` full-text index for small plain-text physical files.
pub fn emit_tsft_jsonl(root: &Path, physical_entries: &[StoredEntry]) -> Result<()> {
    let ts_dir = root.join(".ts");
    fs::create_dir_all(&ts_dir)?;
    let mut lines = String::new();
    for e in physical_entries {
        if e.is_dir || !FULLTEXT_EXTS.contains(&e.ext.as_str()) {
            continue;
        }
        if (e.size_bytes as u64) > MAX_FULLTEXT_BYTES {
            continue;
        }
        let abs = root.join(&e.rel_path);
        if let Ok(text) = fs::read_to_string(&abs) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let obj = json!({
                    "path": e.rel_path,
                    "text": trimmed,
                });
                lines.push_str(&obj.to_string());
                lines.push('\n');
            }
        }
    }
    let tmp_path = ts_dir.join(".tsft.jsonl.tmp");
    let final_path = ts_dir.join("tsft.jsonl");
    fs::write(&tmp_path, lines)?;
    fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// Strictly read-only verification of `.ts/` sidecars, `tsi.json`, and SQLite entries.
pub fn verify_root(store: &IndexStore, root: &Path) -> Result<VerifyReport> {
    let canon_root = fs::canonicalize(root)
        .with_context(|| format!("root directory does not exist: {}", root.display()))?;
    let root_str = canon_root.to_string_lossy().into_owned();
    let mut report = VerifyReport {
        root_path: root_str.clone(),
        ..Default::default()
    };

    // Walk filesystem to find orphan or corrupt `.ts/*.json` files (never deleting anything).
    let mut stack = vec![(canon_root.clone(), String::new())];
    while let Some((abs_dir, rel_dir)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&abs_dir) else {
            continue;
        };
        let mut physical_names: HashSet<String> = HashSet::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".ts" || name == ".git" {
                continue;
            }
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let next_rel = if rel_dir.is_empty() {
                    name.clone()
                } else {
                    format!("{rel_dir}/{name}")
                };
                stack.push((entry.path(), next_rel));
            }
            physical_names.insert(name);
        }

        let ts_dir = abs_dir.join(".ts");
        if let Ok(ts_rd) = fs::read_dir(&ts_dir) {
            for ts_entry in ts_rd.flatten() {
                let name = ts_entry.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".json") {
                    continue;
                }
                let rel_sidecar = if rel_dir.is_empty() {
                    format!(".ts/{name}")
                } else {
                    format!("{rel_dir}/.ts/{name}")
                };
                if let Ok(bytes) = fs::read(ts_entry.path()) {
                    if serde_json::from_slice::<Value>(&bytes).is_err() {
                        report.corrupt_sidecars.push(rel_sidecar.clone());
                    }
                }
                if TS_SPECIAL_FILES.contains(&name.as_str()) {
                    continue;
                }
                if let Some(target) = name.strip_suffix(".json")
                    && !physical_names.contains(target)
                {
                    report.orphan_sidecars.push(rel_sidecar);
                }
            }
        }
    }

    if let Some(root_id) = store.get_root_id(&root_str)? {
        for e in store.list_physical_entries(root_id)? {
            if !canon_root.join(&e.rel_path).exists() {
                report.missing_indexed_paths.push(e.rel_path);
            }
        }
    }

    let tsi_path = canon_root.join(".ts/tsi.json");
    if tsi_path.is_file() {
        report.tsi_exists = true;
        if let Ok(bytes) = fs::read(&tsi_path)
            && let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(&bytes)
        {
            report.tsi_entry_count = Some(arr.len());
        }
    }

    report.orphan_sidecars.sort();
    report.corrupt_sidecars.sort();
    report.missing_indexed_paths.sort();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::{ScanOptions, scan_root};

    #[test]
    fn verify_reports_orphan_and_corrupt_sidecars_without_deleting() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".ts")).unwrap();
        fs::write(tmp.path().join("keep.png"), b"ok").unwrap();
        fs::write(tmp.path().join(".ts/ghost.png.json"), r#"{"tags":[]}"#).unwrap();
        fs::write(tmp.path().join(".ts/keep.png.json"), b"{bad").unwrap();

        let mut store = IndexStore::open_in_memory().unwrap();
        scan_root(
            &mut store,
            tmp.path(),
            &ScanOptions {
                emit_tsi: true,
                ..Default::default()
            },
        )
        .unwrap();

        let report = verify_root(&store, tmp.path()).unwrap();
        assert_eq!(report.orphan_sidecars, vec![".ts/ghost.png.json"]);
        assert_eq!(report.corrupt_sidecars, vec![".ts/keep.png.json"]);
        assert!(report.tsi_exists);
        assert_eq!(report.tsi_entry_count, Some(1));
        // Read-only guarantee: orphan file still exists on disk.
        assert!(tmp.path().join(".ts/ghost.png.json").exists());
    }
}
