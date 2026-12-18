//! Slimming `catalog.db` without stopping the coordinator.
//!
//! * The catalog's audit trail (`catalog_events`, about 830k rows and a
//!   third of the file) moves to `history.db`: it is history, not catalog.
//!   The upgrade that starts it only renames the old table
//!   (`cat.catalog_events_old`) and creates the new one in `history.db`, so
//!   new events land there at once; [`Store::move_catalog_events_step`]
//!   then moves the old rows over in small steps and drops the old table.
//!   Until it is gone, [`Store::catalog_events`] reads both.
//! * Technical sheets written in full are rewritten in the compact form of
//!   [`super::media_json`] by [`Store::compact_media_info_step`].
//!
//! Each step holds the writer for a fraction of a second. The freed pages
//! are reused by new rows; the file itself only shrinks with a `VACUUM`,
//! which is a separate, planned step.

use super::{Store, StoreError, media_json};
use rusqlite::{OptionalExtension, params};

/// Columns of `catalog_events`, in both files.
pub(crate) const EVENT_COLUMNS: &str = "id, catalog_file_id, nzb_id, event_type, original_name, normalized_name, match_source, detail, created_at";

/// `settings` key with the last `catalog_files.id` whose technical sheet
/// was rewritten, or `done`.
const MEDIA_CURSOR_KEY: &str = "slim_media_info_cursor";

/// Whether the old audit table is still in `catalog.db`.
pub(crate) fn old_events_left(c: &rusqlite::Connection) -> Result<bool, StoreError> {
    Ok(c.query_row(
        "SELECT 1 FROM cat.sqlite_master WHERE type = 'table' AND name = 'catalog_events_old'",
        [],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

impl Store {
    /// Moves the `n` oldest rows of `cat.catalog_events_old` to
    /// `hist.catalog_events` (keeping their ids) and drops the old table once
    /// it is empty. Returns the rows moved, or `None` once there is no old
    /// table left.
    pub fn move_catalog_events_step(&self, n: i64) -> Result<Option<usize>, StoreError> {
        let c = self.conn.lock().unwrap();
        if !old_events_left(&c)? {
            return Ok(None);
        }
        let tx = c.unchecked_transaction()?;
        // Each file commits on its own: if a crash comes between them, the
        // rows already copied are skipped next time instead of doubled.
        let moved = tx.execute(
            &format!(
                "INSERT OR IGNORE INTO hist.catalog_events ({EVENT_COLUMNS})
                 SELECT {EVENT_COLUMNS} FROM cat.catalog_events_old ORDER BY id LIMIT ?1"
            ),
            [n],
        )?;
        let deleted = tx.execute(
            "DELETE FROM cat.catalog_events_old
             WHERE id IN (SELECT id FROM cat.catalog_events_old ORDER BY id LIMIT ?1)",
            [n],
        )?;
        if deleted == 0 {
            tx.execute_batch("DROP TABLE cat.catalog_events_old")?;
        }
        tx.commit()?;
        Ok(Some(moved.max(deleted)))
    }

    /// Rewrites in compact form the technical sheets of the next `n`
    /// catalog files. Returns how many files it looked at, or `None` once
    /// every file has been seen (new ones are written compact already).
    pub fn compact_media_info_step(&self, n: i64) -> Result<Option<usize>, StoreError> {
        let c = self.conn.lock().unwrap();
        let cursor: Option<String> = c
            .query_row(
                "SELECT value FROM main.settings WHERE key = ?1",
                [MEDIA_CURSOR_KEY],
                |r| r.get(0),
            )
            .optional()?;
        if cursor.as_deref() == Some("done") {
            return Ok(None);
        }
        let after: i64 = cursor.and_then(|v| v.parse().ok()).unwrap_or(0);
        let rows: Vec<(i64, Option<String>)> = {
            let mut st = c.prepare_cached(
                "SELECT id, media_info_json FROM catalog_files WHERE id > ?1 ORDER BY id LIMIT ?2",
            )?;
            let it = st.query_map(params![after, n], |r| Ok((r.get(0)?, r.get(1)?)))?;
            it.collect::<Result<_, _>>()?
        };
        let tx = c.unchecked_transaction()?;
        {
            let mut up =
                tx.prepare_cached("UPDATE catalog_files SET media_info_json = ?1 WHERE id = ?2")?;
            for (id, json) in &rows {
                if let Some(small) = json.as_deref().and_then(media_json::compacted) {
                    up.execute(params![small, id])?;
                }
            }
        }
        let next = match rows.last() {
            Some((id, _)) => id.to_string(),
            None => "done".to_string(),
        };
        tx.execute(
            "INSERT OR REPLACE INTO main.settings (key, value) VALUES (?1, ?2)",
            params![MEDIA_CURSOR_KEY, next],
        )?;
        tx.commit()?;
        Ok((!rows.is_empty()).then_some(rows.len()))
    }
}
