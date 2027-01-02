//! Embedded macOS `NSView` cdylib (`libvenire_skwir_view.dylib`) hosting the
//! full Skwir desktop shell (`skwir-ui::embed`) inside an existing AppKit
//! host application (Flutter / Rossi / Venire / Ptilo) via `gpui_macos`
//! host-shared embedded mode.
//!
//! C ABI:
//! - `venire_skwir_create(id, params_json, event_cb, out_view) -> handle`
//! - `venire_skwir_command(handle, cmd_json) -> bool`
//! - `venire_skwir_drop(handle)`

mod archive_provider;
mod freya_config;
mod rossi_book_nav;
mod rossi_penetration;
mod rossi_plugin;

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString, OsStr, OsString, c_char, c_void};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Once};

use anyhow::Result;
use gpui::{
    App, AppContext as _, ApplicationHandle, Bounds, Context, IntoElement, ParentElement as _,
    Render, Styled as _, Window, WindowBounds, WindowHandle, WindowOptions, div, px, size,
};
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use serde_json::{Value as JsonValue, json};
use skwir_core::{App as SkwirApp, Location};
use skwir_ui::embed::{EmbeddedHandle, EmbeddedOptions, mount_embedded_shell};

use crate::rossi_plugin::RossiModeController;

pub type EventCallback = extern "C" fn(i64, *const c_char);

static TRACING_INIT: Once = Once::new();
static SPEAK_INIT: Once = Once::new();

struct EmbeddedRuntime {
    gpui: Rc<ApplicationHandle>,
    skwir_app: Arc<SkwirApp>,
    rossi_modes: Arc<RossiModeController>,
}

thread_local! {
    static RUNTIME: RefCell<Option<EmbeddedRuntime>> = const { RefCell::new(None) };
    static LIVE_WINDOWS: RefCell<Vec<WindowHandle<EmbeddedSkwirRoot>>> = const { RefCell::new(Vec::new()) };
}

fn emit_json(cb: EventCallback, id: i64, payload: &JsonValue) {
    if let Ok(text) = serde_json::to_string(payload)
        && let Ok(cstr) = CString::new(text)
    {
        cb(id, cstr.as_ptr());
    }
}

/// Normalize a BCP-47 locale tag from the host (e.g. `zh_CN`, `zh-TW`, `en-US`)
/// to a tag Skwir's shipped catalogs can match. Skwir currently ships `zh-Hans`
/// without `zh-Hant`, so any Chinese tag maps to `zh-Hans` rather than falling
/// back to English.
fn normalize_host_locale(raw: &str) -> Option<String> {
    let trimmed = raw.trim().replace('_', "-");
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "zh" || lower.starts_with("zh-") {
        return Some("zh-Hans".to_owned());
    }
    Some(trimmed)
}

fn build_language_priority(host_locale: Option<&str>, system_langs: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |tag: String| {
        if !tag.is_empty() && !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(&tag))
        {
            out.push(tag);
        }
    };
    if let Some(host) = host_locale.and_then(normalize_host_locale) {
        push_unique(host);
    }
    for lang in system_langs {
        let is_zh = lang.eq_ignore_ascii_case("zh")
            || lang.to_ascii_lowercase().starts_with("zh-");
        push_unique(lang);
        if is_zh {
            push_unique("zh-Hans".to_owned());
        }
    }
    out
}

fn apply_host_locale(host_locale: Option<&str>) {
    SPEAK_INIT.call_once(skwir::speak);
    let langs = build_language_priority(host_locale, skwir_platform::locale::languages());
    if !langs.is_empty() {
        skwir_core::locale::set_system(langs);
    }
}

fn init_skwir_app(host_locale: Option<&str>) -> Result<(Arc<SkwirApp>, Arc<RossiModeController>)> {
    apply_host_locale(host_locale);
    let app = SkwirApp::new(freya_config::embedded_app_config())?;
    app.plugins.take_stock(&app, env!("CARGO_PKG_VERSION"));
    for plugin in skwir::at_start(&app) {
        app.plugins.add(plugin, &app);
    }
    app.plugins.found_all(&app);
    let rossi_modes = RossiModeController::new();
    rossi_plugin::register(&app, &rossi_modes);
    if std::env::var_os("SKWIR_SKIP_SHELL_ENV").is_none() {
        skwir_platform::shell_environment::follow(&app);
    }
    Ok((app, rossi_modes))
}

