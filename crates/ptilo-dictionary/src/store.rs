use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tempfile::TempDir;
use thiserror::Error;

use crate::importer::{
    ImportOptions, import_cross_links_file, import_public_dictionary_file, import_wiki_pages_csv,
};
use crate::manifest::{
    DictionaryManifest, SiteManifestEntry, load_manifest, manifest_path, save_manifest_atomic,
    sha256_file,
};
use crate::models::{
    CrossLinkRecord, DictionaryStatusReport, ImportFormat, ImportReport, ObservedArchiveTagRecord,
    RemoteTagResolutionMode, RemoteTagResolutionReport, ResolvedTagCard, TranslationSource,
    UserAliasRecord, UserOverrideRecord,
};
use crate::resolver;
use crate::schema::init_user_db;

#[derive(Debug, Error)]
pub enum DictionaryError {
    #[error("invalid dictionary argument: {0}")]
    InvalidArgument(String),
    #[error("invalid or unsafe dictionary data: {0}")]
    InvalidData(String),
    #[error("remote tag guard violation: {0}")]
    GuardViolation(String),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn is_creator_archive_site(site_namespace: &str) -> bool {
    matches!(site_namespace, "pawchive" | "kemono" | "coomer")
}

/// Normalizes external source/service pairs into strict `(site_namespace, sub_scope)`.
pub fn normalize_site_scope(site: &str, service: Option<&str>) -> (String, String) {
    let trimmed = site.trim().to_ascii_lowercase();
    let (site_part, embedded_svc) = match trimmed.split_once(':') {
        Some((left, right)) => (left.trim(), Some(right.trim())),
        None => (trimmed.as_str(), None),
    };
    let clean_site = site_part
        .strip_prefix("booru.")
        .or_else(|| site_part.strip_prefix("prisma."))
        .or_else(|| site_part.strip_prefix("creator_archive."))
        .unwrap_or(site_part);
    let canonical_site = match clean_site {
        "" | "pixiv" => "pixiv",
        "yande.re" | "yandere" => "yandere",
        "gelbooru.com" => "gelbooru",
        "danbooru.donmai.us" => "danbooru",
        other => other,
    };
    let sub_scope = service
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| embedded_svc.filter(|s| !s.is_empty()))
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if is_creator_archive_site(canonical_site) {
        (canonical_site.to_string(), sub_scope)
    } else {
        (canonical_site.to_string(), String::new())
    }
}

pub struct DictionaryStore {
    dict_dir: PathBuf,
    tag_user_db_in_memory: bool,
    user_conn: Mutex<Connection>,
    manifest: Mutex<DictionaryManifest>,
    public_cache: Mutex<HashMap<String, (String, Connection)>>,
    _temp_guard: Option<TempDir>,
}

impl DictionaryStore {
    /// Creates an isolated in-memory / temp-dir dictionary store for unit tests.
    /// Never accesses host `~/.freya`.
    pub fn new_in_memory() -> Result<Self, DictionaryError> {
        let dir = tempfile::tempdir()?;
        let user_conn = Connection::open_in_memory()?;
        init_user_db(&user_conn)?;
        let manifest = load_manifest(dir.path())?;
        Ok(Self {
            dict_dir: dir.path().to_path_buf(),
            tag_user_db_in_memory: true,
            user_conn: Mutex::new(user_conn),
            manifest: Mutex::new(manifest),
            public_cache: Mutex::new(HashMap::new()),
            _temp_guard: Some(dir),
        })
    }

    /// Opens persistent three-layer storage at `dict_dir` (public/cross-links)
    /// and `tag_user_db_path` (user overrides, online cache, archive observed tags).
    pub fn open(dict_dir: &Path, tag_user_db_path: &Path) -> Result<Self, DictionaryError> {
        std::fs::create_dir_all(dict_dir)?;
        if let Some(parent) = tag_user_db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let user_conn = Connection::open(tag_user_db_path)?;
        init_user_db(&user_conn)?;
        let manifest = load_manifest(dict_dir)?;
        Ok(Self {
            dict_dir: dict_dir.to_path_buf(),
            tag_user_db_in_memory: false,
            user_conn: Mutex::new(user_conn),
            manifest: Mutex::new(manifest),
            public_cache: Mutex::new(HashMap::new()),
            _temp_guard: None,
        })
    }

    pub fn dict_dir(&self) -> &Path {
        &self.dict_dir
    }

