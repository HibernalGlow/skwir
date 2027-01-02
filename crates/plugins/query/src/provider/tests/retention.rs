use super::*;
use skwir_core::entry::keys;
use skwir_core::location::Listing;

#[test]
fn tagged_hits_expand_on_request_and_survive_refresh() {
    let tmp = home_tempdir();
    let root = tmp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let file = root.join("book.tagged");
    std::fs::write(&file, b"a").unwrap();
    std::fs::write(root.join("skip.txt"), b"a").unwrap();
    let (metadata, reached, release) = held();
    let (open, location) = open_with(&root, "tag:Work", metadata);
    reached.recv_timeout(Duration::from_secs(10)).unwrap();
    release.send(()).unwrap();
    let mut listing = Listing::default();
    apply_until(&open, &mut listing, |e| matches!(e, ListingEvent::Complete));
    let id = result_at(&open, &file);
    let row = listing.get(id).unwrap();
    assert!(row.metadata.is_hydrated() && !row.metadata.is_filled());
    assert!(row.metadata.value(keys::TAGS).is_none());
    assert_eq!(open.shared.results.lock().by_id.len(), 1);
    open.hydrate(&[id], Priority::Visible);
    apply_until(&open, &mut listing, |e| {
        matches!(e, ListingEvent::Updated(_))
    });
    assert!(
        listing
            .get(id)
            .unwrap()
            .metadata
            .value(keys::TAGS)
            .is_some()
    );
    open.shown_again();
    apply_until(&open, &mut listing, |e| matches!(e, ListingEvent::Complete));
    assert!(listing.get(id).unwrap().metadata.is_filled());
    open.set_host_visible(false);
    open.set_host_visible(true);
    assert!(open.rx.is_empty());

    let arrived = root.join("later.tagged");
    std::fs::write(&arrived, b"x").unwrap();
    let searches = followed(&open, location);
    searches.changed(&[Change::Create {
        path: arrived.clone(),
        directory: false,
        words: None,
    }]);
    apply_until(&open, &mut listing, |e| matches!(e, ListingEvent::Added(_)));
    let later = listing.get(result_at(&open, &arrived)).unwrap();
    assert!(later.metadata.value(keys::TAGS).is_none());
    assert!(!later.metadata.is_filled());
    assert!(listing.get(id).unwrap().metadata.is_filled());
}

#[test]
fn hiding_cancels_only_the_old_walk_and_return_resumes_it_once() {
    let tmp = home_tempdir();
    let root = tmp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("book.tagged"), b"x").unwrap();
    let (metadata, reached, release) = held();
    let (open, _) = open_with(&root, "tag:Work", metadata);
    reached.recv_timeout(Duration::from_secs(10)).unwrap();
    let old = open.shared.walk.lock().clone();
    open.set_host_visible(false);
    open.set_host_visible(false);
    assert!(old.is_cancelled());
    release.send(()).unwrap();
    assert!(open.shared.ctx.scheduler.wait_idle(Duration::from_secs(10)));
    assert!(
        !open
            .rx
            .try_iter()
            .any(|e| matches!(e, ListingEvent::Added(_) | ListingEvent::Complete))
    );
    open.set_host_visible(true);
    open.set_host_visible(true);
    assert_eq!(until_complete(&open), (1, 0));
    assert!(!open.shared.walk.lock().is_cancelled());
}

#[test]
fn refresh_waits_for_the_host_and_close_is_final() {
    let tmp = home_tempdir();
    std::fs::write(tmp.path().join("a.txt"), b"a").unwrap();
    let (search, _) = open(tmp.path());
    assert_eq!(until_complete(&search), (1, 0));
    search.set_host_visible(false);
    std::fs::write(tmp.path().join("b.txt"), b"b").unwrap();
    search.refresh();
    search.shown_again();
    assert!(
        search
            .shared
            .ctx
            .scheduler
            .wait_idle(Duration::from_secs(10))
    );
    assert!(search.rx.is_empty());
    search.set_host_visible(true);
    assert_eq!(until_complete(&search), (2, 0));
    search.set_host_visible(false);
    search.refresh();
    search.close();
    search.set_host_visible(true);
    assert!(search.shared.walk.lock().is_cancelled());
}

#[test]
fn provider_sort_and_an_explicit_request_keep_full_fields() {
    use skwir_core::entry::{Provenance, Value};
    use skwir_core::location::Needs;
    let path = Path::new("a");
    let id = EntryId::at_path(skwir_core::FileId::new(1, 2), path);
    let mut row = Entry::new(id, "a", EntryKind::File);
    row.metadata.set(
        keys::TAGS,
        Value::List(vec![Value::Text("tag".into())]),
        Provenance::User,
    );
    row.metadata.mark_filled();
    let mut rows = Results::default();
    let mut note = row.clone();
    note.metadata.remove(keys::TAGS);
    note.metadata
        .set(keys::COMMENT, Value::Text("text".into()), Provenance::User);
    note.metadata
        .set(keys::SIZE, Value::UInt(50), Provenance::Filesystem);
    rows.project(&mut note, Needs::Stat);
    assert!(note.metadata.value(keys::COMMENT).is_none());
    assert_eq!(size(&note), Some(50));
    assert!(!note.metadata.is_filled());
    rows.project(&mut row, Needs::Providers);
    assert!(row.metadata.value(keys::TAGS).is_some());
    rows.insert(id, path.to_owned(), false);
    assert!(rows.ask(id, 0, Priority::Visible));
    rows.project(&mut row, Needs::Stat);
    assert!(row.metadata.is_filled());
    assert!(row.metadata.value(keys::TAGS).is_some());
}

