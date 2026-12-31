//! Platform clipboard file protocol (ADR-062), decoupled from GPUI.
//!
//! Shared by both `standalone` and `embedded` profiles — never disabled by
//! `desktop-host`. On macOS this implements Finder-compatible `NSPasteboard`
//! file URL items (per-file `NSPasteboardTypeFileURL` with byte-for-byte
//! percent-encoding, first item carrying `NSPasteboardTypeString`), Finder
//! `file:///.file/id=...` reference preservation, and `changeCount`-keyed
//! own-files caching with macOS cut semantics.

use std::path::PathBuf;

/// Files on the system's clipboard: local paths, Finder file references
/// (`file:///.file/id=...`), unreachable non-file URLs (`sftp://...`), and
/// whether the operation is a cut.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipboardFiles {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
    pub others: Vec<String>,
    pub references: Vec<String>,
}

/// Put `files` on the system clipboard alongside their plain-text
/// representation `text`.
pub fn write_files(files: ClipboardFiles, text: String) {
    imp::write_files(files, text);
}

/// Read files currently on the system clipboard, or `None` if none are present.
pub fn read_files() -> Option<ClipboardFiles> {
    imp::read_files()
}

/// Return the plain text written alongside our own clipboard files if the
/// system clipboard still holds what we put there.
pub fn read_own_text() -> Option<String> {
    imp::read_own_text()
}

/// Clear the system clipboard if and only if it still holds the files we wrote.
pub fn clear_own_files() {
    imp::clear_own_files();
}

/// Check whether another application has overwritten the files we put on the
/// system clipboard. Returns `true` once when the transition is observed.
pub fn take_gone() -> bool {
    imp::take_gone()
}

/// Notify the platform that another application's cut files were moved.
/// No-op on macOS (Finder has no cut mark on the pasteboard).
pub fn files_moved(files: ClipboardFiles) {
    imp::files_moved(files);
}

#[cfg(unix)]
pub(crate) fn file_url(path: &std::path::Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = path.as_os_str().as_bytes();
    if bytes.first() != Some(&b'/') {
        return None;
    }
    let mut url = String::with_capacity(bytes.len() + 7);
    url.push_str("file://");
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push('%');
            url.push(char::from(HEX[usize::from(byte >> 4)]));
            url.push(char::from(HEX[usize::from(byte & 0xf)]));
        }
    }
    Some(url)
}

