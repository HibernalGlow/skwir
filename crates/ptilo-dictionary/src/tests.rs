use rusqlite::Connection;
use tempfile::tempdir;

use crate::{
    DictionaryError, DictionaryStore, ImportFormat, ImportOptions, RemoteTagItemStatus,
    RemoteTagResolutionMode, TranslationSource,
};

fn build_ffdkj_pixiv_fixture(path: &std::path::Path, rows: &[(&str, &str, &str, i64, &str)]) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE tags (
            name TEXT PRIMARY KEY,
            cn_name TEXT,
            en_name TEXT,
            posts INTEGER,
            categories TEXT
        );",
    )
    .unwrap();
    for (name, cn, en, posts, cat) in rows {
        conn.execute(
            "INSERT INTO tags (name, cn_name, en_name, posts, categories) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![name, cn, en, posts, cat],
        )
        .unwrap();
    }
}

fn build_ffdkj_danbooru_fixture(path: &std::path::Path, rows: &[(&str, &str, &str, i64, &str)]) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE tags (
            name TEXT PRIMARY KEY,
            cn_name TEXT,
            en_name TEXT,
            posts INTEGER,
            categories TEXT
        );",
    )
    .unwrap();
    for (name, cn, en, posts, cat) in rows {
        conn.execute(
            "INSERT INTO tags (name, cn_name, en_name, posts, categories) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![name, cn, en, posts, cat],
        )
        .unwrap();
    }
}

