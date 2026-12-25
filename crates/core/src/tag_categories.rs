//! Shared tag categories for display-layer enhancement (UI coloring,
//! sidebar grouping, and category filtering).
//!
//! Raw tags on disk (`.ts/` sidecars, xattrs, Finder tags, query strings)
//! are never mutated. Embedders (such as Venire) install a read-only
//! snapshot loaded in the background from shared dictionaries via
//! [`install`]. When no snapshot is installed, [`is_active`] is `false`
//! and lookups return `None` after a single atomic load.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::RwLock;

use crate::metadata::{TAG_COLORS, tag_leaf};

/// Canonical category tokens (aligned with Ptilo's `ptilo-dictionary`).
pub const CANONICAL_CATEGORIES: [&str; 18] = [
    "general",
    "character",
    "person",
    "artist",
    "copyright",
    "anime",
    "manga",
    "novel",
    "game",
    "original",
    "design",
    "art",
    "music",
    "event",
    "quote",
    "doujin",
    "figure",
    "meta",
];

#[derive(Clone, Copy, Debug)]
struct Row {
    at: u32,
    len: u16,
    cat: u8,
}

/// Immutable, compact in-memory lookup table mapping normalized tags to
/// canonical category indices.
#[derive(Clone, Debug, Default)]
pub struct Categories {
    text: Box<str>,
    rows: Box<[Row]>,
}

static ON: AtomicBool = AtomicBool::new(false);
static REVISION: AtomicU64 = AtomicU64::new(0);
static TABLE: RwLock<Option<Categories>> = RwLock::new(None);

fn normalize_key(tag: &str) -> String {
    tag.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c == '_' { ' ' } else { c })
        .collect()
}

fn canonical_index(cat: &str) -> Option<u8> {
    CANONICAL_CATEGORIES
        .iter()
        .position(|c| *c == cat)
        .and_then(|i| u8::try_from(i).ok())
}

/// Normalize a raw category string, alias, Danbooru numeric code, or
/// localized label into a canonical category token.
pub fn normalize_category(raw: &str) -> Option<&'static str> {
    let key = raw.trim().to_lowercase();
    match key.as_str() {
        "general" | "0" | "通用" | "一般" => Some("general"),
        "artist" | "creator" | "author" | "illustrator" | "1" | "画师" | "作者" => {
            Some("artist")
        }
        "copyright" | "series" | "franchise" | "work" | "ip" | "3" | "作品" | "版权" => {
            Some("copyright")
        }
        "character" | "char" | "4" | "角色" => Some("character"),
        "meta" | "meta_tag" | "technical" | "5" | "元数据" => Some("meta"),
        "person" | "people" | "real_person" | "人物" => Some("person"),
        "anime" | "动画" => Some("anime"),
        "manga" | "漫画" => Some("manga"),
        "novel" | "小说" => Some("novel"),
        "game" | "游戏" => Some("game"),
        "original" | "原创" => Some("original"),
        "design" | "设计" => Some("design"),
        "art" | "艺术" => Some("art"),
        "music" | "音乐" => Some("music"),
        "event" | "活动" => Some("event"),
        "quote" | "名言" => Some("quote"),
        "doujin" | "同人" => Some("doujin"),
        "figure" | "手办" => Some("figure"),
        _ => None,
    }
}

/// Leading source namespaces stripped before `<prefix>:<body>` or dictionary
/// lookup (e.g. `eh:artist:deadflow` -> `artist:deadflow`).
fn strip_source_namespace(tag: &str) -> Option<&str> {
    let (ns, rest) = tag.split_once(':')?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    match ns.trim().to_ascii_lowercase().as_str() {
        "eh" | "ehentai" | "e-hentai" | "exhentai" | "danbooru" | "gelbooru" | "pixiv"
        | "booru" | "wd" | "ai" | "tagger" => Some(rest),
        _ => None,
    }
}

/// Map an EH `category:<value>` body to a canonical category token.
fn resolve_eh_category_body(body: &str) -> &'static str {
    let key = normalize_key(body);
    match key.as_str() {
        "doujinshi" | "doujin" => "doujin",
        "manga" => "manga",
        "artist cg" | "artistcg" => "art",
        "game cg" | "gamecg" => "game",
        "cosplay" => "person",
        "western" | "non-h" | "image set" | "imageset" | "misc" => "meta",
        _ => normalize_category(&key).unwrap_or("meta"),
    }
}

