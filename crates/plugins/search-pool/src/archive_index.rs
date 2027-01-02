//! Incremental archive member indexing, per-page tag evaluation, and
//! ephemeral matched-cover thumbnail extraction for `skwir-plugin-search-pool`.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use skwir_core::app::App;
use skwir_core::cancel::CancelToken;
use skwir_core::entry::{Provenance, Value, keys};
use skwir_core::metadata::tag_within;
use skwir_platform::archive;
use skwir_platform::inspection::limits::Bounds;

use crate::store::{ArchiveHit, ArchiveMember, SearchPreset};

/// Archive extensions scanned for internal image members.
const ARCHIVE_EXTS: [&str; 8] = ["zip", "cbz", "rar", "cbr", "7z", "cb7", "tar", "tgz"];

/// Readable image extensions recognized inside archives.
const READABLE_IMAGE_EXTS: [&str; 13] = [
    "avif", "webp", "jxl", "heic", "heif", "png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "qoi",
];

/// Max size (256 KiB) for a `TagSpaces` JSON sidecar read from inside an archive.
const MAX_SIDECAR_BYTES: i64 = 256 * 1024;

/// Cache namespace under Skwir's throwaway cache for extracted matched-page covers.
const MATCH_THUMB_NAMESPACE: &str = "archive-match-thumbs";

/// Returns `true` if `path` has a supported archive extension.
pub fn is_archive_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ARCHIVE_EXTS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Returns `true` if any segment of `name` is a hidden dot-file/dot-folder or OS clutter.
pub fn is_hidden_or_sidecar_path(name: &str) -> bool {
    name.split('/').filter(|p| !p.is_empty()).any(|part| {
        (part != "." && part.starts_with('.'))
            || part.eq_ignore_ascii_case("__MACOSX")
            || part.eq_ignore_ascii_case("Thumbs.db")
            || part.eq_ignore_ascii_case("desktop.ini")
    })
}

/// Returns `true` if `name` is a readable non-hidden image path.
pub fn is_readable_image_name(name: &str) -> bool {
    if is_hidden_or_sidecar_path(name) {
        return false;
    }
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            READABLE_IMAGE_EXTS
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
}

/// Natural (human) comparison for page names (`page2.avif` < `page10.avif`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ia, mut ib) = (a.as_bytes(), b.as_bytes());
    while !ia.is_empty() && !ib.is_empty() {
        if ia[0].is_ascii_digit() && ib[0].is_ascii_digit() {
            let na = ia.iter().take_while(|c| c.is_ascii_digit()).count();
            let nb = ib.iter().take_while(|c| c.is_ascii_digit()).count();
            let sa = std::str::from_utf8(&ia[..na]).unwrap_or("");
            let sb = std::str::from_utf8(&ib[..nb]).unwrap_or("");
            let va = sa.trim_start_matches('0');
            let vb = sb.trim_start_matches('0');
            let ord = va
                .len()
                .cmp(&vb.len())
                .then_with(|| va.cmp(vb))
                .then_with(|| na.cmp(&nb));
            if ord != Ordering::Equal {
                return ord;
            }
            ia = &ia[na..];
            ib = &ib[nb..];
        } else {
            let ca = ia[0].to_ascii_lowercase();
            let cb = ib[0].to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
            ia = &ia[1..];
            ib = &ib[1..];
        }
    }
    ia.len().cmp(&ib.len())
}

fn normalize_member_path(raw: &str) -> String {
    raw.replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_owned()
}

fn parent_dir_of(member_path: &str) -> &str {
    match member_path.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    }
}

fn file_name_of(member_path: &str) -> &str {
    match member_path.rsplit_once('/') {
        Some((_, name)) => name,
        None => member_path,
    }
}

/// Parse `TagSpaces` JSON sidecar (`{"tags": [{"title": "..."}]}` or string tags).
pub fn parse_tagspaces_json(bytes: &[u8]) -> Vec<String> {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Vec::new();
    };
    let Some(tags) = val.get("tags").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in tags {
        let title = item
            .get("title")
            .and_then(serde_json::Value::as_str)
            .or_else(|| item.as_str());
        if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
            push_unique_tag(&mut out, t);
        }
    }
    out
}

