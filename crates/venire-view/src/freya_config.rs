//! Storage boundary for embedded Skwir.
//!
//! Embedded Skwir keeps its own writable `settings.toml` and `state.toml` under
//! `~/.freya/projects/skwir/` (or `$FREYA_HOME/projects/skwir/`), while reading
//! standalone Skwir's native `settings.toml` as a read-only fallback base:
//! - `settings.toml` (`~/.freya/projects/skwir/settings.toml`) — embedded-only read-write
//! - `base_settings_path` (`Settings::default_path()`)         — standalone fallback (read-only)
//! - `state.toml`    (`~/.freya/projects/skwir/state.toml`)    — embedded-only state overrides
//! - `base_state_path` (`Settings::default_state_path()`)      — standalone state fallback (read-only)
//! - `data.toml`     (`Settings::default_data_path()`)         — shared user data (bookmarks, tags)
//! - `cache_root`    (`Cache::default_root()`)                 — shared cache
use std::fs;
use std::path::PathBuf;

use skwir_core::app::AppConfig;
use skwir_core::cache::Cache;
use skwir_core::settings::Settings;

pub struct SkwirConfigPaths {
    pub freya_dir: PathBuf,
    pub freya_settings: PathBuf,
    pub freya_state: PathBuf,
    pub shared_settings: PathBuf,
    pub shared_state: Option<PathBuf>,
    pub shared_data: Option<PathBuf>,
    pub shared_cache: PathBuf,
}

pub(crate) fn freya_root() -> PathBuf {
    if let Some(custom) = std::env::var_os("FREYA_HOME")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".freya"))
        .unwrap_or_else(|| std::env::temp_dir().join(".freya"))
}

pub fn resolve_paths() -> SkwirConfigPaths {
    let freya_dir = freya_root().join("projects").join("skwir");
    let freya_settings = freya_dir.join("settings.toml");
    let freya_state = freya_dir.join("state.toml");

    let shared_settings = Settings::default_path();
    let shared_state = Settings::default_state_path();
    let shared_data = Settings::default_data_path();
    let shared_cache = Cache::default_root();

    SkwirConfigPaths {
        freya_dir,
        freya_settings,
        freya_state,
        shared_settings,
        shared_state,
        shared_data,
        shared_cache,
    }
}

/// Build an [`AppConfig`] that isolates embedded `settings.toml` and `state.toml`
/// under `~/.freya/projects/skwir/` (reading standalone `settings.toml` only as a
/// read-only base fallback), while sharing `data.toml` and `cache_root`.
pub fn embedded_app_config() -> AppConfig {
    let paths = resolve_paths();
    let _ = fs::create_dir_all(&paths.freya_dir);

    AppConfig {
        workers: std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4)),
        cache_root: paths.shared_cache,
        settings_path: Some(paths.freya_settings),
        data_path: paths.shared_data,
        state_path: Some(paths.freya_state),
        base_settings_path: Some(paths.shared_settings),
        base_state_path: paths.shared_state,
        base_data_path: None,
        ..AppConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_config_isolates_settings_and_state_with_readonly_base() {
        let cfg = embedded_app_config();
        let default = AppConfig::default();

        let settings = cfg.settings_path.expect("settings_path must be set");
        assert!(settings.ends_with(PathBuf::from(".freya/projects/skwir/settings.toml")));
        assert_ne!(Some(settings), default.settings_path);
        assert_eq!(cfg.base_settings_path, default.settings_path);

        assert_eq!(cfg.data_path, default.data_path);
        assert_eq!(cfg.cache_root, default.cache_root);
        assert_eq!(cfg.base_data_path, None);

        let state = cfg.state_path.expect("state_path must be set");
        assert!(state.ends_with(PathBuf::from(".freya/projects/skwir/state.toml")));
        assert_ne!(Some(state), default.state_path);
        assert_eq!(cfg.base_state_path, default.state_path);
    }
}
