//! Skwir plugin: SQLite-backed incremental search presets (`pool:/<preset_id>`).
//!
//! Inspired by Ptilo's local collection pool (`local_pool_repo.rs`), each saved
//! search preset materializes its matched file paths (including archives whose
//! internal pages match per-page `TagSpaces` or inline `[tag]` criteria) into a
//! local SQLite pool alongside directory and archive watermarks.

mod archive_index;
pub mod fold_edit;
mod pool_folds;
mod provider;
pub mod query_hits;
mod refresh;
mod store;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};

use parking_lot::Mutex;
use skwir_core::app::{App, NotifyAction, NotifyLevel};
use skwir_core::cancel::CancelToken;
use skwir_core::command::{Invocation, Outcome, Topic};
use skwir_core::grouping::GroupBy;
use skwir_core::location::{SortKey, SortSpec};
use skwir_core::os_path::{PathArg, as_compared};
use skwir_core::permissions::{Capabilities, Capability};
use skwir_core::plugin::{Group, Plugin};
use skwir_core::registry::{MenuItem, Opens, Place, groups};
use skwir_core::scheduler::Priority;
use skwir_core::settings::SettingSpec;
use skwir_core::words;
use skwir_core::words::Words;
use skwir_core::workspace::PaneId;

pub use archive_index::{
    attach_matched_cover, is_archive_path, mark_match, scan_archive_members,
};
pub use provider::{SCHEME, location_of, preset_id_of};
pub use refresh::{RefreshReport, ensure_archive_members, matches_preset};
pub use store::{
    ArchiveHit, ArchiveMember, PoolItem, PoolStore, PresetResume, PresetSummary, SearchPreset,
};

pub const ID: &str = "search_pool";
pub(crate) const RESUME_PROMPT_OWNER: &str = "search_pool.resume";

pub const SETTING_ARCHIVE_CACHE: &str = "search_pool.archive_cache";
pub const SETTING_INNER_PAGE_DISCOVERY: &str = "search_pool.inner_page_discovery";
pub const SETTING_MATCHED_COVERS: &str = "search_pool.matched_covers";
pub const SETTING_PIN_HITS: &str = "search_pool.pin_hits";
pub const SETTING_MATCHED_ONLY: &str = "search_pool.matched_only";
pub const SETTING_RESUME_PROMPT: &str = "search_pool.resume_prompt";

const ALL_TOGGLE_KEYS: &[&str] = &[
    SETTING_ARCHIVE_CACHE,
    SETTING_INNER_PAGE_DISCOVERY,
    SETTING_MATCHED_COVERS,
    SETTING_PIN_HITS,
    SETTING_MATCHED_ONLY,
    SETTING_RESUME_PROMPT,
];

pub fn archive_cache_enabled(app: &App) -> bool {
    app.settings.get::<bool>(SETTING_ARCHIVE_CACHE).unwrap_or(true)
}

pub fn inner_page_discovery_enabled(app: &App) -> bool {
    app.settings
        .get::<bool>(SETTING_INNER_PAGE_DISCOVERY)
        .unwrap_or(true)
}

pub fn matched_covers_enabled(app: &App) -> bool {
    app.settings
        .get::<bool>(SETTING_MATCHED_COVERS)
        .unwrap_or(true)
}

pub fn resume_prompt_enabled(app: &App) -> bool {
    app.settings.get::<bool>(SETTING_RESUME_PROMPT).unwrap_or(true)
}

/// Process-local registry mapping each active `App` address to its `PoolStore`
/// so sibling plugins (such as `skwir-plugin-light-reader`) can query active
/// search-preset archive hits without introducing circular dependencies.
static ACTIVE_STORES: LazyLock<Mutex<HashMap<usize, Weak<PoolStore>>>> =
    LazyLock::new(Default::default);

fn register_active_store(app: &App, store: &Arc<PoolStore>) {
    let mut map = ACTIVE_STORES.lock();
    map.retain(|_, weak| weak.strong_count() > 0);
    map.insert(std::ptr::from_ref(app) as usize, Arc::downgrade(store));
}

fn unregister_active_store(app: &App) {
    ACTIVE_STORES
        .lock()
        .remove(&(std::ptr::from_ref(app) as usize));
}

/// If the active pane in `app` is currently viewing a `pool:/<preset_id>`
/// search preset and `archive_path` has internal page hits for that preset,
/// returns the ordered list of matched pages.
pub fn active_archive_hits(app: &App, archive_path: &Path) -> Option<Vec<ArchiveHit>> {
    archive_hits_in_pane(app, None, archive_path)
}

pub fn archive_hits_in_pane(app: &App, pane: Option<PaneId>, archive_path: &Path) -> Option<Vec<ArchiveHit>> {
    let preset_id = {
        let ws = app.workspace.read();
        let loc = match pane { Some(id) => ws.pane(id)?, None => ws.active() }.location()?;
        preset_id_of(loc)?
    };
    let store = {
        let map = ACTIVE_STORES.lock();
        map.get(&(std::ptr::from_ref(app) as usize))
            .and_then(Weak::upgrade)?
    };
    let hits = store
        .preset_archive_hits_for(&preset_id, archive_path)
        .ok()?;
    (!hits.is_empty()).then_some(hits)
}

fn active_store(app: &App) -> Option<Arc<PoolStore>> {
    let map = ACTIVE_STORES.lock();
    map.get(&(std::ptr::from_ref(app) as usize))
        .and_then(Weak::upgrade)
}