enum ExplicitPrefix<'a> {
    /// Fixed canonical category (e.g. `artist:*`, `copyright:*`, `character:*`, `rating:*`).
    Fixed(&'static str),
    /// General-tier prefix (`general:*`, `female:*`, `male:*`, `mixed:*`, `other:*`)
    /// whose body may be upgraded via the dictionary, falling back to `"general"`.
    GeneralUpgradable(&'a str),
}

/// Parse an explicit `<prefix>:<body>` (after stripping any leading source
/// namespace such as `eh:`).
fn split_explicit_prefix(tag: &str) -> Option<ExplicitPrefix<'_>> {
    let trimmed = tag.trim();
    let body = strip_source_namespace(trimmed).unwrap_or(trimmed);
    let (prefix, rest) = body.split_once(':')?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let key = prefix.trim().to_ascii_lowercase();
    match key.as_str() {
        "general" | "0" | "通用" | "一般" | "female" | "male" | "mixed" | "other" => {
            Some(ExplicitPrefix::GeneralUpgradable(rest))
        }
        "parody" => Some(ExplicitPrefix::Fixed("copyright")),
        "group" | "circle" => Some(ExplicitPrefix::Fixed("artist")),
        "cosplayer" => Some(ExplicitPrefix::Fixed("character")),
        "category" => Some(ExplicitPrefix::Fixed(resolve_eh_category_body(rest))),
        "rating" | "review" | "language" | "lang" | "reclass" | "temp" | "source" | "status" => {
            Some(ExplicitPrefix::Fixed("meta"))
        }
        _ => normalize_category(&key).map(ExplicitPrefix::Fixed),
    }
}

impl Categories {
    /// Build a compact lookup table from `(tag, category)` pairs.
    /// Later entries override earlier ones for the same normalized key.
    pub fn new<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut map: HashMap<String, u8> = HashMap::new();
        for (raw_tag, raw_cat) in pairs {
            let key = normalize_key(raw_tag.as_ref());
            if key.is_empty() || key.len() > usize::from(u16::MAX) {
                continue;
            }
            let Some(cat) = normalize_category(raw_cat.as_ref()).and_then(canonical_index) else {
                continue;
            };
            map.insert(key, cat);
        }

        let mut entries: Vec<(String, u8)> = map.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut text = String::new();
        let mut rows = Vec::with_capacity(entries.len());
        for (key, cat) in entries {
            let Ok(at) = u32::try_from(text.len()) else {
                break;
            };
            let Ok(len) = u16::try_from(key.len()) else {
                continue;
            };
            text.push_str(&key);
            rows.push(Row { at, len, cat });
        }

        Self {
            text: text.into_boxed_str(),
            rows: rows.into_boxed_slice(),
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn key_of(&self, row: Row) -> &str {
        let start = row.at as usize;
        let end = start + row.len as usize;
        &self.text[start..end]
    }

    fn lookup_normalized(&self, key: &str) -> Option<&'static str> {
        let idx = self
            .rows
            .binary_search_by(|row| self.key_of(*row).cmp(key))
            .ok()?;
        CANONICAL_CATEGORIES.get(self.rows[idx].cat as usize).copied()
    }

    fn lookup_raw(&self, raw: &str) -> Option<&'static str> {
        let key = normalize_key(raw);
        if key.is_empty() {
            return None;
        }
        self.lookup_normalized(&key)
    }

    fn resolve_segment(&self, segment: &str) -> Option<&'static str> {
        if let Some(explicit) = split_explicit_prefix(segment) {
            return match explicit {
                ExplicitPrefix::Fixed(cat) => Some(cat),
                ExplicitPrefix::GeneralUpgradable(rest) => self
                    .lookup_raw(rest)
                    .or_else(|| {
                        let leaf = tag_leaf(rest);
                        (leaf != rest).then(|| self.lookup_raw(leaf)).flatten()
                    })
                    .or(Some("general")),
            };
        }
        if let Some(stripped) = strip_source_namespace(segment)
            && let Some(cat) = self.lookup_raw(stripped)
        {
            return Some(cat);
        }
        self.lookup_raw(segment)
    }

    /// Resolve the canonical category for `tag`.
    ///
    /// - Strips known source namespaces (`eh:`, `danbooru:`, `pixiv:`, etc.)
    ///   before prefix and dictionary lookup.
    /// - Explicit non-`general:` prefixes (`artist:foo`, `eh:parody:bar`,
    ///   `character:rem`, `eh:category:doujinshi`, `rating:explicit`,
    ///   `review:...`) return their canonical category directly.
    /// - `general:<name>` (and `female:`/`male:`/`mixed:`/`other:`) strip the
    ///   prefix and upgrade `<name>` via the dictionary, falling back to
    ///   `"general"`.
    /// - Plain tags check the full tag first, then `tag_leaf(tag)`.
    pub fn of(&self, tag: &str) -> Option<&'static str> {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(cat) = self.resolve_segment(trimmed) {
            return Some(cat);
        }
        let leaf = tag_leaf(trimmed);
        if leaf != trimmed {
            return self.resolve_segment(leaf);
        }
        None
    }
}

