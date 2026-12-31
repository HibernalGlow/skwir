//! A bounded first batch for a recent search. The walk remains authoritative.
//! Keep it in the disposable cache, separate from explicitly saved searches.

use std::path::{Component, Path, PathBuf};

use skwir_core::app::App;
use skwir_core::location::Location;
use skwir_core::os_path::PathArg;

use crate::{ID, cache, field, lang};

pub(super) const LIMIT: usize = 1024;

// Serialize membership checks and writes with forgetting/eviction, including
// the case where a running walk finishes after the user cleared history.
pub(super) static CHANGING: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[derive(PartialEq, Eq)]
pub(super) struct Scope {
    root: PathBuf,
    criteria: String,
}

impl Scope {
    pub(super) fn new(query: &lang::Query) -> Option<Self> {
        if query.within.is_some() || query.ranking().is_some() || !query.root.is_absolute() {
            return None;
        }
        Some(Self {
            root: query.root.clone(),
            criteria: cache::criteria_expr(query)?,
        })
    }

    fn of(row: &field::Recent) -> Option<Self> {
        let mut query = lang::parse(&row.expr).ok()?;
        if !query.root_given
            && let Some(root) = &row.root
        {
            query.root.clone_from(root);
        }
        Self::new(&query)
    }

    fn key(&self, hidden: bool) -> Vec<u8> {
        let mut key = vec![u8::from(hidden)];
        key.extend_from_slice(self.root.as_os_str().as_encoded_bytes());
        key.push(0);
        key.extend_from_slice(self.criteria.as_bytes());
        key
    }

    fn remembered(&self, app: &App) -> bool {
        !app.is_unrecorded(&Location::from_path(&self.root))
            && !app.is_unrecorded(&Location::new(ID, &self.criteria))
            && field::recent(app)
                .iter()
                .any(|row| Self::of(row).as_ref() == Some(self))
    }

    fn eligible(&self, app: &App, path: &Path) -> bool {
        path.strip_prefix(&self.root).is_ok_and(|rel| {
            !rel.as_os_str().is_empty()
                && rel.components().all(|c| matches!(c, Component::Normal(_)))
        }) && !app.is_unrecorded(&Location::from_path(path))
    }

    pub(super) fn load(&self, app: &App, hidden: bool) -> Option<Vec<PathBuf>> {
        if !field::remembers(app) || app.is_unrecorded(&Location::from_path(&self.root)) {
            return None;
        }
        let bytes = app
            .cache
            .namespace(ID)
            .within("recent-results")
            .of(&self.root)
            .get(&self.key(hidden))?;
        // Avoid parsing the history on each keystroke when no batch exists.
        if !self.remembered(app) {
            return None;
        }
        let paths = serde_json::from_slice::<Vec<PathArg>>(&bytes).ok()?;
        Some(
            paths
                .into_iter()
                .take(LIMIT)
                .map(PathArg::into_inner)
                .filter(|p| self.eligible(app, p))
                .collect(),
        )
    }

    pub(super) fn store(
        &self,
        app: &App,
        hidden: bool,
        snapshot: impl FnOnce() -> Option<Vec<PathBuf>>,
    ) {
        let _one = CHANGING.lock();
        if !self.remembered(app) {
            return;
        }
        let Some(paths) = snapshot() else { return };
        let paths: Vec<_> = paths
            .into_iter()
            .take(LIMIT)
            .filter(|p| self.eligible(app, p))
            .map(PathArg)
            .collect();
        let slot = app
            .cache
            .namespace(ID)
            .within("recent-results")
            .of(&self.root);
        if let Ok(bytes) = serde_json::to_vec(&paths) {
            let _ = slot.put(&self.key(hidden), &bytes);
        }
    }
}

