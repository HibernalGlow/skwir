//! Per-page archive hit matching for native upstream `query:` locations
//! (without requiring the `pool:` protocol).

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use skwir_core::app::App;
use skwir_core::cancel::CancelToken;
use skwir_core::metadata::tag_within;
use skwir_plugin_search_pool::{ArchiveHit, ArchiveMember, scan_archive_members};

const HIT_CACHE_CAP: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct QueryTagFilter {
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
}

impl QueryTagFilter {
    pub(crate) fn is_empty(&self) -> bool {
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
        if token.len() >= prefix.len() && token[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return Some(&token[prefix.len()..]);
        }
    }
    None
}

/// Extract positive/negative tag filters from a native `query:` expression.
///
/// Returns `None` if the query contains no concrete `tag:`, `ai:`, or
/// `manual:` terms (e.g. wildcard `tag:*` alone).
pub(crate) fn parse_query_tags(query_text: &str) -> Option<QueryTagFilter> {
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

/// If the active pane in `app` is showing a native `query:` search with
/// concrete tag terms, return those tag filters.
pub(crate) fn active_query_tag_filter(app: &App) -> Option<QueryTagFilter> {
    let ws = app.workspace.read();
    let loc = ws.active().location()?;
    if &*loc.scheme != "query" {
        return None;
    }
    parse_query_tags(&loc.rest)
}

/// Match `members` strictly per-page against `filter` using `tag_within`
/// so tags from different pages never falsely combine.
pub(crate) fn match_members(
    archive_path: &Path,
    members: &[ArchiveMember],
    filter: &QueryTagFilter,
) -> Vec<ArchiveHit> {
    if filter.is_empty() {
        return Vec::new();
    }
    members
        .iter()
        .filter(|member| {
            let has_tag = |wanted: &str| member.tags.iter().any(|t| tag_within(t, wanted));
            filter.include_tags.iter().all(|w| has_tag(w))
                && !filter.exclude_tags.iter().any(|b| has_tag(b))
        })
        .map(|member| ArchiveHit {
            archive_path: archive_path.to_path_buf(),
            member_index: member.member_index,
            member_path: member.member_path.clone(),
            page_num: member.page_num,
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

#[derive(Default)]
pub(crate) struct QueryHitCache {
    members: Mutex<MemberCache>,
}

#[derive(Default)]
struct MemberCache {
    map: HashMap<PathBuf, (FileStamp, Vec<ArchiveMember>)>,
    order: VecDeque<PathBuf>,
}

impl QueryHitCache {
    pub(crate) fn hits_for(
        &self,
        app: &App,
        archive_path: &Path,
        filter: &QueryTagFilter,
        cancel: &CancelToken,
    ) -> Option<Vec<ArchiveHit>> {
        if filter.is_empty() {
            return None;
        }
        if let Some(members) =
            skwir_plugin_search_pool::cached_archive_members(app, archive_path, cancel)
        {
            let hits = match_members(archive_path, &members, filter);
            return (!hits.is_empty()).then_some(hits);
        }
        let meta = fs::metadata(archive_path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let stamp = FileStamp {
            modified: meta.modified().ok(),
            len: meta.len(),
        };
        let cached = {
            let guard = self
                .members
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .map
                .get(archive_path)
                .filter(|(s, _)| *s == stamp)
                .map(|(_, m)| m.clone())
        };
        let members = if let Some(m) = cached {
            m
        } else {
            let scanned = scan_archive_members(archive_path, cancel).ok()?;
            let mut guard = self
                .members
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.map.contains_key(archive_path) {
                while guard.order.len() >= HIT_CACHE_CAP {
                    if let Some(evicted) = guard.order.pop_front() {
                        guard.map.remove(&evicted);
                    }
                }
                guard.order.push_back(archive_path.to_path_buf());
            }
            guard
                .map
                .insert(archive_path.to_path_buf(), (stamp, scanned.clone()));
            scanned
        };
        let hits = match_members(archive_path, &members, filter);
        (!hits.is_empty()).then_some(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tag_ai_manual_and_exclusions_from_query() {
        let f = parse_query_tags(
            r#"in:"/Volumes/BOX/1Hub" tag:general:stirrup_legwear ai:general:cervical_penetration -tag:wip NOT manual:draft tag:*"#,
        )
        .unwrap();
        assert_eq!(
            f.include_tags,
            vec!["general:stirrup_legwear", "general:cervical_penetration"]
        );
        assert_eq!(f.exclude_tags, vec!["wip", "draft"]);
        assert!(parse_query_tags("in:/lib ext:zip tag:*").is_none());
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
