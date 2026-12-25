use std::fs;
use std::io::BufRead;
use std::path::Path;

use rusqlite::{Connection, params};
use serde::Deserialize;

use crate::manifest::{SiteManifestEntry, SiteVersionEntry, save_manifest_atomic, sha256_file};
use crate::models::{ImportFormat, ImportReport};
pub use crate::parsers::ImportOptions;
use crate::parsers::{
    ExtractedTagRow, extract_from_jsonl, extract_from_po, extract_from_sqlite, is_safe_ident,
    load_active_rows_for_merge, sanitize_revision,
};
use crate::schema::{init_cross_links_db, init_public_release_db, init_wiki_release_db};
use crate::store::{DictionaryError, now_epoch_ms};

pub(crate) fn import_public_dictionary_file(
    dict_dir: &Path,
    site_namespace: &str,
    format: ImportFormat,
    source_path: &Path,
    options: &ImportOptions,
    manifest: &mut crate::manifest::DictionaryManifest,
) -> Result<ImportReport, DictionaryError> {
    if site_namespace.is_empty() || !is_safe_ident(site_namespace) {
        return Err(DictionaryError::InvalidArgument(format!(
            "invalid site namespace '{site_namespace}'"
        )));
    }
    let rev = sanitize_revision(options.revision.as_deref());
    let src_label = options
        .source_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format.as_str());
    let locale = if options.default_locale.trim().is_empty() {
        "zh_CN"
    } else {
        options.default_locale.trim()
    };

    let extracted = match format {
        ImportFormat::FfdkjPixivSqlite
        | ImportFormat::FfdkjDanbooruSqlite
        | ImportFormat::DeepghsSiteTagsSqlite => {
            extract_from_sqlite(source_path, format, &rev, src_label, locale)?
        }
        ImportFormat::JsonlPatch | ImportFormat::TagMetadataJsonl => {
            extract_from_jsonl(source_path, &rev, src_label, locale)?
        }
        ImportFormat::PoPatch => extract_from_po(source_path, &rev, locale)?,
        ImportFormat::DanbooruTagAliasesCsv => {
            let mut by_canonical: std::collections::BTreeMap<String, ExtractedTagRow> =
                std::collections::BTreeMap::new();
            crate::parsers::for_each_danbooru_alias_row(source_path, |alias, canonical| {
                let row = by_canonical
                    .entry(canonical.to_string())
                    .or_insert_with(|| {
                        ExtractedTagRow::new(canonical.to_string(), canonical.to_string())
                    });
                row.aliases.insert(alias.to_string());
                Ok(())
            })?;
            by_canonical.into_values().collect()
        }
        ImportFormat::CrossLinksJsonl => {
            return Err(DictionaryError::InvalidArgument(
                "cross_links_jsonl must target cross_links".into(),
            ));
        }
        ImportFormat::DanbooruWikiPagesCsv => {
            return Err(DictionaryError::InvalidArgument(
                "danbooru_wiki_pages_csv must be imported through the wiki release path".into(),
            ));
        }
    };

    if extracted.len() < options.min_rows {
        return Err(DictionaryError::InvalidData(format!(
            "extracted {} rows (< min_rows {}) for site '{}'",
            extracted.len(),
            options.min_rows,
            site_namespace
        )));
    }

    let is_metadata = matches!(
        format,
        ImportFormat::TagMetadataJsonl | ImportFormat::DanbooruTagAliasesCsv
    );
    let is_patch = matches!(
        format,
        ImportFormat::JsonlPatch
            | ImportFormat::PoPatch
            | ImportFormat::TagMetadataJsonl
            | ImportFormat::DanbooruTagAliasesCsv
    );
    let merged_rows: Vec<ExtractedTagRow> = if is_patch && options.merge_with_active {
        let mut base = load_active_rows_for_merge(dict_dir, site_namespace, manifest)?;
        if is_metadata {
            // Alias/other-name enrichment keys on canonical tags; never invent
            // stub rows for names the dictionary does not already carry.
            let mut by_canonical: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            for (raw, row) in &base {
                by_canonical
                    .entry(row.canonical_tag.clone())
                    .or_default()
                    .push(raw.clone());
            }
            for patch in extracted {
                let targets = by_canonical
                    .get(&patch.raw_tag)
                    .cloned()
                    .or_else(|| by_canonical.get(&patch.canonical_tag).cloned())
                    .unwrap_or_default();
                for raw in targets {
                    if let Some(entry) = base.get_mut(&raw) {
                        entry.aliases.extend(patch.aliases.iter().cloned());
                        entry.other_names.extend(patch.other_names.iter().cloned());
                        if entry.description.is_empty() && !patch.description.is_empty() {
                            entry.description = patch.description.clone();
                        }
                    }
                }
            }
            base.into_values().collect()
        } else {
            for patch in extracted {
                let entry = base.entry(patch.raw_tag.clone()).or_insert_with(|| {
                    ExtractedTagRow::new(patch.raw_tag.clone(), patch.canonical_tag.clone())
                });
                if !patch.canonical_tag.is_empty() {
                    entry.canonical_tag = patch.canonical_tag;
                }
                if !patch.category.is_empty() {
                    entry.category = patch.category;
                }
                entry.post_count = entry.post_count.max(patch.post_count);
                if !patch.description.is_empty() {
                    entry.description = patch.description;
                }
                if !patch.en_name.is_empty() {
                    entry.en_name = patch.en_name;
                }
                entry.aliases.extend(patch.aliases);
                for tr in patch.translations.into_values() {
                    entry.insert_translation(tr);
                }
            }
            base.into_values().collect()
        }
    } else {
        extracted
    };

    let release_dir = dict_dir.join("releases").join(site_namespace);
    fs::create_dir_all(&release_dir)?;
    let tmp = tempfile::NamedTempFile::new_in(&release_dir)?;
    let tmp_path = tmp.path().to_path_buf();

    let (row_count, alias_count, translation_count) = {
        let mut conn = Connection::open(&tmp_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = MEMORY;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -32768;",
        )?;
        init_public_release_db(&conn)?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO dict_meta(key, value) VALUES ('schema_version', '1'), ('site_namespace', ?1), ('revision', ?2), ('source_id', ?3)",
            params![site_namespace, rev, src_label],
        )?;
        let mut a_count = 0usize;
        let mut t_count = 0usize;
        {
            let mut stmt_tag = tx.prepare(
                "INSERT INTO dict_tags (raw_tag, canonical_tag, category, post_count, description, en_name)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut stmt_alias = tx.prepare(
                "INSERT OR IGNORE INTO dict_aliases (alias, canonical_tag, locale, source)
                 VALUES (?1, ?2, '', ?3)",
            )?;
            let mut stmt_other = tx.prepare(
                "INSERT OR IGNORE INTO dict_other_names (other_name, canonical_tag, source)
                 VALUES (?1, ?2, ?3)",
            )?;
            let mut stmt_trans = tx.prepare(
                "INSERT OR REPLACE INTO dict_translations
                 (canonical_tag, locale, display_name, source, revision, confidence, priority_rank)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            let mut stmt_fts = tx.prepare(
                "INSERT INTO dict_search_fts (raw_tag, canonical_tag, aliases_text, display_names_text, description)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for row in &merged_rows {
                stmt_tag.execute(params![
                    row.raw_tag,
                    row.canonical_tag,
                    row.category,
                    row.post_count,
                    row.description,
                    row.en_name
                ])?;
                let mut aliases_joined = Vec::with_capacity(row.aliases.len());
                for alias in &row.aliases {
                    stmt_alias.execute(params![alias, row.canonical_tag, src_label])?;
                    aliases_joined.push(alias.as_str());
                    a_count += 1;
                }
                for other in &row.other_names {
                    if !row.aliases.contains(other) {
                        stmt_other.execute(params![other, row.canonical_tag, src_label])?;
                    }
                }
                let mut displays_joined = Vec::with_capacity(row.translations.len());
                for tr in row.translations.values() {
                    stmt_trans.execute(params![
                        row.canonical_tag,
                        tr.locale,
                        tr.display_name,
                        tr.source,
                        tr.revision,
                        tr.confidence,
                        tr.priority_rank
                    ])?;
                    displays_joined.push(tr.display_name.as_str());
                    t_count += 1;
                }
                stmt_fts.execute(params![
                    row.raw_tag,
                    row.canonical_tag,
                    aliases_joined.join(" "),
                    displays_joined.join(" "),
                    row.description
                ])?;
            }
        }
        tx.commit()?;
        conn.execute_batch("PRAGMA synchronous = NORMAL;")?;

        let integrity: String = conn.query_row("PRAGMA integrity_check;", [], |r| r.get(0))?;
        if !integrity.eq_ignore_ascii_case("ok") {
            return Err(DictionaryError::InvalidData(format!(
                "built dictionary DB failed integrity_check: {integrity}"
            )));
        }
        let mut fk_stmt = conn.prepare("PRAGMA foreign_key_check;")?;
        if fk_stmt.exists([])? {
            return Err(DictionaryError::InvalidData(
                "built dictionary DB failed foreign_key_check".into(),
            ));
        }
        (merged_rows.len(), a_count, t_count)
    };

    let rel_path = format!("releases/{site_namespace}/rev-{rev}.sqlite");
    let final_path = dict_dir.join(&rel_path);
    tmp.persist(&final_path)
        .map_err(|e| DictionaryError::Io(e.error))?;
    let sha256 = sha256_file(&final_path)?;
    let now = now_epoch_ms();

    let existing = manifest.sites.get(site_namespace).cloned();
    let prev_rev = existing
        .as_ref()
        .map(|e| e.active_rev.clone())
        .filter(|prev| prev != &rev)
        .or_else(|| existing.as_ref().and_then(|e| e.prev_rev.clone()));
    let mut versions = existing.map(|e| e.versions).unwrap_or_default();
    versions.retain(|v| v.revision != rev);
    versions.push(SiteVersionEntry {
        revision: rev.clone(),
        file_rel_path: rel_path.clone(),
        sha256: sha256.clone(),
        row_count,
        alias_count,
        translation_count,
        source_id: src_label.to_string(),
        format: format.as_str().to_string(),
        created_at: now,
    });

    manifest.sites.insert(
        site_namespace.to_string(),
        SiteManifestEntry {
            site_namespace: site_namespace.to_string(),
            active_rev: rev.clone(),
            prev_rev: prev_rev.clone(),
            file_rel_path: rel_path,
            sha256: sha256.clone(),
            row_count,
            updated_at: now,
            versions,
        },
    );
    save_manifest_atomic(dict_dir, manifest)?;

    Ok(ImportReport {
        site_namespace: site_namespace.to_string(),
        format: format.as_str().to_string(),
        revision: rev,
        row_count,
        alias_count,
        translation_count,
        sha256,
        release_path: final_path.display().to_string(),
        rollback_available: prev_rev.is_some(),
    })
}

