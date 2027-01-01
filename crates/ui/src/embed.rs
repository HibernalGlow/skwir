//! Co-window embedding API for mounting a full Skwir [`Shell`] inside a host
//! `gpui::Window`.
//!
//! Unlike [`crate::run`], which owns the process `gpui::Application`, top-level
//! windows, and [`crate::finishing`] lifecycle, [`mount_embedded_shell`] mounts
//! a [`Shell`] entity directly inside an existing `gpui::Window`. It keeps
//! Skwir's full core engine, views, commands, keymap, theme, and wake/pump
//! loop active while yielding window ownership, `rem_size`, backdrop styling,
//! and close/quit lifecycle to the host window.

mod visibility;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::{AppContext as _, Entity, Window};
use skwir_core::workspace::WindowId;
use skwir_core::{App, Location};

use crate::finishing::Inbox;
use crate::shell::{FirstFrame, Shell, Start};

/// Host-supplied close callback invoked when the embedded Skwir shell is asked
/// to close or quit (`ui.close_window` / `ui.quit`).
pub type CloseCallback = Rc<dyn Fn(&mut Window, &mut gpui::App)>;

/// How an entry activation was triggered inside an embedded Skwir shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenEntryKind {
    /// Standard activation (`force_enter` is true when Alt/Option is held;
    /// `single_click` is true when triggered by Dolphin-style single-click open).
    Default {
        force_enter: bool,
        single_click: bool,
    },
    /// Host-registered custom command (e.g. a plugin context-menu command not
    /// handled by `skwir-core`, such as `"rossi.open_in_reader"`).
    Custom(String),
}

/// Snapshot of the active pane's visible filesystem order at the moment an
/// entry is activated (for host-side adjacent book navigation).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneListingContext {
    pub directory: Option<PathBuf>,
    pub entries: Vec<PathBuf>,
    pub show_hidden: bool,
}

/// Result returned by [`OpenEntryCallback`] so the embedded [`Shell`] can
/// perform navigation directly without re-entrantly borrowing `Entity<Shell>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenEntryOutcome {
    /// Let Skwir's default `open` handling proceed.
    PassThrough,
    /// Host handled the activation (e.g. launched Reader).
    Consumed,
    /// Host asks Skwir to navigate the active pane to this `Location`.
    Navigate(Location),
    /// Host asks Skwir to open this `Location` in a new tab.
    OpenInNewTab(Location),
}

/// Host-supplied open-entry callback invoked when the user activates an entry
/// (`open`, or a host-registered custom command) inside an embedded Skwir shell.
pub type OpenEntryCallback = Rc<
    dyn Fn(
        &Location,
        &OpenEntryKind,
        &PaneListingContext,
        &mut Window,
        &mut gpui::App,
    ) -> OpenEntryOutcome,
>;

/// Configuration for [`mount_embedded_shell`].
#[derive(Clone)]
pub struct EmbeddedOptions {
    /// Initial location to open in the embedded shell's active pane.
    /// When `None`, falls back to the current workspace location or home dir.
    pub initial: Option<Location>,
    /// Optional callback invoked instead of closing the host window or quitting
    /// the host process when Skwir receives a close/quit command.
    pub on_close: Option<CloseCallback>,
    /// Optional callback invoked when the user activates an entry (`open`).
    pub on_open_entry: Option<OpenEntryCallback>,
    /// Whether to install Skwir's keybindings into the host `gpui::App`.
    /// Defaults to `true`.
    pub install_keymap: bool,
    /// Logical initial placement hint for layout persistence inside Skwir.
    pub initial_size: (f32, f32),
}

impl Default for EmbeddedOptions {
    fn default() -> Self {
        Self {
            initial: None,
            on_close: None,
            on_open_entry: None,
            install_keymap: true,
            initial_size: (1100.0, 720.0),
        }
    }
}

/// Handle returned by [`mount_embedded_shell`] for driving and rendering the
/// embedded Skwir [`Shell`] inside a host view.
#[derive(Clone)]
pub struct EmbeddedHandle {
    pub shell: Entity<Shell>,
    pub window_id: WindowId,
    pub app: Arc<App>,
}

impl EmbeddedHandle {
    /// Navigate the embedded shell's active pane to `location`.
    pub fn navigate(&self, location: Location, window: &mut Window, cx: &mut gpui::App) {
        if let Some(next) = cx
            .global_mut::<EmbeddedViews>()
            .suspended
            .get_mut(&self.window_id)
        {
            *next = Some(location);
            return;
        }
        self.shell.update(cx, |shell, cx| {
            shell.navigate_embedded(location, window, cx);
        });
    }

