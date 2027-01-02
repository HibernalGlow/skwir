//! Fold edits carry the selected rule, never a stale copy of the whole preset.
use super::{App, Invocation, MenuItem, PaneId, words};
use skwir_core::registry::Submenu;
use skwir_core::words::Name;
/// Portable grouping and fold configuration saved with a search or preset.
#[derive(
    Debug, Clone, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema, PartialEq, Eq,
)]
pub struct SavedFolds {
    /// Grouping criterion to restore (e.g. `folder`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<skwir_core::location::SortKey>,
    /// Parent-directory super-groups ("buckets"): relative to the search root
    /// with `/` separators when portable, or normalized absolute paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folder_buckets: Vec<String>,
    /// Folded parent-directory super-groups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folded_buckets: Vec<String>,
    /// Folded individual folder groups.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folded_folders: Vec<String>,
    /// Folded non-folder group labels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folded_labels: Vec<String>,
}

impl SavedFolds {
    pub fn is_empty(&self) -> bool {
        self.group_by.is_none()
            && self.folder_buckets.is_empty()
            && self.folded_buckets.is_empty()
            && self.folded_folders.is_empty()
            && self.folded_labels.is_empty()
    }
}

/// Encode `path` for portable storage in a saved preset: relative with `/`
/// separators when under `root`, otherwise normalized path string.
fn encode_fold_path(path: &std::path::Path, root: Option<&std::path::Path>) -> String {
    if let Some(r) = root {
        let f = skwir_core::os_path::as_compared(path);
        let r_cmp = skwir_core::os_path::as_compared(r);
        if f.starts_with(r_cmp.as_ref()) {
            let depth = r_cmp.components().count();
            let parts: Vec<String> = path
                .components()
                .skip(depth)
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            if !parts.is_empty() {
                return parts.join("/");
            }
        }
    }
    path.to_string_lossy().into_owned()
}

/// Decode a stored fold path against `root` (relative paths resolve under
/// `root`; absolute paths stay as-is).
fn decode_fold_path(raw: &str, root: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        return Some(p.components().collect());
    }
    let r = root?;
    let mut out = r.to_path_buf();
    for seg in raw
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
    {
        out.push(seg);
    }
    Some(out.components().collect())
}

pub fn capture_folds(app: &App, pane: PaneId, root: Option<&std::path::Path>) -> SavedFolds {
    let snapshot = {
        let ws = app.workspace.read();
        ws.pane(pane)
            .map(skwir_core::workspace::Pane::fold_snapshot)
            .unwrap_or_default()
    };
    let has_any = !snapshot.folder_buckets.is_empty()
        || !snapshot.folded_buckets.is_empty()
        || !snapshot.folded_folders.is_empty()
        || !snapshot.folded_labels.is_empty();
    if !has_any {
        return SavedFolds::default();
    }
    SavedFolds {
        group_by: snapshot.group_by,
        folder_buckets: snapshot
            .folder_buckets
            .iter()
            .map(|p| encode_fold_path(p, root))
            .collect(),
        folded_buckets: snapshot
            .folded_buckets
            .iter()
            .map(|p| encode_fold_path(p, root))
            .collect(),
        folded_folders: snapshot
            .folded_folders
            .iter()
            .map(|p| encode_fold_path(p, root))
            .collect(),
        folded_labels: snapshot.folded_labels,
    }
}

pub fn apply_saved_folds(
    app: &App,
    pane: PaneId,
    folds: &SavedFolds,
    root: Option<&std::path::Path>,
) {
    if folds.is_empty() {
        return;
    }
    let snapshot = skwir_core::workspace::FoldSnapshot {
        group_by: folds.group_by,
        folder_buckets: folds
            .folder_buckets
            .iter()
            .filter_map(|s| decode_fold_path(s, root))
            .collect(),
        folded_buckets: folds
            .folded_buckets
            .iter()
            .filter_map(|s| decode_fold_path(s, root))
            .collect(),
        folded_folders: folds
            .folded_folders
            .iter()
            .filter_map(|s| decode_fold_path(s, root))
            .collect(),
        folded_labels: folds.folded_labels.clone(),
    };
    app.apply_fold_snapshot(pane, &snapshot);
}