/// Enable prefix-based tag classification immediately without waiting for a
/// dictionary snapshot.
pub fn enable() {
    ON.store(true, Ordering::Release);
    REVISION.fetch_add(1, Ordering::AcqRel);
}

/// Install a new read-only category snapshot (replaces any previous one).
pub fn install(categories: Categories) {
    let has_rows = !categories.is_empty();
    let mut guard = TABLE.write();
    *guard = has_rows.then_some(categories);
    ON.store(true, Ordering::Release);
    REVISION.fetch_add(1, Ordering::AcqRel);
}

/// Whether tag classification is currently active.
pub fn is_active() -> bool {
    ON.load(Ordering::Acquire)
}

/// Monotonic revision bumped whenever [`enable`] or [`install`] is called.
pub fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

/// Resolve the canonical category for `tag` from the active snapshot (or
/// prefix rules alone when enabled before dictionary load completes).
pub fn category(tag: &str) -> Option<&'static str> {
    if !ON.load(Ordering::Acquire) {
        return None;
    }
    let guard = TABLE.read();
    match guard.as_ref() {
        Some(table) => table.of(tag),
        None => Categories::default().of(tag),
    }
}

/// Map a canonical category token to an index into `TAG_COLORS`
/// (`["red", "orange", "yellow", "green", "teal", "blue", "purple", "pink"]`).
pub fn category_color_index(cat: &str) -> usize {
    match cat {
        "artist" => 0,                                                       // red
        "meta" => 1,                                                         // orange
        "character" => 3,                                                    // green
        "art" | "design" | "music" | "event" | "figure" | "quote" => 4,      // teal
        "general" => 5,                                                      // blue
        "copyright" | "anime" | "manga" | "novel" | "game" | "doujin" | "original" => 6, // purple
        "person" => 7,                                                       // pink
        _ => 5,
    }
}

/// Resolve the color index in `TAG_COLORS` for `tag`, if classified.
pub fn color_index(tag: &str) -> Option<usize> {
    category(tag).map(category_color_index)
}

/// Resolve the color name in `TAG_COLORS` for `tag`, if classified.
pub fn color_name(tag: &str) -> Option<&'static str> {
    color_index(tag).and_then(|i| TAG_COLORS.get(i).copied())
}

/// Sort rank for sidebar grouping and quick-filter ordering.
pub fn category_rank(cat: &str) -> usize {
    match cat {
        "artist" => 0,
        "copyright" => 1,
        "character" => 2,
        "person" => 3,
        "anime" => 4,
        "manga" => 5,
        "novel" => 6,
        "game" => 7,
        "doujin" => 8,
        "original" => 9,
        "art" => 10,
        "design" => 11,
        "music" => 12,
        "event" => 13,
        "figure" => 14,
        "quote" => 15,
        "general" => 16,
        "meta" => 17,
        _ => 18,
    }
}

fn prefers_zh() -> bool {
    crate::locale::languages()
        .first()
        .is_some_and(|lang| lang.to_ascii_lowercase().starts_with("zh"))
}

