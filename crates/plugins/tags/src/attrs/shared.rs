//! Per-provider dictionary. Rows own their strings, so eviction can never
//! invalidate a field. The dictionary dies when the plugin is disabled.
use std::collections::VecDeque;
use std::hash::BuildHasher;
use std::sync::Arc;

use parking_lot::Mutex;
use skwir_core::hashing::{Set, State};

const SHARDS: usize = 32;
const BUDGET: usize = 8 << 20;
const OVERHEAD: usize = 128;

#[derive(Default)]
pub(crate) struct Names {
    hash: State,
    shards: [Mutex<Dictionary>; SHARDS],
}

#[derive(Default)]
struct Dictionary {
    names: Set<Arc<str>>,
    order: VecDeque<Arc<str>>,
    bytes: usize,
}

impl Names {
    pub(super) fn get(&self, name: &str) -> Arc<str> {
        self.at(self.hash.hash_one(name), name)
    }

    fn at(&self, key: u64, name: &str) -> Arc<str> {
        // Include room for the Arc header, set slot and insertion queue.
        let bytes = name.len().saturating_add(OVERHEAD);
        if bytes > BUDGET / SHARDS {
            return Arc::from(name);
        }
        let mut shard = self.shards[key as usize % SHARDS].lock();
        // Hash collisions only select a shard; the set compares the
        // entire name. Hits never grow or compact the eviction queue.
        if let Some(text) = shard.names.get(name) {
            return Arc::clone(text);
        }
        while shard.bytes + bytes > BUDGET / SHARDS {
            let Some(old) = shard.order.pop_front() else {
                break;
            };
            shard.names.remove(&old);
            shard.bytes -= old.len() + OVERHEAD;
        }
        let text: Arc<str> = Arc::from(name);
        shard.names.insert(Arc::clone(&text));
        shard.order.push_back(Arc::clone(&text));
        shard.bytes += bytes;
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collisions_and_eviction_never_change_a_row() {
        let pool = Names::default();
        let kept = pool.at(7, "Case");
        assert!(Arc::ptr_eq(&kept, &pool.at(7, "Case")));
        assert_eq!(&*pool.at(7, "case"), "case");
        for n in 0..100_000 {
            pool.get(&format!("category/{n}"));
        }
        assert_eq!(&*kept, "Case");
        assert!(pool.shards.iter().map(|s| s.lock().bytes).sum::<usize>() <= BUDGET);
    }
}

#[cfg(test)]
mod rows {
    use super::*;
    use crate::attrs::{fill_entry, tags_of};
    use skwir_core::entry::{Metadata, Provenance, Value, keys};
    use skwir_core::notes::{Notes, Tag};

    fn list(value: &Value) -> &[Value] {
        let Value::List(items) = value else {
            panic!("list expected")
        };
        items
    }

    fn text(value: &Value) -> &Arc<str> {
        let Value::Text(name) = value else {
            panic!("name expected")
        };
        name
    }

    #[test]
    fn mixed_tags_preserve_order_scores_colors_and_share_names() {
        fn field<'a>(meta: &'a Metadata, key: &str) -> &'a [Value] {
            list(meta.value(key).unwrap())
        }
        let pool = Names::default();
        let notes = Notes {
            tags: vec![
                Tag::named("x"),
                Tag {
                    name: "X".into(),
                    color: Some("#102030".into()),
                    ai: true,
                    score: Some(8750),
                },
                Tag::named("y"),
            ],
            ..Default::default()
        };
        let mut row = Metadata::default();
        let mut other = Metadata::default();
        fill_entry(&mut row, &notes, &pool);
        fill_entry(&mut other, &notes, &pool);
        assert_eq!(tags_of(&row).unwrap(), ["x", "X", "y"]);
        assert_eq!(field(&row, keys::MANUAL_TAGS)[1].as_str(), Some("y"));
        let name = text(&field(&row, keys::TAGS)[1]);
        let score = list(&field(&row, keys::AI_TAG_SCORES)[0]);
        let color = list(&field(&row, keys::TAG_COLORS)[0]);
        assert_eq!(score[1], Value::Float(0.875));
        assert_eq!(color[1].as_str(), Some("#102030"));
        for value in [
            &field(&row, keys::AI_TAGS)[0],
            &score[0],
            &color[0],
            &list(other.value(keys::TAGS).unwrap())[1],
        ] {
            assert!(Arc::ptr_eq(name, text(value)));
        }
        assert_eq!(
            row.get(keys::TAG_COLORS).unwrap().provenance,
            Provenance::User
        );
        assert_eq!(
            row.get(keys::AI_TAG_SCORES).unwrap().provenance,
            Provenance::Filesystem
        );
    }

    /// Run separately under /usr/bin/time -l, with and without SKWIR_TAG_BASELINE.
    #[test]
    #[ignore = "retains ten thousand dense rows to compare peak memory"]
    fn dense_rows() {
        let baseline = std::env::var_os("SKWIR_TAG_BASELINE").is_some();
        let pool = Names::default();
        let mut rows = Vec::with_capacity(10_000);
        for row in 0..10_000 {
            let notes = Notes {
                tags: (0..115)
                    .map(|n| {
                        let id = (row * 115 + n) % 20_000;
                        Tag::named(format!("synthetic_tag_{id:08}"))
                    })
                    .collect(),
                ..Default::default()
            };
            let mut meta = Metadata::default();
            if baseline {
                // Recreate the previous manual-tag path, including its
                // temporary owned name vectors, before projecting to Value.
                let field = |names: &[String]| {
                    Value::List(
                        names
                            .iter()
                            .map(|s| Value::Text(Arc::from(s.as_str())))
                            .collect(),
                    )
                };
                meta.set(keys::TAGS, field(&notes.tag_names()), Provenance::User);
                let manual: Vec<_> = notes
                    .tags
                    .iter()
                    .filter(|t| !t.ai)
                    .map(|t| t.name.clone())
                    .collect();
                meta.set(keys::MANUAL_TAGS, field(&manual), Provenance::User);
            } else {
                fill_entry(&mut meta, &notes, &pool);
            }
            rows.push(meta);
        }
        let count = pool
            .shards
            .iter()
            .map(|shard| shard.lock().names.len())
            .sum::<usize>();
        assert_eq!(count, if baseline { 0 } else { 20_000 });
        eprintln!(
            "baseline={baseline} rows={} dictionary={count}",
            std::hint::black_box(&rows).len()
        );
    }
}
