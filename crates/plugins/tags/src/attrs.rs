//! The provider that fills a listing's notes fields: every store read,
//! for a batch of one folder's files, their notes merged (ADR-027). A
//! file's attribute names are listed once for every store that keeps
//! notes in attributes: most files have none, so a listing costs one call
//! per entry whatever the number of stores and keys.

use std::path::Path;
use std::sync::Arc;

use skwir_core::entry::{Entry, Metadata, Provenance, Value, keys};
use skwir_core::metadata::MetadataProvider;
use skwir_core::notes::{NoteStores, Notes};

use crate::vocabulary::Vocabulary;

pub(super) mod shared;

/// Tags recorded in an entry's metadata, if the provider filled them.
pub fn tags_of(metadata: &Metadata) -> Option<Vec<String>> {
    match metadata.value(keys::TAGS)? {
        Value::List(items) => Some(
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
        ),
        _ => None,
    }
}

/// The tags recorded in an entry's metadata, none where it has none, as
/// they stand there.
pub fn each_tag(metadata: &Metadata) -> impl Iterator<Item = &str> {
    let items = match metadata.value(keys::TAGS) {
        Some(Value::List(items)) => &items[..],
        _ => &[],
    };
    items.iter().filter_map(Value::as_str)
}

/// Set an entry's notes fields from `notes`.
fn fill_entry(metadata: &mut Metadata, notes: &Notes, names: &shared::Names) {
    let text = |t: &str| Value::Text(Arc::from(t));
    if !notes.tags.is_empty() {
        let (mut manual_count, mut scored, mut colored) = (0, 0, 0);
        for tag in &notes.tags {
            manual_count += usize::from(!tag.ai);
            scored += usize::from(tag.ai && tag.score.is_some());
            colored += usize::from(tag.color.is_some());
        }
        let mut all = Vec::with_capacity(notes.tags.len());
        let mut manual = Vec::with_capacity(manual_count);
        let mut ai = Vec::with_capacity(notes.tags.len() - manual_count);
        let mut scores = Vec::with_capacity(scored);
        let mut colors = Vec::with_capacity(colored);
        for tag in &notes.tags {
            let name = Value::Text(names.get(&tag.name));
            if tag.ai {
                ai.push(name.clone());
                if let Some(score) = tag.score {
                    scores.push(Value::List(vec![
                        name.clone(),
                        Value::Float(f64::from(score) / 10000.0),
                    ]));
                }
            } else {
                manual.push(name.clone());
            }
            if let Some(color) = &tag.color {
                colors.push(Value::List(vec![
                    name.clone(),
                    Value::Text(names.get(color)),
                ]));
            }
            all.push(name);
        }
        for (key, values, source) in [
            (keys::TAGS, all, Provenance::User),
            (keys::MANUAL_TAGS, manual, Provenance::User),
            (keys::AI_TAGS, ai, Provenance::Filesystem),
            (keys::AI_TAG_SCORES, scores, Provenance::Filesystem),
            (keys::TAG_COLORS, colors, Provenance::User),
        ] {
            if !values.is_empty() {
                metadata.set(key, Value::List(values), source);
            }
        }
    }
    if let Some(aesthetic) = notes.aesthetic {
        metadata.set(
            keys::AESTHETIC,
            Value::Float(f64::from(aesthetic) / 10.0),
            Provenance::Filesystem,
        );
    }
    if let Some(rating) = notes.rating {
        metadata.set(keys::RATING, Value::UInt(rating), Provenance::User);
    }
    if let Some(comment) = &notes.comment {
        metadata.set(keys::COMMENT, text(comment), Provenance::User);
    }
    if let Some(origin) = &notes.origin {
        metadata.set(keys::ORIGIN, text(origin), Provenance::Filesystem);
    }
    if let Some(referrer) = &notes.referrer {
        metadata.set(keys::REFERRER, text(referrer), Provenance::Filesystem);
    }
}

/// Fills the tags, rating, comment, origin and referrer fields from the
/// notes stores, and tells the vocabulary the tags it saw (with the colors
/// files give them) and the index which files have tags (and which no
/// longer have).
pub struct AttributesProvider {
    pub(super) names: shared::Names,
    pub stores: Arc<NoteStores>,
    pub vocabulary: Arc<Vocabulary>,
    pub index: Option<Arc<crate::index::TagIndex>>,
    /// What the files' menu holds of files apart from their listing.
    pub unread: crate::ready::Unread,
}

impl MetadataProvider for AttributesProvider {
    fn id(&self) -> &'static str {
        crate::ID
    }
    fn fill(&self, dir: &Path, entries: &mut [Entry]) {
        self.fill_with(dir, None, entries);
    }
    fn fill_listed(
        &self,
        dir: &Path,
        listed: &skwir_core::metadata::Listed<'_>,
        entries: &mut [Entry],
    ) {
        self.fill_with(dir, Some(listed), entries);
    }
}

impl AttributesProvider {
    fn fill_with(
        &self,
        dir: &Path,
        listed: Option<&skwir_core::metadata::Listed<'_>>,
        entries: &mut [Entry],
    ) {
        let began = self.unread.now();
        let policy = self.stores.policy();
        let files: Vec<skwir_core::notes::Named<'_>> = entries
            .iter()
            .map(|e| (e.name.as_os_str(), Some(e.id), e.is_dir()))
            .collect();
        let read = self.stores.read(dir, &files, &policy, listed);
        // Names from a volume with its own ephemeral index must not linger
        // in the provider dictionary once that volume goes away.
        let apart = self.index.as_ref().is_some_and(|index| index.is_apart(dir));
        let local = apart.then(Box::<shared::Names>::default);
        let names = local.as_deref().unwrap_or(&self.names);
        let mut seen: Vec<String> = Vec::new();
        let mut given: Vec<(String, String)> = Vec::new();
        let mut learned: Vec<(std::path::PathBuf, Vec<String>)> = Vec::new();
        for (e, read) in entries.iter_mut().zip(read) {
            let notes = read.notes;
            let tags = notes.tag_names();
            learned.push((dir.join(&e.name), tags.clone()));
            if notes.is_empty() {
                continue;
            }
            fill_entry(&mut e.metadata, &notes, names);
            // The stores by id: Properties says their titles where it
            // shows them (`NoteStores::titles`).
            let ids = |ids: &[&str]| {
                Value::List(ids.iter().map(|id| Value::Text(names.get(id))).collect())
            };
            let kept: Vec<&str> = read.each.iter().map(|(id, _)| *id).collect();
            e.metadata
                .set(keys::NOTES_KEPT, ids(&kept), Provenance::Filesystem);
            if !read.differ.is_empty() {
                e.metadata.set(
                    keys::NOTES_DIFFER,
                    ids(&read.differ),
                    Provenance::Filesystem,
                );
            }
            for tag in notes.tags {
                if let Some(color) = tag.color {
                    given.push((tag.name.clone(), color));
                }
                seen.push(tag.name);
            }
        }
        if !seen.is_empty() {
            if apart {
                self.vocabulary.met_apart(&seen, false);
            } else {
                self.vocabulary.saw(&seen);
            }
        }
        if !given.is_empty() {
            let given: Vec<(String, &str)> = given
                .iter_mut()
                .map(|(t, c)| (std::mem::take(t), c.as_str()))
                .collect();
            self.vocabulary.given(&given);
        }
        self.unread.learned(
            began,
            &entries
                .iter()
                .zip(&learned)
                .map(|(e, (_, tags))| (e.id, tags.as_slice())),
        );
        if let Some(index) = &self.index {
            index.learn(learned);
        }
    }
}
