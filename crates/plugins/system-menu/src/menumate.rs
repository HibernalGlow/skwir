//! MenuMate (macOS Finder extension) data-directory discovery, tolerant schema
//! parsing, filtering, and action execution.
//!
//! MenuMate stores user configuration, top-level presets/actions, and installed
//! extension packs under `~/Library/Application Support/MenuMate` (or the
//! directory specified by `MENUMATE_DATA_DIR`). Because macOS restricts
//! `com.apple.FinderSync` hosting to Finder.app, this module reads MenuMate's
//! on-disk configuration directly and surfaces matching enabled actions inside
//! Skwir's context menu.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;

use serde_json::Value;

/// Context of the right-click target used to filter MenuMate actions.
#[derive(Clone, Debug, Default)]
pub struct SelectionContext {
    /// Selected file/folder paths (populated when executing an action; may be
    /// empty during lightweight menu building where `count` tracks selection size).
    pub paths: Vec<PathBuf>,
    /// Number of selected items (0 for folder background clicks).
    pub count: usize,
    /// Current folder path (for background clicks or working directory).
    pub dir: Option<PathBuf>,
    /// Whether any selected item is a regular file.
    pub has_file: bool,
    /// Whether any selected item is a directory.
    pub has_dir: bool,
    /// Lowercase file extensions (without leading dot) of selected files.
    pub extensions: Vec<String>,
}

impl SelectionContext {
    pub fn selection_count(&self) -> usize {
        self.count.max(self.paths.len())
    }

    pub fn is_background(&self) -> bool {
        self.selection_count() == 0
    }

    pub fn has_image(&self) -> bool {
        const IMAGE_EXTS: &[&str] = &[
            "png", "jpg", "jpeg", "webp", "avif", "heic", "heif", "gif", "bmp", "tif", "tiff",
            "svg", "jxl", "ico",
        ];
        self.extensions
            .iter()
            .any(|ext| IMAGE_EXTS.contains(&ext.as_str()))
    }
}

/// How a MenuMate action is executed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionExec {
    /// Inline shell script (executed via `/bin/zsh -lc`).
    InlineScript { script: String, shell: String },
    /// Script file on disk (executed directly or via interpreter).
    ScriptFile { path: PathBuf, shell: Option<String> },
    /// Built-in MenuMate preset action mapped to Skwir / macOS native behavior.
    Builtin(BuiltinKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinKind {
    CopyPath,
    Cut,
    GoParent,
    NewFile,
    OpenTerminal,
}

/// Where a MenuMate action should appear in the context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Directly at the top level of the context menu (MenuMate "顶层").
    TopLevel,
    /// Grouped under a submenu named after its pack or group.
    Submenu { id: String, title: String },
}

/// Target filter for when an action applies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TargetFilter {
    /// Allowed target kinds: `"file"`, `"folder"`, `"image"`, `"background"`, `"any"`.
    /// Empty means any selection (non-background).
    pub kinds: Vec<String>,
    /// Allowed lowercase extensions (without leading dot). Empty means all.
    pub extensions: Vec<String>,
    /// Maximum selection count (`Some(1)` for single-item only).
    pub max_count: Option<usize>,
}

