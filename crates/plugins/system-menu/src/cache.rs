//! Async cache, lock-free toggle mirror, scan throttling, and macOS settings
//! declarations for `skwir-plugin-system-menu`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::{Mutex, RwLock};
use skwir_core::app::App;
use skwir_core::cancel::CancelToken;
use skwir_core::scheduler::Priority;
use skwir_core::settings::{SettingSpec, page};
use skwir_core::words;

use crate::{macos_services, menumate};

/// Master toggle for all macOS extension context-menu items.
pub const SETTING_MACOS_EXTENSIONS: &str = "system_menu.macos_extensions";
/// Sub-toggle for `MenuMate` actions & extension packs.
pub const SETTING_MENUMATE: &str = "system_menu.menumate";
/// Sub-toggle for macOS Automator Quick Actions (`.workflow`).
pub const SETTING_QUICK_ACTIONS: &str = "system_menu.quick_actions";
/// Sub-toggle for native Share picker and `AirDrop`.
pub const SETTING_SHARE: &str = "system_menu.share";

/// Minimum interval between background filesystem rescans triggered by
/// right-click menu opens.
pub const RIGHT_CLICK_SCAN_COOLDOWN_MS: u64 = 8_000;

/// Minimum interval between background filesystem rescans triggered by window
/// focus (`on_looked_at`).
pub const LOOKED_AT_SCAN_COOLDOWN_MS: u64 = 2_000;

pub fn monotonic_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let elapsed = EPOCH.get_or_init(Instant::now).elapsed().as_millis();
    // Always >= 1 so 0 can represent "never scanned".
    u64::try_from(elapsed).unwrap_or(u64::MAX).saturating_add(1)
}

/// Lock-free mirror of the macOS extension menu toggles for instant UI-thread
/// reads without touching `app.settings`.
#[derive(Debug)]
pub struct ExtensionFlags {
    master: AtomicBool,
    menumate: AtomicBool,
    quick_actions: AtomicBool,
    share: AtomicBool,
}

impl Default for ExtensionFlags {
    fn default() -> Self {
        Self {
            master: AtomicBool::new(true),
            menumate: AtomicBool::new(true),
            quick_actions: AtomicBool::new(true),
            share: AtomicBool::new(true),
        }
    }
}

impl ExtensionFlags {
    pub fn sync_from(&self, app: &App) {
        let master = app
            .settings
            .get::<bool>(SETTING_MACOS_EXTENSIONS)
            .unwrap_or(true);
        let menumate = app.settings.get::<bool>(SETTING_MENUMATE).unwrap_or(true);
        let quick_actions = app
            .settings
            .get::<bool>(SETTING_QUICK_ACTIONS)
            .unwrap_or(true);
        let share = app.settings.get::<bool>(SETTING_SHARE).unwrap_or(true);

        self.master.store(master, Ordering::Release);
        self.menumate.store(menumate, Ordering::Release);
        self.quick_actions.store(quick_actions, Ordering::Release);
        self.share.store(share, Ordering::Release);
    }

    pub fn snapshot(&self) -> (bool, bool, bool, bool) {
        let master = self.master.load(Ordering::Acquire);
        if !master {
            return (false, false, false, false);
        }
        (
            true,
            self.menumate.load(Ordering::Acquire),
            self.quick_actions.load(Ordering::Acquire),
            self.share.load(Ordering::Acquire),
        )
    }
}

/// RAII guard ensuring `refreshing` is always cleared even if a worker exits
/// early or panics.
struct RefreshGuard<'a>(&'a AtomicBool);

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Default)]
pub struct Cache {
    pub flags: ExtensionFlags,
    pub menumate: RwLock<Arc<menumate::MenuMateCatalog>>,
    pub quick_actions: RwLock<Arc<macos_services::QuickActionCatalog>>,
    pub menumate_loaded: AtomicBool,
    pub quick_actions_loaded: AtomicBool,
    pub refreshing: AtomicBool,
    pub last_scan_ms: AtomicU64,
    pub revision: Arc<AtomicU64>,
    pub lifetime: Mutex<Option<CancelToken>>,
}

impl Cache {
    pub fn needs_initial_scan(&self, want_mm: bool, want_qa: bool) -> bool {
        (want_mm && !self.menumate_loaded.load(Ordering::Acquire))
            || (want_qa && !self.quick_actions_loaded.load(Ordering::Acquire))
    }

