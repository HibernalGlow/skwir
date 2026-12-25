use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::BufRead;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::models::{ImportFormat, TagTranslationEntry, TranslationSource};
use crate::store::{DictionaryError, now_epoch_ms};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportOptions {
    pub revision: Option<String>,
    pub source_id: Option<String>,
    pub min_rows: usize,
    pub merge_with_active: bool,
    pub default_locale: String,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            revision: None,
            source_id: None,
            min_rows: 1,
            merge_with_active: true,
            default_locale: "zh_CN".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExtractedTagRow {
    pub(crate) raw_tag: String,
    pub(crate) canonical_tag: String,
    pub(crate) category: String,
    pub(crate) post_count: i64,
    pub(crate) description: String,
    pub(crate) en_name: String,
    pub(crate) aliases: BTreeSet<String>,
    pub(crate) other_names: BTreeSet<String>,
    pub(crate) translations: BTreeMap<(String, String), TagTranslationEntry>, // (locale, source) -> entry
}

impl ExtractedTagRow {
    pub(crate) fn new(raw_tag: String, canonical_tag: String) -> Self {
        Self {
            raw_tag,
            canonical_tag,
            category: String::new(),
            post_count: 0,
            description: String::new(),
            en_name: String::new(),
            aliases: BTreeSet::new(),
            other_names: BTreeSet::new(),
            translations: BTreeMap::new(),
        }
    }

    pub(crate) fn insert_translation(&mut self, entry: TagTranslationEntry) {
        if entry.display_name.trim().is_empty() {
            return;
        }
        let key = (entry.locale.clone(), entry.source.clone());
        match self.translations.get(&key) {
            Some(existing) if existing.priority_rank > entry.priority_rank => {}
            _ => {
                self.translations.insert(key, entry);
            }
        }
    }
}

pub(crate) fn sanitize_revision(raw: Option<&str>) -> String {
    let base = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}", now_epoch_ms()));
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        format!("{}", now_epoch_ms())
    } else {
        cleaned
    }
}

pub(crate) fn is_safe_ident(ident: &str) -> bool {
    !ident.is_empty() && ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn open_untrusted_sqlite_readonly(path: &Path) -> Result<Connection, DictionaryError> {
    if !path.is_file() {
        return Err(DictionaryError::InvalidArgument(format!(
            "dictionary source file does not exist: {}",
            path.display()
        )));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;

    let mut stmt = conn.prepare("SELECT type, name, sql FROM sqlite_master")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (obj_type, name, sql_opt) = row?;
        let lower_type = obj_type.to_ascii_lowercase();
        if lower_type == "trigger" {
            return Err(DictionaryError::InvalidData(format!(
                "zero-trust guard rejected trigger '{name}' in untrusted SQLite"
            )));
        }
        if lower_type == "view" {
            return Err(DictionaryError::InvalidData(format!(
                "zero-trust guard rejected view '{name}' in untrusted SQLite"
            )));
        }
        if let Some(sql) = sql_opt {
            if sql.to_ascii_uppercase().contains("CREATE VIRTUAL TABLE") {
                return Err(DictionaryError::InvalidData(format!(
                    "zero-trust guard rejected virtual table '{name}' in untrusted SQLite"
                )));
            }
        }
    }
    drop(stmt);
    Ok(conn)
}

fn inspect_source_tables(conn: &Connection) -> Result<Vec<(String, Vec<String>)>, DictionaryError> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let tables: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for table in tables {
        if !is_safe_ident(&table) {
            return Err(DictionaryError::InvalidData(format!(
                "unsafe table identifier '{table}' in untrusted SQLite"
            )));
        }
        let pragma = format!("PRAGMA table_info(\"{table}\")");
        let mut tstmt = conn.prepare(&pragma)?;
        let cols: Vec<String> = tstmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        out.push((table, cols));
    }
    Ok(out)
}

fn find_col<'a>(cols: &'a [String], candidates: &[&str]) -> Option<&'a str> {
    for cand in candidates {
        if let Some(found) = cols.iter().find(|c| c.eq_ignore_ascii_case(cand)) {
            if is_safe_ident(found) {
                return Some(found.as_str());
            }
        }
    }
    None
}

