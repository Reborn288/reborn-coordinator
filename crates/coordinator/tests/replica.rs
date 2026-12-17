//! Distributed replica tests using only the in-process coordinator and MockNntp.

use reborn_coordinator::media::{Kind, MediaMeta};
use reborn_coordinator::replica::{materialize, prepare_shards};
use reborn_coordinator::store::{QueueSettings, Store, StoreError};
use reborn_coordinator::{api, serve};
use reborn_nzb::{Nzb, NzbFile, Segment};
use reborn_protocol::*;
use reborn_testkit::nntp_server::{MockNntp, MockNntpConfig, StoredArticle};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

const ADMIN_PW: &str = "correct horse battery staple";
const ACCOUNT_SECRET_A: &str = "super-secret-nntp-pass-alpha";
const ACCOUNT_SECRET_B: &str = "super-secret-nntp-pass-bravo";

/// Encodes one valid yEnc multipart segment and returns `(body, decoded_len)`.
fn encode_segment(
    file_name: &str,
    part: u32,
    total: u32,
    file_size: u64,
    offset: u64,
    data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    let hdr = reborn_yenc::PartHeader {
        name: file_name,
        part,
        total,
        file_size,
        offset,
        file_crc32: None,
        line_len: 128,
    };
    reborn_yenc::encode_part(data, &hdr, &mut out).unwrap();
    out
}

/// Inserts a valid multipart file into `mock` (skipping any 1-based part in
/// `omit_parts`) and returns its `NzbFile`.
fn populate_file(
    mock: &MockNntp,
    prefix: &str,
    file_name: &str,
    parts: u32,
    part_len: usize,
    omit_parts: &[u32],
) -> NzbFile {
    let file_size = (parts as u64) * (part_len as u64);
    let mut segments = Vec::with_capacity(parts as usize);
    let mut arts = mock.state.articles.lock().unwrap();
    for p in 1..=parts {
        let msg_id = format!("{prefix}-p{p}@mock.invalid");
        let offset = u64::from(p - 1) * (part_len as u64);
        let payload: Vec<u8> = (0..part_len)
            .map(|i| ((p as usize * 31 + i) & 0xff) as u8)
            .collect();
        let body = encode_segment(file_name, p, parts, file_size, offset, &payload);
        let bytes = body.len() as u64;
        if !omit_parts.contains(&p) {
            arts.insert(
                msg_id.clone(),
                StoredArticle {
                    headers: format!(
                        "From: poster@mock.invalid\r\nNewsgroups: alt.binaries.test\r\nSubject: \"{file_name}\" yEnc ({p}/{parts})\r\nMessage-ID: <{msg_id}>"
                    ),
                    body: Some(body),
                    part_crc32: None,
                    part_offset: Some(offset),
                    part_len: Some(part_len as u64),
                },
            );
        }
        segments.push(Segment {
            number: p,
            bytes,
            message_id: msg_id,
        });
    }
    NzbFile {
        poster: "poster@mock.invalid".into(),
        date: 1_700_000_000,
        subject: format!("\"{file_name}\" yEnc (1/{parts})"),
        groups: vec!["alt.binaries.test".into()],
        segments,
    }
}

fn nzb_xml_for(files: Vec<NzbFile>) -> String {
    Nzb {
        meta: vec![],
        files,
    }
    .to_xml()
    .unwrap()
}

/// Completes a job on `store` and returns `(job_id, nzb_id)`.
#[allow(clippy::too_many_arguments)]
fn complete_job(
    store: &Store,
    nzb_dir: &std::path::Path,
    worker_id: &str,
    link: &str,
    file_name: &str,
    size: u64,
    xml: String,
    meta: Option<MediaMeta>,
    verification: Option<UploadVerification>,
    now: i64,
) -> (String, String) {
    if let Some(m) = meta {
        let line = match m.kind {
            Kind::Movie => format!("{},{link},0,{},\"{}\"", m.tmdb_id, m.quality, m.audio),
            Kind::Series => format!(
                "{},{},{},{link},0,{},\"{}\"",
                m.tmdb_id,
                m.season.unwrap_or(1),
                m.episode.unwrap_or(1),
                m.quality,
                m.audio
            ),
        };
        let rep = store.import_typed(&line, m.kind, now).unwrap();
        assert_eq!(rep.added, 1, "import failed: {rep:?}");
    } else {
        let rep = store.import_links(link, 0, now).unwrap();
        assert_eq!(rep.added, 1);
    }
    let claimed = store.claim(worker_id, now).unwrap().expect("job claimed");
    let a = claimed.assignment;
    let req = CompleteRequest {
        assignment_id: a.assignment_id,
        lease_token: a.lease_token,
        nzb_xml: xml,
        files: vec![CompletedFile {
            original_name: file_name.into(),
            publish_name: file_name.into(),
            size,
            sha256: "a".repeat(64),
            sample_hash: None,
            original_path: vec![],
            media_info: None,
        }],
        source_id: None,
        bytes_downloaded: size,
        bytes_uploaded: size,
        verification,
    };
    let nzb_id = store.complete(worker_id, &req, nzb_dir, now).unwrap();
    (a.job_id, nzb_id)
}

