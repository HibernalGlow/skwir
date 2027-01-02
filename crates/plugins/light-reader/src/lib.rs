//! Standalone & embedded Skwir plugin: lightweight image reader, archive
//! search-hit pinning, clean archive/folder gallery views, and "Open in Venire".
//!
//! Capabilities:
//! 1. Appends image wildcard fallbacks (`*.avif`, `*.webp`, `*.jxl`, `*.png`,
//!    `*.jpg`, `*.jpeg`) to `ui.folder_preview_names` so folders with ordinary
//!    images display a direct image preview alongside their item count.
//! 2. Registers `venire.open` + `"preview"` menu item (`在 Venire 中打开`)
//!    under owner `VENIRE_MENU_OWNER` (which embedded `rossi_plugin` replaces
//!    with its in-process `rossi.open_in_reader` action).
//! 3. Registers a high-priority `PreviewProvider` (`ArchiveLightReader`) that
//!    opens image-bearing `.zip`/`.7z`/`.rar`/`.tar`/`.tgz`/`.lzh`/`.lha`
//!    archives directly in Skwir's built-in GPU `DocumentSession` reader,
//!    skipping `.ts/`, `tsm.json`, `__MACOSX`, and dot-file clutter.
//! 4. When the active pane is viewing a native `query:` tag search (or a
//!    `pool:/<preset_id>` preset) and the selected archive (including
//!    `.cbz`/`.cbr`/`.cb7`) has internal page hits, pins all matched pages to
//!    the front of the `DocumentSession`, labels them (`★ P.<n>`), and
//!    populates clickable `DocumentInfo.outlines`.
//! 5. Registers two companion `Way` views: `ArchiveTreeWay` (`文件列表`) and
//!    `FolderGalleryWay` (`图集`).

mod copy_matched;
mod query_hits;

pub use copy_matched::copy_matched_pages_to_folder;

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use anyhow::anyhow;
use skwir_core::app::{App, NotifyLevel};
use skwir_core::cancel::CancelToken;
use skwir_core::command::{Invocation, Outcome, Topic};
use skwir_core::direction::Direction;
use skwir_core::document::{
    DocumentInfo, DocumentPage, DocumentSession, Outline, PageContent, Part, PixelOrder, SearchHit,
};
use skwir_core::inspection::{InspectRequest, Inspection, InspectionKind, Row};
use skwir_core::op::EntryArg;
use skwir_core::permissions::{Capabilities, Capability};
use skwir_core::plugin::{Group, Plugin};
use skwir_core::preview::{Held, Member, PreviewProvider, PreviewRequest, Way};
use skwir_core::registry::MenuItem;
use skwir_core::words;
use skwir_core::words::Words;
use skwir_platform::inspection::limits::Bounds;
use skwir_platform::{archive, inspection, mime, thumb_providers};
use skwir_plugin_search_pool::ArchiveHit;

pub const ID: &str = "light_reader";
pub const VENIRE_MENU_OWNER: &str = "light_reader.venire";
pub const CMD_OPEN_IN_VENIRE: &str = "venire.open";
pub const CMD_COPY_MATCHED_PAGES: &str = "light_reader.copy_matched_pages";
pub const CMD_MATCHED_HITS: &str = "light_reader.matched_hits";

const ARCHIVE_READER_ID: &str = "light_reader.archive";
const ARCHIVE_TREE_WAY_ID: &str = "light_reader.archive_tree";
const FOLDER_GALLERY_WAY_ID: &str = "light_reader.folder_gallery";
const COPY_MATCHED_WHEN: &str = "selection single kind:archive|kind:application/x-cd-image !place";

/// Return ordered matched archive hits from the active `pool:` preset or
/// native `query:` tag search (used by preview, copy-matched, and embedded
/// Rossi Reader).
pub fn active_matched_hits(
    app: &App,
    archive_path: &Path,
    cancel: &CancelToken,
) -> Option<Vec<ArchiveHit>> {
    active_matched_hits_in_pane(app, None, archive_path, cancel)
}

/// Same as [`active_matched_hits`], scoped to `pane_id` when given.
pub fn active_matched_hits_in_pane(
    app: &App,
    pane_id: Option<skwir_core::workspace::PaneId>,
    archive_path: &Path,
    cancel: &CancelToken,
) -> Option<Vec<ArchiveHit>> {
    if let Some(hits) = skwir_plugin_search_pool::archive_hits_in_pane(app, pane_id, archive_path) {
        return Some(hits);
    }
    let filter = query_hits::active_query_tag_filter_in(app, pane_id)?;
    skwir_plugin_search_pool::query_hits::hits_for(app, archive_path, &filter, cancel)
}

/// Setting key & upstream defaults from `skwir-ui::settings` (kept as literals
/// so `skwir-plugin-light-reader` stays a pure core plugin without depending on
/// `skwir-ui`).
const FOLDER_PREVIEW_NAMES_KEY: &str = "ui.folder_preview_names";
const FOLDER_PREVIEW_NAMES_DEFAULT: [&str; 8] = [
    "README.md",
    "README.org",
    "README.rst",
    "README.txt",
    "README",
    "cover.*",
    "folder.*",
    ".folder.*",
];

/// Image wildcard fallbacks appended after Skwir's built-in README/cover names.
pub const FOLDER_IMAGE_FALLBACKS: [&str; 6] =
    ["*.avif", "*.webp", "*.jxl", "*.png", "*.jpg", "*.jpeg"];