fn cell_as_string(val: rusqlite::types::ValueRef<'_>) -> String {
    match val {
        rusqlite::types::ValueRef::Null => String::new(),
        rusqlite::types::ValueRef::Integer(i) => i.to_string(),
        rusqlite::types::ValueRef::Real(f) => f.to_string(),
        rusqlite::types::ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).trim().to_string(),
        rusqlite::types::ValueRef::Blob(_) => String::new(),
    }
}

fn cell_as_i64(val: rusqlite::types::ValueRef<'_>) -> i64 {
    match val {
        rusqlite::types::ValueRef::Integer(i) => i,
        rusqlite::types::ValueRef::Real(f) => f as i64,
        rusqlite::types::ValueRef::Text(bytes) => {
            String::from_utf8_lossy(bytes).trim().parse().unwrap_or(0)
        }
        _ => 0,
    }
}

fn parse_alias_blob(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[')
        && let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed)
    {
        return arr
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    trimmed
        .split([',', '|', '\n', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub(crate) fn normalize_category_for_format(format: ImportFormat, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if matches!(
        format,
        ImportFormat::FfdkjDanbooruSqlite | ImportFormat::DeepghsSiteTagsSqlite
    ) {
        return match trimmed {
            "0" => "general".to_string(),
            "1" => "artist".to_string(),
            "3" => "copyright".to_string(),
            "4" => "character".to_string(),
            "5" => "meta".to_string(),
            other => other.to_string(),
        };
    }
    trimmed.to_string()
}

pub(crate) fn extract_from_sqlite(
    source_path: &Path,
    format: ImportFormat,
    revision: &str,
    source_label: &str,
    default_locale: &str,
) -> Result<Vec<ExtractedTagRow>, DictionaryError> {
    let conn = open_untrusted_sqlite_readonly(source_path)?;
    let tables = inspect_source_tables(&conn)?;

    let mut chosen: Option<(String, Vec<String>)> = None;
    for (tname, cols) in tables {
        let has_tag = find_col(&cols, &["name", "tag", "raw_tag"]).is_some();
        let has_required_extra = match format {
            ImportFormat::FfdkjPixivSqlite => find_col(&cols, &["cn_name", "zh_cn"]).is_some(),
            ImportFormat::FfdkjDanbooruSqlite => {
                find_col(&cols, &["cn_name", "zh_cn", "translation"]).is_some()
            }
            ImportFormat::DeepghsSiteTagsSqlite => has_tag,
            _ => false,
        };
        if has_tag && has_required_extra {
            chosen = Some((tname, cols));
            break;
        }
    }
    let (table_name, cols) = chosen.ok_or_else(|| {
        DictionaryError::InvalidData(format!(
            "missing required columns for {} in {}",
            format.as_str(),
            source_path.display()
        ))
    })?;

    let name_col = find_col(&cols, &["name", "tag", "raw_tag"]).unwrap();
    let canon_col = find_col(&cols, &["canonical_tag", "canonical_name", "canonical"]);
    let cn_col = find_col(&cols, &["cn_name", "zh_cn", "translation", "zh_name"]);
    let en_col = find_col(&cols, &["en_name", "en"]);
    let posts_col = find_col(&cols, &["posts", "post_count", "count"]);
    let cat_col = find_col(&cols, &["categories", "category", "type"]);
    let desc_col = find_col(&cols, &["description", "wiki", "desc"]);
    let alias_col = find_col(&cols, &["aliases", "other_names"]);

    let mut select_cols = vec![format!("\"{name_col}\"")];
    let mut idx = 1usize;
    let mut push_opt = |col_opt: Option<&str>| -> Option<usize> {
        let col = col_opt?;
        select_cols.push(format!("\"{col}\""));
        let pos = idx;
        idx += 1;
        Some(pos)
    };
    let canon_idx = push_opt(canon_col);
    let cn_idx = push_opt(cn_col);
    let en_idx = push_opt(en_col);
    let posts_idx = push_opt(posts_col);
    let cat_idx = push_opt(cat_col);
    let desc_idx = push_opt(desc_col);
    let alias_idx = push_opt(alias_col);

    let query = format!("SELECT {} FROM \"{}\"", select_cols.join(", "), table_name);
    let mut stmt = conn.prepare(&query)?;
    let mut rows_iter = stmt.query([])?;
    let mut map: BTreeMap<String, ExtractedTagRow> = BTreeMap::new();

    while let Some(r) = rows_iter.next()? {
        let raw_tag = cell_as_string(r.get_ref(0)?);
        if raw_tag.is_empty() {
            continue;
        }
        let canon = canon_idx
            .map(|i| cell_as_string(r.get_ref(i).unwrap()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw_tag.clone());
        let entry = map
            .entry(raw_tag.clone())
            .or_insert_with(|| ExtractedTagRow::new(raw_tag.clone(), canon.clone()));
        if !canon.is_empty() {
            entry.canonical_tag = canon;
        }
        if let Some(i) = posts_idx {
            entry.post_count = entry.post_count.max(cell_as_i64(r.get_ref(i)?));
        }
        if let Some(i) = cat_idx {
            let cat = normalize_category_for_format(format, &cell_as_string(r.get_ref(i)?));
            if !cat.is_empty() {
                entry.category = cat;
            }
        }
        if let Some(i) = desc_idx {
            let desc = cell_as_string(r.get_ref(i)?);
            if !desc.is_empty() {
                entry.description = desc;
            }
        }
        if let Some(i) = en_idx {
            let en = cell_as_string(r.get_ref(i)?);
            if !en.is_empty() {
                if entry.en_name.is_empty() {
                    entry.en_name = en.clone();
                }
                if !en.eq_ignore_ascii_case(&entry.canonical_tag) {
                    entry.aliases.insert(en);
                }
            }
        }
        if let Some(i) = alias_idx {
            let raw_aliases = cell_as_string(r.get_ref(i)?);
            for alias in parse_alias_blob(&raw_aliases) {
                if !alias.eq_ignore_ascii_case(&entry.canonical_tag) {
                    entry.aliases.insert(alias);
                }
            }
        }
        if let Some(i) = cn_idx {
            let cn = cell_as_string(r.get_ref(i)?);
            if !cn.is_empty() {
                entry.insert_translation(TagTranslationEntry {
                    display_name: cn,
                    locale: default_locale.to_string(),
                    source: TranslationSource::CuratedCommunity.as_str().to_string(),
                    revision: format!("{source_label}:{revision}"),
                    confidence: 0.9,
                    priority_rank: TranslationSource::CuratedCommunity.priority_rank(),
                    is_locked: false,
                });
            }
        }
    }
    Ok(map.into_values().collect())
}

#[derive(Debug, Deserialize)]
struct JsonlTranslationInput {
    locale: Option<String>,
    display_name: String,
    source: Option<String>,
    revision: Option<String>,
    confidence: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct JsonlTagInput {
    raw_tag: Option<String>,
    name: Option<String>,
    canonical_tag: Option<String>,
    category: Option<String>,
    post_count: Option<i64>,
    description: Option<String>,
    en_name: Option<String>,
    aliases: Option<Vec<String>>,
    #[serde(alias = "otherNames", alias = "other_names")]
    other_names: Option<Vec<String>>,
    translations: Option<Vec<JsonlTranslationInput>>,
    cn_name: Option<String>,
    display_name: Option<String>,
    locale: Option<String>,
}

pub(crate) fn extract_from_jsonl(
    source_path: &Path,
    revision: &str,
    source_label: &str,
    default_locale: &str,
) -> Result<Vec<ExtractedTagRow>, DictionaryError> {
    let file = fs::File::open(source_path)?;
    let reader = std::io::BufReader::new(file);
    let mut map: BTreeMap<String, ExtractedTagRow> = BTreeMap::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item: JsonlTagInput = serde_json::from_str(trimmed).map_err(|e| {
            DictionaryError::InvalidData(format!("invalid JSONL line {}: {e}", idx + 1))
        })?;
        let raw_tag = item
            .raw_tag
            .or(item.name)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                DictionaryError::InvalidData(format!("JSONL line {} missing raw_tag/name", idx + 1))
            })?;
        let canon = item
            .canonical_tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&raw_tag)
            .to_string();
        let entry = map
            .entry(raw_tag.clone())
            .or_insert_with(|| ExtractedTagRow::new(raw_tag, canon.clone()));
        if !canon.is_empty() {
            entry.canonical_tag = canon;
        }
        if let Some(cat) = item
            .category
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.category = cat.to_string();
        }
        if let Some(cnt) = item.post_count {
            entry.post_count = entry.post_count.max(cnt);
        }
        if let Some(desc) = item
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.description = desc.to_string();
        }
        if let Some(en) = item
            .en_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.en_name = en.to_string();
        }
        if let Some(aliases) = item.aliases {
            for a in aliases {
                let clean = a.trim().to_string();
                if !clean.is_empty() {
                    entry.aliases.insert(clean);
                }
            }
        }
        if let Some(other_names) = item.other_names {
            for name in other_names {
                let clean = name.trim().to_string();
                if !clean.is_empty() {
                    entry.other_names.insert(clean);
                }
            }
        }
        if let Some(trs) = item.translations {
            for tr in trs {
                let src =
                    TranslationSource::from_str_lossy(tr.source.as_deref().unwrap_or(source_label));
                entry.insert_translation(TagTranslationEntry {
                    display_name: tr.display_name.trim().to_string(),
                    locale: tr
                        .locale
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(default_locale)
                        .to_string(),
                    source: src.as_str().to_string(),
                    revision: tr.revision.unwrap_or_else(|| revision.to_string()),
                    confidence: tr.confidence.unwrap_or(0.95),
                    priority_rank: src.priority_rank(),
                    is_locked: false,
                });
            }
        }
        if let Some(cn) = item
            .cn_name
            .or(item.display_name)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            let src = TranslationSource::CuratedCommunity;
            entry.insert_translation(TagTranslationEntry {
                display_name: cn,
                locale: item
                    .locale
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_locale)
                    .to_string(),
                source: src.as_str().to_string(),
                revision: revision.to_string(),
                confidence: 0.9,
                priority_rank: src.priority_rank(),
                is_locked: false,
            });
        }
    }
    Ok(map.into_values().collect())
}

