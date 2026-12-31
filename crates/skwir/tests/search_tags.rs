//! The Tag chip and Find Similar, through the commands the UI runs, with
//! the tags plugin reading real extended attributes.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use skwir_core::app::{App, AppConfig};
use skwir_core::command::{Invocation, Outcome};
use skwir_core::location::Location;
use skwir_core::workspace::PaneId;

/// A folder where extended attributes work: not `/tmp`, often a tmpfs.
fn home_tempdir() -> tempfile::TempDir {
    let base = dirs::home_dir().unwrap().join(".cache").join("skwir-tests");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("search-tags-")
        .tempdir_in(base)
        .unwrap()
}

fn names(app: &App, pane: PaneId) -> BTreeSet<String> {
    let ws = app.workspace.read();
    ws.pane(pane)
        .unwrap()
        .listing
        .iter()
        .map(|e| e.name_str().into_owned())
        .collect()
}

fn value(app: &App, name: &str, args: serde_json::Value) -> serde_json::Value {
    let invocation = Invocation {
        name: name.into(),
        args,
    };
    match app.dispatch(&invocation).unwrap() {
        Outcome::Value(v) => v,
        other => panic!("{name}: {other:?}"),
    }
}

#[test]
fn the_tag_chip_offers_the_tags_found_and_find_similar_shares_them() {
    let tmp = home_tempdir();
    let root = tmp.path().join("it's tagged");
    std::fs::create_dir(&root).unwrap();
    for (name, tags) in [
        ("a.txt", Some("work,to do")),
        ("b.txt", Some("work")),
        ("c.txt", None),
        ("d.png", Some("holiday")),
    ] {
        let path = root.join(name);
        std::fs::write(&path, name).unwrap();
        if let Some(tags) = tags
            && skwir_core::fs::xattr::set(&path, "user.xdg.tags", tags.as_bytes()).is_err()
        {
            eprintln!("skipped: no user extended attributes here");
            return;
        }
    }
    let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
    app.plugins
        .add(Arc::new(skwir_plugin_query::QueryPlugin::default()), &app);
    app.plugins
        .add(Arc::new(skwir_plugin_tags::TagsPlugin::default()), &app);
    let pane = app.workspace.read().active_id();
    app.navigate(pane, &Location::from_path(&root)).unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(5)));

    // An empty search, as Enter on nothing starts one; its listing has
    // read no tags, so the picker reads them from the files.
    app.dispatch(&Invocation::with_args(
        "query.search",
        &serde_json::json!({ "expr": "" }),
    ))
    .unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(5)));
    let chips = value(&app, "query.describe", serde_json::json!({}));
    let tag_chip = chips["chips"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "tag")
        .unwrap()
        .clone();
    assert_eq!(tag_chip["choices"][0]["command"]["name"], "ui.choose");
    let source: Invocation =
        serde_json::from_value(tag_chip["choices"][0]["command"]["args"]["source"].clone())
            .unwrap();
    let answer = value(&app, &source.name, source.args.clone());
    // The chooser's words come as data, said in the window's language.
    let english = |value: &serde_json::Value| {
        serde_json::from_value::<skwir_core::words::Words>(value.clone())
            .unwrap()
            .english()
    };
    let titles: Vec<String> = answer["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| english(&c["title"]))
        .collect();
    assert_eq!(
        titles,
        ["work", "holiday", "to do", "Another tag…"],
        "most used first"
    );
    assert_eq!(english(&answer["choices"][0]["detail"]), "2 files");
    // Choosing one refines the search.
    let work: Invocation = serde_json::from_value(answer["choices"][0]["command"].clone()).unwrap();
    app.dispatch(&work).unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(5)));
    assert_eq!(
        names(&app, pane),
        BTreeSet::from(["a.txt".into(), "b.txt".into()])
    );

    // Find Similar from a.txt, by its tags (any of them) and then from
    // b.txt by its kind, in the folder the search looks in.
    app.dispatch(&Invocation::with_args(
        "select",
        &serde_json::json!({ "names": ["a.txt"] }),
    ))
    .unwrap();
    let similar = |by: &str| {
        let before = app.pane_location(pane);
        app.dispatch(&Invocation::with_args(
            "query.similar",
            &serde_json::json!({ "by": by }),
        ))
        .unwrap();
        // It builds the search on a worker, then navigates.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while app.pane_location(pane) == before {
            assert!(std::time::Instant::now() < deadline, "{by}: no search");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.pump_until_complete(pane, Duration::from_secs(5)));
        let location = app.pane_location(pane).unwrap();
        assert_eq!(
            skwir_plugin_query::lang::parse(&location.rest)
                .unwrap()
                .root,
            root
        );
        names(&app, pane)
    };
    assert_eq!(
        similar("tags"),
        BTreeSet::from(["a.txt".into(), "b.txt".into()])
    );
    app.dispatch(&Invocation::with_args(
        "select",
        &serde_json::json!({ "names": ["b.txt"] }),
    ))
    .unwrap();
    // The tags chosen are the pane's lens (ADR-107): a search found as
    // similar keeps them, until they are taken off.
    assert_eq!(
        similar("kind"),
        BTreeSet::from(["a.txt".into(), "b.txt".into()])
    );
    let lens = app
        .workspace
        .read()
        .pane(pane)
        .and_then(|p| p.lens().map(|l| l.words.to_string()))
        .unwrap_or_default();
    assert!(
        lens.contains("kind:text") && lens.contains("tag:work"),
        "{lens}"
    );
}

