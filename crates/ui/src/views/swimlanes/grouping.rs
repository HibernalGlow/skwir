//! Grouping logic for the Swimlanes view:
//! - smallest-folder grouping with LCA-based upward merge levels,
//! - parent paths relative to the common ancestor,
//! - generic pane grouping capped at `MAX_GROUP_COLUMNS`.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use skwir_core::{EntryId, Location};

/// Maximum subfolder columns opened in place for classic folder/tag boards.
pub const MAX_COLUMNS: usize = 12;
/// Maximum in-memory swimlane columns when grouping entries (folders or pane groups).
pub const MAX_GROUP_COLUMNS: usize = 64;
/// Maximum upward merge level exposed by settings and UI controls.
pub const MAX_MERGE_LEVEL: u32 = 6;

/// One swimlane column: what it lists, where it leads, and its cards.
#[derive(Clone)]
pub(super) struct Column {
    /// Its entry in the place shown; `None` for the place's own files or grouped lanes.
    pub(super) at: Option<EntryId>,
    pub(super) title: String,
    /// Parent path below a folder name, relative to the common ancestor where possible.
    pub(super) subtitle: Option<String>,
    /// Tooltip text (e.g. full folder path and merged subfolder count).
    pub(super) tooltip: String,
    pub(super) location: Location,
    /// The folder it is, for a folder's column.
    pub(super) path: Option<PathBuf>,
    /// Its tag's color, for a tag's.
    pub(super) color: Option<usize>,
    /// Tags implied by the column's place (left off individual cards).
    pub(super) shown: Arc<[String]>,
    pub(super) ids: Arc<[EntryId]>,
    /// A group's total item count (folded or not); `Some` disables dragging in.
    pub(super) group: Option<usize>,
    /// The pane's groups held by this column (`GroupBy` mode only).
    pub(super) groups: Range<usize>,
}

/// Pure folder-swimlane grouping result (no GPUI dependency).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FolderSwimlane {
    pub(super) path: Option<PathBuf>,
    pub(super) title: String,
    pub(super) subtitle: Option<String>,
    pub(super) tooltip: String,
    pub(super) merged_folders: usize,
    pub(super) ids: Arc<[EntryId]>,
}

/// Longest common ancestor of `paths` computed component-by-component.
pub(super) fn common_ancestor(paths: &[&Path]) -> Option<PathBuf> {
    let first = *paths.first()?;
    let first_compared = skwir_core::os_path::as_compared(first);
    let first_comps: Vec<Component<'_>> = first.components().collect();
    let mut prefix_compared: Vec<Component<'_>> = first_compared.components().collect();
    let mut matched_len = first_comps.len().min(prefix_compared.len());
    prefix_compared.truncate(matched_len);
    for path in &paths[1..] {
        let compared = skwir_core::os_path::as_compared(path);
        let mut matched = 0;
        for (a, b) in prefix_compared.iter().zip(compared.components()) {
            if *a == b {
                matched += 1;
            } else {
                break;
            }
        }
        matched_len = matched;
        prefix_compared.truncate(matched_len);
        if matched_len == 0 {
            return None;
        }
    }
    let mut out = PathBuf::new();
    for comp in &first_comps[..matched_len] {
        out.push(comp.as_os_str());
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn strip_prefix_compared<'a>(path: &'a Path, base: &Path) -> Option<Vec<Component<'a>>> {
    let path_compared = skwir_core::os_path::as_compared(path);
    let base_compared = skwir_core::os_path::as_compared(base);
    let base_len = base_compared.components().count();
    if path_compared.starts_with(base_compared.as_ref()) {
        let comps: Vec<Component<'a>> = path.components().collect();
        if comps.len() >= base_len {
            return Some(comps[base_len..].to_vec());
        }
    }
    None
}

fn relative_components<'a>(path: &'a Path, lca: Option<&Path>) -> Vec<Component<'a>> {
    match lca {
        Some(base) => {
            strip_prefix_compared(path, base).unwrap_or_else(|| path.components().collect())
        }
        // Distinct Windows drives and UNC shares have no common ancestor.
        // Only count the components below each root as mergeable.
        None => path
            .components()
            .skip_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
            .collect(),
    }
}

