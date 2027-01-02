//! Per-page archive hit matching for native upstream `query:` locations
//! (without requiring the `pool:` protocol).

use crate::{ArchiveHit, ArchiveMember, scan_archive_members};
use std::path::Path;

use skwir_core::app::App;
use skwir_core::cancel::CancelToken;
use skwir_core::metadata::tag_within;

pub(crate) fn matches_tags(tags: &[String], include: &[String], exclude: &[String]) -> bool {
    let has = |wanted: &String| tags.iter().any(|t| tag_within(t, wanted));
    !include.is_empty() && include.iter().all(has) && !exclude.iter().any(has)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct QueryTagFilter {
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
}

impl QueryTagFilter {
    pub fn is_empty(&self) -> bool {
        self.include_tags.is_empty() && self.exclude_tags.is_empty()
    }
}

/// Tokenize a `query:` expression respecting double quotes and `\` escapes.
fn split_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if in_quotes => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            '"' => {
                in_quotes = !in_quotes;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            '(' | ')' if !in_quotes => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn strip_tag_prefix(token: &str) -> Option<&str> {
    for prefix in ["tag:", "ai:", "manual:"] {
        if token
            .get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        {
            return Some(&token[prefix.len()..]);
        }
    }
    token.strip_prefix('#')
}

/// Extract positive/negative tag filters from a native `query:` expression.
///
/// Returns `None` if the query contains no concrete `tag:`, `ai:`, or
/// `manual:` terms (e.g. wildcard `tag:*` alone).
pub fn parse_query_tags(query_text: &str) -> Option<QueryTagFilter> {
    let mut filter = QueryTagFilter::default();
    let mut negate_next = false;
    for raw in split_tokens(query_text) {
        if raw.eq_ignore_ascii_case("NOT") {
            negate_next = true;
            continue;
        }
        if raw.eq_ignore_ascii_case("AND") || raw.eq_ignore_ascii_case("OR") {
            negate_next = false;
            continue;
        }
        let (negated, token) = if let Some(rest) = raw.strip_prefix('-') {
            (true, rest)
        } else {
            (negate_next, raw.as_str())
        };
        negate_next = false;

        let Some(value) = strip_tag_prefix(token) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() || value == "*" {
            continue;
        }
        let list = if negated {
            &mut filter.exclude_tags
        } else {
            &mut filter.include_tags
        };
        if !list
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(value))
        {
            list.push(value.to_owned());
        }
    }
    if filter.include_tags.is_empty() {
        None
    } else {
        Some(filter)
    }
}

/// Match `members` strictly per-page against `filter` using `tag_within`
/// so tags from different pages never falsely combine.
pub fn match_members(
    archive_path: &Path,
    members: &[ArchiveMember],
    filter: &QueryTagFilter,
) -> Vec<ArchiveHit> {
    if filter.is_empty() {
        return Vec::new();
    }
    members
        .iter()
        .filter(|member| matches_tags(&member.tags, &filter.include_tags, &filter.exclude_tags))
        .map(|member| ArchiveHit {
            archive_path: archive_path.to_path_buf(),
            member_index: member.member_index,
            member_path: member.member_path.clone(),
            page_num: member.page_num,
        })
        .collect()
}

/// A full walk can also discover untagged archives. Saved rows skip discovery.
pub fn discover(
    app: &App,
    root: &Path,
    filter: &QueryTagFilter,
    cancel: &CancelToken,
) -> std::collections::HashMap<std::path::PathBuf, (ArchiveHit, u32)> {
    let mut out = std::collections::HashMap::new();
    if !crate::inner_page_discovery_enabled(app) || !crate::archive_cache_enabled(app) {
        return out;
    }
    let Some(store) = crate::active_store(app) else {
        return out;
    };
    for path in store.indexed_paths(Some(root)).unwrap_or_default() {
        if cancel.is_cancelled() {
            break;
        }
        if let Ok(Some(hit)) =
            store.first_query_hit(&path, &filter.include_tags, &filter.exclude_tags)
        {
            out.insert(path, hit);
        }
    }
    out
}

/// Reuse the same ordered matches for covers, preview and Reader. A missing
/// member index is built only for a requested archive on a worker.
pub fn hits_for(
    app: &App,
    path: &Path,
    filter: &QueryTagFilter,
    cancel: &CancelToken,
) -> Option<Vec<ArchiveHit>> {
    resolve_hits(app, path, filter, cancel, false).map(|(hits, _)| hits)
}

/// Never move a whole chapter's member names into a grid hydration batch.
pub fn first_hit_for(
    app: &App,
    path: &Path,
    filter: &QueryTagFilter,
    cancel: &CancelToken,
) -> Option<(ArchiveHit, u32)> {
    let (hits, count) = resolve_hits(app, path, filter, cancel, true)?;
    Some((hits.into_iter().next()?, count))
}

fn resolve_hits(
    app: &App,
    path: &Path,
    filter: &QueryTagFilter,
    cancel: &CancelToken,
    summary: bool,
) -> Option<(Vec<ArchiveHit>, u32)> {
    if cancel.is_cancelled() || filter.include_tags.is_empty() || !crate::is_archive_path(path) {
        return None;
    }
    let hits = if let Some(store) =
        crate::active_store(app).filter(|_| crate::archive_cache_enabled(app))
    {
        let meta = std::fs::metadata(path).ok()?;
        let modified = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        let stamp = (
            i64::try_from(modified.as_secs()).ok()?,
            i64::try_from(meta.len()).ok()?,
        );
        if store.archive_watermark(path).ok()? != Some(stamp) {
            crate::ensure_archive_members(&store, path, stamp.0, stamp.1, false, cancel).ok()?;
            if store.archive_watermark(path).ok()? != Some(stamp) {
                return None;
            }
        }
        if cancel.is_cancelled() {
            return None;
        }
        if summary {
            return store
                .first_query_hit(path, &filter.include_tags, &filter.exclude_tags)
                .ok()?
                .map(|(first, count)| (vec![first], count));
        }
        store
            .query_hits(path, &filter.include_tags, &filter.exclude_tags)
            .ok()?
    } else {
        match_members(path, &scan_archive_members(path, cancel).ok()?, filter)
    };
    let count = u32::try_from(hits.len()).unwrap_or(u32::MAX);
    (!hits.is_empty()).then_some((hits, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tag_ai_manual_and_exclusions_from_query() {
        let f = parse_query_tags(
            r#"in:"/books" tag:general:red ai:general:blue -tag:wip NOT manual:draft tag:*"#,
        )
        .unwrap();
        assert_eq!(f.include_tags, vec!["general:red", "general:blue"]);
        assert_eq!(f.exclude_tags, vec!["wip", "draft"]);
        assert!(parse_query_tags("in:/lib ext:zip tag:*").is_none());
    }

    #[test]
    fn shorthand_tags_and_unicode_paths_share_the_filter() {
        let f = parse_query_tags(r#"in:"/文集" 猫咪 #Work -#draft"#).unwrap();
        assert_eq!(f.include_tags, ["Work"]);
        assert_eq!(f.exclude_tags, ["draft"]);
    }

    #[test]
    fn matches_pages_strictly_per_page() {
        let filter = parse_query_tags("tag:alpha tag:beta -tag:wip").unwrap();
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
        let hits = match_members(Path::new("/lib/book.zip"), &members, &filter);
        let pages: Vec<u32> = hits.into_iter().map(|h| h.page_num).collect();
        assert_eq!(pages, vec![3]);
    }
}