#[cfg(unix)]
pub(crate) fn path_of_file_url(url: &str) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;
    let scheme = url.get(..7)?;
    if !scheme.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &url[7..];
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    let path = path.split(['?', '#']).next().unwrap_or_default();
    if !path.starts_with('/') {
        return None;
    }
    let path = match path.trim_end_matches('/') {
        "" => "/",
        named => named,
    };
    let digit = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    };
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%'
            && let [high, low, after @ ..] = tail
            && let (Some(high), Some(low)) = (digit(*high), digit(*low))
        {
            bytes.push(high << 4 | low);
            rest = after;
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod imp {
    use std::path::PathBuf;
    use std::sync::{Arc, LazyLock};

    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::ClassType as _;
    use objc2_app_kit::{
        NSPasteboard, NSPasteboardItem, NSPasteboardTypeFileURL, NSPasteboardTypeString,
        NSPasteboardWriting,
    };
    use objc2_foundation::{NSArray, NSString, NSURL};
    use parking_lot::Mutex;

    use super::{file_url, path_of_file_url, ClipboardFiles};

    struct OwnFiles {
        count: isize,
        paths: Arc<[PathBuf]>,
        cut: bool,
        text: String,
    }

    pub(super) struct Pasteboard {
        inner: Retained<NSPasteboard>,
        own: Mutex<Option<OwnFiles>>,
    }

    // SAFETY: NSPasteboard general/named pasteboard access is guarded by our
    // mutex for own-files state and AppKit's pasteboard server handles IPC.
    unsafe impl Send for Pasteboard {}
    unsafe impl Sync for Pasteboard {}

    static GENERAL: LazyLock<Pasteboard> = LazyLock::new(Pasteboard::general);

    impl Pasteboard {
        pub(super) fn general() -> Self {
            objc2::rc::autoreleasepool(|_| Self {
                inner: NSPasteboard::generalPasteboard(),
                own: Mutex::new(None),
            })
        }

        #[cfg(test)]
        pub(super) fn unique() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!(
                "skwir-platform-clipboard-test-{}-{id}",
                std::process::id()
            );
            objc2::rc::autoreleasepool(|_| Self {
                inner: NSPasteboard::pasteboardWithName(&NSString::from_str(&name)),
                own: Mutex::new(None),
            })
        }

        pub(super) fn change_count(&self) -> isize {
            self.inner.changeCount()
        }

        #[cfg(test)]
    pub(super) fn clear_raw(&self) {
            self.inner.clearContents();
        }

        fn file_items(
            paths: &[PathBuf],
            text: &str,
        ) -> Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
            let text = NSString::from_str(text);
            let mut items: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = Vec::new();
            for url in paths.iter().filter_map(|path| file_url(path)) {
                let url = NSString::from_str(&url);
                let item = NSPasteboardItem::new();
                item.setString_forType(&url, unsafe { NSPasteboardTypeFileURL });
                if items.is_empty() {
                    item.setString_forType(&text, unsafe { NSPasteboardTypeString });
                }
                items.push(ProtocolObject::from_retained(item));
            }
            if items.is_empty() {
                let item = NSPasteboardItem::new();
                item.setString_forType(&text, unsafe { NSPasteboardTypeString });
                items.push(ProtocolObject::from_retained(item));
            }
            items
        }

        fn put(&self, items: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>>) -> isize {
            self.inner.clearContents();
            self.inner
                .writeObjects(&NSArray::from_retained_slice(&items));
            self.inner.changeCount()
        }

        pub(super) fn write_files(&self, files: ClipboardFiles, text: String) -> isize {
            objc2::rc::autoreleasepool(|_| {
                let paths: Arc<[PathBuf]> = files.paths.into();
                let count = self.put(Self::file_items(&paths, &text));
                let before = self.own.lock().replace(OwnFiles {
                    count,
                    paths,
                    cut: files.cut,
                    text,
                });
                drop(before);
                count
            })
        }

        pub(super) fn read_own_text(&self) -> Option<String> {
            let guard = self.own.lock();
            guard
                .as_ref()
                .filter(|own| own.count == self.change_count())
                .map(|own| own.text.clone())
        }

        pub(super) fn read_urls(&self) -> Vec<Retained<NSURL>> {
            let classes = NSArray::from_slice(&[NSURL::class()]);
            let Some(urls) = (unsafe { self.inner.readObjectsForClasses_options(&classes, None) })
            else {
                return Vec::new();
            };
            urls.iter()
                .filter_map(|object| object.downcast::<NSURL>().ok())
                .collect()
        }

        pub(super) fn files_of(urls: Vec<Retained<NSURL>>) -> Option<ClipboardFiles> {
            objc2::rc::autoreleasepool(|_| {
                let mut files = ClipboardFiles::default();
                for url in urls {
                    if url.isFileReferenceURL() {
                        if let Some(text) = url.absoluteString() {
                            files.references.push(text.to_string());
                        }
                    } else if url.isFileURL() {
                        if let Some(path) = path_of(&url) {
                            files.paths.push(path);
                        }
                    } else if let Some(text) = url.absoluteString() {
                        files.others.push(text.to_string());
                    }
                }
                (!files.paths.is_empty()
                    || !files.others.is_empty()
                    || !files.references.is_empty())
                .then_some(files)
            })
        }

        pub(super) fn read_files(&self) -> Option<ClipboardFiles> {
            {
                let guard = self.own.lock();
                if let Some(own) = guard
                    .as_ref()
                    .filter(|own| own.count == self.change_count())
                {
                    return (!own.paths.is_empty()).then(|| ClipboardFiles {
                        paths: own.paths.to_vec(),
                        cut: own.cut,
                        ..ClipboardFiles::default()
                    });
                }
            }
            let urls = objc2::rc::autoreleasepool(|_| self.read_urls());
            Self::files_of(urls)
        }

        pub(super) fn clear_own_files(&self) {
            let own = self.own.lock().take();
            if let Some(own) = &own
                && self.change_count() == own.count
            {
                self.inner.clearContents();
            }
            drop(own);
        }

        pub(super) fn take_gone(&self) -> bool {
            let mut guard = self.own.lock();
            let Some(own) = guard.as_ref() else {
                return false;
            };
            if self.change_count() == own.count {
                return false;
            }
            let gone = guard.take();
            drop(guard);
            drop(gone);
            true
        }
    }

    fn path_of(url: &NSURL) -> Option<PathBuf> {
        url.absoluteString()
            .and_then(|text| path_of_file_url(&text.to_string()))
            .or_else(|| url.to_file_path())
    }

    pub(super) fn write_files(files: ClipboardFiles, text: String) {
        GENERAL.write_files(files, text);
    }

    pub(super) fn read_files() -> Option<ClipboardFiles> {
        GENERAL.read_files()
    }

    pub(super) fn read_own_text() -> Option<String> {
        GENERAL.read_own_text()
    }

    pub(super) fn clear_own_files() {
        GENERAL.clear_own_files();
    }

    pub(super) fn take_gone() -> bool {
        GENERAL.take_gone()
    }

    pub(super) fn files_moved(_files: ClipboardFiles) {}

    #[cfg(test)]
    mod tests {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;
        use std::path::Path;

        use super::*;

        #[test]
        fn clipboard_files_come_back_as_they_were_put_there() {
            let pasteboard = Pasteboard::unique();
            assert_eq!(pasteboard.read_files(), None);
            let paths = vec![
                PathBuf::from("/data/a b.txt"),
                PathBuf::from("/data/l’été ✓"),
                PathBuf::from("/data/50% #1?"),
            ];
            let count = pasteboard.write_files(
                ClipboardFiles {
                    paths: paths.clone(),
                    cut: false,
                    ..ClipboardFiles::default()
                },
                "the paths".into(),
            );
            assert_eq!(pasteboard.change_count(), count);
            assert_eq!(pasteboard.read_own_text().as_deref(), Some("the paths"));
            assert_eq!(
                pasteboard.read_files(),
                Some(ClipboardFiles {
                    paths: paths.clone(),
                    ..ClipboardFiles::default()
                })
            );
            // Reading directly from NSPasteboard URLs also yields exact paths.
            assert_eq!(
                Pasteboard::files_of(pasteboard.read_urls()),
                Some(ClipboardFiles {
                    paths,
                    ..ClipboardFiles::default()
                })
            );
            pasteboard.clear_own_files();
            assert_ne!(pasteboard.change_count(), count);
            assert_eq!(pasteboard.read_files(), None);
        }

        #[test]
        fn file_urls_keep_a_name_byte_for_byte() {
            let composed = PathBuf::from("/data/l’\u{e9}t\u{e9} ✓");
            let decomposed = PathBuf::from("/data/l’e\u{301}te\u{301} ✓");
            let not_utf8 = PathBuf::from(OsString::from_vec(b"/data/\xff 50% #1?".to_vec()));
            for path in [&composed, &decomposed, &not_utf8] {
                let url = file_url(path).expect("an absolute path");
                assert!(url.is_ascii(), "{url}");
                assert_eq!(path_of_file_url(&url).as_ref(), Some(path), "{url}");
            }
            assert_ne!(file_url(&composed), file_url(&decomposed));
            assert_eq!(file_url(Path::new("relative")), None);
            assert_eq!(
                path_of_file_url("file://localhost/a%20b/c%C3%A9/"),
                Some(PathBuf::from("/a b/c\u{e9}"))
            );
            assert_eq!(
                path_of_file_url("file:///a/link//"),
                Some(PathBuf::from("/a/link"))
            );
            assert_eq!(path_of_file_url("file:///"), Some(PathBuf::from("/")));
            assert_eq!(path_of_file_url("file://server/share/a"), None);
            assert_eq!(path_of_file_url("sftp://host/a"), None);
        }

        #[test]
        fn what_names_no_file_on_the_pasteboard_is_said_by_its_url() {
            let pasteboard = Pasteboard::unique();
            let url = NSURL::URLWithString(&NSString::from_str("sftp://host/a")).expect("a URL");
            pasteboard.clear_raw();
            pasteboard
                .inner
                .writeObjects(&NSArray::from_retained_slice(&[
                    ProtocolObject::from_retained(url),
                ]));
            assert_eq!(
                pasteboard.read_files(),
                Some(ClipboardFiles {
                    others: vec!["sftp://host/a".into()],
                    ..ClipboardFiles::default()
                })
            );
            pasteboard.clear_raw();
        }

        #[test]
        fn finders_references_are_handed_as_they_are() {
            let folder = tempfile::tempdir().unwrap();
            let kept = folder.path().join("kept file.txt");
            let gone = folder.path().join("gone.txt");
            std::fs::write(&kept, "kept").unwrap();
            std::fs::write(&gone, "gone").unwrap();
            let reference =
                |path: &Path| -> Retained<ProtocolObject<dyn NSPasteboardWriting>> {
                    let url = NSURL::from_file_path(path).expect("a file URL");
                    let reference = url.fileReferenceURL().expect("a reference");
                    assert!(reference.isFileReferenceURL());
                    ProtocolObject::from_retained(reference)
                };
            let references = [reference(&kept), reference(&gone)];
            std::fs::remove_file(&gone).unwrap();
            let pasteboard = Pasteboard::unique();
            pasteboard.clear_raw();
            pasteboard
                .inner
                .writeObjects(&NSArray::from_retained_slice(&references));
            let files = pasteboard.read_files().expect("files named");
            assert!(files.paths.is_empty() && files.others.is_empty());
            assert_eq!(files.references.len(), 2);
            assert!(
                files
                    .references
                    .iter()
                    .all(|url| url.starts_with("file:///.file/id=")),
                "{:?}",
                files.references
            );
            pasteboard.clear_raw();
        }

        #[test]
        fn own_files_cache_tracks_change_count_and_cut_semantics() {
            let pasteboard = Pasteboard::unique();
            let paths = vec![PathBuf::from("/tmp/cut-item.txt")];
            pasteboard.write_files(
                ClipboardFiles {
                    paths: paths.clone(),
                    cut: true,
                    ..ClipboardFiles::default()
                },
                "/tmp/cut-item.txt".into(),
            );
            assert!(!pasteboard.take_gone());
            assert_eq!(
                pasteboard.read_files(),
                Some(ClipboardFiles {
                    paths,
                    cut: true,
                    ..ClipboardFiles::default()
                })
            );
            // Simulate another application overwriting the pasteboard.
            let item = NSPasteboardItem::new();
            item.setString_forType(&NSString::from_str("other"), unsafe {
                NSPasteboardTypeString
            });
            pasteboard.put(vec![ProtocolObject::from_retained(item)]);
            assert!(pasteboard.take_gone());
            assert!(!pasteboard.take_gone(), "reported once");
            assert_eq!(pasteboard.read_own_text(), None);
            pasteboard.clear_raw();
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use parking_lot::Mutex;

    use super::ClipboardFiles;

    static STATE: Mutex<Option<(ClipboardFiles, String)>> = Mutex::new(None);

    pub(super) fn write_files(files: ClipboardFiles, text: String) {
        *STATE.lock() = Some((files, text));
    }

    pub(super) fn read_files() -> Option<ClipboardFiles> {
        STATE.lock().as_ref().map(|(files, _)| files.clone())
    }

    pub(super) fn read_own_text() -> Option<String> {
        STATE.lock().as_ref().map(|(_, text)| text.clone())
    }

    pub(super) fn clear_own_files() {
        *STATE.lock() = None;
    }

    pub(super) fn take_gone() -> bool {
        false
    }

    pub(super) fn files_moved(_files: ClipboardFiles) {}
}