    /// Open `location` in a new tab inside the embedded shell, optionally
    /// revealing `reveal_name` once its directory listing arrives.
    pub fn open_tab(
        &self,
        location: Location,
        reveal_name: Option<std::ffi::OsString>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> bool {
        let opened = self.shell.update(cx, |shell, cx| {
            shell.open_tab_embedded(location, reveal_name, window, cx)
        });
        if opened && self.is_suspended(cx) {
            visibility::set_panes_visible(&self.app, self.window_id, false, cx);
        }
        opened
    }

    /// Queue a Skwir command invocation (e.g. `"nav.back"`, `"ui.toggle_sidebar"`).
    pub fn invoke(&self, command: impl Into<String>, args: serde_json::Value) {
        self.app
            .request_front(skwir_core::command::Invocation::with_args(
                command.into(),
                &args,
            ));
        self.app.wake();
    }

    /// Current location shown in the embedded shell's active pane, if any.
    pub fn current_location(&self, cx: &gpui::App) -> Option<Location> {
        self.shell.read(cx).current_location()
    }

    /// Re-resolve the embedded shell's theme (e.g. after host palette changes).
    pub fn refresh_theme(&self, window: &mut Window, cx: &mut gpui::App) {
        self.shell.update(cx, |shell, cx| {
            shell.refresh_embedded_theme(window, cx);
        });
    }

    /// Cleanly detach the embedded shell before unmounting it from a host view.
    pub fn detach(&self, window: &mut Window, cx: &mut gpui::App) {
        self.set_suspended(true, window, cx);
        let shared = cx.global_mut::<EmbeddedViews>();
        shared.suspended.remove(&self.window_id);
        shared.views.retain(|(id, _, _)| *id != self.window_id);
        let another = !shared.views.is_empty();
        self.shell.update(cx, |shell, cx| {
            shell.leave(window, cx);
        });
        if another {
            let _ = self.app.close_window(self.window_id);
        }
    }
}

/// Register Skwir UI views, commands, suggestions, and settings packs on `app`
/// and start desktop style + font preloading. Safe to call once per `App`.
pub fn prepare_embedded_app(app: &Arc<App>) {
    skwir_core::scheduler::mark_window_thread(&app.scheduler);
    for spec in crate::views::specs() {
        app.registry.views.add("ui", spec);
    }
    // Embedded windows skip finishing::prepare. Register the same preferences
    // and state stores before the first shell reads or saves them.
    crate::settings::declare(app);
    crate::session::declare(app);
    crate::commands::declare_all(app);
    crate::suggestions::register(app);
    crate::settings_packs::register(app);
    crate::desktop_style::start(app);
    crate::fonts::read_ahead(app);
}

/// The host owns placement and split panes. Skwir owns the file views and panels.
fn embedded_shape(saved: crate::session::Session) -> crate::session::Session {
    crate::session::Session {
        pins: saved.pins,
        sidebar_hidden: saved.sidebar_hidden,
        sidebar_width: saved.sidebar_width,
        preview_at: saved.preview_at,
        preview: saved.preview,
        properties_on: saved.properties_on,
        preview_width: saved.preview_width,
        preview_height: saved.preview_height,
        view: saved.view,
        zoom: saved.zoom,
        board_zoom: saved.board_zoom,
        row_zoom: saved.row_zoom,
        swimlanes_zoom: saved.swimlanes_zoom,
        ..Default::default()
    }
}

fn default_home_location() -> Option<Location> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .map(Location::from_path)
}