/// Pages prefetched ahead in one archive pass and total decoded-byte cache cap.
const AHEAD: u32 = 3;
const KEPT_BYTES: usize = 32 * 1024 * 1024;
const INFO_BYTES: i64 = 1 << 20;
const PROBE_CACHE_CAP: usize = 512;
const FOLDER_GALLERY_MAX_IMAGES: usize = 2000;

/// Extensions always handled by `ArchiveLightReader` (standard archives not
/// claimed by Skwir's built-in `comics` plugin).
const STANDARD_ARCHIVE_EXTS: [&str; 7] = ["zip", "rar", "7z", "tar", "tgz", "lzh", "lha"];

/// Comic archive extensions accepted by `ArchiveLightReader` specifically when
/// the active `pool:` search preset has internal page hits to pin.
const COMIC_ARCHIVE_EXTS: [&str; 3] = ["cbz", "cbr", "cb7"];

/// Image extensions always recognized as readable gallery/page images even
/// before an external helper probe (e.g. AVIF / HEIC / JXL on macOS).
const READABLE_IMAGE_EXTS: [&str; 13] = [
    "avif", "webp", "jxl", "heic", "heif", "png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "qoi",
];

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct OpenInVenireArgs {
    #[serde(default)]
    entries: Vec<EntryArg>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct MatchedHitsArgs {
    path: skwir_core::os_path::PathArg,
    #[serde(default)]
    pane: Option<skwir_core::workspace::PaneId>,
}

/// The lightweight image reader & search-hit pinning plugin.
#[derive(Default, Debug)]
pub struct LightReaderPlugin;

impl Plugin for LightReaderPlugin {
    fn id(&self) -> &'static str {
        ID
    }

    fn title(&self) -> Words {
        words!(light_reader_plugin_title = "Light Image Reader")
    }

    fn description(&self) -> Words {
        words!(
            light_reader_plugin_description = "Lightweight image gallery preview for archives and folders, search-hit page pinning, and Open in Venire"
        )
    }

    fn group(&self) -> Option<Group> {
        Some(Group::Documents)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::of(&[Capability::Read, Capability::Programs])
    }

    fn for_viewer(&self) -> bool {
        true
    }

    fn on_disable(&self, app: &App) {
        app.registry.menus.remove_owner(VENIRE_MENU_OWNER);
    }

    fn register(&self, app: &App) {
        ensure_folder_preview_image_fallbacks(app);

        app.commands.register::<OpenInVenireArgs, _>(
            ID,
            Topic::View,
            CMD_OPEN_IN_VENIRE,
            words!(light_reader_open_in_venire = "Open in Venire"),
            words!(
                light_reader_open_in_venire_description =
                    "Open the selected comic, gallery, or folder in Venire"
            ),
            |args, app| {
                let refs = EntryArg::refs(args.entries)?;
                let Some(first) = refs.into_iter().next() else {
                    return Ok(Outcome::Done);
                };
                open_in_venire_app(&first.path, app);
                Ok(Outcome::Done)
            },
        );

        app.commands.register::<OpenInVenireArgs, _>(
            ID,
            Topic::View,
            CMD_COPY_MATCHED_PAGES,
            Words::as_written("复制命中页到副本文件夹（含 TagSpaces JSON）"),
            Words::as_written(
                "从选中压缩包提取当前搜索匹配的页面及对应 .ts/*.json 标签侧车到新文件夹",
            ),
            |args, app| {
                let refs = EntryArg::refs(args.entries)?;
                let Some(first) = refs.into_iter().next() else {
                    return Ok(Outcome::Done);
                };
                let cancel = CancelToken::new();
                let Some(hits) = active_matched_hits(app, &first.path, &cancel) else {
                    app.notify(
                        NotifyLevel::Warning,
                        Words::as_written("当前搜索下没有匹配的压缩包内页"),
                    );
                    return Ok(Outcome::Done);
                };
                match copy_matched_pages_to_folder(&first.path, &hits, &cancel) {
                    Ok((dest, count)) => {
                        let name = dest
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| dest.display().to_string());
                        app.notify(
                            NotifyLevel::Info,
                            Words::as_written(format!(
                                "已提取 {count} 页命中内容到副本文件夹：{name}"
                            )),
                        );
                    }
                    Err(err) => {
                        app.notify(
                            NotifyLevel::Warning,
                            Words::as_written(format!("提取命中页失败：{err}")),
                        );
                    }
                }
                Ok(Outcome::Done)
            },
        );

        app.commands
            .register::<MatchedHitsArgs, _>(
                ID,
                Topic::Find,
                CMD_MATCHED_HITS,
                Words::as_written("Get matched archive pages"),
                Words::as_written(
                    "Return ordered matched member paths inside an archive for the active pool: or native query: tag search",
                ),
                |args, app| {
                    let cancel = CancelToken::new();
                    let path = args.path.into_inner();
                    let pages: Vec<String> =
                        active_matched_hits_in_pane(app, args.pane, &path, &cancel)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|h| h.member_path)
                            .collect();
                    let first = pages.first().cloned();
                    Ok(Outcome::Value(serde_json::json!({
                        "pages": pages,
                        "first": first,
                    })))
                },
            )
            .data();

        app.registry.menus.add(
            ID,
            MenuItem::new(
                "preview",
                Words::as_written("复制命中页到副本文件夹（含 JSON）"),
                "copy",
                -9,
                Invocation::new(CMD_COPY_MATCHED_PAGES),
            )
            .when("!place"),
        );
        app.registry.menus.add(
            ID,
            MenuItem::new(
                "context",
                Words::as_written("复制命中页到副本文件夹（含 JSON）"),
                "copy",
                109,
                Invocation::new(CMD_COPY_MATCHED_PAGES),
            )
            .when(COPY_MATCHED_WHEN),
        );

        app.registry.menus.add(
            VENIRE_MENU_OWNER,
            MenuItem::new(
                "preview",
                words!(light_reader_open_in_venire = "Open in Venire"),
                "image",
                -10,
                Invocation::new(CMD_OPEN_IN_VENIRE),
            )
            .when("!place"),
        );

        let probe_cache = Arc::new(ArchiveProbeCache::default());
        app.previews.register(
            ID,
            Arc::new(ArchiveLightReader {
                app: app.weak(),
                probe_cache: Arc::clone(&probe_cache),
            }),
        );
        app.previews
            .register(ID, Arc::new(ArchiveTreeWay { probe_cache }));
        app.previews.register(ID, Arc::new(FolderGalleryWay));
    }
}