#[cfg(target_os = "macos")]
fn ensure_runtime(
    host_locale: Option<&str>,
) -> Result<(Rc<ApplicationHandle>, Arc<SkwirApp>, Arc<RossiModeController>)> {
    TRACING_INIT.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
            )
            .try_init();
    });

    RUNTIME.with(|slot| {
        let mut borrow = slot.borrow_mut();
        if let Some(rt) = borrow.as_ref() {
            return Ok((
                Rc::clone(&rt.gpui),
                Arc::clone(&rt.skwir_app),
                Arc::clone(&rt.rossi_modes),
            ));
        }
        let (skwir_app, rossi_modes) = init_skwir_app(host_locale)?;
        let gpui = Rc::new(
            gpui::Application::with_platform(Rc::new(
                gpui_platform_macos::MacPlatform::new_embedded(),
            ))
            .with_assets(skwir_ui::icons::FsAssets)
            .run_embedded(|_cx| {}),
        );
        let out = (
            Rc::clone(&gpui),
            Arc::clone(&skwir_app),
            Arc::clone(&rossi_modes),
        );
        *borrow = Some(EmbeddedRuntime {
            gpui,
            skwir_app,
            rossi_modes,
        });
        Ok(out)
    })
}

fn resolve_skwir_location(app: &SkwirApp, raw: &str) -> Location {
    let parsed = Location::parse(raw);
    if !parsed.is_path() && app.provider(&parsed.scheme).is_some() {
        return parsed;
    }
    let path = PathBuf::from(raw);
    let abs = std::path::absolute(&path).unwrap_or(path);
    Location::from_path(abs)
}

fn resolve_tab_target(app: &SkwirApp, raw: &str) -> (Location, Option<OsString>) {
    let parsed = Location::parse(raw);
    if !parsed.is_path() && app.provider(&parsed.scheme).is_some() {
        return (parsed, None);
    }
    let path = PathBuf::from(raw);
    let abs = std::path::absolute(&path).unwrap_or(path);
    if abs.is_dir() {
        (Location::from_path(abs), None)
    } else if let Some(parent) = abs.parent() {
        let name = abs.file_name().map(OsStr::to_os_string);
        (Location::from_path(parent.to_path_buf()), name)
    } else {
        (Location::from_path(abs), None)
    }
}

struct EmbeddedSkwirRoot {
    skwir: EmbeddedHandle,
    view_id: i64,
    event_cb: EventCallback,
    rossi_modes: Arc<RossiModeController>,
    last_locale: Option<String>,
    last_location: String,
}

impl EmbeddedSkwirRoot {
    fn new(
        skwir_app: Arc<SkwirApp>,
        rossi_modes: Arc<RossiModeController>,
        view_id: i64,
        params: &JsonValue,
        event_cb: EventCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let host_locale = params
            .get("locale")
            .and_then(JsonValue::as_str)
            .and_then(normalize_host_locale);
        if host_locale.is_some() {
            apply_host_locale(host_locale.as_deref());
        }

        let initial_raw = params
            .get("path")
            .or_else(|| params.get("location"))
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty());

        let initial_loc = match initial_raw {
            Some(raw) => resolve_skwir_location(&skwir_app, raw),
            None => Location::from_path(dirs_home_or_current()),
        };

        rossi_modes.apply_json(&skwir_app, params);
        rossi_modes.attach_sink(
            view_id,
            Arc::new(move |payload| emit_json(event_cb, view_id, payload)),
        );

        let width = params
            .get("width")
            .and_then(JsonValue::as_f64)
            .unwrap_or(960.0) as f32;
        let height = params
            .get("height")
            .and_then(JsonValue::as_f64)
            .unwrap_or(720.0) as f32;

        let weak_close = cx.weak_entity();
        let on_close: skwir_ui::embed::CloseCallback = Rc::new(move |_window, cx| {
            let _ = weak_close.update(cx, |this, _cx| {
                emit_json(this.event_cb, this.view_id, &json!({ "type": "close" }));
            });
        });

