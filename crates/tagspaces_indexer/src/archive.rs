use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

/// Maximum bytes to read for lightweight embedded archive manifests (e.g. `ComicInfo.xml`).
pub const MAX_EMBEDDED_META_BYTES: u64 = 256 * 1024;

/// A single read-only entry inside an archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveMember {
    pub virtual_path: String,
    pub member_path: String,
    pub member_name: String,
    pub member_ext: String,
    pub size_bytes: i64,
    pub embedded_meta: Option<String>,
}

/// Supported archive extensions for read-only indexing (Phase 1: ZIP/CBZ).
pub fn is_supported_archive_ext(ext_lower: &str) -> bool {
    matches!(ext_lower, "zip" | "cbz")
}

/// Sanitize a raw archive member path into a clean POSIX relative path.
/// Rejects path traversal (`..`) and empty paths.
pub fn sanitize_member_path(raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in normalized.split('/') {
        let seg = seg.trim();
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Build the canonical Skwir virtual path `<archive_rel_path>!/<member_rel_path>`.
pub fn format_virtual_path(archive_rel_path: &str, member_rel_path: &str) -> String {
    format!("{archive_rel_path}!/{member_rel_path}")
}

/// Extract lightweight XML tags from `ComicInfo.xml` without pulling in an XML DOM crate.
fn extract_comic_info_summary(xml: &str) -> Option<String> {
    let fields = ["Title", "Series", "Writer", "Penciller", "Tags", "Genre", "Year"];
    let mut map = serde_json::Map::new();
    for field in fields {
        let open = format!("<{field}>");
        let close = format!("</{field}>");
        if let Some(start) = xml.find(&open) {
            let rest = &xml[start + open.len()..];
            if let Some(end) = rest.find(&close) {
                let val = rest[..end].trim();
                if !val.is_empty() {
                    map.insert(field.to_lowercase(), serde_json::Value::String(val.to_owned()));
                }
            }
        }
    }
    if map.is_empty() {
        None
    } else {
        serde_json::to_string(&serde_json::Value::Object(map)).ok()
    }
}

/// Read-only scan of a ZIP/CBZ archive's Central Directory without extracting to disk.
pub fn scan_zip_members(
    archive_abs_path: &Path,
    archive_rel_path: &str,
    read_embedded_meta: bool,
) -> Result<Vec<ArchiveMember>> {
    let file = File::open(archive_abs_path)
        .with_context(|| format!("failed to open archive {}", archive_abs_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("failed to read zip directory {}", archive_abs_path.display()))?;

    let mut members = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.is_dir() {
            continue;
        }
        let Ok(raw_name) = entry.name() else {
            continue;
        };
        let Some(member_path) = sanitize_member_path(&raw_name) else {
            continue;
        };
        let member_name = member_path
            .rsplit('/')
            .next()
            .unwrap_or(&member_path)
            .to_owned();
        let member_ext = member_name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_lowercase())
            .unwrap_or_default();
        let size_bytes = i64::try_from(entry.size()).unwrap_or(i64::MAX);

        let embedded_meta = if read_embedded_meta
            && member_name.eq_ignore_ascii_case("ComicInfo.xml")
            && entry.size() <= MAX_EMBEDDED_META_BYTES
        {
            let mut buf = String::new();
            let mut limited = entry.by_ref().take(MAX_EMBEDDED_META_BYTES);
            if limited.read_to_string(&mut buf).is_ok() {
                extract_comic_info_summary(&buf)
            } else {
                None
            }
        } else {
            None
        };

        members.push(ArchiveMember {
            virtual_path: format_virtual_path(archive_rel_path, &member_path),
            member_path,
            member_name,
            member_ext,
            size_bytes,
            embedded_meta,
        });
    }
    Ok(members)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn scans_zip_central_directory_and_optional_comic_info() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("vol01.cbz");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            zw.start_file("pages/001.avif", opts).unwrap();
            zw.write_all(b"fake-avif").unwrap();
            zw.start_file("ComicInfo.xml", opts).unwrap();
            zw.write_all(
                br#"<ComicInfo><Title>Vol 1</Title><Writer>ArtistA</Writer><Tags>fantasy,action</Tags></ComicInfo>"#,
            )
            .unwrap();
            zw.finish().unwrap();
        }

        let members = scan_zip_members(&zip_path, "comics/vol01.cbz", true).unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].virtual_path, "comics/vol01.cbz!/pages/001.avif");
        assert_eq!(members[0].member_ext, "avif");
        assert_eq!(members[0].size_bytes, 9);
        assert!(members[0].embedded_meta.is_none());

        assert_eq!(members[1].member_name, "ComicInfo.xml");
        let meta: serde_json::Value =
            serde_json::from_str(members[1].embedded_meta.as_deref().unwrap()).unwrap();
        assert_eq!(meta["title"], "Vol 1");
        assert_eq!(meta["writer"], "ArtistA");
    }

    #[test]
    fn sanitizes_traversal_paths() {
        assert_eq!(sanitize_member_path("../evil.png"), None);
        assert_eq!(sanitize_member_path("./a\\b/01.jpg"), Some("a/b/01.jpg".into()));
    }
}
