//! Ephemeral, view-only filename stacking for grid/list views.
//!
//! Groups visually related image variants in the current folder (same stem with
//! different extensions, or conservative trailing variant/page suffixes such as
//! `_p0`/`_p1`, `_v1`/`_v2`, `(1)`/`(2)`, `_clean`/`_edit`) purely in memory.
//! Never writes to TagSpaces `.ts/` sidecars or modifies files on disk.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use skwir_core::EntryId;

/// Known trailing variant tokens that indicate an alternate render/version of
/// the same base artwork when preceded by a separator (`_`, `-`, `.`, or space).
const VARIANT_TOKENS: &[&str] = &[
    "v", "ver", "version", "var", "diff", "alt", "copy", "edit", "edited", "final", "hdr",
    "upscale", "upscaled", "4k", "2x", "clean", "textless", "sfw", "nsfw", "crop", "cropped",
    "resized", "raw", "orig", "original", "no_text", "notext",
];

/// Minimum length of the remaining base stem after stripping a trailing variant
/// or numeric suffix. Prevents short stems (`a_1`, `b_2`) and pure numeric manga
/// page sequences (`001.avif`, `002.avif`) from collapsing into a false stack.
const MIN_BASE_STEM_LEN: usize = 3;

/// Compute a conservative stack key for a filename (non-directory).
/// Returns `None` when the file is not eligible for stacking (e.g. hidden files
/// or empty stems).
pub fn stack_key(name: &str) -> Option<String> {
    if name.starts_with('.') {
        return None;
    }
    let stem = match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    };
    let lower = stem.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    // Strip trailing parenthesized index, e.g. `illust (1)` or `illust(2)`.
    if let Some(base) = strip_trailing_parens_num(&lower) {
        if base.chars().count() >= MIN_BASE_STEM_LEN && !is_all_digits(base) {
            return Some(base.to_owned());
        }
    }
    // Strip trailing separator + numeric/variant suffix, e.g. `illust_p0`, `illust-01`, `illust_v2`, `illust_clean`.
    if let Some(base) = strip_trailing_variant_suffix(&lower) {
        if base.chars().count() >= MIN_BASE_STEM_LEN && !is_all_digits(base) {
            return Some(base.to_owned());
        }
    }
    // Otherwise use the exact lowercase stem so `art.png` + `art.avif` stack together.
    Some(lower)
}

fn is_all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn strip_trailing_parens_num(s: &str) -> Option<&str> {
    let inner = s.strip_suffix(')')?;
    let open = inner.rfind('(')?;
    let digits = &inner[open + 1..];
    if !is_all_digits(digits) {
        return None;
    }
    let prefix = inner[..open].trim_end_matches(|c: char| matches!(c, ' ' | '_' | '-' | '.'));
    (!prefix.is_empty()).then_some(prefix)
}

fn strip_trailing_variant_suffix(s: &str) -> Option<&str> {
    let sep_idx = s.rfind(|c: char| matches!(c, '_' | '-' | '.' | ' '))?;
    let suffix = &s[sep_idx + 1..];
    if suffix.is_empty() {
        return None;
    }
    let base = s[..sep_idx].trim_end_matches(|c: char| matches!(c, '_' | '-' | '.' | ' '));
    if base.is_empty() {
        return None;
    }
    // Pure numeric suffix (1..=4 digits), e.g. `illust_01`, `illust-2`.
    if suffix.len() <= 4 && is_all_digits(suffix) {
        return Some(base);
    }
    // Prefixed numeric suffix, e.g. `p0`, `p12`, `page2`, `v1`, `ver02`, `var3`, `diff1`, `alt2`.
    if let Some(digit_pos) = suffix.find(|c: char| c.is_ascii_digit()) {
        let prefix = &suffix[..digit_pos];
        let digits = &suffix[digit_pos..];
        if !digits.is_empty()
            && digits.len() <= 4
            && is_all_digits(digits)
            && matches!(
                prefix,
                "p" | "pg" | "page" | "v" | "ver" | "var" | "diff" | "alt" | "f" | "frame" | "c"
            )
        {
            return Some(base);
        }
    }
    // Named variant token, e.g. `_clean`, `_textless`, `_edit`, `_upscaled`.
    if VARIANT_TOKENS.contains(&suffix) {
        return Some(base);
    }
    None
}

/// Ephemeral per-pane filename stacking state. Resets on directory change.
#[derive(Clone, Debug, Default)]
pub struct StackState {
    pub enabled: bool,
    pub version: u64,
    expanded: HashSet<String>,
    /// Maps each stack representative `EntryId` to `(stack_key, total_members, is_expanded)`.
    badges: HashMap<EntryId, (String, usize, bool)>,
}

impl StackState {
    pub fn state_key(&self) -> (bool, u64) {
        (self.enabled, self.version)
    }

    pub fn toggle(&mut self) {
        self.enabled = !self.enabled;
        if !self.enabled {
            self.expanded.clear();
            self.badges.clear();
        }
        self.version = self.version.wrapping_add(1);
    }