/// Mount a full Skwir [`Shell`] inside an existing host `gpui::Window`.
///
/// The caller's `gpui::Application` should be configured with
/// `.with_assets(skwir_ui::icons::FsAssets)` (or a composite asset source that
/// delegates Skwir icon paths to `FsAssets`).
pub fn mount_embedded_shell(
    app: Arc<App>,
    options: EmbeddedOptions,
    window: &mut Window,
    cx: &mut gpui::App,
) -> EmbeddedHandle {
    if !cx.has_global::<EmbeddedViews>() {
        install_pump(&app, cx);
    }
    let shared = cx.global::<EmbeddedViews>();
    let work = shared.work.clone();
    let first = shared.views.is_empty();

    let keymap = if options.install_keymap {
        crate::keymap::install(&app, skwir_core::keymap::user_bindings(&app.settings), cx)
    } else {
        crate::keymap::install(&app, Vec::new(), cx)
    };

    let initial = options.initial.or_else(|| {
        let has_location = app.workspace.read().active().location().is_some();
        if has_location {
            None
        } else {
            default_home_location()
        }
    });
    let window_id = if first {
        let id = app.workspace.read().active_window_id();
        if let Some(loc) = initial {
            let pane = app.workspace.read().active_id();
            if let Err(err) = app.navigate(pane, &loc) {
                tracing::warn!("embedded initial navigate failed: {err:#}");
            }
        }
        id
    } else {
        let loc = initial
            .or_else(default_home_location)
            .unwrap_or_else(|| Location::from_path(PathBuf::from("/")));
        match app.open_window(loc) {
            Ok((id, _, _)) => id,
            Err(err) => {
                tracing::warn!("embedded window listing failed: {err:#}");
                app.workspace.read().active_window_id()
            }
        }
    };

    let start = Start {
        // Keep the host in charge of window placement and split layout.
        shape: crate::session::restore(&app).map(embedded_shape),
        split: false,
        first_frame: FirstFrame {
            from: Instant::now(),
            after: "embed",
        },
        placed: crate::session::Placement {
            width: options.initial_size.0,
            height: options.initial_size.1,
            maximized: false,
            at: None,
        },
        embedded: true,
        on_close: options.on_close,
        on_open_entry: options.on_open_entry,
    };

    let shell = cx.new(|cx| {
        let entity = cx.entity_id();
        cx.on_release(move |shell, cx| visibility::released(entity, shell, cx))
            .detach();
        Shell::new(
            Arc::clone(&app),
            window_id,
            start,
            keymap,
            Rc::clone(&work),
            window,
            cx,
        )
    });

    cx.global_mut::<EmbeddedViews>().views.push((
        window_id,
        window.window_handle(),
        shell.downgrade(),
    ));

    if first {
        visibility::set_panes_visible(&app, window_id, true, cx);
    }
    // Kick an initial wake so the first directory listing pumps promptly.
    app.wake();

    EmbeddedHandle {
        shell,
        window_id,
        app,
    }
}

// One waker per Core. Replacing it on every mount starves earlier cards.
type View = (WindowId, gpui::AnyWindowHandle, gpui::WeakEntity<Shell>);
struct EmbeddedViews {
    views: Vec<View>,
    suspended: std::collections::HashMap<WindowId, Option<Location>>,
    work: Rc<RefCell<crate::work::Work>>,
}
impl gpui::Global for EmbeddedViews {}

fn install_pump(app: &Arc<App>, cx: &mut gpui::App) {
    prepare_embedded_app(app);
    let (tx, rx) = flume::bounded::<()>(1);
    app.set_waker(Some(Arc::new(move || {
        crate::WAKES.fetch_add(1, std::sync::atomic::Ordering::Release);
        let _ = tx.try_send(());
    })));
    let typed = Arc::clone(app);
    cx.observe_keystrokes(move |_, _, _| typed.note_input())
        .detach();
    crate::glyphs::watch(app, cx);
    cx.set_global(EmbeddedViews {
        work: Rc::new(RefCell::new(crate::work::Work::new(app))),
        views: Vec::new(),
        suspended: Default::default(),
    });
    let app = app.clone();
    cx.spawn(async move |cx| {
        while rx.recv_async().await.is_ok() {
            while cx.update(|cx| pump(&app, cx)) {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1))
                    .await;
            }
        }
    })
    .detach();
}

pub(crate) fn suspended(id: WindowId, cx: &gpui::App) -> bool {
    cx.try_global::<EmbeddedViews>()
        .is_some_and(|views| views.suspended.contains_key(&id))
}

