//! Skwir plugin: TagSpaces-compatible incremental SQLite indexer & read-only archive query backend.
//!
//! - Uses `.ts/<file>.<ext>.json`, `.ts/tsm.json`, and filename `[tag]` as the sole Source of Truth.
//! - Keeps all SQLite and filesystem scanning strictly on `app.scheduler` background threads.
//! - Subscribes to `app.executor.observe` to incrementally resync managed roots on rename/move/delete/metadata edits.
//! - Exposes `tsindex.scan`, `tsindex.query`, `tsindex.stats`, and `tsindex.status` commands.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use parking_lot::Mutex;
use skwir_core::app::{App, NotifyLevel};
use skwir_core::cancel::CancelToken;
use skwir_core::command::{Outcome, Topic};
use skwir_core::os_path::PathArg;
use skwir_core::plugin::Plugin;
use skwir_core::scheduler::Priority;
use skwir_core::words::Words;
use skwir_core::workspace::PaneId;
use tagspaces_indexer::{
    IndexStore, QueryOptions, ScanOptions, SortBy, canonical_root_string, parse_rating_half,
    scan_root_with_cancel,
};

pub const ID: &str = "tagspaces_index";

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct ScanArgs {
    /// Root directory to index; defaults to the active pane folder or home directory.
    #[serde(default)]
    root: Option<PathArg>,
    /// Enable read-only virtual indexing of ZIP/CBZ archive members.
    #[serde(default)]
    archives: bool,
    /// Extract lightweight ComicInfo.xml metadata inside archives.
    #[serde(default)]
    archive_meta: bool,
    /// Extract full-text content when emitting TSI.
    #[serde(default)]
    fulltext: bool,
    /// Emit standard TagSpaces `.ts/tsi.json` (physical entries only).
    #[serde(default)]
    emit_tsi: bool,
    /// Ignore watermarks and force a full rebuild.
    #[serde(default)]
    force: bool,
    /// Active pane (used when `root` is omitted).
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct QueryArgs {
    /// Indexed root directory; defaults to the active pane folder or home directory.
    #[serde(default)]
    root: Option<PathArg>,
    /// Mixed query expression (`+tag`, `-tag`, `|tag`, bare words).
    #[serde(default)]
    query: String,
    /// Optional extension filter list (e.g. `["avif", "cbz"]`).
    #[serde(default)]
    ext: Vec<String>,
    /// Optional minimum star rating (`0.5..=5.0`).
    #[serde(default)]
    min_rating: Option<f64>,
    /// Include read-only archive virtual members (`archive!/member`) in results.
    #[serde(default)]
    archives: bool,
    /// Maximum hits to return (default 100).
    #[serde(default)]
    limit: Option<usize>,
    /// Pagination offset (default 0).
    #[serde(default)]
    offset: Option<usize>,
    /// Sort order (`path` | `mtime` | `size` | `rating`).
    #[serde(default)]
    sort: Option<String>,
    /// Active pane (used when `root` is omitted).
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct StatsArgs {
    /// Indexed root directory; defaults to the active pane folder or home directory.
    #[serde(default)]
    root: Option<PathArg>,
    /// Optional tag namespace prefix filter (e.g. `artist:`).
    #[serde(default)]
    prefix: Option<String>,
    /// Maximum top tags to return (default 50).
    #[serde(default)]
    top: Option<usize>,
    /// Active pane (used when `root` is omitted).
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct StatusArgs {
    /// Optional root filter; returns all managed roots when omitted.
    #[serde(default)]
    root: Option<PathArg>,
}

#[derive(Clone)]
struct Runtime {
    store: Arc<Mutex<IndexStore>>,
    scanning: Arc<Mutex<HashSet<String>>>,
    lifetime: CancelToken,
}

impl Runtime {
    fn schedule_scan(&self, app: &App, root: PathBuf, opts: ScanOptions, notify: bool) -> bool {
        let key = canonical_root_string(&root)
            .unwrap_or_else(|_| root.to_string_lossy().into_owned());
        {
            let mut active = self.scanning.lock();
            if !active.insert(key.clone()) {
                return false;
            }
        }
        let runtime = self.clone();
        let weak = app.weak();
        let cancel = self.lifetime.child();
        app.scheduler.spawn(
            Priority::Background,
            "tagspaces_index.scan",
            cancel.clone(),
            move || {
                struct Guard {
                    set: Arc<Mutex<HashSet<String>>>,
                    key: String,
                }
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.set.lock().remove(&self.key);
                    }
                }
                let _guard = Guard {
                    set: Arc::clone(&runtime.scanning),
                    key: key.clone(),
                };
                let result = {
                    let mut store = runtime.store.lock();
                    scan_root_with_cancel(&mut store, &root, &opts, || cancel.is_cancelled())
                };
                match result {
                    Ok(report) => {
                        tracing::debug!(
                            root = %report.root_path,
                            scanned = report.dirs_scanned,
                            skipped = report.dirs_skipped,
                            upserted = report.entries_upserted,
                            removed = report.entries_removed,
                            archives = report.archives_scanned,
                            members = report.members_indexed,
                            cancelled = report.cancelled,
                            "tagspaces_index: scan completed"
                        );
                        if notify
                            && !report.cancelled
                            && let Some(app) = weak.upgrade()
                        {
                            app.notify(
                                NotifyLevel::Info,
                                Words::as_written(format!(
                                    "索引完成：更新 {} 项，跳过 {} 目录，压缩包成员 {} 项",
                                    report.entries_upserted,
                                    report.dirs_skipped,
                                    report.members_indexed
                                )),
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!("tagspaces_index: scan {key} failed: {err:#}");
                    }
                }
            },
        );
        true
    }
}

fn resolve_db_path(app: &App) -> Option<PathBuf> {
    app.settings
        .data_path()
        .and_then(|p| p.parent().map(|d| d.join("library_index.sqlite")))
        .or_else(|| {
            app.settings
                .path()
                .and_then(|p| p.parent().map(|d| d.join("library_index.sqlite")))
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

fn parse_sort(raw: Option<&str>) -> SortBy {
    match raw.map(str::trim).map(str::to_lowercase).as_deref() {
        Some("mtime") => SortBy::Mtime,
        Some("size") => SortBy::Size,
        Some("rating") => SortBy::Rating,
        _ => SortBy::Path,
    }
}

/// TagSpaces-compatible incremental library indexer plugin for Skwir.
#[derive(Default)]
pub struct TagSpacesIndexPlugin {
    lifetime: Mutex<Option<CancelToken>>,
    runtime: Mutex<Option<Runtime>>,
}

impl std::fmt::Debug for TagSpacesIndexPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TagSpacesIndexPlugin")
            .finish_non_exhaustive()
    }
}

impl Plugin for TagSpacesIndexPlugin {
    fn id(&self) -> &'static str {
        ID
    }

    fn title(&self) -> Words {
        Words::as_written("TagSpaces 兼容索引器")
    }

    fn description(&self) -> Words {
        Words::as_written(
            "以 .ts/ sidecar 为真相源的增量 SQLite 标签索引与只读压缩包成员检索插件",
        )
    }

    fn group(&self) -> Option<skwir_core::plugin::Group> {
        Some(skwir_core::plugin::Group::Essentials)
    }

    fn on_disable(&self, _app: &App) {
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
            Some(path) => IndexStore::open(&path).or_else(|err| {
                tracing::warn!("tagspaces_index: fallback to in-memory sqlite: {err:#}");
                IndexStore::open_in_memory()
            }),
            None => IndexStore::open_in_memory(),
        };
        let Ok(store) = store else {
            tracing::error!("tagspaces_index: failed to initialize sqlite store");
            return;
        };

        let runtime = Runtime {
            store: Arc::new(Mutex::new(store)),
            scanning: Arc::new(Mutex::new(HashSet::new())),
            lifetime: lifetime.clone(),
        };
        *self.runtime.lock() = Some(runtime.clone());

        // Event-driven incremental resync when Skwir mutates files or metadata.
        {
            let (weak, rt) = (app.weak(), runtime.clone());
            app.executor.observe(
                ID,
                Arc::new(move |changes| {
                    use skwir_core::op::Change;
                    let mut touched: Vec<PathBuf> = Vec::new();
                    for c in changes {
                        match c {
                            Change::Metadata { path, .. }
                            | Change::Restore { path }
                            | Change::Copy { to: path, .. }
                            | Change::Trash { path }
                            | Change::Delete { path }
                            | Change::Remove { path } => touched.push(path.clone()),
                            Change::Rename { from, to } | Change::Move { from, to } => {
                                touched.push(from.clone());
                                touched.push(to.clone());
                            }
                            Change::Swap { a, b } => {
                                touched.push(a.clone());
                                touched.push(b.clone());
                            }
                            _ => {}
                        }
                    }
                    if touched.is_empty() {
                        return;
                    }
                    let Some(app) = weak.upgrade() else { return };
                    let roots = {
                        let store = rt.store.lock();
                        store.list_roots().unwrap_or_default()
                    };
                    for root in roots {
                        let root_path = Path::new(&root.root_path);
                        let affected = touched.iter().any(|p| {
                            p.starts_with(root_path)
                                || p.canonicalize()
                                    .is_ok_and(|canon| canon.starts_with(root_path))
                        });
                        if affected {
                            rt.schedule_scan(
                                &app,
                                root_path.to_path_buf(),
                                ScanOptions {
                                    archives: root.archives_enabled,
                                    fulltext: root.fulltext_enabled,
                                    ..Default::default()
                                },
                                false,
                            );
                        }
                    }
                }),
            );
        }

        // Command: tsindex.scan
        {
            let rt = runtime.clone();
            app.commands.register::<ScanArgs, _>(
                ID,
                Topic::Find,
                "tsindex.scan",
                Words::as_written("增量扫描 TagSpaces 索引根目录"),
                Words::as_written("在后台按双水位线增量扫描指定目录（可选开启只读压缩包与标准 tsi.json 导出）"),
                move |a, app| {
                    let root = a
                        .root
                        .map(PathArg::into_inner)
                        .or_else(|| active_folder(app, a.pane))
                        .ok_or_else(|| anyhow::anyhow!("无法确定索引根目录"))?;
                    let opts = ScanOptions {
                        archives: a.archives,
                        archive_meta: a.archive_meta,
                        fulltext: a.fulltext,
                        emit_tsi: a.emit_tsi,
                        force: a.force,
                        ignore_patterns: Vec::new(),
                    };
                    let started = rt.schedule_scan(app, root.clone(), opts, true);
                    Ok(Outcome::Value(serde_json::json!({
                        "root": root,
                        "started": started,
                    })))
                },
            );
        }

        // Command: tsindex.query
        {
            let rt = runtime.clone();
            app.commands
                .register::<QueryArgs, _>(
                    ID,
                    Topic::Find,
                    "tsindex.query",
                    Words::as_written("查询 TagSpaces 索引库"),
                    Words::as_written("按标签、评分、文件名与可选只读压缩包成员查询已索引根目录"),
                    move |a, app| {
                        let root = a
                            .root
                            .map(PathArg::into_inner)
                            .or_else(|| active_folder(app, a.pane))
                            .ok_or_else(|| anyhow::anyhow!("无法确定查询根目录"))?;
                        let root_key = canonical_root_string(&root)?;
                        let min_rating_half = a
                            .min_rating
                            .and_then(|v| {
                                serde_json::Number::from_f64(v).map(serde_json::Value::Number)
                            })
                            .and_then(|v| parse_rating_half(Some(&v)));
                        let store = rt.store.lock();
                        let root_id = store
                            .get_root_id(&root_key)?
                            .with_context(|| format!("根目录尚未建立索引: {root_key}"))?;
                        let hits = store.query(
                            root_id,
                            &QueryOptions {
                                query: a.query,
                                extensions: a.ext,
                                min_rating_half,
                                include_archives: a.archives,
                                limit: a.limit.unwrap_or(100),
                                offset: a.offset.unwrap_or(0),
                                sort: parse_sort(a.sort.as_deref()),
                            },
                        )?;
                        Ok(Outcome::Value(serde_json::to_value(hits)?))
                    },
                )
                .data();
        }

        // Command: tsindex.stats
        {
            let rt = runtime.clone();
            app.commands
                .register::<StatsArgs, _>(
                    ID,
                    Topic::Find,
                    "tsindex.stats",
                    Words::as_written("统计 TagSpaces 索引标签频次"),
                    Words::as_written("按命名空间前缀统计已索引根目录的标签分布与条目总数"),
                    move |a, app| {
                        let root = a
                            .root
                            .map(PathArg::into_inner)
                            .or_else(|| active_folder(app, a.pane))
                            .ok_or_else(|| anyhow::anyhow!("无法确定统计根目录"))?;
                        let root_key = canonical_root_string(&root)?;
                        let store = rt.store.lock();
                        let root_id = store
                            .get_root_id(&root_key)?
                            .with_context(|| format!("根目录尚未建立索引: {root_key}"))?;
                        let stats = store.stats(
                            root_id,
                            &root_key,
                            a.prefix.as_deref(),
                            a.top.unwrap_or(50),
                        )?;
                        Ok(Outcome::Value(serde_json::to_value(stats)?))
                    },
                )
                .data();
        }

        // Command: tsindex.status
        {
            let rt = runtime.clone();
            app.commands
                .register::<StatusArgs, _>(
                    ID,
                    Topic::Find,
                    "tsindex.status",
                    Words::as_written("查看 TagSpaces 索引状态"),
                    Words::as_written("返回已纳管根目录的上次扫描时间、条目数与压缩包索引开关状态"),
                    move |a, _| {
                        let filter = a
                            .root
                            .map(PathArg::into_inner)
                            .and_then(|p| canonical_root_string(&p).ok());
                        let store = rt.store.lock();
                        let mut roots = store.list_roots()?;
                        if let Some(key) = filter {
                            roots.retain(|r| r.root_path == key);
                        }
                        Ok(Outcome::Value(serde_json::to_value(roots)?))
                    },
                )
                .data();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::app::AppConfig;
    use skwir_core::command::Invocation;
    use std::fs;
    use std::io::Write;
    use std::time::Duration;
    use zip::write::SimpleFileOptions;

    #[test]
    fn plugin_scans_queries_stats_and_status() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        fs::create_dir_all(root.join(".ts")).unwrap();
        fs::write(root.join("cover.avif"), b"img").unwrap();
        fs::write(
            root.join(".ts/cover.avif.json"),
            r#"{"tags":[{"title":"artist:glow"},{"title":"general:solo"}],"rating":5}"#,
        )
        .unwrap();

        let cbz = root.join("vol01.cbz");
        {
            let f = fs::File::create(&cbz).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("001.avif", SimpleFileOptions::default()).unwrap();
            zw.write_all(b"page1").unwrap();
            zw.finish().unwrap();
        }
        fs::write(
            root.join(".ts/vol01.cbz.json"),
            r#"{"tags":[{"title":"artist:glow"}]}"#,
        )
        .unwrap();

        let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
        app.plugins
            .add(Arc::new(TagSpacesIndexPlugin::default()), &app);

        let Outcome::Value(scan_res) = app
            .dispatch(&Invocation::with_args(
                "tsindex.scan",
                &serde_json::json!({
                    "root": PathArg::from(root.as_path()),
                    "archives": true,
                    "emit_tsi": true,
                }),
            ))
            .unwrap()
        else {
            panic!("expected Value from tsindex.scan");
        };
        assert_eq!(scan_res["started"], true);
        assert!(app.scheduler.wait_idle_here(Duration::from_secs(5)));

        let Outcome::Value(hits) = app
            .dispatch(&Invocation::with_args(
                "tsindex.query",
                &serde_json::json!({
                    "root": PathArg::from(root.as_path()),
                    "query": "+artist:glow 001",
                    "archives": true,
                }),
            ))
            .unwrap()
        else {
            panic!("expected Value from tsindex.query");
        };
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["path"], "vol01.cbz!/001.avif");
        assert_eq!(hits[0]["is_virtual"], true);

        let Outcome::Value(stats) = app
            .dispatch(&Invocation::with_args(
                "tsindex.stats",
                &serde_json::json!({
                    "root": PathArg::from(root.as_path()),
                    "prefix": "artist:",
                }),
            ))
            .unwrap()
        else {
            panic!("expected Value from tsindex.stats");
        };
        assert_eq!(stats["top_tags"][0]["tag"], "artist:glow");
        assert_eq!(stats["top_tags"][0]["count"], 2);
        assert_eq!(stats["total_archive_members"], 1);

        let Outcome::Value(status) = app
            .dispatch(&Invocation::with_args(
                "tsindex.status",
                &serde_json::json!({ "root": PathArg::from(root.as_path()) }),
            ))
            .unwrap()
        else {
            panic!("expected Value from tsindex.status");
        };
        assert_eq!(status.as_array().unwrap().len(), 1);
        assert_eq!(status[0]["archives_enabled"], true);
        assert_eq!(status[0]["total_entries"], 2);
    }
}
