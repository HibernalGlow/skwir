use super::*;
use skwir_core::app::AppConfig;
use skwir_core::op::{EntryRef, Plan, Rename};
use skwir_core::words::Words;

fn home_tempdir() -> tempfile::TempDir {
    let base = dirs::home_dir().unwrap().join(".cache").join("skwir-tests");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("tagspaces-")
        .tempdir_in(base)
        .unwrap()
}

fn app(tmp: &Path) -> Arc<App> {
    let app = App::new(AppConfig::ephemeral(tmp.join("state"))).unwrap();
    app.plugins.add(Arc::new(TagSpacesPlugin), &app);
    app
}

fn run(app: &App, op: Box<dyn skwir_core::op::Operation>) -> Option<String> {
    let mut plan = Plan::new(Words::as_written("op"));
    plan.steps.push(op);
    app.executor
        .execute_blocking(&plan, app.lifetime())
        .error
        .map(|e| e.english())
}

/// A sidecar as `TagSpaces` documents it.
const SIDECAR: &str = r##"{
  "id": "4194969c6bb84ad3acac779645c90e70",
  "tags": [
    { "title": "tag1", "type": "sidecar", "color": "#ffcc24", "textcolor": "#ffffff" },
    { "title": "done", "type": "sidecar", "color": "#008000ff", "textcolor": "white" }
  ],
  "description": "# Some description\n\nin *markdown* format"
}"##;

#[test]
fn colors_read_as_the_nearest_of_the_palette() {
    assert_eq!(nearest("#ffcc24"), Some("yellow"));
    assert_eq!(nearest("#008000ff"), Some("green"));
    assert_eq!(nearest("#e53935"), Some("red"));
    assert_eq!(nearest("#a47ae2"), Some("purple"));
    assert_eq!(nearest("#cccccc"), None, "a gray");
    for color in skwir_core::metadata::TAG_COLORS {
        let hex = hex_of(color).expect("each color of the palette is written");
        assert_eq!(nearest(hex), Some(color), "and read back as itself");
    }
    assert_eq!(nearest("white"), None);
}

#[test]
fn a_sidecar_is_read_edited_in_place_and_undone() {
    let tmp = home_tempdir();
    let dir = tmp.path().join("docs");
    std::fs::create_dir_all(dir.join(".ts")).unwrap();
    let file = dir.join("it's a.pdf");
    std::fs::write(&file, b"x").unwrap();
    std::fs::write(dir.join(".ts/it's a.pdf.json"), SIDECAR).unwrap();
    let app = app(tmp.path());
    let read = || app.notes.read_path(&file, &app.notes.policy());
    let notes = read();
    assert_eq!(notes.tag_names(), ["tag1", "done"]);
    assert_eq!(notes.tag("done").unwrap().color.as_deref(), Some("green"));
    assert_eq!(
        notes.comment.as_deref(),
        Some("# Some description\n\nin *markdown* format")
    );

    let edit = app
        .notes
        .edit(EntryRef::from_path(&file).unwrap())
        .tags(vec!["done".into(), "new".into()])
        .comment(Some("short".into()));
    assert_eq!(run(&app, Box::new(edit)), None);
    let json: Value =
        serde_json::from_slice(&std::fs::read(dir.join(".ts/it's a.pdf.json")).unwrap()).unwrap();
    assert_eq!(json["id"], "4194969c6bb84ad3acac779645c90e70", "kept");
    assert_eq!(
        json["tags"][0]["color"], "#008000ff",
        "a kept tag keeps its color"
    );
    assert_eq!(json["tags"][1]["title"], "new");
    assert_eq!(json["description"], "short");
    app.executor.undo_blocking(app.lifetime()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join(".ts/it's a.pdf.json")).unwrap(),
        SIDECAR
    );
}

#[test]
fn a_folders_own_notes_are_inside_it_and_sidecars_follow_their_files() {
    let tmp = home_tempdir();
    let dir = tmp.path().join("docs");
    let folder = dir.join("Trip d'été");
    std::fs::create_dir_all(folder.join(".ts")).unwrap();
    std::fs::create_dir_all(dir.join(".ts")).unwrap();
    std::fs::write(folder.join(".ts/tsm.json"), SIDECAR).unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, b"x").unwrap();
    std::fs::write(dir.join(".ts/a.txt.json"), SIDECAR).unwrap();
    std::fs::write(dir.join(".ts/a.txt.jpg"), b"thumbnail").unwrap();
    let app = app(tmp.path());
    assert_eq!(
        app.notes
            .read_path(&folder, &app.notes.policy())
            .tag_names(),
        ["tag1", "done"]
    );
    assert_eq!(
        run(
            &app,
            Box::new(Rename {
                entry: EntryRef::from_path(&file).unwrap(),
                new_name: "b.txt".into(),
            })
        ),
        None
    );
    assert!(dir.join(".ts/b.txt.json").exists() && dir.join(".ts/b.txt.jpg").exists());
    assert!(!dir.join(".ts/a.txt.json").exists());
    assert!(TagSpacesCompanion.is_folder(OsStr::new(".ts")));
}