        let modes_for_open = Arc::clone(&rossi_modes);
        let app_for_open = Arc::clone(&skwir_app);
        let on_open_entry: skwir_ui::embed::OpenEntryCallback =
            Rc::new(move |location, kind, listing, _window, _cx| {
                let mut modes_snapshot = modes_for_open.get();
                modes_snapshot.matched_pages_only = app_for_open.settings
                    .get::<bool>(rossi_plugin::MATCHED_ONLY_KEY).unwrap_or(modes_snapshot.matched_pages_only);
                let (mut outcome, mut events) =
                    rossi_plugin::handle_entry(location, kind, listing, modes_snapshot);
                let explicit_matched = matches!(
                    kind,
                    skwir_ui::embed::OpenEntryKind::Custom(cmd)
                        if cmd == rossi_plugin::CMD_OPEN_MATCHED_IN_READER
                            || cmd == "pool.open_matched"
                );
                let should_filter_matched = explicit_matched
                    || (modes_snapshot.matched_pages_only
                        && events.iter().any(|event| {
                            matches!(
                                event,
                                rossi_plugin::RossiHostEvent::Open { source, .. }
                                    if rossi_penetration::is_archive_path(source)
                            )
                        }));
                if should_filter_matched {
                    let archive_source = if explicit_matched {
                        location.path()
                    } else {
                        events.iter().find_map(|event| match event {
                            rossi_plugin::RossiHostEvent::Open { source, .. }
                                if rossi_penetration::is_archive_path(source) =>
                            {
                                Some(source.clone())
                            }
                            _ => None,
                        })
                    };
                    if let Some(arch_path) = archive_source {
                        let cancel = skwir_core::cancel::CancelToken::new();
                        let matched: Option<Vec<String>> =
                            skwir_plugin_light_reader::active_matched_hits(
                                &app_for_open,
                                &arch_path,
                                &cancel,
                            )
                            .map(|hits| hits.into_iter().map(|h| h.member_path).collect());
                        if let Some(pages) = matched.filter(|p| !p.is_empty()) {
                            for event in &mut events {
                                if let rossi_plugin::RossiHostEvent::Open {
                                    initial_page_name,
                                    matched_pages,
                                    ..
                                } = event
                                {
                                    if initial_page_name.is_none() {
                                        *initial_page_name = pages.first().cloned();
                                    }
                                    *matched_pages = Some(pages.clone());
                                }
                            }
                        } else if explicit_matched {
                            events.clear();
                            events.push(rossi_plugin::RossiHostEvent::Status(
                                "当前搜索下没有匹配的压缩包内页".into(),
                            ));
                        }
                    }
                }
                if let skwir_ui::embed::OpenEntryOutcome::Navigate(dest) = outcome {
                    let active_pane = app_for_open.workspace.read().active_id();
                    if app_for_open.opens_search_in_new_tab(active_pane) {
                        outcome = skwir_ui::embed::OpenEntryOutcome::OpenInNewTab(dest);
                    } else {
                        outcome = skwir_ui::embed::OpenEntryOutcome::Navigate(dest);
                    }
                }
                for event in events {
                    emit_json(event_cb, view_id, &event.to_json());
                }
                outcome
            });

        let initial_str = initial_loc.to_string();
        let skwir = mount_embedded_shell(
            skwir_app,
            EmbeddedOptions {
                initial: Some(initial_loc),
                on_close: Some(on_close),
                on_open_entry: Some(on_open_entry),
                install_keymap: true,
                initial_size: (width.max(320.0), height.max(240.0)),
            },
            window,
            cx,
        );

        emit_json(
            event_cb,
            view_id,
            &json!({
                "type": "ready",
                "location": initial_str,
            }),
        );

