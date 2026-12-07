//! Prepare timed Omicron checks and run the coordinator's optional fallback.
//! Plans and leases are durable. Disk, compression and NNTP work happen
//! outside the SQLite connection lock.

use crate::store::{FALLBACK, ReplicaAccount, ReplicaPlan, ReplicaShard, Store, StoreError};
use reborn_nntp::{NntpConnection, NntpError};
use reborn_nzb::Nzb;
use reborn_protocol::{
    FINGERPRINT_MAX_AGE, REPLICA_BODY_LIMIT, REPLICA_TASK_SIZE, ReplicaBody, ReplicaCapacity,
    ReplicaPoll, ReplicaReport, ReplicaSegment, SpoolFingerprint, decode_replica, pack_replica,
};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PROBE_MESSAGE_ID: &str = "reborn-probe-nonexistent@probe.invalid";
const NETWORK_TIMEOUT: Duration = Duration::from_secs(118);
const POLL: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Serialize)]
pub struct TestAccountResult {
    pub connected: bool,
    pub authenticated: bool,
    pub stat_ok: bool,
    pub latency_ms: u64,
}

pub async fn test_account_connection(
    account: &ReplicaAccount,
) -> Result<TestAccountResult, NntpError> {
    let started = Instant::now();
    let mut conn = NntpConnection::connect(&account.to_nntp_config()).await?;
    let authenticated = conn.info.authenticated;
    conn.stat(PROBE_MESSAGE_ID).await?;
    conn.quit().await;
    Ok(TestAccountResult {
        connected: true,
        authenticated,
        stat_ok: true,
        latency_ms: started.elapsed().as_millis() as u64,
    })
}

/// Floyd's algorithm samples without replacement using O(count) memory.
pub(crate) fn pick_random_indices(len: usize, count: usize) -> BTreeSet<usize> {
    let mut selected = BTreeSet::new();
    for max in len.saturating_sub(count)..len {
        let v = u64::from_le_bytes(reborn_core::ids::random_bytes()) % (max as u64 + 1);
        if !selected.insert(v as usize) {
            selected.insert(max);
        }
    }
    selected
}

pub fn prepare_shards(nzb: Nzb, maintenance: bool) -> std::io::Result<Vec<ReplicaShard>> {
    let mut offset = 0;
    let mut order = Vec::new();
    for file in &nzb.files {
        let bytes = file.segments.iter().map(|seg| seg.bytes).sum::<u64>();
        order.push((bytes, offset, &file.segments));
        offset += file.segments.len();
    }
    let total = offset;
    let mut body_indices = BTreeSet::new();
    let maintenance_indices = if maintenance {
        pick_random_indices(total, 32)
    } else {
        order.sort_unstable_by_key(|(bytes, start, _)| (std::cmp::Reverse(*bytes), *start));
        for (_, start, segments) in order {
            if let Some((i, _)) = segments.iter().enumerate().min_by_key(|(_, s)| s.number) {
                body_indices.insert(start + i);
            }
            if body_indices.len() < REPLICA_BODY_LIMIT
                && let Some((i, _)) = segments.iter().enumerate().max_by_key(|(_, s)| s.number)
            {
                body_indices.insert(start + i);
            }
            if body_indices.len() == REPLICA_BODY_LIMIT {
                break;
            }
        }
        let remaining = (REPLICA_BODY_LIMIT - body_indices.len()).min(6);
        let extras: Vec<_> = pick_random_indices(total - body_indices.len(), remaining)
            .into_iter()
            .map(|rank| {
                let mut index = rank;
                for &skip in &body_indices {
                    if skip > index {
                        break;
                    }
                    index += 1;
                }
                index
            })
            .collect();
        body_indices.extend(extras);
        BTreeSet::new()
    };

    let mut segments = Vec::with_capacity(total.min(REPLICA_TASK_SIZE));
    let mut shards = Vec::new();
    let mut absolute = 0;
    for (file, entry) in nzb.files.into_iter().enumerate() {
        let total = entry.segments.len() as u32;
        for seg in entry.segments {
            let at = absolute;
            absolute += 1;
            if maintenance && !maintenance_indices.contains(&at) {
                continue;
            }
            let body = body_indices.contains(&at).then_some(ReplicaBody {
                file: file as u32,
                part: seg.number,
                total,
                nzb_bytes: seg.bytes,
            });
            segments.push(ReplicaSegment {
                index: if maintenance {
                    at as u32
                } else {
                    segments.len() as u32
                },
                message_id: seg.message_id,
                body,
            });
            if segments.len() == REPLICA_TASK_SIZE {
                shards.push(pack_shard(at + 1 - segments.len(), &segments, false)?);
                segments.clear();
            }
        }
    }
    if !segments.is_empty() {
        let first = if maintenance {
            0
        } else {
            absolute - segments.len()
        };
        shards.push(pack_shard(first, &segments, maintenance)?);
    }
    Ok(shards)
}

