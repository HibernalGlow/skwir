//! Modular Rossi integration plugin for the embedded Skwir shell.
//!
//! Keeps all Rossi-specific menu registrations, command handling, mode toggles,
//! smart penetration routing, favorite toggling, new-tab folder opening, and
//! adjacent-book navigation isolated from both `skwir-ui` and the macOS
//! GPUI/C-ABI host adapter (`lib.rs`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{Value as JsonValue, json};
use skwir_core::command::{Invocation, NoArgs, Outcome, Topic};
use skwir_core::registry::MenuItem;
use skwir_core::words::Words;
use skwir_core::{App as SkwirApp, Location};
use skwir_ui::embed::{OpenEntryKind, OpenEntryOutcome, PaneListingContext};

use crate::archive_provider::{
    ArchiveLocationProvider, location_for_archive, parse_archive_location,
};
use crate::rossi_book_nav::build_book_navigation_json;
use crate::rossi_penetration::{
    ArchiveAction, OpenDecision, decide_filesystem_open, is_archive_path, is_image_path,
    is_media_path,
};

pub const PLUGIN_ID: &str = "rossi-archive";
pub const MODES_OWNER: &str = "rossi-modes";
pub const CMD_OPEN_IN_READER: &str = "rossi.open_in_reader";
pub const CMD_OPEN_MATCHED_IN_READER: &str = "rossi.open_matched_in_reader";
pub const CMD_BROWSE_ARCHIVE: &str = "rossi.browse_archive";
pub const CMD_FORCE_ENTER_DIR: &str = "rossi.force_enter_dir";
pub const CMD_TOGGLE_FAVORITE: &str = "rossi.toggle_favorite";
pub const CMD_TOGGLE_PENETRATION: &str = "rossi.toggle_penetration";
pub const CMD_TOGGLE_NEW_TAB: &str = "rossi.toggle_open_folder_in_new_tab";
pub const CMD_TOGGLE_ARCHIVE_MODE: &str = "rossi.toggle_archive_mode";
pub const CMD_TOGGLE_SINGLE_CLICK: &str = "rossi.toggle_single_click";
pub const MATCHED_ONLY_KEY: &str = "search_pool.matched_only";
pub const CMD_TOGGLE_MATCHED_PAGES_ONLY: &str = "rossi.toggle_matched_pages_only";

const ROSSI_ARCHIVES_WHEN: &str =
    "selection single kind:archive|kind:application/x-cd-image !place";

/// Runtime options pushed from Rossi's `FileManagerSettingState` into the
/// embedded Skwir plugin, and bidirectionally toggleable from Skwir menus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RossiPluginOptions {
    pub penetration_enabled: bool,
    pub archive_action: ArchiveAction,
    pub open_folder_in_new_tab: bool,
    pub single_click: bool,
    pub matched_pages_only: bool,
}

impl Default for RossiPluginOptions {
    fn default() -> Self {
        Self {
            penetration_enabled: true,
            archive_action: ArchiveAction::OpenInReader,
            open_folder_in_new_tab: false,
            single_click: false,
            matched_pages_only: false,
        }
    }
}

impl RossiPluginOptions {
    pub fn from_params(params: &JsonValue) -> Self {
        let mut opts = Self::default();
        opts.apply_json(params);
        opts
    }

    pub fn apply_json(&mut self, obj: &JsonValue) {
        if let Some(pen) = obj.get("penetrationEnabled").and_then(JsonValue::as_bool) {
            self.penetration_enabled = pen;
        }
        if let Some(arch) = obj.get("archiveAction").and_then(JsonValue::as_str) {
            self.archive_action = parse_archive_action(Some(arch));
        }
        if let Some(new_tab) = obj.get("openFolderInNewTab").and_then(JsonValue::as_bool) {
            self.open_folder_in_new_tab = new_tab;
        }
        if let Some(single_click) = obj.get("singleClick").and_then(JsonValue::as_bool) {
            self.single_click = single_click;
        }
        if let Some(only_matched) = obj.get("matchedPagesOnly").and_then(JsonValue::as_bool) {
            self.matched_pages_only = only_matched;
        }
    }

