use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};

use crate::models::{ResolvedTagCard, TagTranslationEntry, TranslationSource};
use crate::store::{DictionaryError, DictionaryStore, is_creator_archive_site, now_epoch_ms};

impl DictionaryStore {
    pub(crate) fn resolve_exact_card(
        &self,
        pub_conn: Option<&Connection>,
        ns: &str,
        scope: &str,
        query: &str,
        locale: &str,
    ) -> Result<Option<ResolvedTagCard>, DictionaryError> {
        let user_conn = self.lock_user()?;
        let mut resolved: Option<(String, String, String, i64, String, String, &str)> = None;

        // 1. Public dict raw_tag / canonical_tag match
        if let Some(conn) = pub_conn {
            if let Some(row) = conn
                .query_row(
                    "SELECT raw_tag, canonical_tag, category, post_count, description, en_name
                     FROM dict_tags WHERE raw_tag = ?1 OR canonical_tag = ?1 LIMIT 1",
                    params![query],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()?
            {
                let via = if row.0 == query {
                    "raw_tag"
                } else {
                    "canonical_tag"
                };
                resolved = Some((row.0, row.1, row.2, row.3, row.4, row.5, via));
            }
        }

        // 2. Case-insensitive public raw_tag / canonical_tag
        if resolved.is_none()
            && let Some(conn) = pub_conn
            && let Some(row) = conn
                .query_row(
                    "SELECT raw_tag, canonical_tag, category, post_count, description, en_name
                     FROM dict_tags WHERE LOWER(raw_tag) = LOWER(?1) OR LOWER(canonical_tag) = LOWER(?1)
                     ORDER BY post_count DESC LIMIT 1",
                    params![query],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()?
        {
            resolved = Some((row.0, row.1, row.2, row.3, row.4, row.5, "canonical_tag_nocase"));
        }

        // 3. User alias lookup
        if resolved.is_none()
            && let Some(target_canon) = user_conn
                .query_row(
                    "SELECT target_canonical FROM user_tag_aliases
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND LOWER(alias) = LOWER(?3)
                     LIMIT 1",
                    params![ns, scope, query],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
        {
            if let Some(conn) = pub_conn
                && let Some(row) = conn
                    .query_row(
                        "SELECT raw_tag, canonical_tag, category, post_count, description, en_name
                         FROM dict_tags WHERE canonical_tag = ?1 OR raw_tag = ?1
                         ORDER BY post_count DESC LIMIT 1",
                        params![target_canon],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, i64>(3)?,
                                r.get::<_, String>(4)?,
                                r.get::<_, String>(5)?,
                            ))
                        },
                    )
                    .optional()?
            {
                resolved = Some((row.0, row.1, row.2, row.3, row.4, row.5, "user_alias"));
            } else {
                resolved = Some((
                    target_canon.clone(),
                    target_canon,
                    String::new(),
                    0,
                    String::new(),
                    String::new(),
                    "user_alias",
                ));
            }
        }

        // 4. Public alias lookup
        if resolved.is_none()
            && let Some(conn) = pub_conn
            && let Some(canon) = conn
                .query_row(
                    "SELECT canonical_tag FROM dict_aliases WHERE LOWER(alias) = LOWER(?1) LIMIT 1",
                    params![query],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
        {
            if let Some(row) = conn
                .query_row(
                    "SELECT raw_tag, canonical_tag, category, post_count, description, en_name
                     FROM dict_tags WHERE canonical_tag = ?1 OR raw_tag = ?1
                     ORDER BY post_count DESC LIMIT 1",
                    params![canon],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()?
            {
                resolved = Some((row.0, row.1, row.2, row.3, row.4, row.5, "dict_alias"));
            }
        }

        // 5. User override or online cache raw tag synthesis
        if resolved.is_none() {
            if let Some(raw_hit) = user_conn
                .query_row(
                    "SELECT raw_tag FROM user_tag_overrides
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND LOWER(raw_tag) = LOWER(?3)
                     LIMIT 1",
                    params![ns, scope, query],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                resolved = Some((
                    raw_hit.clone(),
                    raw_hit,
                    String::new(),
                    0,
                    String::new(),
                    String::new(),
                    "user_override",
                ));
            } else if let Some(row) = user_conn
                .query_row(
                    "SELECT raw_tag, category, description, en_name FROM online_tag_cache
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND LOWER(raw_tag) = LOWER(?3)
                     ORDER BY priority_rank DESC LIMIT 1",
                    params![ns, scope, query],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()?
            {
                resolved = Some((row.0.clone(), row.0, row.1, 0, row.2, row.3, "online_cache"));
            }
        }

        // 6. CreatorArchive observed tags
        if resolved.is_none()
            && is_creator_archive_site(ns)
            && let Some(sum_posts) = user_conn
                .query_row(
                    "SELECT MAX(raw_tag), SUM(post_count) FROM observed_archive_tags
                     WHERE site_namespace = ?1 AND service = ?2 AND LOWER(raw_tag) = LOWER(?3)",
                    params![ns, scope, query],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .optional()?
                .and_then(|(tag_opt, cnt)| tag_opt.map(|t| (t, cnt.unwrap_or(1))))
        {
            resolved = Some((
                sum_posts.0.clone(),
                sum_posts.0,
                "observed_archive".to_string(),
                sum_posts.1,
                String::new(),
                String::new(),
                "observed_archive_tag",
            ));
        }

        let Some((
            raw_tag,
            canonical_tag,
            mut category,
            post_count,
            mut description,
            mut en_name,
            matched_via,
        )) = resolved
        else {
            return Ok(None);
        };

        let card = self.assemble_card(
            pub_conn,
            &user_conn,
            ns,
            scope,
            raw_tag,
            canonical_tag,
            &mut category,
            post_count,
            &mut description,
            &mut en_name,
            locale,
            matched_via,
        )?;
        Ok(Some(card))
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble_card(
        &self,
        pub_conn: Option<&Connection>,
        user_conn: &Connection,
        ns: &str,
        scope: &str,
        raw_tag: String,
        canonical_tag: String,
        category: &mut String,
        post_count: i64,
        description: &mut String,
        en_name: &mut String,
        locale: &str,
        matched_via: &str,
    ) -> Result<ResolvedTagCard, DictionaryError> {
        let mut alias_set = BTreeSet::new();
        let mut other_name_set = BTreeSet::new();
        if let Some(conn) = pub_conn {
            let mut stmt =
                conn.prepare("SELECT alias FROM dict_aliases WHERE canonical_tag = ?1")?;
            for r in stmt.query_map(params![canonical_tag], |r| r.get::<_, String>(0))? {
                let val = r?;
                if !val.trim().is_empty() {
                    alias_set.insert(val);
                }
            }
            // Cross-site alternative names are an optional enrichment table.
            let has_other_names: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dict_other_names'",
                    [],
                    |_| Ok(()),
                )
                .is_ok();
            if has_other_names {
                let mut ostmt = conn
                    .prepare("SELECT other_name FROM dict_other_names WHERE canonical_tag = ?1")?;
                for r in ostmt.query_map(params![canonical_tag], |r| r.get::<_, String>(0))? {
                    let val = r?;
                    if !val.trim().is_empty() && !alias_set.contains(&val) {
                        other_name_set.insert(val);
                    }
                }
            }
        }
        {
            let mut stmt = user_conn.prepare(
                "SELECT alias FROM user_tag_aliases
                 WHERE site_namespace = ?1 AND sub_scope = ?2 AND target_canonical = ?3",
            )?;
            for r in stmt.query_map(params![ns, scope, canonical_tag], |r| r.get::<_, String>(0))? {
                let val = r?;
                if !val.trim().is_empty() {
                    alias_set.insert(val);
                }
            }
        }

        let mut translations = Vec::new();
        // Layer 3 user overrides (highest precedence)
        {
            let mut stmt = user_conn.prepare(
                "SELECT display_name, locale, is_locked, updated_at FROM user_tag_overrides
                 WHERE site_namespace = ?1 AND sub_scope = ?2 AND (raw_tag = ?3 OR raw_tag = ?4)",
            )?;
            for r in stmt.query_map(params![ns, scope, raw_tag, canonical_tag], |r| {
                let locked = r.get::<_, i64>(2)? != 0;
                let src = if locked {
                    TranslationSource::UserManualLocked
                } else {
                    TranslationSource::UserManual
                };
                Ok(TagTranslationEntry {
                    display_name: r.get(0)?,
                    locale: r.get(1)?,
                    source: src.as_str().to_string(),
                    revision: r.get::<_, i64>(3)?.to_string(),
                    confidence: 1.0,
                    priority_rank: src.priority_rank(),
                    is_locked: locked,
                })
            })? {
                translations.push(r?);
            }
        }

        // Layer 1/2 public translations
        if let Some(conn) = pub_conn {
            let mut stmt = conn.prepare(
                "SELECT display_name, locale, source, revision, confidence, priority_rank
                 FROM dict_translations WHERE canonical_tag = ?1",
            )?;
            for r in stmt.query_map(params![canonical_tag], |r| {
                Ok(TagTranslationEntry {
                    display_name: r.get(0)?,
                    locale: r.get(1)?,
                    source: r.get(2)?,
                    revision: r.get(3)?,
                    confidence: r.get(4)?,
                    priority_rank: r.get(5)?,
                    is_locked: false,
                })
            })? {
                translations.push(r?);
            }
        }

        // Layer 3 online cache (respects expires_at if present)
        {
            let now = now_epoch_ms();
            let mut stmt = user_conn.prepare(
                "SELECT display_name, locale, source, revision, confidence, priority_rank, en_name, description, category
                 FROM online_tag_cache
                 WHERE site_namespace = ?1 AND sub_scope = ?2 AND (raw_tag = ?3 OR raw_tag = ?4)
                   AND (expires_at IS NULL OR expires_at > ?5)",
            )?;
            for r in stmt.query_map(params![ns, scope, raw_tag, canonical_tag, now], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, f64>(4)?,
                    r.get::<_, i32>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                ))
            })? {
                let (disp, loc, src, rev, conf, rank, en, desc, cat) = r?;
                if en_name.is_empty() && !en.is_empty() {
                    *en_name = en;
                }
                if description.is_empty() && !desc.is_empty() {
                    *description = desc;
                }
                if category.is_empty() && !cat.is_empty() {
                    *category = cat;
                }
                if !disp.trim().is_empty() {
                    translations.push(TagTranslationEntry {
                        display_name: disp,
                        locale: loc,
                        source: src,
                        revision: rev,
                        confidence: conf,
                        priority_rank: rank,
                        is_locked: false,
                    });
                }
            }
        }

        translations.sort_by(|a, b| {
            let a_loc = i32::from(a.locale.eq_ignore_ascii_case(locale));
            let b_loc = i32::from(b.locale.eq_ignore_ascii_case(locale));
            b.is_locked
                .cmp(&a.is_locked)
                .then_with(|| b.priority_rank.cmp(&a.priority_rank))
                .then_with(|| b_loc.cmp(&a_loc))
                .then_with(|| {
                    b.confidence
                        .partial_cmp(&a.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        let preferred_display = translations.first().cloned();
        let categories = crate::models::normalize_category_tokens(&category);
        Ok(ResolvedTagCard {
            site_namespace: ns.to_string(),
            sub_scope: scope.to_string(),
            raw_tag,
            canonical_tag,
            category: std::mem::take(category),
            categories,
            post_count,
            description: std::mem::take(description),
            en_name: std::mem::take(en_name),
            aliases: alias_set.into_iter().collect(),
            other_names: other_name_set.into_iter().collect(),
            translations,
            preferred_display,
            matched_via: matched_via.to_string(),
        })
    }

    pub(crate) fn search_cards(
        &self,
        pub_conn: Option<&Connection>,
        ns: &str,
        scope: &str,
        query: &str,
        locale: &str,
        limit: usize,
    ) -> Result<Vec<ResolvedTagCard>, DictionaryError> {
        let mut candidates: BTreeMap<String, &'static str> = BTreeMap::new();
        let query_norm = crate::fuzzy::normalize_for_match(query);
        let simplified = crate::fuzzy::to_simplified(query);

        let mut like_variants = Vec::new();
        let mut push_variant = |s: &str| {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                let pat = format!("%{trimmed}%");
                if !like_variants.contains(&pat) {
                    like_variants.push(pat);
                }
            }
        };
        push_variant(query);
        push_variant(&simplified);
        if !query_norm.is_empty() {
            push_variant(&query_norm);
            if query_norm.contains(' ') {
                push_variant(&query_norm.replace(' ', "_"));
            }
        }

        let has_other_names = pub_conn.is_some_and(|conn| {
            conn.query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dict_other_names'",
                [],
                |_| Ok(()),
            )
            .is_ok()
        });

        if let Some(conn) = pub_conn {
            for fts_src in [query, simplified.as_str(), query_norm.as_str()] {
                if let Some(fts_query) = build_fts_query(fts_src) {
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT canonical_tag FROM dict_search_fts WHERE dict_search_fts MATCH ?1 LIMIT ?2",
                    ) {
                        if let Ok(rows) =
                            stmt.query_map(params![fts_query, (limit * 3) as i64], |r| {
                                r.get::<_, String>(0)
                            })
                        {
                            for r in rows.flatten() {
                                candidates.entry(r).or_insert("fts5");
                            }
                        }
                    }
                }
            }

            // Primary LIKE scan catches CJK substrings and simplified/normalized variants.
            for like_pat in &like_variants {
                collect_public_like_candidates(
                    conn,
                    like_pat,
                    query,
                    has_other_names,
                    (limit * 2) as i64,
                    &mut candidates,
                )?;
            }

            // Fault-tolerant fallback when direct FTS5 / LIKE recall is sparse:
            // 1) Subsequence LIKE (`hmiku` -> `%h%m%i%k%u%`, `蔚档` -> `%蔚%档%`)
            // 2) Typo fragment LIKE (`hatsune_mkui` -> `%hat%`, `%kui%`)
            if candidates.len() < limit && !query_norm.is_empty() {
                let mut fallback_pats = Vec::new();
                if let Some(sub_pat) = crate::fuzzy::build_subsequence_like_pattern(&query_norm) {
                    fallback_pats.push(sub_pat);
                }
                for typo_pat in crate::fuzzy::build_typo_like_patterns(&query_norm) {
                    if !fallback_pats.contains(&typo_pat) {
                        fallback_pats.push(typo_pat);
                    }
                }
                let fallback_cap = (limit * 4).clamp(40, 160) as i64;
                for pat in &fallback_pats {
                    collect_public_like_candidates(
                        conn,
                        pat,
                        query,
                        has_other_names,
                        fallback_cap,
                        &mut candidates,
                    )?;
                    if candidates.len() >= limit * 6 {
                        break;
                    }
                }
            }
        }

        // Layer 3 matches (user overrides, user aliases, online cache, observed archive tags)
        {
            let uconn = self.lock_user()?;
            for like_pat in &like_variants {
                let mut ostmt = uconn.prepare(
                    "SELECT raw_tag FROM user_tag_overrides
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND (raw_tag LIKE ?3 OR display_name LIKE ?3)
                     LIMIT ?4",
                )?;
                for r in ostmt.query_map(params![ns, scope, like_pat, (limit * 2) as i64], |r| {
                    r.get::<_, String>(0)
                })? {
                    candidates.entry(r?).or_insert("user_override");
                }

                let mut uastmt = uconn.prepare(
                    "SELECT target_canonical FROM user_tag_aliases
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND alias LIKE ?3
                     LIMIT ?4",
                )?;
                for r in uastmt.query_map(params![ns, scope, like_pat, (limit * 2) as i64], |r| {
                    r.get::<_, String>(0)
                })? {
                    candidates.entry(r?).or_insert("user_alias");
                }

                let mut cstmt = uconn.prepare(
                    "SELECT raw_tag FROM online_tag_cache
                     WHERE site_namespace = ?1 AND sub_scope = ?2 AND (raw_tag LIKE ?3 OR display_name LIKE ?3 OR en_name LIKE ?3)
                     LIMIT ?4",
                )?;
                for r in cstmt.query_map(params![ns, scope, like_pat, (limit * 2) as i64], |r| {
                    r.get::<_, String>(0)
                })? {
                    candidates.entry(r?).or_insert("online_cache");
                }

                if is_creator_archive_site(ns) {
                    let mut obs = uconn.prepare(
                        "SELECT raw_tag FROM observed_archive_tags
                         WHERE site_namespace = ?1 AND (?2 = '' OR service = ?2) AND raw_tag LIKE ?3
                         ORDER BY post_count DESC LIMIT ?4",
                    )?;
                    for r in obs.query_map(params![ns, scope, like_pat, (limit * 2) as i64], |r| {
                        r.get::<_, String>(0)
                    })? {
                        candidates.entry(r?).or_insert("observed_archive_tag");
                    }
                }
            }
        }

        let mut scored_cards: Vec<(i32, i64, ResolvedTagCard)> = Vec::new();
        for (key, _via) in candidates {
            if let Some(card) = self.resolve_exact_card(pub_conn, ns, scope, &key, locale)? {
                let best_score = score_card(&query_norm, &card);
                if let Some(m) = best_score {
                    scored_cards.push((m.score, card.post_count, card));
                } else if query_norm.is_empty() {
                    scored_cards.push((0, card.post_count, card));
                }
            }
        }

        scored_cards.sort_by(|(sa, pa, a), (sb, pb, b)| {
            sb.cmp(sa)
                .then_with(|| pb.cmp(pa))
                .then_with(|| a.canonical_tag.cmp(&b.canonical_tag))
        });
        scored_cards.truncate(limit);
        Ok(scored_cards.into_iter().map(|(_, _, card)| card).collect())
    }
}

fn collect_public_like_candidates(
    conn: &Connection,
    like_pat: &str,
    raw_query: &str,
    has_other_names: bool,
    cap: i64,
    candidates: &mut BTreeMap<String, &'static str>,
) -> Result<(), DictionaryError> {
    let mut stmt = conn.prepare(
        "SELECT raw_tag, canonical_tag FROM dict_tags
         WHERE raw_tag LIKE ?1 OR canonical_tag LIKE ?1 OR en_name LIKE ?1
         ORDER BY post_count DESC LIMIT ?2",
    )?;
    for r in stmt.query_map(params![like_pat, cap], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (raw, canon) = r?;
        candidates.entry(canon).or_insert(if raw == raw_query {
            "raw_tag"
        } else {
            "like_tag"
        });
    }

    let mut astmt =
        conn.prepare("SELECT canonical_tag FROM dict_aliases WHERE alias LIKE ?1 LIMIT ?2")?;
    for r in astmt.query_map(params![like_pat, cap], |r| r.get::<_, String>(0))? {
        candidates.entry(r?).or_insert("dict_alias");
    }

    let mut tstmt = conn.prepare(
        "SELECT canonical_tag FROM dict_translations WHERE display_name LIKE ?1 LIMIT ?2",
    )?;
    for r in tstmt.query_map(params![like_pat, cap], |r| r.get::<_, String>(0))? {
        candidates.entry(r?).or_insert("translation");
    }

    if has_other_names {
        let mut ostmt = conn.prepare(
            "SELECT canonical_tag FROM dict_other_names WHERE other_name LIKE ?1 LIMIT ?2",
        )?;
        for r in ostmt.query_map(params![like_pat, cap], |r| r.get::<_, String>(0))? {
            candidates.entry(r?).or_insert("other_name");
        }
    }
    Ok(())
}

fn score_card(query_norm: &str, card: &ResolvedTagCard) -> Option<crate::fuzzy::MatchScore> {
    if query_norm.is_empty() {
        return None;
    }
    let mut fields: Vec<&str> = Vec::with_capacity(
        4 + card.translations.len() + card.aliases.len() + card.other_names.len(),
    );
    fields.push(card.raw_tag.as_str());
    fields.push(card.canonical_tag.as_str());
    if !card.en_name.is_empty() {
        fields.push(card.en_name.as_str());
    }
    if let Some(pref) = &card.preferred_display {
        fields.push(pref.display_name.as_str());
    }
    for tr in &card.translations {
        fields.push(tr.display_name.as_str());
    }
    for alias in &card.aliases {
        fields.push(alias.as_str());
    }
    for other in &card.other_names {
        fields.push(other.as_str());
    }
    crate::fuzzy::score_best(query_norm, fields)
}

fn build_fts_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|tok| format!("\"{}\"*", tok.replace('"', "\"\"")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}
