use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::models::{UserAliasRecord, UserOverrideRecord};
use crate::store::{DictionaryError, DictionaryStore, normalize_site_scope};

pub(crate) fn composite_key_4(a: &str, b: &str, c: &str, d: &str) -> String {
    serde_json::to_string(&(a, b, c, d)).unwrap_or_default()
}

pub(crate) fn parse_composite_key_4(raw: &str) -> Option<(String, String, String, String)> {
    serde_json::from_str::<(String, String, String, String)>(raw).ok()
}

pub(crate) fn monotonic_write_ts(
    conn: &Connection,
    table_name: &str,
    record_key: &str,
    now_ms: i64,
) -> Result<i64, DictionaryError> {
    let tomb_ts: Option<i64> = conn
        .query_row(
            "SELECT deleted_at FROM user_sync_tombstones WHERE table_name = ?1 AND record_key = ?2",
            params![table_name, record_key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(now_ms.max(tomb_ts.unwrap_or(0) + 1))
}

pub(crate) fn upsert_tombstone(
    conn: &Connection,
    table_name: &str,
    record_key: &str,
    deleted_at: i64,
) -> Result<(), DictionaryError> {
    conn.execute(
        "INSERT INTO user_sync_tombstones (table_name, record_key, deleted_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(table_name, record_key) DO UPDATE SET
           deleted_at = MAX(user_sync_tombstones.deleted_at, excluded.deleted_at)",
        params![table_name, record_key, deleted_at],
    )?;
    Ok(())
}

pub(crate) fn clear_tombstone(
    conn: &Connection,
    table_name: &str,
    record_key: &str,
) -> Result<(), DictionaryError> {
    conn.execute(
        "DELETE FROM user_sync_tombstones WHERE table_name = ?1 AND record_key = ?2",
        params![table_name, record_key],
    )?;
    Ok(())
}

fn tombstone_ts(
    conn: &Connection,
    table_name: &str,
    record_key: &str,
) -> Result<i64, DictionaryError> {
    Ok(conn
        .query_row(
            "SELECT deleted_at FROM user_sync_tombstones WHERE table_name = ?1 AND record_key = ?2",
            params![table_name, record_key],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0))
}

impl DictionaryStore {
    pub fn list_user_overrides(
        &self,
        site: Option<&str>,
        service: Option<&str>,
        locale: Option<&str>,
    ) -> Result<Vec<UserOverrideRecord>, DictionaryError> {
        let scope_filter = site
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| normalize_site_scope(s, service));
        let loc = locale.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.lock_user()?;
        let mut stmt = conn.prepare(
            "SELECT site_namespace, sub_scope, raw_tag, locale, display_name, is_locked, note, updated_at
             FROM user_tag_overrides
             ORDER BY updated_at DESC, raw_tag ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(UserOverrideRecord {
                site_namespace: r.get(0)?,
                sub_scope: r.get(1)?,
                raw_tag: r.get(2)?,
                locale: r.get(3)?,
                display_name: r.get(4)?,
                is_locked: r.get::<_, i64>(5)? != 0,
                note: r.get(6)?,
                updated_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some((ref ns, ref sub)) = scope_filter
                && (&item.site_namespace != ns || (!sub.is_empty() && &item.sub_scope != sub))
            {
                continue;
            }
            if let Some(l) = loc
                && !item.locale.eq_ignore_ascii_case(l)
            {
                continue;
            }
            out.push(item);
        }
        Ok(out)
    }

    pub fn list_user_aliases(
        &self,
        site: Option<&str>,
        service: Option<&str>,
        locale: Option<&str>,
    ) -> Result<Vec<UserAliasRecord>, DictionaryError> {
        let scope_filter = site
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| normalize_site_scope(s, service));
        let loc = locale.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.lock_user()?;
        let mut stmt = conn.prepare(
            "SELECT site_namespace, sub_scope, alias, target_canonical, locale, updated_at
             FROM user_tag_aliases
             ORDER BY updated_at DESC, alias ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(UserAliasRecord {
                site_namespace: r.get(0)?,
                sub_scope: r.get(1)?,
                alias: r.get(2)?,
                target_canonical: r.get(3)?,
                locale: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some((ref ns, ref sub)) = scope_filter
                && (&item.site_namespace != ns || (!sub.is_empty() && &item.sub_scope != sub))
            {
                continue;
            }
            if let Some(l) = loc
                && !item.locale.eq_ignore_ascii_case(l)
            {
                continue;
            }
            out.push(item);
        }
        Ok(out)
    }

    /// Exports Layer 3 persistent user assets (`user_tag_overrides`, `user_tag_aliases`,
    /// `bookmark_local_tags` + explicit tombstones) in deterministic sorted JSON for cloud sync
    /// and ZIP backup. Never includes public dictionaries or transient online/archive caches.
    pub fn export_user_sync_state(&self) -> Result<Value, DictionaryError> {
        let conn = self.lock_user()?;
        let mut overrides = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT site_namespace, sub_scope, raw_tag, locale, display_name, is_locked, note, updated_at
                 FROM user_tag_overrides
                 ORDER BY site_namespace ASC, sub_scope ASC, raw_tag ASC, locale ASC",
            )?;
            for row in stmt.query_map([], |r| {
                Ok(json!({
                    "siteNamespace": r.get::<_, String>(0)?,
                    "subScope": r.get::<_, String>(1)?,
                    "rawTag": r.get::<_, String>(2)?,
                    "locale": r.get::<_, String>(3)?,
                    "displayName": r.get::<_, String>(4)?,
                    "isLocked": r.get::<_, i64>(5)? != 0,
                    "note": r.get::<_, String>(6)?,
                    "updatedAt": r.get::<_, i64>(7)?,
                    "deleted": false,
                }))
            })? {
                overrides.push(row?);
            }
        }

        let mut aliases = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT site_namespace, sub_scope, alias, target_canonical, locale, updated_at
                 FROM user_tag_aliases
                 ORDER BY site_namespace ASC, sub_scope ASC, alias ASC, locale ASC",
            )?;
            for row in stmt.query_map([], |r| {
                Ok(json!({
                    "siteNamespace": r.get::<_, String>(0)?,
                    "subScope": r.get::<_, String>(1)?,
                    "alias": r.get::<_, String>(2)?,
                    "targetCanonical": r.get::<_, String>(3)?,
                    "locale": r.get::<_, String>(4)?,
                    "updatedAt": r.get::<_, i64>(5)?,
                    "deleted": false,
                }))
            })? {
                aliases.push(row?);
            }
        }

        let mut local_tags = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT source_id, service, work_id, tag, created_at
                 FROM bookmark_local_tags
                 ORDER BY source_id ASC, service ASC, work_id ASC, tag ASC",
            )?;
            for row in stmt.query_map([], |r| {
                let ts = r.get::<_, i64>(4)?;
                Ok(json!({
                    "sourceId": r.get::<_, String>(0)?,
                    "service": r.get::<_, String>(1)?,
                    "workId": r.get::<_, String>(2)?,
                    "tag": r.get::<_, String>(3)?,
                    "createdAt": ts,
                    "updatedAt": ts,
                    "deleted": false,
                }))
            })? {
                local_tags.push(row?);
            }
        }

        {
            let mut stmt = conn.prepare(
                "SELECT table_name, record_key, deleted_at
                 FROM user_sync_tombstones
                 ORDER BY table_name ASC, record_key ASC",
            )?;
            for row in stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })? {
                let (tbl, rec_key, deleted_at) = row?;
                let Some((a, b, c, d)) = parse_composite_key_4(&rec_key) else {
                    continue;
                };
                match tbl.as_str() {
                    "user_tag_overrides" => overrides.push(json!({
                        "siteNamespace": a,
                        "subScope": b,
                        "rawTag": c,
                        "locale": d,
                        "displayName": "",
                        "isLocked": false,
                        "note": "",
                        "updatedAt": deleted_at,
                        "deleted": true,
                    })),
                    "user_tag_aliases" => aliases.push(json!({
                        "siteNamespace": a,
                        "subScope": b,
                        "alias": c,
                        "targetCanonical": "",
                        "locale": d,
                        "updatedAt": deleted_at,
                        "deleted": true,
                    })),
                    "bookmark_local_tags" => local_tags.push(json!({
                        "sourceId": a,
                        "service": b,
                        "workId": c,
                        "tag": d,
                        "createdAt": 0,
                        "updatedAt": deleted_at,
                        "deleted": true,
                    })),
                    _ => {}
                }
            }
        }

        overrides.sort_by_key(|v| {
            (
                v["siteNamespace"].as_str().unwrap_or("").to_string(),
                v["subScope"].as_str().unwrap_or("").to_string(),
                v["rawTag"].as_str().unwrap_or("").to_string(),
                v["locale"].as_str().unwrap_or("").to_string(),
            )
        });
        aliases.sort_by_key(|v| {
            (
                v["siteNamespace"].as_str().unwrap_or("").to_string(),
                v["subScope"].as_str().unwrap_or("").to_string(),
                v["alias"].as_str().unwrap_or("").to_string(),
                v["locale"].as_str().unwrap_or("").to_string(),
            )
        });
        local_tags.sort_by_key(|v| {
            (
                v["sourceId"].as_str().unwrap_or("").to_string(),
                v["service"].as_str().unwrap_or("").to_string(),
                v["workId"].as_str().unwrap_or("").to_string(),
                v["tag"].as_str().unwrap_or("").to_string(),
            )
        });

        Ok(json!({
            "overrides": overrides,
            "aliases": aliases,
            "bookmarkLocalTags": local_tags,
        }))
    }

    /// Transactionally applies merged cloud/backup `tagDictionaryUser` state using per-record
    /// LWW comparison against both active rows and tombstones.
    pub fn apply_user_sync_state(&self, val: &Value) -> Result<usize, DictionaryError> {
        let Some(obj) = val.as_object() else {
            return Ok(0);
        };
        let mut conn = self.lock_user()?;
        let tx = conn.transaction()?;
        let mut applied = 0usize;

        for row in obj
            .get("overrides")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let ns = row["siteNamespace"].as_str().unwrap_or("").trim();
            let sub = row["subScope"].as_str().unwrap_or("").trim();
            let raw = row["rawTag"].as_str().unwrap_or("").trim();
            let loc = row["locale"].as_str().unwrap_or("zh_CN").trim();
            if ns.is_empty() || raw.is_empty() {
                continue;
            }
            let incoming_ts = row["updatedAt"].as_i64().unwrap_or(0);
            let deleted = row["deleted"].as_bool().unwrap_or(false);
            let rec_key = composite_key_4(ns, sub, raw, loc);
            let cur_row_ts: i64 = tx
                .query_row(
                    "SELECT updated_at FROM user_tag_overrides
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND raw_tag = ?3 AND locale = ?4",
                    params![ns, sub, raw, loc],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let existing_ts = cur_row_ts.max(tombstone_ts(&tx, "user_tag_overrides", &rec_key)?);
            if incoming_ts < existing_ts {
                continue;
            }
            if deleted {
                tx.execute(
                    "DELETE FROM user_tag_overrides
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND raw_tag = ?3 AND locale = ?4",
                    params![ns, sub, raw, loc],
                )?;
                upsert_tombstone(&tx, "user_tag_overrides", &rec_key, incoming_ts)?;
                applied += 1;
            } else {
                let display = row["displayName"].as_str().unwrap_or("").trim();
                if display.is_empty() {
                    continue;
                }
                let locked = row["isLocked"].as_bool().unwrap_or(false);
                let note = row["note"].as_str().unwrap_or("").trim();
                tx.execute(
                    "INSERT INTO user_tag_overrides
                     (site_namespace, sub_scope, raw_tag, locale, display_name, is_locked, note, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(site_namespace, sub_scope, raw_tag, locale) DO UPDATE SET
                       display_name = excluded.display_name,
                       is_locked = excluded.is_locked,
                       note = excluded.note,
                       updated_at = excluded.updated_at",
                    params![ns, sub, raw, loc, display, i64::from(locked), note, incoming_ts],
                )?;
                clear_tombstone(&tx, "user_tag_overrides", &rec_key)?;
                applied += 1;
            }
        }

        for row in obj
            .get("aliases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let ns = row["siteNamespace"].as_str().unwrap_or("").trim();
            let sub = row["subScope"].as_str().unwrap_or("").trim();
            let alias = row["alias"].as_str().unwrap_or("").trim();
            let loc = row["locale"].as_str().unwrap_or("zh_CN").trim();
            if ns.is_empty() || alias.is_empty() {
                continue;
            }
            let incoming_ts = row["updatedAt"].as_i64().unwrap_or(0);
            let deleted = row["deleted"].as_bool().unwrap_or(false);
            let rec_key = composite_key_4(ns, sub, alias, loc);
            let cur_row_ts: i64 = tx
                .query_row(
                    "SELECT updated_at FROM user_tag_aliases
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND alias = ?3 AND locale = ?4",
                    params![ns, sub, alias, loc],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let existing_ts = cur_row_ts.max(tombstone_ts(&tx, "user_tag_aliases", &rec_key)?);
            if incoming_ts < existing_ts {
                continue;
            }
            if deleted {
                tx.execute(
                    "DELETE FROM user_tag_aliases
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND alias = ?3 AND locale = ?4",
                    params![ns, sub, alias, loc],
                )?;
                upsert_tombstone(&tx, "user_tag_aliases", &rec_key, incoming_ts)?;
                applied += 1;
            } else {
                let target = row["targetCanonical"].as_str().unwrap_or("").trim();
                if target.is_empty() {
                    continue;
                }
                tx.execute(
                    "INSERT INTO user_tag_aliases
                     (site_namespace, sub_scope, alias, target_canonical, locale, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(site_namespace, sub_scope, alias, locale) DO UPDATE SET
                       target_canonical = excluded.target_canonical,
                       updated_at = excluded.updated_at",
                    params![ns, sub, alias, target, loc, incoming_ts],
                )?;
                clear_tombstone(&tx, "user_tag_aliases", &rec_key)?;
                applied += 1;
            }
        }

        for row in obj
            .get("bookmarkLocalTags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let source_id = row["sourceId"].as_str().unwrap_or("").trim();
            let service = row["service"].as_str().unwrap_or("").trim();
            let work_id = row["workId"].as_str().unwrap_or("").trim();
            let tag = row["tag"].as_str().unwrap_or("").trim();
            if source_id.is_empty() || work_id.is_empty() || tag.is_empty() {
                continue;
            }
            let incoming_ts = row["updatedAt"]
                .as_i64()
                .or_else(|| row["createdAt"].as_i64())
                .unwrap_or(0);
            let deleted = row["deleted"].as_bool().unwrap_or(false);
            let rec_key = composite_key_4(source_id, service, work_id, tag);
            let cur_row_ts: i64 = tx
                .query_row(
                    "SELECT created_at FROM bookmark_local_tags
                     WHERE source_id = ?1 AND service = ?2 AND work_id = ?3 AND tag = ?4",
                    params![source_id, service, work_id, tag],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let existing_ts = cur_row_ts.max(tombstone_ts(&tx, "bookmark_local_tags", &rec_key)?);
            if incoming_ts < existing_ts {
                continue;
            }
            if deleted {
                tx.execute(
                    "DELETE FROM bookmark_local_tags
                     WHERE source_id = ?1 AND service = ?2 AND work_id = ?3 AND tag = ?4",
                    params![source_id, service, work_id, tag],
                )?;
                upsert_tombstone(&tx, "bookmark_local_tags", &rec_key, incoming_ts)?;
                applied += 1;
            } else {
                tx.execute(
                    "INSERT INTO bookmark_local_tags
                     (source_id, service, work_id, tag, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(source_id, service, work_id, tag) DO UPDATE SET
                       created_at = excluded.created_at",
                    params![source_id, service, work_id, tag, incoming_ts],
                )?;
                clear_tombstone(&tx, "bookmark_local_tags", &rec_key)?;
                applied += 1;
            }
        }

        tx.commit()?;
        Ok(applied)
    }
}
