//! Persistent centralized manifest and settings for `skwir-plugin-favorites`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use skwir_core::app::App;
use skwir_core::entry::{Entry, EntryId, EntryKind};
use skwir_core::fs::stat::stat_path;
use skwir_core::metadata::clean_tag;
use skwir_core::os_path::PathArg;
use skwir_core::scheduler::Priority;
use skwir_core::settings::{SettingSpec, page, section};
use skwir_core::words;
use skwir_core::{CancelToken, FileId};

/// Persisted list of favorite records in `data.toml`.
pub const ITEMS_SETTING: &str = "favorites.items";
/// Whether favoriting/unfavoriting mirrors a regular tag via `NotesStore`.
pub const MIRROR_TAG_ENABLED: &str = "favorites.mirror_tag_enabled";
/// The regular tag name mirrored when `favorites.mirror_tag_enabled` is on.
pub const MIRROR_TAG: &str = "favorites.mirror_tag";
/// Default mirror tag name.
pub const DEFAULT_MIRROR_TAG: &str = "favorite";

/// Platform-optional file identity (device + inode on Unix).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
}

impl FileIdentity {
    /// Read the file identity of `path` on platforms that expose one.
    #[cfg(unix)]
    pub fn of_path(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    #[cfg(not(unix))]
    pub fn of_path(_path: &Path) -> Option<Self> {
        None
    }
}

/// One persisted favorite record stored under `favorites.items` in `data.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FavoriteRecord {
    pub path: PathBuf,
    pub added_at: i64,
    pub file_id: Option<FileIdentity>,
}

impl FavoriteRecord {
    fn to_toml(&self) -> Option<toml::Value> {
        let mut table = toml::Table::new();
        table.insert(
            "path".into(),
            toml::Value::try_from(PathArg::from(self.path.as_path())).ok()?,
        );
        table.insert("added_at".into(), toml::Value::Integer(self.added_at));
        if let Some(fid) = self.file_id {
            // Store as decimal strings to avoid i64 overflow for high-bit u64 inodes/devices.
            table.insert("dev".into(), toml::Value::String(fid.dev.to_string()));
            table.insert("ino".into(), toml::Value::String(fid.ino.to_string()));
        }
        Some(toml::Value::Table(table))
    }

    fn from_toml(value: &toml::Value) -> Option<Self> {
        let table = value.as_table()?;
        let path_val = table.get("path")?.clone();
        let path: PathArg = path_val.try_into().ok()?;
        let path = path.into_inner();
        if path.as_os_str().is_empty() {
            return None;
        }
        let added_at = table
            .get("added_at")
            .and_then(toml::Value::as_integer)
            .unwrap_or(0);
        let parse_u64 = |key: &str| -> Option<u64> {
            match table.get(key)? {
                toml::Value::String(s) => s.parse().ok(),
                toml::Value::Integer(n) => u64::try_from(*n).ok(),
                _ => None,
            }
        };
        let file_id = match (parse_u64("dev"), parse_u64("ino")) {
            (Some(dev), Some(ino)) => Some(FileIdentity { dev, ino }),
            _ => None,
        };
        Some(Self {
            path,
            added_at,
            file_id,
        })
    }
}

/// One favorite item in memory and in `favorites.list` JSON output.
#[derive(Clone, Debug, serde::Serialize)]
pub struct FavoriteItem {
    pub id: EntryId,
    #[serde(with = "skwir_core::os_path")]
    pub path: PathBuf,
    #[serde(with = "skwir_core::os_path")]
    pub name: OsString,
    pub added_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<FileIdentity>,
    pub offline: bool,
    /// As the listing it came from knew it; a stat refines it.
    #[serde(skip)]
    pub kind: EntryKind,
}

impl FavoriteItem {
    /// Build a runtime item from a persisted record without blocking on deep metadata.
    pub fn from_record(record: FavoriteRecord) -> Self {
        let name = display_name(&record.path);
        let offline = !record.path.exists() && is_unmounted_volume(&record.path);
        let (id, kind, file_id) = if let Some(entry) = stat_path(&record.path) {
            let fid = FileIdentity::of_path(&record.path).or(record.file_id);
            (entry.id, entry.kind, fid)
        } else {
            let fid = record.file_id;
            let base = fid.map_or(FileId::new(0, 0), |f| FileId::new(f.dev, f.ino));
            (
                EntryId::at_path(base, &record.path),
                EntryKind::Unknown,
                fid,
            )
        };
        Self {
            id,
            path: record.path,
            name,
            added_at: record.added_at,
            file_id,
            offline,
            kind,
        }
    }

    pub fn to_record(&self) -> FavoriteRecord {
        FavoriteRecord {
            path: self.path.clone(),
            added_at: self.added_at,
            file_id: self.file_id,
        }
    }

    pub fn entry(&self) -> Entry {
        Entry::new(self.id, self.name.clone(), self.kind)
    }
}

/// Current Unix timestamp in seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// Display name of a favorited path (falls back to full path for drive/root paths).
pub fn display_name(path: &Path) -> OsString {
    path.file_name()
        .map_or_else(|| path.as_os_str().to_owned(), ToOwned::to_owned)
}

