//! Skwir downstream plugin: system file manager reveal/open & macOS extension
//! menu integration (`MenuMate`, Quick Actions / Automator Workflows, Share /
//! `AirDrop`).
//!
//! Performance contract for context-menu opening:
//! - Opening a right-click menu runs `system_menu.context_menu` on the UI
//!   thread and MUST NEVER perform disk I/O or wait behind a background scan.
//! - Extension toggles are mirrored into lock-free `AtomicBool`s updated on
//!   registration and `on_settings_changed`.
//! - Catalogs are stored behind `RwLock<Arc<...>>` so the UI thread only clones
//!   an `Arc` under a nanosecond read lock while background workers do all
//!   scanning and JSON/plist parsing outside any lock.
//! - Background rescans are throttled with a monotonic cooldown window, and
//!   asynchronously update open menus via `MenuSource::moved_by(&revision)`.

mod cache;
mod macos_services;
mod menumate;
mod reveal;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use skwir_core::app::{App, NotifyLevel};
use skwir_core::command::{Invocation, Outcome, Topic};
use skwir_core::location::Location;
use skwir_core::os_path::PathArg;
use skwir_core::permissions::{Capabilities, Capability};
use skwir_core::plugin::{Group, Plugin};
use skwir_core::registry::{MenuItem, MenuSource, Submenu};
use skwir_core::scheduler::{Priority, on_window_thread};
use skwir_core::words;
use skwir_core::words::Words;
use skwir_core::workspace::PaneId;

pub use cache::{SETTING_MACOS_EXTENSIONS, SETTING_MENUMATE, SETTING_QUICK_ACTIONS, SETTING_SHARE};

use cache::{Cache, LOOKED_AT_SCAN_COOLDOWN_MS, RIGHT_CLICK_SCAN_COOLDOWN_MS};

pub const ID: &str = "system_menu";

