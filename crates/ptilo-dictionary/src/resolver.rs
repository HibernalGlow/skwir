use rusqlite::Connection;
use std::collections::BTreeSet;

use crate::models::{
    RemoteTagItemResult, RemoteTagItemStatus, RemoteTagResolutionMode, RemoteTagResolutionReport,
};
use crate::store::{DictionaryError, DictionaryStore, is_creator_archive_site};

fn contains_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
        )
    })
}

fn contains_han(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF))
}

fn contains_kana(text: &str) -> bool {
    text.chars().any(|c| matches!(c as u32, 0x3040..=0x30FF))
}

/// Checks if `input` matches Chinese/display translations or non-exact aliases in dictionary/user DB.
fn reverse_translation_candidates(
    store: &DictionaryStore,
    pub_conn: Option<&Connection>,
    ns: &str,
    scope: &str,
    input: &str,
) -> Result<Vec<String>, DictionaryError> {
    let mut set = BTreeSet::new();
    let cards = store.search_cards(pub_conn, ns, scope, input, "zh_CN", 20)?;
    for card in &cards {
        let exact_disp = card
            .translations
            .iter()
            .any(|t| t.display_name.eq_ignore_ascii_case(input));
        let exact_alias = card.aliases.iter().any(|a| a.eq_ignore_ascii_case(input));
        if exact_disp || exact_alias {
            set.insert(card.canonical_tag.clone());
        }
    }
    if set.is_empty()
        && let Some(conn) = pub_conn
    {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT canonical_tag FROM dict_translations WHERE LOWER(display_name) = LOWER(?1) LIMIT 10",
        )?;
        for r in stmt.query_map([input], |r| r.get::<_, String>(0))? {
            set.insert(r?);
        }
    }
    Ok(set.into_iter().collect())
}