impl TargetFilter {
    pub fn matches(&self, ctx: &SelectionContext) -> bool {
        if let Some(max) = self.max_count
            && ctx.selection_count() > max
        {
            return false;
        }
        if !self.extensions.is_empty() {
            if ctx.is_background() || ctx.extensions.is_empty() {
                return false;
            }
            if !ctx
                .extensions
                .iter()
                .all(|ext| self.extensions.iter().any(|allowed| allowed == ext))
            {
                return false;
            }
        }
        if self.kinds.is_empty() {
            return !ctx.is_background();
        }
        for kind in &self.kinds {
            match kind.as_str() {
                "any" | "all" | "*" => return true,
                "background" | "empty" | "blank" | "canvas" | "folder_background" => {
                    if ctx.is_background() {
                        return true;
                    }
                }
                "file" | "files" => {
                    if ctx.has_file && !ctx.is_background() {
                        return true;
                    }
                }
                "folder" | "folders" | "directory" | "directories" | "dir" => {
                    if ctx.has_dir && !ctx.is_background() {
                        return true;
                    }
                }
                "image" | "images" | "photo" | "photos" => {
                    if ctx.has_image() {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
}

/// A parsed, enabled MenuMate action ready to surface in Skwir's context menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuMateAction {
    pub id: String,
    pub title: String,
    pub icon: String,
    pub placement: Placement,
    pub filter: TargetFilter,
    pub exec: ActionExec,
    pub order: usize,
}

/// Snapshot of MenuMate's on-disk actions plus a coarse mtime stamp.
#[derive(Clone, Debug, Default)]
pub struct MenuMateCatalog {
    pub root: Option<PathBuf>,
    pub stamp: u64,
    pub actions: Vec<MenuMateAction>,
}

/// Default MenuMate application support directory on macOS.
pub fn default_data_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = std::env::var("MENUMATE_DATA_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    std::env::home_dir().map(|home| home.join("Library/Application Support/MenuMate"))
}

/// Compute a lightweight modification stamp across MenuMate's data directory.
pub fn directory_stamp(root: &Path) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |value: u64| {
        hash ^= value;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    let mut visit = |path: &Path| {
        if let Ok(meta) = std::fs::metadata(path) {
            mix(meta.len());
            if let Ok(mtime) = meta.modified()
                && let Ok(dur) = mtime.duration_since(SystemTime::UNIX_EPOCH)
            {
                mix(dur.as_secs());
                mix(u64::from(dur.subsec_nanos()));
            }
        }
    };
    visit(root);
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            visit(&child);
            if child.is_dir()
                && let Ok(sub) = std::fs::read_dir(&child)
            {
                let mut sub_paths: Vec<PathBuf> = sub.flatten().map(|e| e.path()).collect();
                sub_paths.sort();
                for sub_path in sub_paths {
                    visit(&sub_path);
                    if sub_path.is_dir() {
                        visit(&sub_path.join("manifest.json"));
                        visit(&sub_path.join("actions"));
                    }
                }
            }
        }
    }
    hash
}

/// Load all enabled actions from a MenuMate data directory.
pub fn load_from_dir(root: &Path) -> MenuMateCatalog {
    if !root.is_dir() {
        return MenuMateCatalog {
            root: Some(root.to_path_buf()),
            stamp: 0,
            actions: Vec::new(),
        };
    }
    let stamp = directory_stamp(root);
    let mut actions = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    // 1. Parse top-level JSON configuration files (actions.json, config.json,
    //    settings.json, state.json, menu.json, presets.json).
    const TOP_FILES: &[&str] = &[
        "actions.json",
        "config.json",
        "settings.json",
        "state.json",
        "menu.json",
        "presets.json",
    ];
    for name in TOP_FILES {
        let path = root.join(name);
        if path.is_file()
            && let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(json) = serde_json::from_str::<Value>(&raw)
        {
            parse_config_value(&json, root, None, &mut actions, &mut seen_ids);
        }
    }

    // 2. Scan installed packs under `packs/`, `extensions/`, `plugins/`.
    for container_name in ["packs", "extensions", "plugins"] {
        let container = root.join(container_name);
        if !container.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&container) else {
            continue;
        };
        let mut pack_dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        pack_dirs.sort();
        for pack_dir in pack_dirs {
            load_pack(&pack_dir, &mut actions, &mut seen_ids);
        }
    }

    // 3. Scan standalone user scripts under `actions/` or `scripts/`.
    for scripts_dir_name in ["actions", "scripts"] {
        let scripts_dir = root.join(scripts_dir_name);
        if scripts_dir.is_dir() {
            load_loose_actions_dir(&scripts_dir, None, &mut actions, &mut seen_ids);
        }
    }

    MenuMateCatalog {
        root: Some(root.to_path_buf()),
        stamp,
        actions,
    }
}

fn load_pack(
    pack_dir: &Path,
    out: &mut Vec<MenuMateAction>,
    seen_ids: &mut HashSet<String>,
) {
    let default_pack_name = pack_dir
        .file_name()
        .map_or_else(|| "MenuMate".to_owned(), |n| n.to_string_lossy().into_owned());
    let manifest_path = pack_dir.join("manifest.json");
    let mut pack_title = default_pack_name.clone();
    let mut pack_id = default_pack_name;

    if manifest_path.is_file()
        && let Ok(raw) = std::fs::read_to_string(&manifest_path)
        && let Ok(json) = serde_json::from_str::<Value>(&raw)
    {
        if json.get("enabled").and_then(Value::as_bool) == Some(false) {
            return;
        }
        if let Some(id) = json.get("id").and_then(Value::as_str)
            && !id.trim().is_empty()
        {
            pack_id = id.trim().to_owned();
        }
        if let Some(name) = first_str(&json, &["title", "name", "displayName"]) {
            pack_title = name.to_owned();
        }
        let pack_ctx = Some((pack_id.clone(), pack_title.clone()));
        parse_config_value(&json, pack_dir, pack_ctx.as_ref(), out, seen_ids);
    }

    let actions_dir = pack_dir.join("actions");
    if actions_dir.is_dir() {
        let pack_ctx = Some((pack_id, pack_title));
        load_loose_actions_dir(&actions_dir, pack_ctx.as_ref(), out, seen_ids);
    }
}

fn load_loose_actions_dir(
    dir: &Path,
    pack: Option<&(String, String)>,
    out: &mut Vec<MenuMateAction>,
    seen_ids: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    for path in files {
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "json" {
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(json) = serde_json::from_str::<Value>(&raw)
            {
                if json.is_object() && first_str(&json, &["title", "name", "label"]).is_some() {
                    if let Some(action) = parse_single_action(&json, dir, pack, out.len())
                        && seen_ids.insert(action.id.clone())
                    {
                        out.push(action);
                    }
                } else {
                    parse_config_value(&json, dir, pack, out, seen_ids);
                }
            }
        } else if matches!(ext.as_str(), "sh" | "zsh" | "bash" | "py") {
            let stem = path
                .file_stem()
                .map_or_else(|| "Action".to_owned(), |s| s.to_string_lossy().into_owned());
            let id = match pack {
                Some((pid, _)) => format!("pack:{pid}:{stem}"),
                None => format!("script:{stem}"),
            };
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let placement = match pack {
                Some((pid, ptitle)) => Placement::Submenu {
                    id: format!("menumate.pack.{pid}"),
                    title: ptitle.clone(),
                },
                None => Placement::Submenu {
                    id: "menumate.root".to_owned(),
                    title: "MenuMate".to_owned(),
                },
            };
            let shell = match ext.as_str() {
                "py" => Some("/usr/bin/python3".to_owned()),
                "bash" => Some("/bin/bash".to_owned()),
                _ => Some("/bin/zsh".to_owned()),
            };
            out.push(MenuMateAction {
                id,
                title: stem,
                icon: "command".to_owned(),
                placement,
                filter: TargetFilter::default(),
                exec: ActionExec::ScriptFile { path, shell },
                order: out.len(),
            });
        }
    }
}

fn parse_config_value(
    json: &Value,
    base_dir: &Path,
    pack: Option<&(String, String)>,
    out: &mut Vec<MenuMateAction>,
    seen_ids: &mut HashSet<String>,
) {
    if let Some(arr) = json.as_array() {
        for item in arr {
            if let Some(action) = parse_single_action(item, base_dir, pack, out.len())
                && seen_ids.insert(action.id.clone())
            {
                out.push(action);
            }
        }
        return;
    }
    let Some(obj) = json.as_object() else {
        return;
    };
    for key in [
        "topLevel",
        "top_level",
        "actions",
        "items",
        "presets",
        "commands",
        "menuItems",
    ] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            let force_top = matches!(key, "topLevel" | "top_level");
            for item in arr {
                if let Some(mut action) = parse_single_action(item, base_dir, pack, out.len()) {
                    if force_top {
                        action.placement = Placement::TopLevel;
                    }
                    if seen_ids.insert(action.id.clone()) {
                        out.push(action);
                    }
                }
            }
        }
    }
}