/// Parse TagSpaces-style inline `[tag1 tag2]` tokens from a file name.
///
/// Ignores pure numeric blocks (e.g. `[001]`) and resolution markers (`[1920x1080]`).
pub fn parse_inline_bracket_tags(file_name: &str) -> Vec<String> {
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    let mut out = Vec::new();
    let mut rest = stem;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else {
            break;
        };
        let inside = &after[..close];
        for token in inside.split(|c: char| c.is_whitespace() || c == ',') {
            let token = token.trim();
            if token.is_empty() || is_non_tag_bracket_token(token) {
                continue;
            }
            push_unique_tag(&mut out, token);
        }
        rest = &after[close + 1..];
    }
    out
}

fn is_non_tag_bracket_token(token: &str) -> bool {
    if token.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    // Skip resolution-like tokens such as `1920x1080`.
    if let Some((w, h)) = token.split_once(['x', 'X'])
        && !w.is_empty()
        && !h.is_empty()
        && w.bytes().all(|b| b.is_ascii_digit())
        && h.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    false
}

fn push_unique_tag(out: &mut Vec<String>, tag: &str) {
    if !out
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(tag))
    {
        out.push(tag.to_owned());
    }
}

/// Classify a `.ts/*.json` member inside an archive.
enum SidecarTarget {
    /// Directory-level `dir/.ts/tsm.json` applies to images in `dir`.
    Folder(String),
    /// File-level `dir/.ts/<filename>.json` applies to `dir/<filename>`.
    File(String),
}

fn classify_ts_sidecar(member_path: &str) -> Option<SidecarTarget> {
    let norm = normalize_member_path(member_path);
    if !Path::new(&norm)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        return None;
    }
    let (prefix, json_name) = if let Some((dir, rest)) = norm.rsplit_once("/.ts/") {
        (dir, rest)
    } else {
        let rest = norm.strip_prefix(".ts/")?;
        ("", rest)
    };
    if json_name.contains('/') {
        return None;
    }
    if json_name.eq_ignore_ascii_case("tsm.json") {
        return Some(SidecarTarget::Folder(prefix.to_owned()));
    }
    // Strip trailing `.json` to recover the target image filename.
    let target_name = &json_name[..json_name.len().saturating_sub(5)];
    if target_name.is_empty() {
        return None;
    }
    let full = if prefix.is_empty() {
        target_name.to_owned()
    } else {
        format!("{prefix}/{target_name}")
    };
    Some(SidecarTarget::File(full))
}