pub(crate) fn resolve_for_remote_with_conn(
    store: &DictionaryStore,
    pub_conn: Option<&Connection>,
    ns: &str,
    scope: &str,
    tags: &[String],
    mode: RemoteTagResolutionMode,
    locale: &str,
) -> Result<RemoteTagResolutionReport, DictionaryError> {
    let is_pixiv = ns == "pixiv";
    if mode == RemoteTagResolutionMode::AllowDisplayForPixivBookmarks && !is_pixiv {
        return Err(DictionaryError::GuardViolation(format!(
            "allow_display_for_pixiv_bookmarks is forbidden for non-Pixiv site '{ns}'"
        )));
    }

    let mut items = Vec::with_capacity(tags.len());
    let mut resolved_tags = Vec::new();
    let mut unresolved_count = 0usize;
    let mut ambiguous_count = 0usize;

    for raw_input in tags {
        let trimmed = raw_input.trim();
        if trimmed.is_empty() {
            continue;
        }
        let exact_card = store.resolve_exact_card(pub_conn, ns, scope, trimmed, locale)?;
        let item = if let Some(card) = exact_card {
            match card.matched_via.as_str() {
                "raw_tag" | "observed_archive_tag" => RemoteTagItemResult {
                    input: raw_input.clone(),
                    normalized_input: trimmed.to_string(),
                    status: RemoteTagItemStatus::ResolvedRaw,
                    resolved_tag: Some(card.raw_tag.clone()),
                    canonical_tag: Some(card.canonical_tag.clone()),
                    display_name: card.preferred_display.map(|d| d.display_name),
                    warning: None,
                    candidates: vec![],
                },
                "canonical_tag" | "canonical_tag_nocase" => RemoteTagItemResult {
                    input: raw_input.clone(),
                    normalized_input: trimmed.to_string(),
                    status: RemoteTagItemStatus::ResolvedCanonical,
                    resolved_tag: Some(card.canonical_tag.clone()),
                    canonical_tag: Some(card.canonical_tag.clone()),
                    display_name: card.preferred_display.map(|d| d.display_name),
                    warning: None,
                    candidates: vec![],
                },
                "dict_alias" | "user_alias" => match mode {
                    RemoteTagResolutionMode::StrictRaw => {
                        unresolved_count += 1;
                        RemoteTagItemResult {
                            input: raw_input.clone(),
                            normalized_input: trimmed.to_string(),
                            status: RemoteTagItemStatus::Unresolved,
                            resolved_tag: None,
                            canonical_tag: Some(card.canonical_tag.clone()),
                            display_name: card.preferred_display.map(|d| d.display_name),
                            warning: Some(format!(
                                "alias '{}' is not a raw tag on '{}' (strict_raw); suggested '{}'",
                                trimmed, ns, card.canonical_tag
                            )),
                            candidates: vec![card.canonical_tag],
                        }
                    }
                    RemoteTagResolutionMode::ResolveToCanonical => RemoteTagItemResult {
                        input: raw_input.clone(),
                        normalized_input: trimmed.to_string(),
                        status: RemoteTagItemStatus::ResolvedCanonical,
                        resolved_tag: Some(card.canonical_tag.clone()),
                        canonical_tag: Some(card.canonical_tag.clone()),
                        display_name: card.preferred_display.map(|d| d.display_name),
                        warning: None,
                        candidates: vec![],
                    },
                    RemoteTagResolutionMode::AllowDisplayForPixivBookmarks => RemoteTagItemResult {
                        input: raw_input.clone(),
                        normalized_input: trimmed.to_string(),
                        status: RemoteTagItemStatus::ResolvedDisplayExplicit,
                        resolved_tag: Some(trimmed.to_string()),
                        canonical_tag: Some(card.canonical_tag),
                        display_name: card.preferred_display.map(|d| d.display_name),
                        warning: Some(
                            "explicit display/alias tag allowed only for Pixiv personal bookmarks"
                                .into(),
                        ),
                        candidates: vec![],
                    },
                },
                _ => {
                    // user_override / online_cache synthesized on raw_tag
                    RemoteTagItemResult {
                        input: raw_input.clone(),
                        normalized_input: trimmed.to_string(),
                        status: RemoteTagItemStatus::ResolvedRaw,
                        resolved_tag: Some(card.raw_tag.clone()),
                        canonical_tag: Some(card.canonical_tag),
                        display_name: card.preferred_display.map(|d| d.display_name),
                        warning: None,
                        candidates: vec![],
                    }
                }
            }
        } else {
            let reverse = reverse_translation_candidates(store, pub_conn, ns, scope, trimmed)?;
            if !reverse.is_empty() {
                match mode {
                    RemoteTagResolutionMode::StrictRaw => {
                        unresolved_count += 1;
                        RemoteTagItemResult {
                            input: raw_input.clone(),
                            normalized_input: trimmed.to_string(),
                            status: RemoteTagItemStatus::Unresolved,
                            resolved_tag: None,
                            canonical_tag: (reverse.len() == 1).then(|| reverse[0].clone()),
                            display_name: Some(trimmed.to_string()),
                            warning: Some(format!(
                                "display translation '{}' cannot be sent directly in strict_raw mode for '{}'",
                                trimmed, ns
                            )),
                            candidates: reverse,
                        }
                    }
                    RemoteTagResolutionMode::ResolveToCanonical => {
                        if reverse.len() == 1 {
                            let target = reverse[0].clone();
                            RemoteTagItemResult {
                                input: raw_input.clone(),
                                normalized_input: trimmed.to_string(),
                                status: RemoteTagItemStatus::ResolvedCanonical,
                                resolved_tag: Some(target.clone()),
                                canonical_tag: Some(target),
                                display_name: Some(trimmed.to_string()),
                                warning: None,
                                candidates: vec![],
                            }
                        } else {
                            unresolved_count += 1;
                            ambiguous_count += 1;
                            RemoteTagItemResult {
                                input: raw_input.clone(),
                                normalized_input: trimmed.to_string(),
                                status: RemoteTagItemStatus::Ambiguous,
                                resolved_tag: None,
                                canonical_tag: None,
                                display_name: Some(trimmed.to_string()),
                                warning: Some(format!(
                                    "ambiguous translation '{}' matched {} candidates on '{}'",
                                    trimmed,
                                    reverse.len(),
                                    ns
                                )),
                                candidates: reverse,
                            }
                        }
                    }
                    RemoteTagResolutionMode::AllowDisplayForPixivBookmarks => {
                        RemoteTagItemResult {
                            input: raw_input.clone(),
                            normalized_input: trimmed.to_string(),
                            status: RemoteTagItemStatus::ResolvedDisplayExplicit,
                            resolved_tag: Some(trimmed.to_string()),
                            canonical_tag: (reverse.len() == 1).then(|| reverse[0].clone()),
                            display_name: Some(trimmed.to_string()),
                            warning: Some(
                                "explicit display translation written as Pixiv bookmark label (diff highlighted)".into(),
                            ),
                            candidates: reverse,
                        }
                    }
                }
            } else if !is_pixiv
                && (contains_cjk(trimmed)
                    || (trimmed.contains(' ') && !is_creator_archive_site(ns)))
            {
                // Unknown CJK or ununderscored phrase on Booru/CreatorArchive must never silently leak to remote API.
                unresolved_count += 1;
                RemoteTagItemResult {
                    input: raw_input.clone(),
                    normalized_input: trimmed.to_string(),
                    status: RemoteTagItemStatus::Unresolved,
                    resolved_tag: None,
                    canonical_tag: None,
                    display_name: None,
                    warning: Some(format!(
                        "unmapped non-raw term '{}' rejected by remote_tag_guard for '{}'",
                        trimmed, ns
                    )),
                    candidates: vec![],
                }
            } else if is_pixiv && mode == RemoteTagResolutionMode::AllowDisplayForPixivBookmarks {
                RemoteTagItemResult {
                    input: raw_input.clone(),
                    normalized_input: trimmed.to_string(),
                    status: RemoteTagItemStatus::ResolvedDisplayExplicit,
                    resolved_tag: Some(trimmed.to_string()),
                    canonical_tag: None,
                    display_name: Some(trimmed.to_string()),
                    warning: Some(
                        "explicit Pixiv bookmark tag allowed via allow_display_for_pixiv_bookmarks"
                            .into(),
                    ),
                    candidates: vec![],
                }
            } else if is_pixiv && contains_han(trimmed) && !contains_kana(trimmed) {
                // Pure Hanzi string on Pixiv not verified in dictionary could be an accidental Simplified Chinese translation.
                unresolved_count += 1;
                RemoteTagItemResult {
                    input: raw_input.clone(),
                    normalized_input: trimmed.to_string(),
                    status: RemoteTagItemStatus::Unresolved,
                    resolved_tag: None,
                    canonical_tag: None,
                    display_name: Some(trimmed.to_string()),
                    warning: Some(format!(
                        "unverified Hanzi tag '{}' blocked in {} mode for Pixiv; verify raw tag or use allow_display_for_pixiv_bookmarks",
                        trimmed,
                        mode.as_str()
                    )),
                    candidates: vec![],
                }
            } else {
                // Uncataloged ASCII / Japanese Kana raw tag passes through as raw_tag.
                RemoteTagItemResult {
                    input: raw_input.clone(),
                    normalized_input: trimmed.to_string(),
                    status: RemoteTagItemStatus::ResolvedRaw,
                    resolved_tag: Some(trimmed.to_string()),
                    canonical_tag: Some(trimmed.to_string()),
                    display_name: None,
                    warning: None,
                    candidates: vec![],
                }
            }
        };

        if let Some(ref tag_out) = item.resolved_tag {
            resolved_tags.push(tag_out.clone());
        }
        items.push(item);
    }

    Ok(RemoteTagResolutionReport {
        site_namespace: ns.to_string(),
        sub_scope: scope.to_string(),
        mode,
        unresolved_count,
        ambiguous_count,
        resolved_tags,
        items,
    })
}