    pub fn archive_action_str(self) -> &'static str {
        match self.archive_action {
            ArchiveAction::BrowseVirtual => "browse_virtual",
            ArchiveAction::OpenInReader => "open_in_reader",
        }
    }

    pub fn to_option_changed_json(self) -> JsonValue {
        json!({
            "type": "optionChanged",
            "penetrationEnabled": self.penetration_enabled,
            "openFolderInNewTab": self.open_folder_in_new_tab,
            "archiveAction": self.archive_action_str(),
            "singleClick": self.single_click,
            "matchedPagesOnly": self.matched_pages_only,
        })
    }
}

fn parse_archive_action(raw: Option<&str>) -> ArchiveAction {
    match raw.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("browse_virtual") | Some("browse") | Some("virtual") => ArchiveAction::BrowseVirtual,
        _ => ArchiveAction::OpenInReader,
    }
}

pub type OptionEventSink = Arc<dyn Fn(&JsonValue) + Send + Sync>;

/// Shared controller synchronizing Rossi mode toggles between Skwir toolbar
/// menus, command palette invocations, and the embedding Flutter host.
#[derive(Default)]
pub struct RossiModeController {
    options: RwLock<RossiPluginOptions>,
    sinks: Mutex<Vec<(i64, OptionEventSink)>>,
}

impl RossiModeController {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn get(&self) -> RossiPluginOptions {
        *self
            .options
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn attach_sink(&self, view_id: i64, sink: OptionEventSink) {
        let mut sinks = self
            .sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sinks.retain(|(id, _)| *id != view_id);
        sinks.push((view_id, sink));
    }

    pub fn detach_sink(&self, view_id: i64) {
        let mut sinks = self
            .sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sinks.retain(|(id, _)| *id != view_id);
    }

    pub fn apply_json(&self, app: &SkwirApp, obj: &JsonValue) {
        let (next, single_click_changed) = {
            let mut guard = self
                .options
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = *guard;
            guard.matched_pages_only = app.settings.get::<bool>(MATCHED_ONLY_KEY).unwrap_or(guard.matched_pages_only);
            guard.apply_json(obj);
            if obj.get("matchedPagesOnly").and_then(JsonValue::as_bool).is_some() {
                app.settings.set(MATCHED_ONLY_KEY, guard.matched_pages_only.into());
            }
            if *guard == before {
                return;
            }
            (*guard, before.single_click != guard.single_click)
        };
        if single_click_changed {
            app.settings
                .set(skwir_ui::settings::SINGLE_CLICK_KEY, next.single_click.into());
        }
        sync_mode_menus(app, next);
        app.wake();
    }

    pub fn toggle(&self, app: &SkwirApp, command: &str) -> RossiPluginOptions {
        let next = {
            let mut guard = self
                .options
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.matched_pages_only = app.settings.get::<bool>(MATCHED_ONLY_KEY).unwrap_or(guard.matched_pages_only);
            match command {
                CMD_TOGGLE_PENETRATION => {
                    guard.penetration_enabled = !guard.penetration_enabled;
                }
                CMD_TOGGLE_NEW_TAB => {
                    guard.open_folder_in_new_tab = !guard.open_folder_in_new_tab;
                }
                CMD_TOGGLE_ARCHIVE_MODE => {
                    guard.archive_action = match guard.archive_action {
                        ArchiveAction::OpenInReader => ArchiveAction::BrowseVirtual,
                        ArchiveAction::BrowseVirtual => ArchiveAction::OpenInReader,
                    };
                }
                CMD_TOGGLE_SINGLE_CLICK => {
                    guard.single_click = !guard.single_click;
                }
                CMD_TOGGLE_MATCHED_PAGES_ONLY => {
                    guard.matched_pages_only = !guard.matched_pages_only;
                }
                _ => return *guard,
            }
            *guard
        };
        if command == CMD_TOGGLE_MATCHED_PAGES_ONLY {
            app.settings.set(MATCHED_ONLY_KEY, next.matched_pages_only.into());
            let _ = app.settings.save();
        }
        if command == CMD_TOGGLE_SINGLE_CLICK {
            app.settings
                .set(skwir_ui::settings::SINGLE_CLICK_KEY, next.single_click.into());
            let _ = app.settings.save();
        }
        sync_mode_menus(app, next);
        let payload = next.to_option_changed_json();
        let sinks: Vec<OptionEventSink> = self
            .sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(_, sink)| Arc::clone(sink))
            .collect();
        for sink in sinks {
            sink(&payload);
        }
        app.wake();
        next
    }
}