fn parse_single_action(
    val: &Value,
    base_dir: &Path,
    pack: Option<&(String, String)>,
    order: usize,
) -> Option<MenuMateAction> {
    let obj = val.as_object()?;
    if obj.get("enabled").and_then(Value::as_bool) == Some(false)
        || obj.get("isEnabled").and_then(Value::as_bool) == Some(false)
        || obj.get("disabled").and_then(Value::as_bool) == Some(true)
        || obj.get("hidden").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }

    let title = first_str(val, &["title", "name", "label", "displayName"])?
        .trim()
        .to_owned();
    if title.is_empty() {
        return None;
    }
    let raw_id = first_str(val, &["id", "identifier", "key"])
        .map(str::to_owned)
        .unwrap_or_else(|| format!("mm-{order}-{title}"));
    let id = match pack {
        Some((pid, _)) => format!("{pid}:{raw_id}"),
        None => raw_id.clone(),
    };

    let exec = parse_exec(val, base_dir, &raw_id, &title)?;
    let filter = parse_filter(val);
    let placement = parse_placement(val, pack);
    let icon = pick_icon(&exec, &title);

    Some(MenuMateAction {
        id,
        title,
        icon,
        placement,
        filter,
        exec,
        order,
    })
}

fn parse_exec(val: &Value, base_dir: &Path, raw_id: &str, title: &str) -> Option<ActionExec> {
    let shell = first_str(val, &["shell", "interpreter"]).map(str::to_owned);
    if let Some(script_path) = first_str(val, &["scriptPath", "script_path", "file", "entry"]) {
        let p = Path::new(script_path);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        };
        return Some(ActionExec::ScriptFile {
            path: resolved,
            shell,
        });
    }
    if let Some(script) = first_str(val, &["script", "command", "cmd", "run"]) {
        let trimmed = script.trim();
        if !trimmed.is_empty() {
            return Some(ActionExec::InlineScript {
                script: trimmed.to_owned(),
                shell: shell.unwrap_or_else(|| "/bin/zsh".to_owned()),
            });
        }
    }
    // Check known MenuMate built-in presets (e.g., 复制路径, 剪切, 前往上一层级目录).
    detect_builtin(raw_id, title).map(ActionExec::Builtin)
}

