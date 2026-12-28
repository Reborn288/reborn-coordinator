//! Self-hosted coordinator. Manages links, the job queue, leases, workers,
//! NZB storage and the catalog. It never downloads or posts content and never
//! receives worker credentials.

pub mod admin_ui;
pub mod advert;
pub mod api;
pub mod bots;
pub mod copy_verify;
pub mod external_nzb;
pub mod identify;
pub mod media;
pub mod newznab;
pub mod nzb_storage;
pub mod onefichier;
pub mod par2_repair;
pub mod public_keys;
pub mod replica;
pub mod stats_report;
pub mod store;
pub mod telegram;
pub mod tmdb;
pub mod uploader_catalog;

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

/// Background database upkeep: every 6 hours (first run 10 minutes after
/// start) the history nothing reads any more is pruned, a little at a time
/// (see `store::retention`).
pub fn spawn_maintenance(store: store::Store) -> tokio::task::JoinHandle<()> {
    const FIRST: Duration = Duration::from_secs(600);
    const EVERY: Duration = Duration::from_secs(6 * 60 * 60);
    tokio::spawn(async move {
        tokio::time::sleep(FIRST).await;
        loop {
            prune_history(
                &store,
                PRUNE_WINDOW,
                PRUNE_MAX_PER_PASS,
                Duration::from_millis(300),
            )
            .await;
            tokio::time::sleep(EVERY).await;
        }
    })
}

/// Rows per slimming step (see `store::slim`).
pub const SLIM_STEP: i64 = 2000;