/// Host-bound events produced by the Rossi plugin and serialized to the
/// embedding Flutter layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RossiHostEvent {
    Open {
        source: PathBuf,
        initial_page_name: Option<String>,
        penetrated_from: Option<PathBuf>,
        book_navigation_json: Option<String>,
        matched_pages: Option<Vec<String>>,
    },
    ToggleFavorite {
        path: PathBuf,
        name: String,
        is_directory: bool,
    },
    Status(String),
}

impl RossiHostEvent {
    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Open {
                source,
                initial_page_name,
                penetrated_from,
                book_navigation_json,
                matched_pages,
            } => {
                let mut payload = json!({
                    "type": "open",
                    "source": source.to_string_lossy(),
                    "isArchive": is_archive_path(source),
                });
                if let Some(page_name) = initial_page_name {
                    payload["initialPageName"] = JsonValue::String(page_name.clone());
                }
                if let Some(from) = penetrated_from
                    && from != source
                {
                    payload["penetratedFrom"] =
                        JsonValue::String(from.to_string_lossy().into_owned());
                }
                if let Some(nav_json) = book_navigation_json
                    && !nav_json.is_empty()
                {
                    payload["bookNavigationJson"] = JsonValue::String(nav_json.clone());
                }
                if let Some(pages) = matched_pages
                    && !pages.is_empty()
                {
                    payload["matchedOnly"] = JsonValue::Bool(true);
                    payload["matchedPages"] = JsonValue::Array(
                        pages.iter().cloned().map(JsonValue::String).collect(),
                    );
                }
                payload
            }
            Self::ToggleFavorite {
                path,
                name,
                is_directory,
            } => json!({
                "type": "toggleFavorite",
                "path": path.to_string_lossy(),
                "name": name,
                "isDirectory": is_directory,
            }),
            Self::Status(message) => json!({
                "type": "status",
                "message": message,
            }),
        }
    }
}

fn mode_menu_items(opts: RossiPluginOptions) -> Vec<MenuItem> {
    let browse_virtual = opts.archive_action == ArchiveAction::BrowseVirtual;
    let specs = [
        (
            800,
            "穿透模式（自动进入单层漫画）",
            CMD_TOGGLE_PENETRATION,
            opts.penetration_enabled,
        ),
        (
            801,
            "默认在新页签打开文件夹",
            CMD_TOGGLE_NEW_TAB,
            opts.open_folder_in_new_tab,
        ),
        (
            802,
            "压缩包默认虚拟进包浏览",
            CMD_TOGGLE_ARCHIVE_MODE,
            browse_virtual,
        ),
        (
            803,
            "单击直接打开 / 穿透",
            CMD_TOGGLE_SINGLE_CLICK,
            opts.single_click,
        ),
        (
            804,
            "仅向阅读器传输命中页",
            CMD_TOGGLE_MATCHED_PAGES_ONLY,
            opts.matched_pages_only,
        ),
    ];
    let mut items = Vec::with_capacity(specs.len() * 2);
    for menu in ["view_options", "more"] {
        for (order, label, cmd, checked) in specs {
            items.push(
                MenuItem::new(
                    menu,
                    Words::as_written(label),
                    "",
                    order,
                    Invocation::new(cmd),
                )
                .checked(checked),
            );
        }
    }
    items
}

pub fn sync_mode_menus(app: &SkwirApp, opts: RossiPluginOptions) {
    app.registry
        .menus
        .replace_owner(MODES_OWNER, mode_menu_items(opts));
}

const STANDALONE_VENIRE_MENU_OWNER: &str = "light_reader.venire";