fn register_worker(store: &Store, now: i64) -> String {
    let tok = store.create_enrollment_token("w1", 3600, now).unwrap();
    store
        .register_worker(&tok, "worker-1", "linux", "0.1.12", now)
        .unwrap()
        .0
}

struct AdminClient {
    base: String,
    http: reqwest::Client,
    cookie: String,
    csrf: String,
    /// Key of the public API.
    api_key: String,
    state: api::Shared,
    _dir: tempfile::TempDir,
    _task: tokio::task::JoinHandle<()>,
}

impl AdminClient {
    async fn start() -> Self {
        reborn_core::tls::install_default_provider();
        let dir = tempfile::tempdir().unwrap();
        let nzb_dir = dir.path().join("nzb");
        let st = Store::open(&dir.path().join("coord.db"), QueueSettings::default()).unwrap();
        let (_, api_key) = st
            .create_api_key(
                &reborn_coordinator::store::ApiKeyInput {
                    name: "tests".into(),
                    can_search: true,
                    can_get: true,
                    per_minute: None,
                    grabs_per_day: None,
                    disabled: false,
                    note: None,
                },
                1,
            )
            .unwrap();
        let salt = [9u8; 16];
        let state = api::state(
            st,
            api::AppConfig {
                nzb_dir,
                admin_password_hash: api::hash_password(&salt, ADMIN_PW),
                admin_salt: salt,
                secure_cookies: false,
                trust_proxy: false,
                offline_after_secs: 300,
                recommended: Default::default(),
                telegram: Default::default(),
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let st_srv = Arc::clone(&state);
        let task = tokio::spawn(async move {
            let _ = serve(listener, st_srv).await;
        });
        let http = reqwest::Client::new();
        let r = http
            .post(format!("{base}/api/v1/admin/login"))
            .json(&json!({ "password": ADMIN_PW }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let cookie = r
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|s| s.split(';').next().map(String::from))
            .unwrap();
        let body: Value = r.json().await.unwrap();
        let csrf = body["csrf"].as_str().unwrap().to_string();
        Self {
            base,
            http,
            cookie,
            csrf,
            api_key,
            state,
            _dir: dir,
            _task: task,
        }
    }

    async fn get_admin(&self, path: &str) -> Value {
        let r = self
            .http
            .get(format!("{}/api/v1/admin{path}", self.base))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "GET {path}");
        let text = r.text().await.unwrap();
        assert!(
            !text.contains(ACCOUNT_SECRET_A) && !text.contains(ACCOUNT_SECRET_B),
            "password leaked in GET {path}: {text}"
        );
        serde_json::from_str(&text).unwrap()
    }

    async fn post_admin(&self, path: &str, body: Value) -> reqwest::Response {
        self.http
            .post(format!("{}/api/v1/admin{path}", self.base))
            .header("cookie", &self.cookie)
            .header("x-csrf-token", &self.csrf)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn delete_admin(&self, path: &str) -> reqwest::Response {
        self.http
            .delete(format!("{}/api/v1/admin{path}", self.base))
            .header("cookie", &self.cookie)
            .header("x-csrf-token", &self.csrf)
            .send()
            .await
            .unwrap()
    }

    async fn newznab(&self, query: &str) -> (u16, String) {
        let r = self
            .http
            .get(format!("{}/api?{query}&apikey={}", self.base, self.api_key))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
}

const HIGHWINDS: [Option<u64>; 3] = [Some(36_851_580), Some(62_518_494_377), Some(28_467_488_505)];
const OTHER: [Option<u64>; 3] = [
    Some(4_000_000_000),
    Some(12_000_000_000),
    Some(80_000_000_000),
];

fn fp(id: &str, high: [Option<u64>; 3], known: bool, at: i64) -> SpoolFingerprint {
    SpoolFingerprint {
        account_id: id.into(),
        measured_at: at,
        high,
        known_highwinds: known,
    }
}

fn poll(store: &Store, worker: &str, f: &SpoolFingerprint, capacity: u8, now: i64) {
    store
        .record_replica_poll(
            worker,
            &ReplicaPoll {
                fingerprints: vec![f.clone()],
                ready: vec![ReplicaCapacity {
                    account_id: f.account_id.clone(),
                    connections: capacity,
                }],
            },
            now,
        )
        .unwrap();
}

fn lease(store: &Store, worker: &str, at: i64) -> ReplicaAssignment {
    store
        .claim_replica(worker, at)
        .unwrap()
        .expect("replica lease")
        .assignment()
        .unwrap()
}

fn reply(store: &Store, worker: &str, a: &ReplicaAssignment, data: ReplicaResult, at: i64) {
    store.report_replica(worker, &report(a, data), at).unwrap();
}

fn report(a: &ReplicaAssignment, data: ReplicaResult) -> ReplicaReport {
    ReplicaReport {
        task_id: a.task_id,
        lease_token: a.lease_token.clone(),
        result: Some(data),
    }
}

fn verdict(a: &ReplicaAssignment, lost: &[u32]) -> ReplicaResult {
    ReplicaResult {
        missing: lost.into(),
        samples: decode_replica(&a.segments)
            .unwrap()
            .iter()
            .filter(|s| s.body.is_some())
            .map(|s| ReplicaSample {
                index: s.index,
                status: if lost.contains(&s.index) {
                    ReplicaBodyStatus::Missing
                } else {
                    ReplicaBodyStatus::Ok
                },
            })
            .collect(),
        elapsed_ms: 10,
    }
}

fn fixture_xml(parts: u32) -> String {
    nzb_xml_for(vec![NzbFile {
        poster: "poster@mock.invalid".into(),
        date: 1,
        subject: "\"video.mkv\"".into(),
        groups: vec!["alt.binaries.test".into()],
        segments: (1..=parts)
            .map(|p| Segment {
                number: p,
                bytes: 64,
                message_id: format!("msg-{p}@mock.invalid"),
            })
            .collect(),
    }])
}

async fn plan_next(store: &Store, dir: &std::path::Path, at: i64) {
    let plans = store.next_replica_plans(at, 10).unwrap();
    assert_eq!(plans.len(), 1);
    materialize(store, dir, &plans[0], at).await.unwrap();
}

fn status(store: &Store, id: &str) -> String {
    store.nzb_replica_summaries(&[id.into()]).unwrap()[id]
        .status
        .clone()
}

fn mock_config(m: &MockNntp) -> reborn_nntp::NntpConfig {
    reborn_nntp::NntpConfig::new("127.0.0.1", m.addr.port(), false)
        .with_credentials("user", reborn_core::Secret::new("pass"))
}

#[test]
fn uses_two_overlapping_groups_and_learns_growth_for_resellers() {
    let store = Store::open_in_memory(Default::default()).unwrap();
    let t = 100_000;
    let seed = register_worker(&store, t);
    let reseller = register_worker(&store, t);
    let different = register_worker(&store, t);
    let overlap = register_worker(&store, t);
    let account = "aaaaaaaaaaaaaaaaaaaaaaaaaa";
    poll(&store, &seed, &fp(account, HIGHWINDS, true, t), 4, t);
    let later = HIGHWINDS.map(|v| v.map(|h| h + 30_000));
    poll(
        &store,
        &seed,
        &fp(account, later, true, t + 300),
        4,
        t + 300,
    );
    let mut reseller_high = later.map(|v| v.map(|h| h + 60_000));
    reseller_high[1] = None;
    poll(
        &store,
        &reseller,
        &fp(account, reseller_high, false, t + 900),
        4,
        t + 900,
    );
    poll(
        &store,
        &different,
        &fp(account, OTHER, false, t + 900),
        4,
        t + 900,
    );
    let mut almost = reseller_high;
    almost[2] = OTHER[2];
    poll(
        &store,
        &overlap,
        &fp(account, almost, false, t + 900),
        4,
        t + 900,
    );
    poll(
        &store,
        &seed,
        &fp(account, later, true, t + 300),
        4,
        t + 900,
    );
    let spools = store.replica_spools(t + 900).unwrap();
    assert_eq!(spools.len(), 3);
    assert!(spools[0].omicron);
    assert_eq!(spools[0].online_workers, 2);
    assert_eq!(spools[1].online_workers, 1);
}

#[tokio::test]
async fn splits_on_capacity_and_expired_leases_are_fenced() {
    let store = Store::open_in_memory(Default::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = 100_000;
    let id = store
        .import_nzb(
            &fixture_xml(20_001),
            "manual_import",
            None,
            "probable",
            dir.path(),
            t,
        )
        .unwrap();
    let one = register_worker(&store, t);
    let four = register_worker(&store, t);
    let other = register_worker(&store, t);
    let a = fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, t);
    poll(&store, &one, &a, 1, t + 3600);
    poll(&store, &four, &a, 4, t + 3600);
    poll(
        &store,
        &other,
        &fp(&a.account_id, OTHER, false, t),
        4,
        t + 3600,
    );
    assert!(store.next_replica_plans(t + 3599, 1).unwrap().is_empty());
    plan_next(&store, dir.path(), t + 3600).await;
    assert_eq!(store.replica_stats(t + 3600).unwrap().queued_tasks, 2);
    let small = lease(&store, &one, t + 3600);
    assert_eq!(decode_replica(&small.segments).unwrap().len(), 5_000);
    assert_eq!(store.replica_stats(t + 3600).unwrap().queued_tasks, 2);
    assert!(store.claim_replica(&one, t + 3601).unwrap().is_none());
    assert!(store.claim_replica(&other, t + 3601).unwrap().is_none());
    let last = lease(&store, &four, t + 3600);
    assert_eq!(decode_replica(&last.segments).unwrap().len(), 1);
    let at = small.lease_expires_at;
    poll(&store, &four, &a, 4, at);
    let remainder = lease(&store, &four, at);
    assert_eq!(decode_replica(&remainder.segments).unwrap().len(), 15_000);
    reply(&store, &four, &remainder, verdict(&remainder, &[]), at);
    // Expiration authorizes a different worker to process the same slice.
    let reassigned = lease(&store, &four, at);
    assert_eq!(small.task_id, reassigned.task_id);
    assert_ne!(small.lease_token, reassigned.lease_token);
    assert!(matches!(
        store.report_replica(&one, &report(&small, verdict(&small, &[])), at),
        Err(StoreError::LeaseInvalid)
    ));
    assert_eq!(status(&store, &id), "pending");
}

#[tokio::test]
async fn retries_only_missing_or_corrupt_segments_and_requeues_at_24_hours() {
    let store = Store::open_in_memory(Default::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mock = MockNntp::start(Default::default()).await;
    let t = 100_000;
    let worker = register_worker(&store, t);
    let file = populate_file(&mock, "retry", "video.mkv", 3, 64, &[2]);
    // The last part exists but the yEnc body is corrupt.
    {
        let mut articles = mock.state.articles.lock().unwrap();
        let body = articles
            .get_mut(&file.segments[2].message_id)
            .unwrap()
            .body
            .as_mut()
            .unwrap();
        let crc = body.windows(7).rposition(|w| w == b"pcrc32=").unwrap() + 7;
        body[crc] = if body[crc] == b'0' { b'1' } else { b'0' };
    }
    let (job, id) = complete_job(
        &store,
        dir.path(),
        &worker,
        "https://hoster.example/retry",
        "video.mkv",
        3 * 64,
        nzb_xml_for(vec![file]),
        None,
        Some(UploadVerification {
            checked: 3,
            cross_server: true,
            ..Default::default()
        }),
        t,
    );
    let mut f = fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, t);
    poll(&store, &worker, &f, 4, t + 3600);
    plan_next(&store, dir.path(), t + 3600).await;
    for hours in [1, 3, 6, 12, 24] {
        let now = t + hours * 3600;
        f.measured_at = now - 1;
        poll(&store, &worker, &f, 4, now);
        assert!(store.claim_replica(&worker, now - 1).unwrap().is_none());
        let a = lease(&store, &worker, now);
        let segments = decode_replica(&a.segments).unwrap();
        assert_eq!(segments.len(), if hours == 1 { 3 } else { 2 });
        if hours > 1 {
            assert_eq!(
                segments.iter().map(|s| s.index).collect::<Vec<_>>(),
                vec![1, 2]
            );
        }
        let result = reborn_nntp::replica::check(&mock_config(&mock), segments, 4)
            .await
            .unwrap();
        assert_eq!(result.missing, vec![1]);
        assert!(
            result
                .samples
                .iter()
                .any(|s| s.index == 2 && s.status == ReplicaBodyStatus::Corrupt)
        );
        reply(&store, &worker, &a, result, now);
        assert_eq!(
            status(&store, &id),
            if hours == 24 {
                "unavailable"
            } else {
                "incomplete"
            }
        );
    }
    assert!(
        store
            .claim_with_replica(&worker, t + 86_400, false, true, false, false)
            .unwrap()
            .is_none()
    );
    let assignment = store
        .claim(&worker, t + 86_400)
        .unwrap()
        .unwrap()
        .assignment;
    assert_eq!(assignment.job_id, job);
    assert_eq!(assignment.replica_generation, 1);
    assert!(!store.public_nzb_visible_at(&id, t + 86_400).unwrap());
    let stats = store.replica_stats(t + 86_400).unwrap();
    assert_eq!((stats.unavailable, stats.unavailable_replaced), (1, 0));

    // The new upload of the same job turns the lost NZB into history.
    let again = populate_file(&mock, "retry-again", "video.mkv", 3, 64, &[]);
    let req = CompleteRequest {
        assignment_id: assignment.assignment_id,
        lease_token: assignment.lease_token,
        nzb_xml: nzb_xml_for(vec![again]),
        files: vec![CompletedFile {
            original_name: "video.mkv".into(),
            publish_name: "video.mkv".into(),
            size: 3 * 64,
            sha256: "b".repeat(64),
            sample_hash: None,
            original_path: vec![],
            media_info: None,
        }],
        source_id: None,
        bytes_downloaded: 3 * 64,
        bytes_uploaded: 3 * 64,
        verification: None,
    };
    let replacement = store
        .complete(&worker, &req, dir.path(), t + 86_500)
        .unwrap();
    assert_ne!(replacement, id);
    let stats = store.replica_stats(t + 86_500).unwrap();
    assert_eq!((stats.unavailable, stats.unavailable_replaced), (1, 1));
}

#[tokio::test]
async fn closed_rounds_drop_their_segment_lists_and_the_next_round_rebuilds_them() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("c.db");
    let store = Store::open(&db, Default::default()).unwrap();
    let shards = || -> i64 {
        reborn_coordinator::store::split::connect(&db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM replica_shards", [], |r| r.get(0))
            .unwrap()
    };
    let t = 100_000;
    let id = store
        .import_nzb(
            &fixture_xml(3),
            "manual_import",
            None,
            "probable",
            dir.path(),
            t,
        )
        .unwrap();
    let worker = register_worker(&store, t);
    let mut f = fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, t);
    poll(&store, &worker, &f, 4, t + 3600);
    plan_next(&store, dir.path(), t + 3600).await;
    assert_eq!(shards(), 1, "an open round keeps its segment list");
    let a = lease(&store, &worker, t + 3600);
    reply(&store, &worker, &a, verdict(&a, &[]), t + 3600);
    assert_eq!(status(&store, &id), "verified");
    assert_eq!(shards(), 0, "a closed round drops its segment list");
    assert_eq!(store.replica_stats(t + 3600).unwrap().verified, 1);
    // A late duplicate of the accepted report is still acknowledged.
    reply(&store, &worker, &a, verdict(&a, &[]), t + 3601);

    // Daily maintenance rebuilds the list from the stored NZB file.
    let next = t + 3600 + 86_400;
    f.measured_at = next;
    poll(&store, &worker, &f, 4, next);
    plan_next(&store, dir.path(), next).await;
    assert_eq!(shards(), 1);
    let m = lease(&store, &worker, next);
    assert!(!decode_replica(&m.segments).unwrap().is_empty());
    reply(&store, &worker, &m, verdict(&m, &[]), next);
    assert_eq!(status(&store, &id), "verified");
    assert_eq!(shards(), 0);
}

#[tokio::test]
async fn cross_check_disagreement_goes_to_an_independent_third_checker() {
    let store = Store::open_in_memory(Default::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = 100_000;
    let at = t + 3600;
    let workers: Vec<_> = (0..3).map(|_| register_worker(&store, t)).collect();
    let id = store
        .import_nzb(
            &fixture_xml(2),
            "manual_import",
            None,
            "probable",
            dir.path(),
            t,
        )
        .unwrap();
    let f = fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, t);
    for worker in &workers {
        poll(&store, worker, &f, 4, at);
    }
    plan_next(&store, dir.path(), at).await;
    let first = lease(&store, &workers[0], at);
    let good = verdict(&first, &[]);
    reply(&store, &workers[0], &first, good.clone(), at);
    reply(&store, &workers[0], &first, good, at);
    assert!(store.claim_replica(&workers[0], at).unwrap().is_none());
    let audit = lease(&store, &workers[1], at);
    assert_eq!(decode_replica(&audit.segments).unwrap().len(), 2);
    reply(&store, &workers[1], &audit, verdict(&audit, &[0]), at);
    assert_eq!(status(&store, &id), "pending");
    assert!(store.claim_replica(&workers[0], at).unwrap().is_none());
    assert!(store.claim_replica(&workers[1], at).unwrap().is_none());
    let tie = lease(&store, &workers[2], at);
    assert_eq!(decode_replica(&tie.segments).unwrap().len(), 1);
    reply(&store, &workers[2], &tie, verdict(&tie, &[]), at);
    let s = &store
        .nzb_replica_summaries(std::slice::from_ref(&id))
        .unwrap()[&id];
    assert_eq!(s.status, "verified");
    assert_eq!(s.checks.len(), 3);
    assert_eq!(s.segments_present, 2);

    let tomorrow = at + 86_400;
    poll(
        &store,
        &workers[0],
        &fp(&f.account_id, HIGHWINDS, true, tomorrow),
        4,
        tomorrow,
    );
    plan_next(&store, dir.path(), tomorrow).await;
    let maintenance = lease(&store, &workers[0], tomorrow);
    assert!(
        decode_replica(&maintenance.segments)
            .unwrap()
            .iter()
            .all(|s| s.body.is_none())
    );
    reply(
        &store,
        &workers[0],
        &maintenance,
        verdict(&maintenance, &[0]),
        tomorrow,
    );
    // A loss found by a maintenance sample is not final: the NZB stays
    // published and a full round checks every segment (no PAR2 here, so the
    // loss cannot be repaired and the full round gives it up).
    assert_eq!(status(&store, &id), "verified");
    plan_next(&store, dir.path(), tomorrow).await;
    let full = lease(&store, &workers[0], tomorrow);
    assert_eq!(decode_replica(&full.segments).unwrap().len(), 2);
    reply(&store, &workers[0], &full, verdict(&full, &[0]), tomorrow);
    assert_eq!(status(&store, &id), "unavailable");
}

/// A manual import (no job to publish again): a 40-part MKV, its PAR2 index
/// and one volume with 10 recovery blocks.
fn manual_with_par2() -> String {
    let file = |name: &str, parts: u32| NzbFile {
        poster: "poster@mock.invalid".into(),
        date: 1,
        subject: format!("\"{name}\""),
        groups: vec!["alt.binaries.test".into()],
        segments: (1..=parts)
            .map(|p| Segment {
                number: p,
                bytes: 64,
                message_id: format!("{name}-{p}@mock.invalid"),
            })
            .collect(),
    };
    nzb_xml_for(vec![
        file("video.mkv", 40),
        file("video.par2", 1),
        file("video.vol00+10.par2", 11),
    ])
}

/// Runs the first round and every retry of the replication window, losing
/// `lost` (absolute indices) each time; returns the status after 24 hours.
async fn close_window_losing(lost: &[u32]) -> (Store, String, tempfile::TempDir, i64) {
    let store = Store::open_in_memory(Default::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = 100_000;
    let worker = register_worker(&store, t);
    let id = store
        .import_nzb(
            &manual_with_par2(),
            "manual_import",
            None,
            "probable",
            dir.path(),
            t,
        )
        .unwrap();
    let mut f = fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, t);
    poll(&store, &worker, &f, 4, t + 3600);
    plan_next(&store, dir.path(), t + 3600).await;
    for hours in [1, 3, 6, 12, 24] {
        let now = t + hours * 3600;
        f.measured_at = now - 1;
        poll(&store, &worker, &f, 4, now);
        let a = lease(&store, &worker, now);
        let segments = decode_replica(&a.segments).unwrap();
        if hours > 1 {
            assert_eq!(
                segments.iter().map(|s| s.index).collect::<Vec<_>>(),
                lost,
                "retries only ask for what is still missing"
            );
        }
        reply(&store, &worker, &a, verdict(&a, lost), now);
        if hours < 24 {
            assert_eq!(status(&store, &id), "incomplete");
        }
    }
    (store, id, dir, t + 24 * 3600)
}

#[tokio::test]
async fn a_manual_upload_repairable_with_par2_stays_published_after_the_window() {
    let (store, id, dir, now) = close_window_losing(&[5, 6, 30]).await;
    let s = &store
        .nzb_replica_summaries(std::slice::from_ref(&id))
        .unwrap()[&id];
    assert_eq!(s.status, "verified");
    assert_eq!(s.segments_present, s.segments_total - 3);
    assert!(store.public_nzb_visible_at(&id, now).unwrap());

    // Daily maintenance that only meets the known, repairable losses keeps it
    // verified without planning a full round.
    let worker = register_worker(&store, now);
    let next = now + 86_400;
    poll(
        &store,
        &worker,
        &fp("bbbbbbbbbbbbbbbbbbbbbbbbbb", HIGHWINDS, true, next),
        4,
        next,
    );
    plan_next(&store, dir.path(), next).await;
    let m = lease(&store, &worker, next);
    let sampled: Vec<u32> = decode_replica(&m.segments)
        .unwrap()
        .iter()
        .map(|s| s.index)
        .filter(|i| [5, 6, 30].contains(i))
        .collect();
    reply(&store, &worker, &m, verdict(&m, &sampled), next);
    assert_eq!(status(&store, &id), "verified");
    assert!(store.next_replica_plans(next, 10).unwrap().is_empty());
    assert!(store.public_nzb_visible_at(&id, next).unwrap());
}

#[tokio::test]
async fn a_manual_upload_beyond_its_par2_becomes_unavailable_after_the_window() {
    let lost: Vec<u32> = (0..10).map(|i| i * 4).collect();
    let (store, id, _dir, now) = close_window_losing(&lost).await;
    assert_eq!(status(&store, &id), "unavailable");
    assert!(!store.public_nzb_visible_at(&id, now).unwrap());
}

#[tokio::test]
async fn check_now_moves_a_waiting_retry_forward_and_never_restarts_a_running_round() {
    use reborn_coordinator::store::CheckNow;
    let store = Store::open_in_memory(Default::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = 100_000;
    let worker = register_worker(&store, t);
    let id = store
        .import_nzb(
            &manual_with_par2(),
            "manual_import",
            None,
            "probable",
            dir.path(),
            t,
        )
        .unwrap();
    let now = t + 3600;
    poll(
        &store,
        &worker,
        &fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, now),
        4,
        now,
    );
    // Planned but not yet handed out: clicking again changes nothing.
    assert_eq!(
        store.trigger_replica_check_now(&id, now).unwrap(),
        CheckNow::Running
    );
    plan_next(&store, dir.path(), now).await;
    let a = lease(&store, &worker, now);
    assert_eq!(
        store.trigger_replica_check_now(&id, now).unwrap(),
        CheckNow::Running
    );
    reply(&store, &worker, &a, verdict(&a, &[5]), now);
    assert_eq!(status(&store, &id), "incomplete");

    // The retry of segment 5 waits until 3 hours; «check now» moves it to now.
    let later = now + 60;
    assert!(store.claim_replica(&worker, later).unwrap().is_none());
    assert_eq!(
        store.trigger_replica_check_now(&id, later).unwrap(),
        CheckNow::Advanced
    );
    let retry = lease(&store, &worker, later);
    let segments = decode_replica(&retry.segments).unwrap();
    assert_eq!(
        segments.iter().map(|s| s.index).collect::<Vec<_>>(),
        vec![5]
    );
    assert_eq!(
        store.trigger_replica_check_now(&id, later).unwrap(),
        CheckNow::Running
    );
    reply(&store, &worker, &retry, verdict(&retry, &[]), later);
    assert_eq!(status(&store, &id), "verified");

    // A closed round starts a full one.
    assert_eq!(
        store.trigger_replica_check_now(&id, later).unwrap(),
        CheckNow::Started
    );
    assert_eq!(status(&store, &id), "pending");
    assert_eq!(
        store.trigger_replica_check_now(&id, later).unwrap(),
        CheckNow::Running
    );
    assert!(store.trigger_replica_check_now("nope", later).is_err());
}

#[tokio::test]
async fn newznab_gates_search_and_get_only_when_omicron_is_available() {
    let srv = AdminClient::start().await;
    let at = api::now();
    let worker = register_worker(&srv.state.store, at);
    let (_, id) = complete_job(
        &srv.state.store,
        &srv.state.cfg.nzb_dir,
        &worker,
        "https://hoster.example/matrix1",
        "video.mkv",
        64,
        fixture_xml(1),
        Some(MediaMeta {
            kind: Kind::Movie,
            tmdb_id: 603,
            season: None,
            episode: None,
            quality: "1080p".into(),
            audio: "esp,eng".into(),
        }),
        None,
        at,
    );
    let query = "t=movie&tmdbid=603";
    let get = format!("t=get&id={id}");
    assert!(srv.newznab(query).await.1.contains("<item>"));
    assert!(srv.newznab(&get).await.1.contains("<nzb"));
    let f = fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, at);
    poll(&srv.state.store, &worker, &f, 4, at);
    assert!(!srv.newznab(query).await.1.contains("<item>"));
    assert!(!srv.newznab(&get).await.1.contains("<nzb"));
    assert!(
        srv.state
            .store
            .public_nzb_visible_at(&id, at + FINGERPRINT_MAX_AGE + 1)
            .unwrap()
    );
    assert_eq!(
        srv.post_admin(&format!("/nzbs/{id}/check-now"), json!({}))
            .await
            .status(),
        200
    );
    plan_next(&srv.state.store, &srv.state.cfg.nzb_dir, api::now()).await;
    let a = lease(&srv.state.store, &worker, api::now());
    reply(&srv.state.store, &worker, &a, verdict(&a, &[]), api::now());
    assert!(srv.newznab(query).await.1.contains("<item>"));
    assert!(srv.newznab(&get).await.1.contains("<nzb"));
    let home = srv.get_admin("/home").await;
    assert_eq!(home["replica"]["verified"], 1);
    assert_eq!(home["spools"][0]["online_workers"], 1);
}

#[tokio::test]
async fn fallback_waits_for_workers_and_account_passwords_remain_write_only() {
    let srv = AdminClient::start().await;
    let t = api::now();
    let mock = MockNntp::start(MockNntpConfig {
        credentials: Some(("user-a".into(), ACCOUNT_SECRET_A.into())),
        ..Default::default()
    })
    .await;
    let account = json!({
        "label": "fallback-A", "host": "127.0.0.1", "port": mock.addr.port(),
        "tls": false, "username": "user-a", "password": ACCOUNT_SECRET_A, "connections": 4,
    });
    let missing_csrf = srv
        .http
        .post(format!("{}/api/v1/admin/replica-accounts", srv.base))
        .header("cookie", &srv.cookie)
        .json(&account)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_csrf.status(), 403);
    let response = srv.post_admin("/replica-accounts", account.clone()).await;
    assert_eq!(response.status(), 200);
    assert!(!response.text().await.unwrap().contains(ACCOUNT_SECRET_A));
    assert_eq!(
        srv.get_admin("/replica-accounts").await["accounts"][0]["password_set"],
        true
    );
    let response = srv.post_admin("/replica-accounts/test", account).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["stat_ok"], true);

