//! Cross-site tag mapping: derives Pixiv ⇄ Booru links from the imported
//! dictionaries instead of merging the two vocabularies into one store.
//!
//! Sources of evidence, in descending confidence:
//! - exact normalized English name (`pixiv.en_name == danbooru.name`)
//! - target-site alias (`danbooru` `tag_aliases`, e.g. `autocannibalism → self-cannibalism`)
//! - target-site wiki `Other names` (e.g. `黒タイツ → pantyhose`), the primary
//!   reverse-lookup path for Japanese Pixiv tags.
//!
//! The two dictionaries stay independent; links land in the dedicated
//! `cross_links` layer and can be rebuilt at any time.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::importer::{CrossLinkInput, ImportOptions, write_cross_links_release};
use crate::models::ResolvedTagCard;
use crate::store::{
    DictionaryError, DictionaryStore, is_creator_archive_site, normalize_site_scope,
};

/// Build report for one `(source, target)` mapping pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossSiteBuildReport {
    pub source_site: String,
    pub target_site: String,
    pub source_rows: usize,
    pub link_count: usize,
    pub by_name: usize,
    pub by_alias: usize,
    pub by_other_name: usize,
    pub revision: String,
}

/// One resolved cross-site counterpart, with the target card when it exists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossSiteLinkCard {
    pub target_site: String,
    pub target_canonical: String,
    pub confidence: f64,
    pub matched_via: String,
    pub card: Option<ResolvedTagCard>,
}

/// Full cross-site resolution for a single source tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossSiteResolution {
    pub site: String,
    pub tag: String,
    pub card: Option<ResolvedTagCard>,
    pub links: Vec<CrossSiteLinkCard>,
}

/// Lowercases and normalizes a Latin tag into `snake_case`-ish lookup form.
/// Returns `None` for empty or non-ASCII input (CJK handled by [`raw_key`]).
fn latin_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_sep = false;
    for ch in trimmed.chars().flat_map(char::to_lowercase) {
        match ch {
            'a'..='z' | '0'..='9' => {
                out.push(ch);
                prev_sep = false;
            }
            '(' | ')' | '\'' => {
                out.push(ch);
                prev_sep = false;
            }
            _ => {
                if !prev_sep {
                    out.push('_');
                    prev_sep = true;
                }
            }
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() { None } else { Some(out) }
}

/// Lowercased verbatim key, preserving script (used for Japanese `other_names`).
fn raw_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_lowercase())
    }
}

fn push_key(map: &mut BTreeMap<String, BTreeSet<String>>, raw: &str, canonical: &str) {
    for key in [latin_key(raw), raw_key(raw)].into_iter().flatten() {
        map.entry(key).or_default().insert(canonical.to_string());
    }
}

#[derive(Default)]
struct TargetIndex {
    by_name: BTreeMap<String, BTreeSet<String>>,
    by_alias: BTreeMap<String, BTreeSet<String>>,
    by_other_name: BTreeMap<String, BTreeSet<String>>,
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![name],
        |_| Ok(()),
    )
    .is_ok()
}

fn load_target_index(conn: &Connection) -> Result<TargetIndex, DictionaryError> {
    let mut index = TargetIndex::default();
    let mut stmt = conn.prepare("SELECT raw_tag, canonical_tag, en_name FROM dict_tags")?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })? {
        let (raw, canonical, en) = row?;
        push_key(&mut index.by_name, &raw, &canonical);
        if !en.is_empty() {
            push_key(&mut index.by_name, &en, &canonical);
        }
    }
    let mut astmt = conn.prepare("SELECT alias, canonical_tag FROM dict_aliases")?;
    for row in astmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (alias, canonical) = row?;
        push_key(&mut index.by_alias, &alias, &canonical);
    }
    if table_exists(conn, "dict_other_names") {
        let mut ostmt = conn.prepare("SELECT other_name, canonical_tag FROM dict_other_names")?;
        for row in ostmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (other, canonical) = row?;
            push_key(&mut index.by_other_name, &other, &canonical);
        }
    }
    Ok(index)
}

struct SourceRow {
    raw_tag: String,
    canonical_tag: String,
    en_name: String,
}

/// Loads `wiki_other_names` from a dedicated `<site>_wiki` release.
fn load_wiki_other_names(
    conn: &Connection,
) -> Result<BTreeMap<String, BTreeSet<String>>, DictionaryError> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut stmt = conn.prepare("SELECT other_name, canonical_tag FROM wiki_other_names")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (other, canonical) = row?;
        push_key(&mut out, &other, &canonical);
    }
    Ok(out)
}

