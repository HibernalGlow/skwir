//! macOS Quick Actions (Automator Workflows in `*/Library/Services/*.workflow`)
//! and native AppKit Sharing Services / AirDrop (`NSSharingServicePicker`,
//! `NSSharingServiceNameSendViaAirDrop`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::menumate::SelectionContext;

/// A discovered macOS Automator Quick Action / Service workflow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickAction {
    pub id: String,
    pub title: String,
    pub workflow_path: PathBuf,
    /// UTIs from `NSSendFileTypes` (empty means accepts any file/folder).
    pub file_types: Vec<String>,
}

impl QuickAction {
    /// Whether this Quick Action applies to the current selection.
    pub fn matches(&self, ctx: &SelectionContext) -> bool {
        if ctx.is_background() {
            return false;
        }
        if self.file_types.is_empty() {
            return true;
        }
        for uti in &self.file_types {
            match uti.as_str() {
                "public.item" | "public.content" | "public.data" | "public.object" => {
                    return true;
                }
                "public.folder" | "public.directory" => {
                    if ctx.has_dir {
                        return true;
                    }
                }
                "public.image" | "public.jpeg" | "public.png" | "public.heic"
                | "org.webmproject.webp" | "public.tiff" => {
                    if ctx.has_image() {
                        return true;
                    }
                }
                "com.adobe.pdf" => {
                    if ctx.extensions.iter().any(|e| e == "pdf") {
                        return true;
                    }
                }
                "public.movie" | "public.video" | "public.mpeg-4" => {
                    if ctx
                        .extensions
                        .iter()
                        .any(|e| matches!(e.as_str(), "mp4" | "mov" | "mkv" | "webm" | "avi"))
                    {
                        return true;
                    }
                }
                "public.audio" | "public.mp3" => {
                    if ctx
                        .extensions
                        .iter()
                        .any(|e| matches!(e.as_str(), "mp3" | "m4a" | "wav" | "flac" | "ogg"))
                    {
                        return true;
                    }
                }
                "public.archive" | "public.zip-archive" => {
                    if ctx
                        .extensions
                        .iter()
                        .any(|e| matches!(e.as_str(), "zip" | "tar" | "gz" | "7z" | "rar" | "cbz"))
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
}

/// Snapshot of discovered macOS Quick Actions with a coarse modification stamp.
#[derive(Clone, Debug, Default)]
pub struct QuickActionCatalog {
    pub stamp: u64,
    pub actions: Vec<QuickAction>,
}

/// Standard macOS workflow service directories.
pub fn service_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::home_dir() {
        dirs.push(home.join("Library/Services"));
    }
    dirs.push(PathBuf::from("/Library/Services"));
    dirs.push(PathBuf::from("/System/Library/Services"));
    dirs
}

/// Coarse mtime stamp across service directories.
pub fn service_dirs_stamp(dirs: &[PathBuf]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        hash ^= v;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    for dir in dirs {
        if let Ok(meta) = std::fs::metadata(dir)
            && let Ok(mtime) = meta.modified()
            && let Ok(dur) = mtime.duration_since(SystemTime::UNIX_EPOCH)
        {
            mix(dur.as_secs());
            mix(u64::from(dur.subsec_nanos()));
        }
    }
    hash
}

/// Discover `.workflow` bundles across `dirs`.
#[cfg(target_os = "macos")]
pub fn scan_quick_actions(dirs: &[PathBuf]) -> QuickActionCatalog {
    let stamp = service_dirs_stamp(dirs);
    let mut actions = Vec::new();
    let mut seen_titles = HashSet::new();

    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("workflow"))
            })
            .collect();
        paths.sort();
        for workflow_path in paths {
            if let Some(action) = parse_workflow(&workflow_path)
                && seen_titles.insert(action.title.clone())
            {
                actions.push(action);
            }
        }
    }

    QuickActionCatalog { stamp, actions }
}

#[cfg(not(target_os = "macos"))]
pub fn scan_quick_actions(dirs: &[PathBuf]) -> QuickActionCatalog {
    QuickActionCatalog {
        stamp: service_dirs_stamp(dirs),
        actions: Vec::new(),
    }
}