    /// Spawn a background scan if enabled and either `cooldown_ms == 0` or the
    /// cooldown since the last scan has elapsed. Never blocks the caller.
    pub fn schedule_refresh(self: &Arc<Self>, app: &App, cooldown_ms: u64) {
        if !cfg!(target_os = "macos") {
            return;
        }
        let (master, want_mm, want_qa, _) = self.flags.snapshot();
        if !master || (!want_mm && !want_qa) {
            return;
        }
        let now = monotonic_ms();
        let force = cooldown_ms == 0 || self.needs_initial_scan(want_mm, want_qa);
        if !force {
            let last = self.last_scan_ms.load(Ordering::Acquire);
            if last != 0 && now.saturating_sub(last) < cooldown_ms {
                return;
            }
        }
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        self.last_scan_ms.store(now, Ordering::Release);

        let token = self
            .lifetime
            .lock()
            .get_or_insert_with(|| app.lifetime().child())
            .clone();
        let cache = Arc::clone(self);
        let wake = app.waker_handle();
        let job = token.clone();
        app.scheduler
            .spawn(Priority::Background, "system_menu.scan", token, move || {
                let _guard = RefreshGuard(&cache.refreshing);
                let mut changed = false;

                let (master_now, scan_mm, scan_qa, _) = cache.flags.snapshot();
                if !master_now || job.is_cancelled() {
                    return;
                }

                if scan_mm {
                    if let Some(root) = menumate::default_data_dir() {
                        let current_stamp = menumate::directory_stamp(&root);
                        let need_reload = {
                            let snap = Arc::clone(&*cache.menumate.read());
                            !cache.menumate_loaded.load(Ordering::Acquire)
                                || snap.stamp != current_stamp
                                || snap.root.as_deref() != Some(root.as_path())
                        };
                        if need_reload && !job.is_cancelled() {
                            let loaded = Arc::new(menumate::load_from_dir(&root));
                            if !job.is_cancelled() {
                                *cache.menumate.write() = loaded;
                                cache.menumate_loaded.store(true, Ordering::Release);
                                changed = true;
                            }
                        } else {
                            cache.menumate_loaded.store(true, Ordering::Release);
                        }
                    } else {
                        cache.menumate_loaded.store(true, Ordering::Release);
                    }
                }

                if scan_qa && !job.is_cancelled() {
                    let dirs = macos_services::service_dirs();
                    let qa_stamp = macos_services::service_dirs_stamp(&dirs);
                    let need_qa = {
                        let snap = Arc::clone(&*cache.quick_actions.read());
                        !cache.quick_actions_loaded.load(Ordering::Acquire)
                            || snap.stamp != qa_stamp
                    };
                    if need_qa && !job.is_cancelled() {
                        let loaded = Arc::new(macos_services::scan_quick_actions(&dirs));
                        if !job.is_cancelled() {
                            *cache.quick_actions.write() = loaded;
                            cache.quick_actions_loaded.store(true, Ordering::Release);
                            changed = true;
                        }
                    } else {
                        cache.quick_actions_loaded.store(true, Ordering::Release);
                    }
                }

                cache.last_scan_ms.store(monotonic_ms(), Ordering::Release);
                if changed && !job.is_cancelled() {
                    cache.revision.fetch_add(1, Ordering::AcqRel);
                    wake();
                }
            });
    }

    pub fn cancel_inflight(&self, app: &App) {
        let next = app.lifetime().child();
        if let Some(prev) = self.lifetime.lock().replace(next) {
            prev.cancel();
        }
    }
}

pub fn declare_macos_settings(app: &App) {
    let section_id = "macos_extensions";
    let section_title =
        words!(system_menu_section_macos_extensions = "macOS Extension Context Menu");

    app.settings.declare(
        SettingSpec::toggle(
            SETTING_MACOS_EXTENSIONS,
            words!(system_menu_setting_macos_extensions = "Enable macOS extension context menu"),
            words!(
                system_menu_setting_macos_extensions_description = "Show MenuMate, system Quick Actions, and Share / AirDrop in the context menu; loads asynchronously without blocking and skips scanning when off."
            ),
            true,
        )
        .page(page::CUSTOM_ACTIONS)
        .section_of(section_id, section_title.clone()),
    );

    app.settings.declare(
        SettingSpec::toggle(
            SETTING_MENUMATE,
            words!(system_menu_setting_menumate = "Show MenuMate actions"),
            words!(
                system_menu_setting_menumate_description = "Asynchronously load enabled top-level actions and packs from ~/Library/Application Support/MenuMate."
            ),
            true,
        )
        .page(page::CUSTOM_ACTIONS)
        .section_of(section_id, section_title.clone())
        .under(SETTING_MACOS_EXTENSIONS),
    );

    app.settings.declare(
        SettingSpec::toggle(
            SETTING_QUICK_ACTIONS,
            words!(system_menu_setting_quick_actions = "Show system Quick Actions"),
            words!(
                system_menu_setting_quick_actions_description = "Asynchronously scan Automator Quick Actions (.workflow) and filter by file type."
            ),
            true,
        )
        .page(page::CUSTOM_ACTIONS)
        .section_of(section_id, section_title.clone())
        .under(SETTING_MACOS_EXTENSIONS),
    );

    app.settings.declare(
        SettingSpec::toggle(
            SETTING_SHARE,
            words!(system_menu_setting_share = "Show Share and AirDrop"),
            words!(
                system_menu_setting_share_description =
                    "Provide the native macOS Share sheet and AirDrop in the file context menu."
            ),
            true,
        )
        .page(page::CUSTOM_ACTIONS)
        .section_of(section_id, section_title)
        .under(SETTING_MACOS_EXTENSIONS),
    );
}