/// Register the Rossi virtual `archive:` provider, context menu items, and
/// live mode toggle commands/menus on a Skwir `App` instance.
pub fn register(app: &Arc<SkwirApp>, modes: &Arc<RossiModeController>) {
    app.register_provider(PLUGIN_ID, Arc::new(ArchiveLocationProvider));
    // Replace the standalone `venire.open` preview action with the embedded
    // in-process `rossi.open_in_reader` action.
    app.registry.menus.remove_owner(STANDALONE_VENIRE_MENU_OWNER);
    app.registry.menus.add(
        PLUGIN_ID,
        MenuItem::new(
            "preview",
            Words::as_written("在 Venire 中打开"),
            "image",
            -10,
            Invocation::new(CMD_OPEN_IN_READER),
        )
        .when("!place"),
    );
    app.registry.menus.add(
        PLUGIN_ID,
        MenuItem::new(
            "context",
            Words::as_written("在 Venire 中打开"),
            "image",
            105,
            Invocation::new(CMD_OPEN_IN_READER),
        )
        .when("selection single !place"),
    );
    app.registry.menus.add(
        PLUGIN_ID,
        MenuItem::new(
            "preview",
            Words::as_written("仅在 Venire 中打开命中页"),
            "image",
            -9,
            Invocation::new(CMD_OPEN_MATCHED_IN_READER),
        )
        .when("!place"),
    );
    app.registry.menus.add(
        PLUGIN_ID,
        MenuItem::new(
            "context",
            Words::as_written("仅在 Venire 中打开命中页"),
            "image",
            106,
            Invocation::new(CMD_OPEN_MATCHED_IN_READER),
        )
        .when(ROSSI_ARCHIVES_WHEN),
    );
    app.registry.menus.add(
        PLUGIN_ID,
        MenuItem::new(
            "context",
            Words::as_written("虚拟进包浏览"),
            "archive",
            106,
            Invocation::new(CMD_BROWSE_ARCHIVE),
        )
        .when(ROSSI_ARCHIVES_WHEN),
    );
    app.registry.menus.add(
        PLUGIN_ID,
        MenuItem::new(
            "context",
            Words::as_written("强制进入目录 (跳过穿透)"),
            "folder",
            107,
            Invocation::new(CMD_FORCE_ENTER_DIR),
        )
        .when("selection single dir !place"),
    );
    app.registry.menus.add(
        PLUGIN_ID,
        MenuItem::new(
            "context",
            Words::as_written("加入 / 取消 Rossi 收藏"),
            "star",
            108,
            Invocation::new(CMD_TOGGLE_FAVORITE),
        )
        .when("selection single !place"),
    );

    let toggle_specs = [
        (
            CMD_TOGGLE_PENETRATION,
            "Rossi: 切换穿透模式",
            "开启或关闭单层漫画目录/压缩包智能穿透",
        ),
        (
            CMD_TOGGLE_NEW_TAB,
            "Rossi: 切换默认在新页签打开文件夹",
            "开启后双击或进入文件夹时默认新建页签打开",
        ),
        (
            CMD_TOGGLE_ARCHIVE_MODE,
            "Rossi: 切换压缩包默认虚拟进包浏览",
            "在直接进 Rossi 阅读器与虚拟进包浏览之间切换",
        ),
        (
            CMD_TOGGLE_SINGLE_CLICK,
            "Rossi: 切换单击直接打开 / 穿透",
            "开启后左键单击直接打开文件或穿透单层漫画目录，按住 Alt 单击强制进入目录",
        ),
        (
            CMD_TOGGLE_MATCHED_PAGES_ONLY,
            "Rossi: 切换仅向阅读器传输命中页",
            "开启后在标签搜索下打开压缩包时，只将命中的内页传给 Rossi 阅读器",
        ),
    ];
    for (cmd_name, title, desc) in toggle_specs {
        let controller = Arc::clone(modes);
        app.commands.register_raw::<NoArgs, _>(
            MODES_OWNER,
            Topic::View,
            cmd_name,
            Words::as_written(title),
            Words::as_written(desc),
            move |_args, app| {
                controller.toggle(app, cmd_name);
                Ok(Outcome::Done)
            },
        );
    }

    let persisted_single_click = app
        .settings
        .get::<bool>(skwir_ui::settings::SINGLE_CLICK_KEY)
        .unwrap_or(false);
    {
        let mut guard = modes
            .options
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.single_click = persisted_single_click;
        guard.matched_pages_only = app.settings.get::<bool>(MATCHED_ONLY_KEY).unwrap_or(false);
    }

    sync_mode_menus(app, modes.get());
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn dir_outcome(dir: PathBuf, open_folder_in_new_tab: bool) -> OpenEntryOutcome {
    let loc = Location::from_path(dir);
    if open_folder_in_new_tab {
        OpenEntryOutcome::OpenInNewTab(loc)
    } else {
        OpenEntryOutcome::Navigate(loc)
    }
}

/// Pure entry-activation handler for the Rossi plugin.
pub fn handle_entry(
    location: &Location,
    kind: &OpenEntryKind,
    listing: &PaneListingContext,
    options: RossiPluginOptions,
) -> (OpenEntryOutcome, Vec<RossiHostEvent>) {
    let mut events = Vec::new();

    // 1. Virtual `archive:` location.
    if let Some((archive_path, inner)) = parse_archive_location(location) {
        if matches!(kind, OpenEntryKind::Custom(cmd) if cmd == CMD_TOGGLE_FAVORITE) {
            events.push(RossiHostEvent::ToggleFavorite {
                name: display_name(&archive_path),
                path: archive_path,
                is_directory: false,
            });
            return (OpenEntryOutcome::Consumed, events);
        }
        if !inner.is_empty() && is_media_path(Path::new(&inner)) {
            let nav_json = build_book_navigation_json(
                None,
                &[],
                &archive_path,
                &archive_path,
                options.penetration_enabled,
                listing.show_hidden,
            );
            events.push(RossiHostEvent::Open {
                source: archive_path,
                initial_page_name: Some(inner),
                penetrated_from: None,
                book_navigation_json: Some(nav_json),
                matched_pages: None,
            });
            return (OpenEntryOutcome::Consumed, events);
        }
        events.push(RossiHostEvent::Status(format!(
            "包内浏览: {}",
            if inner.is_empty() {
                display_name(&archive_path)
            } else {
                inner
            }
        )));
        return (OpenEntryOutcome::Navigate(location.clone()), events);
    }

    // 2. Filesystem path location (`path:`).
    let Some(path) = location.path() else {
        return (OpenEntryOutcome::PassThrough, events);
    };

    match kind {
        OpenEntryKind::Custom(cmd) if cmd == CMD_TOGGLE_FAVORITE => {
            events.push(RossiHostEvent::ToggleFavorite {
                name: display_name(&path),
                is_directory: path.is_dir(),
                path,
            });
            (OpenEntryOutcome::Consumed, events)
        }
        OpenEntryKind::Custom(cmd) if cmd == CMD_BROWSE_ARCHIVE => {
            if is_archive_path(&path) {
                let loc = location_for_archive(&path, "");
                events.push(RossiHostEvent::Status(format!(
                    "虚拟进包: {}",
                    display_name(&path)
                )));
                (OpenEntryOutcome::Navigate(loc), events)
            } else {
                (OpenEntryOutcome::PassThrough, events)
            }
        }
        OpenEntryKind::Custom(cmd) if cmd == CMD_FORCE_ENTER_DIR => {
            if path.is_dir() {
                events.push(RossiHostEvent::Status(format!(
                    "强制进入目录: {}",
                    display_name(&path)
                )));
                (dir_outcome(path, options.open_folder_in_new_tab), events)
            } else {
                (OpenEntryOutcome::PassThrough, events)
            }
        }
        OpenEntryKind::Custom(cmd)
            if cmd == CMD_OPEN_MATCHED_IN_READER || cmd == "pool.open_matched" =>
        {
            let nav_json = build_book_navigation_json(
                listing.directory.as_deref(),
                &listing.entries,
                &path,
                &path,
                options.penetration_enabled,
                listing.show_hidden,
            );
            events.push(RossiHostEvent::Open {
                source: path,
                initial_page_name: None,
                penetrated_from: None,
                book_navigation_json: Some(nav_json),
                matched_pages: None,
            });
            (OpenEntryOutcome::Consumed, events)
        }
        OpenEntryKind::Custom(cmd) if cmd == CMD_OPEN_IN_READER => {
            if path.is_file() && is_image_path(&path) {
                if let Some(parent) = path.parent() {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                    let nav_json = build_book_navigation_json(
                        listing.directory.as_deref(),
                        &listing.entries,
                        parent,
                        parent,
                        options.penetration_enabled,
                        listing.show_hidden,
                    );
                    events.push(RossiHostEvent::Open {
                        source: parent.to_path_buf(),
                        initial_page_name: name,
                        penetrated_from: None,
                        book_navigation_json: Some(nav_json),
                        matched_pages: None,
                    });
                    return (OpenEntryOutcome::Consumed, events);
                }
            }
            let nav_json = build_book_navigation_json(
                listing.directory.as_deref(),
                &listing.entries,
                &path,
                &path,
                options.penetration_enabled,
                listing.show_hidden,
            );
            events.push(RossiHostEvent::Open {
                source: path,
                initial_page_name: None,
                penetrated_from: None,
                book_navigation_json: Some(nav_json),
                matched_pages: None,
            });
            (OpenEntryOutcome::Consumed, events)
        }
        OpenEntryKind::Custom(_) => (OpenEntryOutcome::PassThrough, events),
        OpenEntryKind::Default {
            force_enter,
            single_click,
        } => {
            // Double-clicking a folder in Skwir always enters it rather than
            // penetrating into Rossi Reader; in single-click mode (without Alt),
            // single-clicking a penetratable folder opens it directly in the reader.
            if path.is_dir() && !*single_click {
                return if options.open_folder_in_new_tab {
                    (OpenEntryOutcome::OpenInNewTab(Location::from_path(path)), events)
                } else {
                    (OpenEntryOutcome::PassThrough, events)
                };
            }
            match decide_filesystem_open(
                &path,
                options.penetration_enabled,
                options.archive_action,
                *force_enter,
            ) {
                OpenDecision::OpenInReader {
                    source,
                    initial_page_name,
                    penetrated_from,
                } => {
                    let activated = penetrated_from.as_deref().unwrap_or(&path);
                    let nav_json = build_book_navigation_json(
                        listing.directory.as_deref(),
                        &listing.entries,
                        activated,
                        &source,
                        options.penetration_enabled,
                        listing.show_hidden,
                    );
                    events.push(RossiHostEvent::Open {
                        source,
                        initial_page_name,
                        penetrated_from,
                        book_navigation_json: Some(nav_json),
                        matched_pages: None,
                    });
                    (OpenEntryOutcome::Consumed, events)
                }
                OpenDecision::BrowseArchive { archive_path } => {
                    let loc = location_for_archive(&archive_path, "");
                    events.push(RossiHostEvent::Status(format!(
                        "虚拟进包: {}",
                        display_name(&archive_path)
                    )));
                    (OpenEntryOutcome::Navigate(loc), events)
                }
                OpenDecision::NavigateDir(dir) => {
                    if options.open_folder_in_new_tab {
                        (OpenEntryOutcome::OpenInNewTab(Location::from_path(dir)), events)
                    } else {
                        (OpenEntryOutcome::PassThrough, events)
                    }
                }
                OpenDecision::PassThrough => (OpenEntryOutcome::PassThrough, events),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::app::AppConfig;
    use skwir_core::registry::Check;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rossi_plugin_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn toggle_favorite_emits_event_for_dir_and_virtual_archive() {
        let root = make_temp_dir("fav");
        let dir = root.join("FavBook");
        fs::create_dir_all(&dir).unwrap();

        let (outcome, events) = handle_entry(
            &Location::from_path(dir.clone()),
            &OpenEntryKind::Custom(CMD_TOGGLE_FAVORITE.into()),
            &PaneListingContext::default(),
            RossiPluginOptions::default(),
        );
        assert_eq!(outcome, OpenEntryOutcome::Consumed);
        assert_eq!(
            events,
            vec![RossiHostEvent::ToggleFavorite {
                path: dir,
                name: "FavBook".into(),
                is_directory: true,
            }]
        );

        let zip = root.join("vol.cbz");
        let arch_loc = location_for_archive(&zip, "001.jpg");
        let (outcome, events) = handle_entry(
            &arch_loc,
            &OpenEntryKind::Custom(CMD_TOGGLE_FAVORITE.into()),
            &PaneListingContext::default(),
            RossiPluginOptions::default(),
        );
        assert_eq!(outcome, OpenEntryOutcome::Consumed);
        assert_eq!(
            events,
            vec![RossiHostEvent::ToggleFavorite {
                path: zip,
                name: "vol.cbz".into(),
                is_directory: false,
            }]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn open_folder_in_new_tab_routes_branch_and_force_enter_to_new_tab() {
        let root = make_temp_dir("newtab");
        let branch = root.join("Author");
        fs::create_dir_all(branch.join("Book1")).unwrap();
        fs::create_dir_all(branch.join("Book2")).unwrap();

        let opts = RossiPluginOptions {
            open_folder_in_new_tab: true,
            ..RossiPluginOptions::default()
        };

        let (outcome, events) = handle_entry(
            &Location::from_path(branch.clone()),
            &OpenEntryKind::Default {
                force_enter: false,
                single_click: false,
            },
            &PaneListingContext::default(),
            opts,
        );
        assert_eq!(
            outcome,
            OpenEntryOutcome::OpenInNewTab(Location::from_path(branch.clone()))
        );
        assert!(events.is_empty());

        let (outcome, _) = handle_entry(
            &Location::from_path(branch.clone()),
            &OpenEntryKind::Custom(CMD_FORCE_ENTER_DIR.into()),
            &PaneListingContext::default(),
            opts,
        );
        assert_eq!(
            outcome,
            OpenEntryOutcome::OpenInNewTab(Location::from_path(branch))
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn archive_video_opens_in_reader_and_filesystem_video_carries_navigation_json() {
        let root = make_temp_dir("video");
        let vid = root.join("clip.nov");
        let zip = root.join("pack.cbz");
        fs::write(&vid, b"mp4").unwrap();
        fs::write(&zip, b"zip").unwrap();

        let listing = PaneListingContext {
            directory: Some(root.clone()),
            entries: vec![zip.clone(), vid.clone()],
            show_hidden: false,
        };
        let (outcome, events) = handle_entry(
            &Location::from_path(vid.clone()),
            &OpenEntryKind::Default {
                force_enter: false,
                single_click: false,
            },
            &listing,
            RossiPluginOptions::default(),
        );
        assert_eq!(outcome, OpenEntryOutcome::Consumed);
        assert_eq!(events.len(), 1);
        let payload = events[0].to_json();
        assert_eq!(payload["type"], "open");
        assert_eq!(payload["source"], vid.to_string_lossy().as_ref());
        assert!(payload["bookNavigationJson"].as_str().unwrap().contains("clip.nov"));

        let arch_vid = location_for_archive(&zip, "bonus/intro.mp4");
        let (outcome, events) = handle_entry(
            &arch_vid,
            &OpenEntryKind::Default {
                force_enter: false,
                single_click: false,
            },
            &PaneListingContext::default(),
            RossiPluginOptions::default(),
        );
        assert_eq!(outcome, OpenEntryOutcome::Consumed);
        let payload = events[0].to_json();
        assert_eq!(payload["source"], zip.to_string_lossy().as_ref());
        assert_eq!(payload["initialPageName"], "bonus/intro.mp4");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn double_clicking_media_folder_enters_dir_instead_of_penetrating() {
        let root = make_temp_dir("dir_enter");
        let manga = root.join("Manga");
        fs::create_dir_all(&manga).unwrap();
        fs::write(manga.join("001.jpg"), b"img").unwrap();
        fs::write(manga.join("002.jpg"), b"img").unwrap();

        let (outcome, events) = handle_entry(
            &Location::from_path(manga.clone()),
            &OpenEntryKind::Default {
                force_enter: false,
                single_click: false,
            },
            &PaneListingContext::default(),
            RossiPluginOptions {
                penetration_enabled: true,
                ..RossiPluginOptions::default()
            },
        );
        assert_eq!(outcome, OpenEntryOutcome::PassThrough);
        assert!(events.is_empty());

        let (outcome, events) = handle_entry(
            &Location::from_path(manga.clone()),
            &OpenEntryKind::Default {
                force_enter: false,
                single_click: false,
            },
            &PaneListingContext::default(),
            RossiPluginOptions {
                penetration_enabled: true,
                open_folder_in_new_tab: true,
                ..RossiPluginOptions::default()
            },
        );
        assert_eq!(
            outcome,
            OpenEntryOutcome::OpenInNewTab(Location::from_path(manga))
        );
        assert!(events.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_clicking_media_folder_penetrates_and_alt_click_enters_dir() {
        let root = make_temp_dir("single_click_dir");
        let manga = root.join("Manga");
        fs::create_dir_all(&manga).unwrap();
        fs::write(manga.join("001.jpg"), b"img").unwrap();
        fs::write(manga.join("002.jpg"), b"img").unwrap();

        let (outcome, events) = handle_entry(
            &Location::from_path(manga.clone()),
            &OpenEntryKind::Default {
                force_enter: false,
                single_click: true,
            },
            &PaneListingContext::default(),
            RossiPluginOptions {
                penetration_enabled: true,
                single_click: true,
                ..RossiPluginOptions::default()
            },
        );
        assert_eq!(outcome, OpenEntryOutcome::Consumed);
        assert_eq!(events.len(), 1);
        let payload = events[0].to_json();
        assert_eq!(payload["type"], "open");
        assert_eq!(payload["source"], manga.to_string_lossy().as_ref());

        let (outcome, events) = handle_entry(
            &Location::from_path(manga.clone()),
            &OpenEntryKind::Default {
                force_enter: true,
                single_click: true,
            },
            &PaneListingContext::default(),
            RossiPluginOptions {
                penetration_enabled: true,
                single_click: true,
                ..RossiPluginOptions::default()
            },
        );
        assert_eq!(outcome, OpenEntryOutcome::PassThrough);
        assert!(events.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mode_toggle_commands_update_menus_and_emit_option_changed_events() {
        let root = make_temp_dir("modes");
        let app = SkwirApp::new(AppConfig::ephemeral(&root)).unwrap();
        let modes = RossiModeController::new();
        register(&app, &modes);

        let received = Arc::new(Mutex::new(Vec::<JsonValue>::new()));
        let sink_log = Arc::clone(&received);
        modes.attach_sink(
            1,
            Arc::new(move |payload| {
                sink_log.lock().unwrap().push(payload.clone());
            }),
        );

        let view_items = || -> Vec<MenuItem> {
            app.registry
                .menus
                .all()
                .into_iter()
                .filter(|item| item.menu == "view_options")
                .collect()
        };
        assert_eq!(view_items().len(), 5);
        assert_eq!(
            view_items()
                .iter()
                .find(|i| &*i.command.name == CMD_TOGGLE_PENETRATION)
                .unwrap()
                .checked,
            Some(Check::On)
        );

        app.dispatch(&Invocation::new(CMD_TOGGLE_PENETRATION))
            .unwrap();
        app.dispatch(&Invocation::new(CMD_TOGGLE_NEW_TAB)).unwrap();
        app.dispatch(&Invocation::new(CMD_TOGGLE_ARCHIVE_MODE))
            .unwrap();
        app.dispatch(&Invocation::new(CMD_TOGGLE_SINGLE_CLICK))
            .unwrap();
        app.dispatch(&Invocation::new(CMD_TOGGLE_MATCHED_PAGES_ONLY))
            .unwrap();

        let opts = modes.get();
        assert!(!opts.penetration_enabled);
        assert!(opts.open_folder_in_new_tab);
        assert_eq!(opts.archive_action, ArchiveAction::BrowseVirtual);
        assert!(opts.single_click);
        assert!(opts.matched_pages_only);
        assert_eq!(app.settings.get::<bool>(MATCHED_ONLY_KEY), Some(true));
        assert_eq!(
            app.settings.get::<bool>(skwir_ui::settings::SINGLE_CLICK_KEY),
            Some(true)
        );

        let items = view_items();
        assert_eq!(
            items
                .iter()
                .find(|i| &*i.command.name == CMD_TOGGLE_PENETRATION)
                .unwrap()
                .checked,
            Some(Check::Off)
        );
        assert_eq!(
            items
                .iter()
                .find(|i| &*i.command.name == CMD_TOGGLE_NEW_TAB)
                .unwrap()
                .checked,
            Some(Check::On)
        );
        assert_eq!(
            items
                .iter()
                .find(|i| &*i.command.name == CMD_TOGGLE_ARCHIVE_MODE)
                .unwrap()
                .checked,
            Some(Check::On)
        );

        let events = received.lock().unwrap();
        assert_eq!(events.len(), 5);
        assert_eq!(events[4]["type"], "optionChanged");
        assert_eq!(events[4]["penetrationEnabled"], false);
        assert_eq!(events[4]["openFolderInNewTab"], true);
        assert_eq!(events[4]["archiveAction"], "browse_virtual");
        assert_eq!(events[4]["singleClick"], true);
        assert_eq!(events[4]["matchedPagesOnly"], true);

        let _ = fs::remove_dir_all(&root);
    }
}