    let store = &srv.state.store;
    let id = store
        .import_nzb(
            &fixture_xml(1),
            "manual_import",
            None,
            "probable",
            &srv.state.cfg.nzb_dir,
            t,
        )
        .unwrap();
    let at = t + 3600;
    // The fallback account has already completed its GROUP probe.
    poll(
        store,
        "@coordinator",
        &fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, t),
        4,
        at,
    );
    plan_next(store, &srv.state.cfg.nzb_dir, at).await;
    assert!(!store.public_nzb_visible_at(&id, at).unwrap());
    assert!(
        store
            .claim_replica("@coordinator", at + 59)
            .unwrap()
            .is_none()
    );
    let a = lease(store, "@coordinator", at + 60);
    reply(store, "@coordinator", &a, verdict(&a, &[]), at + 60);
    assert_eq!(status(store, &id), "verified");
    assert_eq!(
        srv.delete_admin("/replica-accounts/fallback-A")
            .await
            .status(),
        204
    );
    let fresh = store
        .import_nzb(
            &fixture_xml(1),
            "manual_import",
            None,
            "probable",
            &srv.state.cfg.nzb_dir,
            at + 61,
        )
        .unwrap();
    // A probe that was already running when the fallback was removed should
    // not hide complete items again.
    poll(
        store,
        "@coordinator",
        &fp("aaaaaaaaaaaaaaaaaaaaaaaaaa", HIGHWINDS, true, t),
        4,
        at + 61,
    );
    assert!(store.public_nzb_visible_at(&fresh, at + 61).unwrap());
}

