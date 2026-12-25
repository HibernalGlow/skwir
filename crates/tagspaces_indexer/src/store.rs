use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::archive::ArchiveMember;
use crate::parser::ParsedTag;

pub const SCHEMA_VERSION: &str = "1";

const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS roots (
    root_id           INTEGER PRIMARY KEY AUTOINCREMENT,
    root_path         TEXT NOT NULL UNIQUE,
    archives_enabled  INTEGER NOT NULL DEFAULT 0,
    fulltext_enabled  INTEGER NOT NULL DEFAULT 0,
    last_scan_at      INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS dir_watermarks (
    root_id       INTEGER NOT NULL REFERENCES roots(root_id) ON DELETE CASCADE,
    rel_dir       TEXT NOT NULL,
    dir_mtime_ns  INTEGER NOT NULL,
    ts_mtime_ns   INTEGER,
    scanned_at    INTEGER NOT NULL,
    PRIMARY KEY (root_id, rel_dir)
);

CREATE TABLE IF NOT EXISTS entries (
    entry_id              INTEGER PRIMARY KEY AUTOINCREMENT,
    root_id               INTEGER NOT NULL REFERENCES roots(root_id) ON DELETE CASCADE,
    rel_path              TEXT NOT NULL,
    rel_dir               TEXT NOT NULL,
    name                  TEXT NOT NULL,
    ext                   TEXT NOT NULL DEFAULT '',
    is_dir                INTEGER NOT NULL DEFAULT 0,
    size_bytes            INTEGER NOT NULL DEFAULT 0,
    mtime_ns              INTEGER NOT NULL DEFAULT 0,
    sidecar_id            TEXT,
    description           TEXT,
    rating_half           INTEGER,
    is_archive            INTEGER NOT NULL DEFAULT 0,
    archive_scan_mtime_ns INTEGER,
    archive_scan_size     INTEGER,
    UNIQUE (root_id, rel_path)
);

CREATE TABLE IF NOT EXISTS entry_tags (
    entry_id   INTEGER NOT NULL REFERENCES entries(entry_id) ON DELETE CASCADE,
    tag_raw    TEXT NOT NULL,
    tag_norm   TEXT NOT NULL,
    namespace  TEXT NOT NULL DEFAULT '',
    source     TEXT NOT NULL,
    color      TEXT,
    PRIMARY KEY (entry_id, tag_norm)
);

CREATE TABLE IF NOT EXISTS archive_members (
    member_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    archive_entry_id INTEGER NOT NULL REFERENCES entries(entry_id) ON DELETE CASCADE,
    virtual_path     TEXT NOT NULL,
    member_path      TEXT NOT NULL,
    member_name      TEXT NOT NULL,
    member_ext       TEXT NOT NULL DEFAULT '',
    size_bytes       INTEGER NOT NULL DEFAULT 0,
    embedded_meta    TEXT,
    UNIQUE (archive_entry_id, member_path)
);

CREATE INDEX IF NOT EXISTS idx_entries_root_dir  ON entries(root_id, rel_dir);
CREATE INDEX IF NOT EXISTS idx_entries_root_ext  ON entries(root_id, ext);
CREATE INDEX IF NOT EXISTS idx_entries_rating    ON entries(root_id, rating_half);
CREATE INDEX IF NOT EXISTS idx_entry_tags_norm   ON entry_tags(tag_norm, entry_id);
CREATE INDEX IF NOT EXISTS idx_entry_tags_ns     ON entry_tags(namespace, tag_norm);
CREATE INDEX IF NOT EXISTS idx_archive_name      ON archive_members(member_name);
CREATE INDEX IF NOT EXISTS idx_archive_ext       ON archive_members(member_ext);
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirWatermark {
    pub dir_mtime_ns: i64,
    pub ts_mtime_ns: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct EntryUpsert {
    pub rel_path: String,
    pub rel_dir: String,
    pub name: String,
    pub ext: String,
    pub is_dir: bool,
    pub size_bytes: i64,
    pub mtime_ns: i64,
    pub sidecar_id: Option<String>,
    pub description: Option<String>,
    pub rating_half: Option<i64>,
    pub is_archive: bool,
    pub tags: Vec<ParsedTag>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredEntry {
    pub entry_id: i64,
    pub rel_path: String,
    pub rel_dir: String,
    pub name: String,
    pub ext: String,
    pub is_dir: bool,
    pub size_bytes: i64,
    pub mtime_ns: i64,
    pub sidecar_id: Option<String>,
    pub description: Option<String>,
    pub rating_half: Option<i64>,
    pub is_archive: bool,
    pub archive_scan_mtime_ns: Option<i64>,
    pub archive_scan_size: Option<i64>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryOptions {
    pub query: String,
    pub extensions: Vec<String>,
    pub min_rating_half: Option<i64>,
    pub include_archives: bool,
    pub limit: usize,
    pub offset: usize,
    pub sort: SortBy,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            extensions: Vec::new(),
            min_rating_half: None,
            include_archives: false,
            limit: 100,
            offset: 0,
            sort: SortBy::Path,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortBy {
    Path,
    Mtime,
    Size,
    Rating,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryHit {
    pub path: String,
    pub name: String,
    pub ext: String,
    pub is_dir: bool,
    pub is_virtual: bool,
    pub size_bytes: i64,
    pub mtime_ns: i64,
    pub rating_half: Option<i64>,
    pub description: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagStat {
    pub tag: String,
    pub namespace: String,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootStats {
    pub root_path: String,
    pub total_entries: i64,
    pub total_files: i64,
    pub total_dirs: i64,
    pub total_archives: i64,
    pub total_archive_members: i64,
    pub top_tags: Vec<TagStat>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootStatus {
    pub root_path: String,
    pub archives_enabled: bool,
    pub fulltext_enabled: bool,
    pub last_scan_at: i64,
    pub total_entries: i64,
    pub total_archive_members: i64,
}

/// Parsed query tokens (`+tag`, `-tag`, `|tag`, bare words).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub or_tags: Vec<String>,
    pub terms: Vec<String>,
}

pub fn parse_query_expr(expr: &str) -> ParsedQuery {
    let mut out = ParsedQuery::default();
    for raw in expr.split_whitespace() {
        if let Some(tag) = raw.strip_prefix('+') {
            let t = tag.trim().to_lowercase();
            if !t.is_empty() {
                out.include_tags.push(t);
            }
        } else if let Some(tag) = raw.strip_prefix('-') {
            let t = tag.trim().to_lowercase();
            if !t.is_empty() {
                out.exclude_tags.push(t);
            }
        } else if let Some(tag) = raw.strip_prefix('|') {
            let t = tag.trim().to_lowercase();
            if !t.is_empty() {
                out.or_tags.push(t);
            }
        } else {
            let t = raw.trim().to_lowercase();
            if !t.is_empty() {
                out.terms.push(t);
            }
        }
    }
    out
}

pub struct IndexStore {
    conn: Connection,
}

impl IndexStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create db dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open sqlite db {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA_SQL)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION],
        )?;
        Ok(Self { conn })
    }

    pub fn ensure_root(
        &self,
        root_path: &str,
        archives_enabled: bool,
        fulltext_enabled: bool,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO roots (root_path, archives_enabled, fulltext_enabled, last_scan_at)
             VALUES (?1, ?2, ?3, 0)
             ON CONFLICT(root_path) DO UPDATE SET
               archives_enabled = excluded.archives_enabled,
               fulltext_enabled = excluded.fulltext_enabled",
            params![root_path, i64::from(archives_enabled), i64::from(fulltext_enabled)],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT root_id FROM roots WHERE root_path = ?1",
            params![root_path],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    pub fn get_root_id(&self, root_path: &str) -> Result<Option<i64>> {
        self.conn
            .query_row(
                "SELECT root_id FROM roots WHERE root_path = ?1",
                params![root_path],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn touch_root_scan_time(&self, root_id: i64, now_secs: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE roots SET last_scan_at = ?2 WHERE root_id = ?1",
            params![root_id, now_secs],
        )?;
        Ok(())
    }

    pub fn list_roots(&self) -> Result<Vec<RootStatus>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.root_path, r.archives_enabled, r.fulltext_enabled, r.last_scan_at,
                    (SELECT COUNT(*) FROM entries e WHERE e.root_id = r.root_id) AS total_entries,
                    (SELECT COUNT(*) FROM archive_members m
                     JOIN entries e ON e.entry_id = m.archive_entry_id
                     WHERE e.root_id = r.root_id) AS total_archive_members
             FROM roots r
             ORDER BY r.root_path",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(RootStatus {
                root_path: row.get(0)?,
                archives_enabled: row.get::<_, i64>(1)? != 0,
                fulltext_enabled: row.get::<_, i64>(2)? != 0,
                last_scan_at: row.get(3)?,
                total_entries: row.get(4)?,
                total_archive_members: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn load_watermarks(&self, root_id: i64) -> Result<HashMap<String, DirWatermark>> {
        let mut stmt = self.conn.prepare(
            "SELECT rel_dir, dir_mtime_ns, ts_mtime_ns FROM dir_watermarks WHERE root_id = ?1",
        )?;
        let rows = stmt.query_map(params![root_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                DirWatermark {
                    dir_mtime_ns: row.get(1)?,
                    ts_mtime_ns: row.get(2)?,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for item in rows {
            let (k, v) = item?;
            map.insert(k, v);
        }
        Ok(map)
    }

    pub fn upsert_watermark(
        &self,
        root_id: i64,
        rel_dir: &str,
        dir_mtime_ns: i64,
        ts_mtime_ns: Option<i64>,
        scanned_at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO dir_watermarks (root_id, rel_dir, dir_mtime_ns, ts_mtime_ns, scanned_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(root_id, rel_dir) DO UPDATE SET
               dir_mtime_ns = excluded.dir_mtime_ns,
               ts_mtime_ns = excluded.ts_mtime_ns,
               scanned_at = excluded.scanned_at",
            params![root_id, rel_dir, dir_mtime_ns, ts_mtime_ns, scanned_at],
        )?;
        Ok(())
    }

    pub fn remove_watermarks_not_in(
        &self,
        root_id: i64,
        live_dirs: &std::collections::HashSet<String>,
    ) -> Result<usize> {
        let existing = self.load_watermarks(root_id)?;
        let mut removed = 0;
        for rel_dir in existing.keys() {
            if !live_dirs.contains(rel_dir) {
                removed += self.conn.execute(
                    "DELETE FROM dir_watermarks WHERE root_id = ?1 AND rel_dir = ?2",
                    params![root_id, rel_dir],
                )?;
                self.conn.execute(
                    "DELETE FROM entries WHERE root_id = ?1 AND rel_dir = ?2",
                    params![root_id, rel_dir],
                )?;
            }
        }
        Ok(removed)
    }

    /// Replace all entries directly inside `rel_dir` (preserving archive scan watermarks on unchanged archives).
    pub fn sync_dir_entries(
        &mut self,
        root_id: i64,
        rel_dir: &str,
        entries: &[EntryUpsert],
    ) -> Result<(usize, usize)> {
        let tx = self.conn.transaction()?;
        let live_paths: std::collections::HashSet<&str> =
            entries.iter().map(|e| e.rel_path.as_str()).collect();

        let existing_paths: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT rel_path FROM entries WHERE root_id = ?1 AND rel_dir = ?2",
            )?;
            let rows = stmt.query_map(params![root_id, rel_dir], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut removed = 0usize;
        for old in existing_paths {
            if !live_paths.contains(old.as_str()) {
                removed += tx.execute(
                    "DELETE FROM entries WHERE root_id = ?1 AND rel_path = ?2",
                    params![root_id, old],
                )?;
            }
        }

        let mut upserted = 0usize;
        for e in entries {
            tx.execute(
                "INSERT INTO entries (
                    root_id, rel_path, rel_dir, name, ext, is_dir,
                    size_bytes, mtime_ns, sidecar_id, description, rating_half, is_archive
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                ON CONFLICT(root_id, rel_path) DO UPDATE SET
                    rel_dir = excluded.rel_dir,
                    name = excluded.name,
                    ext = excluded.ext,
                    is_dir = excluded.is_dir,
                    size_bytes = excluded.size_bytes,
                    mtime_ns = excluded.mtime_ns,
                    sidecar_id = excluded.sidecar_id,
                    description = excluded.description,
                    rating_half = excluded.rating_half,
                    is_archive = excluded.is_archive",
                params![
                    root_id,
                    e.rel_path,
                    e.rel_dir,
                    e.name,
                    e.ext,
                    i64::from(e.is_dir),
                    e.size_bytes,
                    e.mtime_ns,
                    e.sidecar_id,
                    e.description,
                    e.rating_half,
                    i64::from(e.is_archive),
                ],
            )?;
            let entry_id: i64 = tx.query_row(
                "SELECT entry_id FROM entries WHERE root_id = ?1 AND rel_path = ?2",
                params![root_id, e.rel_path],
                |row| row.get(0),
            )?;
            tx.execute("DELETE FROM entry_tags WHERE entry_id = ?1", params![entry_id])?;
            for tag in &e.tags {
                tx.execute(
                    "INSERT OR REPLACE INTO entry_tags (entry_id, tag_raw, tag_norm, namespace, source, color)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        entry_id,
                        tag.tag_raw,
                        tag.tag_norm,
                        tag.namespace,
                        tag.source.as_str(),
                        tag.color,
                    ],
                )?;
            }
            upserted += 1;
        }
        tx.commit()?;
        Ok((upserted, removed))
    }

    /// List archive entries for a root so the scanner can check `(mtime_ns, size_bytes)`.
    pub fn list_archive_entries(&self, root_id: i64) -> Result<Vec<StoredEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT entry_id, rel_path, rel_dir, name, ext, is_dir, size_bytes, mtime_ns,
                    sidecar_id, description, rating_half, is_archive,
                    archive_scan_mtime_ns, archive_scan_size
             FROM entries
             WHERE root_id = ?1 AND is_archive = 1
             ORDER BY rel_path",
        )?;
        let rows = stmt.query_map(params![root_id], |row| {
            Ok(StoredEntry {
                entry_id: row.get(0)?,
                rel_path: row.get(1)?,
                rel_dir: row.get(2)?,
                name: row.get(3)?,
                ext: row.get(4)?,
                is_dir: row.get::<_, i64>(5)? != 0,
                size_bytes: row.get(6)?,
                mtime_ns: row.get(7)?,
                sidecar_id: row.get(8)?,
                description: row.get(9)?,
                rating_half: row.get(10)?,
                is_archive: row.get::<_, i64>(11)? != 0,
                archive_scan_mtime_ns: row.get(12)?,
                archive_scan_size: row.get(13)?,
                tags: Vec::new(),
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Replace all virtual members of a single archive entry and record its `(mtime_ns, size_bytes)`.
    pub fn replace_archive_members(
        &mut self,
        archive_entry_id: i64,
        mtime_ns: i64,
        size_bytes: i64,
        members: &[ArchiveMember],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM archive_members WHERE archive_entry_id = ?1",
            params![archive_entry_id],
        )?;
        for m in members {
            tx.execute(
                "INSERT OR REPLACE INTO archive_members (
                    archive_entry_id, virtual_path, member_path, member_name,
                    member_ext, size_bytes, embedded_meta
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    archive_entry_id,
                    m.virtual_path,
                    m.member_path,
                    m.member_name,
                    m.member_ext,
                    m.size_bytes,
                    m.embedded_meta,
                ],
            )?;
        }
        tx.execute(
            "UPDATE entries SET archive_scan_mtime_ns = ?2, archive_scan_size = ?3 WHERE entry_id = ?1",
            params![archive_entry_id, mtime_ns, size_bytes],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Load all physical entries with their tags (used for `.ts/tsi.json` export & `verify`).
    pub fn list_physical_entries(&self, root_id: i64) -> Result<Vec<StoredEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT entry_id, rel_path, rel_dir, name, ext, is_dir, size_bytes, mtime_ns,
                    sidecar_id, description, rating_half, is_archive,
                    archive_scan_mtime_ns, archive_scan_size
             FROM entries
             WHERE root_id = ?1
             ORDER BY rel_path",
        )?;
        let mut entries = stmt
            .query_map(params![root_id], |row| {
                Ok(StoredEntry {
                    entry_id: row.get(0)?,
                    rel_path: row.get(1)?,
                    rel_dir: row.get(2)?,
                    name: row.get(3)?,
                    ext: row.get(4)?,
                    is_dir: row.get::<_, i64>(5)? != 0,
                    size_bytes: row.get(6)?,
                    mtime_ns: row.get(7)?,
                    sidecar_id: row.get(8)?,
                    description: row.get(9)?,
                    rating_half: row.get(10)?,
                    is_archive: row.get::<_, i64>(11)? != 0,
                    archive_scan_mtime_ns: row.get(12)?,
                    archive_scan_size: row.get(13)?,
                    tags: Vec::new(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut tag_stmt = self.conn.prepare(
            "SELECT et.entry_id, et.tag_raw
             FROM entry_tags et
             JOIN entries e ON e.entry_id = et.entry_id
             WHERE e.root_id = ?1
             ORDER BY et.tag_norm",
        )?;
        let mut by_entry: HashMap<i64, Vec<String>> = HashMap::new();
        let tag_rows = tag_stmt.query_map(params![root_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in tag_rows {
            let (id, tag) = row?;
            by_entry.entry(id).or_default().push(tag);
        }
        for e in &mut entries {
            if let Some(tags) = by_entry.remove(&e.entry_id) {
                e.tags = tags;
            }
        }
        Ok(entries)
    }

    /// Query indexed physical entries and (optionally) read-only archive virtual members.
    pub fn query(&self, root_id: i64, opts: &QueryOptions) -> Result<Vec<QueryHit>> {
        let parsed = parse_query_expr(&opts.query);
        let exts: Vec<String> = opts
            .extensions
            .iter()
            .map(|e| e.trim().trim_start_matches('.').to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();

        let physical = self.list_physical_entries(root_id)?;
        let mut hits: Vec<QueryHit> = Vec::new();

        for e in &physical {
            if let Some(min_r) = opts.min_rating_half
                && e.rating_half.unwrap_or(0) < min_r
            {
                continue;
            }
            let tag_norms: Vec<String> = e.tags.iter().map(|t| t.to_lowercase()).collect();
            let tags_match = parsed.include_tags.iter().all(|req| tag_norms.contains(req))
                && parsed.exclude_tags.iter().all(|ex| !tag_norms.contains(ex))
                && (parsed.or_tags.is_empty()
                    || parsed.or_tags.iter().any(|or_t| tag_norms.contains(or_t)));
            if !tags_match {
                continue;
            }

            let ext_ok = exts.is_empty() || exts.iter().any(|x| x == &e.ext);
            let haystack = format!(
                "{} {} {}",
                e.rel_path.to_lowercase(),
                e.name.to_lowercase(),
                e.description.as_deref().unwrap_or("").to_lowercase()
            );
            let text_ok = parsed.terms.iter().all(|term| haystack.contains(term));

            if ext_ok && text_ok {
                hits.push(QueryHit {
                    path: e.rel_path.clone(),
                    name: e.name.clone(),
                    ext: e.ext.clone(),
                    is_dir: e.is_dir,
                    is_virtual: false,
                    size_bytes: e.size_bytes,
                    mtime_ns: e.mtime_ns,
                    rating_half: e.rating_half,
                    description: e.description.clone(),
                    tags: e.tags.clone(),
                });
            }

            if opts.include_archives && e.is_archive {
                let mut m_stmt = self.conn.prepare(
                    "SELECT virtual_path, member_name, member_ext, size_bytes, embedded_meta
                     FROM archive_members
                     WHERE archive_entry_id = ?1
                     ORDER BY member_path",
                )?;
                let m_rows = m_stmt.query_map(params![e.entry_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })?;
                for row in m_rows {
                    let (vpath, mname, mext, msize, emeta) = row?;
                    let m_ext_ok = exts.is_empty() || exts.iter().any(|x| x == &mext);
                    if !m_ext_ok {
                        continue;
                    }
                    let m_haystack = format!(
                        "{} {} {}",
                        vpath.to_lowercase(),
                        mname.to_lowercase(),
                        emeta.as_deref().unwrap_or("").to_lowercase()
                    );
                    if parsed.terms.iter().all(|term| m_haystack.contains(term)) {
                        hits.push(QueryHit {
                            path: vpath,
                            name: mname,
                            ext: mext,
                            is_dir: false,
                            is_virtual: true,
                            size_bytes: msize,
                            mtime_ns: e.mtime_ns,
                            rating_half: e.rating_half,
                            description: emeta,
                            tags: e.tags.clone(),
                        });
                    }
                }
            }
        }

        match opts.sort {
            SortBy::Path => hits.sort_by(|a, b| a.path.cmp(&b.path)),
            SortBy::Mtime => hits.sort_by(|a, b| b.mtime_ns.cmp(&a.mtime_ns).then(a.path.cmp(&b.path))),
            SortBy::Size => hits.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes).then(a.path.cmp(&b.path))),
            SortBy::Rating => hits.sort_by(|a, b| {
                b.rating_half
                    .unwrap_or(0)
                    .cmp(&a.rating_half.unwrap_or(0))
                    .then(a.path.cmp(&b.path))
            }),
        }

        let start = opts.offset.min(hits.len());
        let end = start.saturating_add(opts.limit).min(hits.len());
        Ok(hits[start..end].to_vec())
    }

    /// Compute tag frequencies and root summary stats.
    pub fn stats(
        &self,
        root_id: i64,
        root_path: &str,
        prefix: Option<&str>,
        top: usize,
    ) -> Result<RootStats> {
        let (total_entries, total_files, total_dirs, total_archives): (i64, i64, i64, i64) =
            self.conn.query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN is_dir = 0 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN is_dir = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN is_archive = 1 THEN 1 ELSE 0 END), 0)
                 FROM entries WHERE root_id = ?1",
                params![root_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        let total_archive_members: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM archive_members m
             JOIN entries e ON e.entry_id = m.archive_entry_id
             WHERE e.root_id = ?1",
            params![root_id],
            |r| r.get(0),
        )?;

        let top_tags = if let Some(pref) = prefix.map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()) {
            let like = format!("{pref}%");
            let mut stmt = self.conn.prepare(
                "SELECT et.tag_norm, et.namespace, COUNT(*) AS cnt
                 FROM entry_tags et
                 JOIN entries e ON e.entry_id = et.entry_id
                 WHERE e.root_id = ?1 AND et.tag_norm LIKE ?2
                 GROUP BY et.tag_norm, et.namespace
                 ORDER BY cnt DESC, et.tag_norm ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![root_id, like, top as i64], |r| {
                Ok(TagStat {
                    tag: r.get(0)?,
                    namespace: r.get(1)?,
                    count: r.get(2)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT et.tag_norm, et.namespace, COUNT(*) AS cnt
                 FROM entry_tags et
                 JOIN entries e ON e.entry_id = et.entry_id
                 WHERE e.root_id = ?1
                 GROUP BY et.tag_norm, et.namespace
                 ORDER BY cnt DESC, et.tag_norm ASC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![root_id, top as i64], |r| {
                Ok(TagStat {
                    tag: r.get(0)?,
                    namespace: r.get(1)?,
                    count: r.get(2)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        Ok(RootStats {
            root_path: root_path.to_owned(),
            total_entries,
            total_files,
            total_dirs,
            total_archives,
            total_archive_members,
            top_tags,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::TagSource;

    #[test]
    fn schema_upsert_query_and_cascade_delete_archive_members() {
        let mut store = IndexStore::open_in_memory().unwrap();
        let root_id = store.ensure_root("/tmp/lib", true, false).unwrap();

        let (upserted, removed) = store
            .sync_dir_entries(
                root_id,
                "",
                &[EntryUpsert {
                    rel_path: "vol01.cbz".into(),
                    rel_dir: "".into(),
                    name: "vol01.cbz".into(),
                    ext: "cbz".into(),
                    is_dir: false,
                    size_bytes: 1024,
                    mtime_ns: 100,
                    sidecar_id: Some("id1".into()),
                    description: Some("First volume".into()),
                    rating_half: Some(8),
                    is_archive: true,
                    tags: vec![ParsedTag {
                        tag_raw: "artist:foo".into(),
                        tag_norm: "artist:foo".into(),
                        namespace: "artist".into(),
                        source: TagSource::Sidecar,
                        color: None,
                    }],
                }],
            )
            .unwrap();
        assert_eq!((upserted, removed), (1, 0));

        let archives = store.list_archive_entries(root_id).unwrap();
        assert_eq!(archives.len(), 1);
        store
            .replace_archive_members(
                archives[0].entry_id,
                100,
                1024,
                &[ArchiveMember {
                    virtual_path: "vol01.cbz!/001.avif".into(),
                    member_path: "001.avif".into(),
                    member_name: "001.avif".into(),
                    member_ext: "avif".into(),
                    size_bytes: 512,
                    embedded_meta: None,
                }],
            )
            .unwrap();

        let hits = store
            .query(
                root_id,
                &QueryOptions {
                    query: "+artist:foo 001".into(),
                    include_archives: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].is_virtual);
        assert_eq!(hits[0].path, "vol01.cbz!/001.avif");

        // Deleting the archive entry cascades to archive_members and entry_tags.
        let (_, removed) = store.sync_dir_entries(root_id, "", &[]).unwrap();
        assert_eq!(removed, 1);
        let stats = store.stats(root_id, "/tmp/lib", None, 10).unwrap();
        assert_eq!(stats.total_entries, 0);
        assert_eq!(stats.total_archive_members, 0);
        assert!(stats.top_tags.is_empty());
    }
}
