//! Upload speed per worker that does not depend on the moment it is looked at.
//!
//! The speed of an assignment (`assignments.upload_bps`) is measured between
//! two heartbeats and vanishes when the job ends, so a worker that is between
//! jobs (one finished, the next one without its first heartbeat yet) looks
//! idle. Every heartbeat and completion also stores here the bytes uploaded
//! since the previous report of that assignment (`worker_upload_samples`), and
//! the speed of a worker is what it uploaded over the last few minutes,
//! across jobs. The highest speed measured over a short window is kept in
//! `workers.peak_upload_bps`; that window is one heartbeat, the shortest
//! that still sums every upload the worker runs at the same time.

use super::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

/// Window of the average speed shown for each worker.
pub const SPEED_WINDOW_SECS: i64 = 300;
/// A peak needs at least this many seconds measured, so a report a moment
/// after another one cannot produce an absurd figure.
const PEAK_MIN_SPAN_SECS: i64 = 20;
/// Samples older than this are deleted.
const SAMPLE_RETENTION_SECS: i64 = 3_600;

impl Store {
    /// Stores the bytes the assignment uploaded since its previous report
    /// (heartbeat, or the claim) and updates the worker's peak. Call it inside
    /// the report's transaction, before `hb_bytes_uploaded` and
    /// `last_heartbeat` are overwritten. Unknown progress (a heartbeat without
    /// a counter, a counter that went back) stores nothing.
    pub(super) fn record_upload_sample(
        settings: &super::QueueSettings,
        tx: &Connection,
        worker_id: &str,
        assignment_id: &str,
        bytes_uploaded: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        let prev: Option<(Option<i64>, i64, Option<i64>)> = tx
            .query_row(
                "SELECT last_heartbeat, assigned_at, hb_bytes_uploaded FROM assignments WHERE id = ?1",
                [assignment_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((last_hb, assigned_at, prev_bytes)) = prev else {
            return Ok(());
        };
        if last_hb.is_some() && prev_bytes.is_none() {
            return Ok(());
        }
        let since = last_hb.unwrap_or(assigned_at);
        let delta = bytes_uploaded - prev_bytes.unwrap_or(0);
        if delta < 0 || now < since {
            return Ok(());
        }
        Self::store_upload_sample(settings, tx, worker_id, since, delta, now)
    }

    /// Stores `bytes` uploaded between `since` and `now`, and updates the
    /// worker's peak.
    pub(super) fn store_upload_sample(
        settings: &super::QueueSettings,
        tx: &Connection,
        worker_id: &str,
        since: i64,
        bytes: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO worker_upload_samples (worker_id, at, since, bytes) VALUES (?1, ?2, ?3, ?4)",
            params![worker_id, now, since, bytes],
        )?;
        tx.execute(
            "DELETE FROM worker_upload_samples WHERE worker_id = ?1 AND at < ?2",
            params![worker_id, now - SAMPLE_RETENTION_SECS],
        )?;
        let peak_window = settings.heartbeat_secs as i64;
        if let Some((bytes, start)) = Self::window_totals(tx, worker_id, now, peak_window)?
            && now - start >= PEAK_MIN_SPAN_SECS
        {
            let bps = bytes / (now - start);
            tx.execute(
                "UPDATE workers SET peak_upload_bps = ?2, peak_upload_bps_at = ?3
                 WHERE id = ?1 AND peak_upload_bps < ?2",
                params![worker_id, bps, now],
            )?;
        }
        Ok(())
    }

    /// Bytes reported in the last `window` seconds and the earliest moment
    /// they cover (`None` = no report in the window).
    fn window_totals(
        c: &Connection,
        worker_id: &str,
        now: i64,
        window: i64,
    ) -> Result<Option<(i64, i64)>, StoreError> {
        let row: (Option<i64>, Option<i64>) = c.query_row(
            "SELECT SUM(bytes), MIN(since) FROM worker_upload_samples WHERE worker_id = ?1 AND at > ?2",
            params![worker_id, now - window],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(match row {
            (Some(b), Some(s)) => Some((b, s)),
            _ => None,
        })
    }

    /// Average upload speed of every worker that reported in the last
    /// [`SPEED_WINDOW_SECS`]: bytes uploaded over the time they cover, across
    /// jobs. While the worker keeps reporting, the time runs to its latest
    /// report; once it stops, the figure is held for two heartbeats and then
    /// falls as time passes, reaching 0 when the window is empty.
    pub fn worker_upload_rates(&self, now: i64) -> Result<HashMap<String, i64>, StoreError> {
        let c = self.read();
        self.upload_rates_in(&c, now)
    }

    pub(super) fn upload_rates_in(
        &self,
        c: &Connection,
        now: i64,
    ) -> Result<HashMap<String, i64>, StoreError> {
        let grace = 2 * self.settings.heartbeat_secs as i64;
        let mut st = c.prepare_cached(
            "SELECT worker_id, SUM(bytes), MIN(since), MAX(at) FROM worker_upload_samples
             WHERE at > ?1 GROUP BY worker_id",
        )?;
        let rows = st.query_map([now - SPEED_WINDOW_SECS], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (worker, bytes, start, last) = row?;
            let end = last.max(now - grace);
            out.insert(
                worker,
                if end > start {
                    bytes / (end - start)
                } else {
                    0
                },
            );
        }
        Ok(out)
    }
}
