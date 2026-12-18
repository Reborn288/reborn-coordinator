//! History retention: deletes rows nothing reads any more, in small rowid
//! windows so the writer is never held for long.
//!
//! What each rule keeps (and why the rest can go):
//! * `events`: 7 days. Nothing in the coordinator reads them; they are only
//!   for looking into a recent incident by hand (and they grow by about
//!   225k rows a day, the largest table of the database).
//! * `assignments`: every lease of a job that may still be handed out (the
//!   claim skips replica jobs a worker already held), and any closed one of a
//!   finished job for 30 days. Active leases are never touched.
//! * `job_unavailable_reports`: all of them while the job is open (they add
//!   up to the 10 accounts that give a link up, and the content reset reads
//!   them); a finished job's after 2 days.
//! * `replica_reports`: the current round of every NZB (the panel's replica
//!   summary and replay checks read it) and anything from the last 30 days.
//!
//! `catalog_events` (the catalog's own audit trail, in history.db) is kept.

use super::{Store, StoreError};
use rusqlite::params;

/// How long closed history stays.
pub const RETENTION_SECS: i64 = 30 * 24 * 60 * 60;
/// How long `events` stay.
pub const EVENTS_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;
/// Grace for the down reports of a job that just finished.
const FINISHED_REPORTS_SECS: i64 = 2 * 24 * 60 * 60;
/// Job states after which a job is never handed out again (`failed` jobs
/// go back to the queue on a retry round, so they stay open).
const FINISHED: &str = "('completed','reused','cancelled')";

/// One kind of history row that can be pruned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pruned {
    Events,
    Assignments,
    UnavailableReports,
    ReplicaReports,
}

impl Pruned {
    pub const ALL: [Pruned; 4] = [
        Pruned::Events,
        Pruned::Assignments,
        Pruned::UnavailableReports,
        Pruned::ReplicaReports,
    ];

    pub fn table(self) -> &'static str {
        match self {
            Pruned::Events => "events",
            Pruned::Assignments => "assignments",
            Pruned::UnavailableReports => "job_unavailable_reports",
            Pruned::ReplicaReports => "replica_reports",
        }
    }

    /// `rowid`s in `(?1, ?2]` that may go, given `?3` = now.
    fn candidates(self) -> String {
        match self {
            Pruned::Events => format!(
                "SELECT rowid FROM events WHERE rowid > ?1 AND rowid <= ?2 AND at < ?3 - {EVENTS_RETENTION_SECS}"
            ),
            Pruned::Assignments => format!(
                "SELECT a.rowid FROM assignments a JOIN jobs j ON j.id = a.job_id
                 WHERE a.rowid > ?1 AND a.rowid <= ?2 AND a.state != 'active'
                   AND COALESCE(a.ended_at, a.assigned_at) < ?3 - {RETENTION_SECS}
                   AND j.state IN {FINISHED}"
            ),
            Pruned::UnavailableReports => format!(
                "SELECT r.rowid FROM job_unavailable_reports r JOIN jobs j ON j.id = r.job_id
                 WHERE r.rowid > ?1 AND r.rowid <= ?2
                   AND r.reported_at < ?3 - {FINISHED_REPORTS_SECS}
                   AND j.state IN {FINISHED}"
            ),
            Pruned::ReplicaReports => format!(
                "SELECT a.rowid FROM replica_reports a JOIN replica_checks c ON c.nzb_id = a.nzb_id
                 WHERE a.rowid > ?1 AND a.rowid <= ?2 AND a.version < c.version
                   AND a.checked_at < ?3 - {RETENTION_SECS}"
            ),
        }
    }
}

/// Result of one [`Store::prune_step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneStep {
    pub deleted: usize,
    /// Where the next step starts; `None` when the sweep reached the end.
    pub next: Option<i64>,
}

impl Store {
    /// Where a sweep of `kind` starts: just before its oldest row.
    pub fn prune_start(&self, kind: Pruned) -> Result<i64, StoreError> {
        Ok(self.read().query_row(
            &format!("SELECT COALESCE(MIN(rowid), 1) - 1 FROM {}", kind.table()),
            [],
            |r| r.get(0),
        )?)
    }

    /// Deletes the expired rows of `kind` with a rowid in
    /// `(after, after + window]`. Each step is one short write transaction.
    /// `events` grow in time order, so their sweep stops at the first window
    /// with nothing old left.
    pub fn prune_step(
        &self,
        kind: Pruned,
        after: i64,
        window: i64,
        now: i64,
    ) -> Result<PruneStep, StoreError> {
        let table = kind.table();
        let max: i64 = self.read().query_row(
            &format!("SELECT COALESCE(MAX(rowid), 0) FROM {table}"),
            [],
            |r| r.get(0),
        )?;
        if after >= max {
            return Ok(PruneStep {
                deleted: 0,
                next: None,
            });
        }
        let until = after.saturating_add(window.max(1));
        let deleted = self.conn.lock().unwrap().execute(
            &format!("DELETE FROM {table} WHERE rowid IN ({})", kind.candidates()),
            params![after, until, now],
        )?;
        let done = until >= max
            || (kind == Pruned::Events && deleted == 0 && {
                // Nothing old in this window: if its rows are recent, so is
                // everything after it.
                let first: Option<i64> = self.read().query_row(
                    "SELECT MIN(at) FROM events WHERE rowid > ?1 AND rowid <= ?2",
                    params![after, until],
                    |r| r.get(0),
                )?;
                first.is_some_and(|at| at >= now - EVENTS_RETENTION_SECS)
            });
        Ok(PruneStep {
            deleted,
            next: (!done).then_some(until),
        })
    }
}