fn detect_builtin(id: &str, title: &str) -> Option<BuiltinKind> {
    let low_id = id.to_ascii_lowercase();
    let low_title = title.to_ascii_lowercase();
    if low_id.contains("copy_path")
        || low_id.contains("copypath")
        || low_title.contains("copy path")
        || title.contains("复制路径")
        || title.contains("拷贝路径")
    {
        return Some(BuiltinKind::CopyPath);
    }
    if low_id == "cut"
        || low_id.ends_with(".cut")
        || low_id.ends_with("_cut")
        || low_title == "cut"
        || title == "剪切"
    {
        return Some(BuiltinKind::Cut);
    }
    if low_id.contains("parent")
        || low_id.contains("enclosing")
        || low_title.contains("enclosing folder")
        || low_title.contains("parent")
        || title.contains("上一层级")
        || title.contains("上级目录")
    {
        return Some(BuiltinKind::GoParent);
    }
    if low_id.contains("new_file")
        || low_id.contains("newfile")
        || low_title.contains("new file")
        || title.contains("新建文件")
    {
        return Some(BuiltinKind::NewFile);
    }
    if low_id.contains("terminal") || title.contains("终端") {
        return Some(BuiltinKind::OpenTerminal);
    }
    None
}

fn parse_filter(val: &Value) -> TargetFilter {
    let mut filter = TargetFilter::default();
    for key in ["targets", "targetTypes", "target_types", "context", "when", "scope"] {
        if let Some(v) = val.get(key) {
            if let Some(s) = v.as_str() {
                for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
                    let p = part.trim().to_ascii_lowercase();
                    if !p.is_empty() {
                        filter.kinds.push(p);
                    }
                }
            } else if let Some(arr) = v.as_array() {
                for elem in arr {
                    if let Some(s) = elem.as_str() {
                        let p = s.trim().to_ascii_lowercase();
                        if !p.is_empty() {
                            filter.kinds.push(p);
                        }
                    }
                }
            }
        }
    }
    for key in ["extensions", "fileExtensions", "file_extensions", "exts"] {
        if let Some(arr) = val.get(key).and_then(Value::as_array) {
            for elem in arr {
                if let Some(s) = elem.as_str() {
                    let clean = s.trim().trim_start_matches('.').to_ascii_lowercase();
                    if !clean.is_empty() {
                        filter.extensions.push(clean);
                    }
                }
            }
        }
    }
    if val.get("singleOnly").and_then(Value::as_bool) == Some(true)
        || val.get("single").and_then(Value::as_bool) == Some(true)
    {
        filter.max_count = Some(1);
    }
    filter
}