        Self {
            skwir,
            view_id,
            event_cb,
            rossi_modes,
            last_locale: host_locale,
            last_location: initial_str,
        }
    }

    fn apply_command(
        &mut self,
        cmd: &JsonValue,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(name) = cmd.get("cmd").and_then(JsonValue::as_str) else {
            return false;
        };
        match name {
            "setSuspended" => {
                let Some(hidden) = cmd.get("suspended").and_then(JsonValue::as_bool) else {
                    return false;
                };
                self.skwir.set_suspended(hidden, window, cx);
                cx.notify();
                true
            }
            "navigate" => {
                if let Some(raw) = cmd
                    .get("path")
                    .or_else(|| cmd.get("location"))
                    .and_then(JsonValue::as_str)
                {
                    let loc = resolve_skwir_location(&self.skwir.app, raw);
                    let loc_str = loc.to_string();
                    self.skwir.navigate(loc, window, cx);
                    self.last_location = loc_str.clone();
                    emit_json(
                        self.event_cb,
                        self.view_id,
                        &json!({ "type": "location", "location": loc_str }),
                    );
                    cx.notify();
                    return true;
                }
                false
            }
            "openTab" => {
                if let Some(raw) = cmd
                    .get("path")
                    .or_else(|| cmd.get("location"))
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let (loc, reveal) = resolve_tab_target(&self.skwir.app, raw);
                    let ok = self.skwir.open_tab(loc, reveal, window, cx);
                    if ok {
                        if let Some(cur) = self.skwir.current_location(cx) {
                            let loc_str = cur.to_string();
                            self.last_location = loc_str.clone();
                            emit_json(
                                self.event_cb,
                                self.view_id,
                                &json!({ "type": "location", "location": loc_str }),
                            );
                        }
                        cx.notify();
                    }
                    return ok;
                }
                false
            }
            "setOptions" => {
                self.rossi_modes.apply_json(&self.skwir.app, cmd);
                if let Some(next_locale) = cmd
                    .get("locale")
                    .and_then(JsonValue::as_str)
                    .and_then(normalize_host_locale)
                    && self.last_locale.as_deref() != Some(next_locale.as_str())
                {
                    apply_host_locale(Some(&next_locale));
                    self.last_locale = Some(next_locale);
                    cx.refresh_windows();
                }
                true
            }
            "invoke" => {
                if let Some(command) = cmd.get("command").and_then(JsonValue::as_str) {
                    let args = cmd.get("args").cloned().unwrap_or_else(|| json!({}));
                    self.skwir.invoke(command, args);
                    return true;
                }
                false
            }
            "state" => {
                let loc = self
                    .skwir
                    .current_location(cx)
                    .map(|l| l.to_string())
                    .unwrap_or_default();
                emit_json(
                    self.event_cb,
                    self.view_id,
                    &json!({ "type": "location", "location": loc }),
                );
                true
            }
            _ => false,
        }
    }
}

impl Render for EmbeddedSkwirRoot {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.skwir.is_suspended(cx) {
            return div().size_full().overflow_hidden();
        }
        if let Some(loc) = self.skwir.current_location(cx) {
            let loc_str = loc.to_string();
            if loc_str != self.last_location {
                self.last_location = loc_str.clone();
                emit_json(
                    self.event_cb,
                    self.view_id,
                    &json!({ "type": "location", "location": loc_str }),
                );
            }
        }
        div()
            .size_full()
            .overflow_hidden()
            .child(self.skwir.shell.clone())
    }
}

fn dirs_home_or_current() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(std::env::temp_dir)
}

struct SkwirViewHandle {
    window: WindowHandle<EmbeddedSkwirRoot>,
    view_id: i64,
}

