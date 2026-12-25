//! Route a selected local source and page hint to the host reader.
use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Maximum penetration recursion depth (matches Rossi / mImageViewer).
pub const MAX_PENETRATION_DEPTH: usize = 8;

/// Default penetration depth limit when enabled.
pub const DEFAULT_PENETRATION_DEPTH: usize = 8;

/// Archive extensions recognized by Rossi / mImageViewer + Skwir libarchive.
const ARCHIVE_EXTENSIONS: &[&str] = &["zip", "cbz", "rar", "cbr", "7z", "cb7", "lzh", "lha"];

/// Image extensions recognized as reader pages (aligned with `wulfperl::page_order`).
const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "apng", "webp", "wbp", "gif", "avif", "jxl", "bmp", "heic", "heif",
    "tif", "tiff",
];

/// Video extensions recognized as reader media (aligned with `wulfperl::page_order`).
const VIDEO_EXTENSIONS: &[&str] = &[
    "3g2", "3gp", "avi", "flv", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "nov", "ogg", "ogv",
    "webm", "wmv",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveAction {
    /// Open archive directly in Rossi Reader.
    OpenInReader,
    /// Browse archive contents virtually inside Skwir via `archive:`.
    BrowseVirtual,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PenetrationResult {
    /// Terminal readable source: either a leaf/mixed media directory or a single archive file.
    Terminal(PathBuf),
    /// Normal directory with multiple branches — enter normally.
    Branch(PathBuf),
    /// Empty directory — enter normally.
    Empty(PathBuf),
    /// Depth limit or symlink cycle hit — stop penetrating and enter normally.
    Blocked(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenDecision {
    /// Open the resolved directory or archive in Rossi Reader (optionally at a specific page).
    OpenInReader {
        source: PathBuf,
        initial_page_name: Option<String>,
        penetrated_from: Option<PathBuf>,
    },
    /// Browse an archive virtually using Skwir's `archive:` LocationProvider.
    BrowseArchive { archive_path: PathBuf },
    /// Navigate Skwir into a directory (e.g., force_enter or non-terminal branch).
    NavigateDir(PathBuf),
    /// Not a Rossi media/archive/penetrable target; let Skwir handle it normally.
    PassThrough,
}

pub fn extension_lower(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
}

pub fn is_archive_path(path: &Path) -> bool {
    extension_lower(path).is_some_and(|ext| ARCHIVE_EXTENSIONS.contains(&ext.as_str()))
}

pub fn is_image_path(path: &Path) -> bool {
    extension_lower(path).is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.as_str()))
}

pub fn is_video_path(path: &Path) -> bool {
    extension_lower(path).is_some_and(|ext| VIDEO_EXTENSIONS.contains(&ext.as_str()))
}

pub fn is_media_path(path: &Path) -> bool {
    is_image_path(path) || is_video_path(path)
}

/// Natural filename comparison (e.g. `page2.jpg` < `page10.jpg`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();

    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ac), Some(&bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an = String::new();
                while let Some(&c) = ai.peek() {
                    if c.is_ascii_digit() {
                        an.push(c);
                        ai.next();
                    } else {
                        break;
                    }
                }
                let mut bn = String::new();
                while let Some(&c) = bi.peek() {
                    if c.is_ascii_digit() {
                        bn.push(c);
                        bi.next();
                    } else {
                        break;
                    }
                }
                let at = an.trim_start_matches('0');
                let bt = bn.trim_start_matches('0');
                let ord = at.len().cmp(&bt.len()).then_with(|| at.cmp(bt));
                if ord != Ordering::Equal {
                    return ord;
                }
                let len_ord = an.len().cmp(&bn.len());
                if len_ord != Ordering::Equal {
                    return len_ord;
                }
            }
            (Some(_), Some(_)) => {
                let ac = ai.next().unwrap().to_ascii_lowercase();
                let bc = bi.next().unwrap().to_ascii_lowercase();
                let ord = ac.cmp(&bc);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') || name.eq_ignore_ascii_case("thumbs.db") || name == "__MACOSX"
}

/// Evaluate Rossi / mImageViewer folder penetration starting at `dir`.
pub fn resolve_penetration(dir: &Path, max_depth: usize) -> PenetrationResult {
    let mut visited = HashSet::new();
    judge_penetration(dir, 0, max_depth.min(MAX_PENETRATION_DEPTH), &mut visited)
}

fn judge_penetration(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> PenetrationResult {
    if depth > max_depth || depth >= MAX_PENETRATION_DEPTH {
        return PenetrationResult::Blocked(dir.to_path_buf());
    }
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return PenetrationResult::Blocked(dir.to_path_buf());
    }

    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return PenetrationResult::Blocked(dir.to_path_buf());
    };

    // Only the sole candidate can ever be opened. Keep memory bounded even
    // when this directory contains an entire photo library.
    let mut child = None;
    let mut archive = None;
    let mut directories = 0;
    let mut archives = 0;
    let mut media = 0;
    let mut seen = false;

    for entry in read_dir.flatten() {
        let name = entry.file_name();
        if is_hidden_name(&name.to_string_lossy()) {
            continue;
        }
        // Reuse the directory record and only follow links when necessary.
        let Ok(kind) = entry.file_type().and_then(|kind| {
            if kind.is_symlink() {
                std::fs::metadata(entry.path()).map(|m| m.file_type())
            } else {
                Ok(kind)
            }
        }) else {
            continue;
        };
        if kind.is_dir() {
            directories += 1;
            if directories == 1 {
                child = Some(entry.path());
            }
        } else if kind.is_file() {
            let name = Path::new(&name);
            if is_archive_path(name) {
                archives += 1;
                if archives == 1 {
                    archive = Some(entry.path());
                }
            } else if is_media_path(name) {
                media += 1;
            }
        } else {
            continue;
        }
        seen = true;
        // This rule has priority regardless of the remaining directory entries.
        if directories != 0 && media >= 2 {
            return PenetrationResult::Terminal(dir.to_path_buf());
        }
    }

    if !seen {
        return PenetrationResult::Empty(dir.to_path_buf());
    }
    // Match Rossi's file_manager::listing::judge_penetration. Multiple
    // archives always leave the choice to the reader, even a same-name one.
    if directories == 0
        && archives == 1
        && let Some(path) = archive
    {
        return PenetrationResult::Terminal(path);
    }
    if directories == 0 && archives == 0 && media != 0 {
        return PenetrationResult::Terminal(dir.to_path_buf());
    }
    if directories == 1
        && archives == 0
        && let Some(child) = child
    {
        if depth >= max_depth {
            return PenetrationResult::Blocked(dir.to_path_buf());
        }
        return judge_penetration(&child, depth + 1, max_depth, visited);
    }

    PenetrationResult::Branch(dir.to_path_buf())
}