/// `tag:` offers the tags of the folder's files first, then every other
/// tag the user has (here, those a listing elsewhere read), each once
/// whatever its case; words name the folder's tags where they filter it,
/// any of the user's in a scope.
#[test]
fn tag_offers_the_folders_tags_then_the_users_others() {
    let tmp = home_tempdir();
    let (here, elsewhere) = (tmp.path().join("it's here"), tmp.path().join("élsewhere"));
    for (dir, name, tags) in [
        (&here, "a.txt", Some("work,Places/France")),
        (&here, "c.txt", None),
        (&elsewhere, "b.txt", Some("holiday,WORK")),
    ] {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, name).unwrap();
        if let Some(tags) = tags
            && skwir_core::fs::xattr::set(&path, "user.xdg.tags", tags.as_bytes()).is_err()
        {
            eprintln!("skipped: no user extended attributes here");
            return;
        }
    }
    let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
    app.plugins
        .add(Arc::new(skwir_plugin_query::QueryPlugin::default()), &app);
    app.plugins
        .add(Arc::new(skwir_plugin_tags::TagsPlugin::default()), &app);
    let pane = app.workspace.read().active_id();
    // Each folder shown and its files' notes read, as rows in view are.
    let show = |dir: &std::path::Path| {
        app.navigate(pane, &Location::from_path(dir)).unwrap();
        assert!(app.pump_until_complete(pane, Duration::from_secs(5)));
        let ids: Vec<skwir_core::EntryId> = {
            let ws = app.workspace.read();
            ws.pane(pane)
                .unwrap()
                .listing
                .iter()
                .map(|e| e.id)
                .collect()
        };
        app.dispatch(&Invocation::with_args(
            "hydrate",
            &serde_json::json!({ "ids": ids, "pane": pane }),
        ))
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            app.pump();
            let read = {
                let ws = app.workspace.read();
                let p = ws.pane(pane).unwrap();
                p.listing.iter().all(|e| e.metadata.is_filled())
            };
            if read {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "notes never read");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    show(&elsewhere);
    show(&here);

    let labels = |text: &str| -> Vec<String> {
        let v = value(
            &app,
            "query.complete",
            serde_json::json!({ "text": text, "pane": pane }),
        );
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["label"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(labels("tag:"), ["Places/France", "work", "holiday"]);
    assert_eq!(labels("#"), ["Places/France", "work", "holiday"]);
    assert_eq!(labels("tag:ho"), ["holiday"]);
    let answer = value(&app, "tags.known", serde_json::json!({}));
    let known: Vec<&str> = answer["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    assert_eq!(known.len(), 3, "{known:?}: each tag once");
    // Asked with the number of the tags held, while nothing changed: the
    // number alone, the tags not sent again.
    let generation = answer["generation"].clone();
    let again = value(
        &app,
        "tags.known",
        serde_json::json!({ "generation": generation }),
    );
    assert_eq!(again["generation"], generation);
    assert!(again.get("tags").is_none(), "{again}");
    // Asked with another number, the tags are sent.
    let stale = value(&app, "tags.known", serde_json::json!({ "generation": 0 }));
    assert_eq!(stale["tags"].as_array().map(Vec::len), Some(3), "{stale}");

    // The field's own rows: in the folder, `holiday` is a name; in a
    // scope, a tag of the user's.
    let field = app
        .registry
        .suggesters
        .all()
        .into_iter()
        .find(|s| s.0.id() == "query" && s.0.searches())
        .expect("the query plugin's field");
    let reading = |scope: Option<Location>| {
        let ask = skwir_core::suggest::Ask {
            text: "holiday".into(),
            caret: 7,
            typed: skwir_core::suggest::Typed::Words,
            scope,
            shown: Some(Location::from_path(&here)),
            dir: Some(here.clone()),
            pane: Some(pane),
            lens: None,
        };
        field
            .0
            .suggest(&app, &ask, &skwir_core::cancel::CancelToken::new())
            .rows
            .into_iter()
            .find(|r| r.section == skwir_core::suggest::Section::Reading)
            .and_then(|r| r.completion)
    };
    assert_eq!(reading(None), None);
    assert_eq!(
        reading(Some(Location::from_path(tmp.path()))).as_deref(),
        Some("tag:holiday")
    );
}

/// A search's hits are stat-ed by its walk, not read whole: their size is
/// known at once, their tags and what is beside them are not. Asked for as
/// a view asks for its rows, each is read with its metadata. Before, a
/// stat counted as reading, nothing asked, and a tagged file a search
/// found showed no tags.
#[test]
fn a_search_s_hits_are_read_whole_once_asked_for() {
    use skwir_core::entry::{Value, keys};
    let tmp = home_tempdir();
    let root = tmp.path().join("it's searched");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a note.txt"), b"a").unwrap();
    std::fs::write(root.join("b photo.png"), b"b").unwrap();
    std::fs::write(root.join("b photo.png.xmp"), b"<x:xmpmeta/>").unwrap();
    if skwir_core::fs::xattr::set(root.join("a note.txt"), "user.xdg.tags", b"work").is_err() {
        eprintln!("skipped: no user extended attributes here");
        return;
    }
    let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
    app.plugins
        .add(Arc::new(skwir_plugin_query::QueryPlugin::default()), &app);
    app.plugins
        .add(Arc::new(skwir_plugin_tags::TagsPlugin::default()), &app);
    app.plugins.add(Arc::new(skwir_plugin_xmp::XmpPlugin), &app);
    let pane = app.workspace.read().active_id();
    app.navigate(pane, &Location::from_path(&root)).unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(5)));
    app.dispatch(&Invocation::with_args(
        "query.search",
        &serde_json::json!({ "expr": "" }),
    ))
    .unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(5)));
    let hit = |name: &str| -> skwir_core::Entry {
        let ws = app.workspace.read();
        ws.pane(pane)
            .unwrap()
            .listing
            .iter()
            .find(|e| e.name_str() == name)
            .unwrap_or_else(|| panic!("{name} not found"))
            .clone()
    };
    let note = hit("a note.txt");
    assert!(note.metadata.is_hydrated(), "its size is the walk's");
    assert!(!note.metadata.is_filled(), "its tags are not read yet");
    let ids = vec![note.id, hit("b photo.png").id];
    app.dispatch(&Invocation::with_args(
        "hydrate",
        &serde_json::json!({ "ids": ids, "pane": pane }),
    ))
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !(hit("a note.txt").metadata.is_filled() && hit("b photo.png").metadata.is_filled()) {
        app.pump();
        assert!(
            std::time::Instant::now() < deadline,
            "the hits were never read"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let texts = |e: &skwir_core::Entry, key: &str| -> Vec<String> {
        match e.metadata.value(key) {
            Some(Value::List(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        }
    };
    assert_eq!(texts(&hit("a note.txt"), keys::TAGS), ["work"]);
    assert_eq!(
        texts(&hit("b photo.png"), keys::COMPANIONS),
        ["b photo.png.xmp"]
    );
}

#[test]
fn tag_menu_new_search_opens_clean_search_tabs_across_contexts() {
    let tmp = home_tempdir();
    let root = tmp.path().join("library");
    std::fs::create_dir(&root).unwrap();
    let ts = root.join(".ts");
    std::fs::create_dir(&ts).unwrap();
    let mut has_xattr = true;
    for (name, tags) in [
        ("a.txt", Some("work,to do")),
        ("b.txt", Some("work")),
        ("c.txt", None),
        ("d.png", Some("holiday")),
    ] {
        let path = root.join(name);
        std::fs::write(&path, name).unwrap();
        if let Some(tags) = tags
            && has_xattr
            && skwir_core::fs::xattr::set(&path, "user.xdg.tags", tags.as_bytes()).is_err()
        {
            has_xattr = false;
        }
    }
    std::fs::write(
        ts.join("c.txt.json"),
        r#"{ "tags": [{ "title": "blue hair", "type": "sidecar", "source": "wd14", "score": 0.92 }] }"#,
    )
    .unwrap();
    std::fs::write(
        ts.join("d.png.json"),
        r#"{ "tags": [{ "title": "blue hair", "type": "sidecar", "source": "manual" }] }"#,
    )
    .unwrap();

    let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
    app.plugins
        .add(Arc::new(skwir_plugin_query::QueryPlugin::default()), &app);
    app.plugins
        .add(Arc::new(skwir_plugin_tags::TagsPlugin::default()), &app);
    app.plugins
        .add(Arc::new(skwir_plugin_tagspaces::TagSpacesPlugin), &app);

    let root_pane = app.workspace.read().active_id();
    app.navigate(root_pane, &Location::from_path(&root))
        .unwrap();
    assert!(app.pump_until_complete(root_pane, Duration::from_secs(5)));
    app.dispatch(&Invocation::with_args(
        "filter",
        &serde_json::json!({ "text": "ext:txt", "pane": root_pane }),
    ))
    .unwrap();

    let find_new_search = |cmd: &str, args: serde_json::Value| -> Invocation {
        let answer = value(&app, cmd, args);
        let items: Vec<skwir_core::registry::MenuItem> =
            serde_json::from_value(answer["items"].clone()).unwrap();
        items
            .into_iter()
            .find(|item| item.title.english() == "Search in New Tab")
            .unwrap_or_else(|| panic!("missing Search in New Tab for {cmd}"))
            .command
    };
    let active_pane = || app.workspace.read().active_id();
    let tab_count = || {
        let ws = app.workspace.read();
        let win = ws.active_window_id();
        ws.window(win).unwrap().tabs().len()
    };

    // 1. From a filtered folder, manual tag chip opens a clean new active search tab.
    let work_cmd = find_new_search(
        "tags.tag_menu",
        serde_json::json!({ "tags": ["work"], "files": true, "pane": root_pane }),
    );
    app.dispatch(&work_cmd).unwrap();
    let work_pane = active_pane();
    assert_eq!(tab_count(), 2);
    assert_ne!(work_pane, root_pane);
    assert!(app.pump_until_complete(work_pane, Duration::from_secs(5)));
    {
        let ws = app.workspace.read();
        let orig = ws.pane(root_pane).unwrap();
        assert_eq!(orig.shown().and_then(Location::path), Some(root.clone()));
        assert_eq!(orig.filter(), Some("ext:txt"));
        assert!(ws.pane(work_pane).unwrap().lens().is_none());
    }
    let work_loc = app.pane_location(work_pane).unwrap();
    let work_q = skwir_plugin_query::lang::parse(&work_loc.rest).unwrap();
    assert_eq!(work_q.root, root);
    assert_eq!(work_q.required_tag(), Some("work"));
    if has_xattr {
        assert_eq!(
            names(&app, work_pane),
            BTreeSet::from(["a.txt".into(), "b.txt".into()])
        );
    }

    // 2. From an existing search tab, another tag opens a fresh unmerged search tab.
    let todo_cmd = find_new_search(
        "tags.tag_menu",
        serde_json::json!({ "tags": ["to do"], "files": true, "pane": work_pane }),
    );
    app.dispatch(&todo_cmd).unwrap();
    let todo_pane = active_pane();
    assert_eq!(tab_count(), 3);
    assert!(app.pump_until_complete(todo_pane, Duration::from_secs(5)));
    assert_eq!(app.pane_location(work_pane), Some(work_loc));
    let todo_q =
        skwir_plugin_query::lang::parse(&app.pane_location(todo_pane).unwrap().rest).unwrap();
    assert_eq!(todo_q.root, root);
    assert_eq!(todo_q.required_tag(), Some("to do"));
    if has_xattr {
        assert_eq!(names(&app, todo_pane), BTreeSet::from(["a.txt".into()]));
    }

    // 3. AI tag chip searches ai:<tag> with spaces safely quoted (sidecar JSON, works without xattrs).
    let ai_cmd = find_new_search(
        "tags.tag_menu",
        serde_json::json!({ "tags": ["blue hair"], "files": true, "ai": true, "pane": root_pane }),
    );
    app.dispatch(&ai_cmd).unwrap();
    let ai_pane = active_pane();
    assert_eq!(tab_count(), 4);
    assert!(app.pump_until_complete(ai_pane, Duration::from_secs(5)));
    let ai_loc = app.pane_location(ai_pane).unwrap();
    let ai_q = skwir_plugin_query::lang::parse(&ai_loc.rest).unwrap();
    assert_eq!(ai_q.root, root);
    assert_eq!(ai_q.expr.unwrap().to_string(), "ai:\"blue hair\"");
    assert_eq!(names(&app, ai_pane), BTreeSet::from(["c.txt".into()]));

    // 4. Sidebar tag pill opens a new query tab scoped to the active pane's root.
    let pill_cmd = find_new_search(
        "tags.tag_menu",
        serde_json::json!({ "location": "tags:/holiday", "pane": root_pane }),
    );
    app.dispatch(&pill_cmd).unwrap();
    let pill_pane = active_pane();
    assert_eq!(tab_count(), 5);
    assert!(app.pump_until_complete(pill_pane, Duration::from_secs(5)));
    let pill_q =
        skwir_plugin_query::lang::parse(&app.pane_location(pill_pane).unwrap().rest).unwrap();
    assert_eq!(pill_q.root, root);
    assert_eq!(pill_q.required_tag(), Some("holiday"));
    if has_xattr {
        assert_eq!(names(&app, pill_pane), BTreeSet::from(["d.png".into()]));
    }

    // 5. Scoped tags: location passes its trail.base into the new search tab.
    let scoped = skwir_plugin_tags::location::Address {
        tag: Some("work".into()),
        scope: Some(root.clone()),
        ..skwir_plugin_tags::location::Address::default()
    }
    .location();
    app.navigate(root_pane, &scoped).unwrap();
    assert!(app.pump_until_complete(root_pane, Duration::from_secs(5)));
    app.dispatch(&Invocation::with_args(
        "tags.search",
        &serde_json::json!({ "tag": "holiday", "pane": root_pane }),
    ))
    .unwrap();
    let scoped_search_pane = active_pane();
    assert_eq!(tab_count(), 6);
    assert!(app.pump_until_complete(scoped_search_pane, Duration::from_secs(5)));
    let scoped_q =
        skwir_plugin_query::lang::parse(&app.pane_location(scoped_search_pane).unwrap().rest)
            .unwrap();
    assert_eq!(scoped_q.root, root);
    assert_eq!(scoped_q.required_tag(), Some("holiday"));
    if has_xattr {
        assert_eq!(
            names(&app, scoped_search_pane),
            BTreeSet::from(["d.png".into()])
        );
    }
}