/// Create an embedded Skwir `NSView` inside the host AppKit application.
///
/// # Safety
/// Must be called on the macOS main thread. `params_json` must be a valid
/// NUL-terminated UTF-8 JSON string (or null for defaults). `out_view` must
/// be a valid writable pointer to receive the unretained `NSView*`.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn venire_skwir_create(
    id: i64,
    params_json: *const c_char,
    event_cb: EventCallback,
    out_view: *mut *mut c_void,
) -> *mut c_void {
    if out_view.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        *out_view = std::ptr::null_mut();
    }

    let params: JsonValue = if params_json.is_null() {
        json!({})
    } else {
        match unsafe { CStr::from_ptr(params_json) }.to_str() {
            Ok(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
            Err(_) => json!({}),
        }
    };

    let host_locale = params.get("locale").and_then(JsonValue::as_str);
    let (gpui, skwir_app, rossi_modes) = match ensure_runtime(host_locale) {
        Ok(rt) => rt,
        Err(err) => {
            tracing::error!("venire_skwir_create runtime init failed: {err:#}");
            return std::ptr::null_mut();
        }
    };

    let width = params
        .get("width")
        .and_then(JsonValue::as_f64)
        .unwrap_or(960.0) as f32;
    let height = params
        .get("height")
        .and_then(JsonValue::as_f64)
        .unwrap_or(720.0) as f32;

    let ns_view_cell = Rc::new(Cell::new(std::ptr::null_mut::<c_void>()));
    let ns_view_capture = Rc::clone(&ns_view_cell);

    let mut open_task = gpui_platform_macos::drain_main_thread_dispatches(|| {
        gpui.update(move |cx: &mut App| {
            let bounds = Bounds::new(
                gpui::point(px(0.0), px(0.0)),
                size(px(width.max(320.0)), px(height.max(240.0))),
            );
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                focus: false,
                show: false,
                ..WindowOptions::default()
            };
            cx.open_window(options, move |window, cx| {
                if let Ok(wh) = window.window_handle()
                    && let RawWindowHandle::AppKit(appkit) = wh.as_raw()
                {
                    ns_view_capture.set(appkit.ns_view.as_ptr());
                }
                cx.new(|cx| {
                    EmbeddedSkwirRoot::new(
                        skwir_app,
                        rossi_modes,
                        id,
                        &params,
                        event_cb,
                        window,
                        cx,
                    )
                })
            })
        })
    });

    let mut poll_cx = std::task::Context::from_waker(std::task::Waker::noop());
    let window_result = match std::pin::Pin::new(&mut open_task).poll(&mut poll_cx) {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => {
            Err(anyhow::anyhow!("open_window task did not complete synchronously"))
        }
    };

    match window_result {
        Ok(window) => {
            let ns_view = ns_view_cell.get();
            if ns_view.is_null() {
                let _ = gpui.update(|cx| {
                    let _ = window.update(cx, |root, window, cx| {
                        root.rossi_modes.detach_sink(id);
                        root.skwir.detach(window, cx);
                        window.remove_window();
                    });
                });
                return std::ptr::null_mut();
            }
            LIVE_WINDOWS.with(|list| list.borrow_mut().push(window));
            unsafe {
                *out_view = ns_view;
            }
            Box::into_raw(Box::new(SkwirViewHandle {
                window,
                view_id: id,
            })) as *mut c_void
        }
        Err(err) => {
            tracing::error!("venire_skwir_create open_window failed: {err:#}");
            std::ptr::null_mut()
        }
    }
}

/// Send a JSON command to an embedded Skwir view.
///
/// # Safety
/// Must be called on the macOS main thread with a live `handle` returned by
/// `venire_skwir_create` and a valid UTF-8 NUL-terminated `cmd_json`.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn venire_skwir_command(
    handle: *mut c_void,
    cmd_json: *const c_char,
) -> bool {
    if handle.is_null() || cmd_json.is_null() {
        return false;
    }
    let Ok(raw) = unsafe { CStr::from_ptr(cmd_json) }.to_str() else {
        return false;
    };
    let Ok(cmd) = serde_json::from_str::<JsonValue>(raw) else {
        return false;
    };
    let view = unsafe { &*(handle as *const SkwirViewHandle) };
    let window = view.window;
    RUNTIME.with(|slot| {
        let borrow = slot.borrow();
        let Some(rt) = borrow.as_ref() else {
            return false;
        };
        rt.gpui.update(|cx| {
            window
                .update(cx, |root, window, cx| root.apply_command(&cmd, window, cx))
                .unwrap_or(false)
        })
    })
}

/// Tear down an embedded Skwir view and detach its GPUI window without closing
/// the host `NSWindow`.
///
/// # Safety
/// Must be called on the macOS main thread at most once per `handle`.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn venire_skwir_drop(handle: *mut c_void) {
    if handle.is_null() {
        return;
    }
    let boxed = unsafe { Box::from_raw(handle as *mut SkwirViewHandle) };
    LIVE_WINDOWS.with(|list| list.borrow_mut().retain(|w| *w != boxed.window));
    let window = boxed.window;
    let view_id = boxed.view_id;
    RUNTIME.with(|slot| {
        let borrow = slot.borrow();
        if let Some(rt) = borrow.as_ref() {
            rt.rossi_modes.detach_sink(view_id);
            rt.gpui.update(|cx| {
                let _ = window.update(cx, |root, window, cx| {
                    root.skwir.detach(window, cx);
                    window.remove_window();
                });
            });
        }
    });
}