/// Maximum number of selected entries inspected on the UI thread when building
/// the context menu (bounds latency on huge multi-selections).
const MAX_MENU_SELECTION: usize = 256;

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct ContextMenuArgs {
    #[serde(default)]
    pane: Option<PaneId>,
    /// True when invoked for the folder background (`empty folder`).
    #[serde(default)]
    background: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct RunMenuMateArgs {
    action_id: String,
    #[serde(default)]
    pane: Option<PaneId>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct RunWorkflowArgs {
    workflow: PathArg,
    #[serde(default)]
    pane: Option<PaneId>,
}

/// Lightweight `SelectionContext` for UI-thread context-menu construction:
/// avoids `PathBuf` allocations per selected item and caps iteration at
/// `MAX_MENU_SELECTION` so huge selections never stall menu open.
fn selection_context_for_menu(
    app: &App,
    pane: PaneId,
    background: bool,
) -> menumate::SelectionContext {
    let mut ctx = menumate::SelectionContext::default();
    if background {
        return ctx;
    }
    let ws = app.workspace.read();
    if let Some(p) = ws.pane(pane) {
        ctx.count = p.selection.len();
        for id in p.selection.iter().take(MAX_MENU_SELECTION) {
            if let Some(entry) = p.entry(id) {
                if entry.is_dir() {
                    ctx.has_dir = true;
                } else {
                    ctx.has_file = true;
                    if let Some(ext) = Path::new(&entry.name).extension().and_then(|e| e.to_str()) {
                        let low = ext.to_ascii_lowercase();
                        if !ctx.extensions.contains(&low) {
                            ctx.extensions.push(low);
                        }
                    }
                }
            }
        }
    }
    ctx
}

/// Full `SelectionContext` with resolved filesystem paths, used only when the
/// user clicks an action to execute it (never while opening the menu).
fn selection_context_for_exec(
    app: &App,
    pane: Option<PaneId>,
    background: bool,
) -> menumate::SelectionContext {
    let pane = app.pane_or_active(pane);
    let mut ctx = menumate::SelectionContext::default();
    if background {
        ctx.dir = app.works_in(pane).or_else(|_| app.work_dir(pane)).ok();
    } else {
        let ws = app.workspace.read();
        if let Some(p) = ws.pane(pane) {
            for id in p.selection.iter() {
                if let Some(path) = p.path_of(id) {
                    if let Some(entry) = p.entry(id) {
                        if entry.is_dir() {
                            ctx.has_dir = true;
                        } else {
                            ctx.has_file = true;
                            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                                let low = ext.to_ascii_lowercase();
                                if !ctx.extensions.contains(&low) {
                                    ctx.extensions.push(low);
                                }
                            }
                        }
                    }
                    ctx.paths.push(path);
                }
            }
            ctx.count = ctx.paths.len();
            ctx.dir = p.location().and_then(Location::path);
        }
    }
    ctx
}

fn build_dynamic_context_items(args: &ContextMenuArgs, cache: &Arc<Cache>, app: &App) -> Outcome {
    if !cfg!(target_os = "macos") {
        return Outcome::Value(skwir_core::registry::menu_answer(&[]));
    }

    // Lock-free atomic fast path: when disabled, zero locks and zero scans.
    let (master, want_mm, want_qa, want_share) = cache.flags.snapshot();
    if !master || (!want_mm && !want_qa && !want_share) {
        return Outcome::Value(skwir_core::registry::menu_answer(&[]));
    }

    // Trigger background refresh only when needed & cooldown elapsed (never waits).
    if want_mm || want_qa {
        cache.schedule_refresh(app, RIGHT_CLICK_SCAN_COOLDOWN_MS);
    }

    let pane = app.pane_or_active(args.pane);
    let mut items: Vec<MenuItem> = Vec::new();

    // Only inspect selection entries if MenuMate or Quick Actions need filtering.
    let ctx = if want_mm || (want_qa && !args.background) {
        Some(selection_context_for_menu(app, pane, args.background))
    } else {
        None
    };

    // 1. MenuMate actions (top-level + pack submenus), orders 450..479.
    if want_mm && let Some(ctx) = ctx.as_ref() {
        let catalog = Arc::clone(&*cache.menumate.read());
        let mut order: i32 = 450;
        for action in &catalog.actions {
            if !action.filter.matches(ctx) {
                continue;
            }
            let invocation = Invocation::with_args(
                "system_menu.run_menumate",
                &serde_json::json!({
                    "action_id": action.id,
                    "pane": pane,
                }),
            );
            let mut item = MenuItem::new(
                "context",
                Words::as_written(action.title.clone()),
                &action.icon,
                order.min(479),
                invocation,
            );
            if let menumate::Placement::Submenu { id, title } = &action.placement {
                item = item.submenu(Submenu::new(id.clone(), Words::as_written(title.clone())));
            }
            items.push(item);
            order += 1;
        }
    }

    // 2. macOS Automator Quick Actions / Services submenu, order 485.
    if want_qa
        && !args.background
        && let Some(ctx) = ctx.as_ref()
    {
        let qa = Arc::clone(&*cache.quick_actions.read());
        let submenu = Submenu::new(
            "system_menu.quick_actions",
            words!(system_menu_quick_actions = "Quick Actions"),
        );
        for (idx, action) in qa.actions.iter().filter(|a| a.matches(ctx)).enumerate() {
            let invocation = Invocation::with_args(
                "system_menu.run_workflow",
                &serde_json::json!({
                    "workflow": PathArg::from(action.workflow_path.as_path()),
                    "pane": pane,
                }),
            );
            items.push(
                MenuItem::new(
                    "context",
                    Words::as_written(action.title.clone()),
                    "command",
                    485 + i32::try_from(idx).unwrap_or(0).min(10),
                    invocation,
                )
                .submenu(submenu.clone()),
            );
        }
    }

    // 3. macOS native Share picker & AirDrop, orders 490..491 (dynamic so
    //    toggling takes effect immediately without restart).
    if want_share && !args.background {
        items.push(MenuItem::new(
            "context",
            words!(system_menu_share = "Share…"),
            "share",
            490,
            Invocation::with_args("system_menu.share", &serde_json::json!({ "pane": pane })),
        ));
        items.push(MenuItem::new(
            "context",
            words!(system_menu_airdrop = "AirDrop"),
            "share",
            491,
            Invocation::with_args("system_menu.airdrop", &serde_json::json!({ "pane": pane })),
        ));
    }

    Outcome::Value(skwir_core::registry::menu_answer(&items))
}

fn run_menumate_action(
    args: &RunMenuMateArgs,
    cache: &Arc<Cache>,
    app: &App,
) -> anyhow::Result<Outcome> {
    let action = {
        let catalog = Arc::clone(&*cache.menumate.read());
        catalog
            .actions
            .iter()
            .find(|a| a.id == args.action_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("未找到 MenuMate 动作: {}", args.action_id))?
    };

    let pane = app.pane_or_active(args.pane);
    let ctx = selection_context_for_exec(app, Some(pane), false);

    match &action.exec {
        menumate::ActionExec::Builtin(kind) => run_menumate_builtin(*kind, pane, &ctx, app),
        exec @ (menumate::ActionExec::InlineScript { .. }
        | menumate::ActionExec::ScriptFile { .. }) => {
            let exec = exec.clone();
            let paths = ctx.paths;
            let dir = ctx.dir;
            if on_window_thread() {
                let weak = app.weak();
                app.scheduler.spawn(
                    Priority::Visible,
                    "system_menu.menumate",
                    app.lifetime().child(),
                    move || {
                        if let Err(err) =
                            menumate::execute_script_action(&exec, &paths, dir.as_deref())
                            && let Some(app) = weak.upgrade()
                        {
                            app.notify(NotifyLevel::Error, Words::of_error(err));
                        }
                    },
                );
            } else {
                menumate::execute_script_action(&exec, &paths, dir.as_deref())?;
            }
            Ok(Outcome::Done)
        }
    }
}

fn run_menumate_builtin(
    kind: menumate::BuiltinKind,
    pane: PaneId,
    ctx: &menumate::SelectionContext,
    app: &App,
) -> anyhow::Result<Outcome> {
    match kind {
        menumate::BuiltinKind::CopyPath => {
            let text = if ctx.paths.is_empty() {
                ctx.dir
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                ctx.paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            if !text.is_empty() {
                copy_text_to_clipboard(&text)?;
                app.notify(
                    NotifyLevel::Info,
                    words!(system_menu_copied_path = "Path copied"),
                );
            }
            Ok(Outcome::Done)
        }
        menumate::BuiltinKind::Cut => {
            if app.commands.get("cut").is_some() {
                return app.dispatch(&Invocation::with_args(
                    "cut",
                    &serde_json::json!({ "pane": pane }),
                ));
            }
            Ok(Outcome::Done)
        }
        menumate::BuiltinKind::GoParent => {
            let current = ctx
                .dir
                .clone()
                .or_else(|| app.works_in(pane).or_else(|_| app.work_dir(pane)).ok());
            if let Some(parent) = current.and_then(|p| p.parent().map(PathBuf::from)) {
                app.navigate(pane, &Location::from_path(&parent))?;
            }
            Ok(Outcome::Done)
        }
        menumate::BuiltinKind::NewFile => {
            if app.commands.get("new_file").is_some() {
                return app.dispatch(&Invocation::with_args(
                    "new_file",
                    &serde_json::json!({ "pane": pane }),
                ));
            }
            Ok(Outcome::Done)
        }
        menumate::BuiltinKind::OpenTerminal => {
            if app.commands.get("open_terminal").is_some() {
                return app.dispatch(&Invocation::with_args(
                    "open_terminal",
                    &serde_json::json!({ "pane": pane }),
                ));
            }
            Ok(Outcome::Done)
        }
    }
}

fn copy_text_to_clipboard(text: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::io::Write as _;
        use std::process::Stdio;
        let mut child = skwir_platform::process::command("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        let status = child.wait()?;
        anyhow::ensure!(status.success(), "pbcopy failed");
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
        Ok(())
    }
}

/// The system menu & macOS extension integration plugin.
#[derive(Default)]
pub struct SystemMenuPlugin {
    cache: Arc<Cache>,
}

impl std::fmt::Debug for SystemMenuPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemMenuPlugin").finish_non_exhaustive()
    }
}

