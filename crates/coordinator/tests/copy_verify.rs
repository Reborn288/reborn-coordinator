//! Copy verification: the coordinator copies the staging file into the
//! central account, downloads that copy and compares its SHA-256 and size
//! with the catalog row.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use reborn_coordinator::copy_verify::verify_reported_copies;
use reborn_coordinator::onefichier::OneFichier;
use reborn_coordinator::store::{CopyReport, QueueSettings, Store};
use reborn_providers::net_guard::NetPolicy;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const T0: i64 = 1_800_000_000;
const KEY: &str = "test-key";

type Blobs = Arc<Mutex<HashMap<String, Vec<u8>>>>;

#[derive(Clone)]
struct Mock {
    blobs: Blobs,
    base: String,
    cp_calls: Arc<Mutex<usize>>,
    cp_fail: Arc<AtomicBool>,
}

fn id_of(url: &str) -> String {
    url.strip_prefix("https://1fichier.com/?")
        .unwrap_or(url)
        .to_string()
}

async fn cp(
    State(m): State<Mock>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if auth != format!("Bearer {KEY}") {
        return Err(StatusCode::UNAUTHORIZED);
    }
    *m.cp_calls.lock().unwrap() += 1;
    if m.cp_fail.load(Ordering::Relaxed) {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let from = body["urls"][0].as_str().unwrap_or("").to_string();
    let to = format!("https://1fichier.com/?central{}", id_of(&from));
    Ok(Json(serde_json::json!({
        "status": "OK",
        "copied": 1,
        "urls": [{ "from_url": from, "to_url": to }],
    })))
}

async fn get_token(
    State(m): State<Mock>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let url = body["url"].as_str().unwrap_or("");
    let id = id_of(url);
    if !m.blobs.lock().unwrap().contains_key(&id) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(serde_json::json!({
        "url": format!("{}/blob/{id}", m.base),
    })))
}

async fn rm(Json(_): Json<serde_json::Value>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "OK", "removed": 1 }))
}

async fn blob(State(m): State<Mock>, Path(id): Path<String>) -> Result<Vec<u8>, StatusCode> {
    m.blobs
        .lock()
        .unwrap()
        .get(&id)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)
}

fn hex_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
}

fn nzb_xml(id: &str, publish_name: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;{publish_name}&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{id}@x</segment></segments></file></nzb>"#
    )
}

/// A local upload with `sha256` and `size`; returns its catalog_files id.
fn local_upload(
    store: &Store,
    worker: &str,
    nzbs: &std::path::Path,
    sha256: &str,
    size: i64,
) -> i64 {
    let req = reborn_protocol::LocalPublicationRequest {
        title: "Origen".into(),
        metadata: Some(reborn_protocol::LocalMediaMetadata {
            kind: reborn_protocol::LocalMediaKind::Movie,
            tmdb_id: Some(27205),
            tvdb_id: None,
            season: None,
            episodes: vec![],
            audio_languages: vec!["spa".into()],
            quality: None,
        }),
        nzb_xml: nzb_xml("job-a", "job-a.mkv"),
        manifest: reborn_protocol::LocalPublicationManifest {
            format: "reborn-manifest/1".into(),
            job_id: "job-a".into(),
            created_at: T0,
            files: vec![reborn_protocol::LocalPublicationFile {
                publish_name: "job-a.mkv".into(),
                original_name: "job-a.mkv".into(),
                path: vec!["source".into()],
                size: size as u64,
                sha256: sha256.to_string(),
                sample_hash: None,
                media_info: None,
            }],
        },
        confidence: reborn_protocol::LocalPublicationConfidence::Unverified,
    };
    store
        .publish_local(worker, &req, nzbs, T0)
        .expect("publish");
    store.catalog(None, None, 50).expect("catalog")[0].id
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    worker: String,
    nzbs: std::path::PathBuf,
}

fn setup() -> Fixture {
    let dir = tempfile::tempdir().expect("tmp");
    let store = Store::open(&dir.path().join("coord.db"), QueueSettings::default()).expect("open");
    let tok = store.create_enrollment_token("t", 3600, T0).expect("tok");
    let (worker, _) = store
        .register_worker(&tok, "worker-1", "linux", "0.1.22", T0)
        .expect("worker");
    let nzbs = dir.path().join("nzbs");
    Fixture {
        _dir: dir,
        store,
        worker,
        nzbs,
    }
}