/// Load (or incrementally scan and persist into SQLite) the image members of
/// `archive_path` using the active `App`'s `PoolStore`. Returns `None` when
/// no store is registered or the archive worker is unavailable, allowing
/// callers to fall back to an in-memory cache.
pub fn cached_archive_members(
    app: &App,
    archive_path: &Path,
    cancel: &CancelToken,
) -> Option<Vec<ArchiveMember>> {
    if !archive_cache_enabled(app) {
        return None;
    }
    let store = active_store(app)?;
    let meta = std::fs::metadata(archive_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let size = i64::try_from(meta.len()).unwrap_or(0);
    if !matches!(store.archive_watermark(archive_path), Ok(Some((m, s))) if m == mtime_secs && s == size)
        && skwir_platform::archive::worker_path().is_none()
    {
        return None;
    }
    let (members, _) =
        refresh::ensure_archive_members(&store, archive_path, mtime_secs, size, false, cancel)
            .ok()?;
    Some(members)
}

/// Find cached archives in SQLite whose inner pages match all `include_tags`
/// and none of `exclude_tags`, optionally restricted to paths under `root`.
pub fn find_matching_archives(
    app: &App,
    root: Option<&Path>,
    include_tags: &[String],
    exclude_tags: &[String],
) -> Option<Vec<(PathBuf, Vec<ArchiveHit>)>> {
    if !inner_page_discovery_enabled(app) {
        return None;
    }
    let store = active_store(app)?;
    store
        .find_archives_matching_tags(root, include_tags, exclude_tags)
        .ok()
}

fn active_resume_target(loc: &skwir_core::location::Location) -> Option<(String, bool, String)> {
    if let Some(id) = preset_id_of(loc) {
        return Some((id.clone(), true, id));
    }
    if &*loc.scheme == "query" {
        let label = if loc.rest.trim().is_empty() {
            loc.to_string()
        } else {
            loc.rest.clone()
        };
        return Some((loc.to_string(), false, label));
    }
    None
}

fn load_resume(store: &PoolStore, key: &str) -> anyhow::Result<Option<PresetResume>> {
    if let Some(r) = store.get_preset_resume(key)? {
        return Ok(Some(r));
    }
    store.get_location_resume(key)
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct SaveArgs {
    /// Display name of the preset.
    #[serde(default)]
    name: String,
    /// Optional explicit preset ID (auto-generated from name when omitted).
    #[serde(default)]
    preset_id: Option<String>,
    /// Root folder to scope the preset to; defaults to the active pane folder or home.
    #[serde(default)]
    root: Option<PathArg>,
    /// Required tags (file must match all).
    #[serde(default)]
    include_tags: Vec<String>,
    /// Excluded tags (file must match none).
    #[serde(default)]
    exclude_tags: Vec<String>,
    /// Case-insensitive filename substring filter.
    #[serde(default)]
    name_contains: String,
    /// Allowed file extensions (e.g. `["avif", "png"]`).
    #[serde(default)]
    extensions: Vec<String>,
    /// Include hidden files/folders.
    #[serde(default)]
    include_hidden: bool,
    /// Optional compact query string (`tag:fav -tag:wip ext:avif name_keyword`)
    /// parsed when the user creates a preset from a single-line prompt.
    #[serde(default)]
    spec: Option<String>,
    /// Active pane (for inferring `root` when omitted).
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct RefreshArgs {
    /// Specific preset ID to refresh; refreshes all presets when omitted.
    #[serde(default)]
    preset_id: Option<String>,
    /// Ignore directory mtime watermarks and force a full rescan.
    #[serde(default)]
    force: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct DeleteArgs {
    preset_id: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct RenameArgs {
    preset_id: String,
    name: String,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct EmptyArgs {}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct RecordOpenedArgs {
    path: PathArg,
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct ResumePromptArgs {
    #[serde(default)]
    preset_id: Option<String>,
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct ResumeJumpArgs {
    #[serde(default)]
    preset_id: Option<String>,
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct ResumeApplyArgs {
    #[serde(default)]
    preset_id: Option<String>,
    #[serde(default)]
    restore_sort: bool,
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct MatchedHitsArgs {
    path: PathArg,
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct ToggleSettingArgs {
    key: String,
}

type FoldSnapshots = HashMap<String, (PathBuf, fold_edit::SavedFolds)>;

#[derive(Clone)]
struct Runtime {
    fold_snapshots: Arc<Mutex<FoldSnapshots>>,
    store: Arc<PoolStore>,
    pools: Arc<provider::PoolLocations>,
    refreshing: Arc<Mutex<HashSet<String>>>,
    lifetime: CancelToken,
}

impl Runtime {
    fn publish_sidebar(&self, app: &App) {
        let Ok(summaries) = self.store.list_preset_summaries(4) else {
            return;
        };
        let Ok(folds) = self.store.all_folds() else { return };
        *self.fold_snapshots.lock() = summaries.iter().filter_map(|s| {
            let id = &s.preset.preset_id;
            Some((id.clone(), (s.preset.root_path.clone(), folds.get(id)?.clone())))
        }).collect();
        let places = summaries.into_iter().map(|summary| {
            let id = summary.preset.preset_id.clone();
            let name = summary.preset.name.clone();
            let preview = summary.preview_text();
            let loc = location_of(&id);
            let rename = Invocation::with_args(
                "ui.ask",
                &serde_json::json!({
                    "title": words!(search_pool_rename_prompt = "Rename search preset { $name }", name = name.as_str()).to_data(),
                    "accept": words!(search_pool_rename_accept = "Rename").to_data(),
                    "placeholder": words!(search_pool_rename_placeholder = "New preset name").to_data(),
                    "text": name,
                    "command": "pool.rename",
                    "args": { "preset_id": id },
                    "field": "name",
                }),
            );
            let mut menu = vec![
                MenuItem::new(
                    "place",
                    words!(search_pool_menu_refresh = "Refresh incrementally"),
                    "refresh",
                    100,
                    Invocation::with_args("pool.refresh", &serde_json::json!({ "preset_id": id })),
                ),
                MenuItem::new(
                    "place",
                    words!(search_pool_menu_rebuild = "Force full rebuild"),
                    "refresh",
                    110,
                    Invocation::with_args(
                        "pool.refresh",
                        &serde_json::json!({ "preset_id": id, "force": true }),
                    ),
                ),
                MenuItem::new(
                    "place",
                    words!(search_pool_menu_rename = "Rename…"),
                    "rename",
                    200,
                    rename.clone(),
                ),
                MenuItem::new(
                    "place",
                    words!(search_pool_menu_delete = "Delete search preset"),
                    "trash",
                    290,
                    Invocation::with_args("pool.delete", &serde_json::json!({ "preset_id": id })),
                ),
            ];
            let activate = folds.get(&id).map(|saved| {
                fold_edit::menu(saved, &mut menu, Invocation::new("pool.edit_folds").with("preset_id", &id));
                Invocation::new("pool.open_folded").with("preset_id", &id)
            });
            Place {
                activate,
                menu,
                forget: Some(Invocation::with_args(
                    "pool.delete",
                    &serde_json::json!({ "preset_id": id }),
                )),
                rename: Some(rename),
                opens: Opens::AsKept(None),
                tip: preview.map(Words::as_written),
                ..Place::new(groups::SEARCHES.id, Words::as_written(name), "search", loc)
            }
        });
        if app.registry.places.replace_owner(ID, places) {
            app.wake();
        }
    }

    fn schedule_refresh(&self, app: &App, preset_id: &str, force: bool) {
        {
            let mut active = self.refreshing.lock();
            if !active.insert(preset_id.to_owned()) {
                return;
            }
        }
        let runtime = self.clone();
        let weak = app.weak();
        let id = preset_id.to_owned();
        let cancel = self.lifetime.child();
        app.scheduler.spawn(
            Priority::Background,
            "search_pool.refresh",
            cancel.clone(),
            move || {
                struct Guard {
                    set: Arc<Mutex<HashSet<String>>>,
                    id: String,
                }
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.set.lock().remove(&self.id);
                    }
                }
                let _guard = Guard {
                    set: Arc::clone(&runtime.refreshing),
                    id: id.clone(),
                };
                let Some(app) = weak.upgrade() else { return };
                let Ok(Some(preset)) = runtime.store.get_preset(&id) else {
                    return;
                };
                match refresh::incremental_refresh_preset(
                    &app,
                    &runtime.store,
                    &preset,
                    force,
                    &cancel,
                ) {
                    Ok(report) => {
                        tracing::debug!(
                            preset = %id,
                            scanned = report.dirs_scanned,
                            skipped = report.dirs_skipped,
                            archives_scanned = report.archives_scanned,
                            archives_skipped = report.archives_skipped,
                            added = report.added,
                            removed = report.removed,
                            pruned = report.pruned,
                            "search_pool: refreshed preset"
                        );
                        runtime.pools.touch_preset(&id);
                        runtime.publish_sidebar(&app);
                    }
                    Err(error) => {
                        tracing::warn!("search_pool: refresh {id} failed: {error:#}");
                    }
                }
            },
        );
    }
}

/// Parse a compact single-line spec like `tag:fav -tag:wip ext:avif,png cover`.
fn apply_compact_spec(spec: &str, preset: &mut SearchPreset) {
    let mut name_parts = Vec::new();
    for raw in spec.split_whitespace() {
        if let Some(tag) = raw.strip_prefix("tag:").or_else(|| raw.strip_prefix('#')) {
            let tag = tag.trim();
            if !tag.is_empty()
                && !preset
                    .include_tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(tag))
            {
                preset.include_tags.push(tag.to_owned());
            }
        } else if let Some(tag) = raw.strip_prefix("-tag:").or_else(|| raw.strip_prefix("-#")) {
            let tag = tag.trim();
            if !tag.is_empty()
                && !preset
                    .exclude_tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(tag))
            {
                preset.exclude_tags.push(tag.to_owned());
            }
        } else if let Some(exts) = raw.strip_prefix("ext:") {
            for ext in exts.split(',') {
                let ext = ext.trim().trim_start_matches('.');
                if !ext.is_empty()
                    && !preset
                        .extensions
                        .iter()
                        .any(|e| e.eq_ignore_ascii_case(ext))
                {
                    preset.extensions.push(ext.to_owned());
                }
            }
        } else if raw == "hidden:true" {
            preset.include_hidden = true;
        } else {
            name_parts.push(raw);
        }
    }
    if preset.name_contains.trim().is_empty() && !name_parts.is_empty() {
        preset.name_contains = name_parts.join(" ");
    }
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_alphanumeric() {
            for low in ch.to_lowercase() {
                out.push(low);
            }
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        format!("preset-{}", store::now_secs())
    } else {
        trimmed
    }
}

fn resolve_db_path(app: &App) -> Option<PathBuf> {
    app.settings
        .data_path()
        .and_then(|p| p.parent().map(|d| d.join("search_pools.sqlite")))
        .or_else(|| {
            app.settings
                .path()
                .and_then(|p| p.parent().map(|d| d.join("search_pools.sqlite")))
        })
}

fn active_folder(app: &App, pane: Option<PaneId>) -> Option<PathBuf> {
    let pane = app.pane_or_active(pane);
    let ws = app.workspace.read();
    ws.pane(pane)
        .and_then(|p| p.location())
        .and_then(skwir_core::location::Location::path)
        .or_else(std::env::home_dir)
}

fn sort_key_to_str(key: SortKey) -> String {
    serde_json::to_value(key)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "name".to_owned())
}

fn parse_sort_key(raw: &str) -> Option<SortKey> {
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).ok()
}

fn group_by_to_opt(group: GroupBy) -> Option<String> {
    match group {
        GroupBy::None => None,
        other => serde_json::to_value(other)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned)),
    }
}

fn parse_group_by(raw: Option<&str>) -> GroupBy {
    raw.and_then(|s| serde_json::from_value(serde_json::Value::String(s.to_owned())).ok())
        .unwrap_or(GroupBy::None)
}

fn same_sort_spec(current: SortSpec, resume: &PresetResume) -> bool {
    sort_key_to_str(current.key) == resume.sort_key
        && current.ascending == resume.sort_ascending
        && current.folders_first == resume.folders_first
        && group_by_to_opt(current.group) == resume.group_by
        && (current.group == GroupBy::None || current.group_ascending == resume.group_ascending)
}

fn describe_sort(key: &str, ascending: bool, group_by: Option<&str>) -> String {
    let dir = if ascending { "↑" } else { "↓" };
    match group_by {
        Some(group) if !group.is_empty() && group != "none" => {
            format!("{key} {dir} · group:{group}")
        }
        _ => format!("{key} {dir}"),
    }
}

fn jump_to_resume_entry(app: &App, pane_id: PaneId, resume: &PresetResume) {
    let target_cmp = as_compared(&resume.path);
    let mut ws = app.workspace.write();
    if let Some(pane) = ws.pane_mut(pane_id) {
        let matched = pane.listing.iter().find_map(|entry| {
            let entry_path = pane.path_of(entry.id)?;
            (as_compared(&entry_path) == target_cmp).then_some(entry.id)
        });
        if let Some(id) = matched {
            pane.select_revealed(&[id]);
        } else {
            pane.reveal(std::ffi::OsString::from(&resume.file_name));
        }
    }
    drop(ws);
    app.wake();
}

/// The incremental search preset pool plugin.
#[derive(Default)]
pub struct SearchPoolPlugin {
    lifetime: Mutex<Option<CancelToken>>,
    runtime: Mutex<Option<Runtime>>,
}

impl std::fmt::Debug for SearchPoolPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchPoolPlugin").finish_non_exhaustive()
    }
}

impl Plugin for SearchPoolPlugin {
    fn id(&self) -> &'static str {
        ID
    }

    fn title(&self) -> Words {
        words!(search_pool_plugin_title = "Incremental Search Pool")
    }

    fn description(&self) -> Words {
        words!(
            search_pool_plugin_description = "Persist saved searches into a local SQLite incremental pool with per-page archive tag matching, temporary matched covers, and lightweight directory-watermark refreshes"
        )
    }

    fn group(&self) -> Option<Group> {
        Some(Group::Finding)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::of(&[Capability::Read])
    }

    fn on_disable(&self, app: &App) {
        app.take_back_question(RESUME_PROMPT_OWNER);
        unregister_active_store(app);
        if let Some(lifetime) = self.lifetime.lock().take() {
            lifetime.cancel();
        }
        *self.runtime.lock() = None;
    }

    fn register(&self, app: &App) {
        let lifetime = app.lifetime().child();
        if let Some(prev) = self.lifetime.lock().replace(lifetime.clone()) {
            prev.cancel();
        }
        let store = match resolve_db_path(app) {
            Some(path) => PoolStore::open(&path).or_else(|err| {
                tracing::warn!("search_pool: fallback to in-memory sqlite: {err:#}");
                PoolStore::open_in_memory()
            }),
            None => PoolStore::open_in_memory(),
        };
        let Ok(store) = store else {
            tracing::error!("search_pool: failed to initialize sqlite pool store");
            return;
        };
        let store = Arc::new(store);
        register_active_store(app, &store);
        let refreshing = Arc::new(Mutex::new(HashSet::new()));
        let rt_slot: Arc<Mutex<Option<Runtime>>> = Arc::new(Mutex::new(None));
        let on_refresh: Arc<dyn Fn(&App, &str, bool) + Send + Sync> = {
            let rt_slot = Arc::clone(&rt_slot);
            Arc::new(move |app, preset_id, force| {
                if let Some(rt) = rt_slot.lock().clone() {
                    rt.schedule_refresh(app, preset_id, force);
                }
            })
        };
        let pools =
            provider::PoolLocations::new(Arc::clone(&store), app, lifetime.clone(), on_refresh);
        let runtime = Runtime {
            fold_snapshots: Arc::default(),
            store: Arc::clone(&store),
            pools: Arc::clone(&pools),
            refreshing,
            lifetime: lifetime.clone(),
        };
        pool_folds::register(app, runtime.clone());
        *rt_slot.lock() = Some(runtime.clone());
        *self.runtime.lock() = Some(runtime.clone());

        app.register_provider(
            ID,
            Arc::new(provider::Provider {
                pools: Arc::clone(&pools),
            }),
        );

        // Publish existing presets into the sidebar on startup.
        {
            let (weak, rt) = (app.weak(), runtime.clone());
            app.scheduler.spawn(
                Priority::Background,
                "search_pool.sidebar",
                lifetime.child(),
                move || {
                    if let Some(app) = weak.upgrade() {
                        rt.publish_sidebar(&app);
                    }
                },
            );
        }

        // Event-driven incremental maintenance via Skwir's executor.
        {
            let (weak, rt) = (app.weak(), runtime.clone());
            app.executor.observe(
                ID,
                Arc::new(move |changes| {
                    use skwir_core::op::Change;
                    let mut changed_paths: Vec<PathBuf> = Vec::new();
                    let mut moves: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
                    for c in changes {
                        match c {
                            Change::Metadata { path, .. }
                            | Change::Restore { path }
                            | Change::Copy { to: path, .. } => {
                                changed_paths.push(path.clone());
                            }
                            Change::Rename { from, to } | Change::Move { from, to } => {
                                moves.push((from.clone(), Some(to.clone())));
                            }
                            Change::Trash { path }
                            | Change::Delete { path }
                            | Change::Remove { path } => {
                                moves.push((path.clone(), None));
                            }
                            Change::Swap { a, b } => {
                                changed_paths.push(a.clone());
                                changed_paths.push(b.clone());
                            }
                            _ => {}
                        }
                    }
                    if changed_paths.is_empty() && moves.is_empty() {
                        return;
                    }
                    let Some(app) = weak.upgrade() else { return };
                    let (weak, rt) = (weak.clone(), rt.clone());
                    app.scheduler.spawn(
                        Priority::Background,
                        "search_pool.reconcile",
                        rt.lifetime.child(),
                        move || {
                            let Some(app) = weak.upgrade() else { return };
                            match refresh::reconcile_changes(
                                &app,
                                &rt.store,
                                &changed_paths,
                                &moves,
                            ) {
                                Ok(affected) if !affected.is_empty() => {
                                    for id in affected {
                                        rt.pools.touch_preset(&id);
                                    }
                                    rt.publish_sidebar(&app);
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    tracing::debug!("search_pool: reconcile failed: {err:#}");
                                }
                            }
                        },
                    );
                }),
            );
        }

        // Commands: pool.save, pool.refresh, pool.delete, pool.rename, pool.list.
        {
            let rt = runtime.clone();
            app.commands.register::<SaveArgs, _>(
                ID,
                Topic::Find,
                "pool.save",
                words!(search_pool_save_title = "Save incremental search preset"),
                words!(
                    search_pool_save_description = "Save or update a local SQLite incremental search preset (supports tag:, -tag:, ext:, and keywords) and trigger a refresh"
                ),
                move |a, app| {
                    let root = a
                        .root
                        .map(PathArg::into_inner)
                        .or_else(|| active_folder(app, a.pane))
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "{}",
                                words!(search_pool_no_root = "Unable to determine search root folder")
                                    .say()
                            )
                        })?;
                    let spec = a.spec.as_deref().map_or("", str::trim);
                    let name = if !a.name.trim().is_empty() {
                        a.name.trim().to_owned()
                    } else if !spec.is_empty() {
                        spec.to_owned()
                    } else {
                        root.file_name().map_or_else(
                            || words!(search_pool_default_name = "Search preset").say(),
                            |n| n.to_string_lossy().into_owned(),
                        )
                    };
                    let preset_id = a
                        .preset_id
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| slugify(&name));
                    let now = store::now_secs();
                    let mut preset = SearchPreset {
                        preset_id: preset_id.clone(),
                        name: name.clone(),
                        root_path: root,
                        include_tags: a.include_tags,
                        exclude_tags: a.exclude_tags,
                        name_contains: a.name_contains,
                        extensions: a.extensions,
                        include_hidden: a.include_hidden,
                        last_refresh_at: 0,
                        created_at: now,
                        updated_at: now,
                    };
                    if !spec.is_empty() {
                        apply_compact_spec(spec, &mut preset);
                    }
                    rt.store.upsert_preset(&preset)?;
                    rt.publish_sidebar(app);
                    rt.schedule_refresh(app, &preset_id, false);
                    app.notify(
                        NotifyLevel::Info,
                        words!(
                            search_pool_saved_notice = "Saved incremental search preset { $name } and started updating",
                            name = name.as_str()
                        ),
                    );
                    Ok(Outcome::Value(serde_json::json!({
                        "preset_id": preset_id,
                        "location": location_of(&preset_id).to_string(),
                    })))
                },
            );
        }

        {
            let rt = runtime.clone();
            app.commands.register::<RefreshArgs, _>(
                ID,
                Topic::Find,
                "pool.refresh",
                words!(search_pool_refresh_title = "Refresh incremental search pool"),
                words!(
                    search_pool_refresh_description = "Incrementally refresh one or all search presets using directory mtime watermarks"
                ),
                move |a, app| {
                    if let Some(id) = a.preset_id {
                        rt.schedule_refresh(app, &id, a.force);
                    } else {
                        for preset in rt.store.list_presets()? {
                            rt.schedule_refresh(app, &preset.preset_id, a.force);
                        }
                    }
                    Ok(Outcome::Done)
                },
            );
        }

        {
            let rt = runtime.clone();
            app.commands.register::<DeleteArgs, _>(
                ID,
                Topic::Find,
                "pool.delete",
                words!(search_pool_delete_title = "Delete incremental search preset"),
                words!(
                    search_pool_delete_description =
                        "Remove a search preset and its cached items from the local SQLite pool"
                ),
                move |a, app| {
                    if rt.store.delete_preset(&a.preset_id)? {
                        rt.pools.touch_preset(&a.preset_id);
                        rt.publish_sidebar(app);
                    }
                    Ok(Outcome::Done)
                },
            );
        }

        {
            let rt = runtime.clone();
            app.commands.register::<RenameArgs, _>(
                ID,
                Topic::Find,
                "pool.rename",
                words!(search_pool_rename_title = "Rename incremental search preset"),
                words!(
                    search_pool_rename_description =
                        "Change the sidebar display name of an incremental search preset"
                ),
                move |a, app| {
                    let name = a.name.trim();
                    anyhow::ensure!(
                        !name.is_empty(),
                        "{}",
                        words!(search_pool_empty_name = "Preset name cannot be empty").say()
                    );
                    if rt.store.rename_preset(&a.preset_id, name)? {
                        rt.publish_sidebar(app);
                    }
                    Ok(Outcome::Done)
                },
            );
        }

        {
            let rt = runtime.clone();
            app.commands
                .register::<EmptyArgs, _>(
                    ID,
                    Topic::Find,
                    "pool.list",
                    words!(search_pool_list_title = "List incremental search presets"),
                    words!(
                        search_pool_list_description = "Return all incremental search presets with item counts and preview summaries"
                    ),
                    move |_, _| {
                        let summaries = rt.store.list_preset_summaries(4)?;
                        Ok(Outcome::Value(serde_json::to_value(summaries)?))
                    },
                )
                .data();
        }

        // Real-time preset resume tracking & two-step sort-aware jump commands.
        {
            let rt = runtime.clone();
            app.commands.register::<RecordOpenedArgs, _>(
                ID,
                Topic::Find,
                "pool.record_opened",
                words!(search_pool_record_opened_title = "Record last opened file in search preset"),
                words!(
                    search_pool_record_opened_description =
                        "Remember the last opened file and current sort order for the active search preset"
                ),
                move |a, app| {
                    let pane_id = app.pane_or_active(a.pane);
                    let (target_key, is_pool, sort) = {
                        let ws = app.workspace.read();
                        let Some(pane) = ws.pane(pane_id) else {
                            return Ok(Outcome::Done);
                        };
                        let Some((key, is_pool, _)) =
                            pane.location().and_then(active_resume_target)
                        else {
                            return Ok(Outcome::Done);
                        };
                        (key, is_pool, pane.sort)
                    };
                    let path = a.path.into_inner();
                    let file_name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let resume = PresetResume {
                        preset_id: target_key,
                        path,
                        file_name,
                        sort_key: sort_key_to_str(sort.key),
                        sort_ascending: sort.ascending,
                        folders_first: sort.folders_first,
                        group_by: group_by_to_opt(sort.group),
                        group_ascending: sort.group_ascending,
                        opened_at: store::now_secs(),
                    };
                    if is_pool {
                        rt.store.record_preset_resume(&resume)?;
                    } else {
                        rt.store.record_location_resume(&resume)?;
                    }
                    app.take_back_question(RESUME_PROMPT_OWNER);
                    Ok(Outcome::Done)
                },
            );
        }

        {
            let rt = runtime.clone();
            app.commands.register::<ResumePromptArgs, _>(
                ID,
                Topic::Find,
                "pool.resume_prompt",
                words!(search_pool_resume_prompt_title = "Offer jumping to last opened file"),
                words!(
                    search_pool_resume_prompt_description =
                        "Show a quiet prompt to jump to the last opened file in the active search preset"
                ),
                move |a, app| {
                    if !resume_prompt_enabled(app) {
                        app.take_back_question(RESUME_PROMPT_OWNER);
                        return Ok(Outcome::Done);
                    }
                    let pane_id = app.pane_or_active(a.pane);
                    let active_target = {
                        let ws = app.workspace.read();
                        ws.pane(pane_id)
                            .and_then(|p| p.location())
                            .and_then(active_resume_target)
                    };
                    let Some((preset_id, is_pool, fallback_name)) = active_target else {
                        app.take_back_question(RESUME_PROMPT_OWNER);
                        return Ok(Outcome::Done);
                    };
                    if let Some(expected) = a.preset_id.as_deref()
                        && expected != preset_id
                    {
                        return Ok(Outcome::Done);
                    }
                    let Some(resume) = load_resume(&rt.store, &preset_id)? else {
                        app.take_back_question(RESUME_PROMPT_OWNER);
                        return Ok(Outcome::Done);
                    };
                    let preset_name = if is_pool {
                        rt.store
                            .get_preset(&preset_id)?
                            .map_or(fallback_name, |p| p.name)
                    } else {
                        fallback_name
                    };
                    let buttons = vec![
                        NotifyAction {
                            label: words!(search_pool_resume_jump = "Jump to file"),
                            command: Invocation::with_args(
                                "pool.resume_jump",
                                &serde_json::json!({
                                    "preset_id": preset_id,
                                    "pane": pane_id,
                                }),
                            ),
                            answers: false,
                        },
                        NotifyAction {
                            label: words!(search_pool_resume_dismiss = "Dismiss"),
                            command: Invocation::new("pool.resume_dismiss"),
                            answers: true,
                        },
                    ];
                    app.ask_quietly(
                        RESUME_PROMPT_OWNER,
                        words!(
                            search_pool_resume_question =
                                "Continue from { $file } in { $preset }?",
                            file = resume.file_name.as_str(),
                            preset = preset_name.as_str()
                        ),
                        buttons,
                    );
                    Ok(Outcome::Done)
                },
            );
        }

        {
            let rt = runtime.clone();
            app.commands.register::<ResumeJumpArgs, _>(
                ID,
                Topic::Find,
                "pool.resume_jump",
                words!(search_pool_resume_jump_title = "Jump to last opened file in search preset"),
                words!(
                    search_pool_resume_jump_description =
                        "Jump to the last opened file in the search preset, prompting again if the sort order differs"
                ),
                move |a, app| {
                    let pane_id = app.pane_or_active(a.pane);
                    let target_key = match a.preset_id {
                        Some(id) => id,
                        None => {
                            let ws = app.workspace.read();
                            match ws
                                .pane(pane_id)
                                .and_then(|p| p.location())
                                .and_then(active_resume_target)
                            {
                                Some((key, _, _)) => key,
                                None => {
                                    app.take_back_question(RESUME_PROMPT_OWNER);
                                    return Ok(Outcome::Done);
                                }
                            }
                        }
                    };
                    let Some(resume) = load_resume(&rt.store, &target_key)? else {
                        app.take_back_question(RESUME_PROMPT_OWNER);
                        return Ok(Outcome::Done);
                    };
                    let current_sort = {
                        let ws = app.workspace.read();
                        ws.pane(pane_id).map(|p| p.sort).unwrap_or_default()
                    };
                    if same_sort_spec(current_sort, &resume) {
                        jump_to_resume_entry(app, pane_id, &resume);
                        app.take_back_question(RESUME_PROMPT_OWNER);
                        return Ok(Outcome::Done);
                    }
                    let saved_desc = describe_sort(
                        &resume.sort_key,
                        resume.sort_ascending,
                        resume.group_by.as_deref(),
                    );
                    let current_key = sort_key_to_str(current_sort.key);
                    let current_group = group_by_to_opt(current_sort.group);
                    let current_desc = describe_sort(
                        &current_key,
                        current_sort.ascending,
                        current_group.as_deref(),
                    );
                    let buttons = vec![
                        NotifyAction {
                            label: words!(search_pool_resume_restore_sort = "Restore sort & jump"),
                            command: Invocation::with_args(
                                "pool.resume_apply",
                                &serde_json::json!({
                                    "preset_id": target_key,
                                    "restore_sort": true,
                                    "pane": pane_id,
                                }),
                            ),
                            answers: true,
                        },
                        NotifyAction {
                            label: words!(search_pool_resume_keep_sort = "Keep current sort & jump"),
                            command: Invocation::with_args(
                                "pool.resume_apply",
                                &serde_json::json!({
                                    "preset_id": target_key,
                                    "restore_sort": false,
                                    "pane": pane_id,
                                }),
                            ),
                            answers: true,
                        },
                        NotifyAction {
                            label: words!(search_pool_resume_cancel = "Cancel"),
                            command: Invocation::new("pool.resume_dismiss"),
                            answers: true,
                        },
                    ];
                    app.ask_quietly(
                        RESUME_PROMPT_OWNER,
                        words!(
                            search_pool_resume_sort_changed =
                                "Sort order changed (was { $saved }, now { $current }). Restore previous sort before jumping to { $file }?",
                            saved = saved_desc.as_str(),
                            current = current_desc.as_str(),
                            file = resume.file_name.as_str()
                        ),
                        buttons,
                    );
                    Ok(Outcome::Done)
                },
            );
        }

        {
            let rt = runtime.clone();
            app.commands.register::<ResumeApplyArgs, _>(
                ID,
                Topic::Find,
                "pool.resume_apply",
                words!(search_pool_resume_apply_title = "Apply resume jump"),
                words!(
                    search_pool_resume_apply_description =
                        "Optionally restore the saved sort order and jump to the last opened file"
                ),
                move |a, app| {
                    let pane_id = app.pane_or_active(a.pane);
                    let target_key = match a.preset_id {
                        Some(id) => id,
                        None => {
                            let ws = app.workspace.read();
                            match ws
                                .pane(pane_id)
                                .and_then(|p| p.location())
                                .and_then(active_resume_target)
                            {
                                Some((key, _, _)) => key,
                                None => {
                                    app.take_back_question(RESUME_PROMPT_OWNER);
                                    return Ok(Outcome::Done);
                                }
                            }
                        }
                    };
                    let Some(resume) = load_resume(&rt.store, &target_key)? else {
                        app.take_back_question(RESUME_PROMPT_OWNER);
                        return Ok(Outcome::Done);
                    };
                    if a.restore_sort {
                        if let Some(key) = parse_sort_key(&resume.sort_key) {
                            let _ = app.dispatch(&Invocation::with_args(
                                "sort",
                                &serde_json::json!({
                                    "key": key,
                                    "ascending": resume.sort_ascending,
                                    "folders_first": resume.folders_first,
                                    "pane": pane_id,
                                }),
                            ));
                        }
                        let group = parse_group_by(resume.group_by.as_deref());
                        let _ = app.dispatch(&Invocation::with_args(
                            "group",
                            &serde_json::json!({
                                "by": group,
                                "ascending": resume.group_ascending,
                                "pane": pane_id,
                            }),
                        ));
                    }
                    jump_to_resume_entry(app, pane_id, &resume);
                    app.take_back_question(RESUME_PROMPT_OWNER);
                    Ok(Outcome::Done)
                },
            );
        }

        app.commands.register::<EmptyArgs, _>(
            ID,
            Topic::Find,
            "pool.resume_dismiss",
            words!(search_pool_resume_dismiss_title = "Dismiss search preset resume prompt"),
            words!(
                search_pool_resume_dismiss_description =
                    "Close the active search preset resume prompt without jumping"
            ),
            move |_, app| {
                app.take_back_question(RESUME_PROMPT_OWNER);
                Ok(Outcome::Done)
            },
        );

        {
            let rt = runtime.clone();
            app.commands
                .register::<MatchedHitsArgs, _>(
                    ID,
                    Topic::Find,
                    "pool.matched_hits",
                    words!(search_pool_matched_hits_title = "Get matched archive pages"),
                    words!(
                        search_pool_matched_hits_description =
                            "Return the ordered archive member paths matching the active search preset"
                    ),
                    move |a, app| {
                        let pane_id = app.pane_or_active(a.pane);
                        let preset_id = {
                            let ws = app.workspace.read();
                            ws.pane(pane_id)
                                .and_then(|p| p.location())
                                .and_then(preset_id_of)
                        };
                        let Some(preset_id) = preset_id else {
                            return Ok(Outcome::Value(serde_json::json!({
                                "pages": [],
                                "first": null,
                            })));
                        };
                        let path = a.path.into_inner();
                        let hits = rt
                            .store
                            .preset_archive_hits_for(&preset_id, &path)
                            .unwrap_or_default();
                        let pages: Vec<String> = hits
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
        }

        // Plugin settings (visible under Settings -> General -> Address bar).
        app.settings.declare(
            SettingSpec::toggle(
                SETTING_ARCHIVE_CACHE,
                words!(search_pool_setting_archive_cache = "Cache archive members in SQLite"),
                words!(
                    search_pool_setting_archive_cache_description =
                        "Persist scanned archive image lists and directory watermarks in search_pools.sqlite for faster query: tag searches."
                ),
                true,
            )
            .page(skwir_core::settings::page::GENERAL)
            .section(skwir_core::settings::section::ADDRESS),
        );
        app.settings.declare(
            SettingSpec::toggle(
                SETTING_INNER_PAGE_DISCOVERY,
                words!(
                    search_pool_setting_inner_page_discovery =
                        "Discover untagged archives by inner pages"
                ),
                words!(
                    search_pool_setting_inner_page_discovery_description =
                        "Surface cached archives in query: tag searches even when the outer archive itself has no matching tag."
                ),
                true,
            )
            .page(skwir_core::settings::page::GENERAL)
            .section(skwir_core::settings::section::ADDRESS),
        );
        app.settings.declare(
            SettingSpec::toggle(
                SETTING_MATCHED_COVERS,
                words!(search_pool_setting_matched_covers = "Use matched page as archive cover"),
                words!(
                    search_pool_setting_matched_covers_description =
                        "Extract a temporary thumbnail of the first matched page when an archive hits a query: tag search."
                ),
                true,
            )
            .page(skwir_core::settings::page::GENERAL)
            .section(skwir_core::settings::section::ADDRESS),
        );
        for setting in [
            SettingSpec::toggle(
                SETTING_PIN_HITS,
                words!(search_pool_pin_hits = "Pin and highlight matched pages"),
                words!(search_pool_pin_hits_tip = "Show matching pages first in archive previews and mark their original page numbers with a star."),
                true,
            ),
            SettingSpec::toggle(
                SETTING_MATCHED_ONLY,
                words!(search_pool_matched_only = "Send only matching pages to Reader"),
                words!(search_pool_matched_only_tip = "When opening an archive with page matches, send only those pages to the reader."),
                false,
            ),
        ] {
            app.settings.declare(setting.page(skwir_core::settings::page::GENERAL)
                .section(skwir_core::settings::section::ADDRESS));
        }
        app.settings.declare(
            SettingSpec::toggle(
                SETTING_RESUME_PROMPT,
                words!(search_pool_setting_resume_prompt = "Offer to resume last opened file"),
                words!(
                    search_pool_setting_resume_prompt_description =
                        "Show a quiet prompt to jump back to the last opened file when reopening a search preset or query."
                ),
                true,
            )
            .page(skwir_core::settings::page::GENERAL)
            .section(skwir_core::settings::section::ADDRESS),
        );
        app.commands.register::<ToggleSettingArgs, _>(
            ID,
            Topic::Find,
            "pool.toggle",
            words!(search_pool_toggle_title = "Toggle search-pool feature"),
            words!(
                search_pool_toggle_description =
                    "Toggle one of the incremental search pool feature switches"
            ),
            |a, app| {
                if !ALL_TOGGLE_KEYS.contains(&a.key.as_str()) {
                    return Err(anyhow::anyhow!(
                        "unknown search_pool setting key: {}",
                        a.key
                    ));
                }
                let current = app.settings.get::<bool>(&a.key).unwrap_or(a.key != SETTING_MATCHED_ONLY);
                app.settings.set(&a.key, toml::Value::Boolean(!current));
                let _ = app.settings.save();
                if a.key == SETTING_RESUME_PROMPT && current {
                    app.take_back_question(RESUME_PROMPT_OWNER);
                }
                Ok(Outcome::Done)
            },
        );

        // Sidebar heading action (`sidebar:searches`) & folder context menu entry.
        let ask_new = Invocation::with_args(
            "ui.ask",
            &serde_json::json!({
                "title": words!(search_pool_new_prompt = "New incremental search preset (supports tag:, -tag:, ext:, keywords)").to_data(),
                "accept": words!(search_pool_new_accept = "Save and collect").to_data(),
                "placeholder": words!(search_pool_new_placeholder = "e.g. tag:fav ext:avif,png cover").to_data(),
                "text": "",
                "command": "pool.save",
                "args": {},
                "field": "spec",
            }),
        );
        app.registry.menus.add(
            ID,
            MenuItem::new(
                "sidebar:searches",
                words!(search_pool_sidebar_new = "New incremental search preset…"),
                "search",
                -100,
                ask_new.clone(),
            ),
        );
        app.registry.menus.add(
            ID,
            MenuItem::new(
                "context",
                words!(search_pool_context_new = "Save this folder as incremental search preset…"),
                "search",
                430,
                ask_new,
            )
            .when("empty folder"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::app::AppConfig;
    use std::time::Duration;

    #[test]
    fn compact_spec_parses_tags_extensions_and_keywords() {
        let mut preset = SearchPreset {
            preset_id: "p".into(),
            name: "p".into(),
            root_path: PathBuf::from("/tmp"),
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
            name_contains: String::new(),
            extensions: Vec::new(),
            include_hidden: false,
            last_refresh_at: 0,
            created_at: 0,
            updated_at: 0,
        };
        apply_compact_spec("tag:fav #blue -tag:wip ext:avif,png cover art", &mut preset);
        assert_eq!(preset.include_tags, ["fav", "blue"]);
        assert_eq!(preset.exclude_tags, ["wip"]);
        assert_eq!(preset.extensions, ["avif", "png"]);
        assert_eq!(preset.name_contains, "cover art");
    }

    #[test]
    fn plugin_saves_refreshes_lists_and_opens_pool_location() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("gallery");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cover_a.avif"), b"a").unwrap();
        std::fs::write(root.join("cover_b.png"), b"b").unwrap();
        std::fs::write(root.join("notes.txt"), b"c").unwrap();

        let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
        app.plugins.add(Arc::new(SearchPoolPlugin::default()), &app);

        let Outcome::Value(saved) = app
            .dispatch(&Invocation::with_args(
                "pool.save",
                &serde_json::json!({
                    "name": "封面池",
                    "preset_id": "covers",
                    "root": PathArg::from(root.as_path()),
                    "spec": "ext:avif,png cover"
                }),
            ))
            .unwrap()
        else {
            panic!("expected value from pool.save");
        };
        assert_eq!(saved["preset_id"], "covers");
        assert!(app.scheduler.wait_idle_here(Duration::from_secs(5)));

        let Outcome::Value(listed) = app.dispatch(&Invocation::new("pool.list")).unwrap() else {
            panic!("expected value from pool.list");
        };
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["item_count"], 2);

        // Sidebar place is published with preview text.
        let place = app
            .registry
            .places
            .all()
            .into_iter()
            .find(|p| p.location == location_of("covers"))
            .expect("sidebar place published");
        let preview = place.tip.expect("sidebar place has a tip").say();
        assert!(preview.contains("2 项"), "{preview}");

        // Opening pool:/covers lists the 2 cached files immediately.
        let pane = app.workspace.read().active_id();
        app.navigate(pane, &location_of("covers")).unwrap();
        assert!(app.pump_until_complete(pane, Duration::from_secs(5)));
        let count = app.workspace.read().pane(pane).unwrap().listing.len();
        assert_eq!(count, 2);

        // Pools keep the same bounded snapshot as ordinary searches, but
        // their preset id is not editable query text.
        app.dispatch(&Invocation::with_args(
            "tab.new",
            &serde_json::json!({ "location": root }),
        ))
        .unwrap();
        {
            let ws = app.workspace.read();
            let sleeping = ws.pane(pane).unwrap();
            assert!(sleeping.is_dormant());
            assert!(sleeping.listing.is_empty());
            assert!(
                sleeping
                    .searches_left()
                    .any(|loc| loc == &location_of("covers"))
            );
        }
        app.dispatch(&Invocation::with_args(
            "tab.select",
            &serde_json::json!({ "index": 0 }),
        ))
        .unwrap();
        let ws = app.workspace.read();
        let shown = ws.pane(pane).unwrap();
        assert_eq!(shown.listing.len(), 2);
        assert!(shown.listing.is_complete());
    }

    #[test]
    fn preset_resume_prompt_and_sort_mismatch_flow() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("gallery");
        std::fs::create_dir_all(&root).unwrap();
        let file_a = root.join("cover_a.avif");
        let file_b = root.join("cover_b.png");
        std::fs::write(&file_a, b"aaaa").unwrap();
        std::fs::write(&file_b, b"bb").unwrap();

        let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
        app.plugins.add(Arc::new(SearchPoolPlugin::default()), &app);

        app.dispatch(&Invocation::with_args(
            "pool.save",
            &serde_json::json!({
                "name": "封面池",
                "preset_id": "covers",
                "root": PathArg::from(root.as_path()),
                "spec": "ext:avif,png cover"
            }),
        ))
        .unwrap();
        assert!(app.scheduler.wait_idle_here(Duration::from_secs(5)));

        let pane = app.workspace.read().active_id();
        app.navigate(pane, &location_of("covers")).unwrap();
        assert!(app.pump_until_complete(pane, Duration::from_secs(5)));

        // Record opening file_b under default sort (name ascending).
        app.dispatch(&Invocation::with_args(
            "pool.record_opened",
            &serde_json::json!({
                "path": PathArg::from(file_b.as_path()),
                "pane": pane,
            }),
        ))
        .unwrap();

        // Trigger prompt explicitly and verify a quiet question is posted.
        app.dispatch(&Invocation::with_args(
            "pool.resume_prompt",
            &serde_json::json!({ "preset_id": "covers", "pane": pane }),
        ))
        .unwrap();
        let notes = app.take_notifications();
        let prompt = notes
            .iter()
            .find(|n| n.owner.as_deref() == Some(RESUME_PROMPT_OWNER))
            .expect("resume prompt posted");
        assert_eq!(prompt.actions.len(), 2);
        assert_eq!(&*prompt.actions[0].command.name, "pool.resume_jump");

        // Jump with matching sort selects cover_b.png directly.
        app.dispatch(&prompt.actions[0].command).unwrap();
        {
            let ws = app.workspace.read();
            let p = ws.pane(pane).unwrap();
            let selected: Vec<_> = p
                .listing
                .iter()
                .filter(|e| p.selection.contains(e.id))
                .map(|e| e.name.to_string_lossy().into_owned())
                .collect();
            assert_eq!(selected, ["cover_b.png"]);
        }

        // Change sort order to size descending, then request jump again.
        app.dispatch(&Invocation::with_args(
            "sort",
            &serde_json::json!({
                "key": "size",
                "ascending": false,
                "pane": pane,
            }),
        ))
        .unwrap();
        let _ = app.take_notifications();
        app.dispatch(&Invocation::with_args(
            "pool.resume_jump",
            &serde_json::json!({ "preset_id": "covers", "pane": pane }),
        ))
        .unwrap();
        let notes = app.take_notifications();
        let secondary = notes
            .iter()
            .find(|n| n.owner.as_deref() == Some(RESUME_PROMPT_OWNER))
            .expect("secondary sort-mismatch prompt posted");
        assert_eq!(secondary.actions.len(), 3);
        assert_eq!(&*secondary.actions[0].command.name, "pool.resume_apply");

        // Apply with restore_sort = true restores name ascending and selects cover_b.png.
        app.dispatch(&secondary.actions[0].command).unwrap();
        let ws = app.workspace.read();
        let p = ws.pane(pane).unwrap();
        assert_eq!(p.sort.key, SortKey::Name);
        assert!(p.sort.ascending);
    }

    #[test]
    fn matched_page_toggles_are_independent() {
        let tmp = tempfile::tempdir().unwrap();
        let app = App::new(AppConfig::ephemeral(tmp.path())).unwrap();
        app.plugins.add(Arc::new(SearchPoolPlugin::default()), &app);
        for (key, initial) in [(SETTING_MATCHED_COVERS,true),(SETTING_PIN_HITS,true),(SETTING_MATCHED_ONLY,false)] {
            let toggle = Invocation::with_args("pool.toggle",&serde_json::json!({"key":key}));
            app.dispatch(&toggle).unwrap();
            assert_eq!(app.settings.get::<bool>(key),Some(!initial));
            app.dispatch(&toggle).unwrap();
            assert_eq!(app.settings.get::<bool>(key),Some(initial));
        }
    }

    #[test]
    fn cached_archive_members_reuses_sqlite_watermark() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("book.zip");
        std::fs::write(&file, b"zipbytes").unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let size = meta.len() as i64;

        let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
        app.plugins.add(Arc::new(SearchPoolPlugin::default()), &app);
        let store = active_store(&app).expect("store registered");
        let members = vec![ArchiveMember {
            member_index: 5,
            member_path: "005.avif".into(),
            page_num: 5,
            file_name: "005.avif".into(),
            tags: vec!["fav".into()],
        }];
        store
            .replace_archive_members(&file, mtime, size, &members)
            .unwrap();

        let loaded = cached_archive_members(&app, &file, &CancelToken::new()).unwrap();
        assert_eq!(loaded, members);
        let found = find_matching_archives(
            &app,
            Some(tmp.path()),
            &["fav".into()],
            &[],
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, file);
        assert_eq!(found[0].1[0].page_num, 5);
    }

    #[test]
    fn query_location_resume_works_without_pool_preset() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let app = App::new(AppConfig::ephemeral(state)).unwrap();
        app.plugins.add(Arc::new(SearchPoolPlugin::default()), &app);
        let store = active_store(&app).expect("store registered");

        let loc = skwir_core::location::Location::new("query", "in:/lib tag:alpha");
        let (key, is_pool, label) = active_resume_target(&loc).unwrap();
        assert!(!is_pool);
        assert_eq!(label, "in:/lib tag:alpha");
        assert_eq!(key, loc.to_string());

        let resume = PresetResume {
            preset_id: key.clone(),
            path: PathBuf::from("/lib/a.zip"),
            file_name: "a.zip".into(),
            sort_key: "name".into(),
            sort_ascending: true,
            folders_first: true,
            group_by: None,
            group_ascending: true,
            opened_at: 99,
        };
        store.record_location_resume(&resume).unwrap();
        assert_eq!(load_resume(&store, &key).unwrap(), Some(resume));
    }
}
