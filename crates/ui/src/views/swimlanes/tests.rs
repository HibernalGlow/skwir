use super::*;
use skwir_core::FileId;

#[test]
fn a_card_is_found_where_walking_the_columns_finds_it() {
    let id = |ino| EntryId {
        file: FileId::new(1, ino),
        at: ino,
    };
    let col = |at: Option<u64>, name: &str, ids: &[u64], collapsed| DrawnColumn {
        at: at.map(id),
        location: Location::from_path(std::path::Path::new("/data").join(name)),
        ids: Arc::from(ids.iter().copied().map(id).collect::<Vec<_>>()),
        collapsed,
    };
    let drawn = vec![
        col(None, "here", &[1, 2], false),
        col(Some(2), "photos", &[3, 4, 3], false),
        col(Some(5), "empty", &[], false),
        col(Some(6), "again", &[4, 6], false),
    ];
    let walked = |want: EntryId| {
        drawn.iter().enumerate().find_map(|(k, c)| {
            match c.ids.iter().position(|card| *card == want) {
                Some(card) => Some((k, Some(card))),
                None => (c.at == Some(want)).then_some((k, None)),
            }
        })
    };
    let index = index_of_columns(&drawn);
    for ino in 0..8 {
        assert_eq!(
            index.first.get(&id(ino)).copied(),
            walked(id(ino)),
            "entry {ino}"
        );
    }
    assert_eq!(index.first[&id(2)], (0, Some(1)));
    assert_eq!(index.first[&id(3)], (1, Some(0)));
    assert_eq!(index.first[&id(5)], (2, None));
    assert_eq!(index.first[&id(6)], (3, Some(1)));
    let all = |ino| index.all(id(ino)).collect::<Vec<_>>();
    assert_eq!(all(4), [(1, Some(1)), (3, Some(0))]);
    assert_eq!(all(2), [(0, Some(1)), (1, None)]);
    assert_eq!(index.card_in(id(4), 3), Some(0));
    assert_eq!(index.card_in(id(4), 0), None);
    assert_eq!(index.card_in(id(2), 1), None);
}

#[test]
fn toggle_uses_effective_pane_grouping_and_clears_conflicts() {
    assert_eq!(
        folder_toggle(Some(SortKey::Folder), false, None),
        (false, true)
    );
    assert_eq!(folder_toggle(Some(SortKey::Kind), true, None), (true, true));
    assert_eq!(
        folder_toggle(Some(SortKey::Kind), false, Some(false)),
        (false, false)
    );
    assert_eq!(folder_toggle(None, true, None), (false, false));
    assert_eq!(folder_toggle(None, false, None), (true, false));
}

#[test]
fn mode_matrix_selects_expected_layout() {
    // Search defaults to flat full-width results.
    assert_eq!(
        decide_mode(true, true, false, None, false, false),
        ViewMode::FlatResults
    );
    // Search with expand toggle restores classic columns.
    assert_eq!(
        decide_mode(true, true, false, None, false, true),
        ViewMode::ClassicColumns
    );
    // Multi-folder with swimlanes_group_by_folder selects folder swimlanes.
    assert_eq!(
        decide_mode(true, true, false, None, true, false),
        ViewMode::FolderGrouped
    );
    // Explicit pane Folder grouping always wins in multi-folder views.
    assert_eq!(
        decide_mode(true, false, true, Some(SortKey::Folder), false, false),
        ViewMode::FolderGrouped
    );
    // Other pane groupings use generic grouped columns.
    assert_eq!(
        decide_mode(true, true, true, Some(SortKey::Kind), true, false),
        ViewMode::PaneGrouped
    );
    // Single folder stays in classic subfolder columns.
    assert_eq!(
        decide_mode(false, false, false, None, true, false),
        ViewMode::ClassicColumns
    );
}

#[test]
fn column_offsets_mix_expanded_and_collapsed_widths() {
    let offsets = column_offsets(&[240.0, 38.0, 272.0, 38.0]);
    assert_eq!(
        offsets,
        vec![(0.0, 240.0), (240.0, 38.0), (278.0, 272.0), (550.0, 38.0)]
    );
}

#[test]
fn merge_steps_follow_the_current_search_and_the_six_level_limit() {
    assert_eq!(merge_steps(6, 2), (2, 2));
    assert_eq!(merge_steps(1, 10), (1, 6));
    assert_eq!(merge_steps(5, 0), (0, 0));
}

#[test]
fn navigation_reset_releases_collapsed_lanes_and_cached_layout() {
    let mut view = SwimlanesView::default();
    let here = Location::new("swimlanes-group", "test");
    view.collapsed.borrow_mut().insert(here.clone());
    view.col_covers.insert(here.clone(), Rc::default());
    view.scrolls.insert(here, Default::default());
    view.mode = DrawnMode::FlatGrid;
    view.last_max_depth = 3;
    view.reset();
    assert!(view.collapsed.borrow().is_empty());
    assert!(view.col_covers.is_empty());
    assert!(view.scrolls.is_empty());
    assert_eq!(view.mode, DrawnMode::Columns);
    assert_eq!(view.last_max_depth, 0);
}

#[test]
fn inline_search_shows_real_work_even_without_hits() {
    use skwir_core::location::SearchProgress;
    let progress = SearchProgress {
        checked: 84,
        folder: Some("Reports\nDraft".into()),
        elapsed: std::time::Duration::from_secs(68),
    };
    let label = bar::search_label(0, Some(progress)).english();
    assert!(label.contains("0 results"), "{label}");
    assert!(label.contains("84 checked"), "{label}");
    assert!(label.contains("01:08"), "{label}");
    assert!(label.contains("Reports↵Draft"), "{label}");
}

#[test]
fn providers_without_progress_show_only_the_hit_count() {
    assert_eq!(bar::search_label(1, None).english(), "Searching… 1 result");
}