/// Builds the dedicated `<site>_wiki` release from a wiki-page CSV dump.
///
/// The tag dictionary is left untouched: wiki refreshes get their own
/// revision, rollback entry and SHA-256, and the derived `cross_links` layer
/// joins both at query/rebuild time.
pub(crate) fn import_wiki_pages_csv(
    dict_dir: &Path,
    site_namespace: &str,
    source_path: &Path,
    options: &ImportOptions,
    manifest: &mut crate::manifest::DictionaryManifest,
) -> Result<ImportReport, DictionaryError> {
    let ns = format!("{site_namespace}_wiki");
    if !is_safe_ident(&ns) {
        return Err(DictionaryError::InvalidArgument(format!(
            "invalid wiki namespace '{ns}'"
        )));
    }
    let rev = sanitize_revision(options.revision.as_deref());
    let src_label = options
        .source_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("danbooru_wiki_pages_csv");
    let release_dir = dict_dir.join("releases").join(&ns);
    fs::create_dir_all(&release_dir)?;
    let tmp = tempfile::NamedTempFile::new_in(&release_dir)?;
    let tmp_path = tmp.path().to_path_buf();

    let (pages, name_rows);
    {
        let mut conn = Connection::open(&tmp_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = MEMORY;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -32768;",
        )?;
        init_wiki_release_db(&conn)?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO dict_meta(key, value) VALUES ('schema_version', '1'), ('site_namespace', ?1), ('revision', ?2), ('source_id', ?3)",
            params![ns, rev, src_label],
        )?;
        (pages, name_rows) = {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO wiki_other_names (other_name, canonical_tag) VALUES (?1, ?2)",
            )?;
            crate::parsers::for_each_danbooru_wiki_row(source_path, |title, names| {
                for name in names {
                    stmt.execute(params![name, title])?;
                }
                Ok(())
            })?
        };
        tx.commit()?;
        let integrity: String = conn.query_row("PRAGMA integrity_check;", [], |r| r.get(0))?;
        if !integrity.eq_ignore_ascii_case("ok") {
            return Err(DictionaryError::InvalidData(format!(
                "built wiki release DB failed integrity_check: {integrity}"
            )));
        }
    }
    if name_rows < options.min_rows {
        return Err(DictionaryError::InvalidData(format!(
            "extracted {name_rows} wiki other_names (< min_rows {})",
            options.min_rows
        )));
    }

    let rel_path = format!("releases/{ns}/rev-{rev}.sqlite");
    let final_path = dict_dir.join(&rel_path);
    tmp.persist(&final_path)
        .map_err(|e| DictionaryError::Io(e.error))?;
    let sha256 = sha256_file(&final_path)?;
    let now = now_epoch_ms();

    let existing = manifest.sites.get(&ns).cloned();
    let prev_rev = existing
        .as_ref()
        .map(|e| e.active_rev.clone())
        .filter(|prev| prev != &rev);
    let mut versions = existing.map(|e| e.versions).unwrap_or_default();
    versions.retain(|v| v.revision != rev);
    versions.push(SiteVersionEntry {
        revision: rev.clone(),
        file_rel_path: rel_path.clone(),
        sha256: sha256.clone(),
        row_count: name_rows,
        alias_count: pages,
        translation_count: 0,
        source_id: src_label.to_string(),
        format: ImportFormat::DanbooruWikiPagesCsv.as_str().to_string(),
        created_at: now,
    });
    manifest.sites.insert(
        ns.clone(),
        SiteManifestEntry {
            site_namespace: ns.clone(),
            active_rev: rev.clone(),
            prev_rev: prev_rev.clone(),
            file_rel_path: rel_path,
            sha256: sha256.clone(),
            row_count: name_rows,
            updated_at: now,
            versions,
        },
    );
    save_manifest_atomic(dict_dir, manifest)?;
    Ok(ImportReport {
        site_namespace: ns,
        format: ImportFormat::DanbooruWikiPagesCsv.as_str().to_string(),
        revision: rev,
        row_count: name_rows,
        alias_count: pages,
        translation_count: 0,
        sha256,
        release_path: final_path.display().to_string(),
        rollback_available: prev_rev.is_some(),
    })
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CrossLinkInput {
    pub(crate) source_site: String,
    pub(crate) source_canonical: String,
    pub(crate) target_site: String,
    pub(crate) target_canonical: String,
    pub(crate) confidence: Option<f64>,
    pub(crate) source: Option<String>,
}