/// Fold `path` upward by `merge_level` relative to `max_depth` under `lca`.
///
/// Entries directly inside `Parent` (depth 1) and inside `Parent/SubA` (depth 2)
/// merge together into `Parent` when `max_depth == 2` and `merge_level == 1`,
/// while `Other` (depth 1) stays separate. Never ascends above `lca`.
pub(super) fn fold_folder(
    path: &Path,
    lca: Option<&Path>,
    max_depth: usize,
    merge_level: u32,
) -> PathBuf {
    let rel = relative_components(path, lca);
    let effective_merge = (merge_level as usize).min(max_depth);
    let target_depth = max_depth.saturating_sub(effective_merge);
    if rel.len() <= target_depth {
        return path.to_path_buf();
    }
    let mut out = lca.map(Path::to_path_buf).unwrap_or_else(|| {
        path.components()
            .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
            .collect()
    });
    for comp in &rel[..target_depth] {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

/// A folder name can legally contain a line break. Keep it visible within
/// the fixed-height header, including when the title is a vertical rail.
pub(super) fn folder_label(name: &std::ffi::OsStr) -> String {
    crate::views::entry::DrawnName::of(name)
        .replace(['\r', '\n', '\u{0085}', '\u{2028}', '\u{2029}'], "↵")
}

fn leaf_title(path: &Path) -> String {
    path.file_name()
        .map(folder_label)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| skwir_core::os_path::from_home(path).controls_shown())
}

pub(super) fn parent_subtitle(path: &Path, lca: Option<&Path>) -> Option<String> {
    let parent = path.parent()?;
    if let Some(base) = lca
        && let Some(rel) = strip_prefix_compared(parent, base)
    {
        let text = rel
            .into_iter()
            .map(|c| folder_label(c.as_os_str()))
            .collect::<Vec<_>>()
            .join("/");
        if !text.is_empty() {
            return Some(text);
        }
    }
    let text = skwir_core::os_path::from_home(parent)
        .controls_shown()
        .replace(['\r', '\n', '\u{0085}', '\u{2028}', '\u{2029}'], "↵");
    (!text.is_empty()).then_some(text)
}

fn format_more_groups(extra_groups: usize) -> String {
    skwir_core::words!(
        views_swimlanes_more_groups = "{ $count ->
            [one] { $count } more group
           *[other] { $count } more groups
        }",
        count = extra_groups,
        note = "The title of the last swimlane, which holds the groups past those given a column each."
    )
    .say()
}

/// Group entries by their immediate parent folder, optionally merging upward
/// by `merge_level` relative to the deepest matched directory under the LCA.
///
/// Returns `(lanes, max_depth)`. Within each lane, `entries`' input order is preserved.
pub(super) fn build_folder_swimlanes(
    entries: &[(EntryId, Option<PathBuf>)],
    merge_level: u32,
    ascending: bool,
    max_columns: usize,
) -> (Vec<FolderSwimlane>, usize) {
    let unique_folders: Vec<&Path> = {
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut out = Vec::new();
        for (_, folder) in entries {
            if let Some(path) = folder.as_deref()
                && seen.insert(skwir_core::os_path::as_compared(path).into_owned())
            {
                out.push(path);
            }
        }
        out
    };
    let lca = common_ancestor(&unique_folders);
    let max_depth = unique_folders
        .iter()
        .map(|p| relative_components(p, lca.as_deref()).len())
        .max()
        .unwrap_or(0);

    let mut groups: BTreeMap<PathBuf, (PathBuf, Vec<EntryId>, HashSet<PathBuf>)> = BTreeMap::new();
    let mut no_folder: Vec<EntryId> = Vec::new();
    for (id, folder) in entries {
        match folder.as_deref() {
            Some(path) => {
                let target = fold_folder(path, lca.as_deref(), max_depth, merge_level);
                let key = skwir_core::os_path::as_compared(&target).into_owned();
                let bucket = groups
                    .entry(key)
                    .or_insert_with(|| (target, Vec::new(), HashSet::new()));
                bucket.1.push(*id);
                bucket
                    .2
                    .insert(skwir_core::os_path::as_compared(path).into_owned());
            }
            None => no_folder.push(*id),
        }
    }

    let mut ordered: Vec<(PathBuf, Arc<[u8]>, Vec<EntryId>, usize)> = groups
        .into_values()
        .map(|(path, ids, orig)| {
            let key = Arc::from(skwir_core::collate::sort_key(path.as_os_str()));
            (path, key, ids, orig.len())
        })
        .collect();
    ordered.sort_by(|a, b| {
        let ord = a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0));
        if ascending { ord } else { ord.reverse() }
    });

    let mut lanes: Vec<FolderSwimlane> = ordered
        .into_iter()
        .map(|(path, _, ids, merged_folders)| {
            let title = leaf_title(&path);
            let subtitle = parent_subtitle(&path, lca.as_deref());
            let display_path = skwir_core::os_path::from_home(&path).controls_shown();
            let tooltip = if merged_folders > 1 {
                skwir_core::words!(
                    views_swimlanes_folder_merged_tip = "{ $path } ({ $count } folders merged)",
                    path = display_path,
                    count = merged_folders,
                    note = "Tooltip on a merged folder swimlane header: folder path and number of original subfolders merged into it."
                )
                .say()
            } else {
                display_path
            };
            FolderSwimlane {
                path: Some(path),
                title,
                subtitle,
                tooltip,
                merged_folders,
                ids: ids.into(),
            }
        })
        .collect();

    if !no_folder.is_empty() {
        let label = skwir_core::words!(
            views_swimlanes_no_folder = "No folder",
            note = "Swimlane title for items without a disk folder path."
        )
        .say();
        lanes.push(FolderSwimlane {
            path: None,
            tooltip: label.clone(),
            title: label,
            subtitle: None,
            merged_folders: 1,
            ids: no_folder.into(),
        });
    }

    if max_columns > 0 && lanes.len() > max_columns {
        let own = max_columns.saturating_sub(1);
        let tail = lanes.split_off(own);
        let extra_groups = tail.len();
        let merged_folders: usize = tail.iter().map(|lane| lane.merged_folders).sum();
        // The combined lane must follow the pane's order, even when
        // files from several of its folders were interleaved.
        let overflow: HashSet<_> = tail
            .iter()
            .flat_map(|lane| lane.ids.iter().copied())
            .collect();
        let ids: Vec<_> = entries
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| overflow.contains(id))
            .collect();
        let title = format_more_groups(extra_groups);
        lanes.push(FolderSwimlane {
            path: None,
            tooltip: title.clone(),
            title,
            subtitle: None,
            merged_folders,
            ids: ids.into(),
        });
    }

    (lanes, max_depth)
}