#[test]
fn a_locations_index_hints_where_a_tag_is() {
    let tmp = home_tempdir();
    let root = tmp.path().join("location");
    std::fs::create_dir_all(root.join(".ts")).unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let index = serde_json::json!([
        { "path": root.join("sub/a.txt"), "tags": [{ "title": "Work" }] },
        { "path": "b.txt", "tags": [{ "title": "home" }] },
        { "path": root.join("c.txt"), "tags": [] },
    ]);
    std::fs::write(root.join(".ts/tsi.json"), index.to_string()).unwrap();
    let hint = IndexHint::default();
    let cancel = CancelToken::new();
    assert_eq!(
        hint.candidates(keys::TAGS, "work", &root, &cancel),
        Some(vec![root.join("sub/a.txt")])
    );
    assert_eq!(
        hint.candidates(keys::TAGS, "home", &root.join("sub"), &cancel),
        Some(Vec::new()),
        "under the search's root only"
    );
    assert_eq!(
        hint.candidates(keys::TAGS, "home", &root, &cancel),
        Some(vec![root.join("b.txt")])
    );
    assert_eq!(hint.candidates(keys::TAGS, "x", tmp.path(), &cancel), None);
}

#[test]
fn rating_is_read_written_in_half_star_steps_and_cleared() {
    let tmp = home_tempdir();
    let dir = tmp.path().join("docs");
    let folder = dir.join("album");
    std::fs::create_dir_all(dir.join(".ts")).unwrap();
    std::fs::create_dir_all(folder.join(".ts")).unwrap();
    let file = dir.join("cover.png");
    std::fs::write(&file, b"x").unwrap();
    std::fs::write(
        dir.join(".ts/cover.png.json"),
        r#"{"id":"abc","tags":[],"rating":3.5}"#,
    )
    .unwrap();
    std::fs::write(
        folder.join(".ts/tsm.json"),
        r#"{"tags":[],"rating":5}"#,
    )
    .unwrap();

    let app = app(tmp.path());
    assert_eq!(
        app.notes.read_path(&file, &app.notes.policy()).rating,
        Some(7)
    );
    assert_eq!(
        app.notes.read_path(&folder, &app.notes.policy()).rating,
        Some(10)
    );

    // Write integer star rating (4 stars = 8 half-stars)
    let edit = app
        .notes
        .edit(EntryRef::from_path(&file).unwrap())
        .rating(Some(8));
    assert_eq!(run(&app, Box::new(edit)), None);
    let json: Value =
        serde_json::from_slice(&std::fs::read(dir.join(".ts/cover.png.json")).unwrap()).unwrap();
    assert_eq!(json["id"], "abc");
    assert_eq!(json["rating"], 4);

    // Clear rating removes the field
    let clear = app
        .notes
        .edit(EntryRef::from_path(&file).unwrap())
        .rating(None);
    assert_eq!(run(&app, Box::new(clear)), None);
    let json: Value =
        serde_json::from_slice(&std::fs::read(dir.join(".ts/cover.png.json")).unwrap()).unwrap();
    assert!(json.get("rating").is_none());

    // Invalid ratings are ignored on read
    assert_eq!(notes_of(&serde_json::json!({"rating": 0})).unwrap().rating, None);
    assert_eq!(notes_of(&serde_json::json!({"rating": 6})).unwrap().rating, None);
    assert_eq!(notes_of(&serde_json::json!({"rating": -1})).unwrap().rating, None);
}

#[test]
fn a_locations_index_reads_meta_tags_and_deduplicates() {
    let tmp = home_tempdir();
    let root = tmp.path().join("location");
    std::fs::create_dir_all(root.join(".ts")).unwrap();
    let index = serde_json::json!([
        {
            "path": "a.png",
            "tags": [{ "title": "blue_hair" }],
            "meta": { "tags": [{ "title": "BLUE_HAIR" }, { "title": "solo" }] }
        },
        {
            "path": "b.png",
            "meta": { "tags": [{ "title": "solo" }] }
        }
    ]);
    std::fs::write(root.join(".ts/tsi.json"), index.to_string()).unwrap();
    let hint = IndexHint::default();
    let cancel = CancelToken::new();
    assert_eq!(
        hint.candidates(keys::TAGS, "solo", &root, &cancel),
        Some(vec![root.join("a.png"), root.join("b.png")])
    );
    assert_eq!(
        hint.candidates(keys::TAGS, "blue_hair", &root, &cancel),
        Some(vec![root.join("a.png")])
    );
}

