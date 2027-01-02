//! Sidebar activation uses the published snapshot. Only edits need SQLite.
use super::*;
use fold_edit::{FoldEdit, SavedFolds, apply_saved_folds};

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Change {
    preset_id: String,
    #[serde(default)]
    change: FoldEdit,
    #[serde(default)]
    folds: SavedFolds,
    #[serde(default)]
    undo: bool,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Open {
    preset_id: String,
    #[serde(default)]
    pane: Option<PaneId>,
    #[serde(default)]
    tab: bool,
}

pub(super) fn register(app: &App, runtime: Runtime) {
    let opened = runtime.clone();
    app.commands
        .register::<Open, _>(
            ID,
            Topic::Find,
            "pool.open_folded",
            words!(search_pool_open_folded = "Open incremental preset with folded groups"),
            words!(
                search_pool_open_folded_description =
                    "Restore the saved groups when opening an incremental search preset"
            ),
            move |a, app| {
                let pane = app.pane_or_active(a.pane);
                let loc = location_of(&a.preset_id);
                let target = if a.tab {
                    app.new_tab_as_kept(Some(pane), loc, None, false)?.1
                } else {
                    app.navigate_as_kept(pane, &loc, None)?;
                    pane
                };
                let saved = opened.fold_snapshots.lock().get(&a.preset_id).cloned();
                if let Some((root, folds)) = saved {
                    apply_saved_folds(app, target, &folds, Some(&root));
                }
                Ok(Outcome::Done)
            },
        )
        .shows();
    app.commands.register::<Change, _>(
        ID,
        Topic::Find,
        "pool.edit_folds",
        words!(search_pool_edit_folds = "Edit incremental preset groups"),
        words!(
            search_pool_edit_folds_description =
                "Change saved folds without rebuilding the search index"
        ),
        move |a, app| {
            let rt = runtime.clone();
            let weak = app.weak();
            let save = move || {
                let Some(app) = weak.upgrade() else { return };
                match rt.store.edit_folds(&a.preset_id, &a.change, &a.folds) {
                    Ok(Some(old)) => {
                        rt.publish_sidebar(&app);
                        app.notify_undoable(
                            words!(search_pool_folds_saved = "Updated folded groups"),
                            a.undo,
                            Invocation::new("pool.edit_folds")
                                .with("preset_id", a.preset_id)
                                .with("folds", old)
                                .with("undo", !a.undo),
                        );
                    }
                    Ok(None) => {}
                    Err(error) => app.notify(
                        NotifyLevel::Error,
                        words!(
                            search_pool_folds_failed = "Could not save folded groups: { $error }",
                            error = error
                        ),
                    ),
                }
            };
            if skwir_core::scheduler::on_window_thread() {
                app.scheduler.spawn(
                    Priority::Normal,
                    "pool.fold_edit",
                    runtime.lifetime.child(),
                    save,
                );
            } else {
                save();
            }
            Ok(Outcome::Done)
        },
    );
}
