//! Self-hosted coordinator. Manages links, the job queue, leases, workers,
//! NZB storage and the catalog. It never downloads or posts content and never
//! receives worker credentials.

pub mod admin_ui;
pub mod api;
pub mod external_nzb;
pub mod identify;
pub mod media;
pub mod newznab;
pub mod nzb_storage;
pub mod par2_repair;
pub mod public_keys;
pub mod replica;
pub mod stats_report;
pub mod store;
pub mod telegram;
pub mod tmdb;

use std::sync::Arc;
use std::time::Duration;

/// Periodically expires abandoned leases (workers that stopped responding).
pub fn spawn_reaper(store: store::Store, every: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let n = api::now();
            match store.run(move |s| s.reap_expired(n)).await {
                Ok(0) => {}
                Ok(k) => tracing::info!(expired = k, "requeued jobs with expired leases"),
                Err(e) => tracing::error!(error = %e, "reaper failed"),
            }
            match store.run(move |s| s.start_retry_round(n)).await {
                Ok(0) => {}
                Ok(k) => tracing::info!(jobs = k, "queue done; retrying failed links"),
                Err(e) => tracing::error!(error = %e, "retry round failed"),
            }
        }
    })
}

/// Background database upkeep: every 10 minutes the WAL is checkpointed and
/// truncated; every 6 hours (first run 10 minutes after start) the history
/// nothing reads any more is pruned (see `store::retention`) and the planner
/// statistics are refreshed.
pub fn spawn_maintenance(store: store::Store) -> tokio::task::JoinHandle<()> {
    const TICK: Duration = Duration::from_secs(600);
    const PRUNE_EVERY: u32 = 36;
    tokio::spawn(async move {
        let mut tick = 0u32;
        loop {
            tokio::time::sleep(TICK).await;
            if tick.is_multiple_of(PRUNE_EVERY) {
                prune_history(
                    &store,
                    PRUNE_WINDOW,
                    PRUNE_MAX_PER_PASS,
                    Duration::from_millis(100),
                )
                .await;
                if let Err(e) = store.run(|s| s.optimize()).await {
                    tracing::warn!(error = %e, "PRAGMA optimize failed");
                }
            }
            tick = tick.wrapping_add(1);
            match store.run(|s| s.checkpoint()).await {
                Ok((busy, frames, done)) if busy != 0 || frames != done => {
                    tracing::info!(
                        busy,
                        frames,
                        done,
                        "WAL checkpoint incomplete (a reader held it)"
                    )
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "WAL checkpoint failed"),
            }
        }
    })
}

/// Rows per retention step: small enough that a step on a spinning disk
/// holds the writer for a fraction of a second.
pub const PRUNE_WINDOW: i64 = 2000;

/// At most this many rows per table and pass (every 6 hours), so a large
/// backlog (the first pass after years of history, or a table that grew
/// unexpectedly) is spread over several passes instead of one long burst
/// of writes on a spinning disk. The next pass starts over and goes on.
pub const PRUNE_MAX_PER_PASS: usize = 200_000;

/// One retention sweep over every pruned table, pausing between steps so
/// claims and heartbeats get the writer, and moving on to the next table
/// once `max_rows` rows of one were deleted. Returns the rows deleted per
/// table.
pub async fn prune_history(
    store: &store::Store,
    window: i64,
    max_rows: usize,
    pause: Duration,
) -> Vec<(store::Pruned, usize)> {
    let mut out = Vec::new();
    for kind in store::Pruned::ALL {
        let mut cursor = match store.run(move |s| s.prune_start(kind)).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(table = kind.table(), error = %e, "retention: no start");
                continue;
            }
        };
        let mut total = 0usize;
        loop {
            let now = api::now();
            match store
                .run(move |s| s.prune_step(kind, cursor, window, now))
                .await
            {
                Ok(step) => {
                    total += step.deleted;
                    match step.next {
                        Some(n) if total < max_rows => cursor = n,
                        Some(_) => {
                            tracing::info!(
                                table = kind.table(),
                                deleted = total,
                                "retention: pass limit reached, the rest goes next pass"
                            );
                            break;
                        }
                        None => break,
                    }
                }
                Err(e) => {
                    tracing::warn!(table = kind.table(), error = %e, "retention step failed");
                    break;
                }
            }
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
        }
        if total > 0 {
            tracing::info!(
                table = kind.table(),
                deleted = total,
                "retention: pruned history"
            );
        }
        out.push((kind, total));
    }
    out
}

/// Serves the API on `listener` until the future is dropped.
pub async fn serve(listener: tokio::net::TcpListener, state: api::Shared) -> std::io::Result<()> {
    let app = api::router(Arc::clone(&state));
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
}