fn unquote_po_segment(seg: &str) -> String {
    let t = seg.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        serde_json::from_str::<String>(t).unwrap_or_else(|_| t[1..t.len() - 1].to_string())
    } else {
        String::new()
    }
}

pub(crate) fn extract_from_po(
    source_path: &Path,
    revision: &str,
    default_locale: &str,
) -> Result<Vec<ExtractedTagRow>, DictionaryError> {
    let content = fs::read_to_string(source_path)?;
    #[derive(Default)]
    struct PoBlock {
        msgctxt: String,
        msgid: String,
        msgstr: String,
        comments: Vec<String>,
        active_field: Option<&'static str>,
    }

    let mut rows: BTreeMap<String, ExtractedTagRow> = BTreeMap::new();
    let mut cur = PoBlock::default();

    let flush = |block: &mut PoBlock, map: &mut BTreeMap<String, ExtractedTagRow>| {
        let raw = block.msgid.trim().to_string();
        let trans = block.msgstr.trim().to_string();
        if !raw.is_empty() && !trans.is_empty() {
            let entry = map
                .entry(raw.clone())
                .or_insert_with(|| ExtractedTagRow::new(raw, block.msgid.trim().to_string()));
            if !block.msgctxt.trim().is_empty() {
                entry.category = block.msgctxt.trim().to_string();
            }
            if !block.comments.is_empty() {
                entry.description = block.comments.join("\n");
            }
            let src = TranslationSource::CuratedCommunity;
            entry.insert_translation(TagTranslationEntry {
                display_name: trans,
                locale: default_locale.to_string(),
                source: src.as_str().to_string(),
                revision: revision.to_string(),
                confidence: 0.95,
                priority_rank: src.priority_rank(),
                is_locked: false,
            });
        }
        *block = PoBlock::default();
    };

    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() {
            flush(&mut cur, &mut rows);
            continue;
        }
        if let Some(c) = t.strip_prefix("#.") {
            cur.comments.push(c.trim().to_string());
        } else if t.starts_with('#') {
            continue;
        } else if let Some(rest) = t.strip_prefix("msgctxt ") {
            cur.active_field = Some("msgctxt");
            cur.msgctxt.push_str(&unquote_po_segment(rest));
        } else if let Some(rest) = t.strip_prefix("msgid ") {
            cur.active_field = Some("msgid");
            cur.msgid.push_str(&unquote_po_segment(rest));
        } else if let Some(rest) = t.strip_prefix("msgstr ") {
            cur.active_field = Some("msgstr");
            cur.msgstr.push_str(&unquote_po_segment(rest));
        } else if t.starts_with('"') {
            let seg = unquote_po_segment(t);
            match cur.active_field {
                Some("msgctxt") => cur.msgctxt.push_str(&seg),
                Some("msgid") => cur.msgid.push_str(&seg),
                Some("msgstr") => cur.msgstr.push_str(&seg),
                _ => {}
            }
        }
    }
    flush(&mut cur, &mut rows);
    Ok(rows.into_values().collect())
}