#[cfg(target_os = "macos")]
fn parse_workflow(workflow_path: &Path) -> Option<QuickAction> {
    let fallback_title = workflow_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let info_plist = workflow_path.join("Contents/Info.plist");
    let mut title = fallback_title.clone();
    let mut file_types = Vec::new();
    let mut accepts_files = false;

    if let Ok(plist::Value::Dictionary(dict)) = plist::Value::from_file(&info_plist)
        && let Some(plist::Value::Array(services)) = dict.get("NSServices")
        && let Some(plist::Value::Dictionary(service)) = services.first()
    {
        if let Some(plist::Value::Dictionary(menu_item)) = service.get("NSMenuItem")
            && let Some(default_title) = menu_item.get("default").and_then(plist::Value::as_string)
            && !default_title.trim().is_empty()
        {
            title = default_title.trim().to_owned();
        }
        if let Some(plist::Value::Array(types)) = service.get("NSSendFileTypes") {
            accepts_files = true;
            for t in types {
                if let Some(s) = t.as_string() {
                    file_types.push(s.to_owned());
                }
            }
        }
        if service.get("NSSendTypes").is_some() && !accepts_files {
            // Text-only service with no file types: skip in file context menu.
            return None;
        }
    }

    if title.is_empty() {
        return None;
    }

    // Prefer localized Chinese title if the workflow ships a ServicesMenu.strings.
    if let Some(localized) = read_localized_service_title(workflow_path, &title) {
        title = localized;
    }

    let id = workflow_path.to_string_lossy().into_owned();
    Some(QuickAction {
        id,
        title,
        workflow_path: workflow_path.to_path_buf(),
        file_types,
    })
}

#[cfg(target_os = "macos")]
fn read_localized_service_title(workflow_path: &Path, key: &str) -> Option<String> {
    for lproj in ["zh_Hans.lproj", "zh-Hans.lproj", "zh_CN.lproj"] {
        let strings_path = workflow_path
            .join("Contents/Resources")
            .join(lproj)
            .join("ServicesMenu.strings");
        if strings_path.is_file()
            && let Ok(plist::Value::Dictionary(dict)) = plist::Value::from_file(&strings_path)
            && let Some(val) = dict.get(key).and_then(plist::Value::as_string)
            && !val.trim().is_empty()
        {
            return Some(val.trim().to_owned());
        }
    }
    None
}

/// Execute a macOS Automator `.workflow` on `paths`.
#[cfg(target_os = "macos")]
pub fn run_quick_action(workflow_path: &Path, paths: &[PathBuf]) -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::process::Stdio;

    anyhow::ensure!(!paths.is_empty(), "没有可传递给快速操作的文件");
    let mut cmd = skwir_platform::process::command("/usr/bin/automator");
    if paths.len() == 1 {
        cmd.arg("-i")
            .arg(&paths[0])
            .arg(workflow_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let output = cmd.output()?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("快速操作执行失败: {}", err.trim());
        }
    } else {
        cmd.arg("-i")
            .arg("-")
            .arg(workflow_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            for path in paths {
                writeln!(stdin, "{}", path.display())?;
            }
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("快速操作执行失败: {}", err.trim());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn run_quick_action(_workflow_path: &Path, _paths: &[PathBuf]) -> anyhow::Result<()> {
    anyhow::bail!("快速操作仅在 macOS 上可用")
}

/// Show macOS native `NSSharingServicePicker` anchored near the current mouse
/// location on the active window.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn show_share_picker(paths: Vec<PathBuf>) -> anyhow::Result<()> {
    use dispatch2::DispatchQueue;
    use objc2::AnyThread;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSApplication, NSEvent, NSSharingServicePicker};
    use objc2_foundation::{MainThreadMarker, NSArray, NSPoint, NSRect, NSRectEdge, NSSize, NSString, NSURL};

    anyhow::ensure!(!paths.is_empty(), "没有可共享的文件");
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let Some(window) = app.keyWindow().or_else(|| app.mainWindow()) else {
            tracing::warn!("system_menu: no active NSWindow for share picker");
            return;
        };
        let Some(content_view) = window.contentView() else {
            return;
        };
        let urls: Vec<Retained<AnyObject>> = paths
            .iter()
            .map(|p| {
                let s = NSString::from_str(&p.to_string_lossy());
                let url = NSURL::fileURLWithPath(&s);
                Retained::into_super(Retained::into_super(url))
            })
            .collect();
        let items = NSArray::from_retained_slice(&urls);
        // SAFETY: `items` is a valid NSArray of NSURL objects on the main thread.
        let picker = unsafe {
            NSSharingServicePicker::initWithItems(NSSharingServicePicker::alloc(), &items)
        };

        let screen_pt = NSEvent::mouseLocation();
        let window_pt = window.convertPointFromScreen(screen_pt);
        let view_pt = content_view.convertPoint_fromView(window_pt, None);
        let rect = NSRect::new(
            NSPoint::new(view_pt.x, view_pt.y),
            NSSize::new(1.0, 1.0),
        );
        picker.showRelativeToRect_ofView_preferredEdge(rect, &content_view, NSRectEdge::MinY);
    });
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn show_share_picker(_paths: Vec<PathBuf>) -> anyhow::Result<()> {
    anyhow::bail!("系统共享菜单仅在 macOS 上可用")
}