/// Declare the favorites plugin's settings and data store entries.
pub fn declare_settings(app: &App) {
    app.settings.declare(SettingSpec::data(
        ITEMS_SETTING,
        words!(favorites_items_data = "The user's favorite files and folders, in insertion order"),
        toml::Value::Array(Vec::new()),
    ));
    app.settings.declare(
        SettingSpec::toggle(
            MIRROR_TAG_ENABLED,
            words!(favorites_mirror_tag_enabled = "Mirror favorites to a tag"),
            (
                words!(
                    favorites_mirror_tag_enabled_description =
                        "Also add or remove a regular tag when you favorite or unfavorite a file."
                ),
                words!(
                    favorites_mirror_tag_enabled_description_more =
                        "Tags are written through all enabled note stores (such as TagSpaces sidecars or Finder tags), so favorites travel with files across devices. Read-only files and archive members stay in the centralized list without failing.",
                    note = "What a setting's description says after its first sentence, in its tooltip."
                ),
            ),
            true,
        )
        .page(page::NOTES)
        .section(section::TAGS),
    );
    app.settings.declare(
        SettingSpec::text(
            MIRROR_TAG,
            words!(favorites_mirror_tag = "Favorite mirror tag"),
            words!(
                favorites_mirror_tag_description =
                    "The tag name kept in sync with your favorites when mirroring is enabled."
            ),
            DEFAULT_MIRROR_TAG,
        )
        .under(MIRROR_TAG_ENABLED)
        .page(page::NOTES)
        .section(section::TAGS),
    );
}

/// The active normalized mirror tag, or `None` when mirroring is disabled or blank.
pub fn active_mirror_tag(app: &App) -> Option<String> {
    let enabled = app.settings.get::<bool>(MIRROR_TAG_ENABLED).unwrap_or(true);
    if !enabled {
        return None;
    }
    let raw = app
        .settings
        .get::<String>(MIRROR_TAG)
        .unwrap_or_else(|| DEFAULT_MIRROR_TAG.to_owned());
    let cleaned = clean_tag(&raw);
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Load persisted favorite records from `data.toml` via `app.settings`.
pub fn load_records(app: &App) -> Vec<FavoriteRecord> {
    let Some(toml::Value::Array(array)) = app.settings.get::<toml::Value>(ITEMS_SETTING) else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(array.len());
    for value in &array {
        if let Some(record) = FavoriteRecord::from_toml(value) {
            let key = skwir_core::os_path::as_compared(&record.path).into_owned();
            if seen.insert(key) {
                out.push(record);
            }
        }
    }
    out
}

/// Persist `records` to `data.toml` via `app.settings`.
///
/// Updates in-memory settings immediately and writes to disk on a worker when
/// invoked from the window thread, or synchronously in headless/CLI/test mode.
pub fn save_records(app: &App, records: &[FavoriteRecord], lifetime: &CancelToken) {
    let array: Vec<toml::Value> = records.iter().filter_map(FavoriteRecord::to_toml).collect();
    app.settings.set(ITEMS_SETTING, toml::Value::Array(array));
    let weak = app.weak();
    let persist = move || {
        let Some(app) = weak.upgrade() else { return };
        if let Err(error) = app.settings.save() {
            tracing::warn!(%error, "favorites: could not save favorites.items");
        }
    };
    if skwir_core::scheduler::on_window_thread() {
        app.scheduler.spawn(
            Priority::Normal,
            "favorites.save",
            lifetime.child(),
            persist,
        );
    } else {
        persist();
    }
}

/// Whether `path` lies inside an external volume or drive root that is not
/// currently mounted. Such entries are preserved as offline rather than purged.
pub fn is_unmounted_volume(path: &Path) -> bool {
    volume_mount_root(path).is_some_and(|root| !root.exists())
}

/// The mount root of an external/removable volume containing `path`, if `path`
/// targets a platform-standard external mount prefix.
pub fn volume_mount_root(path: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut comps = path.components();
        if comps.next() == Some(std::path::Component::RootDir)
            && comps.next().and_then(|c| c.as_os_str().to_str()) == Some("Volumes")
            && let Some(vol) = comps.next()
        {
            return Some(PathBuf::from("/Volumes").join(vol.as_os_str()));
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        let mut comps = path.components();
        if comps.next() != Some(std::path::Component::RootDir) {
            return None;
        }
        let first = comps.next()?.as_os_str().to_str()?;
        match first {
            "mnt" => {
                let vol = comps.next()?;
                Some(PathBuf::from("/mnt").join(vol.as_os_str()))
            }
            "media" => {
                let user = comps.next()?;
                let vol = comps.next()?;
                Some(
                    PathBuf::from("/media")
                        .join(user.as_os_str())
                        .join(vol.as_os_str()),
                )
            }
            "run" => {
                if comps.next()?.as_os_str().to_str()? != "media" {
                    return None;
                }
                let user = comps.next()?;
                let vol = comps.next()?;
                Some(
                    PathBuf::from("/run/media")
                        .join(user.as_os_str())
                        .join(vol.as_os_str()),
                )
            }
            _ => None,
        }
    }
    #[cfg(windows)]
    {
        let mut comps = path.components();
        if let Some(std::path::Component::Prefix(prefix)) = comps.next() {
            let mut root = PathBuf::from(prefix.as_os_str());
            root.push(std::path::MAIN_SEPARATOR_STR);
            return Some(root);
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = path;
        None
    }
}