/// Scan an archive once and return all naturally-sorted image members with
/// their merged per-page tags (`TagSpaces` `.ts/*.json` + inline `[tag]` tokens).
pub fn scan_archive_members(
    archive_path: &Path,
    cancel: &CancelToken,
) -> anyhow::Result<Vec<ArchiveMember>> {
    let session = archive::Session::open(archive_path.to_path_buf(), cancel)?;
    let listing = session.list(Bounds::QUICK, cancel)?;

    let mut image_members: Vec<&archive::Member> = Vec::new();
    let mut sidecar_members: Vec<archive::Member> = Vec::new();
    let mut sidecar_targets: HashMap<u64, SidecarTarget> = HashMap::new();

    for member in &listing.members {
        if !member.regular || member.encrypted {
            continue;
        }
        if is_readable_image_name(&member.name) {
            image_members.push(member);
        } else if member.size <= MAX_SIDECAR_BYTES
            && let Some(target) = classify_ts_sidecar(&member.name)
        {
            sidecar_targets.insert(member.index, target);
            sidecar_members.push(member.clone());
        }
    }

    if image_members.is_empty() {
        return Ok(Vec::new());
    }

    image_members.sort_by(|a, b| natural_cmp(&a.name, &b.name));

    let mut folder_tags: HashMap<String, Vec<String>> = HashMap::new();
    let mut file_tags: HashMap<String, Vec<String>> = HashMap::new();

    if !sidecar_members.is_empty() {
        let _ = session.read(&sidecar_members, Bounds::QUICK, cancel, |member, bytes| {
            let parsed = parse_tagspaces_json(&bytes);
            if parsed.is_empty() {
                return;
            }
            if let Some(target) = sidecar_targets.get(&member.index) {
                match target {
                    SidecarTarget::Folder(dir) => {
                        let entry = folder_tags.entry(dir.to_ascii_lowercase()).or_default();
                        for tag in parsed {
                            push_unique_tag(entry, &tag);
                        }
                    }
                    SidecarTarget::File(path) => {
                        let entry = file_tags.entry(path.to_ascii_lowercase()).or_default();
                        for tag in parsed {
                            push_unique_tag(entry, &tag);
                        }
                    }
                }
            }
        });
    }

    let mut out = Vec::with_capacity(image_members.len());
    for (idx, member) in image_members.into_iter().enumerate() {
        let norm = normalize_member_path(&member.name);
        let dir = parent_dir_of(&norm).to_ascii_lowercase();
        let file_name = file_name_of(&norm).to_owned();
        let mut tags = Vec::new();
        if let Some(ft) = folder_tags.get(&dir) {
            for t in ft {
                push_unique_tag(&mut tags, t);
            }
        }
        if let Some(mt) = file_tags.get(&norm.to_ascii_lowercase()) {
            for t in mt {
                push_unique_tag(&mut tags, t);
            }
        }
        for t in parse_inline_bracket_tags(&file_name) {
            push_unique_tag(&mut tags, &t);
        }
        out.push(ArchiveMember {
            member_index: member.index,
            member_path: member.name.clone(),
            page_num: u32::try_from(idx + 1).unwrap_or(u32::MAX),
            file_name,
            tags,
        });
    }
    Ok(out)
}

/// Evaluate whether a single image member inside `archive_path` satisfies `preset`.
///
/// Multi-tag AND/NOT rules (`include_tags` / `exclude_tags`) are checked strictly
/// against this individual page's tags (merged with optional archive-level tags
/// passed in `archive_tags`) so tags from different pages never falsely combine.
pub fn matches_member_preset(
    preset: &SearchPreset,
    archive_path: &Path,
    archive_tags: &[String],
    member: &ArchiveMember,
) -> bool {
    if !archive_path.starts_with(&preset.root_path) {
        return false;
    }
    let needle = preset.name_contains.trim().to_lowercase();
    if !needle.is_empty() {
        let arch_name = archive_path
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let mem_name = member.file_name.to_lowercase();
        if !mem_name.contains(&needle) && !arch_name.contains(&needle) {
            return false;
        }
    }
    if !preset.extensions.is_empty() {
        let mem_ext = Path::new(&member.file_name)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let arch_ext = archive_path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !preset.extensions.iter().any(|wanted| {
            let w = wanted.trim_start_matches('.');
            w.eq_ignore_ascii_case(&mem_ext) || w.eq_ignore_ascii_case(&arch_ext)
        }) {
            return false;
        }
    }
    let has_tag = |wanted: &str| {
        member.tags.iter().any(|t| tag_within(t, wanted))
            || archive_tags.iter().any(|t| tag_within(t, wanted))
    };
    if !preset.include_tags.is_empty() && !preset.include_tags.iter().all(|w| has_tag(w)) {
        return false;
    }
    if preset.exclude_tags.iter().any(|b| has_tag(b)) {
        return false;
    }
    true
}

/// Deterministic 128-bit FNV-1a hex key for naming cached matched-page covers.
fn deterministic_cover_key(
    archive_path: &Path,
    modified: u128,
    size: u64,
    member_index: u64,
    member_path: &str,
) -> String {
    fn fnv64(seed: u64, parts: &[&[u8]]) -> u64 {
        let mut h = seed;
        for &b in parts.iter().flat_map(|p| p.iter()) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        h
    }
    let path_bytes = archive_path.as_os_str().as_encoded_bytes();
    let m = modified.to_le_bytes();
    let s = size.to_le_bytes();
    let i = member_index.to_le_bytes();
    let h1 = fnv64(0xcbf2_9ce4_8422_2325, &[path_bytes, &m, &s, &i, member_path.as_bytes()]);
    let h2 = fnv64(0x8422_2325_cbf2_9ce4, &[&i, &s, &m, path_bytes]);
    format!("{h1:016x}{h2:016x}")
}

