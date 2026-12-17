//! Durable Omicron plans, leases, results and cross-checks.

use super::replica::{mark_unavailable_and_requeue_tx, record_catalog_replica_events_tx};
use super::spools::{FALLBACK, OMICRON, ONLINE_SECS, has_online_other, omicron_available};
use super::{Store, StoreError, hash_token};
use crate::par2_repair::RepairMap;
use reborn_protocol::{
    FINGERPRINT_MAX_AGE, REPLICA_LEASE_SECS, REPLICA_POLL_MAX_SECS, REPLICA_POLL_MIN_SECS,
    REPLICA_SEGMENTS_PER_CONNECTION, ReplicaAssignment, ReplicaBodyStatus, ReplicaReport,
    ReplicaResult, encode_replica, pack_replica, unpack_replica,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};

const DAY: i64 = 86_400;
const RETRIES: [i64; 4] = [3 * 3600, 6 * 3600, 12 * 3600, DAY];
const FALLBACK_DELAY: i64 = 60;
const AUDIT_WAIT: i64 = 180;
const MAINTENANCE_SPACING: i64 = 6;
const MAINTENANCE_CLOCK: &str = "replica_maintenance_next";

/// Eligibility by NZB state, independently of catalogue identification.
pub(super) fn nzb_state_visible(state: &str, gated: bool) -> bool {
    state == "verified" || (!gated && state == "complete")
}

pub fn enqueue_replica(
    c: &Connection,
    nzb: &str,
    total: usize,
    due: i64,
) -> Result<(), StoreError> {
    c.execute(
        "INSERT INTO replica_checks(nzb_id, total, plan_at) VALUES (?1, ?2, ?3)",
        params![nzb, total as i64, due],
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ReplicaPlan {
    pub nzb_id: String,
    pub version: i64,
    pub due: i64,
    pub maintenance: bool,
}

pub struct ReplicaShard {
    pub first_segment: usize,
    pub count: usize,
    pub data: Vec<u8>,
    pub bodies: Vec<u32>,
    pub subset: Option<Vec<u32>>,
}

#[derive(Debug)]
pub struct ReplicaLease {
    id: i64,
    token: String,
    pub account_id: String,
    expires: i64,
    start: u32,
    end: u32,
    subset: Option<Vec<u32>>,
    data: Vec<u8>,
    full: bool,
}

impl ReplicaLease {
    /// Compression and decompression are performed outside the SQLite lock.
    pub fn assignment(self) -> Result<ReplicaAssignment, StoreError> {
        let data = if self.full {
            self.data
        } else {
            let mut segments = unpack_replica(&self.data).map_err(invalid)?;
            segments.retain(|s| {
                self.subset.as_ref().map_or_else(
                    || (self.start..self.end).contains(&s.index),
                    |subset| subset.binary_search(&s.index).is_ok(),
                )
            });
            pack_replica(&segments).map_err(invalid)?
        };
        Ok(ReplicaAssignment {
            task_id: self.id,
            lease_token: self.token,
            account_id: self.account_id,
            lease_expires_at: self.expires,
            segments: encode_replica(&data),
        })
    }
}

fn invalid(e: impl std::fmt::Display) -> StoreError {
    StoreError::Invalid(format!("replica task: {e}"))
}

fn json<T: serde::de::DeserializeOwned>(s: &str) -> Result<T, StoreError> {
    serde_json::from_str(s).map_err(invalid)
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(invalid)
}

#[derive(Debug)]
struct Task {
    id: i64,
    shard: i64,
    nzb: String,
    version: i64,
    first_segment: i64,
    start: u32,
    end: u32,
    subset: Option<Vec<u32>>,
    bodies: Vec<u32>,
    stage: String,
    due: i64,
    maintenance: bool,
    primary: Option<String>,
    primary_bad: Vec<u32>,
    audit: Option<String>,
    audit_bad: Vec<u32>,
    bad_count: u32,
}

impl Task {
    fn contains(&self, index: u32) -> bool {
        self.subset.as_ref().map_or_else(
            || (self.start..self.end).contains(&index),
            |subset| subset.binary_search(&index).is_ok(),
        )
    }

    fn count(&self) -> u32 {
        self.subset
            .as_ref()
            .map_or(self.end - self.start, |s| s.len() as u32)
    }

    fn selected(&self) -> Vec<u32> {
        self.subset
            .clone()
            .unwrap_or_else(|| (self.start..self.end).collect())
    }

    fn load(c: &Connection, id: i64) -> Result<Self, StoreError> {
        let (mut task, subset, bodies, primary_bad, audit_bad) = c.query_row(
            "SELECT t.id, t.shard_id, s.nzb_id, s.version, s.first_segment, t.first_idx, t.end_idx,
                    t.subset, s.bodies, t.stage, t.due_at, t.maintenance,
                    t.primary_checker, t.primary_bad, t.audit_checker, t.audit_bad, t.bad_count
             FROM replica_tasks t JOIN replica_shards s ON s.id = t.shard_id WHERE t.id = ?1",
            [id],
            |r| {
                Ok((
                    Self {
                        id: r.get(0)?,
                        shard: r.get(1)?,
                        nzb: r.get(2)?,
                        version: r.get(3)?,
                        first_segment: r.get(4)?,
                        start: r.get(5)?,
                        end: r.get(6)?,
                        subset: None,
                        bodies: vec![],
                        stage: r.get(9)?,
                        due: r.get(10)?,
                        maintenance: r.get(11)?,
                        primary: r.get(12)?,
                        primary_bad: vec![],
                        audit: r.get(14)?,
                        audit_bad: vec![],
                        bad_count: r.get(16)?,
                    },
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, Option<String>>(15)?,
                ))
            },
        )?;
        task.subset = subset.as_deref().map(json).transpose()?;
        task.bodies = json(&bodies)?;
        task.primary_bad = primary_bad
            .as_deref()
            .map(json)
            .transpose()?
            .unwrap_or_default();
        task.audit_bad = audit_bad
            .as_deref()
            .map(json)
            .transpose()?
            .unwrap_or_default();
        Ok(task)
    }

    fn divide(&mut self, tx: &Transaction<'_>, limit: u32) -> Result<(), StoreError> {
        if self.count() <= limit || self.stage != "primary" {
            return Ok(());
        }
        let (limit_end, remainder) = match &mut self.subset {
            Some(subset) => {
                let remainder = subset.split_off(limit as usize);
                (remainder[0], Some(remainder))
            }
            None => (self.start + limit, None),
        };
        let remainder_bad = remainder
            .as_ref()
            .map_or(0, |v| v.len() as u32)
            .min(self.bad_count);
        let remainder_present = if self.bad_count > 0 {
            self.end - limit_end - remainder_bad
        } else {
            0
        };
        tx.execute(
            "INSERT INTO replica_tasks(shard_id, first_idx, end_idx, subset, maintenance, due_at, available_at, bad_count, present)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8)",
            params![self.shard, limit_end, self.end,
                remainder.as_ref().map(encode).transpose()?, self.maintenance, self.due, remainder_bad, remainder_present],
        )?;
        self.end = limit_end;
        self.bad_count -= remainder_bad;
        tx.execute(
            "UPDATE replica_tasks SET end_idx = ?2, subset = ?3, bad_count = ?4, present = present - ?5 WHERE id = ?1",
            params![self.id, self.end, self.subset.as_ref().map(encode).transpose()?, self.bad_count, remainder_present],
        )?;
        Ok(())
    }

    fn failures(&self, result: &ReplicaResult) -> Result<Vec<u32>, StoreError> {
        let missing: BTreeSet<_> = result.missing.iter().copied().collect();
        let samples: BTreeSet<_> = result.samples.iter().map(|sample| sample.index).collect();
        let expected: BTreeSet<_> = self
            .bodies
            .iter()
            .copied()
            .filter(|&i| self.contains(i))
            .collect();
        if missing.len() != result.missing.len()
            || missing.iter().any(|&i| !self.contains(i))
            || samples.len() != result.samples.len()
            || samples != expected
            || result
                .samples
                .iter()
                .any(|s| missing.contains(&s.index) && s.status != ReplicaBodyStatus::Missing)
        {
            return Err(invalid("unexpected segment or BODY result"));
        }
        let mut bad = missing;
        bad.extend(
            result
                .samples
                .iter()
                .filter(|s| s.status != ReplicaBodyStatus::Ok)
                .map(|s| s.index),
        );
        Ok(bad.into_iter().collect())
    }

    /// Segment index in NZB order. Maintenance shards already use absolute
    /// indices and start at 0.
    fn absolute(&self, index: u32) -> u32 {
        (self.first_segment as u32).saturating_add(index)
    }

    fn audit_indices(&self) -> Vec<u32> {
        let selected = self.selected();
        let mut audit = BTreeSet::new();
        let sample = (selected.len() / 100).clamp(1, 64);
        audit.extend(
            crate::replica::pick_random_indices(selected.len(), sample)
                .into_iter()
                .map(|i| selected[i]),
        );
        audit.extend(self.bodies.iter().copied().filter(|&i| self.contains(i)));
        audit.into_iter().collect()
    }
}

fn make_available(tx: &Transaction<'_>, task: i64, at: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE replica_tasks SET available_at = ?2, checker = NULL, account_id = NULL,
                token_hash = NULL WHERE id = ?1",
        params![task, at],
    )?;
    Ok(())
}

/// Drops `nzb`'s shards (and, by cascade, its tasks) once no task of the
/// round is still waiting. The segment list is only needed while a round is
/// open; the next round rebuilds it from the stored NZB file, and results
/// stay in `replica_checks` and `replica_reports`.
fn drop_closed_round(tx: &Transaction<'_>, nzb: &str) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM replica_shards WHERE nzb_id = ?1 AND NOT EXISTS (
             SELECT 1 FROM replica_tasks t JOIN replica_shards s ON s.id = t.shard_id
             WHERE s.nzb_id = ?1 AND t.available_at IS NOT NULL)",
        [nzb],
    )?;
    Ok(())
}