pub(super) fn folder_swimlanes_to_columns(lanes: Vec<FolderSwimlane>) -> Vec<Column> {
    lanes
        .into_iter()
        .enumerate()
        .map(|(idx, lane)| {
            let location = match &lane.path {
                Some(path) => Location::from_path(path),
                None => Location::new("swimlanes-folder", format!("overflow-{idx}")),
            };
            Column {
                at: None,
                title: lane.title,
                subtitle: lane.subtitle,
                tooltip: lane.tooltip,
                location,
                path: lane.path,
                color: None,
                shown: Arc::from([]),
                ids: lane.ids,
                group: None,
                groups: 0..0,
            }
        })
        .collect()
}

/// Build columns from a pane's `RowMap` grouping, capping at `max_columns`.
pub(super) fn group_columns_capped(
    rows: &crate::views::groups::RowMap,
    sorted: &[EntryId],
    max_columns: usize,
) -> Vec<Column> {
    let spans = rows.spans();
    let cards = |from: usize, to: usize| -> Arc<[EntryId]> {
        sorted
            .get(from..to)
            .map_or_else(|| Arc::from([]), Arc::from)
    };
    let column = |title: String, location, ids, count, groups| Column {
        at: None,
        location,
        tooltip: title.clone(),
        title,
        subtitle: None,
        path: None,
        color: None,
        shown: Arc::from([]),
        ids,
        group: Some(count),
        groups,
    };
    let own = if spans.len() > max_columns {
        max_columns.saturating_sub(1)
    } else {
        spans.len()
    };
    let mut columns: Vec<Column> = spans[..own]
        .iter()
        .enumerate()
        .map(|(n, span)| {
            let title = crate::views::groups::label(span).to_string();
            column(
                title.clone(),
                Location::new("swimlanes-group", title),
                cards(span.start, span.start + span.len),
                span.count,
                n..n + 1,
            )
        })
        .collect();
    if let (Some(first), Some(last)) = (spans.get(own), spans.last()) {
        columns.push(column(
            format_more_groups(spans.len() - own),
            Location::new("swimlanes-groups", "more"),
            cards(first.start, last.start + last.len),
            spans[own..].iter().map(|span| span.count).sum(),
            own..spans.len(),
        ));
    }
    columns
}

#[cfg(test)]
mod tests {
    use super::*;
    use skwir_core::FileId;

    fn id(ino: u64) -> EntryId {
        EntryId {
            file: FileId::new(1, ino),
            at: ino,
        }
    }

