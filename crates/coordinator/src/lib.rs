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

/// Serves the API on `listener` until the future is dropped.
pub async fn serve(listener: tokio::net::TcpListener, state: api::Shared) -> std::io::Result<()> {
    let app = api::router(Arc::clone(&state));
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
}