impl Plugin for SystemMenuPlugin {
    fn id(&self) -> &'static str {
        ID
    }

    fn title(&self) -> Words {
        words!(system_menu_plugin_title = "System File Manager & Extensions")
    }

    fn description(&self) -> Words {
        words!(
            system_menu_plugin_description = "Reveal or open items in Finder / the system file manager, with optional asynchronous macOS MenuMate, Quick Actions, and Share / AirDrop context menus"
        )
    }

    fn group(&self) -> Option<Group> {
        Some(Group::Essentials)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::of(&[Capability::Read, Capability::Programs])
    }

    fn register(&self, app: &App) {
        self.cache.cancel_inflight(app);

        // Cross-platform reveal & open-here commands (always available).
        app.commands
            .register::<reveal::RevealArgs, _>(
                ID,
                Topic::Files,
                "system_menu.reveal",
                reveal::reveal_label(),
                words!(
                    system_menu_reveal_description = "Reveal the selected items in the system file manager (Finder, File Explorer, or Linux file manager)"
                ),
                |a, app| reveal::run_reveal(&a, app),
            )
            .opens_elsewhere();

        app.commands
            .register::<reveal::OpenHereArgs, _>(
                ID,
                Topic::Go,
                "system_menu.open_here",
                reveal::open_here_label(),
                words!(
                    system_menu_open_here_description = "Open the current folder in the system file manager (Finder, File Explorer, or Linux file manager)"
                ),
                |a, app| reveal::run_open_here(&a, app),
            )
            .opens_elsewhere();

        for item in reveal::static_menu_items() {
            app.registry.menus.add(ID, item);
        }

        // Dynamic macOS MenuMate + Quick Actions + Share/AirDrop context menu source.
        {
            let cache = Arc::clone(&self.cache);
            app.commands
                .register::<ContextMenuArgs, _>(
                    ID,
                    Topic::Files,
                    "system_menu.context_menu",
                    words!(system_menu_context_menu_title = "System extension context menu"),
                    words!(
                        system_menu_context_menu_description = "Return cached macOS MenuMate, Quick Actions, and Share menu items for the current selection or folder"
                    ),
                    move |a, app| Ok(build_dynamic_context_items(&a, &cache, app)),
                )
                .data();
        }

        {
            let cache = Arc::clone(&self.cache);
            app.commands.register::<RunMenuMateArgs, _>(
                ID,
                Topic::Files,
                "system_menu.run_menumate",
                words!(system_menu_run_menumate_title = "Run MenuMate action"),
                words!(
                    system_menu_run_menumate_description =
                        "Run a MenuMate extension action on the current selection or folder"
                ),
                move |a, app| run_menumate_action(&a, &cache, app),
            );
        }

        app.commands.register::<RunWorkflowArgs, _>(
            ID,
            Topic::Files,
            "system_menu.run_workflow",
            words!(system_menu_run_workflow_title = "Run macOS Quick Action"),
            words!(
                system_menu_run_workflow_description =
                    "Run a macOS Automator Quick Action (.workflow) on the selected items"
            ),
            |a, app| {
                let workflow = skwir_core::os_path::absolute(&a.workflow)?.to_path_buf();
                let paths = reveal::resolve_selected_paths(
                    &reveal::RevealArgs {
                        pane: a.pane,
                        entries: Vec::new(),
                    },
                    app,
                )?;
                if on_window_thread() {
                    let weak = app.weak();
                    app.scheduler.spawn(
                        Priority::Visible,
                        "system_menu.workflow",
                        app.lifetime().child(),
                        move || {
                            if let Err(err) = macos_services::run_quick_action(&workflow, &paths)
                                && let Some(app) = weak.upgrade()
                            {
                                app.notify(NotifyLevel::Error, Words::of_error(err));
                            }
                        },
                    );
                } else {
                    macos_services::run_quick_action(&workflow, &paths)?;
                }
                Ok(Outcome::Done)
            },
        );

        app.commands
            .register::<reveal::RevealArgs, _>(
                ID,
                Topic::Files,
                "system_menu.share",
                words!(system_menu_share = "Share…"),
                words!(
                    system_menu_share_description = "Open the native macOS Share sheet (AirDrop, Mail, Messages, and sharing extensions)"
                ),
                |a, app| {
                    let paths = reveal::resolve_selected_paths(&a, app)?;
                    macos_services::show_share_picker(paths)?;
                    Ok(Outcome::Done)
                },
            )
            .opens_elsewhere();

        app.commands
            .register::<reveal::RevealArgs, _>(
                ID,
                Topic::Files,
                "system_menu.airdrop",
                words!(system_menu_airdrop = "AirDrop"),
                words!(
                    system_menu_airdrop_description =
                        "Send selected files via native macOS AirDrop"
                ),
                |a, app| {
                    let paths = reveal::resolve_selected_paths(&a, app)?;
                    macos_services::send_via_airdrop(paths)?;
                    Ok(Outcome::Done)
                },
            )
            .opens_elsewhere();

        if cfg!(target_os = "macos") {
            cache::declare_macos_settings(app);
            self.cache.flags.sync_from(app);

            app.registry.menu_sources.add(
                ID,
                MenuSource::new(
                    "context",
                    Some("selection !place"),
                    Invocation::new("system_menu.context_menu"),
                    Vec::new(),
                )
                .moved_by(&self.cache.revision),
            );
            app.registry.menu_sources.add(
                ID,
                MenuSource::new(
                    "context",
                    Some("empty folder"),
                    Invocation::with_args(
                        "system_menu.context_menu",
                        &serde_json::json!({ "background": true }),
                    ),
                    Vec::new(),
                )
                .moved_by(&self.cache.revision),
            );

            // Warm up MenuMate & Quick Actions cache asynchronously only if enabled.
            self.cache.schedule_refresh(app, 0);
        }
    }

    fn on_settings_changed(&self, app: &App, _keys: &[String]) {
        if !cfg!(target_os = "macos") {
            return;
        }
        self.cache.flags.sync_from(app);
        let (master, want_mm, want_qa, _) = self.cache.flags.snapshot();
        if !master {
            self.cache.cancel_inflight(app);
        } else if self.cache.needs_initial_scan(want_mm, want_qa) {
            self.cache.schedule_refresh(app, 0);
        }
        self.cache.revision.fetch_add(1, Ordering::AcqRel);
        app.wake();
    }

    fn on_looked_at(&self, app: &App) {
        self.cache.schedule_refresh(app, LOOKED_AT_SCAN_COOLDOWN_MS);
    }

    fn on_disable(&self, _app: &App) {
        if let Some(lifetime) = self.cache.lifetime.lock().take() {
            lifetime.cancel();
        }
        self.cache.refreshing.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::app::AppConfig;

    fn context_menu_commands(app: &App, pane: PaneId, background: bool) -> Vec<String> {
        let outcome = app
            .dispatch(&Invocation::with_args(
                "system_menu.context_menu",
                &serde_json::json!({ "pane": pane, "background": background }),
            ))
            .unwrap();
        let Outcome::Value(val) = outcome else {
            panic!("expected menu answer value");
        };
        val.get("items")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|item| {
                item.get("command")
                    .and_then(|c| c.get("name"))
                    .and_then(|n| n.as_str())
                    .map(str::to_owned)
            })
            .collect()
    }

    fn apply_setting(app: &App, key: &str, value: &str) {
        app.dispatch(&Invocation::with_args(
            "settings.apply",
            &serde_json::json!({ "changes": { key: value } }),
        ))
        .unwrap();
    }

    #[test]
    fn registers_reveal_and_open_here_menu_items_and_withdraws_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let app = App::new(AppConfig::ephemeral(tmp.path())).unwrap();
        app.plugins.add(Arc::new(SystemMenuPlugin::default()), &app);

        assert!(app.commands.get("system_menu.reveal").is_some());
        assert!(app.commands.get("system_menu.open_here").is_some());
        let menus = app.registry.menus.all();
        assert!(
            menus
                .iter()
                .any(|m| &*m.command.name == "system_menu.reveal" && m.order == 3),
            "reveal item registered at order 3"
        );
        assert!(
            menus
                .iter()
                .any(|m| &*m.command.name == "system_menu.open_here" && m.order == 3),
            "open_here item registered at order 3"
        );

        app.plugins.set_enabled(ID, false, &app);
        assert!(app.commands.get("system_menu.reveal").is_none());
        assert!(app.registry.menus.all().is_empty());
    }

    #[test]
    fn selection_context_captures_files_and_extensions_without_allocating_paths() {
        use skwir_core::location::ListingEvent;
        use skwir_core::{Entry, EntryId, EntryKind, FileId};

        let tmp = tempfile::tempdir().unwrap();
        let app = App::new(AppConfig::ephemeral(tmp.path())).unwrap();
        let pane = app.workspace.read().active_id();

        let file_id = EntryId {
            file: FileId::new(0, 1),
            at: 0,
        };
        let dir_id = EntryId {
            file: FileId::new(0, 2),
            at: 0,
        };
        {
            let mut ws = app.workspace.write();
            let p = ws.pane_mut(pane).unwrap();
            p.listing.apply(ListingEvent::Added(vec![
                Entry::new(file_id, "manga_ocr.zip", EntryKind::File),
                Entry::new(dir_id, "models", EntryKind::Directory),
            ]));
            p.listing.apply(ListingEvent::Complete);
            p.selection.set(vec![file_id, dir_id]);
        }

        let menu_ctx = selection_context_for_menu(&app, pane, false);
        assert_eq!(menu_ctx.count, 2);
        assert!(
            menu_ctx.paths.is_empty(),
            "menu context avoids PathBuf allocs"
        );
        assert!(menu_ctx.has_file);
        assert!(menu_ctx.has_dir);
        assert_eq!(menu_ctx.extensions, ["zip"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_extension_toggles_gate_items_and_preserve_reveal() {
        use skwir_core::location::ListingEvent;
        use skwir_core::{Entry, EntryId, EntryKind, FileId};

        let tmp = tempfile::tempdir().unwrap();
        let app = App::new(AppConfig::ephemeral(tmp.path())).unwrap();
        let plugin = Arc::new(SystemMenuPlugin::default());
        let dyn_plugin: Arc<dyn Plugin> = Arc::clone(&plugin) as Arc<dyn Plugin>;
        app.plugins.add(dyn_plugin, &app);

        // Cancel the async startup warmup so the test controls the in-memory
        // snapshot deterministically without touching the host's ~/Library.
        plugin.cache.cancel_inflight(&app);
        let _ = app
            .scheduler
            .wait_idle_here(std::time::Duration::from_secs(5));

        *plugin.cache.menumate.write() = Arc::new(menumate::MenuMateCatalog {
            root: None,
            stamp: 1,
            actions: vec![menumate::MenuMateAction {
                id: "copy_path".into(),
                title: "复制路径".into(),
                icon: "copy".into(),
                placement: menumate::Placement::TopLevel,
                filter: menumate::TargetFilter::default(),
                exec: menumate::ActionExec::Builtin(menumate::BuiltinKind::CopyPath),
                order: 0,
            }],
        });
        plugin.cache.menumate_loaded.store(true, Ordering::Release);
        *plugin.cache.quick_actions.write() = Arc::new(macos_services::QuickActionCatalog {
            stamp: 1,
            actions: vec![macos_services::QuickAction {
                id: "qa-1".into(),
                title: "测试快速操作".into(),
                workflow_path: PathBuf::from("/tmp/test.workflow"),
                file_types: vec!["public.image".into()],
            }],
        });
        plugin
            .cache
            .quick_actions_loaded
            .store(true, Ordering::Release);
        plugin
            .cache
            .last_scan_ms
            .store(cache::monotonic_ms(), Ordering::Release);

        // Verify all 4 settings are declared with proper hierarchy.
        assert!(app.settings.spec(SETTING_MACOS_EXTENSIONS).is_some());
        assert_eq!(
            app.settings.spec(SETTING_MENUMATE).unwrap().under,
            SETTING_MACOS_EXTENSIONS
        );
        assert_eq!(
            app.settings.spec(SETTING_QUICK_ACTIONS).unwrap().under,
            SETTING_MACOS_EXTENSIONS
        );
        assert_eq!(
            app.settings.spec(SETTING_SHARE).unwrap().under,
            SETTING_MACOS_EXTENSIONS
        );

        let pane = app.workspace.read().active_id();
        let file_id = EntryId {
            file: FileId::new(0, 10),
            at: 0,
        };
        {
            let mut ws = app.workspace.write();
            let p = ws.pane_mut(pane).unwrap();
            p.listing.apply(ListingEvent::Added(vec![Entry::new(
                file_id,
                "sample.png",
                EntryKind::File,
            )]));
            p.listing.apply(ListingEvent::Complete);
            p.selection.set(vec![file_id]);
        }

        // All enabled by default.
        let cmds = context_menu_commands(&app, pane, false);
        assert!(cmds.iter().any(|c| c == "system_menu.run_menumate"));
        assert!(cmds.iter().any(|c| c == "system_menu.run_workflow"));
        assert!(cmds.iter().any(|c| c == "system_menu.share"));
        assert!(cmds.iter().any(|c| c == "system_menu.airdrop"));

        // Disable only MenuMate -> Quick Actions & Share remain, revision bumps.
        let rev_before = plugin.cache.revision.load(Ordering::Acquire);
        apply_setting(&app, SETTING_MENUMATE, "false");
        assert!(plugin.cache.revision.load(Ordering::Acquire) > rev_before);

        let cmds = context_menu_commands(&app, pane, false);
        assert!(!cmds.iter().any(|c| c == "system_menu.run_menumate"));
        assert!(cmds.iter().any(|c| c == "system_menu.run_workflow"));
        assert!(cmds.iter().any(|c| c == "system_menu.share"));

        // Disable Share sub-toggle -> Share & AirDrop disappear, Quick Actions remain.
        apply_setting(&app, SETTING_SHARE, "false");
        let cmds = context_menu_commands(&app, pane, false);
        assert!(!cmds.iter().any(|c| c == "system_menu.share"));
        assert!(!cmds.iter().any(|c| c == "system_menu.airdrop"));
        assert!(cmds.iter().any(|c| c == "system_menu.run_workflow"));

        // Disable master switch -> all dynamic macOS extension items disappear,
        // while static Finder reveal/open-here stay registered.
        apply_setting(&app, SETTING_MACOS_EXTENSIONS, "false");

        let cmds = context_menu_commands(&app, pane, false);
        assert!(cmds.is_empty(), "master switch off yields zero items");
        assert!(
            app.registry
                .menus
                .all()
                .iter()
                .any(|m| &*m.command.name == "system_menu.reveal"),
            "Finder reveal remains available when extensions are off"
        );
    }
}
