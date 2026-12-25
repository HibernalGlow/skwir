//! Build `wulfperl::BookNavigation`-compatible JSON payloads from an embedded
//! Skwir pane snapshot so Rossi Reader's adjacent-book (上一本 / 下一本)
//! navigation respects the active directory's sorted order, hidden-file mode,
//! and smart folder penetration frames.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
struct BookFramePayload {
    directory: PathBuf,
    entry: PathBuf,
    self_terminal: bool,
}

impl BookFramePayload {
    fn to_json(&self) -> Value {
        json!({
            "directory": self.directory.to_string_lossy(),
            "entry": self.entry.to_string_lossy(),
            "self_terminal": self.self_terminal,
        })
    }
}

fn path_eq(left: &Path, right: &Path) -> bool {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

/// Construct a `wulfperl::BookNavigation`-compatible JSON string for an entry
/// opened from Skwir.
///
/// - `active_dir`: filesystem directory currently displayed in the active pane.
/// - `visible_entries`: sorted filesystem entry paths currently shown in the pane.
/// - `activated`: the entry the user clicked/activated (before penetration).
/// - `source`: the resolved book source passed to Rossi Reader (after penetration).
/// - `penetration_enabled`: whether folder penetration is enabled.
/// - `show_hidden_files`: whether hidden files are visible in the active pane.
pub fn build_book_navigation_json(
    active_dir: Option<&Path>,
    visible_entries: &[PathBuf],
    activated: &Path,
    source: &Path,
    penetration_enabled: bool,
    show_hidden_files: bool,
) -> String {
    let view = json!({
        "view_mode": "Compact",
        "sort_field": "Name",
        "sort_order": "Ascending",
        "shuffle_seed": 0,
        "entry_filter": "All",
        "directories_first": true,
        "show_hidden_files": show_hidden_files,
    });

    let matched_root = active_dir.filter(|_| !visible_entries.is_empty()).and_then(|dir| {
        let root_entry = visible_entries
            .iter()
            .find(|path| path_eq(path, activated))
            .or_else(|| {
                visible_entries
                    .iter()
                    .filter(|path| activated.starts_with(path))
                    .max_by_key(|path| path.components().count())
            })?;
        Some((dir, root_entry))
    });

    let (frames, root_entries) = if let Some((dir, root_entry)) = matched_root {
        let mut frames = vec![BookFramePayload {
            directory: dir.to_path_buf(),
            entry: root_entry.clone(),
            self_terminal: path_eq(root_entry, source) && source.is_dir(),
        }];
        append_relative_frames(&mut frames, root_entry, source);
        (frames, Some(visible_entries.to_vec()))
    } else if !path_eq(activated, source) && source.starts_with(activated) {
        let root_dir = activated.parent().unwrap_or(activated);
        let mut frames = vec![BookFramePayload {
            directory: root_dir.to_path_buf(),
            entry: activated.to_path_buf(),
            self_terminal: false,
        }];
        append_relative_frames(&mut frames, activated, source);
        (frames, None)
    } else {
        let frames = vec![BookFramePayload {
            directory: source.parent().unwrap_or(source).to_path_buf(),
            entry: source.to_path_buf(),
            self_terminal: source.is_dir(),
        }];
        (frames, None)
    };

    let frames_json: Vec<Value> = frames.iter().map(BookFramePayload::to_json).collect();
    let root_entries_json = match root_entries {
        Some(list) => Value::Array(
            list.into_iter()
                .map(|p| Value::String(p.to_string_lossy().into_owned()))
                .collect(),
        ),
        None => Value::Null,
    };

    let payload = json!({
        "source": source.to_string_lossy(),
        "frames": frames_json,
        "root_entries": root_entries_json,
        "view": view,
        "penetration": penetration_enabled,
    });

    serde_json::to_string(&payload).unwrap_or_default()
}

fn append_relative_frames(frames: &mut Vec<BookFramePayload>, root_entry: &Path, source: &Path) {
    if let Ok(relative) = source.strip_prefix(root_entry) {
        let mut directory = root_entry.to_path_buf();
        for part in relative.components() {
            let entry = directory.join(part);
            let self_terminal = path_eq(&entry, source) && source.is_dir();
            frames.push(BookFramePayload {
                directory,
                entry: entry.clone(),
                self_terminal,
            });
            directory = entry;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rossi_book_nav_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn builds_penetrated_frames_with_pane_root_entries() {
        let root = make_temp_dir("penetrated");
        let a = root.join("A");
        let nested = a.join("vol1");
        fs::create_dir_all(&nested).unwrap();
        let book = nested.join("chapter.cbz");
        fs::write(&book, b"zip").unwrap();
        let b = root.join("B");
        fs::create_dir_all(&b).unwrap();

        let entries = vec![b.clone(), a.clone()]; // intentionally reversed sort order
        let raw = build_book_navigation_json(Some(&root), &entries, &a, &book, true, true);
        let parsed: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(parsed["source"], book.to_string_lossy().as_ref());
        assert_eq!(parsed["penetration"], true);
        assert_eq!(parsed["view"]["show_hidden_files"], true);
        assert_eq!(parsed["view"]["view_mode"], "Compact");

        let root_entries = parsed["root_entries"].as_array().unwrap();
        assert_eq!(root_entries.len(), 2);
        assert_eq!(root_entries[0], b.to_string_lossy().as_ref());
        assert_eq!(root_entries[1], a.to_string_lossy().as_ref());

        let frames = parsed["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["directory"], root.to_string_lossy().as_ref());
        assert_eq!(frames[0]["entry"], a.to_string_lossy().as_ref());
        assert_eq!(frames[0]["self_terminal"], false);
        assert_eq!(frames[1]["directory"], a.to_string_lossy().as_ref());
        assert_eq!(frames[1]["entry"], nested.to_string_lossy().as_ref());
        assert_eq!(frames[2]["directory"], nested.to_string_lossy().as_ref());
        assert_eq!(frames[2]["entry"], book.to_string_lossy().as_ref());
        assert_eq!(frames[2]["self_terminal"], false);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn terminal_directory_marks_self_terminal_true() {
        let root = make_temp_dir("terminal_dir");
        let comic = root.join("Comic");
        fs::create_dir_all(&comic).unwrap();

        let entries = vec![comic.clone()];
        let raw = build_book_navigation_json(Some(&root), &entries, &comic, &comic, true, false);
        let parsed: Value = serde_json::from_str(&raw).unwrap();

        let frames = parsed["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["self_terminal"], true);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_listing_falls_back_without_root_entries_preserving_penetration_chain() {
        let root = make_temp_dir("fallback");
        let a = root.join("Series");
        let leaf = a.join("Ch01");
        fs::create_dir_all(&leaf).unwrap();

        let raw = build_book_navigation_json(None, &[], &a, &leaf, true, false);
        let parsed: Value = serde_json::from_str(&raw).unwrap();

        assert!(parsed["root_entries"].is_null());
        let frames = parsed["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["entry"], a.to_string_lossy().as_ref());
        assert_eq!(frames[1]["entry"], leaf.to_string_lossy().as_ref());
        assert_eq!(frames[1]["self_terminal"], true);

        let _ = fs::remove_dir_all(&root);
    }
}