fn load_source_rows(conn: &Connection) -> Result<Vec<SourceRow>, DictionaryError> {
    let mut stmt = conn.prepare("SELECT raw_tag, canonical_tag, en_name FROM dict_tags")?;
    let rows = stmt.query_map([], |r| {
        Ok(SourceRow {
            raw_tag: r.get(0)?,
            canonical_tag: r.get(1)?,
            en_name: r.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn candidate_keys(row: &SourceRow) -> Vec<String> {
    let mut keys = Vec::new();
    for raw in [
        row.en_name.as_str(),
        row.raw_tag.as_str(),
        row.canonical_tag.as_str(),
    ] {
        for key in [latin_key(raw), raw_key(raw)].into_iter().flatten() {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys
}

fn collect_links(
    source_rows: &[SourceRow],
    index: &TargetIndex,
    source_site: &str,
    target_site: &str,
) -> (Vec<CrossLinkInput>, usize, usize, usize) {
    // (source canonical, target canonical) -> best link
    let mut best: BTreeMap<(String, String), (f64, &'static str)> = BTreeMap::new();
    let mut record = |source: &str, target: &str, confidence: f64, via: &'static str| {
        let key = (source.to_string(), target.to_string());
        match best.get(&key) {
            Some((existing, _)) if *existing >= confidence => {}
            _ => {
                best.insert(key, (confidence, via));
            }
        }
    };
    for row in source_rows {
        for key in candidate_keys(row) {
            if let Some(targets) = index.by_name.get(&key) {
                for target in targets {
                    record(&row.canonical_tag, target, 0.95, "name");
                }
            }
            if let Some(targets) = index.by_alias.get(&key) {
                for target in targets {
                    record(&row.canonical_tag, target, 0.85, "alias");
                }
            }
            if let Some(targets) = index.by_other_name.get(&key) {
                for target in targets {
                    record(&row.canonical_tag, target, 0.8, "other_name");
                }
            }
        }
    }
    let mut by_name = 0;
    let mut by_alias = 0;
    let mut by_other = 0;
    let links: Vec<CrossLinkInput> = best
        .into_iter()
        .map(|((source, target), (confidence, via))| {
            match via {
                "name" => by_name += 1,
                "alias" => by_alias += 1,
                _ => by_other += 1,
            }
            CrossLinkInput {
                source_site: source_site.to_string(),
                source_canonical: source,
                target_site: target_site.to_string(),
                target_canonical: target,
                confidence: Some(confidence),
                source: Some(format!("{target_site}_{via}")),
            }
        })
        .collect();
    (links, by_name, by_alias, by_other)
}

impl DictionaryStore {
    /// Rebuilds the `cross_links` release for one `(source, target)` pair from
    /// the currently active dictionary releases. Both dictionaries stay
    /// read-only; only the derived mapping layer is replaced.
    pub fn build_cross_site_links(
        &self,
        source_site: &str,
        target_site: &str,
    ) -> Result<CrossSiteBuildReport, DictionaryError> {
        let (src_ns, _) = normalize_site_scope(source_site, None);
        let (tgt_ns, _) = normalize_site_scope(target_site, None);
        if src_ns == tgt_ns {
            return Err(DictionaryError::InvalidArgument(
                "cross-site mapping requires two distinct sites".into(),
            ));
        }
        if is_creator_archive_site(&src_ns) || is_creator_archive_site(&tgt_ns) {
            return Err(DictionaryError::InvalidArgument(
                "CreatorArchive services do not take part in cross-site tag mapping".into(),
            ));
        }

        let source_rows = self.with_public_conn(&src_ns, |conn| {
            let Some(conn) = conn else {
                return Err(DictionaryError::InvalidArgument(format!(
                    "source dictionary '{src_ns}' is not imported"
                )));
            };
            load_source_rows(conn)
        })?;
        let mut index = self.with_public_conn(&tgt_ns, |conn| {
            let Some(conn) = conn else {
                return Err(DictionaryError::InvalidArgument(format!(
                    "target dictionary '{tgt_ns}' is not imported"
                )));
            };
            load_target_index(conn)
        })?;
        // Bulk wiki other names live in their own `<target>_wiki` release so a
        // wiki refresh never rebuilds the tag dictionary.
        let wiki_ns = format!("{tgt_ns}_wiki");
        let wiki_names = self.with_public_conn(&wiki_ns, |conn| match conn {
            Some(conn) => load_wiki_other_names(conn),
            None => Ok(BTreeMap::new()),
        })?;
        for (key, canonicals) in wiki_names {
            index
                .by_other_name
                .entry(key)
                .or_default()
                .extend(canonicals);
        }

        let (links, by_name, by_alias, by_other_name) =
            collect_links(&source_rows, &index, &src_ns, &tgt_ns);
        let link_count = links.len();
        let revision = format!("cross-{src_ns}-{tgt_ns}-{}", crate::store::now_epoch_ms());
        if link_count == 0 {
            return Ok(CrossSiteBuildReport {
                source_site: src_ns,
                target_site: tgt_ns,
                source_rows: source_rows.len(),
                link_count: 0,
                by_name,
                by_alias,
                by_other_name,
                revision: String::new(),
            });
        }

        let mut manifest = self.lock_manifest()?;
        let report = write_cross_links_release(
            self.dict_dir(),
            links,
            &ImportOptions {
                revision: Some(revision.clone()),
                source_id: Some(format!("cross_{src_ns}_{tgt_ns}")),
                min_rows: 1,
                merge_with_active: false,
                default_locale: "zh_CN".to_string(),
            },
            &mut manifest,
        )?;
        self.clear_public_cache("cross_links");
        Ok(CrossSiteBuildReport {
            source_site: src_ns,
            target_site: tgt_ns,
            source_rows: source_rows.len(),
            link_count,
            by_name,
            by_alias,
            by_other_name,
            revision: report.revision,
        })
    }

    /// Resolves a tag across sites: the source card plus every linked target
    /// card (Danbooru category / post count / aliases / other names).
    pub fn resolve_cross_site(
        &self,
        site: &str,
        service: Option<&str>,
        tag: &str,
        locale: &str,
        target_sites: Option<&[String]>,
    ) -> Result<CrossSiteResolution, DictionaryError> {
        let (src_ns, _) = normalize_site_scope(site, service);
        let card = self.lookup(site, service, tag, locale)?;
        let anchor = card
            .as_ref()
            .map(|c| c.canonical_tag.clone())
            .unwrap_or_else(|| tag.trim().to_string());

        let targets: Vec<String> = match target_sites {
            Some(list) if !list.is_empty() => list
                .iter()
                .map(|t| normalize_site_scope(t, None).0)
                .collect(),
            _ => self.cross_link_sites(&src_ns)?,
        };

        let mut links = Vec::new();
        for target in targets {
            if target == src_ns {
                continue;
            }
            for link in self.cross_site_links(&src_ns, &target, &anchor)? {
                let mut target_card = self
                    .lookup(&link.target_site, None, &link.target_canonical, locale)
                    .ok()
                    .flatten();
                if let Some(card) = target_card.as_mut() {
                    if let Ok(extras) =
                        self.wiki_other_names_for(&link.target_site, &card.canonical_tag)
                    {
                        for name in extras {
                            if !card.aliases.contains(&name) && !card.other_names.contains(&name) {
                                card.other_names.push(name);
                            }
                        }
                    }
                }
                links.push(CrossSiteLinkCard {
                    target_site: link.target_site,
                    target_canonical: link.target_canonical,
                    confidence: link.confidence,
                    matched_via: link.source,
                    card: target_card,
                });
            }
        }
        links.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        links.dedup_by(|a, b| {
            a.target_site == b.target_site && a.target_canonical == b.target_canonical
        });
        Ok(CrossSiteResolution {
            site: src_ns,
            tag: anchor,
            card,
            links,
        })
    }

    /// Reads wiki `other_names` for one canonical tag from `<site>_wiki`.
    pub fn wiki_other_names_for(
        &self,
        site: &str,
        canonical_tag: &str,
    ) -> Result<Vec<String>, DictionaryError> {
        let (ns, _) = normalize_site_scope(site, None);
        let wiki_ns = format!("{ns}_wiki");
        let mut out = Vec::new();
        self.with_public_conn(&wiki_ns, |conn| {
            let Some(conn) = conn else { return Ok(()) };
            let mut stmt = conn.prepare(
                "SELECT other_name FROM wiki_other_names WHERE canonical_tag = ?1 ORDER BY other_name",
            )?;
            for r in stmt.query_map(params![canonical_tag], |r| r.get::<_, String>(0))? {
                out.push(r?);
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Distinct sites participating in the derived mapping layer.
    pub fn cross_link_sites(&self, exclude: &str) -> Result<Vec<String>, DictionaryError> {
        let mut sites = BTreeSet::new();
        self.with_public_conn("cross_links", |conn| {
            let Some(conn) = conn else { return Ok(()) };
            let mut stmt =
                conn.prepare("SELECT DISTINCT source_site, target_site FROM cross_links")?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (source, target) = row?;
                if source != exclude {
                    sites.insert(source);
                }
                if target != exclude {
                    sites.insert(target);
                }
            }
            Ok(())
        })?;
        Ok(sites.into_iter().collect())
    }
}
