//! Build `wulfperl::BookNavigation`-compatible JSON payloads from an embedded
//! Skwir pane snapshot so Rossi Reader's adjacent-book (上一本 / 下一本)
//! navigation respects the active directory's sorted order, hidden-file mode,
//! and smart folder penetration frames.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::rossi_penetration::is_image_path;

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

fn path_key(path: &Path) -> String {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        path.to_string_lossy().to_ascii_lowercase()
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// Normalize virtual/search-result entries into book-level paths while
/// preserving their first-seen display order: loose image hits promote to
/// their containing directory (matching Rossi's reader source) and duplicates
/// are collapsed.
fn normalize_virtual_entries(visible_entries: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::with_capacity(visible_entries.len());
    let mut normalized = Vec::with_capacity(visible_entries.len());
    for entry in visible_entries {
        let candidate = if !entry.is_dir() && is_image_path(entry) {
            entry.parent().unwrap_or(entry).to_path_buf()
        } else {
            entry.clone()
        };
        if seen.insert(path_key(&candidate)) {
            normalized.push(candidate);
        }
    }
    normalized
}

fn find_root_entry<'a>(
    entries: &'a [PathBuf],
    activated: &Path,
    source: &Path,
) -> Option<&'a PathBuf> {
    entries
        .iter()
        .find(|path| path_eq(path, activated))
        .or_else(|| entries.iter().find(|path| path_eq(path, source)))
        .or_else(|| {
            entries
                .iter()
                .filter(|path| activated.starts_with(path))
                .max_by_key(|path| path.components().count())
        })
}

/// Construct a `wulfperl::BookNavigation`-compatible JSON string for an entry
/// opened from Skwir.
///
/// - `active_dir`: filesystem directory currently displayed in the active pane,
///   or `None` for virtual views such as search results (`query:...`) and tags.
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

    let matched = if visible_entries.is_empty() {
        None
    } else if let Some(dir) = active_dir {
        // Opening a loose image inside `dir` promotes `source` to `dir` itself;
        // `visible_entries` are pages inside `source`, not sibling books.
        if path_eq(source, dir) {
            None
        } else {
            find_root_entry(visible_entries, activated, source).map(|root_entry| {
                (
                    dir.to_path_buf(),
                    root_entry.clone(),
                    visible_entries.to_vec(),
                )
            })
        }
    } else {
        // Search results, tag views, and other virtual collections carry no
        // single backing directory; preserve their exact visible order as
        // `root_entries` so Rossi navigates through the collected results.
        let normalized = normalize_virtual_entries(visible_entries);
        find_root_entry(&normalized, activated, source)
            .cloned()
            .map(|root_entry| {
                let root_dir = root_entry.parent().unwrap_or(&root_entry).to_path_buf();
                (root_dir, root_entry, normalized)
            })
    };

    let (frames, root_entries) = if let Some((dir, root_entry, entries)) = matched {
        let mut frames = vec![BookFramePayload {
            directory: dir,
            entry: root_entry.clone(),
            self_terminal: path_eq(&root_entry, source) && source.is_dir(),
        }];
        append_relative_frames(&mut frames, &root_entry, source);
        (frames, Some(entries))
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

    #[test]
    fn virtual_search_results_preserve_order_without_active_dir() {
        let root = make_temp_dir("search_results");
        let dir_a = root.join("AuthorA");
        let dir_b = root.join("AuthorB");
        let series = dir_b.join("Series");
        let vol1 = series.join("Vol1");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&vol1).unwrap();
        let book_a = dir_a.join("first.cbz");
        let book_b = vol1.join("ch01.cbz");
        let book_c = dir_a.join("third.cbz");
        fs::write(&book_a, b"zip").unwrap();
        fs::write(&book_b, b"zip").unwrap();
        fs::write(&book_c, b"zip").unwrap();

        // Cross-folder search order: third -> Series (penetrated to ch01) -> first
        let entries = vec![book_c.clone(), series.clone(), book_a.clone()];
        let raw = build_book_navigation_json(None, &entries, &series, &book_b, true, false);
        let parsed: Value = serde_json::from_str(&raw).unwrap();

        let root_entries = parsed["root_entries"].as_array().unwrap();
        assert_eq!(root_entries.len(), 3);
        assert_eq!(root_entries[0], book_c.to_string_lossy().as_ref());
        assert_eq!(root_entries[1], series.to_string_lossy().as_ref());
        assert_eq!(root_entries[2], book_a.to_string_lossy().as_ref());

        let frames = parsed["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["directory"], dir_b.to_string_lossy().as_ref());
        assert_eq!(frames[0]["entry"], series.to_string_lossy().as_ref());
        assert_eq!(frames[1]["entry"], vol1.to_string_lossy().as_ref());
        assert_eq!(frames[2]["entry"], book_b.to_string_lossy().as_ref());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn virtual_search_results_promote_and_dedupe_loose_images() {
        let root = make_temp_dir("search_images");
        let book1 = root.join("Book1");
        let book2 = root.join("Book2");
        fs::create_dir_all(&book1).unwrap();
        fs::create_dir_all(&book2).unwrap();
        let img1a = book1.join("001.jpg");
        let img1b = book1.join("002.jpg");
        let img2 = book2.join("cover.png");
        let arch = root.join("Book3.cbz");
        fs::write(&img1a, b"jpg").unwrap();
        fs::write(&img1b, b"jpg").unwrap();
        fs::write(&img2, b"png").unwrap();
        fs::write(&arch, b"zip").unwrap();

        let entries = vec![img1a.clone(), img1b, arch.clone(), img2];
        let raw = build_book_navigation_json(None, &entries, &img1a, &book1, true, false);
        let parsed: Value = serde_json::from_str(&raw).unwrap();

        let root_entries = parsed["root_entries"].as_array().unwrap();
        assert_eq!(root_entries.len(), 3);
        assert_eq!(root_entries[0], book1.to_string_lossy().as_ref());
        assert_eq!(root_entries[1], arch.to_string_lossy().as_ref());
        assert_eq!(root_entries[2], book2.to_string_lossy().as_ref());

        let frames = parsed["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["entry"], book1.to_string_lossy().as_ref());
        assert_eq!(frames[0]["self_terminal"], true);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn normal_directory_loose_image_does_not_treat_pages_as_root_entries() {
        let root = make_temp_dir("dir_image");
        let book = root.join("Book1");
        fs::create_dir_all(&book).unwrap();
        let p1 = book.join("001.jpg");
        let p2 = book.join("002.jpg");
        fs::write(&p1, b"jpg").unwrap();
        fs::write(&p2, b"jpg").unwrap();

        let entries = vec![p1.clone(), p2];
        let raw = build_book_navigation_json(Some(&book), &entries, &p1, &book, true, false);
        let parsed: Value = serde_json::from_str(&raw).unwrap();

        assert!(parsed["root_entries"].is_null());
        let frames = parsed["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["directory"], root.to_string_lossy().as_ref());
        assert_eq!(frames[0]["entry"], book.to_string_lossy().as_ref());
        assert_eq!(frames[0]["self_terminal"], true);

        let _ = fs::remove_dir_all(&root);
    }
}