/// Slims `catalog.db` in the background, a few minutes after start: moves
/// its old audit trail to `history.db`, then rewrites technical sheets
/// written in full. Small steps with pauses, so claims and heartbeats get
/// the writer. Fills the catalog search index afterwards to avoid concurrent
/// backfills on the same writer.
pub fn spawn_slim(store: store::Store) -> tokio::task::JoinHandle<()> {
    const FIRST: Duration = Duration::from_secs(300);
    tokio::spawn(async move {
        tokio::time::sleep(FIRST).await;
        slim_catalog(&store, SLIM_STEP, Duration::from_millis(300)).await;
        let mut indexed = 0;
        loop {
            match store.run(|s| s.fill_catalog_search_step(SLIM_STEP)).await {
                Ok(Some(n)) if n > 0 => indexed += n,
                Ok(Some(_)) => {
                    tracing::info!(indexed, "catalog search index ready");
                    break;
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "catalog search backfill batch failed");
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        catalog_facets(&store, FACETS_STEP, Duration::from_millis(300)).await;
    })
}

/// NZBs per step of the uploaders' catalogue filters (see
/// `store::uploader_browse`): small, as each reads its files.
pub const FACETS_STEP: i64 = 500;

/// Fills the filter rows of the uploaders' «Catálogo» tab, then keeps them
/// current: NZBs whose files changed are recomputed every few seconds.
/// Never returns.
pub async fn catalog_facets(store: &store::Store, step: i64, pause: Duration) {
    let mut indexed = 0;
    loop {
        match store.run(move |s| s.fill_catalog_facets_step(step)).await {
            Ok(Some(n)) => indexed += n,
            Ok(None) => {
                if indexed > 0 {
                    tracing::info!(indexed, "uploader catalogue filters ready");
                }
                break;
            }
            Err(e) => {
                tracing::warn!(error = %e, "uploader catalogue filters batch failed");
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        }
        // Changes made meanwhile, so a long backfill does not leave them stale.
        if let Err(e) = store.run(move |s| s.refresh_catalog_facets(step)).await {
            tracing::warn!(error = %e, "uploader catalogue filters refresh failed");
        }
        tokio::time::sleep(pause).await;
    }
    loop {
        match store.run(move |s| s.refresh_catalog_facets(step)).await {
            Ok(n) if n as i64 >= step => {
                tokio::time::sleep(pause).await;
                continue;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "uploader catalogue filters refresh failed"),
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Removes the debrid adverts already in the catalog and requeues their
/// jobs (see `store::advert_purge`), a few minutes after start, in small
/// steps with pauses so claims and heartbeats get the writer. Runs once:
/// later starts find the walk done.
pub fn spawn_advert_purge(
    store: store::Store,
    nzb_dir: std::path::PathBuf,
) -> tokio::task::JoinHandle<()> {
    const FIRST: Duration = Duration::from_secs(240);
    tokio::spawn(async move {
        tokio::time::sleep(FIRST).await;
        purge_adverts(&store, &nzb_dir, SLIM_STEP, Duration::from_millis(300)).await;
    })
}

/// Runs the advert purge to the end. Returns (checked, removed, requeued).
pub async fn purge_adverts(
    store: &store::Store,
    nzb_dir: &std::path::Path,
    step: i64,
    pause: Duration,
) -> (usize, usize, usize) {
    let (mut checked, mut removed, mut requeued) = (0, 0, 0);
    loop {
        let now = api::now();
        match store.run(move |s| s.advert_purge_step(step, now)).await {
            Ok(Some(st)) => {
                checked += st.checked;
                removed += st.removed.len();
                requeued += st.requeued.len();
                if !st.removed.is_empty() {
                    tracing::warn!(
                        removed = st.removed.len(),
                        requeued = st.requeued.len(),
                        "advert purge: removed debrid adverts from the catalog"
                    );
                }
                for nzb in st.removed_nzbs {
                    let _ =
                        tokio::fs::remove_file(nzb_dir.join(nzb_storage::file_name(&nzb))).await;
                }
            }
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(error = %e, "advert purge step failed");
                return (checked, removed, requeued);
            }
        }
        tokio::time::sleep(pause).await;
    }
    if checked > 0 {
        tracing::info!(checked, removed, requeued, "advert purge done");
    }
    (checked, removed, requeued)
}

/// Runs both slimming jobs to the end. Returns (events moved, sheets seen).
pub async fn slim_catalog(store: &store::Store, step: i64, pause: Duration) -> (usize, usize) {
    let mut moved = 0;
    loop {
        match store.run(move |s| s.move_catalog_events_step(step)).await {
            Ok(Some(n)) => moved += n,
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(error = %e, "slim: moving catalog events failed");
                return (moved, 0);
            }
        }
        tokio::time::sleep(pause).await;
    }
    if moved > 0 {
        tracing::info!(moved, "slim: catalog events moved to history.db");
    }
    let mut seen = 0;
    loop {
        match store.run(move |s| s.compact_media_info_step(step)).await {
            Ok(Some(n)) => seen += n,
            Ok(None) => break,
            Err(e) => {
                tracing::warn!(error = %e, "slim: compacting technical sheets failed");
                return (moved, seen);
            }
        }
        tokio::time::sleep(pause).await;
    }
    if seen > 0 {
        tracing::info!(seen, "slim: technical sheets compacted");
    }
    (moved, seen)
}

/// Right after start, repairs what an interrupted write across the
/// database files may have left (see `store::Store::reconcile`) and deletes
/// the files of the NZBs it removed.
pub fn spawn_reconcile(
    store: store::Store,
    nzb_dir: std::path::PathBuf,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let now = api::now();
        match store.run(move |s| s.reconcile(now)).await {
            Ok(r) => {
                if r != store::split::Reconciled::default() {
                    tracing::warn!(
                        orphan_nzbs = r.orphan_nzbs.len(),
                        lost_jobs = ?r.lost_jobs,
                        lost_receipts = r.lost_receipts,
                        "reconcile: repaired an interrupted write"
                    );
                }
                for nzb in r.orphan_nzbs {
                    let _ =
                        tokio::fs::remove_file(nzb_dir.join(nzb_storage::file_name(&nzb))).await;
                }
            }
            Err(e) => tracing::warn!(error = %e, "reconcile failed"),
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