#[test]
fn fts5_search_and_five_concepts_preserve_alias_vs_display_separation() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("danbooru_src.sqlite");
    let jsonl = tmp.path().join("danbooru_patch.jsonl");
    build_ffdkj_danbooru_fixture(
        &src,
        &[
            (
                "hatsune_miku",
                "初音未来",
                "Hatsune Miku",
                500000,
                "character",
            ),
            ("blue_eyes", "蓝眼睛", "Blue Eyes", 900000, "general"),
        ],
    );
    std::fs::write(
        &jsonl,
        r#"{"raw_tag":"hatsune_miku","canonical_tag":"hatsune_miku","aliases":["miku_hatsune","葱娘"],"description":"Vocaloid character"}"#,
    )
    .unwrap();

    let store = DictionaryStore::open(
        &tmp.path().join("dicts"),
        &tmp.path().join("ptilo_tag_user.db"),
    )
    .unwrap();
    let r1 = store
        .import_file(
            "booru.danbooru",
            ImportFormat::FfdkjDanbooruSqlite,
            &src,
            &ImportOptions {
                revision: Some("v1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(r1.row_count, 2);

    store
        .import_file(
            "danbooru",
            ImportFormat::JsonlPatch,
            &jsonl,
            &ImportOptions {
                revision: Some("v2".into()),
                merge_with_active: true,
                ..Default::default()
            },
        )
        .unwrap();

    // Alias lookup recalls canonical tag, while display translation stays formal "初音未来"
    let by_alias = store
        .lookup("danbooru", None, "葱娘", "zh_CN")
        .unwrap()
        .unwrap();
    assert_eq!(by_alias.raw_tag, "hatsune_miku");
    assert_eq!(by_alias.canonical_tag, "hatsune_miku");
    assert_eq!(
        by_alias.preferred_display.as_ref().unwrap().display_name,
        "初音未来"
    );
    assert!(by_alias.aliases.contains(&"葱娘".to_string()));
    assert_eq!(by_alias.matched_via, "dict_alias");

    // FTS5 prefix search + CJK substring search work cleanly
    let fts_hits = store
        .search("danbooru", None, "hatsune", "zh_CN", 10)
        .unwrap();
    assert_eq!(fts_hits.len(), 1);
    assert_eq!(fts_hits[0].raw_tag, "hatsune_miku");

    let cjk_hits = store.search("danbooru", None, "蓝眼", "zh_CN", 10).unwrap();
    assert_eq!(cjk_hits.len(), 1);
    assert_eq!(cjk_hits[0].raw_tag, "blue_eyes");
}

#[test]
fn upgrade_and_rollback_preserve_user_overrides_in_three_layer_storage() {
    let tmp = tempdir().unwrap();
    let src_v1 = tmp.path().join("pixiv_v1.sqlite");
    let src_v2 = tmp.path().join("pixiv_v2.sqlite");
    let user_db_path = tmp.path().join("ptilo_tag_user.db");

    build_ffdkj_pixiv_fixture(
        &src_v1,
        &[(
            "初音ミク",
            "初音未来",
            "Hatsune Miku",
            100000,
            "Character,Game,Anime",
        )],
    );
    build_ffdkj_pixiv_fixture(
        &src_v2,
        &[(
            "初音ミク",
            "初音未来新版",
            "Hatsune Miku",
            120000,
            "Character,Game,Anime",
        )],
    );

    let store = DictionaryStore::open(&tmp.path().join("dicts"), &user_db_path).unwrap();
    store
        .import_file(
            "pixiv",
            ImportFormat::FfdkjPixivSqlite,
            &src_v1,
            &ImportOptions {
                revision: Some("2026-12-01".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // User sets a locked manual override in Layer 3
    store
        .set_user_override(
            "pixiv",
            None,
            "初音ミク",
            "zh_CN",
            "初音宝宝",
            true,
            "user fix",
        )
        .unwrap();

    // Upgrade public dictionary to v2
    let imp_v2 = store
        .import_file(
            "pixiv",
            ImportFormat::FfdkjPixivSqlite,
            &src_v2,
            &ImportOptions {
                revision: Some("2026-12-02".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(imp_v2.rollback_available);

    // Locked manual override survives v2 upgrade
    let card_v2 = store
        .lookup("pixiv", None, "初音ミク", "zh_CN")
        .unwrap()
        .unwrap();
    assert_eq!(
        card_v2.preferred_display.as_ref().unwrap().display_name,
        "初音宝宝"
    );
    // ffdkj pixiv ships comma-separated multi-labels; the card exposes both the
    // raw stored string and stable UI tokens.
    assert_eq!(card_v2.category, "Character,Game,Anime");
    assert_eq!(
        card_v2.categories,
        vec![
            "character".to_string(),
            "game".to_string(),
            "anime".to_string()
        ]
    );
    assert!(
        card_v2
            .translations
            .iter()
            .any(|t| t.display_name == "初音未来新版")
    );

    // Rollback to v1 without disturbing user overrides
    let rolled = store.rollback("pixiv", Some("2026-12-01")).unwrap();
    assert_eq!(rolled.active_rev, "2026-12-01");
    let card_rb = store
        .lookup("pixiv", None, "初音ミク", "zh_CN")
        .unwrap()
        .unwrap();
    assert_eq!(
        card_rb.preferred_display.as_ref().unwrap().display_name,
        "初音宝宝"
    );
    assert!(
        card_rb
            .translations
            .iter()
            .any(|t| t.display_name == "初音未来")
    );
    assert!(
        !card_rb
            .translations
            .iter()
            .any(|t| t.display_name == "初音未来新版")
    );
}

#[test]
fn zero_trust_importer_rejects_triggers_views_virtual_tables_and_empty_sources() {
    let tmp = tempdir().unwrap();
    let store = DictionaryStore::new_in_memory().unwrap();

    let evil_trigger_db = tmp.path().join("evil_trigger.sqlite");
    {
        let conn = Connection::open(&evil_trigger_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tags(name TEXT, cn_name TEXT);
             INSERT INTO tags VALUES ('solo', '单人');
             CREATE TRIGGER pwn AFTER INSERT ON tags BEGIN SELECT 1; END;",
        )
        .unwrap();
    }
    let err = store
        .import_file(
            "danbooru",
            ImportFormat::FfdkjDanbooruSqlite,
            &evil_trigger_db,
            &ImportOptions::default(),
        )
        .unwrap_err();
    assert!(
        matches!(err, DictionaryError::InvalidData(_)),
        "got {err:?}"
    );

    let empty_db = tmp.path().join("empty.sqlite");
    build_ffdkj_danbooru_fixture(&empty_db, &[]);
    let err_empty = store
        .import_file(
            "danbooru",
            ImportFormat::FfdkjDanbooruSqlite,
            &empty_db,
            &ImportOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(err_empty, DictionaryError::InvalidData(_)));

    let missing_cols_db = tmp.path().join("bad_cols.sqlite");
    {
        let conn = Connection::open(&missing_cols_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE weird(foo TEXT, bar TEXT); INSERT INTO weird VALUES ('a', 'b');",
        )
        .unwrap();
    }
    let err_cols = store
        .import_file(
            "pixiv",
            ImportFormat::FfdkjPixivSqlite,
            &missing_cols_db,
            &ImportOptions::default(),
        )
        .unwrap_err();
    assert!(matches!(err_cols, DictionaryError::InvalidData(_)));
}

#[test]
fn namespace_and_creator_archive_service_isolation_hold_strictly() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("danbooru.sqlite");
    build_ffdkj_danbooru_fixture(&src, &[("solo", "单人", "Solo", 1000, "general")]);

    let store = DictionaryStore::new_in_memory().unwrap();
    store
        .import_file(
            "danbooru",
            ImportFormat::FfdkjDanbooruSqlite,
            &src,
            &ImportOptions {
                revision: Some("r1".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // Pawchive must NEVER inherit Booru entries
    assert!(
        store
            .lookup("pawchive", Some("fanbox"), "solo", "zh_CN")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .lookup("pixiv", None, "solo", "zh_CN")
            .unwrap()
            .is_none()
    );

    // Pawchive observed tags are isolated by (site_namespace, service)
    store
        .record_observed_archive_tags(
            "pawchive",
            "fanbox",
            "creator1",
            &["差分".into(), "高画质".into()],
        )
        .unwrap();
    assert!(
        store
            .lookup("pawchive", Some("fanbox"), "差分", "zh_CN")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .lookup("pawchive", Some("patreon"), "差分", "zh_CN")
            .unwrap()
            .is_none()
    );
}

#[test]
fn deterministic_priority_and_remote_tag_guard_work_as_specified() {
    let store = DictionaryStore::new_in_memory().unwrap();
    let tmp = tempdir().unwrap();
    let po_path = tmp.path().join("dan.po");
    std::fs::write(
        &po_path,
        r#"
msgid "blue_eyes"
msgstr "碧眼"

msgid "dragon_one"
msgstr "龙"

msgid "dragon_two"
msgstr "龙"
"#,
    )
    .unwrap();
    store
        .import_file(
            "danbooru",
            ImportFormat::PoPatch,
            &po_path,
            &ImportOptions {
                revision: Some("po1".into()),
                ..Default::default()
            },
        )
        .unwrap();

    store
        .upsert_online_cache(
            "danbooru",
            None,
            "blue_eyes",
            "zh_CN",
            "LLM译名",
            "",
            "",
            "",
            TranslationSource::LlmFallback,
            "llm-1",
            0.5,
            None,
        )
        .unwrap();
    // CuratedCommunity(70) outranks LlmFallback(20)
    let c1 = store
        .lookup("danbooru", None, "blue_eyes", "zh_CN")
        .unwrap()
        .unwrap();
    assert_eq!(c1.preferred_display.as_ref().unwrap().display_name, "碧眼");

    // UserManual(90) outranks CuratedCommunity(70)
    store
        .set_user_override("danbooru", None, "blue_eyes", "zh_CN", "蓝眼睛", false, "")
        .unwrap();
    let c2 = store
        .lookup("danbooru", None, "blue_eyes", "zh_CN")
        .unwrap()
        .unwrap();
    assert_eq!(
        c2.preferred_display.as_ref().unwrap().display_name,
        "蓝眼睛"
    );

    // StrictRaw blocks Chinese translation on Danbooru & suggests canonical raw_tag
    let strict = store
        .resolve_for_remote(
            "danbooru",
            None,
            &["蓝眼睛".into(), "solo".into()],
            RemoteTagResolutionMode::StrictRaw,
            "zh_CN",
        )
        .unwrap();
    assert_eq!(strict.unresolved_count, 1);
    assert_eq!(strict.items[0].status, RemoteTagItemStatus::Unresolved);
    assert_eq!(strict.items[0].candidates, vec!["blue_eyes".to_string()]);
    assert_eq!(strict.items[1].status, RemoteTagItemStatus::ResolvedRaw);

    // ResolveToCanonical resolves unique Chinese match and flags ambiguous multi-match
    let resolved = store
        .resolve_for_remote(
            "danbooru",
            None,
            &["蓝眼睛".into(), "龙".into()],
            RemoteTagResolutionMode::ResolveToCanonical,
            "zh_CN",
        )
        .unwrap();
    assert_eq!(
        resolved.items[0].status,
        RemoteTagItemStatus::ResolvedCanonical
    );
    assert_eq!(resolved.items[0].resolved_tag.as_deref(), Some("blue_eyes"));
    assert_eq!(resolved.items[1].status, RemoteTagItemStatus::Ambiguous);
    assert_eq!(resolved.ambiguous_count, 1);
    assert_eq!(resolved.unresolved_count, 1);

    // Non-Pixiv sites reject AllowDisplayForPixivBookmarks
    let guard_err = store
        .resolve_for_remote(
            "danbooru",
            None,
            &["蓝眼睛".into()],
            RemoteTagResolutionMode::AllowDisplayForPixivBookmarks,
            "zh_CN",
        )
        .unwrap_err();
    assert!(matches!(guard_err, DictionaryError::GuardViolation(_)));

    // Pixiv explicitly allows display bookmark label when AllowDisplayForPixivBookmarks is selected
    let pixiv_explicit = store
        .resolve_for_remote(
            "pixiv",
            None,
            &["待整理".into()],
            RemoteTagResolutionMode::AllowDisplayForPixivBookmarks,
            "zh_CN",
        )
        .unwrap();
    assert_eq!(pixiv_explicit.unresolved_count, 0);
    assert_eq!(
        pixiv_explicit.items[0].status,
        RemoteTagItemStatus::ResolvedDisplayExplicit
    );
}

#[test]
fn deepghs_cross_links_and_bookmark_local_tags_work_end_to_end() {
    let tmp = tempdir().unwrap();
    let e621_src = tmp.path().join("e621_site_tags.sqlite");
    {
        let conn = Connection::open(&e621_src).unwrap();
        conn.execute_batch(
            "CREATE TABLE site_tags (
                name TEXT PRIMARY KEY,
                type TEXT,
                count INTEGER,
                other_names TEXT,
                translation TEXT,
                wiki TEXT
            );
            INSERT INTO site_tags VALUES (
                'amber_eyes',
                'general',
                42000,
                '[\"yellow_amber_eyes\", \"golden_amber\"]',
                '琥珀色眼睛',
                'Eyes with an amber hue'
            );",
        )
        .unwrap();
    }
    let cross_jsonl = tmp.path().join("cross_links.jsonl");
    std::fs::write(
        &cross_jsonl,
        r#"{"source_site":"e621","source_canonical":"amber_eyes","target_site":"pixiv","target_canonical":"琥珀眼","confidence":0.92,"source":"curated_bridge"}"#,
    )
    .unwrap();

    let store = DictionaryStore::open(
        &tmp.path().join("dicts"),
        &tmp.path().join("ptilo_tag_user.db"),
    )
    .unwrap();
    let imp = store
        .import_file(
            "booru.e621",
            ImportFormat::DeepghsSiteTagsSqlite,
            &e621_src,
            &ImportOptions {
                revision: Some("e621-r1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(imp.row_count, 1);

    store
        .import_file(
            "cross_links",
            ImportFormat::CrossLinksJsonl,
            &cross_jsonl,
            &ImportOptions {
                revision: Some("cl-r1".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let card = store
        .lookup("e621", None, "amber_eyes", "zh_CN")
        .unwrap()
        .unwrap();
    assert_eq!(card.category, "general");
    assert_eq!(card.post_count, 42000);
    assert!(card.aliases.contains(&"yellow_amber_eyes".to_string()));
    assert_eq!(
        card.preferred_display.as_ref().unwrap().display_name,
        "琥珀色眼睛"
    );

    let links = store
        .cross_site_links("e621", "pixiv", "amber_eyes")
        .unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target_canonical, "琥珀眼");

    // Local bookmark tags remain strictly additive in Layer 3
    let patched = store
        .patch_bookmark_local_tags(
            "e621",
            None,
            "555001",
            &["待临摹".into(), "高光参考".into()],
            &[],
        )
        .unwrap();
    assert_eq!(patched, vec!["待临摹".to_string(), "高光参考".to_string()]);
    let after_rm = store
        .patch_bookmark_local_tags("e621", None, "555001", &[], &["高光参考".into()])
        .unwrap();
    assert_eq!(after_rm, vec!["待临摹".to_string()]);
}

#[test]
fn danbooru_integer_categories_normalize_to_semantic_names() {
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("dan_int_cat.sqlite");
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tags (name TEXT PRIMARY KEY, category INTEGER, cn_name TEXT, post_count INTEGER);
             INSERT INTO tags VALUES ('1girl', 0, '单个女孩', 8000000);
             INSERT INTO tags VALUES ('wlop', 1, '鬼刀画师', 50000);
             INSERT INTO tags VALUES ('arknights', 3, '明日方舟', 400000);
             INSERT INTO tags VALUES ('ptilopsis_(arknights)', 4, '白面鸮', 20000);
             INSERT INTO tags VALUES ('highres', 5, '高分辨率', 7000000);",
        )
        .unwrap();
    }
    let store = DictionaryStore::new_in_memory().unwrap();
    let rep = store
        .import_file(
            "danbooru",
            ImportFormat::FfdkjDanbooruSqlite,
            &db,
            &ImportOptions {
                revision: Some("cat-r1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(rep.row_count, 5);
    assert_eq!(
        store
            .lookup("danbooru", None, "1girl", "zh_CN")
            .unwrap()
            .unwrap()
            .category,
        "general"
    );
    assert_eq!(
        store
            .lookup("danbooru", None, "wlop", "zh_CN")
            .unwrap()
            .unwrap()
            .category,
        "artist"
    );
    assert_eq!(
        store
            .lookup("danbooru", None, "arknights", "zh_CN")
            .unwrap()
            .unwrap()
            .category,
        "copyright"
    );
    assert_eq!(
        store
            .lookup("danbooru", None, "ptilopsis_(arknights)", "zh_CN")
            .unwrap()
            .unwrap()
            .category,
        "character"
    );
    assert_eq!(
        store
            .lookup("danbooru", None, "highres", "zh_CN")
            .unwrap()
            .unwrap()
            .category,
        "meta"
    );
}

#[test]
fn user_sync_state_roundtrip_respects_tombstones_and_excludes_transient_caches() {
    let a = DictionaryStore::new_in_memory().unwrap();
    let b = DictionaryStore::new_in_memory().unwrap();

    a.set_user_override(
        "danbooru",
        None,
        "blue_eyes",
        "zh_CN",
        "人工蓝眼",
        true,
        "v1",
    )
    .unwrap();
    a.add_user_alias("danbooru", None, "azure_eyes", "blue_eyes", "zh_CN")
        .unwrap();
    a.patch_bookmark_local_tags(
        "danbooru",
        None,
        "9001",
        &["精选".into(), "待整理".into()],
        &[],
    )
    .unwrap();
    // Transient caches must never enter Layer 3 sync export
    a.upsert_online_cache(
        "pixiv",
        None,
        "temp_tag",
        "zh_CN",
        "临时在线",
        "",
        "",
        "",
        TranslationSource::OnlineCache,
        "r",
        0.8,
        None,
    )
    .unwrap();
    a.record_observed_archive_tags("pawchive", "fanbox", "c1", &["差分".into()])
        .unwrap();

    let exported = a.export_user_sync_state().unwrap();
    assert_eq!(exported["overrides"].as_array().unwrap().len(), 1);
    assert_eq!(exported["aliases"].as_array().unwrap().len(), 1);
    assert_eq!(exported["bookmarkLocalTags"].as_array().unwrap().len(), 2);

    b.apply_user_sync_state(&exported).unwrap();
    assert_eq!(b.list_user_overrides(None, None, None).unwrap().len(), 1);
    assert_eq!(b.list_user_aliases(None, None, None).unwrap().len(), 1);
    assert_eq!(
        b.list_bookmark_local_tags("danbooru", None, "9001")
            .unwrap(),
        vec!["待整理".to_string(), "精选".to_string()]
    );
    // Transient caches remained absent on B
    assert_eq!(b.status().unwrap().online_cache_count, 0);
    assert_eq!(b.status().unwrap().observed_archive_tag_count, 0);

    // Delete override + local tag on A -> tombstone prevents B's older active row from resurrecting
    a.delete_user_override("danbooru", None, "blue_eyes", "zh_CN")
        .unwrap();
    a.patch_bookmark_local_tags("danbooru", None, "9001", &[], &["待整理".into()])
        .unwrap();
    let exported_after_del = a.export_user_sync_state().unwrap();
    b.apply_user_sync_state(&exported_after_del).unwrap();

    assert!(b.list_user_overrides(None, None, None).unwrap().is_empty());
    assert_eq!(
        b.list_bookmark_local_tags("danbooru", None, "9001")
            .unwrap(),
        vec!["精选".to_string()]
    );

    // Re-adding on A strictly clears tombstone and wins with newer timestamp
    a.patch_bookmark_local_tags("danbooru", None, "9001", &["待整理".into()], &[])
        .unwrap();
    b.apply_user_sync_state(&a.export_user_sync_state().unwrap())
        .unwrap();
    assert_eq!(
        b.list_bookmark_local_tags("danbooru", None, "9001")
            .unwrap(),
        vec!["待整理".to_string(), "精选".to_string()]
    );
}

#[test]
fn category_tokens_normalize_multi_label_and_booru_vocabularies() {
    use crate::models::{canonical_category_token, normalize_category_tokens};

    // Real ffdkj pixiv value: comma separated, mixed case, multi-label.
    assert_eq!(
        normalize_category_tokens("General,Art,Design"),
        vec!["general", "art", "design"]
    );
    assert_eq!(
        normalize_category_tokens("Character, Game ,Anime"),
        vec!["character", "game", "anime"]
    );
    // Order is preserved (upstream orders by relevance) and duplicates collapse.
    assert_eq!(
        normalize_category_tokens("Anime,Character;Character|Manga"),
        vec!["anime", "character", "manga"]
    );
    // Danbooru/deepghs single normalized labels stay stable; synonyms unify.
    assert_eq!(normalize_category_tokens("copyright"), vec!["copyright"]);
    assert_eq!(normalize_category_tokens("work"), vec!["copyright"]);
    assert_eq!(normalize_category_tokens("People"), vec!["person"]);
    // Unknown future vocabulary is surfaced lowercase rather than dropped...
    assert_eq!(normalize_category_tokens("Ship"), vec!["ship"]);
    // ...but absurdly long junk is not persisted into the UI.
    assert!(normalize_category_tokens(&"x".repeat(64)).is_empty());
    assert!(normalize_category_tokens("  ,  ").is_empty());
    assert_eq!(canonical_category_token("META"), Some("meta"));
    assert_eq!(canonical_category_token("doujin"), Some("doujin"));
}

#[test]
fn tag_metadata_enrichment_and_cross_site_links_resolve_both_directions() {
    let tmp = tempdir().unwrap();
    let pixiv_src = tmp.path().join("pixiv_x.sqlite");
    let booru_src = tmp.path().join("danbooru_x.sqlite");
    build_ffdkj_pixiv_fixture(
        &pixiv_src,
        &[
            // Japanese-only tag: only reachable through Danbooru wiki other names.
            ("黒タイツ", "黑色连裤袜", "", 90000, "Design,General"),
            // Latin tag: reachable through the exact English name.
            ("original", "原创", "original", 5000000, "General,Art"),
        ],
    );
    build_ffdkj_danbooru_fixture(
        &booru_src,
        &[
            ("pantyhose", "连裤袜", "pantyhose", 500000, "0"),
            ("original", "原创", "original", 8000000, "0"),
            ("hatsune_miku", "初音未来", "hatsune_miku", 151152, "4"),
        ],
    );

    let metadata = tmp.path().join("danbooru_metadata.jsonl");
    std::fs::write(
        &metadata,
        concat!(
            r#"{"name":"pantyhose","aliases":["tights"],"otherNames":["黒タイツ","黒パンスト"]}"#,
            "\n",
            r#"{"name":"hatsune_miku","otherNames":["初音ミク"]}"#,
            "\n",
            // Unknown canonical must not create a stub row.
            r#"{"name":"ghost_tag","otherNames":["幽霊"]}"#,
            "\n",
        ),
    )
    .unwrap();

    let store = DictionaryStore::open(&tmp.path().join("dicts"), &tmp.path().join("u.db")).unwrap();
    store
        .import_file(
            "pixiv",
            ImportFormat::FfdkjPixivSqlite,
            &pixiv_src,
            &ImportOptions {
                revision: Some("p1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .import_file(
            "danbooru",
            ImportFormat::FfdkjDanbooruSqlite,
            &booru_src,
            &ImportOptions {
                revision: Some("d1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let enriched = store
        .import_file(
            "danbooru",
            ImportFormat::TagMetadataJsonl,
            &metadata,
            &ImportOptions {
                revision: Some("d2".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(enriched.row_count, 3);
    assert_eq!(
        store
            .lookup("danbooru", None, "ghost_tag", "zh_CN")
            .unwrap(),
        None
    );

    let pantyhose = store
        .lookup("danbooru", None, "pantyhose", "zh_CN")
        .unwrap()
        .unwrap();
    assert!(pantyhose.other_names.contains(&"黒タイツ".to_string()));
    assert!(pantyhose.other_names.contains(&"黒パンスト".to_string()));
    assert!(pantyhose.aliases.contains(&"tights".to_string()));
    // Other names must not leak into the recall-only alias list.
    assert!(!pantyhose.aliases.contains(&"黒タイツ".to_string()));

    let report = store.build_cross_site_links("pixiv", "danbooru").unwrap();
    assert_eq!(report.source_rows, 2);
    assert_eq!(report.link_count, 2);
    assert_eq!(report.by_name, 1);
    assert_eq!(report.by_other_name, 1);
    assert_eq!(report.by_alias, 0);

    // Pixiv 黒タイツ -> Danbooru pantyhose via wiki other names.
    let resolved = store
        .resolve_cross_site("pixiv", None, "黒タイツ", "zh_CN", None)
        .unwrap();
    assert_eq!(resolved.links.len(), 1);
    let link = &resolved.links[0];
    assert_eq!(link.target_site, "danbooru");
    assert_eq!(link.target_canonical, "pantyhose");
    assert_eq!(link.matched_via, "danbooru_other_name");
    assert!((link.confidence - 0.8).abs() < f64::EPSILON);
    let booru_card = link.card.as_ref().unwrap();
    assert_eq!(booru_card.categories, vec!["general".to_string()]);
    assert_eq!(booru_card.post_count, 500000);

    // Reverse direction: Danbooru pantyhose -> Pixiv 黒タイツ.
    let reverse = store
        .resolve_cross_site("danbooru", None, "pantyhose", "zh_CN", None)
        .unwrap();
    assert!(
        reverse
            .links
            .iter()
            .any(|l| l.target_site == "pixiv" && l.target_canonical == "黒タイツ")
    );

    // Latin name match is also linked.
    let original = store
        .resolve_cross_site("pixiv", None, "original", "zh_CN", None)
        .unwrap();
    assert!(
        original
            .links
            .iter()
            .any(|l| l.target_canonical == "original" && l.confidence > 0.9)
    );
}

#[test]
fn danbooru_wiki_csv_builds_isolated_release_and_feeds_cross_links() {
    let tmp = tempdir().unwrap();
    let booru_src = tmp.path().join("danbooru_wiki.sqlite");
    build_ffdkj_danbooru_fixture(
        &booru_src,
        &[
            ("pantyhose", "连裤袜", "pantyhose", 500000, "0"),
            (
                "black_pantyhose",
                "黑色连裤袜",
                "black_pantyhose",
                312301,
                "0",
            ),
            ("original", "原创", "original", 8000000, "0"),
            ("dead_tag", "已删除", "dead_tag", 10, "0"),
        ],
    );
    let pixiv_src = tmp.path().join("pixiv_wiki.sqlite");
    build_ffdkj_pixiv_fixture(
        &pixiv_src,
        &[("黒タイツ", "黑色连裤袜", "", 180904, "Design,General")],
    );
    let wiki_csv = tmp.path().join("wiki_pages.csv");
    {
        // Built with the csv writer so quoting/escaping matches a real dump.
        let mut wtr = csv::Writer::from_path(&wiki_csv).unwrap();
        wtr.write_record([
            "id",
            "created_at",
            "updated_at",
            "title",
            "body",
            "is_locked",
            "other_names",
            "is_deleted",
        ])
        .unwrap();
        wtr.write_record([
            "1",
            "1.0",
            "1.0",
            "pantyhose",
            "Hosiery, sheer.",
            "False",
            r#"["黒タイツ", "タイツ", "裤袜"]"#,
            "False",
        ])
        .unwrap();
        wtr.write_record([
            "2",
            "1.0",
            "1.0",
            "black_pantyhose",
            "",
            "False",
            r#"["黒タイツ"]"#,
            "False",
        ])
        .unwrap();
        wtr.write_record([
            "3",
            "1.0",
            "1.0",
            "original",
            "Original works, not fan art.",
            "False",
            r#"["オリジナル"]"#,
            "False",
        ])
        .unwrap();
        wtr.write_record([
            "4",
            "1.0",
            "1.0",
            "dead_tag",
            "",
            "False",
            r#"["幽霊"]"#,
            "True",
        ])
        .unwrap();
        wtr.write_record([
            "5",
            "1.0",
            "1.0",
            "unknown_tag",
            "",
            "False",
            r#"["未知"]"#,
            "False",
        ])
        .unwrap();
        wtr.flush().unwrap();
    }
    let store = DictionaryStore::open(&tmp.path().join("dicts"), &tmp.path().join("u.db")).unwrap();
    store
        .import_file(
            "pixiv",
            ImportFormat::FfdkjPixivSqlite,
            &pixiv_src,
            &ImportOptions {
                revision: Some("p1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .import_file(
            "danbooru",
            ImportFormat::FfdkjDanbooruSqlite,
            &booru_src,
            &ImportOptions {
                revision: Some("d1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let rep = store
        .import_file(
            "danbooru",
            ImportFormat::DanbooruWikiPagesCsv,
            &wiki_csv,
            &ImportOptions {
                revision: Some("w1".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // Wiki data lands in its own namespace; the tag dictionary is untouched.
    assert_eq!(rep.site_namespace, "danbooru_wiki");
    // 3 + 1 + 1 + 1 names; the is_deleted=True page contributed nothing.
    assert_eq!(rep.row_count, 6);
    assert_eq!(
        store
            .lookup("danbooru", None, "pantyhose", "zh_CN")
            .unwrap()
            .unwrap()
            .other_names,
        Vec::<String>::new()
    );
    assert_eq!(
        store.wiki_other_names_for("danbooru", "pantyhose").unwrap(),
        vec![
            "タイツ".to_string(),
            "裤袜".to_string(),
            "黒タイツ".to_string()
        ]
    );
    // Deleted pages are skipped; pages for tags the dictionary does not carry
    // are still stored (the wiki release is dictionary-independent) but never
    // surface as cross-links.
    assert!(
        store
            .wiki_other_names_for("danbooru", "dead_tag")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .wiki_other_names_for("danbooru", "unknown_tag")
            .unwrap(),
        vec!["未知".to_string()]
    );

    let report = store.build_cross_site_links("pixiv", "danbooru").unwrap();
    assert_eq!(report.by_other_name, 2);
    assert_eq!(report.link_count, 2);

    // One Pixiv tag maps to multiple Danbooru tags, and the target card carries
    // the wiki other names as evidence.
    let resolved = store
        .resolve_cross_site("pixiv", None, "黒タイツ", "zh_CN", None)
        .unwrap();
    let targets: Vec<&str> = resolved
        .links
        .iter()
        .map(|l| l.target_canonical.as_str())
        .collect();
    assert_eq!(targets, vec!["black_pantyhose", "pantyhose"]);
    assert!(
        resolved
            .links
            .iter()
            .all(|l| l.matched_via == "danbooru_other_name")
    );
    assert!(
        resolved.links[0]
            .card
            .as_ref()
            .unwrap()
            .other_names
            .contains(&"黒タイツ".to_string())
    );
}

#[test]
fn danbooru_alias_csv_merges_active_aliases_and_skips_unknown_canonicals() {
    let tmp = tempdir().unwrap();
    let booru_src = tmp.path().join("danbooru_alias.sqlite");
    build_ffdkj_danbooru_fixture(
        &booru_src,
        &[
            (
                "self-cannibalism",
                "同类相食",
                "self-cannibalism",
                1200,
                "0",
            ),
            ("pantyhose", "连裤袜", "pantyhose", 500000, "0"),
        ],
    );
    let pixiv_src = tmp.path().join("pixiv_alias.sqlite");
    build_ffdkj_pixiv_fixture(
        &pixiv_src,
        &[(
            "autocannibalism",
            "同类相食",
            "autocannibalism",
            800,
            "General",
        )],
    );
    let alias_csv = tmp.path().join("tag_aliases.csv");
    {
        let mut wtr = csv::Writer::from_path(&alias_csv).unwrap();
        wtr.write_record(["id", "antecedent_name", "consequent_name", "status"])
            .unwrap();
        // active: merges into the canonical entry
        wtr.write_record(["1", "autocannibalism", "self-cannibalism", "active"])
            .unwrap();
        // identity alias: skipped
        wtr.write_record(["2", "pantyhose", "pantyhose", "active"])
            .unwrap();
        // non-active alias: skipped
        wtr.write_record(["3", "old_tights", "pantyhose", "deleted"])
            .unwrap();
        // unknown canonical: no stub row created
        wtr.write_record(["4", "ghost_alias", "missing_tag", "active"])
            .unwrap();
        wtr.flush().unwrap();
    }

    let store = DictionaryStore::open(&tmp.path().join("dicts"), &tmp.path().join("u.db")).unwrap();
    store
        .import_file(
            "pixiv",
            ImportFormat::FfdkjPixivSqlite,
            &pixiv_src,
            &ImportOptions {
                revision: Some("p1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .import_file(
            "danbooru",
            ImportFormat::FfdkjDanbooruSqlite,
            &booru_src,
            &ImportOptions {
                revision: Some("d1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let rep = store
        .import_file(
            "danbooru",
            ImportFormat::DanbooruTagAliasesCsv,
            &alias_csv,
            &ImportOptions {
                revision: Some("a1".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(rep.site_namespace, "danbooru");
    assert_eq!(rep.row_count, 2);

    let cannibalism = store
        .lookup("danbooru", None, "self-cannibalism", "zh_CN")
        .unwrap()
        .unwrap();
    assert_eq!(cannibalism.aliases, vec!["autocannibalism".to_string()]);
    // Passing through the alias still resolves to the canonical card.
    assert_eq!(
        store
            .lookup("danbooru", None, "autocannibalism", "zh_CN")
            .unwrap()
            .unwrap()
            .canonical_tag,
        "self-cannibalism"
    );
    assert!(
        store
            .lookup("danbooru", None, "pantyhose", "zh_CN")
            .unwrap()
            .unwrap()
            .aliases
            .is_empty()
    );
    assert_eq!(
        store
            .lookup("danbooru", None, "missing_tag", "zh_CN")
            .unwrap(),
        None
    );

    // Alias evidence alone bridges Pixiv -> Danbooru.
    let report = store.build_cross_site_links("pixiv", "danbooru").unwrap();
    assert_eq!(report.by_alias, 1);
    assert_eq!(report.by_name, 0);
    assert_eq!(report.link_count, 1);
    let resolved = store
        .resolve_cross_site("pixiv", None, "autocannibalism", "zh_CN", None)
        .unwrap();
    assert_eq!(resolved.links[0].target_canonical, "self-cannibalism");
    assert_eq!(resolved.links[0].matched_via, "danbooru_alias");
}