#[test]
fn ai_provenance_aesthetic_promote_reject_and_non_destructive_edit() {
    let tmp = home_tempdir();
    let dir = tmp.path().join("gallery");
    std::fs::create_dir_all(dir.join(".ts")).unwrap();
    let file = dir.join("art.avif");
    std::fs::write(&file, b"x").unwrap();
    let raw = serde_json::json!({
        "id": "work-1",
        "tags": [
            { "title": "blue_hair", "type": "sidecar", "source": "wd14", "generatedBy": "wd-eva02", "score": 0.9125, "pages": [1, 3] },
            { "title": "1girl", "type": "sidecar", "score": 0.85 },
            { "title": "artist:foo", "type": "sidecar", "source": "eh", "score": 0.5 },
            { "title": "wallpaper", "type": "sidecar", "source": "manual" },
            { "title": "noise_tag", "type": "sidecar", "generatedBy": "wd-eva02", "score": 0.42 }
        ],
        "rejectedAiTags": ["noise_tag"],
        "aesthetic": { "percentile": 87.4, "score": 6.8 },
        "waitPageIndex": { "byTag": { "blue_hair": [1, 3] } }
    });
    std::fs::write(
        dir.join(".ts/art.avif.json"),
        serde_json::to_vec_pretty(&raw).unwrap(),
    )
    .unwrap();

    let app = app(tmp.path());
    let read = || app.notes.read_path(&file, &app.notes.policy());
    let notes = read();

    // noise_tag suppressed by rejectedAiTags
    assert_eq!(
        notes.tag_names(),
        ["blue_hair", "1girl", "artist:foo", "wallpaper"]
    );
    assert!(notes.tag("blue_hair").unwrap().ai);
    assert_eq!(notes.tag("blue_hair").unwrap().score, Some(9125));
    assert!(notes.tag("1girl").unwrap().ai);
    assert_eq!(notes.tag("1girl").unwrap().score, Some(8500));
    assert!(!notes.tag("artist:foo").unwrap().ai, "eh is protected");
    assert_eq!(notes.tag("artist:foo").unwrap().score, None);
    assert!(!notes.tag("wallpaper").unwrap().ai);
    assert_eq!(notes.rejected_ai_tags, ["noise_tag"]);
    assert_eq!(notes.aesthetic, Some(874));

    // Aesthetic 0..=1 scale normalized to 0..=100
    assert_eq!(
        notes_of(&serde_json::json!({"aesthetic": {"percentile": 0.855}}))
            .unwrap()
            .aesthetic,
        Some(855)
    );

    // Promote AI tag -> source="manual", generatedBy removed, pages/waitPageIndex/aesthetic preserved
    let promote = app
        .notes
        .edit(EntryRef::from_path(&file).unwrap())
        .promote_tag("blue_hair");
    assert_eq!(run(&app, Box::new(promote)), None);
    let after: Value =
        serde_json::from_slice(&std::fs::read(dir.join(".ts/art.avif.json")).unwrap()).unwrap();
    let bh = after["tags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"] == "blue_hair")
        .unwrap();
    assert_eq!(bh["source"], "manual");
    assert!(bh.get("generatedBy").is_none());
    assert_eq!(bh["pages"], serde_json::json!([1, 3]));
    assert_eq!(after["aesthetic"]["percentile"], 87.4);
    assert_eq!(
        after["waitPageIndex"]["byTag"]["blue_hair"],
        serde_json::json!([1, 3])
    );
    assert!(!read().tag("blue_hair").unwrap().ai);

    // Reject AI tag -> removed from tags and appended to rejectedAiTags
    let reject = app
        .notes
        .edit(EntryRef::from_path(&file).unwrap())
        .reject_ai_tag("1girl");
    assert_eq!(run(&app, Box::new(reject)), None);
    let after2: Value =
        serde_json::from_slice(&std::fs::read(dir.join(".ts/art.avif.json")).unwrap()).unwrap();
    assert!(
        after2["tags"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["title"] != "1girl")
    );
    assert_eq!(
        after2["rejectedAiTags"],
        serde_json::json!(["1girl", "noise_tag"])
    );
    assert!(read().tag("1girl").is_none());

    // Undo restores 1girl and previous rejectedAiTags
    app.executor.undo_blocking(app.lifetime()).unwrap();
    assert!(read().tag("1girl").unwrap().ai);
    assert_eq!(read().rejected_ai_tags, ["noise_tag"]);
}
