//! Skwir plugin: SQLite-backed incremental search presets (`pool:/<preset_id>`).
//!
//! Inspired by Ptilo's local collection pool (`local_pool_repo.rs`), each saved
//! search preset materializes its matched file paths (including archives whose
//! internal pages match per-page TagSpaces or inline `[tag]` criteria) into a
//! local SQLite pool alongside directory and archive watermarks.

mod archive_index;
mod provider;
mod refresh;
mod store;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};

use parking_lot::Mutex;
use skwir_core::app::{App, NotifyLevel};
use skwir_core::cancel::CancelToken;
use skwir_core::command::{Invocation, Outcome, Topic};
use skwir_core::os_path::PathArg;
use skwir_core::plugin::Plugin;
use skwir_core::registry::{MenuItem, Opens, Place, groups};
use skwir_core::scheduler::Priority;
use skwir_core::words::Words;
use skwir_core::workspace::PaneId;

pub use archive_index::is_archive_path;
pub use provider::{SCHEME, location_of, preset_id_of};
pub use refresh::{RefreshReport, matches_preset};
pub use store::{ArchiveHit, ArchiveMember, PoolItem, PoolStore, PresetSummary, SearchPreset};

pub const ID: &str = "search_pool";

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
    let preset_id = {
        let ws = app.workspace.read();
        let loc = ws.active().location()?;
        preset_id_of(loc)?
    };
    let store = {
        let map = ACTIVE_STORES.lock();
        map.get(&(std::ptr::from_ref(app) as usize))
            .and_then(Weak::upgrade)?
    };
    let hits = store.preset_archive_hits_for(&preset_id, archive_path).ok()?;
    (!hits.is_empty()).then_some(hits)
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

#[derive(Clone)]
struct Runtime {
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
        let places = summaries.into_iter().map(|summary| {
            let id = summary.preset.preset_id.clone();
            let name = summary.preset.name.clone();
            let preview = summary.preview_text();
            let loc = location_of(&id);
            let rename = Invocation::with_args(
                "ui.ask",
                &serde_json::json!({
                    "title": Words::as_written(format!("重命名搜索预设「{name}」")).to_data(),
                    "accept": Words::as_written("重命名").to_data(),
                    "placeholder": Words::as_written("新的预设名称").to_data(),
                    "text": name,
                    "command": "pool.rename",
                    "args": { "preset_id": id },
                    "field": "name",
                }),
            );
            let menu = vec![
                MenuItem::new(
                    "place",
                    Words::as_written("立即增量刷新"),
                    "refresh",
                    100,
                    Invocation::with_args("pool.refresh", &serde_json::json!({ "preset_id": id })),
                ),
                MenuItem::new(
                    "place",
                    Words::as_written("强制全量重建"),
                    "refresh",
                    110,
                    Invocation::with_args(
                        "pool.refresh",
                        &serde_json::json!({ "preset_id": id, "force": true }),
                    ),
                ),
                MenuItem::new(
                    "place",
                    Words::as_written("重命名…"),
                    "rename",
                    200,
                    rename.clone(),
                ),
                MenuItem::new(
                    "place",
                    Words::as_written("删除搜索预设"),
                    "trash",
                    290,
                    Invocation::with_args("pool.delete", &serde_json::json!({ "preset_id": id })),
                ),
            ];
            Place {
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
            if !tag.is_empty() && !preset.include_tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
            {
                preset.include_tags.push(tag.to_owned());
            }
        } else if let Some(tag) = raw
            .strip_prefix("-tag:")
            .or_else(|| raw.strip_prefix("-#"))
        {
            let tag = tag.trim();
            if !tag.is_empty() && !preset.exclude_tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
            {
                preset.exclude_tags.push(tag.to_owned());
            }
        } else if let Some(exts) = raw.strip_prefix("ext:") {
            for ext in exts.split(',') {
                let ext = ext.trim().trim_start_matches('.');
                if !ext.is_empty()
                    && !preset.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))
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
        .and_then(|loc| loc.path())
        .or_else(std::env::home_dir)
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
        Words::as_written("增量搜索预设池")
    }

    fn description(&self) -> Words {
        Words::as_written(
            "将常用搜索条件持久化到本地 SQLite 增量结果池，支持压缩包内逐页标签定位、临时叠层封面与轻量增量刷新",
        )
    }

    fn group(&self) -> Option<skwir_core::plugin::Group> {
        Some(skwir_core::plugin::Group::Essentials)
    }

    fn on_disable(&self, app: &App) {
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
        let pools = provider::PoolLocations::new(
            Arc::clone(&store),
            app,
            lifetime.clone(),
            on_refresh,
        );
        let runtime = Runtime {
            store: Arc::clone(&store),
            pools: Arc::clone(&pools),
            refreshing,
            lifetime: lifetime.clone(),
        };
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
                Words::as_written("保存增量搜索预设"),
                Words::as_written(
                    "保存或更新一个本地 SQLite 增量搜索预设（支持 tag:/-tag:/ext:/关键词）并立即触发增量刷新",
                ),
                move |a, app| {
                    let root = a
                        .root
                        .map(PathArg::into_inner)
                        .or_else(|| active_folder(app, a.pane))
                        .ok_or_else(|| anyhow::anyhow!("无法确定搜索根目录"))?;
                    let spec = a.spec.as_deref().map(str::trim).unwrap_or("");
                    let name = if !a.name.trim().is_empty() {
                        a.name.trim().to_owned()
                    } else if !spec.is_empty() {
                        spec.to_owned()
                    } else {
                        root.file_name()
                            .map_or_else(|| "搜索预设".to_owned(), |n| n.to_string_lossy().into_owned())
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
                        Words::as_written(format!("已保存增量搜索预设「{name}」并开始增量更新")),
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
                Words::as_written("刷新增量搜索预设池"),
                Words::as_written("按目录修改时间水位线轻量增量刷新指定或全部搜索预设"),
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
                Words::as_written("删除增量搜索预设"),
                Words::as_written("从本地 SQLite 池中删除指定搜索预设及其缓存条目"),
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
                Words::as_written("重命名增量搜索预设"),
                Words::as_written("修改增量搜索预设在侧边栏中显示的名称"),
                move |a, app| {
                    let name = a.name.trim();
                    anyhow::ensure!(!name.is_empty(), "预设名称不能为空");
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
                    Words::as_written("列出增量搜索预设"),
                    Words::as_written("返回全部增量搜索预设及其条目数与预览摘要"),
                    move |_, _| {
                        let summaries = rt.store.list_preset_summaries(4)?;
                        Ok(Outcome::Value(serde_json::to_value(summaries)?))
                    },
                )
                .data();
        }

        // Sidebar heading action (`sidebar:searches`) & folder context menu entry.
        let ask_new = Invocation::with_args(
            "ui.ask",
            &serde_json::json!({
                "title": Words::as_written("新建增量搜索预设（支持 tag: / -tag: / ext: / 关键词）").to_data(),
                "accept": Words::as_written("保存并采集").to_data(),
                "placeholder": Words::as_written("例如：tag:fav ext:avif,png 封面").to_data(),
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
                Words::as_written("新建增量搜索预设…"),
                "search",
                -100,
                ask_new.clone(),
            ),
        );
        app.registry.menus.add(
            ID,
            MenuItem::new(
                "context",
                Words::as_written("将此文件夹保存为增量搜索预设…"),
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
}
