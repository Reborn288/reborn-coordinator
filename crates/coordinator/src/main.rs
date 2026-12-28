//! `reborn-coordinator` — configuration via environment (see .env.example):
//!
//! * `REBORN_COORD_DATA` — data directory (database + NZB files), default `./data`
//! * `REBORN_COORD_BIND` — listen address, default `127.0.0.1:8080`
//! * `REBORN_ADMIN_PASSWORD` or `REBORN_ADMIN_PASSWORD_FILE` — required, ≥ 12 chars
//! * `REBORN_SECURE_COOKIES` — `true` (default) when served through HTTPS
//! * `REBORN_TRUST_PROXY` — `true` to honour X-Forwarded-For from the reverse proxy
//! * `REBORN_LEASE_SECS`, `REBORN_MAX_ATTEMPTS` — queue tuning

use reborn_coordinator::{
    api, serve, spawn_advert_purge, spawn_maintenance, spawn_reaper, spawn_reconcile, spawn_slim,
    store,
};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

fn env_bool(k: &str, default: bool) -> bool {
    std::env::var(k)
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        .unwrap_or(default)
}

fn read_secret(name: &str) -> Option<String> {
    if let Ok(v) = std::env::var(name) {
        return Some(v);
    }
    let path = std::env::var(format!("{name}_FILE")).ok()?;
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim_end_matches(['\r', '\n']).to_string())
}