    #[test]
    fn common_ancestor_and_fold_folder_handle_mixed_depths() {
        let p_parent = Path::new("/lib/Parent");
        let p_sub_a = Path::new("/lib/Parent/SubA");
        let p_sub_b = Path::new("/lib/Parent/SubB");
        let p_other = Path::new("/lib/Other");
        let lca = common_ancestor(&[p_parent, p_sub_a, p_sub_b, p_other]).unwrap();
        assert_eq!(lca, Path::new("/lib"));

        assert_eq!(fold_folder(p_sub_a, Some(&lca), 2, 0), p_sub_a);
        assert_eq!(fold_folder(p_parent, Some(&lca), 2, 1), p_parent);
        assert_eq!(fold_folder(p_sub_a, Some(&lca), 2, 1), p_parent);
        assert_eq!(fold_folder(p_sub_b, Some(&lca), 2, 1), p_parent);
        assert_eq!(fold_folder(p_other, Some(&lca), 2, 1), p_other);
        // Merge level beyond max_depth never crosses LCA.
        assert_eq!(fold_folder(p_sub_a, Some(&lca), 2, 6), lca);
        assert_eq!(common_ancestor(&[]), None);
    }

    #[test]
    fn build_folder_swimlanes_merges_and_disambiguates_duplicate_leaves() {
        let entries = vec![
            (id(1), Some(PathBuf::from("/lib/Parent"))),
            (id(2), Some(PathBuf::from("/lib/Parent/SubA"))),
            (id(3), Some(PathBuf::from("/lib/Parent/SubB"))),
            (id(4), Some(PathBuf::from("/lib/Other"))),
            (id(5), None),
        ];
        let (lanes, max_depth) = build_folder_swimlanes(&entries, 0, true, 64);
        assert_eq!(max_depth, 2);
        assert_eq!(lanes.len(), 5);
        assert_eq!(lanes.last().unwrap().path, None);
        assert_eq!(lanes.last().unwrap().subtitle, None);
        let sub = lanes.iter().find(|lane| lane.title == "SubA").unwrap();
        assert_eq!(sub.subtitle.as_deref(), Some("Parent"));

        let (merged, _) = build_folder_swimlanes(&entries, 1, true, 64);
        assert_eq!(merged.len(), 3);
        let parent_lane = merged
            .iter()
            .find(|l| l.path.as_deref() == Some(Path::new("/lib/Parent")))
            .unwrap();
        assert_eq!(parent_lane.merged_folders, 3);
        assert_eq!(
            parent_lane.subtitle,
            parent_subtitle(Path::new("/lib/Parent"), None)
        );
        assert!(parent_lane.subtitle.is_some());
        assert_eq!(&*parent_lane.ids, &[id(1), id(2), id(3)]);
        let other_lane = merged
            .iter()
            .find(|l| l.path.as_deref() == Some(Path::new("/lib/Other")))
            .unwrap();
        assert_eq!(other_lane.merged_folders, 1);
        assert_eq!(&*other_lane.ids, &[id(4)]);

        let dup_entries = vec![
            (id(10), Some(PathBuf::from("/root/AuthorA/Set01"))),
            (id(11), Some(PathBuf::from("/root/AuthorB/Set01"))),
        ];
        let (dup_lanes, _) = build_folder_swimlanes(&dup_entries, 0, true, 64);
        assert_eq!(dup_lanes.len(), 2);
        assert_eq!(dup_lanes[0].title, "Set01");
        assert_eq!(dup_lanes[0].subtitle.as_deref(), Some("AuthorA"));
        assert_eq!(dup_lanes[1].title, "Set01");
        assert_eq!(dup_lanes[1].subtitle.as_deref(), Some("AuthorB"));
    }

    #[test]
    fn build_folder_swimlanes_caps_at_max_columns() {
        let entries: Vec<_> = (0..10)
            .map(|n| (id(n), Some(PathBuf::from(format!("/root/f{n}")))))
            .collect();
        let (lanes, _) = build_folder_swimlanes(&entries, 0, true, 4);
        assert_eq!(lanes.len(), 4);
        assert_eq!(lanes[3].title, "7 more groups");
        assert_eq!(lanes[3].ids.len(), 7);
        assert_eq!(lanes[3].merged_folders, 7);
    }