/// Localized display name for a canonical category token.
pub fn display_name(cat: &str) -> &'static str {
    if prefers_zh() {
        match cat {
            "artist" => "画师",
            "copyright" => "作品",
            "character" => "角色",
            "person" => "人物",
            "anime" => "动画",
            "manga" => "漫画",
            "novel" => "小说",
            "game" => "游戏",
            "doujin" => "同人",
            "original" => "原创",
            "art" => "艺术",
            "design" => "设计",
            "music" => "音乐",
            "event" => "活动",
            "figure" => "手办",
            "quote" => "名言",
            "general" => "通用",
            "meta" => "元数据",
            _ => "其他",
        }
    } else {
        match cat {
            "artist" => "Artist",
            "copyright" => "Copyright",
            "character" => "Character",
            "person" => "Person",
            "anime" => "Anime",
            "manga" => "Manga",
            "novel" => "Novel",
            "game" => "Game",
            "doujin" => "Doujin",
            "original" => "Original",
            "art" => "Art",
            "design" => "Design",
            "music" => "Music",
            "event" => "Event",
            "figure" => "Figure",
            "quote" => "Quote",
            "general" => "General",
            "meta" => "Meta",
            _ => "Other",
        }
    }
}

/// Localized label for uncategorized tags when grouping in the sidebar.
pub fn uncategorized_name() -> &'static str {
    if prefers_zh() { "其他" } else { "Other" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_dictionary_prefixes_and_leaves() {
        let table = Categories::new([
            ("rem", "character"),
            ("wlop", "artist"),
            ("blue_hair", "general"),
            ("re:zero", "copyright"),
            ("highres", "5"),
        ]);
        assert_eq!(table.len(), 5);
        assert_eq!(table.of("rem"), Some("character"));
        assert_eq!(table.of("general:rem"), Some("character"));
        assert_eq!(table.of("general:unknown_tag"), Some("general"));
        assert_eq!(table.of("artist:some_new_artist"), Some("artist"));
        assert_eq!(table.of("series:frieren"), Some("copyright"));
        assert_eq!(table.of("creator:someone"), Some("artist"));
        assert_eq!(table.of("Blue Hair"), Some("general"));
        assert_eq!(table.of("anime/rem"), Some("character"));
        assert_eq!(table.of("highres"), Some("meta"));
        assert_eq!(table.of("unknown_plain_tag"), None);
    }

    #[test]
    fn color_and_rank_mapping() {
        assert_eq!(category_color_index("artist"), 0);
        assert_eq!(category_color_index("meta"), 1);
        assert_eq!(category_color_index("character"), 3);
        assert_eq!(category_color_index("general"), 5);
        assert_eq!(category_color_index("copyright"), 6);
        assert_eq!(category_color_index("person"), 7);
        assert!(category_rank("artist") < category_rank("character"));
        assert!(category_rank("character") < category_rank("general"));
    }

    #[test]
    fn resolves_eh_and_multi_segment_prefixes() {
        let table = Categories::new([("wlop", "artist"), ("blue_archive", "copyright")]);
        assert_eq!(table.of("eh:artist:deadflow"), Some("artist"));
        assert_eq!(table.of("eh:parody:blue_archive"), Some("copyright"));
        assert_eq!(table.of("eh:character:星奈 (蔚藍檔案)"), Some("character"));
        assert_eq!(table.of("eh:category:doujinshi"), Some("doujin"));
        assert_eq!(table.of("eh:category:manga"), Some("manga"));
        assert_eq!(table.of("eh:category:artist cg"), Some("art"));
        assert_eq!(table.of("eh:category:game cg"), Some("game"));
        assert_eq!(table.of("eh:group:studio_x"), Some("artist"));
        assert_eq!(table.of("eh:language:chinese"), Some("meta"));
        assert_eq!(table.of("eh:female:wlop"), Some("artist"));
        assert_eq!(table.of("eh:female:halo"), Some("general"));
        assert_eq!(table.of("copyright:blue_archive"), Some("copyright"));
        assert_eq!(table.of("character:plana_(blue_archive)"), Some("character"));
        assert_eq!(table.of("review:character-conflict"), Some("meta"));
        assert_eq!(table.of("rating:explicit"), Some("meta"));
        assert_eq!(table.of("general:1girl"), Some("general"));
        assert_eq!(table.of("general:censored"), Some("general"));
        assert_eq!(table.of("eh:blue_archive"), Some("copyright"));
    }

    #[test]
    fn normalize_category_aliases() {
        assert_eq!(normalize_category("1"), Some("artist"));
        assert_eq!(normalize_category("4"), Some("character"));
        assert_eq!(normalize_category("series"), Some("copyright"));
        assert_eq!(normalize_category("画师"), Some("artist"));
        assert_eq!(normalize_category("nonexistent"), None);
    }
}
