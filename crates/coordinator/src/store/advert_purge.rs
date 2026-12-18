//! One-off removal of the debrid adverts already in the catalog.
//!
//! Workers published 534 copies of the AllDebrid advert as films and
//! episodes (see [`crate::advert`]). [`Store::advert_purge_step`] walks
//! `catalog_files` by id in small steps, keeping its place in `settings`,
//! and for each advert removes the entry the way the admin panel does
//! ([`Store::delete_catalog`]) and puts every job that pointed to its NZB
//! back in the queue with a fresh attempt budget. When the walk ends the
//! cursor reads `done` and later starts do nothing.

use super::{Store, StoreError, media_json};
use rusqlite::{OptionalExtension, params};

/// `settings` key with the last `catalog_files.id` checked, or `done`.
pub(crate) const CURSOR_KEY: &str = "advert_purge_cursor";

/// What one step did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AdvertPurgeStep {
    pub checked: usize,
    /// Catalog entries removed.
    pub removed: Vec<i64>,
    /// NZBs left without entries, whose files the caller deletes.
    pub removed_nzbs: Vec<String>,
    /// Jobs back in the queue.
    pub requeued: Vec<String>,
}

impl Store {
    /// Checks the next `n` catalog entries. `None` once the walk is done.
    pub fn advert_purge_step(
        &self,
        n: i64,
        now: i64,
    ) -> Result<Option<AdvertPurgeStep>, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let cursor: Option<String> = c
            .query_row(
                "SELECT value FROM main.settings WHERE key = ?1",
                [CURSOR_KEY],
                |r| r.get(0),
            )
            .optional()?;
        if cursor.as_deref() == Some("done") {
            return Ok(None);
        }
        let after: i64 = cursor.and_then(|v| v.parse().ok()).unwrap_or(0);
        let rows: Vec<(i64, i64, Option<String>)> = {
            let mut st = c.prepare_cached(
                "SELECT id, size, media_info_json FROM catalog_files
                 WHERE id > ?1 ORDER BY id LIMIT ?2",
            )?;
            let it = st.query_map(params![after, n], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            it.collect::<Result<_, _>>()?
        };
        let hits: Vec<i64> = rows
            .iter()
            .filter(|(_, size, json)| {
                json.as_deref()
                    .and_then(media_json::parse)
                    .is_some_and(|m| crate::advert::is_advert(*size as u64, &m))
            })
            .map(|(id, _, _)| *id)
            .collect();
        let tx = c.transaction()?;
        let mut step = AdvertPurgeStep {
            checked: rows.len(),
            ..Default::default()
        };
        for id in hits {
            let nzb_id: Option<String> = tx
                .query_row(
                    "SELECT nzb_id FROM catalog_files WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(nzb_id) = nzb_id else { continue };
            // Every job served by this NZB: the one that uploaded it and any
            // that reused it.
            let jobs: Vec<String> = {
                let mut st = tx.prepare_cached(
                    "SELECT id FROM jobs WHERE nzb_id = ?1 AND state IN ('completed','reused')",
                )?;
                let it = st.query_map([&nzb_id], |r| r.get(0))?;
                it.collect::<Result<_, _>>()?
            };
            if let Some(gone) = Self::delete_catalog_tx(&tx, id, now)? {
                for job in jobs {
                    // `delete_catalog_tx` left them failed; a job another
                    // entry of the same NZB still serves stays as it was.
                    if Self::retry_tx(&tx, &job, now).is_ok() {
                        Self::event(&tx, now, Some(&job), None, "advert_requeued", Some(&gone));
                        step.requeued.push(job);
                    }
                }
                step.removed_nzbs.push(gone);
            }
            step.removed.push(id);
        }
        let next = match rows.last() {
            Some((id, _, _)) => id.to_string(),
            None => "done".to_string(),
        };
        tx.execute(
            "INSERT OR REPLACE INTO main.settings (key, value) VALUES (?1, ?2)",
            params![CURSOR_KEY, next],
        )?;
        tx.commit()?;
        Ok((!rows.is_empty()).then_some(step))
    }
}