    pub(crate) fn lock_user(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Connection>, DictionaryError> {
        self.user_conn
            .lock()
            .map_err(|e| DictionaryError::InvalidData(format!("user dict lock poisoned: {e}")))
    }

    pub(crate) fn lock_manifest(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, DictionaryManifest>, DictionaryError> {
        self.manifest
            .lock()
            .map_err(|e| DictionaryError::InvalidData(format!("manifest lock poisoned: {e}")))
    }

    pub(crate) fn clear_public_cache(&self, site_namespace: &str) {
        if let Ok(mut cache) = self.public_cache.lock() {
            cache.remove(site_namespace);
        }
    }

    pub(crate) fn with_public_conn<T>(
        &self,
        site_namespace: &str,
        f: impl FnOnce(Option<&Connection>) -> Result<T, DictionaryError>,
    ) -> Result<T, DictionaryError> {
        let entry = {
            let guard = self.lock_manifest()?;
            guard.sites.get(site_namespace).cloned()
        };
        let Some(entry) = entry else {
            return f(None);
        };
        let mut cache = self.public_cache.lock().map_err(|e| {
            DictionaryError::InvalidData(format!("public dict cache lock poisoned: {e}"))
        })?;
        let needs_reopen = match cache.get(site_namespace) {
            Some((rev, _)) => rev != &entry.active_rev,
            None => true,
        };
        if needs_reopen {
            cache.remove(site_namespace);
            let abs = self.dict_dir.join(&entry.file_rel_path);
            if !abs.is_file() {
                return f(None);
            }
            let conn = Connection::open_with_flags(
                &abs,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.execute_batch("PRAGMA query_only = ON;")?;
            cache.insert(site_namespace.to_string(), (entry.active_rev.clone(), conn));
        }
        let conn_ref = cache.get(site_namespace).map(|(_, c)| c);
        f(conn_ref)
    }

    /// Zero-trust import into Layer 1/2 public storage. Never touches `ptilo_tag_user.db`.
    pub fn import_file(
        &self,
        site_namespace: &str,
        format: ImportFormat,
        source_path: &Path,
        options: &ImportOptions,
    ) -> Result<ImportReport, DictionaryError> {
        let (ns, _) = normalize_site_scope(site_namespace, None);
        if format == ImportFormat::DanbooruWikiPagesCsv {
            let mut guard = self.lock_manifest()?;
            self.clear_public_cache(&format!("{ns}_wiki"));
            return import_wiki_pages_csv(&self.dict_dir, &ns, source_path, options, &mut guard);
        }
        if format == ImportFormat::CrossLinksJsonl || ns == "cross_links" {
            let mut guard = self.lock_manifest()?;
            if let Ok(mut cache) = self.public_cache.lock() {
                cache.remove("cross_links");
            }
            return import_cross_links_file(&self.dict_dir, source_path, options, &mut guard);
        }
        let mut guard = self.lock_manifest()?;
        if let Ok(mut cache) = self.public_cache.lock() {
            cache.remove(&ns);
        }
        import_public_dictionary_file(
            &self.dict_dir,
            &ns,
            format,
            source_path,
            options,
            &mut guard,
        )
    }

    /// Atomically rolls back `site_namespace` to `target_rev` (or `prev_rev` when `None`).
    /// Never touches `ptilo_tag_user.db`.
    pub fn rollback(
        &self,
        site_namespace: &str,
        target_rev: Option<&str>,
    ) -> Result<SiteManifestEntry, DictionaryError> {
        let (ns, _) = normalize_site_scope(site_namespace, None);
        let mut guard = self.lock_manifest()?;
        let entry = guard.sites.get(&ns).cloned().ok_or_else(|| {
            DictionaryError::InvalidArgument(format!("no dictionary releases found for site {ns}"))
        })?;
        let target = target_rev
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| entry.prev_rev.clone())
            .ok_or_else(|| {
                DictionaryError::InvalidArgument(format!("no previous revision available for {ns}"))
            })?;
        let version = entry
            .versions
            .iter()
            .find(|v| v.revision == target)
            .cloned()
            .ok_or_else(|| {
                DictionaryError::InvalidArgument(format!(
                    "target revision {target} not registered for site {ns}"
                ))
            })?;
        let target_path = self.dict_dir.join(&version.file_rel_path);
        if !target_path.is_file() {
            return Err(DictionaryError::InvalidData(format!(
                "missing rollback SQLite file: {}",
                target_path.display()
            )));
        }
        let actual_sha = sha256_file(&target_path)?;
        if actual_sha != version.sha256 {
            return Err(DictionaryError::InvalidData(format!(
                "sha256 mismatch on rollback file {}: expected {}, found {}",
                target_path.display(),
                version.sha256,
                actual_sha
            )));
        }
        let check_conn = Connection::open_with_flags(
            &target_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        check_conn.execute_batch("PRAGMA query_only = ON;")?;
        let integrity: String =
            check_conn.query_row("PRAGMA integrity_check;", [], |r| r.get(0))?;
        if !integrity.eq_ignore_ascii_case("ok") {
            return Err(DictionaryError::InvalidData(format!(
                "rollback database integrity check failed: {integrity}"
            )));
        }
        drop(check_conn);

        if let Ok(mut cache) = self.public_cache.lock() {
            cache.remove(&ns);
        }
        let updated = SiteManifestEntry {
            site_namespace: ns.clone(),
            active_rev: version.revision,
            prev_rev: Some(entry.active_rev),
            file_rel_path: version.file_rel_path,
            sha256: version.sha256,
            row_count: version.row_count,
            updated_at: now_epoch_ms(),
            versions: entry.versions,
        };
        guard.sites.insert(ns, updated.clone());
        save_manifest_atomic(&self.dict_dir, &guard)?;
        Ok(updated)
    }

    pub fn list_versions(
        &self,
        site_namespace: Option<&str>,
    ) -> Result<Vec<SiteManifestEntry>, DictionaryError> {
        let guard = self.lock_manifest()?;
        let filter = site_namespace
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| normalize_site_scope(s, None).0);
        Ok(guard
            .sites
            .values()
            .filter(|e| match &filter {
                Some(ns) => &e.site_namespace == ns,
                None => true,
            })
            .cloned()
            .collect())
    }

    pub fn status(&self) -> Result<DictionaryStatusReport, DictionaryError> {
        let sites: Vec<SiteManifestEntry> = {
            let guard = self.lock_manifest()?;
            guard.sites.values().cloned().collect()
        };
        let schema_version = {
            let guard = self.lock_manifest()?;
            guard.schema_version
        };
        let conn = self.lock_user()?;
        let count_of = |sql: &str| -> Result<usize, DictionaryError> {
            let n: i64 = conn.query_row(sql, [], |r| r.get(0))?;
            Ok(n.max(0) as usize)
        };
        Ok(DictionaryStatusReport {
            dictionaries_dir: manifest_path(&self.dict_dir)
                .parent()
                .unwrap_or(&self.dict_dir)
                .display()
                .to_string(),
            tag_user_db_in_memory: self.tag_user_db_in_memory,
            schema_version,
            site_count: sites.len(),
            sites,
            user_override_count: count_of("SELECT COUNT(*) FROM user_tag_overrides")?,
            user_alias_count: count_of("SELECT COUNT(*) FROM user_tag_aliases")?,
            online_cache_count: count_of("SELECT COUNT(*) FROM online_tag_cache")?,
            observed_archive_tag_count: count_of("SELECT COUNT(*) FROM observed_archive_tags")?,
            bookmark_local_tag_count: count_of("SELECT COUNT(*) FROM bookmark_local_tags")?,
        })
    }

    pub fn set_user_override(
        &self,
        site: &str,
        service: Option<&str>,
        raw_tag: &str,
        locale: &str,
        display_name: &str,
        is_locked: bool,
        note: &str,
    ) -> Result<UserOverrideRecord, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, service);
        let raw = raw_tag.trim();
        let display = display_name.trim();
        let loc = if locale.trim().is_empty() {
            "zh_CN"
        } else {
            locale.trim()
        };
        if raw.is_empty() || display.is_empty() {
            return Err(DictionaryError::InvalidArgument(
                "raw_tag and display_name must not be empty".into(),
            ));
        }
        let rec_key = crate::sync_state::composite_key_4(&ns, &scope, raw, loc);
        let mut conn = self.lock_user()?;
        let tx = conn.transaction()?;
        let now = crate::sync_state::monotonic_write_ts(
            &tx,
            "user_tag_overrides",
            &rec_key,
            now_epoch_ms(),
        )?;
        tx.execute(
            "INSERT INTO user_tag_overrides
             (site_namespace, sub_scope, raw_tag, locale, display_name, is_locked, note, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(site_namespace, sub_scope, raw_tag, locale) DO UPDATE SET
               display_name = excluded.display_name,
               is_locked = excluded.is_locked,
               note = excluded.note,
               updated_at = excluded.updated_at",
            params![
                ns,
                scope,
                raw,
                loc,
                display,
                i64::from(is_locked),
                note.trim(),
                now
            ],
        )?;
        crate::sync_state::clear_tombstone(&tx, "user_tag_overrides", &rec_key)?;
        tx.commit()?;
        Ok(UserOverrideRecord {
            site_namespace: ns,
            sub_scope: scope,
            raw_tag: raw.to_string(),
            locale: loc.to_string(),
            display_name: display.to_string(),
            is_locked,
            note: note.trim().to_string(),
            updated_at: now,
        })
    }

    pub fn delete_user_override(
        &self,
        site: &str,
        service: Option<&str>,
        raw_tag: &str,
        locale: &str,
    ) -> Result<usize, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, service);
        let loc = if locale.trim().is_empty() {
            "zh_CN"
        } else {
            locale.trim()
        };
        let raw = raw_tag.trim();
        let rec_key = crate::sync_state::composite_key_4(&ns, &scope, raw, loc);
        let mut conn = self.lock_user()?;
        let tx = conn.transaction()?;
        let prev_ts: Option<i64> = tx
            .query_row(
                "SELECT updated_at FROM user_tag_overrides
                 WHERE site_namespace = ?1 AND sub_scope = ?2 AND raw_tag = ?3 AND locale = ?4",
                params![ns, scope, raw, loc],
                |r| r.get(0),
            )
            .optional()?;
        let affected = tx.execute(
            "DELETE FROM user_tag_overrides
             WHERE site_namespace = ?1 AND sub_scope = ?2 AND raw_tag = ?3 AND locale = ?4",
            params![ns, scope, raw, loc],
        )?;
        if affected > 0 {
            let deleted_at = now_epoch_ms().max(prev_ts.unwrap_or(0) + 1);
            crate::sync_state::upsert_tombstone(&tx, "user_tag_overrides", &rec_key, deleted_at)?;
        }
        tx.commit()?;
        Ok(affected)
    }

    pub fn add_user_alias(
        &self,
        site: &str,
        service: Option<&str>,
        alias: &str,
        target_canonical: &str,
        locale: &str,
    ) -> Result<UserAliasRecord, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, service);
        let a = alias.trim();
        let target = target_canonical.trim();
        if a.is_empty() || target.is_empty() {
            return Err(DictionaryError::InvalidArgument(
                "alias and target_canonical must not be empty".into(),
            ));
        }
        let loc = if locale.trim().is_empty() {
            "zh_CN"
        } else {
            locale.trim()
        };
        let rec_key = crate::sync_state::composite_key_4(&ns, &scope, a, loc);
        let mut conn = self.lock_user()?;
        let tx = conn.transaction()?;
        let now = crate::sync_state::monotonic_write_ts(
            &tx,
            "user_tag_aliases",
            &rec_key,
            now_epoch_ms(),
        )?;
        tx.execute(
            "INSERT INTO user_tag_aliases
             (site_namespace, sub_scope, alias, target_canonical, locale, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(site_namespace, sub_scope, alias, locale) DO UPDATE SET
               target_canonical = excluded.target_canonical,
               updated_at = excluded.updated_at",
            params![ns, scope, a, target, loc, now],
        )?;
        crate::sync_state::clear_tombstone(&tx, "user_tag_aliases", &rec_key)?;
        tx.commit()?;
        Ok(UserAliasRecord {
            site_namespace: ns,
            sub_scope: scope,
            alias: a.to_string(),
            target_canonical: target.to_string(),
            locale: loc.to_string(),
            updated_at: now,
        })
    }

    pub fn delete_user_alias(
        &self,
        site: &str,
        service: Option<&str>,
        alias: &str,
        locale: &str,
    ) -> Result<usize, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, service);
        let loc = if locale.trim().is_empty() {
            "zh_CN"
        } else {
            locale.trim()
        };
        let clean = alias.trim();
        let rec_key = crate::sync_state::composite_key_4(&ns, &scope, clean, loc);
        let mut conn = self.lock_user()?;
        let tx = conn.transaction()?;
        let prev_ts: Option<i64> = tx
            .query_row(
                "SELECT updated_at FROM user_tag_aliases
                 WHERE site_namespace = ?1 AND sub_scope = ?2 AND alias = ?3 AND locale = ?4",
                params![ns, scope, clean, loc],
                |r| r.get(0),
            )
            .optional()?;
        let affected = tx.execute(
            "DELETE FROM user_tag_aliases
             WHERE site_namespace = ?1 AND sub_scope = ?2 AND alias = ?3 AND locale = ?4",
            params![ns, scope, clean, loc],
        )?;
        if affected > 0 {
            let deleted_at = now_epoch_ms().max(prev_ts.unwrap_or(0) + 1);
            crate::sync_state::upsert_tombstone(&tx, "user_tag_aliases", &rec_key, deleted_at)?;
        }
        tx.commit()?;
        Ok(affected)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_online_cache(
        &self,
        site: &str,
        service: Option<&str>,
        raw_tag: &str,
        locale: &str,
        display_name: &str,
        en_name: &str,
        description: &str,
        category: &str,
        source: TranslationSource,
        revision: &str,
        confidence: f64,
        ttl_ms: Option<i64>,
    ) -> Result<(), DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, service);
        let raw = raw_tag.trim();
        if raw.is_empty() {
            return Ok(());
        }
        let loc = if locale.trim().is_empty() {
            "zh_CN"
        } else {
            locale.trim()
        };
        let now = now_epoch_ms();
        let expires_at = ttl_ms.map(|ttl| now.saturating_add(ttl));
        let conn = self.lock_user()?;
        conn.execute(
            "INSERT INTO online_tag_cache
             (site_namespace, sub_scope, raw_tag, locale, display_name, en_name, description, category,
              source, revision, confidence, priority_rank, fetched_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(site_namespace, sub_scope, raw_tag, locale, source) DO UPDATE SET
               display_name = CASE WHEN excluded.display_name <> '' THEN excluded.display_name ELSE online_tag_cache.display_name END,
               en_name = CASE WHEN excluded.en_name <> '' THEN excluded.en_name ELSE online_tag_cache.en_name END,
               description = CASE WHEN excluded.description <> '' THEN excluded.description ELSE online_tag_cache.description END,
               category = CASE WHEN excluded.category <> '' THEN excluded.category ELSE online_tag_cache.category END,
               revision = excluded.revision,
               confidence = excluded.confidence,
               priority_rank = excluded.priority_rank,
               fetched_at = excluded.fetched_at,
               expires_at = excluded.expires_at",
            params![
                ns,
                scope,
                raw,
                loc,
                display_name.trim(),
                en_name.trim(),
                description.trim(),
                category.trim(),
                source.as_str(),
                revision.trim(),
                confidence,
                source.priority_rank(),
                now,
                expires_at
            ],
        )?;
        Ok(())
    }

    pub fn record_observed_archive_tags(
        &self,
        site: &str,
        service: &str,
        creator_id: &str,
        raw_tags: &[String],
    ) -> Result<usize, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, Some(service));
        if scope.is_empty() {
            return Err(DictionaryError::InvalidArgument(
                "creator archive observed tags require a non-empty service".into(),
            ));
        }
        let creator = creator_id.trim();
        let now = now_epoch_ms();
        let mut conn = self.lock_user()?;
        let tx = conn.transaction()?;
        let mut recorded = 0usize;
        for raw in raw_tags {
            let tag = raw.trim();
            if tag.is_empty() {
                continue;
            }
            tx.execute(
                "INSERT INTO observed_archive_tags
                 (site_namespace, service, creator_id, raw_tag, post_count, first_seen_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5)
                 ON CONFLICT(site_namespace, service, creator_id, raw_tag) DO UPDATE SET
                   post_count = observed_archive_tags.post_count + 1,
                   last_seen_at = excluded.last_seen_at",
                params![ns, scope, creator, tag, now],
            )?;
            recorded += 1;
        }
        tx.commit()?;
        Ok(recorded)
    }

    pub fn list_observed_archive_tags(
        &self,
        site: &str,
        service: &str,
        creator_id: Option<&str>,
        keyword: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ObservedArchiveTagRecord>, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, Some(service));
        let creator = creator_id.map(str::trim).filter(|s| !s.is_empty());
        let kw = keyword
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let conn = self.lock_user()?;
        let mut stmt = conn.prepare(
            "SELECT site_namespace, service, creator_id, raw_tag, post_count, first_seen_at, last_seen_at
             FROM observed_archive_tags
             WHERE site_namespace = ?1 AND (?2 = '' OR service = ?2)
             ORDER BY post_count DESC, last_seen_at DESC",
        )?;
        let rows = stmt.query_map(params![ns, scope], |r| {
            Ok(ObservedArchiveTagRecord {
                site_namespace: r.get(0)?,
                service: r.get(1)?,
                creator_id: r.get(2)?,
                raw_tag: r.get(3)?,
                post_count: r.get(4)?,
                first_seen_at: r.get(5)?,
                last_seen_at: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some(c) = creator {
                if item.creator_id != c {
                    continue;
                }
            }
            if let Some(ref k) = kw {
                if !item.raw_tag.to_ascii_lowercase().contains(k) {
                    continue;
                }
            }
            out.push(item);
            if out.len() >= limit.max(1) {
                break;
            }
        }
        Ok(out)
    }

    pub fn patch_bookmark_local_tags(
        &self,
        source: &str,
        service: Option<&str>,
        work_id: &str,
        add_tags: &[String],
        remove_tags: &[String],
    ) -> Result<Vec<String>, DictionaryError> {
        let (ns, scope) = normalize_site_scope(source, service);
        let wid = work_id.trim();
        if wid.is_empty() {
            return Err(DictionaryError::InvalidArgument(
                "work_id must not be empty".into(),
            ));
        }
        let base_now = now_epoch_ms();
        let mut conn = self.lock_user()?;
        let tx = conn.transaction()?;
        for rm in remove_tags {
            let clean = rm.trim();
            if !clean.is_empty() {
                let rec_key = crate::sync_state::composite_key_4(&ns, &scope, wid, clean);
                let prev_ts: Option<i64> = tx
                    .query_row(
                        "SELECT created_at FROM bookmark_local_tags
                         WHERE source_id = ?1 AND service = ?2 AND work_id = ?3 AND tag = ?4",
                        params![ns, scope, wid, clean],
                        |r| r.get(0),
                    )
                    .optional()?;
                let affected = tx.execute(
                    "DELETE FROM bookmark_local_tags WHERE source_id = ?1 AND service = ?2 AND work_id = ?3 AND tag = ?4",
                    params![ns, scope, wid, clean],
                )?;
                if affected > 0 {
                    let deleted_at = base_now.max(prev_ts.unwrap_or(0) + 1);
                    crate::sync_state::upsert_tombstone(
                        &tx,
                        "bookmark_local_tags",
                        &rec_key,
                        deleted_at,
                    )?;
                }
            }
        }
        for add in add_tags {
            let clean = add.trim();
            if !clean.is_empty() {
                let rec_key = crate::sync_state::composite_key_4(&ns, &scope, wid, clean);
                let ts = crate::sync_state::monotonic_write_ts(
                    &tx,
                    "bookmark_local_tags",
                    &rec_key,
                    base_now,
                )?;
                tx.execute(
                    "INSERT OR IGNORE INTO bookmark_local_tags (source_id, service, work_id, tag, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![ns, scope, wid, clean, ts],
                )?;
                crate::sync_state::clear_tombstone(&tx, "bookmark_local_tags", &rec_key)?;
            }
        }
        tx.commit()?;
        drop(conn);
        self.list_bookmark_local_tags(source, service, wid)
    }

    pub fn list_bookmark_local_tags(
        &self,
        source: &str,
        service: Option<&str>,
        work_id: &str,
    ) -> Result<Vec<String>, DictionaryError> {
        let (ns, scope) = normalize_site_scope(source, service);
        let conn = self.lock_user()?;
        let mut stmt = conn.prepare(
            "SELECT tag FROM bookmark_local_tags
             WHERE source_id = ?1 AND service = ?2 AND work_id = ?3
             ORDER BY tag ASC",
        )?;
        let rows = stmt.query_map(params![ns, scope, work_id.trim()], |r| r.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_works_by_local_tag(
        &self,
        source: &str,
        service: Option<&str>,
        local_tag: &str,
    ) -> Result<Vec<String>, DictionaryError> {
        let (ns, scope) = normalize_site_scope(source, service);
        let conn = self.lock_user()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT work_id FROM bookmark_local_tags
             WHERE source_id = ?1 AND (?2 = '' OR service = ?2) AND tag = ?3
             ORDER BY created_at DESC, work_id ASC",
        )?;
        let rows = stmt.query_map(params![ns, scope, local_tag.trim()], |r| r.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn lookup(
        &self,
        site: &str,
        service: Option<&str>,
        tag: &str,
        locale: &str,
    ) -> Result<Option<ResolvedTagCard>, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, service);
        let query = tag.trim();
        if query.is_empty() {
            return Ok(None);
        }
        let loc = if locale.trim().is_empty() {
            "zh_CN"
        } else {
            locale.trim()
        };
        self.with_public_conn(&ns, |pub_conn| {
            self.resolve_exact_card(pub_conn, &ns, &scope, query, loc)
        })
    }

    pub fn search(
        &self,
        site: &str,
        service: Option<&str>,
        query: &str,
        locale: &str,
        limit: usize,
    ) -> Result<Vec<ResolvedTagCard>, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, service);
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let loc = if locale.trim().is_empty() {
            "zh_CN"
        } else {
            locale.trim()
        };
        let cap = limit.clamp(1, 200);
        self.with_public_conn(&ns, |pub_conn| {
            self.search_cards(pub_conn, &ns, &scope, q, loc, cap)
        })
    }

    pub fn translate_batch(
        &self,
        site: &str,
        service: Option<&str>,
        tags: &[String],
        locale: &str,
    ) -> Result<Vec<Option<ResolvedTagCard>>, DictionaryError> {
        let mut out = Vec::with_capacity(tags.len());
        for tag in tags {
            out.push(self.lookup(site, service, tag, locale)?);
        }
        Ok(out)
    }

    pub fn resolve_for_remote(
        &self,
        site: &str,
        service: Option<&str>,
        tags: &[String],
        mode: RemoteTagResolutionMode,
        locale: &str,
    ) -> Result<RemoteTagResolutionReport, DictionaryError> {
        let (ns, scope) = normalize_site_scope(site, service);
        let loc = if locale.trim().is_empty() {
            "zh_CN"
        } else {
            locale.trim()
        };
        self.with_public_conn(&ns, |pub_conn| {
            resolver::resolve_for_remote_with_conn(self, pub_conn, &ns, &scope, tags, mode, loc)
        })
    }

    pub fn cross_site_links(
        &self,
        source_site: &str,
        target_site: &str,
        source_tag: &str,
    ) -> Result<Vec<CrossLinkRecord>, DictionaryError> {
        let (src_ns, _) = normalize_site_scope(source_site, None);
        let (tgt_ns, _) = normalize_site_scope(target_site, None);
        if is_creator_archive_site(&src_ns) || is_creator_archive_site(&tgt_ns) {
            // CreatorArchive services do not cross-inherit Booru/Pixiv entries.
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        self.with_public_conn("cross_links", |cross_conn| {
            let Some(conn) = cross_conn else {
                return Ok(());
            };
            let mut stmt = conn.prepare(
                "SELECT source_site, source_canonical, target_site, target_canonical, confidence, source
                 FROM cross_links
                 WHERE (source_site = ?1 AND target_site = ?2 AND LOWER(source_canonical) = LOWER(?3))
                    OR (source_site = ?2 AND target_site = ?1 AND LOWER(target_canonical) = LOWER(?3))
                 ORDER BY confidence DESC",
            )?;
            let rows = stmt.query_map(params![src_ns, tgt_ns, source_tag.trim()], |r| {
                let s0: String = r.get(0)?;
                let c0: String = r.get(1)?;
                let s1: String = r.get(2)?;
                let c1: String = r.get(3)?;
                let conf: f64 = r.get(4)?;
                let src_label: String = r.get(5)?;
                if s0 == src_ns {
                    Ok(CrossLinkRecord {
                        source_site: s0,
                        source_canonical: c0,
                        target_site: s1,
                        target_canonical: c1,
                        confidence: conf,
                        source: src_label,
                    })
                } else {
                    Ok(CrossLinkRecord {
                        source_site: s1,
                        source_canonical: c1,
                        target_site: s0,
                        target_canonical: c0,
                        confidence: conf,
                        source: src_label,
                    })
                }
            })?;
            for row in rows {
                results.push(row?);
            }
            Ok(())
        })?;
        Ok(results)
    }
}