/// Extract (or reuse from cache) the first matched page image of an archive
/// into `<cache>/archive-match-thumbs/pages/` so the grid view can render it
/// as a temporary stacked cover without touching the archive's global thumbnail.
pub fn ensure_matched_cover_file(
    app: &App,
    archive_path: &Path,
    hit: &ArchiveHit,
    cancel: &CancelToken,
) -> Option<PathBuf> {
    let meta = std::fs::metadata(archive_path).ok()?;
    let modified = meta.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos();
    if cancel.is_cancelled() { return None; }
    let ext = Path::new(&hit.member_path)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 8)
        .unwrap_or("img");
    let key = deterministic_cover_key(archive_path, modified, meta.len(), hit.member_index, &hit.member_path);
    let dir = app.cache.namespace(MATCH_THUMB_NAMESPACE).folder("pages");
    let out_path = dir.join(format!("{key}.{ext}"));

    if out_path.is_file() && std::fs::metadata(&out_path).is_ok_and(|m| m.len() > 0) {
        return Some(out_path);
    }

    let session = archive::Session::open(archive_path.to_path_buf(), cancel).ok()?;
    let listing = session.list(Bounds::QUICK, cancel).ok()?;
    let member = listing
        .members
        .iter()
        .find(|m| m.index == hit.member_index && m.name == hit.member_path && m.regular && !m.encrypted)
        .cloned()?;

    let mut extracted: Option<Vec<u8>> = None;
    session
        .read(&[member], Bounds::QUICK, cancel, |_m, bytes| {
            extracted = Some(bytes);
        })
        .ok()?;
    let bytes = extracted?;
    if bytes.is_empty() {
        return None;
    }

    std::fs::create_dir_all(&dir).ok()?;
    if cancel.is_cancelled() { return None; }
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = dir.join(format!(".tmp-{key}-{}-{serial}.part", std::process::id()));
    std::fs::write(&tmp_path, &bytes).ok()?;
    if std::fs::rename(&tmp_path, &out_path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return out_path.is_file().then_some(out_path);
    }
    app.cache.namespace(MATCH_THUMB_NAMESPACE).trim_soon(bytes.len() as u64, 256 << 20);
    Some(out_path)
}

/// The thumbnail reference for a cached page, independent of its match count.
fn matched_cover_value(cover_path: &Path) -> Option<Value> {
    let meta = std::fs::symlink_metadata(cover_path).ok()?;
    let file_id = skwir_core::fs::stat::identity(cover_path, &meta)?;
    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    Some(Value::List(vec![
        Value::Text(Arc::from(cover_path.to_string_lossy().as_ref())),
        Value::UInt(file_id.dev),
        Value::UInt(file_id.ino),
        Value::Time(mtime),
    ]))
}

/// Retain just the first page and the number of matches in a bare row.
pub fn mark_match(entry: &mut skwir_core::entry::Entry, page: u32, parts: u32) {
    // ADR-178 owns the page and count even if no thumbnail can be made.
    let matched = skwir_core::fields::Matched {
        part: page,
        parts,
        kind: skwir_core::fields::Part::Page,
    };
    entry.metadata.set(
        keys::MATCHED,
        matched.value(),
        Provenance::Plugin {
            name: Arc::from(crate::ID),
        },
    );
}