fn parse_placement(val: &Value, pack: Option<&(String, String)>) -> Placement {
    if val.get("topLevel").and_then(Value::as_bool) == Some(true)
        || val.get("top_level").and_then(Value::as_bool) == Some(true)
        || val.get("pinned").and_then(Value::as_bool) == Some(true)
        || matches!(
            first_str(val, &["placement", "section", "location"])
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("top" | "toplevel" | "top_level" | "root")
        )
    {
        return Placement::TopLevel;
    }
    if let Some(group) = first_str(val, &["submenu", "group", "pack"])
        && !group.trim().is_empty()
    {
        let title = group.trim().to_owned();
        return Placement::Submenu {
            id: format!("menumate.group.{}", title.to_ascii_lowercase()),
            title,
        };
    }
    if let Some((pid, ptitle)) = pack {
        return Placement::Submenu {
            id: format!("menumate.pack.{pid}"),
            title: ptitle.clone(),
        };
    }
    // Top-level config entries without explicit submenu default to MenuMate submenu
    // unless they are built-in presets (which MenuMate pins to top level by default).
    if val.get("preset").and_then(Value::as_bool) == Some(true)
        || val.get("isPreset").and_then(Value::as_bool) == Some(true)
    {
        return Placement::TopLevel;
    }
    Placement::Submenu {
        id: "menumate.root".to_owned(),
        title: "MenuMate".to_owned(),
    }
}

fn pick_icon(exec: &ActionExec, title: &str) -> String {
    match exec {
        ActionExec::Builtin(BuiltinKind::CopyPath) => "copy".to_owned(),
        ActionExec::Builtin(BuiltinKind::Cut) => "cut".to_owned(),
        ActionExec::Builtin(BuiltinKind::GoParent) => "up".to_owned(),
        ActionExec::Builtin(BuiltinKind::NewFile) => "file".to_owned(),
        ActionExec::Builtin(BuiltinKind::OpenTerminal) => "terminal".to_owned(),
        _ => {
            if title.contains("复制") || title.to_ascii_lowercase().contains("copy") {
                "copy".to_owned()
            } else if title.contains("打开") || title.to_ascii_lowercase().contains("open") {
                "open".to_owned()
            } else {
                "command".to_owned()
            }
        }
    }
}

fn first_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let obj = val.as_object()?;
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return Some(s);
        }
    }
    None
}

