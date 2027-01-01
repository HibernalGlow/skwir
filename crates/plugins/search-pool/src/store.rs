//! SQLite-backed local search preset & incremental result pool store.
//!
//! Adapted from Ptilo's `local_pool_repo.rs` pattern: presets, materialized
//! item snapshots, preset-to-item membership edges, per-directory `mtime`
//! watermarks, and incremental archive-member indexes live in a single WAL
//! SQLite database so opening a saved preset is instantaneous and refreshes
//! only touch changed directories or changed archives.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

mod summary;

/// A saved incremental search preset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchPreset {
    pub preset_id: String,
    pub name: String,
    pub root_path: PathBuf,
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub name_contains: String,
    pub extensions: Vec<String>,
    pub include_hidden: bool,
    pub last_refresh_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A materialized local file snapshot cached in the pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolItem {
    pub path: PathBuf,
    pub dir_path: PathBuf,
    pub file_name: String,
    pub kind: String,
    pub size: i64,
    pub mtime_secs: i64,
    pub tags: Vec<String>,
}

/// An indexed image member inside an archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveMember {
    pub member_index: u64,
    pub member_path: String,
    pub page_num: u32,
    pub file_name: String,
    pub tags: Vec<String>,
}

/// A matched page inside an archive for a specific search preset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveHit {
    pub archive_path: PathBuf,
    pub member_index: u64,
    pub member_path: String,
    pub page_num: u32,
}

/// A preset paired with its current pool count and representative filenames.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetSummary {
    pub preset: SearchPreset,
    pub item_count: usize,
    pub sample_names: Vec<String>,
}

/// The last opened file and pane sort state recorded for a search preset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetResume {
    pub preset_id: String,
    pub path: PathBuf,
    pub file_name: String,
    pub sort_key: String,
    pub sort_ascending: bool,
    pub folders_first: bool,
    pub group_by: Option<String>,
    pub group_ascending: bool,
    pub opened_at: i64,
}

