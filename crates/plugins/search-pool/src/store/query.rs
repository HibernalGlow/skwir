//! Bounded per-archive match lists. Replacing members invalidates both positive
//! and negative results in the same transaction. Discovery reads only summaries.
use super::*;
type Pages = Vec<(u64, String, u32)>;

impl PoolStore {
    fn matching_pages(
        &self,
        path: &Path,
        include: &[String],
        exclude: &[String],
        summary: bool,
    ) -> anyhow::Result<(Vec<ArchiveHit>, u32)> {
        let key = serde_json::to_string(&(include, exclude))?;
        let archive = path_to_str(path);
        let conn = self.conn.lock();
        let cached = conn
            .query_row(
                "SELECT CASE WHEN ?3 THEN first_page ELSE pages END, total
             FROM pool_query_matches WHERE archive_path=?1 AND filter=?2",
                params![archive, key, summary],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)),
            )
            .optional()?;
        let (pages, total) = if let Some((json, total)) = cached {
            (serde_json::from_str::<Pages>(&json)?, total)
        } else {
            let mut stmt = conn.prepare(
                "SELECT member_index, member_path, page_num, tags_json FROM pool_archive_members
                WHERE archive_path=?1 ORDER BY page_num",
            )?;
            let mut rows = stmt.query([&archive])?;
            let mut pages = Pages::new();
            while let Some(row) = rows.next()? {
                let tags: Vec<String> = serde_json::from_str(&row.get::<_, String>(3)?)?;
                if crate::query_hits::matches_tags(&tags, include, exclude) {
                    pages.push((
                        u64::try_from(row.get::<_, i64>(0)?)?,
                        row.get(1)?,
                        row.get(2)?,
                    ));
                }
            }
            drop(rows);
            let total = u32::try_from(pages.len()).unwrap_or(u32::MAX);
            let first = &pages[..pages.len().min(1)];
            conn.execute(
                "INSERT INTO pool_query_matches(archive_path,filter,first_page,pages,total)
                 SELECT ?1,?2,?3,?4,?5 WHERE EXISTS
                 (SELECT 1 FROM pool_archive_watermarks WHERE archive_path=?1)",
                params![
                    archive,
                    key,
                    serde_json::to_string(first)?,
                    serde_json::to_string(&pages)?,
                    total
                ],
            )?;
            conn.execute("DELETE FROM pool_query_matches WHERE rowid IN
                (SELECT rowid FROM pool_query_matches WHERE archive_path=?1 ORDER BY rowid DESC LIMIT -1 OFFSET 16)",
                [&archive])?;
            if summary {
                pages.truncate(1);
            }
            (pages, total)
        };
        Ok((
            pages
                .into_iter()
                .map(|(member_index, member_path, page_num)| ArchiveHit {
                    archive_path: path.to_owned(),
                    member_index,
                    member_path,
                    page_num,
                })
                .collect(),
            total,
        ))
    }

    pub(crate) fn query_hits(
        &self,
        path: &Path,
        include: &[String],
        exclude: &[String],
    ) -> anyhow::Result<Vec<ArchiveHit>> {
        self.matching_pages(path, include, exclude, false)
            .map(|(hits, _)| hits)
    }

    pub(crate) fn indexed_paths(&self, root: Option<&Path>) -> anyhow::Result<Vec<PathBuf>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT archive_path FROM pool_archive_watermarks ORDER BY archive_path")?;
        let mut paths = Vec::new();
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let path = PathBuf::from(row?);
            if root.is_none_or(|r| path.starts_with(r)) {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    pub(crate) fn first_query_hit(
        &self,
        path: &Path,
        include: &[String],
        exclude: &[String],
    ) -> anyhow::Result<Option<(ArchiveHit, u32)>> {
        let (hits, count) = self.matching_pages(path, include, exclude, true)?;
        Ok(hits.into_iter().next().map(|first| (first, count)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_query_reuses_persisted_matches_and_invalidates_on_replace() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("pool.sqlite");
        let book = tmp.path().join("a.zip");
        let store = PoolStore::open(&db).unwrap();
        let rows = [1, 2, 3].map(|i| ArchiveMember {
            member_index: u64::from(i),
            member_path: format!("{i}.png"),
            page_num: i,
            file_name: format!("{i}.png"),
            tags: vec![if i == 1 { "a" } else { "b" }.into()],
        });
        let tags = ["b".to_string()];
        store.replace_archive_members(&book, 1, 10, &rows).unwrap();
        assert_eq!(
            store.first_query_hit(&book, &tags, &[]).unwrap().unwrap().1,
            2
        );
        // Prove a warm lookup never needs the tag payload again.
        store
            .conn
            .lock()
            .execute("UPDATE pool_archive_members SET tags_json='[]'", [])
            .unwrap();
        drop(store);
        let store = PoolStore::open(&db).unwrap();
        let hits = store.query_hits(&book, &tags, &[]).unwrap();
        assert_eq!(hits.iter().map(|h| h.page_num).collect::<Vec<_>>(), [2, 3]);
        assert!(store.query_hits(&book, &tags, &tags).unwrap().is_empty());
        store
            .replace_archive_members(&book, 2, 10, &rows[..1])
            .unwrap();
        assert!(store.query_hits(&book, &tags, &[]).unwrap().is_empty());
        for n in 0..20 {
            store.query_hits(&book, &[format!("tag-{n}")], &[]).unwrap();
        }
        let count: u32 = store
            .conn
            .lock()
            .query_row("SELECT count(*) FROM pool_query_matches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 16);
    }
}