pub(crate) fn load_active_rows_for_merge(
    dict_dir: &Path,
    site_namespace: &str,
    manifest: &crate::manifest::DictionaryManifest,
) -> Result<BTreeMap<String, ExtractedTagRow>, DictionaryError> {
    let mut out = BTreeMap::new();
    let Some(entry) = manifest.sites.get(site_namespace) else {
        return Ok(out);
    };
    let path = dict_dir.join(&entry.file_rel_path);
    if !path.is_file() {
        return Ok(out);
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    let mut tstmt = conn.prepare(
        "SELECT raw_tag, canonical_tag, category, post_count, description, en_name FROM dict_tags",
    )?;
    for r in tstmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })? {
        let (raw, canon, cat, posts, desc, en) = r?;
        let mut row = ExtractedTagRow::new(raw.clone(), canon);
        row.category = cat;
        row.post_count = posts;
        row.description = desc;
        row.en_name = en;
        out.insert(raw, row);
    }
    let mut by_canon: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (raw, row) in &out {
        by_canon
            .entry(row.canonical_tag.clone())
            .or_default()
            .push(raw.clone());
    }
    let mut astmt = conn.prepare("SELECT alias, canonical_tag FROM dict_aliases")?;
    for r in astmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (alias, canon) = r?;
        if let Some(raws) = by_canon.get(&canon) {
            for raw in raws {
                if let Some(row) = out.get_mut(raw) {
                    row.aliases.insert(alias.clone());
                }
            }
        }
    }
    // Optional enrichment table (older releases may predate it).
    let has_other_names: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dict_other_names'",
            [],
            |_| Ok(()),
        )
        .is_ok();
    if has_other_names {
        let mut ostmt = conn.prepare("SELECT other_name, canonical_tag FROM dict_other_names")?;
        for r in ostmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (other, canon) = r?;
            if let Some(raws) = by_canon.get(&canon) {
                for raw in raws {
                    if let Some(row) = out.get_mut(raw) {
                        row.other_names.insert(other.clone());
                    }
                }
            }
        }
    }
    let mut trstmt = conn.prepare(
        "SELECT canonical_tag, locale, display_name, source, revision, confidence, priority_rank
         FROM dict_translations",
    )?;
    for r in trstmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            TagTranslationEntry {
                display_name: r.get(2)?,
                locale: r.get(1)?,
                source: r.get(3)?,
                revision: r.get(4)?,
                confidence: r.get(5)?,
                priority_rank: r.get(6)?,
                is_locked: false,
            },
        ))
    })? {
        let (canon, tr) = r?;
        if let Some(raws) = by_canon.get(&canon) {
            for raw in raws {
                if let Some(row) = out.get_mut(raw) {
                    row.insert_translation(tr.clone());
                }
            }
        }
    }
    Ok(out)
}