/// Execute a script-backed MenuMate action with standard environment variables
/// and positional path arguments.
pub fn execute_script_action(
    exec: &ActionExec,
    paths: &[PathBuf],
    dir: Option<&Path>,
) -> anyhow::Result<()> {
    let cwd = dir
        .map(Path::to_path_buf)
        .or_else(|| {
            paths
                .first()
                .and_then(|p| if p.is_dir() { Some(p.clone()) } else { p.parent().map(Path::to_path_buf) })
        })
        .or_else(std::env::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"));

    let joined_paths = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let first_path = paths
        .first()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut cmd = match exec {
        ActionExec::InlineScript { script, shell } => {
            let mut c = skwir_platform::process::command(shell);
            c.arg("-lc").arg(script).arg("menumate");
            for p in paths {
                c.arg(p);
            }
            c
        }
        ActionExec::ScriptFile { path, shell } => {
            let mut c = if let Some(interp) = shell {
                let mut c = skwir_platform::process::command(interp);
                c.arg(path);
                c
            } else {
                skwir_platform::process::command(path)
            };
            for p in paths {
                c.arg(p);
            }
            c
        }
        ActionExec::Builtin(_) => {
            anyhow::bail!("内置预设动作应由插件命令分发执行");
        }
    };

    cmd.current_dir(&cwd)
        .env("MENUMATE_INPUT", &first_path)
        .env("MENUMATE_PATHS", &joined_paths)
        .env("MENUMATE_DIR", &cwd)
        .env("MENUMATE_TARGET_DIR", &cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            anyhow::bail!("MenuMate 动作执行失败 (exit {})", output.status);
        }
        anyhow::bail!("MenuMate 动作执行失败: {detail}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_top_level_presets_and_extension_packs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("actions.json"),
            r#"{
                "topLevel": [
                    { "id": "copy_path", "title": "复制路径", "enabled": true, "preset": true },
                    { "id": "cut", "title": "剪切", "enabled": true, "preset": true },
                    { "id": "go_parent", "title": "前往上一层级目录", "enabled": true, "preset": true, "targets": ["file", "folder", "background"] },
                    { "id": "disabled_item", "title": "已禁用项", "enabled": false, "script": "echo no" }
                ]
            }"#,
        )
        .unwrap();

        let pack_dir = root.join("packs/menumate-image-pack");
        std::fs::create_dir_all(pack_dir.join("actions")).unwrap();
        std::fs::write(
            pack_dir.join("manifest.json"),
            r#"{
                "id": "menumate-image-pack",
                "title": "menumate-image-pack",
                "enabled": true,
                "actions": [
                    {
                        "id": "to-webp",
                        "title": "转换为 WebP",
                        "enabled": true,
                        "targets": ["image"],
                        "extensions": ["png", "jpg"],
                        "script": "echo convert \"$@\""
                    }
                ]
            }"#,
        )
        .unwrap();

        let catalog = load_from_dir(root);
        assert_eq!(catalog.actions.len(), 4);
        assert_eq!(catalog.actions[0].title, "复制路径");
        assert_eq!(catalog.actions[0].placement, Placement::TopLevel);
        assert_eq!(
            catalog.actions[0].exec,
            ActionExec::Builtin(BuiltinKind::CopyPath)
        );
        assert_eq!(catalog.actions[3].title, "转换为 WebP");
        assert_eq!(
            catalog.actions[3].placement,
            Placement::Submenu {
                id: "menumate.pack.menumate-image-pack".to_owned(),
                title: "menumate-image-pack".to_owned(),
            }
        );

        let png_ctx = SelectionContext {
            paths: vec![PathBuf::from("/tmp/a.png")],
            count: 1,
            dir: Some(PathBuf::from("/tmp")),
            has_file: true,
            has_dir: false,
            extensions: vec!["png".to_owned()],
        };
        assert!(catalog.actions[3].filter.matches(&png_ctx));

        let zip_ctx = SelectionContext {
            paths: vec![PathBuf::from("/tmp/a.zip")],
            count: 1,
            dir: Some(PathBuf::from("/tmp")),
            has_file: true,
            has_dir: false,
            extensions: vec!["zip".to_owned()],
        };
        assert!(!catalog.actions[3].filter.matches(&zip_ctx));

        let bg_ctx = SelectionContext {
            paths: Vec::new(),
            count: 0,
            dir: Some(PathBuf::from("/tmp")),
            has_file: false,
            has_dir: false,
            extensions: Vec::new(),
        };
        assert!(!catalog.actions[0].filter.matches(&bg_ctx));
        assert!(catalog.actions[2].filter.matches(&bg_ctx));
    }
}
