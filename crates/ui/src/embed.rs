//! Co-window embedding API for mounting a full Skwir [`Shell`] inside a host
//! `gpui::Window` alongside other GPUI views (such as `nsh-platform-gpui`).
//!
//! Unlike [`crate::run`], which owns the process `gpui::Application`, top-level
//! windows, and [`crate::finishing`] lifecycle, [`mount_embedded_shell`] mounts
//! a [`Shell`] entity directly inside an existing `gpui::Window`. It keeps
//! Skwir's full core engine, views, commands, keymap, theme, and wake/pump
//! loop active while yielding window ownership, `rem_size`, backdrop styling,
//! and close/quit lifecycle to the host window.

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenEntryKind {
    /// Standard double-click or Enter activation (`force_enter` is true when Alt/Option is held).
    Default { force_enter: bool },
    /// Context menu action: open directly in Rossi Reader.
    OpenInReader,
    /// Context menu action: browse archive virtually via `archive:`.
    BrowseArchive,
    /// Context menu action: enter directory bypassing smart penetration.
    ForceEnterDir,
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
}

/// Host-supplied open-entry callback invoked when the user activates an entry
/// (`open`, or a Rossi context-menu command) inside an embedded Skwir shell.
pub type OpenEntryCallback =
    Rc<dyn Fn(&Location, OpenEntryKind, &mut Window, &mut gpui::App) -> OpenEntryOutcome>;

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
        self.shell.update(cx, |shell, cx| {
            shell.navigate_embedded(location, window, cx);
        });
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
        self.shell.update(cx, |shell, cx| {
            shell.leave(window, cx);
        });
    }
}

/// Register Skwir UI views, commands, suggestions, and settings packs on `app`
/// and start desktop style + font preloading. Safe to call once per `App`.
pub fn prepare_embedded_app(app: &Arc<App>) {
    skwir_core::scheduler::mark_window_thread(&app.scheduler);
    for spec in crate::views::specs() {
        app.registry.views.add("ui", spec);
    }
    crate::commands::declare_all(app);
    crate::suggestions::register(app);
    crate::settings_packs::register(app);
    crate::desktop_style::start(app);
    crate::fonts::read_ahead(app);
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
    prepare_embedded_app(&app);

    let (wake_tx, wake_rx) = flume::bounded::<()>(1);
    app.set_waker(Some(Arc::new(move || {
        crate::WAKES.fetch_add(1, std::sync::atomic::Ordering::Release);
        let _ = wake_tx.try_send(());
    })));

    let keymap = if options.install_keymap {
        crate::keymap::install(&app, skwir_core::keymap::user_bindings(&app.settings), cx)
    } else {
        crate::keymap::install(&app, Vec::new(), cx)
    };

    let typed = Arc::clone(&app);
    cx.observe_keystrokes(move |ev, _, _| {
        typed.note_input();
        tracing::trace!(keystroke = %crate::keymap::unparse(&ev.keystroke), "keystroke");
    })
    .detach();
    crate::glyphs::watch(&app, cx);

    let window_id = app.workspace.read().active_window_id();
    let initial = options.initial.or_else(|| {
        let has_location = app.workspace.read().active().location().is_some();
        if has_location {
            None
        } else {
            default_home_location()
        }
    });
    if let Some(loc) = initial {
        let pane_id = app.workspace.read().window(window_id).map_or_else(
            || app.workspace.read().active_id(),
            skwir_core::workspace::WindowTabs::active_pane,
        );
        if let Err(err) = app.navigate(pane_id, &loc) {
            tracing::warn!("embedded initial navigate failed: {err:#}");
        }
    }

    let work = Rc::new(RefCell::new(crate::work::Work::new(&app)));
    let start = Start {
        shape: None,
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

    // Wake/pump loop scoped to the host window: drains core events,
    // notifications, questions, proposals, and front requests into the
    // embedded Shell's inbox and triggers `sync_pumped` + `cx.notify()`.
    let loop_app = Arc::clone(&app);
    let loop_work = Rc::clone(&work);
    shell.update(cx, |_, cx| {
        cx.spawn_in(window, async move |this, cx| {
            while wake_rx.recv_async().await.is_ok() {
                let alive = this
                    .update_in(cx, |shell, window, cx| {
                        let mut inbox = Inbox::default();
                        let events = loop_app.executor.events().clone();
                        let watched = crate::work::Watched {
                            seen: crate::work::Seen::LookedAt,
                            notify: false,
                            keep_awake: false,
                        };
                        {
                            let mut w = loop_work.borrow_mut();
                            while let Ok(event) = events.try_recv() {
                                let taken = w.take(&loop_app, event, watched);
                                if !matches!(taken, crate::work::Taken::Nothing) {
                                    inbox.taken.push(taken);
                                }
                            }
                            w.sync_stopped(&loop_app);
                            w.settle(&loop_app);
                        }
                        let route_all =
                            |_: Option<skwir_core::workspace::PaneId>| Some(window_id);
                        let route_notif =
                            |_: Option<skwir_core::workspace::PaneId>, _: bool| Some(window_id);
                        for (_, n) in loop_app.take_notifications_to(route_notif) {
                            inbox.notifications.push(n);
                        }
                        for (_, q) in loop_app.take_questions_to(route_all) {
                            inbox.questions.push(q);
                        }
                        for (_, c) in loop_app.take_clash_questions_to(route_all) {
                            inbox.clashes.push(c);
                        }
                        for (_, s) in loop_app.take_secret_questions_to(route_all) {
                            inbox.secrets.push(s);
                        }
                        for (_, f) in loop_app.take_forms_to(route_all) {
                            inbox.forms.push(f);
                        }
                        inbox.proposals.extend(loop_app.take_proposals());
                        inbox.front.extend(loop_app.take_front_requests());

                        let _ = loop_app.take_woken();
                        let report = loop_app.pump_report();
                        shell.inbox.take_in(inbox);
                        shell.extend_pumped(&report.panes_changed);
                        shell.sync_pumped(report.applied, window, cx);
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    });

    // Kick an initial wake so the first directory listing pumps promptly.
    app.wake();

    EmbeddedHandle {
        shell,
        window_id,
        app,
    }
}