/// Directly invoke macOS AirDrop (`NSSharingServiceNameSendViaAirDrop`) for `paths`.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn send_via_airdrop(paths: Vec<PathBuf>) -> anyhow::Result<()> {
    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSSharingService, NSSharingServiceNameSendViaAirDrop};
    use objc2_foundation::{NSArray, NSString, NSURL};

    anyhow::ensure!(!paths.is_empty(), "没有可隔空传送的文件");
    DispatchQueue::main().exec_async(move || {
        // SAFETY: `NSSharingServiceNameSendViaAirDrop` is a static AppKit extern constant.
        let service_name = unsafe { NSSharingServiceNameSendViaAirDrop };
        let Some(service) = NSSharingService::sharingServiceNamed(service_name) else {
            tracing::warn!("system_menu: AirDrop sharing service unavailable");
            return;
        };
        let urls: Vec<Retained<AnyObject>> = paths
            .iter()
            .map(|p| {
                let s = NSString::from_str(&p.to_string_lossy());
                let url = NSURL::fileURLWithPath(&s);
                Retained::into_super(Retained::into_super(url))
            })
            .collect();
        let items = NSArray::from_retained_slice(&urls);
        // SAFETY: `service` and `items` are valid Objective-C objects on the main thread.
        unsafe {
            service.performWithItems(&items);
        }
    });
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn send_via_airdrop(_paths: Vec<PathBuf>) -> anyhow::Result<()> {
    anyhow::bail!("隔空传送仅在 macOS 上可用")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_action_filters_by_uti() {
        let img_action = QuickAction {
            id: "a".into(),
            title: "转换图片".into(),
            workflow_path: PathBuf::from("/tmp/img.workflow"),
            file_types: vec!["public.image".into()],
        };
        let any_action = QuickAction {
            id: "b".into(),
            title: "添加到 Gemini".into(),
            workflow_path: PathBuf::from("/tmp/any.workflow"),
            file_types: vec!["public.item".into()],
        };
        let png = SelectionContext {
            paths: vec![PathBuf::from("/tmp/test.png")],
            count: 1,
            dir: Some(PathBuf::from("/tmp")),
            has_file: true,
            has_dir: false,
            extensions: vec!["png".into()],
        };
        let zip = SelectionContext {
            paths: vec![PathBuf::from("/tmp/manga_ocr.zip")],
            count: 1,
            dir: Some(PathBuf::from("/tmp")),
            has_file: true,
            has_dir: false,
            extensions: vec!["zip".into()],
        };
        assert!(img_action.matches(&png));
        assert!(!img_action.matches(&zip));
        assert!(any_action.matches(&png));
        assert!(any_action.matches(&zip));
    }
}
