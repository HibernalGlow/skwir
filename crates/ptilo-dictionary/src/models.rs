use serde::{Deserialize, Serialize};

/// Translation provenance & priority rank (higher number wins on ties within same lock status).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslationSource {
    LlmFallback,
    CrossSiteInherited,
    OnlineCache,
    CuratedCommunity,
    SiteNative,
    UserManual,
    UserManualLocked,
}

impl TranslationSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserManualLocked => "user_manual_locked",
            Self::UserManual => "user_manual",
            Self::SiteNative => "site_native",
            Self::CuratedCommunity => "curated_community",
            Self::OnlineCache => "online_cache",
            Self::CrossSiteInherited => "cross_site_inherited",
            Self::LlmFallback => "llm_fallback",
        }
    }

    pub fn priority_rank(self) -> i32 {
        match self {
            Self::UserManualLocked => 100,
            Self::UserManual => 90,
            Self::SiteNative => 80,
            Self::CuratedCommunity => 70,
            Self::OnlineCache => 50,
            Self::CrossSiteInherited => 30,
            Self::LlmFallback => 20,
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user_manual_locked" => Self::UserManualLocked,
            "user_manual" => Self::UserManual,
            "site_native" | "pixiv_native" | "pixiv_app_api" | "pixiv_web_ajax" => Self::SiteNative,
            "curated_community" | "ffdkj" | "deepghs" | "community" | "galiais" => {
                Self::CuratedCommunity
            }
            "online_cache" => Self::OnlineCache,
            "cross_site_inherited" | "cross_link" => Self::CrossSiteInherited,
            "llm_fallback" | "llm" => Self::LlmFallback,
            _ => Self::CuratedCommunity,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportFormat {
    FfdkjPixivSqlite,
    FfdkjDanbooruSqlite,
    DeepghsSiteTagsSqlite,
    JsonlPatch,
    PoPatch,
    CrossLinksJsonl,
    /// Alias/other-name enrichment lines keyed by canonical tag
    /// (`{"name":"pantyhose","aliases":[...],"otherNames":[...]}`), merged into
    /// the active release without creating stub rows for unknown canonicals.
    TagMetadataJsonl,
    /// Danbooru wiki page dump as CSV (`id,title,body,other_names,is_deleted…`),
    /// as published by `deepghs/danbooru_wikis_full`. `other_names` is a JSON
    /// array string and carries the Pixiv/Twitter reverse-lookup names.
    DanbooruWikiPagesCsv,
    /// Danbooru tag alias dump as CSV
    /// (`antecedent_name,consequent_name,status,…`) from the same dataset.
    /// Active aliases merge into the target dictionary's recall aliases.
    DanbooruTagAliasesCsv,
}

impl ImportFormat {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ffdkj_pixiv_sqlite" | "ffdkj_pixiv" => Some(Self::FfdkjPixivSqlite),
            "ffdkj_danbooru_sqlite" | "ffdkj_danbooru" => Some(Self::FfdkjDanbooruSqlite),
            "deepghs_site_tags_sqlite" | "deepghs_site_tags" | "deepghs" => {
                Some(Self::DeepghsSiteTagsSqlite)
            }
            "jsonl_patch" | "jsonl" => Some(Self::JsonlPatch),
            "po_patch" | "po" => Some(Self::PoPatch),
            "cross_links_jsonl" | "cross_links" => Some(Self::CrossLinksJsonl),
            "tag_metadata_jsonl" | "tag_metadata" | "danbooru_tag_metadata_json" => {
                Some(Self::TagMetadataJsonl)
            }
            "danbooru_wiki_pages_csv" | "danbooru_wiki_csv" => Some(Self::DanbooruWikiPagesCsv),
            "danbooru_tag_aliases_csv" | "danbooru_aliases_csv" => {
                Some(Self::DanbooruTagAliasesCsv)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FfdkjPixivSqlite => "ffdkj_pixiv_sqlite",
            Self::FfdkjDanbooruSqlite => "ffdkj_danbooru_sqlite",
            Self::DeepghsSiteTagsSqlite => "deepghs_site_tags_sqlite",
            Self::JsonlPatch => "jsonl_patch",
            Self::PoPatch => "po_patch",
            Self::CrossLinksJsonl => "cross_links_jsonl",
            Self::TagMetadataJsonl => "tag_metadata_jsonl",
            Self::DanbooruWikiPagesCsv => "danbooru_wiki_pages_csv",
            Self::DanbooruTagAliasesCsv => "danbooru_tag_aliases_csv",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagTranslationEntry {
    pub display_name: String,
    pub locale: String,
    pub source: String,
    pub revision: String,
    pub confidence: f64,
    pub priority_rank: i32,
    pub is_locked: bool,
}

/// Five-concept resolved tag card: strictly distinguishes raw_tag, canonical_tag,
/// aliases (recall only), formal translations (display), and description/wiki.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedTagCard {
    pub site_namespace: String,
    pub sub_scope: String,
    pub raw_tag: String,
    pub canonical_tag: String,
    pub category: String,
    /// Normalized, deduplicated category tokens derived from [`Self::category`]
    /// (e.g. `["character", "game", "anime"]`). Upstream dictionaries disagree on
    /// separators and casing, so callers must consume this instead of splitting
    /// the raw `category` text themselves.
    #[serde(default)]
    pub categories: Vec<String>,
    pub post_count: i64,
    pub description: String,
    pub en_name: String,
    pub aliases: Vec<String>,
    /// Danbooru wiki `Other names` (cross-site alternative names such as the
    /// Pixiv spelling `黒タイツ` for `pantyhose`).
    #[serde(default)]
    pub other_names: Vec<String>,
    pub translations: Vec<TagTranslationEntry>,
    pub preferred_display: Option<TagTranslationEntry>,
    pub matched_via: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserOverrideRecord {
    pub site_namespace: String,
    pub sub_scope: String,
    pub raw_tag: String,
    pub locale: String,
    pub display_name: String,
    pub is_locked: bool,
    pub note: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserAliasRecord {
    pub site_namespace: String,
    pub sub_scope: String,
    pub alias: String,
    pub target_canonical: String,
    pub locale: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedArchiveTagRecord {
    pub site_namespace: String,
    pub service: String,
    pub creator_id: String,
    pub raw_tag: String,
    pub post_count: i64,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossLinkRecord {
    pub source_site: String,
    pub source_canonical: String,
    pub target_site: String,
    pub target_canonical: String,
    pub confidence: f64,
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTagResolutionMode {
    StrictRaw,
    ResolveToCanonical,
    AllowDisplayForPixivBookmarks,
}

impl RemoteTagResolutionMode {
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Some(Self::StrictRaw),
            Some(s) => match s.to_ascii_lowercase().as_str() {
                "strict_raw" | "strict" => Some(Self::StrictRaw),
                "resolve_to_canonical" | "canonical" => Some(Self::ResolveToCanonical),
                "allow_display_for_pixiv_bookmarks" => Some(Self::AllowDisplayForPixivBookmarks),
                _ => None,
            },
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::StrictRaw => "strict_raw",
            Self::ResolveToCanonical => "resolve_to_canonical",
            Self::AllowDisplayForPixivBookmarks => "allow_display_for_pixiv_bookmarks",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RemoteTagItemStatus {
    ResolvedRaw,
    ResolvedCanonical,
    ResolvedDisplayExplicit,
    Unresolved,
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTagItemResult {
    pub input: String,
    pub normalized_input: String,
    pub status: RemoteTagItemStatus,
    pub resolved_tag: Option<String>,
    pub canonical_tag: Option<String>,
    pub display_name: Option<String>,
    pub warning: Option<String>,
    pub candidates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTagResolutionReport {
    pub site_namespace: String,
    pub sub_scope: String,
    pub mode: RemoteTagResolutionMode,
    pub unresolved_count: usize,
    pub ambiguous_count: usize,
    pub resolved_tags: Vec<String>,
    pub items: Vec<RemoteTagItemResult>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub site_namespace: String,
    pub format: String,
    pub revision: String,
    pub row_count: usize,
    pub alias_count: usize,
    pub translation_count: usize,
    pub sha256: String,
    pub release_path: String,
    pub rollback_available: bool,
}

/// Canonical category token for a single upstream label.
///
/// Pixiv (ffdkj) ships multi-label strings such as `Character,Manga,Anime`;
/// Danbooru/deepghs ship one of `general|artist|copyright|character|meta`
/// (already normalized by the importer). This maps both vocabularies onto one
/// stable token set so UI/tests never parse prose from storage.
pub fn canonical_category_token(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "general" => Some("general"),
        "character" | "characters" => Some("character"),
        "person" | "people" => Some("person"),
        "artist" => Some("artist"),
        "copyright" | "work" | "works" => Some("copyright"),
        "anime" => Some("anime"),
        "manga" => Some("manga"),
        "novel" => Some("novel"),
        "game" | "games" => Some("game"),
        "original" => Some("original"),
        "design" => Some("design"),
        "art" => Some("art"),
        "music" => Some("music"),
        "event" => Some("event"),
        "quote" => Some("quote"),
        "doujin" => Some("doujin"),
        "figure" => Some("figure"),
        "meta" | "metadata" => Some("meta"),
        _ => None,
    }
}

/// Split a stored category string into stable, deduplicated tokens.
///
/// Unknown upstream tokens are preserved (lowercased, trimmed) so a new
/// upstream vocabulary is surfaced instead of silently dropped; empty entries
/// are ignored.
pub fn normalize_category_tokens(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split([',', ';', '|', '/']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let token = match canonical_category_token(trimmed) {
            Some(t) => t.to_string(),
            None => {
                let lowered = trimmed.to_ascii_lowercase();
                if lowered.len() > 32 {
                    continue;
                }
                lowered
            }
        };
        if !out.iter().any(|existing| existing == &token) {
            out.push(token);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryStatusReport {
    pub dictionaries_dir: String,
    pub tag_user_db_in_memory: bool,
    pub schema_version: u32,
    pub site_count: usize,
    pub sites: Vec<crate::manifest::SiteManifestEntry>,
    pub user_override_count: usize,
    pub user_alias_count: usize,
    pub online_cache_count: usize,
    pub observed_archive_tag_count: usize,
    pub bookmark_local_tag_count: usize,
}