pub(super) fn prune(app: &App, old: &[field::Recent], kept: &[field::Recent]) {
    for row in old.iter().filter(|row| !kept.contains(row)) {
        let Some(scope) = Scope::of(row) else {
            continue;
        };
        if kept.iter().any(|r| Scope::of(r).as_ref() == Some(&scope)) {
            continue;
        }
        let slot = app
            .cache
            .namespace(ID)
            .within("recent-results")
            .of(&scope.root);
        for hidden in [false, true] {
            let _ = slot.remove(&scope.key(hidden));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use skwir_core::app::AppConfig;
    use skwir_core::cancel::CancelToken;
    use skwir_core::command::Invocation;
    use skwir_core::location::{ListingEvent, LocationProvider, Needs, OpenContext};

    use super::*;
    use crate::location_for;
    use crate::provider::{QueryProvider, Searches};

    #[test]
    fn remembered_search_seeds_a_new_app_then_reconciles_changed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Docs");
        std::fs::create_dir(&root).unwrap();
        let old = root.join("old.txt");
        let new = root.join("new.txt");
        std::fs::write(&old, "needle").unwrap();
        let expr = "content:needle";
        let loc = location_for(expr, Some(&root));
        let scope = Scope::new(&lang::parse(&loc.rest).unwrap()).unwrap();
        let make_app = || {
            let app = App::new(AppConfig::ephemeral(tmp.path())).unwrap();
            app.plugins
                .add(Arc::new(crate::QueryPlugin::default()), &app);
            app
        };
        let app = make_app();
        let pane = app.workspace.read().active_id();
        app.dispatch(&Invocation::with_args(
            "query.search",
            &serde_json::json!({
                "expr": expr, "root": root, "remember": true, "as_is": true
            }),
        ))
        .unwrap();
        assert!(app.pump_until_complete(pane, Duration::from_secs(10)));
        assert_eq!(scope.load(&app, false).unwrap(), [old.clone()]);
        drop(app);
        std::fs::write(&old, "gone").unwrap();
        std::fs::write(&new, "needle").unwrap();
        let app = make_app();
        let provider = QueryProvider::new(CancelToken::new(), Searches::default(), app.weak());
        let ctx = OpenContext {
            scheduler: app.scheduler.clone(),
            cancel: CancelToken::new(),
            batch_size: 64,
            waker: None,
            metadata: Arc::default(),
            fields: Arc::default(),
            hints: Arc::default(),
            names: Arc::default(),
            companions: Arc::default(),
            hidden_shown: false,
            reads: Needs::Nothing,
            folders_only: false,
        };
        let open = provider.open(&loc, ctx).unwrap();
        let mut names = Vec::new();
        let mut removed = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match open.events().recv_deadline(deadline).unwrap() {
                ListingEvent::Added(rows) => names.extend(rows.iter().map(|e| e.name.clone())),
                ListingEvent::Removed(ids) => removed += ids.len(),
                ListingEvent::Complete => break,
                ListingEvent::Error(e) => panic!("{e}"),
                _ => {}
            }
        }
        assert_eq!(names, ["old.txt", "new.txt"]);
        assert_eq!(removed, 1);
    }

    #[test]
    fn enter_records_results_that_finished_while_typing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("files");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("found.txt");
        std::fs::write(&path, "hello").unwrap();
        let app = App::new(AppConfig::ephemeral(tmp.path())).unwrap();
        app.plugins
            .add(Arc::new(crate::QueryPlugin::default()), &app);
        let pane = app.workspace.read().active_id();
        app.navigate(pane, &Location::from_path(&root)).unwrap();
        assert!(app.pump_until_complete(pane, Duration::from_secs(10)));
        app.step_here(pane).unwrap();
        let search = |typing: bool| {
            app.dispatch(&Invocation::with_args(
                "query.search",
                &serde_json::json!({
                    "expr": "ext:txt", "root": root, "remember": !typing,
                    "in_place": typing, "as_is": true, "pane": pane
                }),
            ))
            .unwrap();
            assert!(app.pump_until_complete(pane, Duration::from_secs(10)));
        };
        search(true);
        assert!(field::recent(&app).is_empty());
        search(false);
        let scope = Scope::of(&field::recent(&app)[0]).unwrap();
        assert_eq!(scope.load(&app, false).unwrap(), [path]);
    }

    #[test]
    fn snapshots_require_history_and_matching_scope_and_are_erased_on_forget() {
        let tmp = tempfile::tempdir().unwrap();
        let app = App::new(AppConfig::ephemeral(tmp.path())).unwrap();
        let root = tmp.path();
        let scope = |dir: &Path| {
            Scope::new(&lang::parse(&location_for("ext:txt", Some(dir)).rest).unwrap()).unwrap()
        };
        let here = scope(root);
        let path = root.join("one.txt");
        let save = || {
            here.store(&app, false, || {
                Some(vec![path.clone(), root.join("../outside.txt")])
            })
        };
        save();
        field::remember(&app, "ext:txt", Some(root));
        assert!(here.load(&app, false).is_none());
        save();
        assert_eq!(here.load(&app, false).unwrap(), [path.clone()]);
        assert!(here.load(&app, true).is_none());
        assert!(scope(&root.join("elsewhere")).load(&app, false).is_none());
        field::forget(&app, "ext:txt", Some(root));
        save();
        field::remember(&app, "ext:txt", Some(root));
        assert!(here.load(&app, false).is_none());
        save();
        app.settings.set(field::REMEMBER_KEY, false.into());
        assert!(here.load(&app, false).is_none());
        field::forget_all(&app);
        app.settings.set(field::REMEMBER_KEY, true.into());
        field::remember(&app, "ext:txt", Some(root));
        assert!(here.load(&app, false).is_none());
        save();
        for i in 0..20 {
            field::remember(&app, &format!("name:item{i}"), Some(root));
        }
        field::remember(&app, "ext:txt", Some(root));
        assert!(here.load(&app, false).is_none());
    }
}