fn pump(app: &Arc<App>, cx: &mut gpui::App) -> bool {
    let woken = app.take_woken();
    let shared = cx.global::<EmbeddedViews>();
    let views = shared.views.clone();
    let Some(first) = views.first() else {
        return false;
    };
    let active = app.workspace.read().active_window_id();
    let front = if views.iter().any(|v| v.0 == active) {
        active
    } else {
        first.0
    };
    let mut inboxes = std::collections::HashMap::<WindowId, Inbox>::new();
    let inbox = inboxes.entry(front).or_default();
    let watched = crate::work::Watched {
        seen: crate::work::Seen::LookedAt,
        notify: false,
        keep_awake: false,
    };
    {
        let mut work = shared.work.borrow_mut();
        while let Ok(event) = app.executor.events().try_recv() {
            let taken = work.take(app, event, watched);
            if !matches!(taken, crate::work::Taken::Nothing) {
                inbox.taken.push(taken);
            }
        }
        work.sync_stopped(app);
        work.settle(app);
    }
    inbox.proposals.extend(app.take_proposals());
    inbox.front.extend(app.take_front_requests());
    let route = |pane: Option<skwir_core::workspace::PaneId>| {
        pane.and_then(|p| app.workspace.read().window_of(p))
            .filter(|id| views.iter().any(|v| v.0 == *id))
            .or(Some(front))
    };
    for (id, n) in app.take_notifications_to(|pane, _| route(pane)) {
        inboxes.entry(id).or_default().notifications.push(n);
    }
    for (id, q) in app.take_questions_to(route) {
        inboxes.entry(id).or_default().questions.push(q);
    }
    for (id, q) in app.take_clash_questions_to(route) {
        inboxes.entry(id).or_default().clashes.push(q);
    }
    for (id, q) in app.take_secret_questions_to(route) {
        inboxes.entry(id).or_default().secrets.push(q);
    }
    for (id, f) in app.take_forms_to(route) {
        inboxes.entry(id).or_default().forms.push(f);
    }
    let report = app.pump_report();
    let mut panes = woken.panes;
    panes.extend(report.panes_changed.iter().copied());
    for (_, _, weak) in &views {
        if let Some(shell) = weak.upgrade() {
            shell.update(cx, |shell, _| panes.extend(shell.take_pumped()));
        }
    }
    let concerned: std::collections::HashSet<_> = {
        let ws = app.workspace.read();
        panes
            .iter()
            .filter_map(|p| ws.window_of(*p))
            .chain(woken.windows.iter().copied())
            .collect()
    };
    for (id, handle, weak) in views {
        let Some(shell) = weak.upgrade() else {
            continue;
        };
        if suspended(id, cx) {
            if let Some(inbox) = inboxes.remove(&id) {
                shell.update(cx, |shell, _| shell.inbox.take_in(inbox));
            }
            continue;
        }
        let _ = cx.update_window(handle, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                if let Some(inbox) = inboxes.remove(&id) {
                    shell.inbox.take_in(inbox);
                }
                if woken.all || concerned.contains(&id) || shell.has_to_sync() {
                    shell.sync_pumped(report.applied, window, cx);
                    cx.notify();
                }
            });
        });
    }
    report.backlog
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_shape_restores_both_pins_and_sizes_without_taking_over_the_host() {
        use crate::layout::Preview;
        use crate::session::Session;
        for sidebar in [false, true] {
            for preview in [false, true] {
                for edge in [Preview::Bottom, Preview::Right] {
                    let stored = Session {
                        pins: crate::panel_layout::Pins { sidebar, preview },
                        preview_at: edge,
                        sidebar_hidden: !sidebar,
                        preview,
                        properties_on: preview,
                        zoom: 48,
                        row_zoom: 24,
                        swimlanes_zoom: 176,
                        board_zoom: 28,
                        sidebar_width: 192.,
                        preview_width: 216.,
                        preview_height: 340.,
                        split: true,
                        ..Session::default()
                    };
                    let value = toml::Value::try_from(&stored).unwrap();
                    let saved = crate::session::from_value(value).unwrap();
                    let mut expected = stored;
                    expected.split = false;
                    assert_eq!(super::embedded_shape(saved), expected);
                }
            }
        }
    }

    #[test]
    fn embedded_swimlanes_register_preferences_and_session_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let app = skwir_core::App::new(skwir_core::app::AppConfig::ephemeral(tmp.path())).unwrap();
        super::prepare_embedded_app(&app);
        for key in [
            crate::settings::SWIMLANES_SHOW_PATHS_KEY,
            crate::settings::SWIMLANES_SCROLL_NAMES_KEY,
            crate::settings::SWIMLANES_SEARCH_EXPAND_KEY,
            crate::settings::SWIMLANES_GROUP_BY_FOLDER_KEY,
            crate::settings::SWIMLANES_FOLDER_MERGE_LEVEL_KEY,
            crate::settings::SWIMLANES_CARD_STYLE_KEY,
            crate::session::SESSION_KEY,
        ] {
            assert!(app.settings.spec(key).is_some(), "missing {key}");
        }
    }
}