fn pack_shard(
    first_segment: usize,
    segments: &[ReplicaSegment],
    maintenance: bool,
) -> std::io::Result<ReplicaShard> {
    Ok(ReplicaShard {
        first_segment,
        count: segments.len(),
        data: pack_replica(segments)?,
        subset: maintenance.then(|| segments.iter().map(|s| s.index).collect()),
        bodies: segments
            .iter()
            .filter(|s| s.body.is_some())
            .map(|s| s.index)
            .collect(),
    })
}

pub async fn materialize(
    store: &Store,
    dir: &Path,
    plan: &ReplicaPlan,
    now: i64,
) -> Result<(), StoreError> {
    let dir = dir.to_path_buf();
    let id = plan.nzb_id.clone();
    let maintenance = plan.maintenance;
    let shards = tokio::task::spawn_blocking(move || {
        let path = crate::nzb_storage::stored_path(&dir, &id);
        let stored = std::fs::read(path).map_err(|e| e.to_string())?;
        let xml = crate::nzb_storage::decode(&stored, reborn_protocol::MAX_NZB_BYTES)
            .map_err(|e| e.to_string())?;
        let nzb = Nzb::parse(&xml).map_err(|e| e.to_string())?;
        let map = serde_json::to_string(&crate::par2_repair::RepairMap::from_nzb(&nzb))
            .map_err(|e| e.to_string())?;
        let shards = prepare_shards(nzb, maintenance).map_err(|e| e.to_string())?;
        Ok::<_, String>((shards, map))
    })
    .await
    .map_err(|e| StoreError::Invalid(e.to_string()))?
    .map_err(StoreError::Invalid)?;
    let (shards, map) = shards;
    let plan = plan.clone();
    store
        .run(move |s| {
            s.set_replica_repair_map(&plan.nzb_id, &map)?;
            s.install_replica_plan(&plan, &shards, now)
        })
        .await?;
    Ok(())
}