/// Decide what happens when the user activates a filesystem path inside Skwir.
pub fn decide_filesystem_open(
    path: &Path,
    penetration_enabled: bool,
    archive_action: ArchiveAction,
    force_enter: bool,
) -> OpenDecision {
    let Ok(meta) = std::fs::metadata(path) else {
        return OpenDecision::PassThrough;
    };

    if meta.is_dir() {
        if force_enter || !penetration_enabled {
            return OpenDecision::NavigateDir(path.to_path_buf());
        }
        return match resolve_penetration(path, DEFAULT_PENETRATION_DEPTH) {
            PenetrationResult::Terminal(target) => {
                if is_archive_path(&target) && archive_action == ArchiveAction::BrowseVirtual {
                    OpenDecision::BrowseArchive {
                        archive_path: target,
                    }
                } else {
                    OpenDecision::OpenInReader {
                        source: target,
                        initial_page_name: None,
                        penetrated_from: Some(path.to_path_buf()),
                    }
                }
            }
            PenetrationResult::Branch(_)
            | PenetrationResult::Empty(_)
            | PenetrationResult::Blocked(_) => OpenDecision::NavigateDir(path.to_path_buf()),
        };
    }

    if meta.is_file() {
        if is_archive_path(path) {
            if force_enter || archive_action == ArchiveAction::BrowseVirtual {
                return OpenDecision::BrowseArchive {
                    archive_path: path.to_path_buf(),
                };
            }
            return OpenDecision::OpenInReader {
                source: path.to_path_buf(),
                initial_page_name: None,
                penetrated_from: None,
            };
        }
        if is_image_path(path) {
            if let Some(parent) = path.parent() {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                return OpenDecision::OpenInReader {
                    source: parent.to_path_buf(),
                    initial_page_name: name,
                    penetrated_from: None,
                };
            }
        }
        if is_video_path(path) {
            return OpenDecision::OpenInReader {
                source: path.to_path_buf(),
                initial_page_name: None,
                penetrated_from: None,
            };
        }
    }

    OpenDecision::PassThrough
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rossi_penetration_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn penetrates_single_subfolder_chain_to_leaf_media() {
        let root = make_temp_dir("chain");
        let leaf = root.join("artist").join("vol1");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("001.jpg"), b"fake").unwrap();
        fs::write(leaf.join("002.jpg"), b"fake").unwrap();

        assert_eq!(
            resolve_penetration(&root, DEFAULT_PENETRATION_DEPTH),
            PenetrationResult::Terminal(leaf.clone())
        );

        let decision = decide_filesystem_open(&root, true, ArchiveAction::OpenInReader, false);
        assert_eq!(
            decision,
            OpenDecision::OpenInReader {
                source: leaf,
                initial_page_name: None,
                penetrated_from: Some(root.clone()),
            }
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn penetrates_single_archive_with_cover_image() {
        let root = make_temp_dir("single_zip");
        let book_zip = root.join("chapter.cbz");
        fs::write(&book_zip, b"not-a-real-zip").unwrap();
        fs::write(root.join("cover.jpg"), b"cover").unwrap();

        assert_eq!(
            resolve_penetration(&root, DEFAULT_PENETRATION_DEPTH),
            PenetrationResult::Terminal(book_zip.clone())
        );

        let browse = decide_filesystem_open(&root, true, ArchiveAction::BrowseVirtual, false);
        assert_eq!(
            browse,
            OpenDecision::BrowseArchive {
                archive_path: book_zip
            }
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_media_dir_with_two_images_is_terminal() {
        let root = make_temp_dir("mixed");
        fs::create_dir_all(root.join("extras")).unwrap();
        fs::write(root.join("p1.png"), b"1").unwrap();
        fs::write(root.join("p2.png"), b"2").unwrap();

        assert_eq!(
            resolve_penetration(&root, DEFAULT_PENETRATION_DEPTH),
            PenetrationResult::Terminal(root.clone())
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn force_enter_bypasses_penetration_and_enters_archive() {
        let root = make_temp_dir("force");
        let leaf = root.join("only");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("01.webp"), b"1").unwrap();

        assert_eq!(
            decide_filesystem_open(&root, true, ArchiveAction::OpenInReader, true),
            OpenDecision::NavigateDir(root.clone())
        );

        let zip = root.join("book.zip");
        fs::write(&zip, b"zip").unwrap();
        assert_eq!(
            decide_filesystem_open(&zip, true, ArchiveAction::OpenInReader, true),
            OpenDecision::BrowseArchive { archive_path: zip }
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multiple_archives_leave_the_choice_to_the_reader() {
        let root = make_temp_dir("multiple");
        let dir = root.join("volume");
        fs::create_dir(&dir).unwrap();
        for name in ["volume.cbz", "extra.zip", "cover.png"] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        assert_eq!(
            resolve_penetration(&dir, DEFAULT_PENETRATION_DEPTH),
            PenetrationResult::Branch(dir)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn link_cycle_stops_without_opening_a_reader() {
        let root = make_temp_dir("cycle");
        let link = root.join("again");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert_eq!(
            resolve_penetration(&root, DEFAULT_PENETRATION_DEPTH),
            PenetrationResult::Blocked(link)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn image_opens_parent_with_original_page_hint() {
        let root = make_temp_dir("image");
        let page = root.join("page2.jpg");
        fs::write(&page, b"a").unwrap();
        assert_eq!(
            decide_filesystem_open(&page, false, ArchiveAction::OpenInReader, false),
            OpenDecision::OpenInReader {
                source: root.clone(),
                initial_page_name: Some("page2.jpg".into()),
                penetrated_from: None,
            }
        );
        assert!(natural_cmp("page2.jpg", "page10.jpg").is_lt());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn video_opens_itself_and_alias_images_are_recognized() {
        let root = make_temp_dir("video_and_alias");
        let mp4 = root.join("clip.mp4");
        let nov = root.join("clip.nov");
        let apng = root.join("anim.apng");
        let wbp = root.join("shot.wbp");
        for f in [&mp4, &nov, &apng, &wbp] {
            fs::write(f, b"data").unwrap();
        }

        assert_eq!(
            decide_filesystem_open(&mp4, false, ArchiveAction::OpenInReader, false),
            OpenDecision::OpenInReader {
                source: mp4.clone(),
                initial_page_name: None,
                penetrated_from: None,
            }
        );
        assert_eq!(
            decide_filesystem_open(&nov, false, ArchiveAction::OpenInReader, false),
            OpenDecision::OpenInReader {
                source: nov.clone(),
                initial_page_name: None,
                penetrated_from: None,
            }
        );
        assert_eq!(
            decide_filesystem_open(&apng, false, ArchiveAction::OpenInReader, false),
            OpenDecision::OpenInReader {
                source: root.clone(),
                initial_page_name: Some("anim.apng".into()),
                penetrated_from: None,
            }
        );
        assert_eq!(
            decide_filesystem_open(&wbp, false, ArchiveAction::OpenInReader, false),
            OpenDecision::OpenInReader {
                source: root.clone(),
                initial_page_name: Some("shot.wbp".into()),
                penetrated_from: None,
            }
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