impl PresetSummary {
    /// Human-readable preview text for sidebar tooltips.
    pub fn preview_text(&self) -> Option<String> {
        let mut lines = Vec::new();
        let mut criteria = Vec::new();
        if !self.preset.include_tags.is_empty() {
            criteria.push(format!("标签: {}", self.preset.include_tags.join(", ")));
        }
        if !self.preset.exclude_tags.is_empty() {
            criteria.push(format!("排除: {}", self.preset.exclude_tags.join(", ")));
        }
        if !self.preset.name_contains.trim().is_empty() {
            criteria.push(format!("名称: {}", self.preset.name_contains.trim()));
        }
        if !self.preset.extensions.is_empty() {
            criteria.push(format!("扩展名: {}", self.preset.extensions.join(", ")));
        }
        if !criteria.is_empty() {
            lines.push(criteria.join(" · "));
        }
        if self.item_count == 0 {
            lines.push("0 项（等待或刷新增量池）".to_owned());
        } else if self.sample_names.is_empty() {
            lines.push(format!("{} 项", self.item_count));
        } else {
            let suffix = if self.item_count > self.sample_names.len() {
                "…"
            } else {
                ""
            };
            lines.push(format!(
                "{} 项 · {}{suffix}",
                self.item_count,
                self.sample_names.join("、")
            ));
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

/// Thread-safe SQLite store for search presets and their materialized pools.
pub struct PoolStore {
    conn: Mutex<Connection>,
}

impl PoolStore {
    /// Open or create a persistent SQLite pool database at `path`.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create pool dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open search pool sqlite {}", path.display()))?;
        Self::init(conn)
    }

    /// Open an in-memory SQLite pool database (for ephemeral apps and tests).
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory search pool sqlite")?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> anyhow::Result<Self> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS search_presets (
                preset_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                root_path TEXT NOT NULL,
                include_tags_json TEXT NOT NULL DEFAULT '[]',
                exclude_tags_json TEXT NOT NULL DEFAULT '[]',
                name_contains TEXT NOT NULL DEFAULT '',
                ext_csv TEXT NOT NULL DEFAULT '',
                include_hidden INTEGER NOT NULL DEFAULT 0,
                last_refresh_at INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS pool_items (
                path TEXT PRIMARY KEY,
                dir_path TEXT NOT NULL,
                file_name TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'file',
                size INTEGER NOT NULL DEFAULT 0,
                mtime_secs INTEGER NOT NULL DEFAULT 0,
                tags_json TEXT NOT NULL DEFAULT '[]',
                updated_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS pool_preset_items (
                preset_id TEXT NOT NULL,
                path TEXT NOT NULL,
                linked_at INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (preset_id, path),
                FOREIGN KEY (preset_id) REFERENCES search_presets(preset_id) ON DELETE CASCADE,
                FOREIGN KEY (path) REFERENCES pool_items(path) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS pool_dir_watermarks (
                preset_id TEXT NOT NULL,
                dir_path TEXT NOT NULL,
                dir_mtime_secs INTEGER NOT NULL DEFAULT 0,
                scanned_at INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (preset_id, dir_path),
                FOREIGN KEY (preset_id) REFERENCES search_presets(preset_id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS pool_archive_watermarks (
                archive_path TEXT PRIMARY KEY,
                mtime_secs INTEGER NOT NULL DEFAULT 0,
                size INTEGER NOT NULL DEFAULT 0,
                page_count INTEGER NOT NULL DEFAULT 0,
                scanned_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS pool_archive_members (
                archive_path TEXT NOT NULL,
                member_index INTEGER NOT NULL,
                member_path TEXT NOT NULL,
                page_num INTEGER NOT NULL,
                file_name TEXT NOT NULL,
                tags_json TEXT NOT NULL DEFAULT '[]',
                PRIMARY KEY (archive_path, member_index)
            );

            CREATE TABLE IF NOT EXISTS pool_preset_archive_hits (
                preset_id TEXT NOT NULL,
                archive_path TEXT NOT NULL,
                member_index INTEGER NOT NULL,
                member_path TEXT NOT NULL,
                page_num INTEGER NOT NULL,
                hit_rank INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (preset_id, archive_path, member_index),
                FOREIGN KEY (preset_id) REFERENCES search_presets(preset_id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS pool_preset_resume (
                preset_id TEXT PRIMARY KEY,
                path TEXT NOT NULL,
                file_name TEXT NOT NULL,
                sort_key TEXT NOT NULL,
                sort_ascending INTEGER NOT NULL DEFAULT 1,
                folders_first INTEGER NOT NULL DEFAULT 1,
                group_by TEXT,
                group_ascending INTEGER NOT NULL DEFAULT 1,
                opened_at INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY (preset_id) REFERENCES search_presets(preset_id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS location_resume (
                location_key TEXT PRIMARY KEY,
                path TEXT NOT NULL,
                file_name TEXT NOT NULL,
                sort_key TEXT NOT NULL,
                sort_ascending INTEGER NOT NULL DEFAULT 1,
                folders_first INTEGER NOT NULL DEFAULT 1,
                group_by TEXT,
                group_ascending INTEGER NOT NULL DEFAULT 1,
                opened_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_pool_items_dir ON pool_items(dir_path);
            CREATE INDEX IF NOT EXISTS idx_pool_preset_items_preset ON pool_preset_items(preset_id, linked_at DESC);
            CREATE INDEX IF NOT EXISTS idx_pool_preset_items_path ON pool_preset_items(path);
            CREATE INDEX IF NOT EXISTS idx_pool_archive_members_path ON pool_archive_members(archive_path, page_num);
            CREATE INDEX IF NOT EXISTS idx_pool_preset_archive_hits_lookup ON pool_preset_archive_hits(preset_id, archive_path, hit_rank);
            ",
        )
        .context("initialize search pool schema")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn upsert_preset(&self, preset: &SearchPreset) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        let now = now_secs();
        let created = if preset.created_at > 0 {
            preset.created_at
        } else {
            now
        };
        let include_json = serde_json::to_string(&preset.include_tags)?;
        let exclude_json = serde_json::to_string(&preset.exclude_tags)?;
        let ext_csv = preset.extensions.join(",");
        conn.execute(
            "
            INSERT INTO search_presets (
                preset_id, name, root_path, include_tags_json, exclude_tags_json,
                name_contains, ext_csv, include_hidden, last_refresh_at, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(preset_id) DO UPDATE SET
                name = excluded.name,
                root_path = excluded.root_path,
                include_tags_json = excluded.include_tags_json,
                exclude_tags_json = excluded.exclude_tags_json,
                name_contains = excluded.name_contains,
                ext_csv = excluded.ext_csv,
                include_hidden = excluded.include_hidden,
                updated_at = excluded.updated_at
            ",
            params![
                preset.preset_id,
                preset.name,
                path_to_str(&preset.root_path),
                include_json,
                exclude_json,
                preset.name_contains,
                ext_csv,
                i64::from(preset.include_hidden),
                preset.last_refresh_at,
                created,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn get_preset(&self, preset_id: &str) -> anyhow::Result<Option<SearchPreset>> {
        let conn = self.conn.lock();
        conn.query_row(
            "
            SELECT preset_id, name, root_path, include_tags_json, exclude_tags_json,
                   name_contains, ext_csv, include_hidden, last_refresh_at, created_at, updated_at
            FROM search_presets
            WHERE preset_id = ?1
            ",
            params![preset_id],
            row_to_preset,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_presets(&self) -> anyhow::Result<Vec<SearchPreset>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "
            SELECT preset_id, name, root_path, include_tags_json, exclude_tags_json,
                   name_contains, ext_csv, include_hidden, last_refresh_at, created_at, updated_at
            FROM search_presets
            ORDER BY created_at ASC, name ASC
            ",
        )?;
        let rows = stmt
            .query_map([], row_to_preset)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_preset_summaries(&self, sample_limit: usize) -> anyhow::Result<Vec<PresetSummary>> {
        let presets = self.list_presets()?;
        let conn = self.conn.lock();
        let mut count_stmt =
            conn.prepare("SELECT COUNT(*) FROM pool_preset_items WHERE preset_id = ?1")?;
        let mut sample_stmt = conn.prepare(
            "
            SELECT i.file_name
            FROM pool_preset_items p
            JOIN pool_items i ON i.path = p.path
            WHERE p.preset_id = ?1
            ORDER BY i.mtime_secs DESC, i.file_name ASC
            LIMIT ?2
            ",
        )?;
        let mut out = Vec::with_capacity(presets.len());
        let limit = i64::try_from(sample_limit).unwrap_or(4);
        for preset in presets {
            let count: i64 = count_stmt.query_row(params![&preset.preset_id], |r| r.get(0))?;
            let samples: Vec<String> = sample_stmt
                .query_map(params![&preset.preset_id, limit], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            out.push(PresetSummary {
                preset,
                item_count: usize::try_from(count.max(0)).unwrap_or(0),
                sample_names: samples,
            });
        }
        Ok(out)
    }

    pub fn rename_preset(&self, preset_id: &str, name: &str) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "UPDATE search_presets SET name = ?1, updated_at = ?2 WHERE preset_id = ?3",
            params![name, now_secs(), preset_id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_preset(&self, preset_id: &str) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "DELETE FROM search_presets WHERE preset_id = ?1",
            params![preset_id],
        )?;
        tx.execute(
            "DELETE FROM pool_items WHERE path NOT IN (SELECT DISTINCT path FROM pool_preset_items)",
            [],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn mark_refreshed(&self, preset_id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        let now = now_secs();
        conn.execute(
            "UPDATE search_presets SET last_refresh_at = ?1, updated_at = ?1 WHERE preset_id = ?2",
            params![now, preset_id],
        )?;
        Ok(())
    }

    pub fn preset_paths(&self, preset_id: &str) -> anyhow::Result<Vec<PathBuf>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "
            SELECT i.path
            FROM pool_preset_items p
            JOIN pool_items i ON i.path = p.path
            WHERE p.preset_id = ?1
            ORDER BY i.mtime_secs DESC, i.file_name ASC
            ",
        )?;
        let rows = stmt
            .query_map(params![preset_id], |r| {
                let s: String = r.get(0)?;
                Ok(PathBuf::from(s))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn dir_watermarks(&self, preset_id: &str) -> anyhow::Result<HashMap<PathBuf, i64>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT dir_path, dir_mtime_secs FROM pool_dir_watermarks WHERE preset_id = ?1",
        )?;
        let mut map = HashMap::new();
        let rows = stmt.query_map(params![preset_id], |r| {
            let dir: String = r.get(0)?;
            let mtime: i64 = r.get(1)?;
            Ok((PathBuf::from(dir), mtime))
        })?;
        for row in rows {
            let (dir, mtime) = row?;
            map.insert(dir, mtime);
        }
        Ok(map)
    }

    /// Read `(mtime_secs, size)` watermark for an indexed archive.
    pub fn archive_watermark(&self, archive_path: &Path) -> anyhow::Result<Option<(i64, i64)>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT mtime_secs, size FROM pool_archive_watermarks WHERE archive_path = ?1",
            params![path_to_str(archive_path)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Atomically replace an archive's cached image members and update its watermark.
    pub fn replace_archive_members(
        &self,
        archive_path: &Path,
        mtime_secs: i64,
        size: i64,
        members: &[ArchiveMember],
    ) -> anyhow::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let arch_str = path_to_str(archive_path);
        let now = now_secs();
        tx.execute(
            "DELETE FROM pool_archive_members WHERE archive_path = ?1",
            params![&arch_str],
        )?;
        for m in members {
            let tags_json = serde_json::to_string(&m.tags)?;
            tx.execute(
                "
                INSERT INTO pool_archive_members (
                    archive_path, member_index, member_path, page_num, file_name, tags_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ",
                params![
                    &arch_str,
                    i64::try_from(m.member_index).unwrap_or(0),
                    &m.member_path,
                    i64::from(m.page_num),
                    &m.file_name,
                    tags_json,
                ],
            )?;
        }
        tx.execute(
            "
            INSERT INTO pool_archive_watermarks (archive_path, mtime_secs, size, page_count, scanned_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(archive_path) DO UPDATE SET
                mtime_secs = excluded.mtime_secs,
                size = excluded.size,
                page_count = excluded.page_count,
                scanned_at = excluded.scanned_at
            ",
            params![
                &arch_str,
                mtime_secs,
                size,
                i64::try_from(members.len()).unwrap_or(0),
                now,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Load cached image members for an archive in page order.
    pub fn archive_members(&self, archive_path: &Path) -> anyhow::Result<Vec<ArchiveMember>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "
            SELECT member_index, member_path, page_num, file_name, tags_json
            FROM pool_archive_members
            WHERE archive_path = ?1
            ORDER BY page_num ASC
            ",
        )?;
        let rows = stmt
            .query_map(params![path_to_str(archive_path)], |r| {
                let idx: i64 = r.get(0)?;
                let page: i64 = r.get(2)?;
                let tags_json: String = r.get(4)?;
                Ok(ArchiveMember {
                    member_index: u64::try_from(idx.max(0)).unwrap_or(0),
                    member_path: r.get(1)?,
                    page_num: u32::try_from(page.max(1)).unwrap_or(1),
                    file_name: r.get(3)?,
                    tags: serde_json::from_str(&tags_json).unwrap_or_default(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Replace all archive hits for `(preset_id, archive_path)`.
    pub fn replace_preset_archive_hits(
        &self,
        preset_id: &str,
        archive_path: &Path,
        hits: &[ArchiveHit],
    ) -> anyhow::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let arch_str = path_to_str(archive_path);
        tx.execute(
            "DELETE FROM pool_preset_archive_hits WHERE preset_id = ?1 AND archive_path = ?2",
            params![preset_id, &arch_str],
        )?;
        for (rank, hit) in hits.iter().enumerate() {
            tx.execute(
                "
                INSERT INTO pool_preset_archive_hits (
                    preset_id, archive_path, member_index, member_path, page_num, hit_rank
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ",
                params![
                    preset_id,
                    &arch_str,
                    i64::try_from(hit.member_index).unwrap_or(0),
                    &hit.member_path,
                    i64::from(hit.page_num),
                    i64::try_from(rank).unwrap_or(0),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Return all archive hits for `preset_id` grouped by archive path.
    pub fn preset_archive_hits(
        &self,
        preset_id: &str,
    ) -> anyhow::Result<HashMap<PathBuf, Vec<ArchiveHit>>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "
            SELECT archive_path, member_index, member_path, page_num
            FROM pool_preset_archive_hits
            WHERE preset_id = ?1
            ORDER BY archive_path ASC, hit_rank ASC, page_num ASC
            ",
        )?;
        let mut map: HashMap<PathBuf, Vec<ArchiveHit>> = HashMap::new();
        let rows = stmt.query_map(params![preset_id], |r| {
            let arch = PathBuf::from(r.get::<_, String>(0)?);
            let idx: i64 = r.get(1)?;
            let page: i64 = r.get(3)?;
            Ok(ArchiveHit {
                archive_path: arch,
                member_index: u64::try_from(idx.max(0)).unwrap_or(0),
                member_path: r.get(2)?,
                page_num: u32::try_from(page.max(1)).unwrap_or(1),
            })
        })?;
        for row in rows {
            let hit = row?;
            map.entry(hit.archive_path.clone()).or_default().push(hit);
        }
        Ok(map)
    }

    /// Return ordered archive hits for a single `(preset_id, archive_path)`.
    pub fn preset_archive_hits_for(
        &self,
        preset_id: &str,
        archive_path: &Path,
    ) -> anyhow::Result<Vec<ArchiveHit>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "
            SELECT archive_path, member_index, member_path, page_num
            FROM pool_preset_archive_hits
            WHERE preset_id = ?1 AND archive_path = ?2
            ORDER BY hit_rank ASC, page_num ASC
            ",
        )?;
        let rows = stmt
            .query_map(params![preset_id, path_to_str(archive_path)], |r| {
                let arch = PathBuf::from(r.get::<_, String>(0)?);
                let idx: i64 = r.get(1)?;
                let page: i64 = r.get(3)?;
                Ok(ArchiveHit {
                    archive_path: arch,
                    member_index: u64::try_from(idx.max(0)).unwrap_or(0),
                    member_path: r.get(2)?,
                    page_num: u32::try_from(page.max(1)).unwrap_or(1),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Atomically replace all pool items belonging to `(preset_id, dir_path)`
    /// and update that directory's `mtime` watermark.
    pub fn replace_dir_items(
        &self,
        preset_id: &str,
        dir_path: &Path,
        dir_mtime_secs: i64,
        items: &[PoolItem],
    ) -> anyhow::Result<(usize, usize)> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let now = now_secs();
        let dir_str = path_to_str(dir_path);

        let existing: HashSet<String> = {
            let mut stmt = tx.prepare(
                "
                SELECT p.path
                FROM pool_preset_items p
                JOIN pool_items i ON i.path = p.path
                WHERE p.preset_id = ?1 AND i.dir_path = ?2
                ",
            )?;
            stmt.query_map(params![preset_id, &dir_str], |r| r.get(0))?
                .collect::<Result<HashSet<_>, _>>()?
        };

        let mut next_paths = HashSet::with_capacity(items.len());
        let mut added = 0usize;
        for item in items {
            let path_str = path_to_str(&item.path);
            let tags_json = serde_json::to_string(&item.tags)?;
            tx.execute(
                "
                INSERT INTO pool_items (path, dir_path, file_name, kind, size, mtime_secs, tags_json, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                ON CONFLICT(path) DO UPDATE SET
                    dir_path = excluded.dir_path,
                    file_name = excluded.file_name,
                    kind = excluded.kind,
                    size = excluded.size,
                    mtime_secs = excluded.mtime_secs,
                    tags_json = excluded.tags_json,
                    updated_at = excluded.updated_at
                ",
                params![
                    &path_str,
                    &dir_str,
                    &item.file_name,
                    &item.kind,
                    item.size,
                    item.mtime_secs,
                    tags_json,
                    now,
                ],
            )?;
            if !existing.contains(&path_str) {
                added += 1;
            }
            tx.execute(
                "
                INSERT OR REPLACE INTO pool_preset_items (preset_id, path, linked_at)
                VALUES (?1, ?2, ?3)
                ",
                params![preset_id, &path_str, now],
            )?;
            next_paths.insert(path_str);
        }

        let mut removed = 0usize;
        for old_path in existing {
            if !next_paths.contains(&old_path) {
                tx.execute(
                    "DELETE FROM pool_preset_items WHERE preset_id = ?1 AND path = ?2",
                    params![preset_id, &old_path],
                )?;
                tx.execute(
                    "DELETE FROM pool_preset_archive_hits WHERE preset_id = ?1 AND archive_path = ?2",
                    params![preset_id, &old_path],
                )?;
                removed += 1;
            }
        }

        tx.execute(
            "
            INSERT INTO pool_dir_watermarks (preset_id, dir_path, dir_mtime_secs, scanned_at)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(preset_id, dir_path) DO UPDATE SET
                dir_mtime_secs = excluded.dir_mtime_secs,
                scanned_at = excluded.scanned_at
            ",
            params![preset_id, &dir_str, dir_mtime_secs, now],
        )?;
        tx.commit()?;
        Ok((added, removed))
    }

    /// Remove watermarks and linked items for directories that no longer exist.
    pub fn remove_stale_dirs(
        &self,
        preset_id: &str,
        stale_dirs: &[PathBuf],
    ) -> anyhow::Result<usize> {
        if stale_dirs.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut removed = 0usize;
        for dir in stale_dirs {
            let dir_str = path_to_str(dir);
            let prefix = format!("{dir_str}/%");
            removed += tx.execute(
                "
                DELETE FROM pool_preset_items
                WHERE preset_id = ?1
                  AND path IN (SELECT path FROM pool_items WHERE dir_path = ?2)
                ",
                params![preset_id, &dir_str],
            )?;
            tx.execute(
                "DELETE FROM pool_preset_archive_hits WHERE preset_id = ?1 AND archive_path LIKE ?2",
                params![preset_id, &prefix],
            )?;
            tx.execute(
                "DELETE FROM pool_dir_watermarks WHERE preset_id = ?1 AND dir_path = ?2",
                params![preset_id, &dir_str],
            )?;
        }
        tx.execute(
            "DELETE FROM pool_items WHERE path NOT IN (SELECT DISTINCT path FROM pool_preset_items)",
            [],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    /// Incrementally update a single path's membership across a set of presets.
    pub fn reconcile_item(
        &self,
        item: &PoolItem,
        matching_presets: &[String],
        unmatching_presets: &[String],
    ) -> anyhow::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let now = now_secs();
        let path_str = path_to_str(&item.path);
        let dir_str = path_to_str(&item.dir_path);

        if !matching_presets.is_empty() {
            let tags_json = serde_json::to_string(&item.tags)?;
            tx.execute(
                "
                INSERT INTO pool_items (path, dir_path, file_name, kind, size, mtime_secs, tags_json, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                ON CONFLICT(path) DO UPDATE SET
                    dir_path = excluded.dir_path,
                    file_name = excluded.file_name,
                    kind = excluded.kind,
                    size = excluded.size,
                    mtime_secs = excluded.mtime_secs,
                    tags_json = excluded.tags_json,
                    updated_at = excluded.updated_at
                ",
                params![
                    &path_str,
                    &dir_str,
                    &item.file_name,
                    &item.kind,
                    item.size,
                    item.mtime_secs,
                    tags_json,
                    now,
                ],
            )?;
            for preset_id in matching_presets {
                tx.execute(
                    "INSERT OR REPLACE INTO pool_preset_items (preset_id, path, linked_at) VALUES (?1, ?2, ?3)",
                    params![preset_id, &path_str, now],
                )?;
            }
        }

        for preset_id in unmatching_presets {
            tx.execute(
                "DELETE FROM pool_preset_items WHERE preset_id = ?1 AND path = ?2",
                params![preset_id, &path_str],
            )?;
            tx.execute(
                "DELETE FROM pool_preset_archive_hits WHERE preset_id = ?1 AND archive_path = ?2",
                params![preset_id, &path_str],
            )?;
        }

        if matching_presets.is_empty() && !unmatching_presets.is_empty() {
            tx.execute(
                "DELETE FROM pool_items WHERE path = ?1 AND path NOT IN (SELECT path FROM pool_preset_items WHERE path = ?1)",
                params![&path_str],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove a deleted/trashed path (or subtree) from all pools and return
    /// the affected preset IDs.
    pub fn remove_path(&self, path: &Path) -> anyhow::Result<Vec<String>> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let path_str = path_to_str(path);
        let prefix = format!("{path_str}/%");
        let affected: Vec<String> = {
            let mut stmt = tx.prepare(
                "
                SELECT DISTINCT preset_id
                FROM pool_preset_items
                WHERE path = ?1 OR path LIKE ?2
                ",
            )?;
            stmt.query_map(params![&path_str, &prefix], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        tx.execute(
            "DELETE FROM pool_preset_items WHERE path = ?1 OR path LIKE ?2",
            params![&path_str, &prefix],
        )?;
        tx.execute(
            "DELETE FROM pool_preset_archive_hits WHERE archive_path = ?1 OR archive_path LIKE ?2",
            params![&path_str, &prefix],
        )?;
        tx.execute(
            "DELETE FROM pool_archive_members WHERE archive_path = ?1 OR archive_path LIKE ?2",
            params![&path_str, &prefix],
        )?;
        tx.execute(
            "DELETE FROM pool_archive_watermarks WHERE archive_path = ?1 OR archive_path LIKE ?2",
            params![&path_str, &prefix],
        )?;
        tx.execute(
            "DELETE FROM pool_items WHERE path = ?1 OR path LIKE ?2",
            params![&path_str, &prefix],
        )?;
        tx.execute(
            "DELETE FROM pool_dir_watermarks WHERE dir_path = ?1 OR dir_path LIKE ?2",
            params![&path_str, &prefix],
        )?;
        tx.commit()?;
        Ok(affected)
    }

    /// Remove specific missing paths from a preset's pool.
    pub fn prune_paths(&self, preset_id: &str, missing: &[PathBuf]) -> anyhow::Result<usize> {
        if missing.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut removed = 0usize;
        for path in missing {
            let path_str = path_to_str(path);
            removed += tx.execute(
                "DELETE FROM pool_preset_items WHERE preset_id = ?1 AND path = ?2",
                params![preset_id, &path_str],
            )?;
            tx.execute(
                "DELETE FROM pool_preset_archive_hits WHERE preset_id = ?1 AND archive_path = ?2",
                params![preset_id, &path_str],
            )?;
        }
        tx.execute(
            "DELETE FROM pool_items WHERE path NOT IN (SELECT DISTINCT path FROM pool_preset_items)",
            [],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    /// Persist the last opened file and sort state for a search preset.
    pub fn record_preset_resume(&self, resume: &PresetResume) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        let opened_at = if resume.opened_at > 0 {
            resume.opened_at
        } else {
            now_secs()
        };
        conn.execute(
            "
            INSERT INTO pool_preset_resume (
                preset_id, path, file_name, sort_key, sort_ascending,
                folders_first, group_by, group_ascending, opened_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(preset_id) DO UPDATE SET
                path = excluded.path,
                file_name = excluded.file_name,
                sort_key = excluded.sort_key,
                sort_ascending = excluded.sort_ascending,
                folders_first = excluded.folders_first,
                group_by = excluded.group_by,
                group_ascending = excluded.group_ascending,
                opened_at = excluded.opened_at
            ",
            params![
                resume.preset_id,
                path_to_str(&resume.path),
                resume.file_name,
                resume.sort_key,
                i64::from(resume.sort_ascending),
                i64::from(resume.folders_first),
                resume.group_by,
                i64::from(resume.group_ascending),
                opened_at,
            ],
        )?;
        Ok(())
    }

    /// Find cached archives under `root` (when given) that have at least one
    /// member page matching all `include_tags` and none of `exclude_tags`.
    pub fn find_archives_matching_tags(
        &self,
        root: Option<&Path>,
        include_tags: &[String],
        exclude_tags: &[String],
    ) -> anyhow::Result<Vec<(PathBuf, Vec<ArchiveHit>)>> {
        if include_tags.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "
            SELECT archive_path, member_index, member_path, page_num, tags_json
            FROM pool_archive_members
            ORDER BY archive_path ASC, page_num ASC
            ",
        )?;
        let mut by_archive: HashMap<PathBuf, Vec<ArchiveHit>> = HashMap::new();
        let rows = stmt.query_map([], |r| {
            let arch_str: String = r.get(0)?;
            let idx: i64 = r.get(1)?;
            let member_path: String = r.get(2)?;
            let page: i64 = r.get(3)?;
            let tags_json: String = r.get(4)?;
            Ok((arch_str, idx, member_path, page, tags_json))
        })?;
        for row in rows {
            let (arch_str, idx, member_path, page, tags_json) = row?;
            let arch_path = PathBuf::from(arch_str);
            if let Some(root) = root
                && !arch_path.starts_with(root)
            {
                continue;
            }
            let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            let has_tag = |wanted: &str| {
                tags.iter()
                    .any(|t| skwir_core::metadata::tag_within(t, wanted))
            };
            if include_tags.iter().all(|w| has_tag(w))
                && !exclude_tags.iter().any(|b| has_tag(b))
            {
                by_archive
                    .entry(arch_path.clone())
                    .or_default()
                    .push(ArchiveHit {
                        archive_path: arch_path,
                        member_index: u64::try_from(idx.max(0)).unwrap_or(0),
                        member_path,
                        page_num: u32::try_from(page.max(1)).unwrap_or(1),
                    });
            }
        }
        let mut out: Vec<(PathBuf, Vec<ArchiveHit>)> = by_archive.into_iter().collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Persist the last opened file and sort state for an arbitrary location
    /// key (such as a `query:` URI) without requiring a `search_presets` row.
    pub fn record_location_resume(&self, resume: &PresetResume) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        let opened_at = if resume.opened_at > 0 {
            resume.opened_at
        } else {
            now_secs()
        };
        conn.execute(
            "
            INSERT INTO location_resume (
                location_key, path, file_name, sort_key, sort_ascending,
                folders_first, group_by, group_ascending, opened_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(location_key) DO UPDATE SET
                path = excluded.path,
                file_name = excluded.file_name,
                sort_key = excluded.sort_key,
                sort_ascending = excluded.sort_ascending,
                folders_first = excluded.folders_first,
                group_by = excluded.group_by,
                group_ascending = excluded.group_ascending,
                opened_at = excluded.opened_at
            ",
            params![
                resume.preset_id,
                path_to_str(&resume.path),
                resume.file_name,
                resume.sort_key,
                i64::from(resume.sort_ascending),
                i64::from(resume.folders_first),
                resume.group_by,
                i64::from(resume.group_ascending),
                opened_at,
            ],
        )?;
        Ok(())
    }

    /// Load the last opened file and sort state for an arbitrary location key.
    pub fn get_location_resume(&self, location_key: &str) -> anyhow::Result<Option<PresetResume>> {
        let conn = self.conn.lock();
        conn.query_row(
            "
            SELECT location_key, path, file_name, sort_key, sort_ascending,
                   folders_first, group_by, group_ascending, opened_at
            FROM location_resume
            WHERE location_key = ?1
            ",
            params![location_key],
            |row| {
                Ok(PresetResume {
                    preset_id: row.get(0)?,
                    path: PathBuf::from(row.get::<_, String>(1)?),
                    file_name: row.get(2)?,
                    sort_key: row.get(3)?,
                    sort_ascending: row.get::<_, i64>(4)? != 0,
                    folders_first: row.get::<_, i64>(5)? != 0,
                    group_by: row.get(6)?,
                    group_ascending: row.get::<_, i64>(7)? != 0,
                    opened_at: row.get(8)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// Load the last opened file and sort state for a search preset, if any.
    pub fn get_preset_resume(&self, preset_id: &str) -> anyhow::Result<Option<PresetResume>> {
        let conn = self.conn.lock();
        conn.query_row(
            "
            SELECT preset_id, path, file_name, sort_key, sort_ascending,
                   folders_first, group_by, group_ascending, opened_at
            FROM pool_preset_resume
            WHERE preset_id = ?1
            ",
            params![preset_id],
            |row| {
                Ok(PresetResume {
                    preset_id: row.get(0)?,
                    path: PathBuf::from(row.get::<_, String>(1)?),
                    file_name: row.get(2)?,
                    sort_key: row.get(3)?,
                    sort_ascending: row.get::<_, i64>(4)? != 0,
                    folders_first: row.get::<_, i64>(5)? != 0,
                    group_by: row.get(6)?,
                    group_ascending: row.get::<_, i64>(7)? != 0,
                    opened_at: row.get(8)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }
}

fn row_to_preset(row: &rusqlite::Row<'_>) -> rusqlite::Result<SearchPreset> {
    let include_json: String = row.get(3)?;
    let exclude_json: String = row.get(4)?;
    let ext_csv: String = row.get(6)?;
    let include_hidden: i64 = row.get(7)?;
    Ok(SearchPreset {
        preset_id: row.get(0)?,
        name: row.get(1)?,
        root_path: PathBuf::from(row.get::<_, String>(2)?),
        include_tags: serde_json::from_str(&include_json).unwrap_or_default(),
        exclude_tags: serde_json::from_str(&exclude_json).unwrap_or_default(),
        name_contains: row.get(5)?,
        extensions: ext_csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        include_hidden: include_hidden != 0,
        last_refresh_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn path_to_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_preset(id: &str, root: &str) -> SearchPreset {
        SearchPreset {
            preset_id: id.into(),
            name: "CG 精选".into(),
            root_path: PathBuf::from(root),
            include_tags: vec!["fav".into()],
            exclude_tags: vec!["wip".into()],
            name_contains: "cover".into(),
            extensions: vec!["avif".into(), "png".into()],
            include_hidden: false,
            last_refresh_at: 0,
            created_at: 100,
            updated_at: 100,
        }
    }

    #[test]
    fn first_match_keeps_rank_and_count_without_expanding_the_archive() {
        let store = PoolStore::open_in_memory().unwrap();
        store.upsert_preset(&sample_preset("p1", "books")).unwrap();
        let path = Path::new("books/large.cbz");
        let hits: Vec<_> = (1..=4096)
            .rev()
            .map(|page| ArchiveHit {
                archive_path: path.to_owned(),
                member_index: u64::from(page - 1),
                member_path: format!("{page}.png"),
                page_num: page,
            })
            .collect();
        store.replace_preset_archive_hits("p1", path, &hits).unwrap();
        assert_eq!(store.first_match("p2", path).unwrap(), None);
        let summaries = store.listed_matches("p1").unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries.get(path), Some(&(4096, 4096)));
        assert_eq!(
            store.first_match("p1", path).unwrap(),
            Some((hits[0].clone(), 4096))
        );
        assert_eq!(store.preset_archive_hits_for("p1", path).unwrap(), hits);
    }

    #[test]
    fn preset_crud_and_preview_summary() {
        let store = PoolStore::open_in_memory().unwrap();
        let preset = sample_preset("p1", "/tmp/gallery");
        store.upsert_preset(&preset).unwrap();
        assert_eq!(store.get_preset("p1").unwrap().unwrap().name, "CG 精选");

        let item = PoolItem {
            path: PathBuf::from("/tmp/gallery/cover_01.avif"),
            dir_path: PathBuf::from("/tmp/gallery"),
            file_name: "cover_01.avif".into(),
            kind: "file".into(),
            size: 1024,
            mtime_secs: 200,
            tags: vec!["fav".into()],
        };
        let (added, removed) = store
            .replace_dir_items("p1", Path::new("/tmp/gallery"), 200, &[item])
            .unwrap();
        assert_eq!((added, removed), (1, 0));

        let summaries = store.list_preset_summaries(4).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].item_count, 1);
        assert_eq!(summaries[0].sample_names, ["cover_01.avif"]);
        let preview = summaries[0].preview_text().unwrap();
        assert!(preview.contains("1 项 · cover_01.avif"), "{preview}");

        assert!(store.rename_preset("p1", "封面池").unwrap());
        assert_eq!(store.get_preset("p1").unwrap().unwrap().name, "封面池");

        assert_eq!(
            store
                .remove_path(Path::new("/tmp/gallery/cover_01.avif"))
                .unwrap(),
            ["p1"]
        );
        assert!(store.preset_paths("p1").unwrap().is_empty());

        assert!(store.delete_preset("p1").unwrap());
        assert!(store.list_presets().unwrap().is_empty());
    }

    #[test]
    fn archive_members_and_preset_hits_round_trip() {
        let store = PoolStore::open_in_memory().unwrap();
        store.upsert_preset(&sample_preset("p1", "/lib")).unwrap();
        let arch = Path::new("/lib/book.zip");

        let members = vec![
            ArchiveMember {
                member_index: 1,
                member_path: "001.avif".into(),
                page_num: 1,
                file_name: "001.avif".into(),
                tags: vec![],
            },
            ArchiveMember {
                member_index: 2,
                member_path: "087.avif".into(),
                page_num: 87,
                file_name: "087.avif".into(),
                tags: vec!["fav".into()],
            },
        ];
        store
            .replace_archive_members(arch, 1234, 9999, &members)
            .unwrap();
        assert_eq!(store.archive_watermark(arch).unwrap(), Some((1234, 9999)));
        assert_eq!(store.archive_members(arch).unwrap(), members);

        let hits = vec![ArchiveHit {
            archive_path: arch.to_path_buf(),
            member_index: 2,
            member_path: "087.avif".into(),
            page_num: 87,
        }];
        store
            .replace_preset_archive_hits("p1", arch, &hits)
            .unwrap();
        assert_eq!(store.preset_archive_hits_for("p1", arch).unwrap(), hits);
        assert_eq!(
            store.preset_archive_hits("p1").unwrap().get(arch),
            Some(&hits)
        );
    }

    #[test]
    fn preset_resume_round_trip() {
        let store = PoolStore::open_in_memory().unwrap();
        store.upsert_preset(&sample_preset("p1", "/lib")).unwrap();
        assert_eq!(store.get_preset_resume("p1").unwrap(), None);

        let resume = PresetResume {
            preset_id: "p1".into(),
            path: PathBuf::from("/lib/cover_02.avif"),
            file_name: "cover_02.avif".into(),
            sort_key: "modified".into(),
            sort_ascending: false,
            folders_first: true,
            group_by: Some("kind".into()),
            group_ascending: true,
            opened_at: 42,
        };
        store.record_preset_resume(&resume).unwrap();
        assert_eq!(store.get_preset_resume("p1").unwrap(), Some(resume));
    }

    #[test]
    fn location_resume_and_find_archives_matching_tags() {
        let store = PoolStore::open_in_memory().unwrap();
        let loc_key = "query:in:/lib tag:alpha";
        assert_eq!(store.get_location_resume(loc_key).unwrap(), None);
        let resume = PresetResume {
            preset_id: loc_key.into(),
            path: PathBuf::from("/lib/book.zip"),
            file_name: "book.zip".into(),
            sort_key: "name".into(),
            sort_ascending: true,
            folders_first: true,
            group_by: None,
            group_ascending: true,
            opened_at: 77,
        };
        store.record_location_resume(&resume).unwrap();
        assert_eq!(store.get_location_resume(loc_key).unwrap(), Some(resume));

        let arch_in = Path::new("/lib/match.zip");
        let arch_out = Path::new("/other/match.zip");
        let members = vec![
            ArchiveMember {
                member_index: 1,
                member_path: "001.avif".into(),
                page_num: 1,
                file_name: "001.avif".into(),
                tags: vec!["alpha".into()],
            },
            ArchiveMember {
                member_index: 2,
                member_path: "002.avif".into(),
                page_num: 2,
                file_name: "002.avif".into(),
                tags: vec!["beta".into()],
            },
            ArchiveMember {
                member_index: 3,
                member_path: "003.avif".into(),
                page_num: 3,
                file_name: "003.avif".into(),
                tags: vec!["alpha".into(), "beta".into()],
            },
            ArchiveMember {
                member_index: 4,
                member_path: "004.avif".into(),
                page_num: 4,
                file_name: "004.avif".into(),
                tags: vec!["alpha".into(), "beta".into(), "wip".into()],
            },
        ];
        store
            .replace_archive_members(arch_in, 100, 200, &members)
            .unwrap();
        store
            .replace_archive_members(arch_out, 100, 200, &members)
            .unwrap();

        let found = store
            .find_archives_matching_tags(
                Some(Path::new("/lib")),
                &["alpha".into(), "beta".into()],
                &["wip".into()],
            )
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, arch_in);
        assert_eq!(found[0].1.len(), 1);
        assert_eq!(found[0].1[0].page_num, 3);
    }
}