#[tokio::test]
#[ignore = "throughput and wire-size measurement"]
async fn benchmark_replica_mock() {
    let mock = MockNntp::start(Default::default()).await;
    let mut file = populate_file(&mock, "bench", "video.mkv", 20_000, 32, &[]);
    // Real uploads use random IDs, which compress much less than a sequence.
    {
        let mut articles = mock.state.articles.lock().unwrap();
        for seg in &mut file.segments {
            let new = reborn_core::ids::new_message_id(&reborn_core::ids::random_domain()).unwrap();
            let art = articles.remove(&seg.message_id).unwrap();
            articles.insert(new.clone(), art);
            seg.message_id = new;
        }
    }
    let shards = prepare_shards(
        Nzb {
            meta: vec![],
            files: vec![file],
        },
        false,
    )
    .unwrap();
    let payload = encode_replica(&shards[0].data);
    let wire = serde_json::to_vec(&ReplicaAssignment {
        task_id: 1,
        account_id: "a".repeat(26),
        lease_token: "0".repeat(64),
        lease_expires_at: 150,
        segments: payload,
    })
    .unwrap()
    .len();
    let start = Instant::now();
    for _ in 0..5 {
        let segs = unpack_replica(&shards[0].data).unwrap();
        let result = reborn_nntp::replica::check(&mock_config(&mock), segs, 4)
            .await
            .unwrap();
        assert!(result.missing.is_empty());
        assert!(
            result
                .samples
                .iter()
                .all(|s| s.status == ReplicaBodyStatus::Ok)
        );
    }
    let elapsed = start.elapsed().as_secs_f64();
    assert_eq!(mock.state.stat_commands.load(Ordering::Relaxed), 100_000);
    println!(
        "20k mock tasks/min: {:.2}; STAT/s {:.0}; JSON wire {wire} bytes; zstd {} bytes",
        300.0 / elapsed,
        100_000.0 / elapsed,
        shards[0].data.len()
    );
}
