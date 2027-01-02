use super::{HashMap, OptionalExtension, PoolStore};
use crate::fold_edit::{FoldEdit, SavedFolds};

impl PoolStore {
    pub(crate) fn all_folds(&self) -> anyhow::Result<HashMap<String, SavedFolds>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT preset_id, rules FROM preset_folds")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut folds = HashMap::new();
        for row in rows {
            let (id, raw) = row?;
            if let Ok(value) = serde_json::from_str(&raw) {
                folds.insert(id, value);
            }
        }
        Ok(folds)
    }

    pub(crate) fn edit_folds(
        &self,
        id: &str,
        change: &FoldEdit,
        folds: &SavedFolds,
    ) -> anyhow::Result<Option<SavedFolds>> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT rules FROM preset_folds WHERE preset_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let old: SavedFolds = raw
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        let next = change.apply(&old, folds).map_err(|e| anyhow::anyhow!(e))?;
        if next == old {
            return Ok(None);
        }
        if next.is_empty() {
            tx.execute("DELETE FROM preset_folds WHERE preset_id=?1", [id])?;
        } else {
            tx.execute(
                "INSERT INTO preset_folds(preset_id,rules) VALUES (?1,?2)
                ON CONFLICT(preset_id) DO UPDATE SET rules=excluded.rules",
                (id, serde_json::to_string(&next)?),
            )?;
        }
        tx.commit()?;
        Ok(Some(old))
    }
}