async fn plan_checks(store: Store, dir: PathBuf, wake: Arc<tokio::sync::Notify>) {
    loop {
        let now = reborn_core::now_unix();
        match store.run(move |s| s.next_replica_plans(now, 16)).await {
            Ok(plans) => {
                for plan in plans {
                    if let Err(e) = materialize(&store, &dir, &plan, now).await {
                        tracing::warn!(nzb = %plan.nzb_id, error = %reborn_core::redact(&e.to_string()), "replica planning failed");
                        let _ = store.run(move |s| s.delay_replica_plan(&plan, now)).await;
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "replica queue lookup failed"),
        }
        if let Err(e) = store.run(move |s| s.resolve_replica_audits(now)).await {
            tracing::warn!(error = %e, "replica audit scheduling failed");
        }
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(POLL) => {}
        }
    }
}

struct FallbackAccount {
    id: String,
    saved: ReplicaAccount,
    fingerprint: Option<SpoolFingerprint>,
    retry_at: i64,
}

impl FallbackAccount {
    fn same_config(&self, account: &ReplicaAccount) -> bool {
        self.saved.host == account.host
            && self.saved.port == account.port
            && self.saved.tls == account.tls
            && self.saved.username == account.username
            && self.saved.password.as_ref().map(|p| p.expose())
                == account.password.as_ref().map(|p| p.expose())
    }
}

async fn serve_fallback(store: Store) {
    let mut cached = HashMap::<String, FallbackAccount>::new();
    loop {
        let now = reborn_core::now_unix();
        if let Ok(accounts) = store.run(|s| s.replica_accounts()).await {
            cached.retain(|label, _| accounts.iter().any(|a| &a.label == label));
            let had_accounts = !accounts.is_empty();
            for account in accounts {
                let entry =
                    cached
                        .entry(account.label.clone())
                        .or_insert_with(|| FallbackAccount {
                            id: reborn_core::ids::random_name_id(),
                            saved: account.clone(),
                            fingerprint: None,
                            retry_at: 0,
                        });
                if !entry.same_config(&account) {
                    entry.fingerprint = None;
                    entry.retry_at = 0;
                }
                entry.saved = account;
                if entry.retry_at <= now
                    && entry
                        .fingerprint
                        .as_ref()
                        .is_none_or(|f| f.measured_at <= now - FINGERPRINT_MAX_AGE)
                {
                    let cfg = entry.saved.to_nntp_config();
                    let probe = reborn_nntp::replica::fingerprint(&cfg, entry.id.clone());
                    match tokio::time::timeout(Duration::from_secs(8), probe).await {
                        Ok(Ok(fingerprint)) => entry.fingerprint = Some(fingerprint),
                        _ => entry.retry_at = now + 300,
                    }
                }
            }
            if had_accounts && let Err(e) = fallback_tick(&store, &mut cached).await {
                tracing::warn!(error = %reborn_core::redact(&e.to_string()), "replica fallback failed");
            }
        }
        // One task at a time across the fallback accounts. Worker leases
        // continue independently even during a slow fallback check.
        tokio::time::sleep(POLL).await;
    }
}

async fn fallback_tick(
    store: &Store,
    cached: &mut HashMap<String, FallbackAccount>,
) -> Result<(), StoreError> {
    let now = reborn_core::now_unix();
    let mut poll = ReplicaPoll::default();
    for account in cached.values() {
        if let Some(f) = &account.fingerprint
            && f.measured_at > now - FINGERPRINT_MAX_AGE
        {
            poll.fingerprints.push(f.clone());
            if account.retry_at <= now {
                poll.ready.push(ReplicaCapacity {
                    account_id: f.account_id.clone(),
                    connections: account.saved.connections.min(4) as u8,
                });
            }
        }
    }
    let assign = store
        .run(move |s| {
            s.record_replica_poll(FALLBACK, &poll, now)?;
            s.claim_replica(FALLBACK, now)
        })
        .await?;
    let Some(lease) = assign else {
        return Ok(());
    };
    let Some(account) = cached.values_mut().find(|a| a.id == lease.account_id) else {
        return Ok(());
    };
    let assignment = tokio::task::spawn_blocking(move || lease.assignment())
        .await
        .map_err(|e| StoreError::Invalid(e.to_string()))??;
    let segments =
        decode_replica(&assignment.segments).map_err(|e| StoreError::Invalid(e.to_string()))?;
    let result = tokio::time::timeout(
        NETWORK_TIMEOUT,
        reborn_nntp::replica::check(
            &account.saved.to_nntp_config(),
            segments,
            account.saved.connections,
        ),
    )
    .await
    .ok()
    .and_then(Result::ok);
    if result.is_none() {
        account.retry_at = reborn_core::now_unix() + 120;
    }
    let report = ReplicaReport {
        task_id: assignment.task_id,
        lease_token: assignment.lease_token,
        result,
    };
    store
        .run(move |s| s.report_replica(FALLBACK, &report, reborn_core::now_unix()))
        .await
}

pub fn spawn_checker(
    store: Store,
    dir: PathBuf,
    wake: Arc<tokio::sync::Notify>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // The fallback polls independently. A notification from a worker
        // should always wake the planner, even while the fallback is busy.
        tokio::join!(plan_checks(store.clone(), dir, wake), serve_fallback(store),);
    })
}
