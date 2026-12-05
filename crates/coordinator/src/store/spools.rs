use super::{Store, StoreError};
use reborn_protocol::{FINGERPRINT_MAX_AGE, ReplicaPoll, SpoolFingerprint};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

pub(super) const OMICRON: &str = "omicron";
pub(crate) const FALLBACK: &str = "@coordinator";
/// A worker counts as online this long after its last poll: above the
/// longest poll interval (plus jitter and network delays).
pub(super) const ONLINE_SECS: i64 = reborn_protocol::REPLICA_POLL_MAX_SECS as i64 * 7 / 5;
const MAX_ACCOUNTS: usize = 5;
const REFERENCE_MAX_AGE: i64 = 7 * FINGERPRINT_MAX_AGE;

type Watermarks = [Option<u64>; 3];
type Rates = [Option<f64>; 3];

/// Articles per second each fingerprint group grows by when no rate has been
/// measured yet. Measured on the Highwinds spool on 2026-12-04 over 90 s:
/// boneless ~2 350/s, misc ~880/s, test ~320/s (same on three accounts).
/// With [`RATE_SLACK`] a first fingerprint still matches when the real
/// growth is 50 % off.
const DEFAULT_RATES: [f64; 3] = [2_350.0, 880.0, 320.0];
/// Measured rates above this are treated as bogus.
const MAX_RATE: f64 = 50_000.0;
/// Relative error allowed on the growth between two fingerprints (rates vary
/// over the day).
const RATE_SLACK: f64 = 0.5;

#[derive(Debug)]
struct Observation {
    worker: String,
    id: String,
    measured: i64,
    high: Watermarks,
    rates: Rates,
    known: bool,
    spool: String,
}

#[derive(Debug, Serialize)]
pub struct SpoolView {
    pub id: String,
    pub omicron: bool,
    pub online_workers: usize,
}

fn json<T: serde::de::DeserializeOwned>(s: &str) -> Result<T, StoreError> {
    serde_json::from_str(s).map_err(|e| StoreError::Invalid(format!("stored fingerprint: {e}")))
}

fn growth(current: &SpoolFingerprint, measured: i64, high: Watermarks, rates: Rates) -> Rates {
    let dt = current.measured_at - measured;
    std::array::from_fn(|i| {
        let instant = current.high[i]
            .zip(high[i])
            .filter(|_| dt >= 60)
            .and_then(|(new, prev)| new.checked_sub(prev))
            .map(|delta| (delta as f64 / dt as f64).min(MAX_RATE));
        match (instant, rates[i]) {
            (Some(current), Some(older)) => Some(0.5 * (current + older)),
            (Some(rate), None) | (None, Some(rate)) => Some(rate),
            (None, None) => None,
        }
    })
}

/// Same spool when the watermarks agree on at least two groups once `b` is
/// projected to `a`'s measurement time with the group's growth rate.
fn same_spool(a: &Observation, b: &Observation) -> bool {
    let dt = (a.measured - b.measured) as f64;
    let mut matched = 0;
    for i in 0..3 {
        if let (Some(ah), Some(bh)) = (a.high[i], b.high[i]) {
            let rate = match (a.rates[i], b.rates[i]) {
                (Some(a), Some(b)) => 0.5 * (a + b),
                (Some(r), None) | (None, Some(r)) => r,
                // No measured rate yet (first fingerprints).
                (None, None) => DEFAULT_RATES[i],
            };
            let expected = bh as f64 + rate * dt;
            let tolerance = 2_000_f64.max(rate * dt.abs() * RATE_SLACK);
            if (ah as f64 - expected).abs() > tolerance {
                return false;
            }
            matched += 1;
        }
    }
    matched >= 2
}

fn read_observations(c: &Connection, now: i64) -> Result<Vec<Observation>, StoreError> {
    let mut st = c.prepare(
        "SELECT f.worker_id, f.account_id, f.measured_at, f.high, f.rates, f.known, f.spool
         FROM replica_fingerprints f LEFT JOIN workers w ON w.id = f.worker_id
         WHERE f.measured_at >= ?1 AND (w.revoked = 0 OR f.worker_id = ?2)
         ORDER BY f.measured_at DESC, f.worker_id, f.account_id",
    )?;
    let rows = st.query_map(params![now - REFERENCE_MAX_AGE, FALLBACK], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get(5)?,
            r.get(6)?,
        ))
    })?;
    rows.map(|row| {
        let (worker, id, measured, high, rates, known, spool) = row?;
        Ok(Observation {
            worker,
            id,
            measured,
            high: json(&high)?,
            rates: json(&rates)?,
            known,
            spool,
        })
    })
    .collect()
}

