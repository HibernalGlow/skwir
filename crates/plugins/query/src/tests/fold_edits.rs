use super::*;
use serde_json::json;

#[test]
fn group_menu_appends_two_folds_and_sidebar_removes_one_after_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("library");
    for folder in ["first", "second", "old", "other"] {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sample.txt"), b"sample").unwrap();
    }
    let load = || {
        let mut config = AppConfig::ephemeral(tmp.path());
        config.settings_path = Some(tmp.path().join("settings.toml"));
        let app = App::new(config).unwrap();
        app.plugins.add(Arc::new(QueryPlugin::default()), &app);
        let pane = app.workspace.read().active_id();
        app.set_folds_drawn(pane, true);
        (app, pane)
    };
    let (app, pane) = load();
    app.workspace.write().pane_mut(pane).unwrap().sort.group =
        skwir_core::grouping::GroupBy::Key(skwir_core::location::SortKey::Folder);
    let location = location_for("ext:txt", Some(&root));
    app.navigate_as_kept(pane, &location, None).unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(10)));
    let old = json!({"folded_folders":["old"]});
    edit(
        &app,
        "query.save",
        json!({"name":"Local","pane":pane,"folds":old}),
    );
    edit(
        &app,
        "query.save_preset",
        json!({"name":"Portable","expr":"kind:document","folds":old,"default_on_search":true}),
    );
    for folder in ["first", "second"] {
        let spans = app.workspace.read().pane(pane).unwrap().groups();
        let group = spans
            .iter()
            .position(|span| {
                span.group.as_ref().and_then(|g| g.folder_path.as_deref())
                    == Some(&root.join(folder))
            })
            .unwrap();
        app.dispatch(&Invocation::with_args(
            "group_fold",
            &json!({"pane":pane,"group":group,"mode":"fold"}),
        ))
        .unwrap();
    }
    let Outcome::Value(value) = app
        .dispatch(&Invocation::with_args(
            "query.group_menu",
            &json!({"pane":pane}),
        ))
        .unwrap()
    else {
        panic!()
    };
    let targets: Vec<_> = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["command"])
        .filter(|cmd| cmd["name"] == "query.update_preset")
        .collect();
    assert_eq!(targets.len(), 2);
    for target in targets {
        let args = target["args"].clone();
        assert_eq!(args["change"], "append");
        edit(&app, "query.update_preset", args.clone());
        app.dispatch(&Invocation::with_args("query.update_preset", &args))
            .unwrap();
    }
    drop(app);
    let (app, pane) = load();
    let entries = saved(&app);
    assert_eq!(entries.len(), 2);
    for s in &entries {
        assert_eq!(s.folds.folded_folders, ["old", "first", "second"]);
    }
    assert!(entries[1].default_on_search);
    assert_eq!(entries[1].expr, "kind:document");
    let local = place(entries[0].clone());
    app.dispatch(&local.open()).unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(10)));
    assert_eq!(app.pane_location(pane).unwrap().rest, location.rest);
    assert_eq!(app.workspace.read().pane(pane).unwrap().order().len(), 1);
    let remove = &local
        .menu
        .iter()
        .find(|item| item.command.args["change"]["remove_folder"] == "first")
        .unwrap()
        .command;
    let undo = edit(&app, &remove.name, remove.args.clone());
    assert_eq!(saved(&app)[0].folds.folded_folders, ["old", "second"]);
    assert_eq!(saved(&app)[1], entries[1]);
    edit(&app, &undo.name, undo.args);
    assert_eq!(saved(&app), entries);
}

#[test]
fn incremental_preset_can_receive_and_remove_folds_without_rebuilding() {
    use skwir_plugin_search_pool::{SearchPoolPlugin, location_of};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("gallery");
    std::fs::create_dir_all(root.join("set")).unwrap();
    std::fs::write(root.join("set/sample.txt"), b"sample").unwrap();
    let app = App::new(AppConfig::ephemeral(tmp.path().join("state"))).unwrap();
    app.plugins.add(Arc::new(SearchPoolPlugin::default()), &app);
    app.plugins.add(Arc::new(QueryPlugin::default()), &app);
    app.dispatch(&Invocation::with_args(
        "pool.save",
        &json!({"name":"Gallery","preset_id":"gallery","root":root,"spec":"ext:txt"}),
    ))
    .unwrap();
    assert!(app.scheduler.wait_idle_here(Duration::from_secs(10)));
    let pane = app.workspace.read().active_id();
    app.set_folds_drawn(pane, true);
    app.navigate_as_kept(pane, &location_for("ext:txt", Some(&root)), None)
        .unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(10)));
    let folds = SavedFolds {
        group_by: Some(skwir_core::location::SortKey::Folder),
        folded_folders: vec!["set".into()],
        ..Default::default()
    };
    apply_saved_folds(&app, pane, &folds, Some(&root));
    let Outcome::Value(value) = app
        .dispatch(&Invocation::with_args(
            "query.group_menu",
            &json!({"pane":pane}),
        ))
        .unwrap()
    else {
        panic!()
    };
    let target = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["command"])
        .find(|cmd| cmd["args"]["pool_id"] == "gallery")
        .unwrap();
    app.dispatch(&Invocation::with_args(
        "query.update_preset",
        &target["args"],
    ))
    .unwrap();
    let gallery = || {
        app.registry
            .places
            .all()
            .into_iter()
            .find(|p| p.location == location_of("gallery"))
            .unwrap()
    };
    let place = gallery();
    assert_eq!(place.open().name.as_ref(), "pool.open_folded");
    app.dispatch(&place.open()).unwrap();
    assert!(app.pump_until_complete(pane, Duration::from_secs(10)));
    assert_eq!(app.workspace.read().pane(pane).unwrap().order().len(), 0);
    let remove = place
        .menu
        .iter()
        .find(|m| m.command.args["change"]["remove_folder"] == "set")
        .unwrap();
    app.dispatch(&remove.command).unwrap();
    assert!(gallery().activate.is_none());
    let Outcome::Value(list) = app.dispatch(&Invocation::new("pool.list")).unwrap() else {
        panic!()
    };
    assert_eq!(list[0]["item_count"], 1);
}

#[test]
fn fold_edit_preserves_children_and_rejects_incompatible_groupings() {
    use fold_edit::FoldEdit;
    use skwir_core::location::SortKey;
    let original = SavedFolds {
        group_by: Some(SortKey::Folder),
        folder_buckets: vec!["books".into()],
        folded_buckets: vec!["books".into()],
        folded_folders: vec!["books/one".into()],
        ..Default::default()
    };
    let other = SavedFolds {
        group_by: Some(SortKey::Size),
        folded_labels: vec!["small".into()],
        ..Default::default()
    };
    assert!(FoldEdit::Append.apply(&original, &other).is_err());
    let without_parent = FoldEdit::RemoveBucket("books".into())
        .apply(&original, &SavedFolds::default())
        .unwrap();
    assert!(without_parent.folder_buckets.is_empty());
    assert!(without_parent.folded_buckets.is_empty());
    assert_eq!(without_parent.folded_folders, ["books/one"]);
    assert!(
        FoldEdit::RemoveFolder("books/one".into())
            .apply(&without_parent, &SavedFolds::default())
            .unwrap()
            .is_empty()
    );
    assert_eq!(FoldEdit::Append.apply(&other, &other).unwrap(), other);
    assert!(
        FoldEdit::RemoveLabel("small".into())
            .apply(&other, &SavedFolds::default())
            .unwrap()
            .is_empty()
    );
}