/// Only extract a cover for rows that have been requested.
pub fn attach_matched_cover(
    app: &App,
    entry: &mut skwir_core::entry::Entry,
    first: &ArchiveHit,
    parts: u32,
    cancel: &CancelToken,
) {
    mark_match(entry, first.page_num, parts);
    if !crate::matched_covers_enabled(app) {
        return;
    }
    let Some(cover_path) = ensure_matched_cover_file(app, &first.archive_path, first, cancel) else {
        return;
    };
    if let Some(val) = matched_cover_value(&cover_path) {
        entry.metadata.set(
            keys::MATCHED_PICTURE,
            val,
            Provenance::Plugin {
                name: Arc::from(crate::ID),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_keeps_its_page_even_without_a_cover() {
        use skwir_core::app::AppConfig;
        use skwir_core::entry::{Entry, EntryId, EntryKind};
        use skwir_core::fields::{Matched, Part};

        let dir = tempfile::tempdir().unwrap();
        let app = App::new(AppConfig::ephemeral(dir.path().join("state"))).unwrap();
        let path = dir.path().join("missing.cbz");
        let mut entry = Entry::new(EntryId::UNKNOWN, "missing.cbz", EntryKind::File);
        let hits = [7, 11].map(|page| ArchiveHit {
            archive_path: path.clone(),
            member_index: u64::from(page - 1),
            member_path: format!("{page}.png"),
            page_num: page,
        });
        attach_matched_cover(&app, &mut entry, &hits[0], 2, &CancelToken::new());
        let hit = Matched::of(&entry.metadata).unwrap();
        assert_eq!((hit.part, hit.parts, hit.kind), (7, 2, Part::Page));
        assert!(entry.metadata.value(keys::MATCHED_PICTURE).is_none());
    }

    #[test]
    fn parses_tagspaces_json_and_inline_bracket_tags() {
        let json = br##"{"tags":[{"title":"fav","color":"#ff0"},{"title":"cat/blue"}]}"##;
        assert_eq!(parse_tagspaces_json(json), vec!["fav", "cat/blue"]);

        let inline = parse_inline_bracket_tags("087 [fav blue, 1920x1080] [001] [solo].avif");
        assert_eq!(inline, vec!["fav", "blue", "solo"]);
    }

    #[test]
    fn classifies_ts_sidecars_for_root_and_nested_dirs() {
        assert!(matches!(
            classify_ts_sidecar(".ts/tsm.json"),
            Some(SidecarTarget::Folder(ref d)) if d.is_empty()
        ));
        assert!(matches!(
            classify_ts_sidecar("ch1/.ts/087.avif.json"),
            Some(SidecarTarget::File(ref f)) if f == "ch1/087.avif"
        ));
        assert!(classify_ts_sidecar("087.avif").is_none());
    }

    #[test]
    fn per_page_matching_prevents_cross_page_false_positives() {
        let preset = SearchPreset {
            preset_id: "combo".into(),
            name: "组合".into(),
            root_path: PathBuf::from("/lib"),
            include_tags: vec!["tagA".into(), "tagB".into()],
            exclude_tags: vec!["wip".into()],
            name_contains: String::new(),
            extensions: Vec::new(),
            include_hidden: false,
            last_refresh_at: 0,
            created_at: 1,
            updated_at: 1,
        };
        let p1 = ArchiveMember {
            member_index: 1,
            member_path: "001.avif".into(),
            page_num: 1,
            file_name: "001.avif".into(),
            tags: vec!["tagA".into()],
        };
        let p2 = ArchiveMember {
            member_index: 2,
            member_path: "002.avif".into(),
            page_num: 2,
            file_name: "002.avif".into(),
            tags: vec!["tagB".into()],
        };
        let p3 = ArchiveMember {
            member_index: 3,
            member_path: "003.avif".into(),
            page_num: 3,
            file_name: "003.avif".into(),
            tags: vec!["tagA".into(), "tagB".into()],
        };
        let p4 = ArchiveMember {
            member_index: 4,
            member_path: "004.avif".into(),
            page_num: 4,
            file_name: "004.avif".into(),
            tags: vec!["tagA".into(), "tagB".into(), "wip".into()],
        };
        let arch = Path::new("/lib/book.zip");
        assert!(!matches_member_preset(&preset, arch, &[], &p1));
        assert!(!matches_member_preset(&preset, arch, &[], &p2));
        assert!(matches_member_preset(&preset, arch, &[], &p3));
        assert!(!matches_member_preset(&preset, arch, &[], &p4));
    }
}
