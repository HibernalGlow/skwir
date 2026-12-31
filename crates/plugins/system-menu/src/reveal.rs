//! Cross-platform "Reveal in Finder / File Manager" and "Open in Finder / File Manager".

use std::path::{Path, PathBuf};
use std::process::Stdio;

use skwir_core::app::{App, NotifyLevel};
use skwir_core::command::{Invocation, Outcome};
use skwir_core::fs::reach;
use skwir_core::op::EntryArg;
use skwir_core::scheduler::{Priority, on_window_thread};
use skwir_core::words;
use skwir_core::words::Words;
use skwir_core::workspace::PaneId;

/// Context menu label for revealing selected items in the OS file manager.
pub fn reveal_label() -> Words {
    if cfg!(target_os = "macos") {
        words!(system_menu_reveal_macos = "Reveal in Finder")
    } else if cfg!(windows) {
        words!(system_menu_reveal_windows = "Show in File Explorer")
    } else {
        words!(system_menu_reveal_other = "Show in File Manager")
    }
}

/// Context menu label for opening the current folder in the OS file manager.
pub fn open_here_label() -> Words {
    if cfg!(target_os = "macos") {
        words!(system_menu_open_here_macos = "Open in Finder")
    } else if cfg!(windows) {
        words!(system_menu_open_here_windows = "Open in File Explorer")
    } else {
        words!(system_menu_open_here_other = "Open in File Manager")
    }
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct RevealArgs {
    /// Pane whose selection is revealed; defaults to the active pane.
    #[serde(default)]
    pub pane: Option<PaneId>,
    /// Explicit absolute paths to reveal instead of the pane's selection.
    #[serde(default)]
    pub entries: Vec<EntryArg>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct OpenHereArgs {
    /// Pane whose current folder is opened; defaults to the active pane.
    #[serde(default)]
    pub pane: Option<PaneId>,
    /// Optional explicit directory path to open.
    #[serde(default)]
    pub path: Option<skwir_core::os_path::PathArg>,
}

/// Resolve selected paths from `args` or the active pane.
pub fn resolve_selected_paths(args: &RevealArgs, app: &App) -> anyhow::Result<Vec<PathBuf>> {
    if !args.entries.is_empty() {
        let mut out = Vec::with_capacity(args.entries.len());
        for entry in &args.entries {
            let p = match entry {
                EntryArg::Path(p) | EntryArg::Named { path: p, .. } => p.as_ref(),
            };
            out.push(skwir_core::os_path::absolute(p)?.to_path_buf());
        }
        return Ok(out);
    }
    let pane = app.pane_or_active(args.pane);
    let ws = app.workspace.read();
    let p = ws
        .pane(pane)
        .ok_or_else(|| anyhow::anyhow!("找不到目标面板"))?;
    let paths: Vec<PathBuf> = p.selection.iter().filter_map(|id| p.path_of(id)).collect();
    if !paths.is_empty() {
        return Ok(paths);
    }
    drop(ws);
    // Fallback to current folder if nothing is selected.
    app.works_in(pane)
        .or_else(|_| app.work_dir(pane))
        .map(|dir| vec![dir])
}

/// Resolve the current folder path from `args` or the active pane.
pub fn resolve_here_dir(args: &OpenHereArgs, app: &App) -> anyhow::Result<PathBuf> {
    if let Some(path) = &args.path {
        return Ok(skwir_core::os_path::absolute(path)?.to_path_buf());
    }
    let pane = app.pane_or_active(args.pane);
    app.works_in(pane).or_else(|_| app.work_dir(pane))
}

/// Dispatch `system_menu.reveal`: reveal selected items in OS file manager.
pub fn run_reveal(args: &RevealArgs, app: &App) -> anyhow::Result<Outcome> {
    let paths = resolve_selected_paths(args, app)?;
    anyhow::ensure!(!paths.is_empty(), "没有可显示的文件或文件夹");
    let first = paths[0].clone();
    if on_window_thread() {
        let weak = app.weak();
        app.scheduler.spawn_reading(
            reach::Reads::path(&first),
            Priority::Visible,
            "system_menu.reveal",
            app.lifetime().child(),
            move || {
                if let Err(err) = reveal_in_os_file_manager(&paths)
                    && let Some(app) = weak.upgrade()
                {
                    app.notify(NotifyLevel::Error, Words::of_error(err));
                }
            },
        );
    } else {
        reveal_in_os_file_manager(&paths)?;
    }
    Ok(Outcome::Done)
}

/// Dispatch `system_menu.open_here`: open current folder in OS file manager.
pub fn run_open_here(args: &OpenHereArgs, app: &App) -> anyhow::Result<Outcome> {
    let dir = resolve_here_dir(args, app)?;
    if on_window_thread() {
        let weak = app.weak();
        app.scheduler.spawn_reading(
            reach::Reads::path(&dir),
            Priority::Visible,
            "system_menu.open_here",
            app.lifetime().child(),
            move || {
                if let Err(err) = open_folder_in_os_file_manager(&dir)
                    && let Some(app) = weak.upgrade()
                {
                    app.notify(NotifyLevel::Error, Words::of_error(err));
                }
            },
        );
    } else {
        open_folder_in_os_file_manager(&dir)?;
    }
    Ok(Outcome::Done)
}

/// Reveal `paths` in the system file manager (selecting them when supported).
pub fn reveal_in_os_file_manager(paths: &[PathBuf]) -> anyhow::Result<()> {
    anyhow::ensure!(!paths.is_empty(), "没有可显示的路径");

    #[cfg(target_os = "macos")]
    {
        let mut cmd = skwir_platform::process::command("/usr/bin/open");
        cmd.arg("-R").arg("--");
        for path in paths {
            cmd.arg(path);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = cmd.status()?;
        anyhow::ensure!(status.success(), "Finder 打开失败 (exit {status})");
        Ok(())
    }

    #[cfg(windows)]
    {
        for path in paths.iter().take(16) {
            let mut arg = std::ffi::OsString::from("/select,");
            arg.push(path.as_os_str());
            let mut cmd = skwir_platform::process::command("explorer.exe");
            cmd.arg(arg)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.spawn()?;
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        if reveal_via_freedesktop_dbus(paths).is_ok() {
            return Ok(());
        }
        let parent = paths[0].parent().unwrap_or(paths[0].as_path());
        open_folder_in_os_file_manager(parent)
    }
}

/// Open `dir` in the system file manager.
pub fn open_folder_in_os_file_manager(dir: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // Explicitly target Finder (`-a Finder`) so we never loop back into
        // Skwir if Skwir is registered as the default folder handler.
        let mut cmd = skwir_platform::process::command("/usr/bin/open");
        cmd.arg("-a")
            .arg("Finder")
            .arg("--")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = cmd.status()?;
        anyhow::ensure!(status.success(), "在 Finder 中打开目录失败 (exit {status})");
        Ok(())
    }

    #[cfg(windows)]
    {
        let mut cmd = skwir_platform::process::command("explorer.exe");
        cmd.arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let mut cmd = skwir_platform::process::command("xdg-open");
        cmd.arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()?;
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn reveal_via_freedesktop_dbus(paths: &[PathBuf]) -> anyhow::Result<()> {
    let uris: Vec<String> = paths
        .iter()
        .map(|p| format!("'file://{}'", percent_encode_path(p)))
        .collect();
    let array_arg = format!("[{}]", uris.join(", "));
    let mut cmd = skwir_platform::process::command("gdbus");
    cmd.args([
        "call",
        "--session",
        "--dest",
        "org.freedesktop.FileManager1",
        "--object-path",
        "/org/freedesktop/FileManager1",
        "--method",
        "org.freedesktop.FileManager1.ShowItems",
        &array_arg,
        "",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let status = cmd.status()?;
    anyhow::ensure!(status.success(), "FileManager1.ShowItems failed");
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn percent_encode_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// Build the static context menu items for reveal / open-here.
pub fn static_menu_items() -> Vec<skwir_core::registry::MenuItem> {
    use skwir_core::registry::MenuItem;
    vec![
        MenuItem::new(
            "context",
            reveal_label(),
            "folder",
            3,
            Invocation::new("system_menu.reveal"),
        )
        .when("selection !place"),
        MenuItem::new(
            "context",
            open_here_label(),
            "folder",
            3,
            Invocation::new("system_menu.open_here"),
        )
        .when("empty folder"),
    ]
}