    #[test]
    fn past_the_columns_drawn_the_last_holds_every_group_left() {
        use skwir_core::grouping::Span;
        let span = |start, len, count| Span {
            start,
            len,
            count,
            group: None,
        };
        let mut spans = vec![span(0, 1, 1), span(1, 0, 2)];
        spans.extend((1..19).map(|n| span(n, 1, 1)));
        let sorted: Vec<EntryId> = (0..19).map(id).collect();
        let rows = crate::views::groups::RowMap::new(Arc::from(spans), sorted.len());
        assert!(rows.grouped());
        let columns = group_columns_capped(&rows, &sorted, MAX_COLUMNS);
        assert_eq!(columns.len(), MAX_COLUMNS);
        assert_eq!(columns[1].ids.len(), 0, "folded");
        assert_eq!(columns[1].group, Some(2), "its count said");
        let last = &columns[MAX_COLUMNS - 1];
        assert_eq!(last.title, "9 more groups");
        assert_eq!(last.groups, MAX_COLUMNS - 1..20);
        assert_eq!(&*last.ids, &sorted[10..]);
        let cards: usize = columns.iter().map(|c| c.ids.len()).sum();
        assert_eq!(cards, sorted.len(), "every card in a column");

        let few = crate::views::groups::RowMap::new(
            Arc::from((0..MAX_COLUMNS).map(|n| span(n, 1, 1)).collect::<Vec<_>>()),
            MAX_COLUMNS,
        );
        let columns = group_columns_capped(&few, &sorted[..MAX_COLUMNS], MAX_COLUMNS);
        assert_eq!(columns.len(), MAX_COLUMNS);
        assert!(columns.iter().all(|c| c.groups.len() == 1));
    }

    #[test]
    fn overflow_preserves_interleaved_selection_order_and_natural_folder_order() {
        let entries: Vec<_> = ["f10", "f2", "f1", "f2", "f10"]
            .into_iter()
            .enumerate()
            .map(|(n, folder)| (id(n as u64), Some(Path::new("/root").join(folder))))
            .collect();
        let (lanes, _) = build_folder_swimlanes(&entries, 0, true, 2);
        assert_eq!(lanes[0].title, "f1");
        assert_eq!(&*lanes[1].ids, &[id(0), id(1), id(3), id(4)]);
        let (lanes, _) = build_folder_swimlanes(&entries, 0, false, 64);
        assert_eq!(
            lanes
                .iter()
                .map(|lane| lane.title.as_str())
                .collect::<Vec<_>>(),
            ["f10", "f2", "f1"]
        );
    }

    #[test]
    fn unrelated_folders_never_fold_to_an_empty_path_and_titles_show_controls() {
        let path = Path::new("alpha/child");
        assert!(!fold_folder(path, None, 2, 6).as_os_str().is_empty());
        assert_eq!(leaf_title(Path::new("/root/a\nb")), "a↵b");
        assert_eq!(folder_label("a\r\u{202e}b".as_ref()), "a↵⟨RLO⟩b");
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_paths_fold_case_insensitively_and_separate_drives() {
        assert_eq!(
            fold_folder(Path::new(r"D:\a\two"), None, 2, 6),
            Path::new(r"D:\")
        );
        let p_parent = Path::new(r"C:\Lib\Parent");
        let p_sub = Path::new(r"C:\lib\parent\SubA");
        let p_other = Path::new(r"c:\LIB\Other");
        let lca = common_ancestor(&[p_parent, p_sub, p_other]).unwrap();
        assert_eq!(lca, Path::new(r"C:\Lib"));
        assert_eq!(
            fold_folder(p_sub, Some(&lca), 2, 1),
            Path::new(r"C:\Lib\parent")
        );

        let entries = vec![
            (id(1), Some(PathBuf::from(r"C:\Lib\Parent"))),
            (id(2), Some(PathBuf::from(r"C:\lib\parent\SubA"))),
            (id(3), Some(PathBuf::from(r"c:\LIB\Other"))),
        ];
        let (merged, max_depth) = build_folder_swimlanes(&entries, 1, true, 64);
        assert_eq!(max_depth, 2);
        assert_eq!(merged.len(), 2);
        let parent_lane = merged
            .iter()
            .find(|l| l.path.as_deref() == Some(Path::new(r"C:\Lib\Parent")))
            .unwrap();
        assert_eq!(parent_lane.merged_folders, 2);
        assert_eq!(&*parent_lane.ids, &[id(1), id(2)]);

        assert_eq!(
            common_ancestor(&[Path::new(r"C:\a\one"), Path::new(r"D:\a\two")]),
            None
        );
    }
}