#[test]
fn a_large_listing_retains_only_the_requested_slice_of_tags() {
    let root = home_tempdir();
    for n in 0..512 {
        std::fs::write(root.path().join(format!("{n}.tagged")), b"x").unwrap();
    }
    let (metadata, reached, release) = held();
    let (search, _) = open_with(root.path(), "tag:Work", metadata);
    reached.recv_timeout(Duration::from_secs(10)).unwrap();
    release.send(()).unwrap();
    let mut listing = Listing::default();
    apply_until(&search, &mut listing, |e| {
        matches!(e, ListingEvent::Complete)
    });
    assert_eq!(listing.len(), 512);
    assert!(
        listing
            .iter()
            .all(|e| e.metadata.value(keys::TAGS).is_none())
    );
    let visible: Vec<_> = listing.iter().skip(100).take(24).map(|e| e.id).collect();
    search.hydrate(&visible, Priority::Visible);
    assert!(
        search
            .shared
            .ctx
            .scheduler
            .wait_idle(Duration::from_secs(10))
    );
    for event in search.rx.try_iter() {
        listing.apply(event);
    }
    assert_eq!(search.shared.results.lock().filled.len(), visible.len());
    for e in listing.iter() {
        assert_eq!(
            e.metadata.value(keys::TAGS).is_some(),
            visible.contains(&e.id)
        );
    }
}

#[test]
fn cold_archive_tag_hit_hydrates_cover_without_discovery() {
    use skwir_core::entry::{Provenance, Value};
    use skwir_plugin_search_pool::{
        SETTING_INNER_PAGE_DISCOVERY, SETTING_MATCHED_COVERS, SearchPoolPlugin,
    };
    struct Tagged;
    impl skwir_core::metadata::MetadataProvider for Tagged {
        fn id(&self) -> &'static str {
            "archive-test"
        }
        fn fill(&self, _: &Path, entries: &mut [Entry]) {
            for entry in entries {
                entry.metadata.set(
                    keys::TAGS,
                    Value::List(vec![Value::Text("Work".into())]),
                    Provenance::User,
                );
            }
        }
    }
    let tmp = home_tempdir();
    let root = tmp.path().join("books");
    let pages = tmp.path().join("pages");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&pages).unwrap();
    std::fs::write(pages.join("01.png"), b"original").unwrap();
    std::fs::write(pages.join("02 [Work].png"), b"selected").unwrap();
    let archive = root.join("Ink's 海.tar");
    assert!(
        skwir_platform::process::command("tar")
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(&pages)
            .arg(".")
            .status()
            .unwrap()
            .success()
    );
    let app = App::new(skwir_core::app::AppConfig::ephemeral(
        tmp.path().join("state"),
    ))
    .unwrap();
    app.plugins.add(Arc::new(SearchPoolPlugin::default()), &app);
    app.settings.set(SETTING_INNER_PAGE_DISCOVERY, false.into());
    let metadata = Arc::new(skwir_core::metadata::MetadataProviders::default());
    metadata.register("archive-test", Arc::new(Tagged));
    let mut previous = None;
    for enabled in [true, false, true] {
        app.settings.set(SETTING_MATCHED_COVERS, enabled.into());
        let (open, _) = open_reading_app(
            &root,
            "#Work",
            metadata.clone(),
            Arc::default(),
            Arc::default(),
            app.weak(),
        );
        let mut listing = Listing::default();
        apply_until(&open, &mut listing, |e| matches!(e, ListingEvent::Complete));
        let id = result_at(&open, &archive);
        open.hydrate(&[id], Priority::Visible);
        apply_until(&open, &mut listing, |e| {
            matches!(e, ListingEvent::Updated(_))
        });
        let row = &listing.get(id).unwrap().metadata;
        let hit =
            skwir_core::fields::Matched::of(row).expect("page in a previously unindexed archive");
        assert_eq!((hit.part, hit.parts), (2, 1));
        if enabled {
            let Some(Value::List(pic)) = row.value(keys::MATCHED_PICTURE) else {
                panic!("missing picture")
            };
            let path = PathBuf::from(pic[0].as_str().unwrap());
            assert_eq!(std::fs::read(&path).unwrap(), b"selected");
            let stamp = (path, pic[3].clone());
            if let Some(old) = previous.replace(stamp.clone()) {
                assert_eq!(old, stamp);
            }
        } else {
            assert!(row.value(keys::MATCHED_PICTURE).is_none());
        }
    }
}