use skwir_core::os_path::as_compared;
use std::path::Path;

#[derive(
    Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FoldEdit {
    #[default]
    Replace,
    Append,
    RemoveBucket(String),
    RemoveFolder(String),
    RemoveLabel(String),
    Clear,
}

fn union_paths(dest: &mut Vec<String>, incoming: &[String]) {
    let mut seen = skwir_core::hashing::Set::default();
    dest.extend(incoming.iter().cloned());
    dest.retain(|path| seen.insert(as_compared(Path::new(path)).into_owned()));
}

impl FoldEdit {
    pub fn apply(
        &self,
        current: &SavedFolds,
        incoming: &SavedFolds,
    ) -> Result<SavedFolds, skwir_core::words::Words> {
        let mut next = current.clone();
        match self {
            Self::Replace => return Ok(incoming.clone()),
            Self::Clear => return Ok(SavedFolds::default()),
            Self::Append => {
                if let (Some(old), Some(new)) = (current.group_by, incoming.group_by)
                    && old != new
                {
                    return Err(words!(
                        query_fold_incompatible = "The grouping differs. Clear the saved groups before changing the grouping."
                    ));
                }
                next.group_by = current.group_by.or(incoming.group_by);
                union_paths(&mut next.folder_buckets, &incoming.folder_buckets);
                union_paths(&mut next.folded_buckets, &incoming.folded_buckets);
                union_paths(&mut next.folded_folders, &incoming.folded_folders);
                let mut labels = skwir_core::hashing::Set::default();
                next.folded_labels
                    .extend(incoming.folded_labels.iter().cloned());
                next.folded_labels.retain(|v| labels.insert(v.clone()));
            }
            Self::RemoveBucket(path) => {
                next.folded_buckets.retain(|v| v != path);
                next.folder_buckets.retain(|v| v != path);
            }
            Self::RemoveFolder(path) => next.folded_folders.retain(|v| v != path),
            Self::RemoveLabel(label) => next.folded_labels.retain(|v| v != label),
        }
        if next.folder_buckets.is_empty()
            && next.folded_buckets.is_empty()
            && next.folded_folders.is_empty()
            && next.folded_labels.is_empty()
        {
            next.group_by = None;
        }
        Ok(next)
    }
}

pub fn menu(folds: &SavedFolds, items: &mut Vec<MenuItem>, command: Invocation) {
    if folds.is_empty() {
        return;
    }
    let submenu = Submenu::new(
        "query.edit_folds",
        words!(query_edit_folds = "Edit folded groups"),
    );
    let mut add = |title, change: FoldEdit| {
        items.push(
            MenuItem::new(
                "place",
                title,
                "filter",
                216,
                command.clone().with("change", change),
            )
            .submenu(submenu.clone()),
        );
    };
    let mut seen = skwir_core::hashing::Set::default();
    for path in folds.folder_buckets.iter().chain(&folds.folded_buckets) {
        if seen.insert(path) {
            add(
                words!(
                    query_remove_bucket = "Remove parent group { $name }",
                    name = Name(path.clone())
                ),
                FoldEdit::RemoveBucket(path.clone()),
            );
        }
    }
    for path in &folds.folded_folders {
        add(
            words!(
                query_remove_folder_fold = "Remove folder fold { $name }",
                name = Name(path.clone())
            ),
            FoldEdit::RemoveFolder(path.clone()),
        );
    }
    for label in &folds.folded_labels {
        add(
            words!(
                query_remove_label_fold = "Remove group fold { $name }",
                name = Name(label.clone())
            ),
            FoldEdit::RemoveLabel(label.clone()),
        );
    }
    add(
        words!(query_clear_folds = "Clear all saved groups"),
        FoldEdit::Clear,
    );
}