fn open_in_venire_app(path: &Path, app: &App) {
    #[cfg(target_os = "macos")]
    {
        let status = skwir_platform::process::command("/usr/bin/open")
            .arg("-a")
            .arg("Venire")
            .arg(path)
            .status();
        let ok = status.is_ok_and(|s| s.success());
        if !ok {
            let fallback = skwir_platform::process::command("/usr/bin/open")
                .arg("-a")
                .arg("Rossi")
                .arg(path)
                .status();
            if !fallback.is_ok_and(|s| s.success()) {
                app.notify(
                    NotifyLevel::Warning,
                    words!(
                        light_reader_open_failed = "Could not launch Venire for { $path }",
                        path = path.display().to_string()
                    ),
                );
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (path, app);
    }
}

/// Ensure `ui.folder_preview_names` includes image wildcard fallbacks after
/// `README.*` and `cover.*` so folders of ordinary images display an image
/// directly in the preview panel while retaining their item count.
pub fn ensure_folder_preview_image_fallbacks(app: &App) {
    let mut rows: Vec<toml::Table> = app
        .settings
        .get::<Vec<toml::Table>>(FOLDER_PREVIEW_NAMES_KEY)
        .unwrap_or_else(|| {
            FOLDER_PREVIEW_NAMES_DEFAULT
                .iter()
                .map(|name| {
                    toml::Table::from_iter([(
                        "name".to_owned(),
                        toml::Value::String((*name).to_owned()),
                    )])
                })
                .collect()
        });

    let mut changed = false;
    for fallback in FOLDER_IMAGE_FALLBACKS {
        let already = rows.iter().any(|row| {
            row.get("name")
                .and_then(toml::Value::as_str)
                .is_some_and(|existing| existing.eq_ignore_ascii_case(fallback))
        });
        if !already {
            rows.push(toml::Table::from_iter([(
                "name".to_owned(),
                toml::Value::String(fallback.to_owned()),
            )]));
            changed = true;
        }
    }

    if changed {
        let value = toml::Value::Array(rows.into_iter().map(toml::Value::Table).collect());
        app.settings.set(FOLDER_PREVIEW_NAMES_KEY, value);
        let _ = app.settings.save();
    }
}

/// Natural (human) ordering for page/file names (`page2.avif` < `page10.avif`).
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

/// Returns true if `path` has a standard archive extension handled by the
/// lightweight reader (excluding `.cbz`/`.cbr`/`.cb7` owned by `comics`).
pub fn is_standard_archive_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    STANDARD_ARCHIVE_EXTS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Returns true if `path` is a comic archive (`.cbz`/`.cbr`/`.cb7`).
pub fn is_comic_archive_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    COMIC_ARCHIVE_EXTS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Returns true if any path segment is a hidden dot-file/dot-folder (`.ts`,
/// `.git`, `.DS_Store`, `._*`) or OS metadata clutter (`__MACOSX`, `Thumbs.db`,
/// `desktop.ini`).
pub fn is_hidden_or_sidecar_path(name: &str) -> bool {
    name.split('/').filter(|p| !p.is_empty()).any(|part| {
        (part != "." && part.starts_with('.'))
            || part.eq_ignore_ascii_case("__MACOSX")
            || part.eq_ignore_ascii_case("Thumbs.db")
            || part.eq_ignore_ascii_case("desktop.ini")
    })
}

fn is_metadata_file(name: &str) -> bool {
    let base = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(name);
    base.eq_ignore_ascii_case("tsm.json")
        || base.eq_ignore_ascii_case("tsi.json")
        || base.eq_ignore_ascii_case("comicinfo.xml")
        || Path::new(base)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

/// Returns true if `name` looks like a readable image file (excluding hidden
/// files and `.ts/` sidecars).
pub fn is_readable_image_name(name: &str) -> bool {
    if is_hidden_or_sidecar_path(name) {
        return false;
    }
    let path = Path::new(name);
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            READABLE_IMAGE_EXTS
                .iter()
                .any(|candidate| ext.eq_ignore_ascii_case(candidate))
        })
    {
        return true;
    }
    path.file_name()
        .and_then(mime::by_name)
        .is_some_and(|m| thumb_providers::decodes_on_worker(m.as_str()))
}

fn is_page_member(member: &archive::Member) -> bool {
    member.regular && !member.encrypted && is_readable_image_name(&member.name)
}

/// Decide whether an archive's member listing represents an image-bearing
/// archive suitable for direct lightweight image reading.
pub fn is_image_archive_members(members: &[archive::Member]) -> bool {
    let mut images = 0usize;
    let mut substantive_files = 0usize;
    for member in members {
        if !member.regular || member.encrypted || is_hidden_or_sidecar_path(&member.name) {
            continue;
        }
        if is_readable_image_name(&member.name) {
            images += 1;
            substantive_files += 1;
        } else if !is_metadata_file(&member.name) {
            substantive_files += 1;
        }
    }
    images > 0 && images * 2 >= substantive_files
}

fn sorted_image_pages(members: &[archive::Member]) -> Vec<archive::Member> {
    let mut pages: Vec<archive::Member> = members
        .iter()
        .filter(|m| is_page_member(m))
        .cloned()
        .collect();
    pages.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    pages
}

/// Pin matched search-hit pages to the front of `pages`, returning the
/// reordered page list, per-page labels (`★ P.<n>`), and clickable outlines.
pub fn apply_hit_pinning(
    pages: Vec<archive::Member>,
    hits: Option<&[ArchiveHit]>,
) -> (Vec<archive::Member>, Vec<String>, Vec<Outline>) {
    page_order(pages, hits, false)
}

fn page_order(
    pages: Vec<archive::Member>,
    hits: Option<&[ArchiveHit]>,
    only: bool,
) -> (Vec<archive::Member>, Vec<String>, Vec<Outline>) {
    let Some(hits) = hits.filter(|h| !h.is_empty()) else {
        return (pages, Vec::new(), Vec::new());
    };

    let numbered: Vec<(u32, archive::Member)> = pages
        .into_iter()
        .enumerate()
        .map(|(i, m)| (u32::try_from(i + 1).unwrap_or(u32::MAX), m))
        .collect();

    let mut pinned: Vec<(u32, archive::Member)> = Vec::new();
    let mut pinned_indices: HashSet<u64> = HashSet::new();

    for hit in hits {
        if let Some((orig_page, member)) = numbered
            .iter()
            .find(|(_, m)| m.index == hit.member_index || m.name == hit.member_path)
            && pinned_indices.insert(member.index)
        {
            pinned.push((*orig_page, member.clone()));
        }
    }

    if pinned.is_empty() {
        let restored = numbered.into_iter().map(|(_, m)| m).collect();
        return (restored, Vec::new(), Vec::new());
    }

    let rest: Vec<(u32, archive::Member)> = numbered
        .into_iter()
        .filter(|(_, m)| !only && !pinned_indices.contains(&m.index))
        .collect();

    let mut ordered_pages = Vec::with_capacity(pinned.len() + rest.len());
    let mut labels = Vec::with_capacity(pinned.len() + rest.len());
    let mut outlines = Vec::with_capacity(pinned.len() + 2);

    outlines.push(Outline {
        title: words!(
            light_reader_hits_heading = "★ Matched pages ({ $count })",
            count = pinned.len()
        )
        .say(),
        depth: 0,
        page: Some(1),
    });

    for (idx, (orig_page, member)) in pinned.into_iter().enumerate() {
        let doc_page = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        labels.push(format!("★ P.{orig_page}"));
        outlines.push(Outline {
            title: format!("★ P.{orig_page} · {}", member.file_name()),
            depth: 1,
            page: Some(doc_page),
        });
        ordered_pages.push(member);
    }

    if let Some((first_rest_orig, _)) = rest.first() {
        let rest_start = u32::try_from(ordered_pages.len() + 1).unwrap_or(u32::MAX);
        outlines.push(Outline {
            title: words!(
                light_reader_full_order = "Full order (from P.{ $page })",
                page = *first_rest_orig
            )
            .say(),
            depth: 0,
            page: Some(rest_start),
        });
    }

    for (orig_page, member) in rest {
        labels.push(format!("P.{orig_page}"));
        ordered_pages.push(member);
    }

    (ordered_pages, labels, outlines)
}

fn comic_info_member(members: &[archive::Member]) -> Option<&archive::Member> {
    members
        .iter()
        .filter(|m| {
            m.regular
                && !m.encrypted
                && m.size <= INFO_BYTES
                && !is_hidden_or_sidecar_path(&m.name)
                && m.file_name().eq_ignore_ascii_case("ComicInfo.xml")
        })
        .min_by_key(|m| m.name.matches('/').count())
}

fn declared_direction(info: &[u8]) -> Option<Direction> {
    let text = inspection::decode(info).0;
    let doc = inspection::xml_document(&text).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("ComicInfo") {
        return None;
    }
    root.children()
        .find(|node| node.has_tag_name("Manga"))?
        .text()?
        .trim()
        .eq_ignore_ascii_case("YesAndRightToLeft")
        .then_some(Direction::RightToLeft)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

#[derive(Default)]
struct ArchiveProbeCache {
    entries: Mutex<HashMap<PathBuf, (FileStamp, bool)>>,
}

impl ArchiveProbeCache {
    fn is_image_archive(&self, path: &Path) -> bool {
        if !is_standard_archive_path(path) && !is_comic_archive_path(path) {
            return false;
        }
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let stamp = FileStamp {
            modified: meta.modified().ok(),
            len: meta.len(),
        };
        {
            let guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&(cached_stamp, result)) = guard.get(path)
                && cached_stamp == stamp
            {
                return result;
            }
        }

        let cancel = CancelToken::new();
        let result = archive::Session::open(path.to_path_buf(), &cancel)
            .and_then(|session| session.list(Bounds::QUICK, &cancel))
            .is_ok_and(|listing| is_image_archive_members(&listing.members));

        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= PROBE_CACHE_CAP {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (stamp, result));
        result
    }
}

struct ArchiveLightReader {
    app: Weak<App>,
    probe_cache: Arc<ArchiveProbeCache>,
}

impl ArchiveLightReader {
    fn active_hits(&self, path: &Path, cancel: &CancelToken) -> Option<Vec<ArchiveHit>> {
        let app = self.app.upgrade()?;
        if let Some(hits) = skwir_plugin_search_pool::active_archive_hits(&app, path) {
            return Some(hits);
        }
        let filter = query_hits::active_query_tag_filter(&app)?;
        skwir_plugin_search_pool::query_hits::hits_for(&app, path, &filter, cancel)
    }
}

impl PreviewProvider for ArchiveLightReader {
    fn id(&self) -> &'static str {
        ARCHIVE_READER_ID
    }

    fn priority(&self) -> i32 {
        20
    }

    fn accepts(&self, req: &PreviewRequest) -> bool {
        let Ok(path) = req.entry.resolve() else {
            return false;
        };
        if is_standard_archive_path(&path) {
            return self.probe_cache.is_image_archive(&path);
        }
        if is_comic_archive_path(&path) {
            let cancel = CancelToken::new();
            return self.active_hits(&path, &cancel).is_some();
        }
        false
    }

    fn open_document(
        &self,
        req: &PreviewRequest,
        lifetime: &CancelToken,
    ) -> anyhow::Result<Option<Arc<dyn DocumentSession>>> {
        let held = req.held()?;
        let archive_path = req.entry.resolve().ok();
        let session = archive::Session::open(held.whereabouts_for_program(lifetime)?, lifetime)?;
        let listing = session.list(Bounds::QUICK, lifetime)?;
        let pages = sorted_image_pages(&listing.members);
        if pages.is_empty() {
            return Ok(None);
        }

        let app = self.app.upgrade();
        let setting = |key| app.as_ref().and_then(|a| a.settings.get::<bool>(key));
        let pin = setting(skwir_plugin_search_pool::SETTING_PIN_HITS).unwrap_or(true);
        let only = setting(skwir_plugin_search_pool::SETTING_MATCHED_ONLY).unwrap_or(false);
        let hits = archive_path.as_deref().filter(|_| pin || only)
            .and_then(|p| self.active_hits(p, lifetime));
        let (pages, labels, outlines) = page_order(pages, hits.as_deref(), only);
        let count = u32::try_from(pages.len())?;
        let mut reader = ArchiveImageDocument {
            session,
            _held: held,
            pages,
            read: Mutex::default(),
            info: DocumentInfo {
                pages: count,
                outlines,
                reflowable: false,
                labels,
                direction: None,
            },
        };
        if let Some(info) = comic_info_member(&listing.members) {
            let (_, said) = reader.bytes_with(req.page.clamp(1, count), Some(info), lifetime);
            reader.info.direction = said.as_deref().and_then(declared_direction);
        }
        Ok(Some(Arc::new(reader)))
    }
}

struct ArchiveImageDocument {
    session: archive::Session,
    _held: Arc<Held>,
    pages: Vec<archive::Member>,
    read: Mutex<VecDeque<(u32, Arc<Vec<u8>>)>>,
    info: DocumentInfo,
}

impl ArchiveImageDocument {
    fn bytes(&self, number: u32, cancel: &CancelToken) -> anyhow::Result<Arc<Vec<u8>>> {
        self.bytes_with(number, None, cancel).0
    }

    fn bytes_with(
        &self,
        number: u32,
        beside: Option<&archive::Member>,
        cancel: &CancelToken,
    ) -> (anyhow::Result<Arc<Vec<u8>>>, Option<Vec<u8>>) {
        let kept = || {
            self.read
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if beside.is_none()
            && let Some((_, bytes)) = kept().iter().find(|(page, _)| *page == number)
        {
            return (Ok(Arc::clone(bytes)), None);
        }
        let wanted: Vec<archive::Member> = {
            let read = kept();
            (number..=number.saturating_add(AHEAD).min(self.info.pages))
                .filter(|&page| page == number || !read.iter().any(|(kept, _)| *kept == page))
                .map(|page| self.pages[page as usize - 1].clone())
                .chain(beside.cloned())
                .collect()
        };
        let mut asked = None;
        let mut told = None;
        let done = self
            .session
            .read(&wanted, Bounds::QUICK, cancel, |member, bytes| {
                if beside.is_some_and(|b| b.index == member.index) {
                    told = Some(bytes);
                    return;
                }
                let Some(page) = self.pages.iter().position(|p| p.index == member.index) else {
                    return;
                };
                let (page, bytes) = (page as u32 + 1, Arc::new(bytes));
                if page == number {
                    asked = Some(Arc::clone(&bytes));
                }
                let mut read = kept();
                read.push_back((page, bytes));
                while read.iter().map(|(_, b)| b.len()).sum::<usize>() > KEPT_BYTES
                    && read.len() > 1
                {
                    read.pop_front();
                }
            });
        let page = match (asked, done) {
            (Some(bytes), _) => Ok(bytes),
            (None, Err(error)) => Err(error),
            (None, Ok(())) => Err(anyhow!("the page was not read from the archive")),
        };
        (page, told)
    }
}

impl DocumentSession for ArchiveImageDocument {
    fn info(&self) -> &DocumentInfo {
        &self.info
    }

    fn draws_parts(&self) -> bool {
        true
    }

    fn render(&self, page: u32, side: u32, cancel: &CancelToken) -> anyhow::Result<DocumentPage> {
        let number = page.clamp(1, self.info.pages);
        let decoded = inspection::picture(&self.bytes(number, cancel)?, side)?;
        Ok(DocumentPage {
            width: decoded.width,
            height: decoded.height,
            pixels: decoded.rgba,
            order: PixelOrder::Rgba,
            content: Arc::new(PageContent {
                page: number,
                width: decoded.own.0 as f32,
                height: decoded.own.1 as f32,
                chars: Vec::new(),
                links: Vec::new(),
            }),
            part: None,
        })
    }

    fn render_part(
        &self,
        page: u32,
        side: u32,
        part: Part,
        cancel: &CancelToken,
    ) -> anyhow::Result<DocumentPage> {
        let number = page.clamp(1, self.info.pages);
        let bytes = self.bytes(number, cancel)?;
        let (decoded, drawn) = inspection::picture_part(&bytes, part, side)?;
        Ok(DocumentPage {
            width: decoded.width,
            height: decoded.height,
            pixels: decoded.rgba,
            order: PixelOrder::Rgba,
            content: Arc::new(PageContent {
                page: number,
                width: decoded.own.0 as f32,
                height: decoded.own.1 as f32,
                chars: Vec::new(),
                links: Vec::new(),
            }),
            part: Some(drawn),
        })
    }

    fn search(&self, _query: &str, _cancel: &CancelToken) -> anyhow::Result<Vec<SearchHit>> {
        Ok(Vec::new())
    }
}

/// Companion `Way` allowing users to switch an image archive back to its file
/// tree whenever desired, with dot-folders (`.ts/`, `__MACOSX`) sorted to the
/// bottom instead of crowding the top.
struct ArchiveTreeWay {
    probe_cache: Arc<ArchiveProbeCache>,
}

impl PreviewProvider for ArchiveTreeWay {
    fn id(&self) -> &'static str {
        ARCHIVE_TREE_WAY_ID
    }

    fn way(&self) -> Option<Way> {
        Some(Way {
            label: words!(light_reader_archive_tree_label = "File list"),
            tip: words!(
                light_reader_archive_tree_tip =
                    "Browse all files in the archive (hidden folders sorted last)"
            ),
            icon: "archive",
            folders: false,
        })
    }

    fn accepts(&self, req: &PreviewRequest) -> bool {
        let Ok(path) = req.entry.resolve() else {
            return false;
        };
        is_standard_archive_path(&path) && self.probe_cache.is_image_archive(&path)
    }

    fn inspect(
        &self,
        req: &PreviewRequest,
        _view: &InspectRequest,
        cancel: &CancelToken,
    ) -> anyhow::Result<Option<Inspection>> {
        let held = req.held()?;
        let session = archive::Session::open(held.whereabouts_for_program(cancel)?, cancel)?;
        let listing = session.list(Bounds::QUICK, cancel)?;
        let rows = build_clean_archive_rows(&listing.members, cancel)?;
        let file_count = listing.members.iter().filter(|m| !m.directory).count();
        Ok(Some(Inspection {
            kind: InspectionKind::Archive,
            title: words!(
                light_reader_archive_files_count = "{ $count } files",
                count = file_count
            ),
            columns: vec![
                words!(light_reader_col_name = "Name"),
                words!(light_reader_col_size = "Size"),
                words!(light_reader_col_status = "Status"),
            ],
            rows,
            ..Inspection::default()
        }))
    }

    fn extract(
        &self,
        req: &PreviewRequest,
        _view: &InspectRequest,
        target: &str,
        into: &Path,
        cancel: &CancelToken,
    ) -> anyhow::Result<Option<Member>> {
        let index: u64 = target
            .parse()
            .ok()
            .ok_or_else(|| anyhow!("invalid member target"))?;
        let held = req.held()?;
        let session = archive::Session::open(held.whereabouts_for_program(cancel)?, cancel)?;
        let listing = session.list(Bounds::QUICK, cancel)?;
        let Some(member) = listing.members.iter().find(|m| m.index == index).cloned() else {
            return Ok(None);
        };
        let mut extracted = None;
        session.read(
            std::slice::from_ref(&member),
            Bounds::QUICK,
            cancel,
            |_m, bytes| {
                extracted = Some(bytes);
            },
        )?;
        let Some(bytes) = extracted else {
            return Ok(None);
        };
        let file_name = member.file_name().to_owned();
        let out_path = into.join(&file_name);
        fs::write(&out_path, bytes)?;
        Ok(Some(Member {
            name: file_name,
            path: out_path,
            own_file: false,
        }))
    }
}

/// Build archive tree rows with normal entries first and hidden/dot-folder
/// entries (`.ts/`, `__MACOSX`, `.DS_Store`) sorted to the bottom.
pub fn build_clean_archive_rows(
    members: &[archive::Member],
    cancel: &CancelToken,
) -> anyhow::Result<Vec<Row>> {
    let mut rows = BTreeMap::new();
    for member in members {
        inspection::check(cancel)?;
        let parts: Vec<_> = member.name.split('/').filter(|p| !p.is_empty()).collect();
        for end in 1..=parts.len() {
            let name: Vec<String> = parts[..end].iter().map(|s| (*s).to_owned()).collect();
            let directory = end < parts.len() || member.directory;
            let bytes = (!directory)
                .then(|| u64::try_from(member.size).ok())
                .flatten();
            rows.entry(name).or_insert_with(|| Row {
                cells: vec![
                    parts[end - 1].into(),
                    bytes.map(inspection::size).unwrap_or_default(),
                    if directory || (member.regular && !member.encrypted) {
                        String::new()
                    } else if member.encrypted {
                        "Encrypted".into()
                    } else {
                        "Special".into()
                    },
                ],
                bytes,
                depth: end - 1,
                branch: directory,
                target: (!directory && member.regular && !member.encrypted)
                    .then(|| member.index.to_string()),
                section: None,
                graph: None,
            });
        }
    }
    let mut ordered: Vec<(Vec<(bool, bool, String, String)>, Row)> = rows
        .iter()
        .map(|(path, row)| {
            let key = path
                .iter()
                .enumerate()
                .map(|(i, part)| {
                    let branch = rows.get(&path[..=i]).is_some_and(|r| r.branch);
                    let hidden = is_hidden_or_sidecar_path(part);
                    (hidden, !branch, part.to_lowercase(), part.clone())
                })
                .collect();
            (key, row.clone())
        })
        .collect();
    ordered.sort_by(|a, b| {
        for (ka, kb) in a.0.iter().zip(b.0.iter()) {
            let ord =
                ka.0.cmp(&kb.0)
                    .then_with(|| ka.1.cmp(&kb.1))
                    .then_with(|| natural_cmp(&ka.2, &kb.2))
                    .then_with(|| ka.3.cmp(&kb.3));
            if ord != Ordering::Equal {
                return ord;
            }
        }
        a.0.len().cmp(&b.0.len())
    });
    Ok(ordered.into_iter().map(|(_, row)| row).collect())
}

/// Folder `Way` (`图集`, `folders: true`): lists only naturally-sorted readable
/// images inside a folder (skipping `.ts/`, `tsm.json`, and hidden files).
struct FolderGalleryWay;

fn collect_folder_images(dir: &Path, cancel: &CancelToken) -> Vec<(String, PathBuf, Option<u64>)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    let mut subdirs = Vec::new();
    for entry in rd.flatten() {
        if cancel.is_cancelled() || out.len() >= FOLDER_GALLERY_MAX_IMAGES {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_hidden_or_sidecar_path(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_file() && is_readable_image_name(&name) {
            let bytes = entry.metadata().ok().map(|m| m.len());
            out.push((name, path, bytes));
        } else if ft.is_dir() {
            subdirs.push((name, path));
        }
    }
    if out.is_empty() {
        subdirs.sort_by(|a, b| natural_cmp(&a.0, &b.0));
        for (sub_name, sub_path) in subdirs {
            if cancel.is_cancelled() || out.len() >= FOLDER_GALLERY_MAX_IMAGES {
                break;
            }
            let Ok(sub_rd) = fs::read_dir(&sub_path) else {
                continue;
            };
            for entry in sub_rd.flatten() {
                if cancel.is_cancelled() || out.len() >= FOLDER_GALLERY_MAX_IMAGES {
                    break;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_hidden_or_sidecar_path(&name) {
                    continue;
                }
                if entry.file_type().is_ok_and(|ft| ft.is_file()) && is_readable_image_name(&name) {
                    let bytes = entry.metadata().ok().map(|m| m.len());
                    out.push((format!("{sub_name}/{name}"), entry.path(), bytes));
                }
            }
        }
    }
    out.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    out
}

fn folder_has_any_image(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut subdirs = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_hidden_or_sidecar_path(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_file() && is_readable_image_name(&name) {
            return true;
        }
        if ft.is_dir() && subdirs.len() < 16 {
            subdirs.push(entry.path());
        }
    }
    for sub in subdirs {
        let Ok(sub_rd) = fs::read_dir(&sub) else {
            continue;
        };
        for entry in sub_rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_hidden_or_sidecar_path(&name) {
                continue;
            }
            if entry.file_type().is_ok_and(|ft| ft.is_file()) && is_readable_image_name(&name) {
                return true;
            }
        }
    }
    false
}

impl PreviewProvider for FolderGalleryWay {
    fn id(&self) -> &'static str {
        FOLDER_GALLERY_WAY_ID
    }

    fn way(&self) -> Option<Way> {
        Some(Way {
            label: words!(light_reader_folder_gallery_label = "Gallery"),
            tip: words!(
                light_reader_folder_gallery_tip =
                    "List only images in this folder (skips .ts and JSON)"
            ),
            icon: "image",
            folders: true,
        })
    }

    fn accepts(&self, req: &PreviewRequest) -> bool {
        let Ok(path) = req.entry.resolve() else {
            return false;
        };
        path.is_dir() && folder_has_any_image(&path)
    }

    fn inspect(
        &self,
        req: &PreviewRequest,
        _view: &InspectRequest,
        cancel: &CancelToken,
    ) -> anyhow::Result<Option<Inspection>> {
        let dir = req.entry.resolve()?;
        if !dir.is_dir() {
            return Ok(None);
        }
        let images = collect_folder_images(&dir, cancel);
        if images.is_empty() {
            return Ok(None);
        }
        let rows: Vec<Row> = images
            .iter()
            .map(|(rel, _path, bytes)| Row {
                cells: vec![
                    rel.clone(),
                    bytes.map(inspection::size).unwrap_or_default(),
                    String::new(),
                ],
                bytes: *bytes,
                depth: 0,
                branch: false,
                target: Some(rel.clone()),
                section: None,
                graph: None,
            })
            .collect();
        Ok(Some(Inspection {
            kind: InspectionKind::Archive,
            title: words!(
                light_reader_folder_images_count = "{ $count } images",
                count = rows.len()
            ),
            columns: vec![
                words!(light_reader_col_image = "Image"),
                words!(light_reader_col_size = "Size"),
                words!(light_reader_col_status = "Status"),
            ],
            rows,
            ..Inspection::default()
        }))
    }

    fn extract(
        &self,
        req: &PreviewRequest,
        _view: &InspectRequest,
        target: &str,
        _into: &Path,
        _cancel: &CancelToken,
    ) -> anyhow::Result<Option<Member>> {
        if is_hidden_or_sidecar_path(target) || target.contains("..") {
            return Ok(None);
        }
        let dir = req.entry.resolve()?;
        let path = dir.join(target);
        if !path.is_file() {
            return Ok(None);
        }
        let name = path
            .file_name()
            .map_or_else(|| target.to_owned(), |n| n.to_string_lossy().into_owned());
        Ok(Some(Member {
            name,
            path,
            own_file: true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::app::AppConfig;

    fn mk_member(index: u64, name: &str, directory: bool) -> archive::Member {
        archive::Member {
            index,
            name: name.to_owned(),
            size: if directory { 0 } else { 1024 },
            directory,
            regular: !directory,
            encrypted: false,
            mtime: None,
            link: None,
            hardlink: None,
        }
    }

    #[test]
    fn image_archive_detection_skips_tagspaces_and_json_sidecars() {
        let manga_zip = vec![
            mk_member(0, ".ts/", true),
            mk_member(1, ".ts/tsm.json", false),
            mk_member(2, ".ts/001.avif.json", false),
            mk_member(3, "__MACOSX/._001.avif", false),
            mk_member(4, "001.avif", false),
            mk_member(5, "002.webp", false),
            mk_member(6, "info.json", false),
        ];
        assert!(is_image_archive_members(&manga_zip));

        let code_zip = vec![
            mk_member(0, "src/main.rs", false),
            mk_member(1, "Cargo.toml", false),
            mk_member(2, "README.md", false),
            mk_member(3, "assets/icon.png", false),
        ];
        assert!(!is_image_archive_members(&code_zip));
    }

    #[test]
    fn clean_archive_rows_sorts_dot_folders_to_bottom() {
        let members = vec![
            mk_member(0, ".ts/tsm.json", false),
            mk_member(1, "010.jpg", false),
            mk_member(2, "002.jpg", false),
            mk_member(3, "__MACOSX/._002.jpg", false),
        ];
        let rows = build_clean_archive_rows(&members, &CancelToken::new()).unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r.cells[0].as_str()).collect();
        assert_eq!(names[0], "002.jpg");
        assert_eq!(names[1], "010.jpg");
        assert_eq!(names[2], ".ts");
    }

    #[test]
    fn folder_gallery_skips_ts_folder_and_sorts_naturally() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".ts")).unwrap();
        fs::write(tmp.path().join(".ts/tsm.json"), b"{}").unwrap();
        fs::write(tmp.path().join("page10.webp"), b"img").unwrap();
        fs::write(tmp.path().join("page2.avif"), b"img").unwrap();
        fs::write(tmp.path().join("notes.json"), b"{}").unwrap();

        assert!(folder_has_any_image(tmp.path()));
        let imgs = collect_folder_images(tmp.path(), &CancelToken::new());
        let names: Vec<&str> = imgs.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, vec!["page2.avif", "page10.webp"]);
    }

    #[test]
    fn hit_pinning_moves_matched_pages_to_front_with_labels_and_outlines() {
        let pages = vec![
            mk_member(10, "001.avif", false),
            mk_member(11, "002.avif", false),
            mk_member(12, "003.avif", false),
            mk_member(13, "004.avif", false),
        ];
        let hits = vec![
            ArchiveHit {
                archive_path: PathBuf::from("/lib/book.zip"),
                member_index: 12,
                member_path: "003.avif".into(),
                page_num: 3,
            },
            ArchiveHit {
                archive_path: PathBuf::from("/lib/book.zip"),
                member_index: 13,
                member_path: "004.avif".into(),
                page_num: 4,
            },
        ];

        let (subset, labels, outlines) = page_order(pages.clone(), Some(&hits), true);
        assert_eq!(subset.iter().map(|p| p.index).collect::<Vec<_>>(), [12, 13]);
        assert_eq!(labels, ["★ P.3", "★ P.4"]);
        assert_eq!(outlines.len(), 3);
        let (plain, labels, _) = page_order(pages.clone(), None, false);
        assert_eq!(plain[0].index, 10);
        assert!(labels.is_empty());
        let (ordered, labels, outlines) = apply_hit_pinning(pages, Some(&hits));
        let names: Vec<&str> = ordered.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["003.avif", "004.avif", "001.avif", "002.avif"]);
        assert_eq!(labels, vec!["★ P.3", "★ P.4", "P.1", "P.2"]);
        assert_eq!(outlines.len(), 4);
        assert_eq!(outlines[0].title, "★ Matched pages (2)");
        assert_eq!(outlines[1].title, "★ P.3 · 003.avif");
        assert_eq!(outlines[1].page, Some(1));
        assert_eq!(outlines[2].title, "★ P.4 · 004.avif");
        assert_eq!(outlines[2].page, Some(2));
        assert_eq!(outlines[3].title, "Full order (from P.1)");
        assert_eq!(outlines[3].page, Some(3));
    }

    #[test]
    fn plugin_registers_preview_menu_and_folder_image_fallbacks() {
        let tmp = tempfile::tempdir().unwrap();
        let app = App::new(AppConfig::ephemeral(tmp.path())).unwrap();
        app.plugins.add(Arc::new(LightReaderPlugin), &app);

        let names: Vec<toml::Table> = app.settings.get(FOLDER_PREVIEW_NAMES_KEY).unwrap();
        let flat: Vec<String> = names
            .iter()
            .filter_map(|t| {
                t.get("name")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        assert!(flat.iter().any(|n| n == "cover.*"));
        assert!(flat.iter().any(|n| n == "*.avif"));
        assert!(flat.iter().any(|n| n == "*.webp"));

        let preview_items: Vec<_> = app
            .registry
            .menus
            .all()
            .into_iter()
            .filter(|m| m.menu == "preview" && &*m.command.name == CMD_OPEN_IN_VENIRE)
            .collect();
        assert_eq!(preview_items.len(), 1);
    }
}