fn cluster(c: &Connection, now: i64) -> Result<(), StoreError> {
    let all = read_observations(c, now)?;
    let anchors: Vec<_> = all.iter().filter(|o| o.known).collect();
    let mut others: Vec<(&Observation, String)> = Vec::new();
    let mut update = c.prepare(
        "UPDATE replica_fingerprints SET spool = ?3 WHERE worker_id = ?1 AND account_id = ?2",
    )?;
    for o in &all {
        let spool = if o.known || anchors.iter().any(|a| same_spool(o, a)) {
            OMICRON.to_string()
        } else if let Some((_, id)) = others.iter().find(|(a, _)| same_spool(o, a)) {
            id.clone()
        } else {
            let id = super::hash_token(&format!("{}:{}", o.worker, o.id));
            others.push((o, id.clone()));
            id
        };
        if spool != o.spool {
            update.execute(params![o.worker, o.id, spool])?;
        }
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    id.len() == 26
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || (b'2'..=b'7').contains(&c))
}

impl Store {
    pub fn record_replica_poll(
        &self,
        worker: &str,
        poll: &ReplicaPoll,
        now: i64,
    ) -> Result<(), StoreError> {
        if poll.fingerprints.len() > MAX_ACCOUNTS
            || poll.ready.len() > MAX_ACCOUNTS
            || poll.fingerprints.iter().any(|f| {
                !valid_id(&f.account_id)
                    || !(now - FINGERPRINT_MAX_AGE..=now + 300).contains(&f.measured_at)
                    || f.high.iter().flatten().any(|&v| v == 0)
                    || f.high.iter().flatten().count() < if f.known_highwinds { 1 } else { 2 }
            })
        {
            return Err(StoreError::Invalid("invalid spool fingerprint".into()));
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        // An in-flight probe may finish after the last fallback account was
        // deleted. Do not re-enable gating using that obsolete snapshot.
        if worker == FALLBACK && super::replica::load_accounts_conn(&tx)?.is_empty() {
            return Ok(());
        }
        tx.execute(
            "INSERT INTO replica_peers(worker_id, seen_at) VALUES (?1, ?2)
             ON CONFLICT(worker_id) DO UPDATE SET seen_at = excluded.seen_at",
            params![worker, now],
        )?;
        let mut changed = false;
        let old_rows = {
            let mut st = tx.prepare(
                "SELECT account_id, measured_at, high, rates, capacity
                 FROM replica_fingerprints WHERE worker_id = ?1",
            )?;
            st.query_map([worker], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, u8>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        for (id, ..) in &old_rows {
            if !poll.fingerprints.iter().any(|f| &f.account_id == id) {
                tx.execute(
                    "DELETE FROM replica_fingerprints WHERE worker_id = ?1 AND account_id = ?2",
                    params![worker, id],
                )?;
                changed = true;
            }
        }
        for f in &poll.fingerprints {
            let capacity = poll
                .ready
                .iter()
                .find(|r| r.account_id == f.account_id)
                .map_or(0, |r| r.connections.min(4));
            let old = old_rows.iter().find(|row| row.0 == f.account_id);
            if let Some((id, measured, _, _, old_capacity)) = old
                && *measured >= f.measured_at
            {
                if capacity != *old_capacity {
                    tx.execute(
                        "UPDATE replica_fingerprints SET capacity = ?3
                         WHERE worker_id = ?1 AND account_id = ?2",
                        params![worker, id, capacity],
                    )?;
                }
                continue;
            }
            let rates = if let Some((_, measured, high, rates, _)) = old {
                growth(f, *measured, json(high)?, json(rates)?)
            } else {
                [None; 3]
            };
            tx.execute(
                "INSERT INTO replica_fingerprints(worker_id, account_id, measured_at, high, rates, known, capacity)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(worker_id, account_id) DO UPDATE SET measured_at = excluded.measured_at,
                   high = excluded.high, rates = excluded.rates, known = excluded.known, capacity = excluded.capacity",
                params![worker, f.account_id, f.measured_at,
                    serde_json::to_string(&f.high).expect("watermarks"),
                    serde_json::to_string(&rates).expect("rates"), f.known_highwinds, capacity],
            )?;
            changed = true;
        }
        if changed {
            cluster(&tx, now)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn remove_replica_peer(
        c: &Connection,
        worker: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        if c.execute("DELETE FROM replica_peers WHERE worker_id = ?1", [worker])? > 0 {
            cluster(c, now)?;
        }
        Ok(())
    }

    pub fn replica_spools(&self, now: i64) -> Result<Vec<SpoolView>, StoreError> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT f.spool, f.worker_id, p.seen_at
             FROM replica_fingerprints f JOIN replica_peers p ON p.worker_id = f.worker_id
             LEFT JOIN workers w ON w.id = f.worker_id
             WHERE f.measured_at >= ?1 AND (w.revoked = 0 OR f.worker_id = ?2)",
        )?;
        let rows = st.query_map(params![now - FINGERPRINT_MAX_AGE, FALLBACK], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        let mut groups = BTreeMap::<String, HashSet<String>>::new();
        for row in rows {
            let (spool, worker, seen) = row?;
            let group = groups.entry(spool).or_default();
            if seen >= now - ONLINE_SECS && worker != FALLBACK {
                group.insert(worker);
            }
        }
        let mut spools: Vec<_> = groups
            .into_iter()
            .map(|(id, workers)| SpoolView {
                omicron: id == OMICRON,
                id,
                online_workers: workers.len(),
            })
            .collect();
        spools.sort_by_key(|s| (!s.omicron, std::cmp::Reverse(s.online_workers)));
        Ok(spools)
    }
}

/// Public gating uses a 24h capability window. Lease selection uses a much
/// shorter online window and the worker's currently advertised capacity.
pub(super) fn omicron_available(c: &Connection, now: i64) -> Result<bool, StoreError> {
    Ok(c.query_row(
        "SELECT 1 FROM replica_fingerprints f JOIN replica_peers p ON p.worker_id = f.worker_id
         LEFT JOIN workers w ON w.id = f.worker_id
         WHERE f.spool = ?1 AND f.measured_at >= ?2 AND p.seen_at >= ?2
           AND (w.revoked = 0 OR f.worker_id = ?3) LIMIT 1",
        params![OMICRON, now - FINGERPRINT_MAX_AGE, FALLBACK],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

pub(super) fn has_online_other(
    c: &Connection,
    now: i64,
    first: &str,
    second: &str,
    require_capacity: bool,
) -> Result<bool, StoreError> {
    Ok(c.query_row(
        "SELECT 1 FROM replica_fingerprints f JOIN replica_peers p ON p.worker_id = f.worker_id
         LEFT JOIN workers w ON w.id = f.worker_id
         WHERE f.spool = ?1 AND f.measured_at >= ?2 AND p.seen_at >= ?3
           AND (w.revoked = 0 OR (f.worker_id = ?6 AND ?7))
           AND (NOT ?7 OR f.capacity > 0) AND f.worker_id NOT IN (?4, ?5) LIMIT 1",
        params![
            OMICRON,
            now - FINGERPRINT_MAX_AGE,
            now - ONLINE_SECS,
            first,
            second,
            FALLBACK,
            require_capacity,
        ],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(measured: i64, high: Watermarks, rates: Rates) -> Observation {
        Observation {
            worker: "w".into(),
            id: "a".into(),
            measured,
            high,
            rates,
            known: false,
            spool: String::new(),
        }
    }

    /// Real watermarks of the Highwinds spool (2026-12-04) and their growth.
    const HW: Watermarks = [
        Some(169_936_851_580),
        Some(62_518_494_377),
        Some(28_467_488_505),
    ];
    const RATE: [f64; 3] = [2_353.0, 883.0, 320.0];

    fn later(secs: i64, drift: f64) -> Watermarks {
        std::array::from_fn(|i| HW[i].map(|h| h + (RATE[i] * drift * secs as f64) as u64))
    }

    #[test]
    fn a_reseller_measured_hours_later_joins_without_measured_rates() {
        let anchor = obs(0, HW, [None; 3]);
        for hours in [0, 1, 6, 12, 24] {
            let secs = hours * 3600;
            // Growth up to 30 % above or below the average.
            for drift in [0.7, 1.0, 1.3] {
                let r = obs(secs, later(secs, drift), [None; 3]);
                assert!(same_spool(&r, &anchor), "{hours} h, drift {drift}");
                assert!(
                    same_spool(&anchor, &r),
                    "{hours} h, drift {drift} (reverse)"
                );
            }
        }
    }

    #[test]
    fn measured_rates_tighten_the_match() {
        let rates = RATE.map(Some);
        let anchor = obs(0, HW, rates);
        let r = obs(6 * 3600, later(6 * 3600, 1.1), rates);
        assert!(same_spool(&r, &anchor));
    }

    #[test]
    fn another_backbone_does_not_match() {
        let anchor = obs(0, HW, [None; 3]);
        // Unrelated numbering, even if one group happens to be close.
        let other = obs(
            3600,
            [
                Some(4_123_456_789),
                Some(62_521_675_177),
                Some(9_876_543_210),
            ],
            [None; 3],
        );
        assert!(!same_spool(&other, &anchor));
        // A whole day of growth too much on every group.
        let ahead = obs(0, later(86_400, 1.0), [None; 3]);
        assert!(!same_spool(&ahead, &anchor));
    }
}