    pub fn toggle_group(&mut self, key: &str) {
        if !self.expanded.remove(key) {
            self.expanded.insert(key.to_owned());
        }
        self.version = self.version.wrapping_add(1);
    }

    /// Clear ephemeral per-folder stack state when navigating to a new listing.
    pub fn clear_folder(&mut self) {
        self.enabled = false;
        self.expanded.clear();
        self.badges.clear();
        self.version = self.version.wrapping_add(1);
    }

    /// Badge info for a stack representative tile: `(stack_key, total_count, is_expanded)`.
    pub fn badge_of(&self, id: EntryId) -> Option<(String, usize, bool)> {
        self.badges.get(&id).cloned()
    }

    /// Apply filename stacking to `sorted` in display order, returning a collapsed
    /// (or selectively expanded) order while updating representative badges.
    pub fn apply(
        &mut self,
        pane: &skwir_core::workspace::Pane,
        sorted: Arc<[EntryId]>,
    ) -> Arc<[EntryId]> {
        self.badges.clear();
        if !self.enabled {
            return sorted;
        }
        let items: Vec<(EntryId, Option<String>)> = sorted
            .iter()
            .map(|&id| {
                let key = pane.entry(id).and_then(|e| {
                    if e.is_dir() || e.is_place() {
                        None
                    } else {
                        stack_key(&e.name.to_string_lossy())
                    }
                });
                (id, key)
            })
            .collect();
        let (out, badges) = collapse_items(&items, &self.expanded);
        self.badges = badges;
        Arc::from(out)
    }
}

/// Pure stacking core separated for deterministic unit testing.
fn collapse_items(
    items: &[(EntryId, Option<String>)],
    expanded: &HashSet<String>,
) -> (Vec<EntryId>, HashMap<EntryId, (String, usize, bool)>) {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for (_, key) in items {
        if let Some(k) = key.as_deref() {
            *counts.entry(k).or_insert(0) += 1;
        }
    }
    let mut seen_heads: HashSet<&str> = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    let mut badges = HashMap::new();
    for (id, key) in items {
        let Some(k) = key.as_deref() else {
            out.push(*id);
            continue;
        };
        let total = counts.get(k).copied().unwrap_or(0);
        if total < 2 {
            out.push(*id);
            continue;
        }
        let is_expanded = expanded.contains(k);
        if seen_heads.insert(k) {
            badges.insert(*id, (k.to_owned(), total, is_expanded));
            out.push(*id);
        } else if is_expanded {
            out.push(*id);
        }
    }
    (out, badges)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacks_same_stem_and_variant_suffixes() {
        assert_eq!(
            stack_key("illust_12345.png").as_deref(),
            Some("illust_12345")
        );
        assert_eq!(
            stack_key("illust_12345.avif").as_deref(),
            Some("illust_12345")
        );
        assert_eq!(
            stack_key("illust_12345_p0.avif").as_deref(),
            Some("illust_12345")
        );
        assert_eq!(
            stack_key("illust_12345_p1.avif").as_deref(),
            Some("illust_12345")
        );
        assert_eq!(
            stack_key("illust_12345_v2.png").as_deref(),
            Some("illust_12345")
        );
        assert_eq!(
            stack_key("illust_12345 (1).jpg").as_deref(),
            Some("illust_12345")
        );
        assert_eq!(
            stack_key("illust_12345_clean.webp").as_deref(),
            Some("illust_12345")
        );
    }

    #[test]
    fn conservative_guard_avoids_collapsing_numeric_pages_or_short_stems() {
        assert_eq!(stack_key("001.avif").as_deref(), Some("001"));
        assert_eq!(stack_key("002.avif").as_deref(), Some("002"));
        assert_ne!(stack_key("001.avif"), stack_key("002.avif"));
        assert_ne!(stack_key("a_1.png"), stack_key("a_2.png"));
        assert_eq!(stack_key(".DS_Store"), None);
    }

    #[test]
    fn collapse_and_expand_preserves_head_and_badge_count() {
        let items = vec![
            (EntryId::place(1), stack_key("hero_p0.avif")),
            (EntryId::place(2), stack_key("hero_p1.avif")),
            (EntryId::place(3), stack_key("hero_p2.avif")),
            (EntryId::place(4), stack_key("solo.avif")),
        ];
        let mut expanded = HashSet::new();
        let (collapsed, badges) = collapse_items(&items, &expanded);
        assert_eq!(collapsed, vec![EntryId::place(1), EntryId::place(4)]);
        assert_eq!(
            badges.get(&EntryId::place(1)),
            Some(&("hero".to_owned(), 3, false))
        );

        expanded.insert("hero".to_owned());
        let (shown, badges) = collapse_items(&items, &expanded);
        assert_eq!(
            shown,
            vec![
                EntryId::place(1),
                EntryId::place(2),
                EntryId::place(3),
                EntryId::place(4)
            ]
        );
        assert_eq!(
            badges.get(&EntryId::place(1)),
            Some(&("hero".to_owned(), 3, true))
        );
    }
}