/// `reborn-coordinator healthcheck`: GET /healthz on the configured port
/// (the runtime image has no shell or curl).
async fn healthcheck() -> i32 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let bind = std::env::var("REBORN_COORD_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let port = bind.rsplit(':').next().unwrap_or("8080");
    let Ok(Ok(mut s)) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")),
    )
    .await
    else {
        return 1;
    };
    if s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await
        .is_err()
    {
        return 1;
    }
    let mut buf = vec![0u8; 256];
    match tokio::time::timeout(std::time::Duration::from_secs(3), s.read(&mut buf)).await {
        Ok(Ok(n))
            if buf[..n].starts_with(b"HTTP/1.1 200") || buf[..n].starts_with(b"HTTP/1.0 200") =>
        {
            0
        }
        _ => 1,
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [command] if command == "--version" || command == "-V" => {
            println!("reborn-coordinator {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [command] if command == "healthcheck" => std::process::exit(healthcheck().await),
        [command] if command == "enqueue-external-nzbs" => external_nzb_command(None, false),
        [command] if command == "import-nzb-worker-links" => external_nzb_command(None, true),
        [command, guid] if command == "external-nzb-status" => external_nzb_command(Some(guid), false),
        [command, catalog] if command == "import-meta" => import_meta_command(catalog),
        [command, copy] if command == "split-copy" => split_copy_command(copy),
        [command, kind] if command == "reset-unavailable" => reset_unavailable_command(kind, false),
        [command, kind, apply] if command == "reset-unavailable" && apply == "--apply" => {
            reset_unavailable_command(kind, true)
        }
        [] => run_server().await,
        _ => Err("expected --version, healthcheck, enqueue-external-nzbs, import-nzb-worker-links, \
                  external-nzb-status GUID, import-meta CATALOG.db, split-copy COPY/coordinator.db, or reset-unavailable movie|series [--apply]"
            .into()),
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var("REBORN_COORD_DATA").unwrap_or_else(|_| "./data".into()))
}

/// The store of a running (or stopped) coordinator, for the commands. Only
/// the server splits an old single-file database: a command run before it
/// would split it while the old server still writes there.
fn open_store() -> Result<store::Store, String> {
    let data = data_dir();
    if !data.join("queue.db").is_file() {
        return Err(if data.join("coordinator.db").is_file() {
            "the database is not split yet: start the coordinator once first".into()
        } else {
            "coordinator database not found".into()
        });
    }
    store::Store::open(
        &data.join("coordinator.db"),
        store::QueueSettings::default(),
    )
    .map_err(|e| e.to_string())
}

fn print_json(v: &impl serde::Serialize) -> Result<(), String> {
    serde_json::to_writer(std::io::stdout().lock(), v).map_err(|e| e.to_string())?;
    println!();
    Ok(())
}

/// `reborn-coordinator import-meta CATALOG.db`: release dates, categories
/// and genres from a catalog database (`pelis`/`series` tables), read-only.
fn import_meta_command(catalog: &str) -> Result<(), String> {
    let catalog = PathBuf::from(catalog);
    if !catalog.is_file() {
        return Err("catalog database not found".into());
    }
    let report = open_store()?
        .import_catalog_meta(&catalog, api::now())
        .map_err(|e| e.to_string())?;
    print_json(&report)
}

/// `reborn-coordinator split-copy COPY/coordinator.db`: splits a copy of the
/// single-file database into queue.db, catalog.db and history.db next to it,
/// as the first start of the server would, and reports how long it took.
/// To rehearse the split; it refuses the data directory of this coordinator.
fn split_copy_command(copy: &str) -> Result<(), String> {
    let copy = PathBuf::from(copy);
    if !copy.is_file() {
        return Err("database copy not found".into());
    }
    let canon = |p: &std::path::Path| p.canonicalize().ok();
    if canon(&copy) == canon(&data_dir().join("coordinator.db")) {
        return Err("that is the live database: split-copy only works on a copy".into());
    }
    let layout = store::split::Layout::beside(&copy);
    for p in [&layout.queue, &layout.catalog, &layout.history] {
        if p.exists() {
            return Err(format!("{} already exists", p.display()));
        }
    }
    let report = store::split::split_legacy(&layout, api::now()).map_err(|e| e.to_string())?;
    print_json(&serde_json::json!({
        "millis": report.millis as u64,
        "tables": report.tables,
    }))
}

/// `reborn-coordinator reset-unavailable movie|series [--apply]`: jobs whose
/// link was reported down go back to the queue as new. Without `--apply`
/// it only counts them.
fn reset_unavailable_command(kind: &str, apply: bool) -> Result<(), String> {
    let kind =
        reborn_coordinator::media::Kind::parse(kind).ok_or("kind must be movie or series")?;
    let report = open_store()?
        .reset_unavailable(kind, apply, api::now())
        .map_err(|e| e.to_string())?;
    print_json(&report)
}

fn external_nzb_command(guid: Option<&str>, as_worker_links: bool) -> Result<(), String> {
    let store = open_store()?;
    let output = if let Some(guid) = guid {
        serde_json::to_value(store.external_nzb_job(guid).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?
    } else {
        const MAX_BYTES: usize = 2 * 1024 * 1024;
        let mut bytes = Vec::new();
        std::io::stdin()
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > MAX_BYTES {
            return Err("batch exceeds 2 MiB".into());
        }
        let batch: store::ExternalNzbBatch =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if as_worker_links {
            let report = store
                .import_external_nzb_links(&batch.items, api::now())
                .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())?
        } else {
            let jobs = store
                .enqueue_external_nzbs(&batch.items, api::now())
                .map_err(|e| e.to_string())?;
            serde_json::json!({ "jobs": jobs })
        }
    };
    serde_json::to_writer(std::io::stdout().lock(), &output).map_err(|e| e.to_string())?;
    println!();
    Ok(())
}

async fn run_server() -> Result<(), String> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("REBORN_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    run().await
}

async fn run() -> Result<(), String> {
    let data = data_dir();
    std::fs::create_dir_all(&data).map_err(|e| format!("data dir: {e}"))?;
    let pw = read_secret("REBORN_ADMIN_PASSWORD")
        .ok_or("REBORN_ADMIN_PASSWORD (or _FILE) is required")?;
    if pw.chars().count() < 12 {
        return Err("admin password must have at least 12 characters".into());
    }
    let settings = store::QueueSettings {
        lease_secs: std::env::var("REBORN_LEASE_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300),
        heartbeat_secs: 60,
        max_attempts: std::env::var("REBORN_MAX_ATTEMPTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5),
    };
    if settings.lease_secs < (settings.heartbeat_secs as i64) * 3 {
        return Err(format!(
            "REBORN_LEASE_SECS must be at least {} (3 × the {} s heartbeat)",
            settings.heartbeat_secs * 3,
            settings.heartbeat_secs
        ));
    }
    let st =
        store::Store::open(&data.join("coordinator.db"), settings).map_err(|e| e.to_string())?;
    // Kept between restarts, so sessions outlive them while the password is
    // the same.
    let salt = st.admin_salt().map_err(|e| e.to_string())?;
    // Indexers (optional): JSON array in a mounted secret file, kept apart
    // from the database. [{"name","api_url","api_key","priority",...}]
    let indexers = match std::env::var("REBORN_INDEXERS_FILE") {
        Ok(path) => {
            let raw = std::fs::read(&path).map_err(|e| format!("REBORN_INDEXERS_FILE: {e}"))?;
            let cfgs: Vec<reborn_indexers::IndexerConfig> =
                serde_json::from_slice(&raw).map_err(|e| format!("REBORN_INDEXERS_FILE: {e}"))?;
            cfgs.into_iter()
                .map(|c| {
                    reborn_indexers::NewznabClient::new(
                        c,
                        reborn_providers::net_guard::NetPolicy::STRICT,
                    )
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        }
        Err(_) => vec![],
    };
    tracing::info!(indexers = indexers.len(), "search providers configured");
    let state = api::state_with_indexers(
        st.clone(),
        api::AppConfig {
            nzb_dir: data.join("nzb"),
            admin_password_hash: api::hash_password(&salt, &pw),
            admin_salt: salt,
            secure_cookies: env_bool("REBORN_SECURE_COOKIES", true),
            trust_proxy: env_bool("REBORN_TRUST_PROXY", false),
            offline_after_secs: 300,
            recommended: Default::default(),
            telegram: Default::default(),
        },
        indexers,
    );
    drop(pw);
    let _nzb_worker = if env_bool("REBORN_EXTERNAL_NZB_AUTO", true) {
        let queue = reborn_coordinator::external_nzb::ExternalNzbRunner::new(
            state.clone(),
            "https://nzbindex.com/"
                .parse()
                .expect("static NZBIndex URL"),
            reborn_providers::net_guard::NetPolicy::STRICT,
        )?;
        Some(queue.spawn())
    } else {
        None
    };
    let _tmdb = api::spawn_tmdb_filler(&state);
    let _replica = api::spawn_replica_checker(&state);
    let _stats = api::spawn_stats_report(&state);
    let _copy = api::spawn_copy_verifier(&state);
    let _bots = state.bots.as_ref().map(|b| b.spawn());
    let _api_key_usage = api::spawn_api_key_usage_flush(&state);
    let _updater = state
        .updater
        .spawn_auto_loop(|| true, tokio_util::sync::CancellationToken::new());
    spawn_reconcile(st.clone(), data.join("nzb"));
    spawn_maintenance(st.clone());
    spawn_slim(st.clone());
    spawn_advert_purge(st.clone(), data.join("nzb"));
    spawn_reaper(st, Duration::from_secs(15));
    let bind = std::env::var("REBORN_COORD_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("bind {bind}: {e}"))?;
    tracing::info!(%bind, "coordinator listening");
    serve(listener, state).await.map_err(|e| e.to_string())
}
