//! Keep query predicates independent of row residency. A worker evaluates
//! the complete entry before this projection. Visible rows use the existing
//! hydrate/Updated path, including its newest-read and cancellation checks.
use super::*;
use skwir_core::entry::{Metadata, keys};
use skwir_core::location::Needs;

fn deferred(key: &str) -> bool {
    matches!(
        key,
        keys::TAGS
            | keys::MANUAL_TAGS
            | keys::AI_TAGS
            | keys::AI_TAG_SCORES
            | keys::TAG_COLORS
            | keys::COMMENT
            | keys::ORIGIN
            | keys::REFERRER
            | keys::NOTES_KEPT
            | keys::NOTES_DIFFER
    )
}

impl Results {
    pub(super) fn project(&self, entry: &mut Entry, order: Needs) {
        if order == Needs::Providers
            || !entry.metadata.is_filled()
            || entry.metadata.is_unread()
            || entry.metadata.value(keys::FILES).is_some()
            || self.filled.contains(&entry.id)
            || self.asked.contains_key(&entry.id)
            || !entry.metadata.iter().any(|(key, _)| deferred(key))
        {
            return;
        }
        // Preserve the stat, companions, search annotations and provenance.
        // Rebuilding also leaves is_filled false, so absence is unknown,
        // never a claim that a matching file has no tags.
        let mut light = Metadata::default();
        for (key, field) in entry.metadata.iter() {
            if !deferred(key) {
                light.set(key, field.value.clone(), field.provenance.clone());
            }
        }
        entry.metadata = light;
    }
}

/// Protected by the same locks as the current walk, including when a
/// relative date rolls over or a hidden pane receives an explicit refresh.
#[derive(Default, PartialEq)]
pub(super) enum Host {
    #[default]
    Visible,
    Hidden,
    Interrupted,
    Closed,
}

impl Host {
    pub(super) fn defer(&mut self) -> bool {
        if *self == Self::Hidden {
            *self = Self::Interrupted;
        }
        *self != Self::Visible
    }
}

impl QueryLocation {
    pub(super) fn visibility(&self, visible: bool) {
        let shared = &self.shared;
        let mut walk = shared.walk.lock();
        let mut rows = shared.results.lock();
        if rows.host == Host::Closed || shared.lifetime.is_cancelled() {
            return;
        }
        if !visible {
            if rows.host == Host::Visible {
                rows.host = if rows.walking {
                    walk.cancel();
                    Host::Interrupted
                } else {
                    Host::Hidden
                };
            }
            return;
        }
        if std::mem::take(&mut rows.host) != Host::Interrupted {
            return;
        }
        let Ok(query) = lang::parse(&self.location.rest) else {
            return;
        };
        // A ranked search owns a partial ranking: its normal refresh resets
        // that ranking. Directory walks keep the old rows until the new
        // walk proves which files are gone.
        walk.cancel();
        *walk = shared.lifetime.child();
        if query.ranking().is_some() {
            let old = rows.clear();
            if !old.is_empty() {
                shared.tx.send(ListingEvent::Removed(old));
            }
        } else {
            rows.again = Some(Default::default());
            rows.moving.clear();
            rows.rereading.clear();
            for asked in rows.asked.values_mut() {
                asked.reading = false;
            }
        }
        rows.walking = true;
        drop(rows);
        drop(walk);
        Shared::start(shared, &self.location, query, false);
    }
}
