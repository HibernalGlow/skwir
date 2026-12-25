use rusqlite::Connection;

use crate::store::DictionaryError;

pub const PUBLIC_RELEASE_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS dict_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS dict_tags (
    raw_tag TEXT PRIMARY KEY,
    canonical_tag TEXT NOT NULL,
    category TEXT NOT NULL DEFAULT '',
    post_count INTEGER NOT NULL DEFAULT 0,
    description TEXT NOT NULL DEFAULT '',
    en_name TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_dict_tags_canonical ON dict_tags(canonical_tag);
CREATE INDEX IF NOT EXISTS idx_dict_tags_posts ON dict_tags(post_count DESC);

CREATE TABLE IF NOT EXISTS dict_aliases (
    alias TEXT NOT NULL,
    canonical_tag TEXT NOT NULL,
    locale TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL DEFAULT '',
    PRIMARY KEY(alias, canonical_tag, locale)
);
CREATE INDEX IF NOT EXISTS idx_dict_aliases_canonical ON dict_aliases(canonical_tag);
CREATE INDEX IF NOT EXISTS idx_dict_aliases_lower ON dict_aliases(LOWER(alias));

CREATE TABLE IF NOT EXISTS dict_other_names (
    other_name TEXT NOT NULL,
    canonical_tag TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT '',
    PRIMARY KEY(other_name, canonical_tag)
);
CREATE INDEX IF NOT EXISTS idx_dict_other_names_lower ON dict_other_names(LOWER(other_name));
CREATE INDEX IF NOT EXISTS idx_dict_other_names_canonical ON dict_other_names(canonical_tag);

CREATE TABLE IF NOT EXISTS dict_translations (
    canonical_tag TEXT NOT NULL,
    locale TEXT NOT NULL,
    display_name TEXT NOT NULL,
    source TEXT NOT NULL,
    revision TEXT NOT NULL DEFAULT '',
    confidence REAL NOT NULL DEFAULT 1.0,
    priority_rank INTEGER NOT NULL,
    PRIMARY KEY(canonical_tag, locale, source)
);
CREATE INDEX IF NOT EXISTS idx_dict_trans_canon_locale ON dict_translations(canonical_tag, locale, priority_rank DESC);
CREATE INDEX IF NOT EXISTS idx_dict_trans_display ON dict_translations(display_name);

CREATE VIRTUAL TABLE IF NOT EXISTS dict_search_fts USING fts5(
    raw_tag,
    canonical_tag,
    aliases_text,
    display_names_text,
    description
);
"#;

pub const CROSS_LINKS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS dict_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS cross_links (
    source_site TEXT NOT NULL,
    source_canonical TEXT NOT NULL,
    target_site TEXT NOT NULL,
    target_canonical TEXT NOT NULL,
    confidence REAL NOT NULL DEFAULT 1.0,
    source TEXT NOT NULL DEFAULT '',
    PRIMARY KEY(source_site, source_canonical, target_site, target_canonical)
);
CREATE INDEX IF NOT EXISTS idx_cross_links_src ON cross_links(source_site, source_canonical);
CREATE INDEX IF NOT EXISTS idx_cross_links_tgt ON cross_links(target_site, target_canonical);
"#;

pub const USER_LAYER_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS user_tag_overrides (
    site_namespace TEXT NOT NULL,
    sub_scope TEXT NOT NULL DEFAULT '',
    raw_tag TEXT NOT NULL,
    locale TEXT NOT NULL DEFAULT 'zh_CN',
    display_name TEXT NOT NULL,
    is_locked INTEGER NOT NULL DEFAULT 0,
    note TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY(site_namespace, sub_scope, raw_tag, locale)
);
CREATE INDEX IF NOT EXISTS idx_user_overrides_display ON user_tag_overrides(site_namespace, sub_scope, locale, display_name);

CREATE TABLE IF NOT EXISTS user_tag_aliases (
    site_namespace TEXT NOT NULL,
    sub_scope TEXT NOT NULL DEFAULT '',
    alias TEXT NOT NULL,
    target_canonical TEXT NOT NULL,
    locale TEXT NOT NULL DEFAULT 'zh_CN',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY(site_namespace, sub_scope, alias, locale)
);
CREATE INDEX IF NOT EXISTS idx_user_aliases_target ON user_tag_aliases(site_namespace, sub_scope, target_canonical);

CREATE TABLE IF NOT EXISTS online_tag_cache (
    site_namespace TEXT NOT NULL,
    sub_scope TEXT NOT NULL DEFAULT '',
    raw_tag TEXT NOT NULL,
    locale TEXT NOT NULL DEFAULT 'zh_CN',
    display_name TEXT NOT NULL DEFAULT '',
    en_name TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    category TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL,
    revision TEXT NOT NULL DEFAULT '',
    confidence REAL NOT NULL DEFAULT 0.8,
    priority_rank INTEGER NOT NULL DEFAULT 50,
    fetched_at INTEGER NOT NULL,
    expires_at INTEGER,
    PRIMARY KEY(site_namespace, sub_scope, raw_tag, locale, source)
);
CREATE INDEX IF NOT EXISTS idx_online_cache_display ON online_tag_cache(site_namespace, sub_scope, locale, display_name);

CREATE TABLE IF NOT EXISTS observed_archive_tags (
    site_namespace TEXT NOT NULL,
    service TEXT NOT NULL,
    creator_id TEXT NOT NULL DEFAULT '',
    raw_tag TEXT NOT NULL,
    post_count INTEGER NOT NULL DEFAULT 1,
    first_seen_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    PRIMARY KEY(site_namespace, service, creator_id, raw_tag)
);
CREATE INDEX IF NOT EXISTS idx_observed_archive_tag ON observed_archive_tags(site_namespace, service, raw_tag);

CREATE TABLE IF NOT EXISTS bookmark_local_tags (
    source_id TEXT NOT NULL,
    service TEXT NOT NULL DEFAULT '',
    work_id TEXT NOT NULL,
    tag TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY(source_id, service, work_id, tag)
);
CREATE INDEX IF NOT EXISTS idx_bookmark_local_tag_lookup ON bookmark_local_tags(source_id, service, tag);

CREATE TABLE IF NOT EXISTS user_sync_tombstones (
    table_name TEXT NOT NULL,
    record_key TEXT NOT NULL,
    deleted_at INTEGER NOT NULL,
    PRIMARY KEY(table_name, record_key)
);
"#;

pub fn init_user_db(conn: &Connection) -> Result<(), DictionaryError> {
    conn.execute_batch(USER_LAYER_SCHEMA_SQL)?;
    Ok(())
}

pub fn init_public_release_db(conn: &Connection) -> Result<(), DictionaryError> {
    conn.execute_batch(PUBLIC_RELEASE_SCHEMA_SQL)?;
    Ok(())
}

/// Dedicated release schema for bulk wiki `other_names` mirrors.
///
/// Kept separate from the tag dictionary so a wiki refresh never rebuilds the
/// 342k-row tag release and never muddies its revision/rollback history.
pub const WIKI_RELEASE_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS dict_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS wiki_other_names (
    other_name TEXT NOT NULL,
    canonical_tag TEXT NOT NULL,
    PRIMARY KEY(other_name, canonical_tag)
);
CREATE INDEX IF NOT EXISTS idx_wiki_other_name_lower ON wiki_other_names(LOWER(other_name));
CREATE INDEX IF NOT EXISTS idx_wiki_other_name_canonical ON wiki_other_names(canonical_tag);
"#;

pub fn init_wiki_release_db(conn: &Connection) -> Result<(), DictionaryError> {
    conn.execute_batch(WIKI_RELEASE_SCHEMA_SQL)?;
    Ok(())
}

pub fn init_cross_links_db(conn: &Connection) -> Result<(), DictionaryError> {
    conn.execute_batch(CROSS_LINKS_SCHEMA_SQL)?;
    Ok(())
}
