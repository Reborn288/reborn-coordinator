//! Usenet -> 1Fichier copy queue: one task per catalog entry, a lease per
//! worker, and the reported staging link waiting for verification.

use super::{Store, StoreError, hash_token};
use reborn_core::ids::random_token;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;

/// Failed attempts before a copy task is given up.
pub const MAX_ATTEMPTS: i64 = 3;
/// Wait before a failed task is offered again.
pub const FAIL_BACKOFF_SECS: i64 = 60;
/// Transient verification failures tolerated before the copy is rejected.
pub const MAX_DEFERRED: i64 = 5;

/// A task held by one worker.
#[derive(Debug, Clone, Serialize)]
pub struct CopyLease {
    pub task_id: i64,
    pub catalog_file_id: i64,
    pub nzb_id: String,
    pub lease_token: String,
    pub lease_expires_at: i64,
    /// The file of the NZB to upload: an NZB can hold several catalog rows.
    pub publish_name: String,
    pub size: i64,
    pub sha256: Option<String>,
}

/// What the worker reports after uploading to 1Fichier.
#[derive(Debug, Clone)]
pub struct CopyReport {
    pub staging_url: String,
    pub remove_code: String,
    pub size: i64,
    pub whirlpool: String,
}

/// One row of the admin list.
#[derive(Debug, Clone, Serialize)]
pub struct CopyTaskView {
    pub id: i64,
    pub catalog_file_id: i64,
    pub state: String,
    pub worker_id: Option<String>,
    pub attempts: i64,
    pub staging_url: Option<String>,
    pub central_url: Option<String>,
    pub size: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

struct Task {
    catalog_file_id: i64,
    worker_id: Option<String>,
    state: String,
    lease_hash: Option<String>,
    lease_expires_at: Option<i64>,
    staging_url: Option<String>,
    size: Option<i64>,
    remove_code: Option<String>,
    whirlpool: Option<String>,
}

fn load(tx: &Transaction<'_>, task_id: i64) -> Result<Option<Task>, StoreError> {
    Ok(tx
        .query_row(
            "SELECT catalog_file_id, worker_id, state, lease_hash, lease_expires_at,
                staging_url, size, remove_code, whirlpool FROM copy_tasks WHERE id = ?1",
            [task_id],
            |r| {
                Ok(Task {
                    catalog_file_id: r.get(0)?,
                    worker_id: r.get(1)?,
                    state: r.get(2)?,
                    lease_hash: r.get(3)?,
                    lease_expires_at: r.get(4)?,
                    staging_url: r.get(5)?,
                    size: r.get(6)?,
                    remove_code: r.get(7)?,
                    whirlpool: r.get(8)?,
                })
            },
        )
        .optional()?)
}

/// Only `https://1fichier.com/?<id>` with an alphanumeric id; returns the
/// canonical URL rebuilt from the id.
pub fn canonical_staging(url: &str) -> Option<String> {
    let id = url.strip_prefix("https://1fichier.com/?")?;
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(format!("https://1fichier.com/?{id}"))
}

/// The catalog entry of `task_id`, if this worker holds its live lease. The
/// token is checked first, like `check_lease`: a lease lost to another worker
/// is not the same as a revoked worker token.
fn fenced(
    tx: &Transaction<'_>,
    worker_id: &str,
    task_id: i64,
    lease_token: &str,
    now: i64,
) -> Result<i64, StoreError> {
    let Some(task) = load(tx, task_id)? else {
        return Err(StoreError::NotFound);
    };
    if task.lease_hash.as_deref() != Some(hash_token(lease_token).as_str()) {
        return Err(StoreError::LeaseInvalid);
    }
    if task.worker_id.as_deref() != Some(worker_id) {
        return Err(StoreError::Unauthorized);
    }
    if task.state != "assigned" || task.lease_expires_at.unwrap_or(0) <= now {
        return Err(StoreError::LeaseInvalid);
    }
    Ok(task.catalog_file_id)
}

impl Store {
    /// Queues the catalog entry `catalog_file_id` for a copy to 1Fichier.
    pub fn enqueue_copy(&self, catalog_file_id: i64, now: i64) -> Result<i64, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT provenance, sha256 FROM catalog_files WHERE id = ?1",
                [catalog_file_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((provenance, sha256)) = row else {
            return Err(StoreError::NotFound);
        };
        if provenance != "local_generated" || sha256.as_deref().unwrap_or("").is_empty() {
            return Err(StoreError::Invalid(
                "copy: only a local upload with a hash can be copied".into(),
            ));
        }
        let live: Option<i64> = tx
            .query_row(
                "SELECT id FROM copy_tasks WHERE catalog_file_id = ?1 AND state IN ('pending','assigned','reported')",
                [catalog_file_id],
                |r| r.get(0),
            )
            .optional()?;
        if live.is_some() {
            return Err(StoreError::Conflict);
        }
        tx.execute(
            "INSERT INTO copy_tasks (catalog_file_id, state, created_at, updated_at) VALUES (?1, 'pending', ?2, ?2)",
            params![catalog_file_id, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// The oldest copy task this worker may take, with a fresh lease. A
    /// worker holds one task at a time: an assigned or reported one blocks
    /// the next claim.
    pub fn claim_copy(&self, worker_id: &str, now: i64) -> Result<Option<CopyLease>, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let busy: Option<i64> = tx
            .query_row(
                "SELECT id FROM copy_tasks WHERE worker_id = ?1
                   AND (state = 'reported' OR (state = 'assigned' AND lease_expires_at > ?2))
                 LIMIT 1",
                params![worker_id, now],
                |r| r.get(0),
            )
            .optional()?;
        if busy.is_some() {
            return Ok(None);
        }
        let next: Option<(i64, i64)> = tx
            .query_row(
                "SELECT t.id, t.catalog_file_id FROM copy_tasks t
                   JOIN catalog_files c ON c.id = t.catalog_file_id
                  WHERE t.state = 'pending' AND t.available_at <= ?1
                    AND COALESCE(t.last_worker, '') != ?2
                  ORDER BY t.created_at, t.id LIMIT 1",
                params![now, worker_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((task_id, catalog_file_id)) = next else {
            return Ok(None);
        };
        let file: Option<(String, String, i64, Option<String>)> = tx
            .query_row(
                "SELECT nzb_id, publish_name, size, sha256 FROM catalog_files WHERE id = ?1",
                [catalog_file_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((nzb_id, publish_name, size, sha256)) = file else {
            return Err(StoreError::NotFound);
        };
        let token = format!("lse_{}", random_token());
        let expires = now + self.settings.lease_secs;
        tx.execute(
            "UPDATE copy_tasks SET state = 'assigned', worker_id = ?2, lease_hash = ?3,
                lease_expires_at = ?4, updated_at = ?5 WHERE id = ?1",
            params![task_id, worker_id, hash_token(&token), expires, now],
        )?;
        tx.commit()?;
        Ok(Some(CopyLease {
            task_id,
            catalog_file_id,
            nzb_id,
            lease_token: token,
            lease_expires_at: expires,
            publish_name,
            size,
            sha256,
        }))
    }

    /// Extends the lease of a task the worker still holds.
    pub fn renew_copy(
        &self,
        worker_id: &str,
        task_id: i64,
        lease_token: &str,
        now: i64,
    ) -> Result<i64, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        fenced(&tx, worker_id, task_id, lease_token, now)?;
        let expires = now + self.settings.lease_secs;
        tx.execute(
            "UPDATE copy_tasks SET lease_expires_at = ?2, updated_at = ?3 WHERE id = ?1",
            params![task_id, expires, now],
        )?;
        tx.commit()?;
        Ok(expires)
    }

    /// The NZB id of `task_id`, only for the worker holding its live lease.
    pub fn copy_task_nzb(
        &self,
        worker_id: &str,
        task_id: i64,
        lease_token: &str,
        now: i64,
    ) -> Result<String, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let catalog_file_id = fenced(&tx, worker_id, task_id, lease_token, now)?;
        let nzb_id: String = tx
            .query_row(
                "SELECT nzb_id FROM catalog_files WHERE id = ?1",
                [catalog_file_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        Ok(nzb_id)
    }

    /// Stores the staging link the worker reports. The task waits as
    /// `reported` until the coordinator verifies the copy. Repeating the
    /// same report answers `Ok`; a different one conflicts.
    pub fn report_copy(
        &self,
        worker_id: &str,
        task_id: i64,
        lease_token: &str,
        report: &CopyReport,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let Some(task) = load(&tx, task_id)? else {
            return Err(StoreError::NotFound);
        };
        let token_hash = hash_token(lease_token);
        if task.lease_hash.as_deref() != Some(token_hash.as_str()) {
            return Err(StoreError::LeaseInvalid);
        }
        if task.worker_id.as_deref() != Some(worker_id) {
            return Err(StoreError::Unauthorized);
        }
        let Some(url) = canonical_staging(&report.staging_url) else {
            return Err(StoreError::Invalid("copy: bad staging url".into()));
        };
        let expected: Option<i64> = tx
            .query_row(
                "SELECT size FROM catalog_files WHERE id = ?1",
                [task.catalog_file_id],
                |r| r.get(0),
            )
            .optional()?;
        if expected != Some(report.size) {
            return Err(StoreError::Invalid("copy: size does not match".into()));
        }
        if task.state == "reported" {
            let same = task.staging_url.as_deref() == Some(url.as_str())
                && task.remove_code.as_deref() == Some(report.remove_code.as_str())
                && task.size == Some(report.size)
                && task.whirlpool.as_deref() == Some(report.whirlpool.as_str());
            return if same {
                Ok(())
            } else {
                Err(StoreError::Conflict)
            };
        }
        let live = task.state == "assigned" && task.lease_expires_at.unwrap_or(0) > now;
        if !live {
            return Err(StoreError::LeaseInvalid);
        }
        tx.execute(
            "UPDATE copy_tasks SET state = 'reported', staging_url = ?2, remove_code = ?3,
                size = ?4, whirlpool = ?5, updated_at = ?6 WHERE id = ?1",
            params![
                task_id,
                url,
                report.remove_code,
                report.size,
                report.whirlpool,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A failed attempt: back to `pending` with a backoff, or `failed` once
    /// the attempts are spent. Only the attempts end a task, never a single
    /// report.
    pub fn fail_copy(
        &self,
        worker_id: &str,
        task_id: i64,
        lease_token: &str,
        error: &str,
        release: bool,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        fenced(&tx, worker_id, task_id, lease_token, now)?;
        if release {
            // The worker could not do the task (IP lock, NNTP down): back to
            // the queue without spending an attempt and for anyone to take.
            let error: String = reborn_core::redact(error).chars().take(500).collect();
            tx.execute(
                "UPDATE copy_tasks SET state = 'pending', last_error = ?2, last_worker = NULL,
                    worker_id = NULL, lease_hash = NULL, lease_expires_at = NULL,
                    available_at = ?3, updated_at = ?3 WHERE id = ?1",
                params![task_id, error, now],
            )?;
            tx.commit()?;
            return Ok(());
        }
        let attempts: i64 = tx.query_row(
            "SELECT attempts FROM copy_tasks WHERE id = ?1",
            [task_id],
            |r| r.get(0),
        )?;
        let attempts = attempts + 1;
        let state = if attempts >= MAX_ATTEMPTS {
            "failed"
        } else {
            "pending"
        };
        let error: String = reborn_core::redact(error).chars().take(500).collect();
        tx.execute(
            "UPDATE copy_tasks SET state = ?2, attempts = ?3, last_worker = ?4, last_error = ?5,
                worker_id = NULL, lease_hash = NULL, lease_expires_at = NULL,
                available_at = ?6, updated_at = ?7 WHERE id = ?1",
            params![
                task_id,
                state,
                attempts,
                worker_id,
                error,
                now + FAIL_BACKOFF_SECS,
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The admin list of copy tasks, newest first.
    pub fn list_copy_tasks(&self) -> Result<Vec<CopyTaskView>, StoreError> {
        let c = self.read();
        let mut st = c.prepare(
            "SELECT id, catalog_file_id, state, worker_id, attempts, staging_url,
                CASE WHEN state = 'done' THEN central_url END, size,
                created_at, updated_at FROM copy_tasks ORDER BY id DESC LIMIT 200",
        )?;
        let rows = st.query_map([], |r| {
            Ok(CopyTaskView {
                id: r.get(0)?,
                catalog_file_id: r.get(1)?,
                state: r.get(2)?,
                worker_id: r.get(3)?,
                attempts: r.get(4)?,
                staging_url: r.get(5)?,
                central_url: r.get(6)?,
                size: r.get(7)?,
                created_at: r.get(8)?,
                updated_at: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

/// A reported copy task waiting for the coordinator's verification.
#[derive(Debug, Clone)]
pub struct CopyVerifyJob {
    pub id: i64,
    pub staging_url: String,
    pub central_url: Option<String>,
    pub size: i64,
    pub sha256: Option<String>,
}

impl Store {
    /// Reported copy tasks, oldest first.
    pub fn reported_copy_tasks(
        &self,
        limit: i64,
        now: i64,
    ) -> Result<Vec<CopyVerifyJob>, StoreError> {
        let c = self.read();
        let mut st = c.prepare(
            "SELECT t.id, t.staging_url, t.central_url, c.size, c.sha256
               FROM copy_tasks t JOIN catalog_files c ON c.id = t.catalog_file_id
              WHERE t.state = 'reported' AND t.staging_url IS NOT NULL AND t.available_at <= ?2
              ORDER BY t.available_at, t.id LIMIT ?1",
        )?;
        let rows = st.query_map(params![limit, now], |r| {
            Ok(CopyVerifyJob {
                id: r.get(0)?,
                staging_url: r.get(1)?,
                central_url: r.get(2)?,
                size: r.get(3)?,
                sha256: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The central link of a reported copy, kept so a retry does not copy
    /// the staging file again.
    pub fn set_copy_central(&self, id: i64, central_url: &str, now: i64) -> Result<(), StoreError> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE copy_tasks SET central_url = ?2, updated_at = ?3 WHERE id = ?1 AND state = 'reported'",
            params![id, central_url, now],
        )?;
        Ok(())
    }

    /// A transient failure: the task stays reported and is tried again later.
    /// Returns `true` when it has waited `MAX_DEFERRED` times already and the
    /// caller must reject it instead.
    pub fn defer_copy(
        &self,
        id: i64,
        error: &str,
        retry_at: i64,
        now: i64,
    ) -> Result<bool, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let deferred: Option<i64> = tx
            .query_row(
                "SELECT deferred FROM copy_tasks WHERE id = ?1 AND state = 'reported'",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(deferred) = deferred else {
            return Err(StoreError::Conflict);
        };
        if deferred + 1 >= MAX_DEFERRED {
            return Ok(true);
        }
        let error: String = reborn_core::redact(error).chars().take(500).collect();
        tx.execute(
            "UPDATE copy_tasks SET deferred = deferred + 1, last_error = ?2, available_at = ?3, updated_at = ?4
              WHERE id = ?1 AND state = 'reported'",
            params![id, error, retry_at, now],
        )?;
        tx.commit()?;
        Ok(false)
    }

    /// The copy did not match the catalog: one attempt is spent, the report
    /// is cleared so the task can be copied again, and the central link is
    /// forgotten.
    pub fn reject_copy(&self, id: i64, error: &str, now: i64) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let attempts: Option<i64> = tx
            .query_row(
                "SELECT attempts FROM copy_tasks WHERE id = ?1 AND state = 'reported'",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(attempts) = attempts else {
            return Err(StoreError::Conflict);
        };
        let attempts = attempts + 1;
        let state = if attempts >= MAX_ATTEMPTS {
            "failed"
        } else {
            "pending"
        };
        let error: String = reborn_core::redact(error).chars().take(500).collect();
        tx.execute(
            "UPDATE copy_tasks SET state = ?2, attempts = ?3, last_error = ?4,
                worker_id = NULL, lease_hash = NULL, lease_expires_at = NULL,
                staging_url = NULL, remove_code = NULL, size = NULL, whirlpool = NULL,
                central_url = NULL, deferred = 0, available_at = ?5, updated_at = ?6
              WHERE id = ?1",
            params![id, state, attempts, error, now + FAIL_BACKOFF_SECS, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The central copy matched: the task is done and keeps its link. The
    /// catalog row is re-read in the same statement: if its hash or size
    /// changed since the report, nothing is written.
    pub fn finish_copy_verified(
        &self,
        id: i64,
        central_url: &str,
        sha256: &str,
        size: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        let c = self.conn.lock().unwrap();
        let n = c.execute(
            "UPDATE copy_tasks SET state = 'done', central_url = ?2, updated_at = ?3
              WHERE id = ?1 AND state = 'reported'
                AND EXISTS (SELECT 1 FROM catalog_files c
                             WHERE c.id = copy_tasks.catalog_file_id
                               AND c.sha256 = ?4 AND c.size = ?5)",
            params![id, central_url, now, sha256, size],
        )?;
        if n == 0 {
            return Err(StoreError::Conflict);
        }
        Ok(())
    }
}
