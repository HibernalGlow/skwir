//! The list and its thumbnail need the first ranked hit and the count.
//! Leave all the other member names in SQLite until "open matches".
use super::*;

impl PoolStore {
    /// One row per archive in the list. Both lookups use the existing
    /// (preset_id, archive_path, hit_rank) index; no member names cross it.
    pub(crate) fn listed_matches(
        &self,
        preset: &str,
    ) -> anyhow::Result<HashMap<PathBuf, (u32, u32)>> {
        let conn = self.conn.lock();
        let mut statement = conn.prepare(
            "SELECT a.archive_path, count(*),
                (SELECT b.page_num FROM pool_preset_archive_hits b
                 WHERE b.preset_id = ?1 AND b.archive_path = a.archive_path
                 ORDER BY b.hit_rank, b.page_num LIMIT 1)
             FROM pool_preset_archive_hits a
             WHERE a.preset_id = ?1 GROUP BY a.archive_path",
        )?;
        let rows = statement.query_map(params![preset], |r| {
            let path = PathBuf::from(r.get::<_, String>(0)?);
            let count: i64 = r.get(1)?;
            let page: i64 = r.get(2)?;
            Ok((
                path,
                (
                    u32::try_from(page.max(1)).unwrap_or(1),
                    u32::try_from(count).unwrap_or(u32::MAX),
                ),
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn first_match(
        &self,
        preset: &str,
        archive: &Path,
    ) -> anyhow::Result<Option<(ArchiveHit, u32)>> {
        let conn = self.conn.lock();
        let mut statement = conn.prepare(
            "SELECT member_index, member_path, page_num,
                 (SELECT count(*) FROM pool_preset_archive_hits
                  WHERE preset_id = ?1 AND archive_path = ?2)
             FROM pool_preset_archive_hits
             WHERE preset_id = ?1 AND archive_path = ?2
             ORDER BY hit_rank, page_num LIMIT 1",
        )?;
        let row = statement
            .query_row(params![preset, path_to_str(archive)], |r| {
                let index: i64 = r.get(0)?;
                let page: i64 = r.get(2)?;
                let count: i64 = r.get(3)?;
                Ok((
                    ArchiveHit {
                        archive_path: archive.to_owned(),
                        member_index: u64::try_from(index).unwrap_or(0),
                        member_path: r.get(1)?,
                        page_num: u32::try_from(page.max(1)).unwrap_or(1),
                    },
                    u32::try_from(count).unwrap_or(u32::MAX),
                ))
            })
            .optional()?;
        Ok(row)
    }
}