fn unavailable(tx: &Transaction<'_>, task: &Task, now: i64, why: &str) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE replica_tasks SET available_at = NULL, token_hash = NULL, stage = 'done'
         WHERE shard_id IN (SELECT id FROM replica_shards WHERE nzb_id = ?1)",
        [&task.nzb],
    )?;
    tx.execute(
        "UPDATE replica_checks SET status = 'unavailable', checked_at = ?2, plan_at = NULL
         WHERE nzb_id = ?1",
        params![task.nzb, now],
    )?;
    mark_unavailable_and_requeue_tx(tx, &task.nzb, why, now)?;
    drop_closed_round(tx, &task.nzb)
}

fn finalize_task(
    tx: &Transaction<'_>,
    task: &Task,
    bad: &[u32],
    now: i64,
) -> Result<(), StoreError> {
    let mut bad = bad.to_vec();
    if task.maintenance && !bad.is_empty() {
        // Losses the last full round already found repairable with PAR2 are
        // expected; anything new is checked segment by segment before
        // deciding, because manual and indexer uploads cannot be published
        // again.
        let known = known_bad(tx, &task.nzb)?;
        let fresh = bad
            .iter()
            .filter(|&&i| !known.contains(&task.absolute(i)))
            .count();
        if fresh > 0 {
            return recheck_in_full(tx, task, now, fresh);
        }
        bad.clear();
    }
    let bad = &bad[..];
    let bad_count = bad.len() as u32;
    let present = task.end - task.start - bad_count;
    let created: i64 = tx.query_row(
        "SELECT created_at FROM nzbs WHERE id = ?1",
        [&task.nzb],
        |r| r.get(0),
    )?;
    let next = (!bad.is_empty() && !task.maintenance)
        .then(|| {
            RETRIES
                .into_iter()
                .map(|delay| created.saturating_add(delay))
                .find(|&at| at > now)
        })
        .flatten();
    let final_bad = (next.is_none() && !bad.is_empty())
        .then(|| encode(&bad.iter().map(|&i| task.absolute(i)).collect::<Vec<_>>()))
        .transpose()?;
    tx.execute(
        "UPDATE replica_tasks SET stage = ?2, subset = ?3, due_at = COALESCE(?4, due_at),
                available_at = ?4, checker = NULL, account_id = NULL, token_hash = NULL,
                primary_checker = NULL, primary_bad = NULL, audit_checker = NULL, audit_bad = NULL,
                bad_count = ?5, present = ?6, final_bad = ?7 WHERE id = ?1",
        params![
            task.id,
            if next.is_some() { "primary" } else { "done" },
            next.map(|_| encode(bad)).transpose()?,
            next,
            bad_count,
            present,
            final_bad
        ],
    )?;
    let (active, failing, present): (i64, i64, i64) = tx.query_row(
        "SELECT SUM(t.available_at IS NOT NULL), SUM(t.bad_count), SUM(t.present)
         FROM replica_shards s JOIN replica_tasks t ON t.shard_id = s.id
         WHERE s.nzb_id = ?1 AND s.version = ?2",
        params![task.nzb, task.version],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if !task.maintenance {
        tx.execute(
            "UPDATE replica_checks SET present = ?2, checked_at = ?3 WHERE nzb_id = ?1",
            params![task.nzb, present, now],
        )?;
    }
    if failing > 0 && active == 0 {
        // Every task of the round is done and the replication window is
        // over: decide with PAR2 whether the losses are still repairable.
        return close_with_losses(tx, task, now);
    }
    if failing > 0 {
        tx.execute(
            "UPDATE nzbs SET state = 'complete' WHERE id = ?1 AND state = 'verified'",
            [&task.nzb],
        )?;
        tx.execute(
            "UPDATE replica_checks SET status = 'incomplete' WHERE nzb_id = ?1",
            [&task.nzb],
        )?;
    } else if active == 0 {
        let promoted = tx.execute(
            "UPDATE nzbs SET state = 'verified' WHERE id = ?1 AND state != 'verified'",
            [&task.nzb],
        )?;
        tx.execute(
            "UPDATE replica_checks SET status = 'verified', checked_at = ?2, plan_at = ?3,
                    force_full = 0,
                    known_bad = CASE WHEN ?4 THEN known_bad END WHERE nzb_id = ?1",
            params![task.nzb, now, now + DAY, task.maintenance],
        )?;
        if promoted > 0 {
            tx.execute(
                "UPDATE catalog_files SET last_verified_at = ?2 WHERE nzb_id = ?1",
                params![task.nzb, now],
            )?;
            record_catalog_replica_events_tx(
                tx,
                &task.nzb,
                "replica_verified",
                Some("Omicron"),
                now,
            )?;
        }
    }
    if active == 0 {
        drop_closed_round(tx, &task.nzb)?;
    }
    Ok(())
}

fn known_bad(tx: &Transaction<'_>, nzb: &str) -> Result<BTreeSet<u32>, StoreError> {
    let known: Option<String> = tx
        .query_row(
            "SELECT known_bad FROM replica_checks WHERE nzb_id = ?1",
            [nzb],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(known
        .as_deref()
        .and_then(|k| serde_json::from_str::<Vec<u32>>(k).ok())
        .unwrap_or_default()
        .into_iter()
        .collect())
}

/// A maintenance sample found losses the last full round did not: close the
/// sample and plan a full round. The NZB stays published meanwhile; the full
/// round decides with PAR2 whether it is still repairable.
fn recheck_in_full(
    tx: &Transaction<'_>,
    task: &Task,
    now: i64,
    fresh: usize,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE replica_tasks SET available_at = NULL, checker = NULL, account_id = NULL,
                token_hash = NULL, stage = 'done'
         WHERE shard_id IN (SELECT id FROM replica_shards WHERE nzb_id = ?1)",
        [&task.nzb],
    )?;
    tx.execute(
        "UPDATE replica_checks SET force_full = 1, plan_at = ?2 WHERE nzb_id = ?1",
        params![task.nzb, now],
    )?;
    record_catalog_replica_events_tx(
        tx,
        &task.nzb,
        "replica_recheck",
        Some(&format!(
            "Omicron maintenance found {fresh} new missing or corrupt segments; checking all of them"
        )),
        now,
    )?;
    drop_closed_round(tx, &task.nzb)
}

/// Closes a round that ended with missing or corrupt segments. It stays
/// published, as verified, when its PAR2 volumes can rebuild them; otherwise
/// it becomes unavailable (and its job, if any, is queued again).
fn close_with_losses(tx: &Transaction<'_>, task: &Task, now: i64) -> Result<(), StoreError> {
    let mut bad = BTreeSet::new();
    {
        let mut st = tx.prepare(
            "SELECT t.final_bad FROM replica_shards s JOIN replica_tasks t ON t.shard_id = s.id
             WHERE s.nzb_id = ?1 AND s.version = ?2 AND t.final_bad IS NOT NULL",
        )?;
        for row in st.query_map(params![task.nzb, task.version], |r| r.get::<_, String>(0))? {
            bad.extend(json::<Vec<u32>>(&row?)?);
        }
    }
    let map: Option<String> = tx
        .query_row(
            "SELECT par2_map FROM replica_checks WHERE nzb_id = ?1",
            [&task.nzb],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let verdict = map
        .as_deref()
        .and_then(|m| serde_json::from_str::<RepairMap>(m).ok())
        .map(|m| m.verdict(&bad));
    match verdict {
        Some(v) if v.repairable && !bad.is_empty() => {
            let promoted = tx.execute(
                "UPDATE nzbs SET state = 'verified' WHERE id = ?1 AND state != 'verified'",
                [&task.nzb],
            )?;
            tx.execute(
                "UPDATE replica_checks SET status = 'verified', checked_at = ?2, plan_at = ?3,
                        force_full = 0, known_bad = ?4 WHERE nzb_id = ?1",
                params![task.nzb, now, now + DAY, encode(&bad)?],
            )?;
            if promoted > 0 {
                tx.execute(
                    "UPDATE catalog_files SET last_verified_at = ?2 WHERE nzb_id = ?1",
                    params![task.nzb, now],
                )?;
            }
            let detail = format!(
                "Omicron, repairable with PAR2: {} segments missing or corrupt, up to {} of {} recovery blocks needed",
                bad.len(),
                v.needed,
                v.available
            );
            record_catalog_replica_events_tx(
                tx,
                &task.nzb,
                "replica_verified",
                Some(&detail),
                now,
            )?;
            drop_closed_round(tx, &task.nzb)
        }
        v => {
            let par2 = v.map_or_else(
                || "no PAR2 map".to_string(),
                |v| {
                    format!(
                        "PAR2 needs up to {} recovery blocks, {} intact",
                        v.needed, v.available
                    )
                },
            );
            let reason = format!(
                "Omicron still missing or corrupt after the replication window: {} segments, {par2}",
                bad.len()
            );
            unavailable(tx, task, now, &reason)
        }
    }
}

fn differences(first: &[u32], second: &[u32], task: &Task) -> Vec<u32> {
    let a: BTreeSet<_> = first
        .iter()
        .copied()
        .filter(|&i| task.contains(i))
        .collect();
    let b: BTreeSet<_> = second.iter().copied().collect();
    a.symmetric_difference(&b).copied().collect()
}

fn merge_verdict(task: &Task, third_bad: &[u32]) -> Vec<u32> {
    let mut bad: BTreeSet<_> = task
        .primary_bad
        .iter()
        .copied()
        .filter(|i| !task.contains(*i) || task.audit_bad.binary_search(i).is_ok())
        .collect();
    bad.extend(third_bad.iter().copied());
    bad.into_iter().collect()
}

impl Store {
    pub fn next_replica_plans(&self, now: i64, limit: u32) -> Result<Vec<ReplicaPlan>, StoreError> {
        let c = self.conn.lock().unwrap();
        let online = c.query_row(
            "SELECT 1 FROM replica_fingerprints f JOIN replica_peers p ON p.worker_id = f.worker_id
             LEFT JOIN workers w ON w.id = f.worker_id
             WHERE f.spool = ?1 AND f.measured_at >= ?2 AND p.seen_at >= ?3
               AND (w.revoked = 0 OR f.worker_id = ?4) LIMIT 1",
            params![OMICRON, now - FINGERPRINT_MAX_AGE, now - ONLINE_SECS, FALLBACK], |_| Ok(()),
        ).optional()?.is_some();
        if !online {
            return Ok(vec![]);
        }
        let queued: u32 = c.query_row(
            "SELECT COUNT(*) FROM (SELECT id FROM replica_tasks WHERE available_at <= ?1 LIMIT 128)",
            [now], |r| r.get(0),
        )?;
        if queued >= 128 {
            return Ok(vec![]);
        }
        let maint_due = c
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM settings WHERE key = ?1",
                [MAINTENANCE_CLOCK],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            <= now;
        let mut plans = Vec::new();
        if maint_due
            && limit > 0
            && let Some(plan) = c
                .query_row(
                    "SELECT nzb_id, version, plan_at FROM replica_checks
                 WHERE plan_at <= ?1 AND status = 'verified' AND force_full = 0
                 ORDER BY plan_at, nzb_id LIMIT 1",
                    [now],
                    |r| {
                        Ok(ReplicaPlan {
                            nzb_id: r.get(0)?,
                            version: r.get(1)?,
                            due: r.get(2)?,
                            maintenance: true,
                        })
                    },
                )
                .optional()?
        {
            plans.push(plan);
        }
        let mut st = c.prepare(
            "SELECT nzb_id, version, plan_at FROM replica_checks
             WHERE plan_at <= ?1 AND (status != 'verified' OR force_full = 1)
             ORDER BY plan_at, nzb_id LIMIT ?2",
        )?;
        let initial = st
            .query_map(params![now, limit - plans.len() as u32], |r| {
                Ok(ReplicaPlan {
                    nzb_id: r.get(0)?,
                    version: r.get(1)?,
                    due: r.get(2)?,
                    maintenance: false,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        plans.extend(initial);
        Ok(plans)
    }

    pub fn delay_replica_plan(&self, plan: &ReplicaPlan, now: i64) -> Result<(), StoreError> {
        self.conn.lock().unwrap().execute(
            "UPDATE replica_checks SET plan_at = ?4 WHERE nzb_id = ?1 AND version = ?2 AND plan_at = ?3",
            params![plan.nzb_id, plan.version, plan.due, now + 600],
        )?;
        Ok(())
    }

    pub fn install_replica_plan(
        &self,
        plan: &ReplicaPlan,
        shards: &[ReplicaShard],
        now: i64,
    ) -> Result<bool, StoreError> {
        if shards.is_empty() {
            return Err(invalid("NZB has no segments"));
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        if plan.maintenance {
            let at = tx
                .query_row(
                    "SELECT CAST(value AS INTEGER) FROM settings WHERE key = ?1",
                    [MAINTENANCE_CLOCK],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .unwrap_or(0);
            if now < at {
                return Ok(false);
            }
        }
        let total: usize = shards.iter().map(|s| s.count).sum();
        let updated = tx.execute(
            "UPDATE replica_checks SET plan_at = NULL, version = version + 1,
                    total = CASE WHEN ?4 THEN total ELSE ?5 END
             WHERE nzb_id = ?1 AND version = ?2 AND plan_at = ?3",
            params![
                plan.nzb_id,
                plan.version,
                plan.due,
                plan.maintenance,
                total as i64
            ],
        )?;
        if updated == 0 {
            return Ok(false);
        }
        tx.execute(
            "DELETE FROM replica_shards WHERE nzb_id = ?1",
            [&plan.nzb_id],
        )?;
        {
            let mut insert_shard = tx.prepare(
                "INSERT INTO replica_shards(nzb_id, version, first_segment, segments, segment_count, bodies)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut insert_task = tx.prepare(
                "INSERT INTO replica_tasks(shard_id, first_idx, end_idx, maintenance, due_at, available_at, subset)
                 VALUES (?1, 0, ?2, ?3, ?4, ?4, ?5)",
            )?;
            for shard in shards {
                insert_shard.execute(params![
                    plan.nzb_id,
                    plan.version + 1,
                    shard.first_segment as i64,
                    shard.data,
                    shard.count as i64,
                    encode(&shard.bodies)?
                ])?;
                insert_task.execute(params![
                    tx.last_insert_rowid(),
                    shard.count as i64,
                    plan.maintenance,
                    plan.due.max(now),
                    shard.subset.as_ref().map(encode).transpose()?
                ])?;
            }
        }
        if plan.maintenance {
            tx.execute(
                "INSERT INTO settings(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![MAINTENANCE_CLOCK, (now + MAINTENANCE_SPACING).to_string()],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn claim_replica(
        &self,
        worker: &str,
        now: i64,
    ) -> Result<Option<ReplicaLease>, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let account: Option<(String, u32)> = tx
            .query_row(
                "SELECT f.account_id, f.capacity
             FROM replica_fingerprints f JOIN replica_peers p ON p.worker_id = f.worker_id
             LEFT JOIN workers w ON w.id = f.worker_id
             WHERE f.worker_id = ?1 AND f.spool = ?2 AND f.measured_at >= ?3 AND f.capacity > 0
               AND p.seen_at >= ?4 AND (w.revoked = 0 OR f.worker_id = ?5)
               AND NOT EXISTS (SELECT 1 FROM replica_tasks WHERE checker = ?1 AND available_at > ?6)
             ORDER BY f.capacity DESC, f.account_id LIMIT 1",
                params![
                    worker,
                    OMICRON,
                    now - FINGERPRINT_MAX_AGE,
                    now - ONLINE_SECS,
                    FALLBACK,
                    now
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((account_id, capacity)) = account else {
            return Ok(None);
        };
        let claim: Option<i64> = tx
            .query_row(
                "SELECT id FROM replica_tasks
             WHERE available_at <= ?1 AND due_at <= ?2
               AND ?3 IS NOT primary_checker AND ?3 IS NOT audit_checker
             ORDER BY available_at, id LIMIT 1",
                params![
                    now,
                    if worker == FALLBACK {
                        now - FALLBACK_DELAY
                    } else {
                        now
                    },
                    worker
                ],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = claim else {
            return Ok(None);
        };
        let mut task = Task::load(&tx, id)?;
        task.divide(&tx, capacity * REPLICA_SEGMENTS_PER_CONNECTION as u32)?;
        let token = reborn_core::ids::random_token();
        let expires = now + REPLICA_LEASE_SECS;
        tx.execute(
            "UPDATE replica_tasks SET checker = ?2, account_id = ?3, token_hash = ?4,
                    available_at = ?5 WHERE id = ?1",
            params![id, worker, account_id, hash_token(&token), expires],
        )?;
        let (data, shard_count) = tx.query_row(
            "SELECT segments, segment_count FROM replica_shards WHERE id = ?1",
            [task.shard],
            |r| Ok((r.get(0)?, r.get::<_, u32>(1)?)),
        )?;
        let full = task.count() == shard_count;
        tx.commit()?;
        Ok(Some(ReplicaLease {
            id,
            token,
            account_id,
            expires,
            start: task.start,
            end: task.end,
            subset: task.subset,
            data,
            full,
        }))
    }

    /// Seconds `worker` should wait before polling again after a poll that
    /// got no task: until the next task or check becomes due (never less
    /// than [`REPLICA_POLL_MIN_SECS`]), at most [`REPLICA_POLL_MAX_SECS`]
    /// when nothing is due, and the maximum for workers without a usable
    /// Omicron account (they poll only to keep their fingerprints fresh).
    pub fn replica_poll_hint(&self, worker: &str, now: i64) -> Result<u32, StoreError> {
        const BUSY_SECS: i64 = 60;
        /// Time the coordinator takes to turn a due check into tasks.
        const MATERIALIZE_SECS: i64 = 10;
        let (min, max) = (
            i64::from(REPLICA_POLL_MIN_SECS),
            i64::from(REPLICA_POLL_MAX_SECS),
        );
        let c = self.conn.lock().unwrap();
        let capacity: Option<u32> = c
            .query_row(
                "SELECT MAX(capacity) FROM replica_fingerprints
                 WHERE worker_id = ?1 AND spool = ?2 AND measured_at >= ?3",
                params![worker, OMICRON, now - FINGERPRINT_MAX_AGE],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let wait = match capacity {
            None => max,
            // Its account is busy with a transfer.
            Some(0) => BUSY_SECS,
            Some(_) => {
                let task: Option<i64> = c.query_row(
                    "SELECT MIN(available_at) FROM replica_tasks WHERE available_at > ?1",
                    [now],
                    |r| r.get(0),
                )?;
                // Checks waiting for tasks (first checks and full re-checks;
                // daily maintenance is not urgent).
                let plan: Option<i64> = c.query_row(
                    "SELECT MIN(plan_at) FROM replica_checks
                     WHERE plan_at IS NOT NULL AND (status != 'verified' OR force_full = 1)",
                    [],
                    |r| r.get(0),
                )?;
                let plan = plan.map(|at| at.max(now) + MATERIALIZE_SECS);
                [task, plan]
                    .into_iter()
                    .flatten()
                    .min()
                    .map_or(max, |at| at - now)
            }
        };
        Ok(wait.clamp(min, max) as u32)
    }

    pub fn report_replica(
        &self,
        worker: &str,
        report: &ReplicaReport,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let token = hash_token(&report.lease_token);
        let account: Option<String> = tx
            .query_row(
                "SELECT account_id FROM replica_tasks
             WHERE id = ?1 AND token_hash = ?2 AND checker = ?3 AND available_at > ?4
               AND (?3 = ?5 OR EXISTS (SELECT 1 FROM workers WHERE id = ?3 AND revoked = 0))",
                params![report.task_id, token, worker, now, FALLBACK],
                |r| r.get(0),
            )
            .optional()?;
        let Some(account) = account else {
            let repeated = tx.query_row(
                "SELECT 1 FROM replica_reports WHERE token_hash = ?1 AND task_id = ?2 AND checker = ?3",
                params![token, report.task_id, worker], |_| Ok(()),
            ).optional()?.is_some();
            return if repeated {
                Ok(())
            } else {
                Err(StoreError::LeaseInvalid)
            };
        };
        let Some(result) = &report.result else {
            make_available(&tx, report.task_id, now)?;
            tx.commit()?;
            return Ok(());
        };
        let task = Task::load(&tx, report.task_id)?;
        let bad = task.failures(result)?;
        tx.execute(
            "INSERT INTO replica_reports(task_id, nzb_id, version, first_segment, stage, first_idx, end_idx, subset,
                checker, account_id, token_hash, checked_at, segments_present, segments_total, bodies_ok,
                bodies_sampled, result, elapsed_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![task.id, task.nzb, task.version, task.first_segment, task.stage, task.start, task.end,
                task.subset.as_ref().map(encode).transpose()?, worker, account, token, now,
                task.count() - bad.len() as u32, task.count(),
                result.samples.iter().filter(|s| s.status == ReplicaBodyStatus::Ok).count() as i64,
                result.samples.len() as i64, encode(result)?, result.elapsed_ms],
        )?;
        match task.stage.as_str() {
            "primary" if has_online_other(&tx, now, worker, "", false)? => {
                tx.execute(
                    "UPDATE replica_tasks SET stage = 'audit', primary_checker = ?2, primary_bad = ?3,
                            subset = ?4, due_at = ?5 WHERE id = ?1",
                    params![task.id, worker, encode(&bad)?, encode(&task.audit_indices())?, now],
                )?;
                make_available(&tx, task.id, now)?;
            }
            "primary" => finalize_task(&tx, &task, &bad, now)?,
            "audit" => {
                let diff = differences(&task.primary_bad, &bad, &task);
                if diff.is_empty() {
                    finalize_task(&tx, &task, &task.primary_bad, now)?;
                } else {
                    tx.execute(
                        "UPDATE replica_tasks SET stage = 'tie', audit_checker = ?2, audit_bad = ?3,
                                subset = ?4, due_at = ?5 WHERE id = ?1",
                        params![task.id, worker, encode(&bad)?, encode(&diff)?, now],
                    )?;
                    make_available(&tx, task.id, now)?;
                }
            }
            "tie" => finalize_task(&tx, &task, &merge_verdict(&task, &bad), now)?,
            _ => return Err(StoreError::LeaseInvalid),
        }
        tx.commit()?;
        Ok(())
    }

    /// When an audit peer disappears, accept the primary result after the
    /// grace period. A disagreement without a third peer counts as a failure.
    pub fn resolve_replica_audits(&self, now: i64) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let tasks = {
            let mut st = tx.prepare(
                "SELECT id FROM replica_tasks WHERE available_at <= ?1
                 AND due_at <= ?2 AND stage IN ('audit', 'tie') ORDER BY due_at LIMIT 64",
            )?;
            st.query_map(params![now, now - AUDIT_WAIT], |r| r.get(0))?
                .collect::<Result<Vec<i64>, _>>()?
        };
        for id in tasks {
            let task = Task::load(&tx, id)?;
            if has_online_other(
                &tx,
                now,
                task.primary.as_deref().unwrap_or(""),
                task.audit.as_deref().unwrap_or(""),
                true,
            )? {
                continue;
            }
            let bad = if task.stage == "audit" {
                task.primary_bad.clone()
            } else {
                merge_verdict(&task, task.subset.as_deref().unwrap_or_default())
            };
            finalize_task(&tx, &task, &bad, now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Stores which segments belong to which PAR2 set, read from the NZB
    /// when its round is planned.
    pub fn set_replica_repair_map(&self, nzb_id: &str, map: &str) -> Result<(), StoreError> {
        self.conn.lock().unwrap().execute(
            "UPDATE replica_checks SET par2_map = ?2 WHERE nzb_id = ?1",
            params![nzb_id, map],
        )?;
        Ok(())
    }

    /// The admin's «check now». A round that is being checked is left alone
    /// (starting it again would throw away its work); one waiting for a retry
    /// of its missing segments is moved to now; otherwise a full round starts.
    pub fn trigger_replica_check_now(
        &self,
        nzb_id: &str,
        now: i64,
    ) -> Result<CheckNow, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let (queued, waiting, open): (bool, i64, i64) = tx
            .query_row(
                "SELECT r.plan_at IS NOT NULL AND r.plan_at <= ?2,
                        (SELECT COUNT(*) FROM replica_shards s JOIN replica_tasks t ON t.shard_id = s.id
                         WHERE s.nzb_id = ?1 AND t.available_at > ?2 AND t.checker IS NULL),
                        (SELECT COUNT(*) FROM replica_shards s JOIN replica_tasks t ON t.shard_id = s.id
                         WHERE s.nzb_id = ?1 AND t.available_at IS NOT NULL)
                 FROM replica_checks r WHERE r.nzb_id = ?1",
                params![nzb_id, now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        if waiting > 0 {
            tx.execute(
                "UPDATE replica_tasks SET available_at = ?2, due_at = ?2
                 WHERE available_at > ?2 AND checker IS NULL
                   AND shard_id IN (SELECT id FROM replica_shards WHERE nzb_id = ?1)",
                params![nzb_id, now],
            )?;
            tx.commit()?;
            return Ok(CheckNow::Advanced);
        }
        if queued || open > 0 {
            return Ok(CheckNow::Running);
        }
        if tx.execute(
            "UPDATE replica_checks SET version = version + 1, status = 'pending', force_full = 1,
                    plan_at = ?2, present = 0 WHERE nzb_id = ?1",
            params![nzb_id, now],
        )? == 0
        {
            return Err(StoreError::NotFound);
        }
        // Keep unavailable publications hidden until a fresh check succeeds.
        tx.execute("DELETE FROM replica_shards WHERE nzb_id = ?1", [nzb_id])?;
        tx.commit()?;
        Ok(CheckNow::Started)
    }

    pub fn public_nzb_visible_at(&self, id: &str, now: i64) -> Result<bool, StoreError> {
        let c = self.read();
        let gated = omicron_available(&c, now)?;
        let state: Option<String> = c
            .query_row("SELECT state FROM nzbs WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        Ok(state.is_some_and(|state| nzb_state_visible(&state, gated)))
    }

    pub fn nzb_replica_summaries(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, NzbReplicaSummary>, StoreError> {
        let c = self.read();
        let mut summaries = HashMap::new();
        for batch in ids.chunks(400) {
            let marks = vec!["?"; batch.len()].join(",");
            let mut st = c.prepare(&format!(
                "SELECT r.nzb_id, r.status, r.present, r.total, r.checked_at, n.state
                 FROM replica_checks r JOIN nzbs n ON n.id = r.nzb_id WHERE r.nzb_id IN ({marks})",
            ))?;
            for row in st.query_map(rusqlite::params_from_iter(batch), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    NzbReplicaSummary {
                        status: r.get(1)?,
                        segments_present: r.get(2)?,
                        segments_total: r.get(3)?,
                        checked_at: r.get(4)?,
                        nzb_state: r.get(5)?,
                        checks: vec![],
                    },
                ))
            })? {
                let (id, summary) = row?;
                summaries.insert(id, summary);
            }
            let mut st = c.prepare(&format!(
                "SELECT a.nzb_id, a.checker, COALESCE(w.name, a.checker), MAX(a.checked_at),
                        COUNT(*), SUM(a.segments_present), SUM(a.segments_total)
                 FROM replica_reports a JOIN replica_checks r ON r.nzb_id = a.nzb_id
                 LEFT JOIN workers w ON w.id = a.checker
                 WHERE a.nzb_id IN ({marks}) AND a.version = r.version
                 GROUP BY a.nzb_id, a.checker ORDER BY MAX(a.checked_at) DESC",
            ))?;
            for row in st.query_map(rusqlite::params_from_iter(batch), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ReplicaCheckerSummary {
                        worker_id: r.get(1)?,
                        coordinator: r.get::<_, String>(1)? == FALLBACK,
                        worker: r.get(2)?,
                        checked_at: r.get(3)?,
                        tasks: r.get(4)?,
                        segments_present: r.get(5)?,
                        segments_total: r.get(6)?,
                    },
                ))
            })? {
                let (id, check) = row?;
                if let Some(summary) = summaries.get_mut(&id) {
                    summary.checks.push(check);
                }
            }
        }
        Ok(summaries)
    }

    pub fn replica_stats(&self, now: i64) -> Result<ReplicaStats, StoreError> {
        let c = self.read();
        let (verified, pending, incomplete, unavailable) = c.query_row(
            "SELECT COALESCE(SUM(status = 'verified'), 0), COALESCE(SUM(status = 'pending'), 0),
                    COALESCE(SUM(status = 'incomplete'), 0), COALESCE(SUM(status = 'unavailable'), 0)
             FROM replica_checks", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        // Unavailable NZBs whose job has since been uploaded again and is
        // served by a complete or verified NZB: history, nothing left to do.
        let unavailable_replaced = c.query_row(
            "SELECT COUNT(*) FROM replica_checks r
             JOIN nzbs n ON n.id = r.nzb_id
             JOIN job_nzbs o ON o.nzb_id = n.id
             JOIN jobs j ON j.id = o.job_id
             JOIN nzbs m ON m.id = j.nzb_id
             WHERE r.status = 'unavailable' AND m.id != n.id
               AND j.state IN ('completed', 'reused') AND m.state IN ('complete', 'verified')",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        let (queued, leased) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(checker IS NOT NULL AND available_at > ?1), 0)
             FROM replica_tasks WHERE available_at IS NOT NULL",
            [now],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?;
        Ok(ReplicaStats {
            verified,
            pending,
            incomplete,
            unavailable,
            unavailable_replaced,
            queued_tasks: queued - leased,
            leased_tasks: leased,
            gating: omicron_available(&c, now)?,
        })
    }
}

/// What «check now» did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckNow {
    /// A full round was queued.
    Started,
    /// The waiting retry of the missing segments was moved to now.
    Advanced,
    /// A round is already being checked; nothing changed.
    Running,
}

#[derive(Debug, Clone, Serialize)]
pub struct NzbReplicaSummary {
    pub nzb_state: String,
    pub status: String,
    pub segments_present: i64,
    pub segments_total: i64,
    pub checked_at: Option<i64>,
    pub checks: Vec<ReplicaCheckerSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplicaCheckerSummary {
    pub worker_id: String,
    pub coordinator: bool,
    pub worker: String,
    pub checked_at: i64,
    pub tasks: i64,
    pub segments_present: i64,
    pub segments_total: i64,
}

#[derive(Debug, Serialize)]
pub struct ReplicaStats {
    pub verified: i64,
    pub pending: i64,
    pub incomplete: i64,
    /// Every NZB given up as unavailable, replaced or not.
    pub unavailable: i64,
    /// Of `unavailable`, those whose job already has a new complete or
    /// verified upload.
    pub unavailable_replaced: i64,
    pub queued_tasks: i64,
    pub leased_tasks: i64,
    pub gating: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use reborn_protocol::{ReplicaCapacity, ReplicaPoll, ReplicaSegment, SpoolFingerprint};
    use std::time::Instant;

    #[test]
    fn poll_hint_waits_for_the_next_due_work() {
        let store = Store::open_in_memory(Default::default()).unwrap();
        let now = 100_000;
        let token = store.create_enrollment_token("hint", 3600, now).unwrap();
        let (worker, _) = store
            .register_worker(&token, "hint", "linux", "0.1.12", now)
            .unwrap();
        let hint = |at| store.replica_poll_hint(&worker, at).unwrap();
        // No Omicron account: only fingerprint refreshes.
        assert_eq!(hint(now), REPLICA_POLL_MAX_SECS);

        let id = "a".repeat(26);
        let poll = |connections: u8| ReplicaPoll {
            fingerprints: vec![SpoolFingerprint {
                account_id: id.clone(),
                measured_at: now,
                high: [Some(1), None, Some(1)],
                known_highwinds: true,
            }],
            ready: (connections > 0)
                .then(|| ReplicaCapacity {
                    account_id: id.clone(),
                    connections,
                })
                .into_iter()
                .collect(),
        };
        store.record_replica_poll(&worker, &poll(0), now).unwrap();
        assert_eq!(hint(now), 60, "account busy with a transfer");
        store.record_replica_poll(&worker, &poll(4), now).unwrap();
        assert_eq!(hint(now), REPLICA_POLL_MAX_SECS, "nothing due");

        {
            let c = store.conn.lock().unwrap();
            c.execute_batch(
                "INSERT INTO nzbs(id, provenance, state, size, xml_sha256, created_at)
                 VALUES ('n1', 'manual_import', 'complete', 0, '', 1);
                 INSERT INTO replica_checks(nzb_id, plan_at) VALUES ('n1', 100100);",
            )
            .unwrap();
        }
        assert_eq!(hint(now), 110, "first check in 100 s, plus materialization");
        assert_eq!(hint(now + 100), REPLICA_POLL_MIN_SECS, "check due now");
        {
            let c = store.conn.lock().unwrap();
            c.execute_batch(
                "UPDATE replica_checks SET plan_at = NULL;
                 INSERT INTO replica_shards(nzb_id, version, first_segment, segments, segment_count, bodies)
                 VALUES ('n1', 0, 0, x'00', 1, '[]');
                 INSERT INTO replica_tasks(shard_id, first_idx, end_idx, maintenance, due_at, available_at)
                 SELECT id, 0, 1, 0, 100050, 100050 FROM replica_shards;",
            )
            .unwrap();
        }
        assert_eq!(hint(now), 50, "a re-check becomes available in 50 s");
    }

    #[test]
    #[ignore = "10,000-NZB scheduling measurement"]
    fn benchmark_replica_schedule() {
        let store = Store::open_in_memory(Default::default()).unwrap();
        let now = 100_000;
        let token = store.create_enrollment_token("perf", 3600, now).unwrap();
        let (worker, _) = store
            .register_worker(&token, "perf", "linux", "0.1.12", now)
            .unwrap();
        let id = "a".repeat(26);
        store
            .record_replica_poll(
                &worker,
                &ReplicaPoll {
                    fingerprints: vec![SpoolFingerprint {
                        account_id: id.clone(),
                        measured_at: now,
                        high: [Some(1); 3],
                        known_highwinds: true,
                    }],
                    ready: vec![ReplicaCapacity {
                        account_id: id,
                        connections: 4,
                    }],
                },
                now,
            )
            .unwrap();
        {
            let c = store.conn.lock().unwrap();
            c.execute_batch(
                "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<10000)
                 INSERT INTO nzbs(id, provenance, state, size, xml_sha256, created_at)
                 SELECT CAST(i AS TEXT), 'manual_import', 'complete', 0, '', 1 FROM seq;
                 INSERT INTO replica_checks(nzb_id, plan_at) SELECT id, 100000 FROM nzbs;",
            )
            .unwrap();
        }
        let start = Instant::now();
        for _ in 0..1000 {
            assert_eq!(store.next_replica_plans(now, 16).unwrap().len(), 16);
        }
        let select_us = start.elapsed().as_micros() as f64 / 1000.0;
        let shard = ReplicaShard {
            first_segment: 0,
            count: 1,
            bodies: vec![],
            subset: None,
            data: pack_replica(&[ReplicaSegment {
                index: 0,
                message_id: "perf@mock.invalid".into(),
                body: None,
            }])
            .unwrap(),
        };
        let start = Instant::now();
        let plan = store.next_replica_plans(now, 1).unwrap().pop().unwrap();
        store.install_replica_plan(&plan, &[shard], now).unwrap();
        let installation_us = start.elapsed().as_micros();
        {
            let c = store.conn.lock().unwrap();
            c.execute_batch(
                "INSERT INTO replica_shards(nzb_id, version, first_segment, segments, segment_count, bodies)
                 SELECT n.id, 0, 0, (SELECT segments FROM replica_shards LIMIT 1), 1, '[]'
                 FROM nzbs n WHERE n.id != (SELECT nzb_id FROM replica_shards LIMIT 1);
                 INSERT INTO replica_tasks(shard_id, first_idx, end_idx, maintenance, due_at, available_at)
                 SELECT id, 0, 1, 0, 100000, 100000 FROM replica_shards WHERE id NOT IN (SELECT shard_id FROM replica_tasks);",
            ).unwrap();
        }
        let start = Instant::now();
        for _ in 0..1000 {
            let a = store
                .claim_replica(&worker, now)
                .unwrap()
                .unwrap()
                .assignment()
                .unwrap();
            store
                .report_replica(
                    &worker,
                    &ReplicaReport {
                        task_id: a.task_id,
                        lease_token: a.lease_token,
                        result: None,
                    },
                    now,
                )
                .unwrap();
        }
        let claim_us = start.elapsed().as_micros() as f64 / 1000.0;
        println!(
            "10,000 NZBs: select 16 due plans {select_us:.1} us; install one plan {installation_us} us; claim/encode/release {claim_us:.1} us"
        );
    }
}