/// Streams a Danbooru wiki-page CSV dump (`deepghs/danbooru_wikis_full`).
///
/// Columns used: `title`, `other_names` (JSON array string), `is_deleted`.
/// `body` is ignored, deleted pages are skipped, and the callback receives
/// `(title, other_names)` one page at a time so memory stays bounded.
pub(crate) fn for_each_danbooru_wiki_row(
    source_path: &Path,
    mut on_page: impl FnMut(&str, &[String]) -> Result<(), DictionaryError>,
) -> Result<(usize, usize), DictionaryError> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_path(source_path)
        .map_err(|e| DictionaryError::InvalidData(format!("open wiki CSV failed: {e}")))?;
    let headers = reader
        .headers()
        .map_err(|e| DictionaryError::InvalidData(format!("read wiki CSV header failed: {e}")))?
        .clone();
    let title_idx = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("title"))
        .ok_or_else(|| DictionaryError::InvalidData("wiki CSV missing 'title' column".into()))?;
    let names_idx = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("other_names"))
        .ok_or_else(|| {
            DictionaryError::InvalidData("wiki CSV missing 'other_names' column".into())
        })?;
    let deleted_idx = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("is_deleted"));

    let mut pages = 0usize;
    let mut names_total = 0usize;
    for record in reader.records() {
        let record = record
            .map_err(|e| DictionaryError::InvalidData(format!("wiki CSV row failed: {e}")))?;
        if let Some(idx) = deleted_idx {
            if let Some(flag) = record.get(idx) {
                let flag = flag.trim();
                if flag.eq_ignore_ascii_case("true") || flag == "1" {
                    continue;
                }
            }
        }
        let title = record.get(title_idx).map(str::trim).unwrap_or("");
        if title.is_empty() {
            continue;
        }
        let raw_names = record.get(names_idx).map(str::trim).unwrap_or("");
        if raw_names.is_empty() || raw_names == "[]" {
            continue;
        }
        let Ok(names) = serde_json::from_str::<Vec<String>>(raw_names) else {
            continue;
        };
        let names: Vec<String> = names
            .into_iter()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect();
        if names.is_empty() {
            continue;
        }
        pages += 1;
        names_total += names.len();
        on_page(title, &names)?;
    }
    Ok((pages, names_total))
}