pub(crate) fn import_cross_links_file(
    dict_dir: &Path,
    source_path: &Path,
    options: &ImportOptions,
    manifest: &mut crate::manifest::DictionaryManifest,
) -> Result<ImportReport, DictionaryError> {
    let file = fs::File::open(source_path)?;
    let reader = std::io::BufReader::new(file);
    let mut links = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item: CrossLinkInput = serde_json::from_str(trimmed).map_err(|e| {
            DictionaryError::InvalidData(format!("invalid cross-link JSONL line {}: {e}", idx + 1))
        })?;
        links.push(item);
    }
    if links.len() < options.min_rows {
        return Err(DictionaryError::InvalidData(format!(
            "extracted {} cross_links (< min_rows {})",
            links.len(),
            options.min_rows
        )));
    }
    write_cross_links_release(dict_dir, links, options, manifest)
}

/// Writes a fully validated `cross_links` release from already-computed records.
pub(crate) fn write_cross_links_release(
    dict_dir: &Path,
    links: Vec<CrossLinkInput>,
    options: &ImportOptions,
    manifest: &mut crate::manifest::DictionaryManifest,
) -> Result<ImportReport, DictionaryError> {
    let rev = sanitize_revision(options.revision.as_deref());
    let release_dir = dict_dir.join("releases").join("cross_links");
    fs::create_dir_all(&release_dir)?;
    let tmp = tempfile::NamedTempFile::new_in(&release_dir)?;
    let tmp_path = tmp.path().to_path_buf();
    {
        let mut conn = Connection::open(&tmp_path)?;
        init_cross_links_db(&conn)?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO dict_meta(key, value) VALUES ('schema_version', '1'), ('revision', ?1)",
            params![rev],
        )?;
        for link in &links {
            tx.execute(
                "INSERT OR REPLACE INTO cross_links
                 (source_site, source_canonical, target_site, target_canonical, confidence, source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    link.source_site.trim().to_ascii_lowercase(),
                    link.source_canonical.trim(),
                    link.target_site.trim().to_ascii_lowercase(),
                    link.target_canonical.trim(),
                    link.confidence.unwrap_or(0.9),
                    link.source.as_deref().unwrap_or("curated_cross_links")
                ],
            )?;
        }
        tx.commit()?;
        let integrity: String = conn.query_row("PRAGMA integrity_check;", [], |r| r.get(0))?;
        if !integrity.eq_ignore_ascii_case("ok") {
            return Err(DictionaryError::InvalidData(format!(
                "cross_links integrity_check failed: {integrity}"
            )));
        }
    }
    let rel_path = format!("releases/cross_links/rev-{rev}.sqlite");
    let final_path = dict_dir.join(&rel_path);
    tmp.persist(&final_path)
        .map_err(|e| DictionaryError::Io(e.error))?;
    let sha256 = sha256_file(&final_path)?;
    let now = now_epoch_ms();
    let existing = manifest.sites.get("cross_links").cloned();
    let prev_rev = existing
        .as_ref()
        .map(|e| e.active_rev.clone())
        .filter(|prev| prev != &rev);
    let mut versions = existing.map(|e| e.versions).unwrap_or_default();
    versions.retain(|v| v.revision != rev);
    versions.push(SiteVersionEntry {
        revision: rev.clone(),
        file_rel_path: rel_path.clone(),
        sha256: sha256.clone(),
        row_count: links.len(),
        alias_count: 0,
        translation_count: 0,
        source_id: "cross_links".to_string(),
        format: ImportFormat::CrossLinksJsonl.as_str().to_string(),
        created_at: now,
    });
    manifest.sites.insert(
        "cross_links".to_string(),
        SiteManifestEntry {
            site_namespace: "cross_links".to_string(),
            active_rev: rev.clone(),
            prev_rev: prev_rev.clone(),
            file_rel_path: rel_path,
            sha256: sha256.clone(),
            row_count: links.len(),
            updated_at: now,
            versions,
        },
    );
    save_manifest_atomic(dict_dir, manifest)?;
    Ok(ImportReport {
        site_namespace: "cross_links".to_string(),
        format: ImportFormat::CrossLinksJsonl.as_str().to_string(),
        revision: rev,
        row_count: links.len(),
        alias_count: 0,
        translation_count: 0,
        sha256,
        release_path: final_path.display().to_string(),
        rollback_available: prev_rev.is_some(),
    })
}