fn parse_rgb_hsla(v: Option<&JsonValue>) -> Option<gpui::Hsla> {
    let val = v?;
    let rgb24: u32 = if let Some(n) = val.as_u64() {
        (n & 0x00FF_FFFF) as u32
    } else if let Some(s) = val.as_str() {
        let hex = s.trim().trim_start_matches('#');
        let parsed = u32::from_str_radix(hex, 16).ok()?;
        parsed & 0x00FF_FFFF
    } else {
        return None;
    };
    Some(gpui::rgb(rgb24).into())
}

/// Apply an explicit host theme palette (e.g. Venire EnergyUI / MD3E) to all
/// embedded Skwir shells and immediately refresh live windows.
///
/// # Safety
/// Must be called on the macOS main thread. `theme_json` may be null to clear
/// the host override and revert to system appearance.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn venire_skwir_set_theme(theme_json: *const c_char) {
    let palette = if theme_json.is_null() {
        None
    } else {
        let Ok(raw) = unsafe { CStr::from_ptr(theme_json) }.to_str() else {
            return;
        };
        let Ok(obj) = serde_json::from_str::<JsonValue>(raw) else {
            return;
        };
        let dark = obj
            .get("dark")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let selection_bg = parse_rgb_hsla(obj.get("selection"));
        let selection_fg = parse_rgb_hsla(obj.get("selectionText"));
        let selection = selection_bg.zip(selection_fg);
        Some(skwir_ui::theme::HostPalette {
            dark,
            bg: parse_rgb_hsla(obj.get("bg")),
            surface: parse_rgb_hsla(obj.get("surface")),
            sidebar: parse_rgb_hsla(obj.get("sidebar")),
            text: parse_rgb_hsla(obj.get("text")),
            text_muted: parse_rgb_hsla(obj.get("textMuted")),
            border: parse_rgb_hsla(obj.get("border")),
            outline: parse_rgb_hsla(obj.get("outline")),
            accent: parse_rgb_hsla(obj.get("accent")),
            accent_ink: parse_rgb_hsla(obj.get("accentInk")),
            selection,
            error: parse_rgb_hsla(obj.get("error")),
        })
    };

    skwir_ui::desktop_style::set_host_palette(palette);

    let windows: Vec<WindowHandle<EmbeddedSkwirRoot>> =
        LIVE_WINDOWS.with(|list| list.borrow().clone());
    if windows.is_empty() {
        return;
    }
    RUNTIME.with(|slot| {
        let borrow = slot.borrow();
        if let Some(rt) = borrow.as_ref() {
            rt.gpui.update(|cx| {
                for window in &windows {
                    let _ = window.update(cx, |root, window, cx| {
                        root.skwir.refresh_theme(window, cx);
                    });
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_host_locale_maps_chinese_variants_to_zh_hans() {
        assert_eq!(normalize_host_locale("zh_CN").as_deref(), Some("zh-Hans"));
        assert_eq!(normalize_host_locale("zh-TW").as_deref(), Some("zh-Hans"));
        assert_eq!(normalize_host_locale("zh-Hant-HK").as_deref(), Some("zh-Hans"));
        assert_eq!(normalize_host_locale("zh").as_deref(), Some("zh-Hans"));
        assert_eq!(normalize_host_locale("en_US").as_deref(), Some("en-US"));
        assert_eq!(normalize_host_locale("   "), None);
    }

    #[test]
    fn build_language_priority_puts_host_locale_first_and_adds_zh_hans_fallback() {
        let langs = build_language_priority(
            Some("zh-CN"),
            vec!["en-US".into(), "zh-Hant-TW".into()],
        );
        assert_eq!(langs, vec!["zh-Hans", "en-US", "zh-Hant-TW"]);

        let fallback = build_language_priority(None, vec!["zh-TW".into(), "en-US".into()]);
        assert_eq!(fallback, vec!["zh-TW", "zh-Hans", "en-US"]);
    }
}