/// Streams a Danbooru tag-alias CSV dump (`deepghs/danbooru_wikis_full`).
///
/// Columns used: `antecedent_name`, `consequent_name`, optional `status`.
/// Only `status = active` rows are emitted; identical antecedent/consequent
/// pairs are skipped by the caller.
pub(crate) fn for_each_danbooru_alias_row(
    source_path: &Path,
    mut on_alias: impl FnMut(&str, &str) -> Result<(), DictionaryError>,
) -> Result<usize, DictionaryError> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_path(source_path)
        .map_err(|e| DictionaryError::InvalidData(format!("open alias CSV failed: {e}")))?;
    let headers = reader
        .headers()
        .map_err(|e| DictionaryError::InvalidData(format!("read alias CSV header failed: {e}")))?
        .clone();
    let antecedent_idx = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("antecedent_name"))
        .ok_or_else(|| {
            DictionaryError::InvalidData("alias CSV missing 'antecedent_name' column".into())
        })?;
    let consequent_idx = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("consequent_name"))
        .ok_or_else(|| {
            DictionaryError::InvalidData("alias CSV missing 'consequent_name' column".into())
        })?;
    let status_idx = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("status"));

    let mut count = 0usize;
    for record in reader.records() {
        let record = record
            .map_err(|e| DictionaryError::InvalidData(format!("alias CSV row failed: {e}")))?;
        if let Some(idx) = status_idx {
            let status = record.get(idx).map(str::trim).unwrap_or("");
            if !status.is_empty() && !status.eq_ignore_ascii_case("active") {
                continue;
            }
        }
        let antecedent = record.get(antecedent_idx).map(str::trim).unwrap_or("");
        let consequent = record.get(consequent_idx).map(str::trim).unwrap_or("");
        if antecedent.is_empty() || consequent.is_empty() || antecedent == consequent {
            continue;
        }
        count += 1;
        on_alias(antecedent, consequent)?;
    }
    Ok(count)
}