async fn start_mock(blobs: Vec<(&str, Vec<u8>)>, fail: bool) -> (String, Arc<Mutex<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let map: HashMap<String, Vec<u8>> =
        blobs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    let cp_calls = Arc::new(Mutex::new(0usize));
    let app = Router::new()
        .route("/v1/file/cp.cgi", post(cp))
        .route("/v1/download/get_token.cgi", post(get_token))
        .route("/v1/file/rm.cgi", post(rm))
        .route("/blob/{id}", get(blob))
        .with_state(Mock {
            blobs: Arc::new(Mutex::new(map)),
            base: base.clone(),
            cp_calls: Arc::clone(&cp_calls),
            cp_fail: Arc::new(AtomicBool::new(fail)),
        });
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (base, cp_calls)
}

fn reported_task(f: &Fixture, content: &[u8]) -> i64 {
    let sha = hex_sha256(content);
    let cf = local_upload(&f.store, &f.worker, &f.nzbs, &sha, content.len() as i64);
    f.store.enqueue_copy(cf, T0).expect("enqueue");
    let lease = f
        .store
        .claim_copy(&f.worker, T0)
        .expect("claim")
        .expect("lease");
    let report = CopyReport {
        staging_url: "https://1fichier.com/?stage1".into(),
        remove_code: "rm".into(),
        size: content.len() as i64,
        whirlpool: "wh".into(),
    };
    f.store
        .report_copy(&f.worker, lease.task_id, &lease.lease_token, &report, T0)
        .expect("report");
    lease.task_id
}

#[tokio::test]
async fn verifies_a_reported_copy() {
    let f = setup();
    let content = b"0123456789".to_vec();
    let task_id = reported_task(&f, &content);

    let (base, cp_calls) = start_mock(
        vec![
            ("stage1", content.clone()),
            ("centralstage1", content.clone()),
        ],
        false,
    )
    .await;
    let client = OneFichier::with_base(KEY.into(), NetPolicy::LOCAL_TESTING, format!("{base}/v1"))
        .expect("client");
    let done = verify_reported_copies(&f.store, &client, 10, T0 + 5)
        .await
        .expect("verify");
    assert_eq!(done, 1);
    assert_eq!(*cp_calls.lock().unwrap(), 1);

    let tasks = f.store.list_copy_tasks().expect("list");
    assert_eq!(tasks[0].id, task_id);
    assert_eq!(tasks[0].state, "done");
    assert_eq!(
        tasks[0].central_url.as_deref(),
        Some("https://1fichier.com/?centralstage1")
    );
}

#[tokio::test]
async fn a_different_copy_fails_verification() {
    let f = setup();
    let content = b"0123456789".to_vec();
    reported_task(&f, &content);

    // The central copy holds other bytes of the same size.
    let (base, _) = start_mock(
        vec![
            ("stage1", content.clone()),
            ("centralstage1", b"9999999999".to_vec()),
        ],
        false,
    )
    .await;
    let client = OneFichier::with_base(KEY.into(), NetPolicy::LOCAL_TESTING, format!("{base}/v1"))
        .expect("client");
    let done = verify_reported_copies(&f.store, &client, 10, T0 + 5)
        .await
        .expect("verify");
    assert_eq!(done, 0);

    let tasks = f.store.list_copy_tasks().expect("list");
    assert_eq!(tasks[0].state, "pending", "a mismatch spends one attempt");
    assert_eq!(tasks[0].attempts, 1);
    assert!(tasks[0].central_url.is_none());
}

#[tokio::test]
async fn a_transient_failure_keeps_the_task_reported() {
    let f = setup();
    let content = b"0123456789".to_vec();
    reported_task(&f, &content);

    let (base, cp_calls) = start_mock(
        vec![
            ("stage1", content.clone()),
            ("centralstage1", content.clone()),
        ],
        true,
    )
    .await;
    let client = OneFichier::with_base(KEY.into(), NetPolicy::LOCAL_TESTING, format!("{base}/v1"))
        .expect("client");
    let done = verify_reported_copies(&f.store, &client, 10, T0 + 5)
        .await
        .expect("verify");
    assert_eq!(done, 0);
    let tasks = f.store.list_copy_tasks().expect("list");
    assert_eq!(tasks[0].state, "reported");
    assert_eq!(tasks[0].attempts, 0);

    // Not tried again before the backoff.
    let done = verify_reported_copies(&f.store, &client, 10, T0 + 6)
        .await
        .expect("verify");
    assert_eq!(done, 0);
    assert_eq!(*cp_calls.lock().unwrap(), 1);
}
