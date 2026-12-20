use reborn_coordinator::store::*;
use reborn_protocol::{CompleteRequest, CompletedFile, FailRequest, ProgressReport, StopReason};
use std::collections::HashSet;
use std::sync::{Arc, Barrier};

const T0: i64 = 1_800_000_000;

fn settings() -> QueueSettings {
    QueueSettings {
        lease_secs: 100,
        heartbeat_secs: 30,
        max_attempts: 3,
    }
}

fn worker(s: &Store, name: &str) -> (String, String) {
    let e = s.create_enrollment_token("t", 3600, T0).unwrap();
    s.register_worker(&e, name, "test", "0.1", T0).unwrap()
}

fn nzb_xml(id: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;a.bin&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{id}@x</segment></segments></file></nzb>"#
    )
}

fn complete_req(a: &reborn_protocol::Assignment, sha: &str) -> CompleteRequest {
    CompleteRequest {
        assignment_id: a.assignment_id.clone(),
        lease_token: a.lease_token.clone(),
        nzb_xml: nzb_xml(&a.job_id),
        files: vec![CompletedFile {
            original_name: "a.bin".into(),
            publish_name: "a.bin".into(),
            size: 10,
            sha256: sha.into(),
            sample_hash: None,
            original_path: Vec::new(),
            media_info: None,
        }],
        source_id: None,
        bytes_downloaded: 10,
        bytes_uploaded: 12,
        verification: None,
    }
}

#[test]
fn import_normalizes_and_deduplicates() {
    let s = Store::open_in_memory(settings()).unwrap();
    let text = "# my list\nhttps://hoster.example/a\nhttp://www.hoster.example/a/\nhttps://hoster.example/b,5\n\nnot a link\nmagnet:?xt=urn:btih:C12FE1C06BBA254A9DC9F519B335AA7C1367A88A&dn=x\nc12fe1c06bba254a9dc9f519b335aa7c1367a88a\n";
    let r = s.import_links(text, 0, T0).unwrap();
    assert_eq!(
        r,
        ImportReport {
            added: 3,
            duplicates: 2,
            invalid: 1,
            existing: 0,
            rejected: vec![Rejected {
                line: 6,
                problem: reborn_coordinator::media::Problem::Link
            }]
        }
    );
    let jobs = s.list_jobs(None, None, 100, 0).unwrap();
    assert_eq!(
        jobs.iter()
            .find(|j| j.link.ends_with("/b"))
            .unwrap()
            .priority,
        5
    );
    // re-import is fully deduplicated
    assert_eq!(s.import_links(text, 0, T0).unwrap().added, 0);
}

#[test]
fn concurrent_claims_never_double_assign_across_connections() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("c.db");
    let s0 = Store::open(&db, settings()).unwrap();
    let mut links = String::new();
    for i in 0..20 {
        links.push_str(&format!("https://hoster.example/f{i}\n"));
    }
    s0.import_links(&links, 0, T0).unwrap();
    let workers: Vec<_> = (0..50).map(|i| worker(&s0, &format!("w{i}"))).collect();
    let barrier = Arc::new(Barrier::new(workers.len()));
    let handles: Vec<_> = workers
        .into_iter()
        .map(|(id, _)| {
            let db = db.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                // independent connection per worker thread
                let s = Store::open(&db, settings()).unwrap();
                barrier.wait();
                s.claim(&id, T0).unwrap().map(|c| c.assignment.job_id)
            })
        })
        .collect();
    let claimed: Vec<String> = handles
        .into_iter()
        .filter_map(|h| h.join().unwrap())
        .collect();
    let unique: HashSet<_> = claimed.iter().collect();
    assert_eq!(claimed.len(), 20, "every job assigned once");
    assert_eq!(unique.len(), claimed.len(), "no job assigned twice");
    assert!(s0.claim(&worker(&s0, "late").0, T0).unwrap().is_none());
}

#[test]
fn lease_expiry_requeues_and_fences_old_worker() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/x", 0, T0).unwrap();
    let (w1, _) = worker(&s, "w1");
    let (w2, _) = worker(&s, "w2");
    let a1 = s.claim(&w1, T0).unwrap().unwrap().assignment;
    assert!(s.claim(&w2, T0).unwrap().is_none(), "job is held by w1");
    // heartbeat renews
    let (exp, stop) = s
        .heartbeat(
            &w1,
            &a1.assignment_id,
            &a1.lease_token,
            &ProgressReport::default(),
            None,
            T0 + 50,
        )
        .unwrap();
    assert_eq!(exp, T0 + 150);
    assert!(stop.is_none());
    // w1 goes silent; lease expires
    assert_eq!(s.reap_expired(T0 + 149).unwrap(), 0);
    assert_eq!(s.reap_expired(T0 + 151).unwrap(), 1);
    assert_eq!(s.job(&a1.job_id).unwrap().state, "retrying");
    let a2 = s.claim(&w2, T0 + 152).unwrap().unwrap().assignment;
    assert_eq!(a2.job_id, a1.job_id);
    assert_eq!(a2.attempt, 2);
    // the old worker can no longer update or complete
    assert!(matches!(
        s.heartbeat(
            &w1,
            &a1.assignment_id,
            &a1.lease_token,
            &ProgressReport::default(),
            None,
            T0 + 153
        ),
        Err(StoreError::LeaseInvalid)
    ));
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        s.complete(
            &w1,
            &complete_req(&a1, &"a".repeat(64)),
            dir.path(),
            T0 + 153
        ),
        Err(StoreError::LeaseInvalid)
    ));
    // nor use the new worker's lease
    assert!(matches!(
        s.heartbeat(
            &w1,
            &a2.assignment_id,
            &a2.lease_token,
            &ProgressReport::default(),
            None,
            T0 + 153
        ),
        Err(StoreError::Unauthorized)
    ));
    // the new worker completes, idempotently
    let n1 = s
        .complete(
            &w2,
            &complete_req(&a2, &"b".repeat(64)),
            dir.path(),
            T0 + 160,
        )
        .unwrap();
    let n2 = s
        .complete(
            &w2,
            &complete_req(&a2, &"b".repeat(64)),
            dir.path(),
            T0 + 161,
        )
        .unwrap();
    assert_eq!(n1, n2);
    assert_eq!(s.job(&a1.job_id).unwrap().state, "completed");
    let stored = s.nzb_path(dir.path(), &n1).unwrap();
    assert!(stored.exists());
    assert!(stored.to_str().unwrap().ends_with(".nzb.zst"));
    // NZBs stored by older versions (plain XML) are still found.
    let xml =
        reborn_coordinator::nzb_storage::decode(&std::fs::read(&stored).unwrap(), 1 << 20).unwrap();
    std::fs::remove_file(&stored).unwrap();
    let legacy = dir.path().join(format!("{n1}.nzb"));
    std::fs::write(&legacy, &xml).unwrap();
    assert_eq!(s.nzb_path(dir.path(), &n1).unwrap(), legacy);
    assert_eq!(
        s.find_confirmed(&"b".repeat(64), 10)
            .unwrap()
            .unwrap()
            .nzb_id,
        n1
    );
}

// A worker whose assignment is still active (restart before lease expiry)
// must reclaim (resume) that same assignment on its next claim instead of
// getting Empty: the job keeps its attempts counter and fenced old token.
#[test]
fn claim_resumes_the_workers_active_assignment() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("c.db");
    let s = Store::open(&db_path, settings()).unwrap();
    s.import_links("https://hoster.example/r\nhttps://hoster.example/s", 0, T0)
        .unwrap();
    let (w1, _) = worker(&s, "w1");
    let (w2, _) = worker(&s, "w2");
    let a1 = s.claim(&w1, T0).unwrap().unwrap().assignment;

    // Restart: w1 claims again while its lease is still active.
    let resumed = s.claim(&w1, T0 + 10).unwrap().unwrap().assignment;
    assert_eq!(resumed.job_id, a1.job_id, "same job re-issued");
    assert_eq!(
        resumed.assignment_id, a1.assignment_id,
        "same assignment re-issued"
    );
    assert_eq!(
        resumed.attempt, a1.attempt,
        "resume keeps attempts unchanged"
    );
    assert_ne!(resumed.lease_token, a1.lease_token, "lease token rotated");
    assert!(resumed.lease_expires_at > a1.lease_expires_at);
    // the worker sizes its lease from these two: one lease, not the job's age
    assert_eq!(
        resumed.lease_expires_at - resumed.assigned_at,
        settings().lease_secs
    );

    // Fencing: the old token is rejected everywhere.
    assert!(matches!(
        s.heartbeat(
            &w1,
            &a1.assignment_id,
            &a1.lease_token,
            &ProgressReport::default(),
            None,
            T0 + 11
        ),
        Err(StoreError::LeaseInvalid)
    ));
    let nzb_dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        s.complete(
            &w1,
            &complete_req(&a1, &"a".repeat(64)),
            nzb_dir.path(),
            T0 + 11
        ),
        Err(StoreError::LeaseInvalid)
    ));
    assert!(matches!(
        s.fail(
            &w1,
            &FailRequest {
                assignment_id: a1.assignment_id.clone(),
                lease_token: a1.lease_token,
                error: "stale".into(),
                retryable: true,
                retry_after_secs: None,
                source_account: None,
                release: false,
                source_banned: false,
            },
            T0 + 11
        ),
        Err(StoreError::LeaseInvalid)
    ));

    // Another worker cannot touch the held job; it may only take the other
    // pending link (checked right after).
    let other = s.claim(&w2, T0 + 12).unwrap().map(|c| c.assignment);
    assert_ne!(
        other.as_ref().map(|a| a.job_id.as_str()),
        Some(a1.job_id.as_str()),
        "job resumed by w1"
    );

    // Attempts unchanged on the job row, and a "resumed" event was recorded.
    assert_eq!(s.job(&resumed.job_id).unwrap().attempts, 1);
    let conn = reborn_coordinator::store::split::connect(&db_path).unwrap();
    let resumed_events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = 'resumed'",
            [&resumed.job_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(resumed_events, 1);

    // A worker without active assignments still gets a fresh job (the claim
    // above): exactly the other pending link, never w1's resumed job.
    let b = other.expect("w2 has no active assignment, so it gets the pending job");
    assert_ne!(b.job_id, a1.job_id);

    // An expired assignment is not re-issued: w1's lease lapses, so its next
    // claim must take the normal path — a fresh assignment with a new id and
    // a bumped attempt, never a resume of the expired one.
    assert_eq!(s.reap_expired(T0 + 111).unwrap(), 1);
    assert_eq!(s.job(&a1.job_id).unwrap().state, "retrying");
    let fresh = s.claim(&w1, T0 + 112).unwrap().unwrap().assignment;
    assert_ne!(
        fresh.assignment_id, a1.assignment_id,
        "expired assignment requeued as a fresh assignment"
    );
    assert_eq!(
        fresh.job_id, a1.job_id,
        "the requeued job is claimable again"
    );
    assert_eq!(fresh.attempt, 2, "a requeue after expiry is a new attempt");
}

#[test]
fn attempts_are_bounded_and_failures_recorded() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/y", 0, T0).unwrap();
    let (w, _) = worker(&s, "w");
    for i in 0..3 {
        let a = s.claim(&w, T0 + i).unwrap().unwrap().assignment;
        s.fail(
            &w,
            &FailRequest {
                assignment_id: a.assignment_id,
                lease_token: a.lease_token,
                error: "boom apikey=SECRET".into(),
                retryable: true,
                retry_after_secs: None,
                source_account: None,
                release: false,
                source_banned: false,
            },
            T0 + i,
        )
        .unwrap();
    }
    let j = &s.list_jobs(None, None, 10, 0).unwrap()[0];
    assert_eq!(j.state, "failed");
    assert!(
        !j.last_error.as_ref().unwrap().contains("SECRET"),
        "errors are redacted"
    );
    assert!(s.claim(&w, T0 + 10).unwrap().is_none());
    s.retry_job(&j.id, T0 + 11).unwrap();
    assert!(s.claim(&w, T0 + 12).unwrap().is_some());
}

#[test]
fn cancel_revoke_and_pause() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/1\nhttps://hoster.example/2", 0, T0)
        .unwrap();
    let (w1, tok1) = worker(&s, "w1");
    let a = s.claim(&w1, T0).unwrap().unwrap().assignment;
    s.cancel_job(&a.job_id, T0 + 1).unwrap();
    assert!(matches!(
        s.heartbeat(
            &w1,
            &a.assignment_id,
            &a.lease_token,
            &ProgressReport::default(),
            None,
            T0 + 2
        ),
        Err(StoreError::LeaseInvalid)
    ));
    let b = s.claim(&w1, T0 + 3).unwrap().unwrap().assignment;
    s.revoke_worker(&w1, T0 + 4).unwrap();
    assert!(matches!(
        s.authenticate_worker(&tok1, T0 + 5),
        Err(StoreError::Unauthorized)
    ));
    assert_eq!(
        s.job(&b.job_id).unwrap().state,
        "retrying",
        "revocation releases the job"
    );
    assert!(!s.stats(T0 + 5, 60).unwrap().queue_paused);
    s.set_queue_paused(true).unwrap();
    assert!(s.stats(T0 + 5, 60).unwrap().queue_paused);
    let (w2, _) = worker(&s, "w2");
    assert!(s.claim(&w2, T0 + 6).unwrap().is_none());
    s.set_queue_paused(false).unwrap();
    assert!(!s.stats(T0 + 6, 60).unwrap().queue_paused);
    assert!(s.claim(&w2, T0 + 7).unwrap().is_some());
}

#[test]
fn enrollment_tokens_are_single_use_and_expire() {
    let s = Store::open_in_memory(settings()).unwrap();
    let e = s.create_enrollment_token("x", 60, T0).unwrap();
    assert!(s.register_worker(&e, "a", "p", "v", T0 + 1).is_ok());
    assert!(matches!(
        s.register_worker(&e, "b", "p", "v", T0 + 2),
        Err(StoreError::Unauthorized)
    ));
    let e2 = s.create_enrollment_token("y", 60, T0).unwrap();
    assert!(matches!(
        s.register_worker(&e2, "c", "p", "v", T0 + 61),
        Err(StoreError::Unauthorized)
    ));
}

#[test]
fn same_source_id_is_reused_not_republished() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links(
        "https://hoster.example/one\nhttps://mirror.example/one",
        0,
        T0,
    )
    .unwrap();
    let (w, _) = worker(&s, "w");
    let dir = tempfile::tempdir().unwrap();
    let a = s.claim(&w, T0).unwrap().unwrap().assignment;
    let mut req = complete_req(&a, &"c".repeat(64));
    req.source_id = Some("btih:abc".into());
    s.complete(&w, &req, dir.path(), T0 + 1).unwrap();
    let b = s.claim(&w, T0 + 2).unwrap().unwrap().assignment;
    let (_, stop) = s
        .heartbeat(
            &w,
            &b.assignment_id,
            &b.lease_token,
            &ProgressReport::default(),
            Some("btih:abc"),
            T0 + 3,
        )
        .unwrap();
    assert_eq!(stop, Some(StopReason::AlreadyAvailable));
    assert_eq!(s.job(&b.job_id).unwrap().state, "reused");
    let st = s.stats(T0 + 3, 300).unwrap();
    assert_eq!(st.jobs_reused, 1);
    assert_eq!(st.jobs_completed, 1);
    assert_eq!(st.estimated_bytes_saved, 10);
}

#[test]
fn rejects_invalid_completion_data() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/z", 0, T0).unwrap();
    let (w, _) = worker(&s, "w");
    let a = s.claim(&w, T0).unwrap().unwrap().assignment;
    let dir = tempfile::tempdir().unwrap();
    let mut bad = complete_req(&a, &"d".repeat(64));
    bad.nzb_xml = "<!DOCTYPE x [<!ENTITY e SYSTEM \"file:///etc/passwd\">]><nzb/>".into();
    assert!(matches!(
        s.complete(&w, &bad, dir.path(), T0),
        Err(StoreError::Invalid(_))
    ));
    let bad2 = complete_req(&a, "not-a-hash");
    assert!(matches!(
        s.complete(&w, &bad2, dir.path(), T0),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn imported_nzbs_are_not_reused() {
    let s = Store::open_in_memory(settings()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let id = s
        .import_nzb(
            &nzb_xml("imp"),
            "indexer",
            Some("mock"),
            "probable",
            dir.path(),
            T0,
        )
        .unwrap();
    let rows = s.catalog(None, None, 10).unwrap();
    assert_eq!(rows[0].nzb_id, id);
    assert_eq!(rows[0].confidence, "probable");
    assert!(s.find_confirmed(&"f".repeat(64), 10).unwrap().is_none());
    assert!(
        s.import_nzb(
            &nzb_xml("x"),
            "local_generated",
            None,
            "confirmed",
            dir.path(),
            T0
        )
        .is_err(),
        "cannot fake provenance"
    );
    assert_eq!(s.stats(T0, 300).unwrap().nzbs_imported, 1);
}

#[test]
fn revoking_on_last_attempt_fails_the_job() {
    let s = Store::open_in_memory(QueueSettings {
        lease_secs: 100,
        heartbeat_secs: 30,
        max_attempts: 1,
    })
    .unwrap();
    s.import_links("https://hoster.example/last", 0, T0)
        .unwrap();
    let (w, _) = worker(&s, "w");
    let a = s.claim(&w, T0).unwrap().unwrap().assignment;
    s.revoke_worker(&w, T0 + 1).unwrap();
    assert_eq!(
        s.job(&a.job_id).unwrap().state,
        "failed",
        "no job stuck in retrying without attempts"
    );
}

#[test]
fn delete_job_keeps_catalog_and_frees_the_link() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("c.db");
    let s = Store::open(&db_path, settings()).unwrap();
    s.import_links("https://hoster.example/1\nhttps://hoster.example/2", 0, T0)
        .unwrap();
    let (w, _) = worker(&s, "w");
    let a = s.claim(&w, T0).unwrap().unwrap().assignment;
    // in progress: must be cancelled first
    assert!(matches!(
        s.delete_job(&a.job_id, T0 + 1),
        Err(StoreError::Invalid(_))
    ));
    s.complete(&w, &complete_req(&a, &"ab".repeat(32)), dir.path(), T0 + 2)
        .unwrap();
    s.delete_job(&a.job_id, T0 + 3).unwrap();
    assert!(matches!(
        s.delete_job(&a.job_id, T0 + 4),
        Err(StoreError::NotFound)
    ));
    let cat = s.catalog(None, None, 10).unwrap();
    assert_eq!(cat.len(), 1, "published content stays in the catalog");
    assert!(cat[0].job_id.is_none());
    // a pending job can be deleted too
    let other = s.list_jobs(None, None, 10, 0).unwrap();
    assert_eq!(other.len(), 1);
    s.delete_job(&other[0].id, T0 + 5).unwrap();
    // both links can be imported again
    let r = s
        .import_links(
            "https://hoster.example/1\nhttps://hoster.example/2",
            0,
            T0 + 6,
        )
        .unwrap();
    assert_eq!(r.added, 2);
}

#[test]
fn typed_import_completion_and_edits() {
    use reborn_coordinator::media::{Kind, MediaMeta};
    let s = Store::open_in_memory(settings()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let r = s
        .import_typed(
            "tmdb,temporada,episodio,enlace,prioridad,calidad,audio\n\
             1399,1,3,https://hoster.example/got,3,1080p,\"spa, eng\"\n\
             1399,1,https://hoster.example/bad,0,1080p,spa\n",
            Kind::Series,
            T0,
        )
        .unwrap();
    assert_eq!((r.added, r.invalid), (1, 1));
    assert_eq!(r.rejected[0].line, 3);
    s.import_typed(
        "78,https://hoster.example/blade,0,2160p,spa",
        Kind::Movie,
        T0,
    )
    .unwrap();
    let show = s
        .list_jobs_in(None, None, Some(Kind::Series), 10, 0)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(show.kind, Some(Kind::Series));
    assert_eq!(
        (show.tmdb_id, show.season, show.episode),
        (Some(1399), Some(1), Some(3))
    );
    assert_eq!(show.priority, 3);
    assert_eq!(show.audio.as_deref(), Some("spa, eng"));
    assert_eq!(
        s.list_jobs_in(None, None, Some(Kind::Movie), 10, 0)
            .unwrap()
            .len(),
        1
    );

    // the catalog entry takes what the job is
    let (w, _) = worker(&s, "w");
    let a = s.claim(&w, T0).unwrap().unwrap().assignment;
    assert_eq!(a.job_id, show.id, "higher priority first");
    s.complete(&w, &complete_req(&a, &"cd".repeat(32)), dir.path(), T0 + 1)
        .unwrap();
    let cat = s.catalog_in(None, None, Some(Kind::Series), 10).unwrap();
    assert_eq!(cat.len(), 1);
    assert_eq!(
        (cat[0].tmdb_id, cat[0].season, cat[0].episode),
        (Some(1399), Some(1), Some(3))
    );
    assert_eq!(cat[0].quality.as_deref(), Some("1080p"));

    // edits are validated and reach the catalog entries
    let edit = MediaMeta {
        kind: Kind::Series,
        tmdb_id: 1399,
        season: Some(1),
        episode: Some(4),
        quality: "720p".into(),
        audio: "spa".into(),
    };
    s.set_job_meta(&show.id, edit.clone(), T0 + 2).unwrap();
    let cat = s.catalog_in(None, None, Some(Kind::Series), 10).unwrap();
    assert_eq!(
        (cat[0].episode, cat[0].quality.as_deref()),
        (Some(4), Some("720p"))
    );
    let no_season = MediaMeta {
        season: None,
        ..edit.clone()
    };
    assert!(matches!(
        s.set_job_meta(&show.id, no_season, T0 + 3),
        Err(StoreError::Invalid(_))
    ));
    s.set_catalog_meta(
        cat[0].id,
        MediaMeta {
            kind: Kind::Movie,
            ..edit.clone()
        },
    )
    .unwrap();
    let moved = s.catalog_in(None, None, Some(Kind::Movie), 10).unwrap();
    assert_eq!(moved[0].season, None, "films have no season");
    assert!(matches!(
        s.set_job_meta("nope", edit, T0),
        Err(StoreError::NotFound)
    ));
}

#[test]
fn pagination_and_bulk_actions() {
    use reborn_coordinator::media::Kind;
    let s = Store::open_in_memory(settings()).unwrap();
    let films: String = (1..=25)
        .map(|i| format!("{i},https://hoster.example/f{i},0,1080p,spa\n"))
        .collect();
    assert_eq!(s.import_typed(&films, Kind::Movie, T0).unwrap().added, 25);
    s.import_typed(
        "99,1,1,https://hoster.example/s1,0,720p,spa",
        Kind::Series,
        T0,
    )
    .unwrap();
    let movies = JobFilter {
        kind: Some(Kind::Movie),
        ..Default::default()
    };
    let (page, total) = s.jobs_page(&movies, 10, 20).unwrap();
    assert_eq!((page.len(), total), (5, 25));
    let (all, total) = s.jobs_page(&JobFilter::default(), 1000, 0).unwrap();
    assert_eq!((all.len(), total), (26, 26));

    // one film in progress: "delete all films" skips it
    let (w, _) = worker(&s, "w");
    let running = s.claim(&w, T0 + 1).unwrap().unwrap().assignment.job_id;
    let r = s
        .bulk_jobs(
            &JobSelection::Filter(movies.clone()),
            BulkAction::Delete,
            T0 + 2,
        )
        .unwrap();
    assert_eq!(
        r,
        BulkReport {
            done: 24,
            skipped: 1
        }
    );
    assert_eq!(s.jobs_page(&movies, 10, 0).unwrap().1, 1);
    assert_eq!(s.job(&running).unwrap().state, "assigned");

    // by ids: cancel then retry, priority
    let series = s
        .jobs_page(
            &JobFilter {
                kind: Some(Kind::Series),
                ..Default::default()
            },
            10,
            0,
        )
        .unwrap()
        .0;
    let ids = JobSelection::Ids(vec![series[0].id.clone(), "nope".into()]);
    assert_eq!(
        s.bulk_jobs(&ids, BulkAction::Cancel, T0 + 3).unwrap(),
        BulkReport {
            done: 1,
            skipped: 1
        }
    );
    s.bulk_jobs(&ids, BulkAction::Retry, T0 + 4).unwrap();
    s.bulk_jobs(&ids, BulkAction::Priority(7), T0 + 5).unwrap();
    let j = s.job(&series[0].id).unwrap();
    assert_eq!((j.state.as_str(), j.priority), ("pending", 7));
}

#[test]
fn new_content_goes_before_repeated_content() {
    use reborn_coordinator::media::Kind;
    let s = Store::open_in_memory(settings()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    // two links of the same film (the 2160p one with more priority) and an episode
    s.import_typed(
        "78,https://hoster.example/br-1080,0,1080p,spa\n78,https://hoster.example/br-2160,5,2160p,spa",
        Kind::Movie,
        T0,
    )
    .unwrap();
    s.import_typed(
        "1399,1,3,https://hoster.example/got,0,720p,spa",
        Kind::Series,
        T0,
    )
    .unwrap();
    let (w1, _) = worker(&s, "w1");
    let (w2, _) = worker(&s, "w2");
    let (w3, _) = worker(&s, "w3");
    let link = |id: &str| s.job(id).unwrap().link;
    let a = s.claim(&w1, T0).unwrap().unwrap().assignment;
    assert_eq!(
        link(&a.job_id),
        "https://hoster.example/br-2160",
        "priority"
    );
    let by_link = |l: &str| s.list_jobs(None, Some(l), 10, 0).unwrap().pop().unwrap();
    assert!(by_link("br-1080").repeated, "same film is being uploaded");
    assert!(!by_link("got").repeated);
    // the episode is new content: it goes before the repeated film
    let b = s.claim(&w2, T0 + 1).unwrap().unwrap().assignment;
    assert_eq!(link(&b.job_id), "https://hoster.example/got");
    // with nothing new left, the repeated one is uploaded too
    let c = s.claim(&w3, T0 + 2).unwrap().unwrap().assignment;
    assert_eq!(link(&c.job_id), "https://hoster.example/br-1080");
    s.complete(&w1, &complete_req(&a, &"ab".repeat(32)), dir.path(), T0 + 3)
        .unwrap();
    // importing it again: added and counted as repeated; a new film imported
    // later still goes first
    let r = s
        .import_typed(
            "78,https://hoster.example/br-720,9,720p,spa\n550,https://hoster.example/fight,0,1080p,spa",
            Kind::Movie,
            T0 + 4,
        )
        .unwrap();
    assert_eq!((r.added, r.existing), (2, 1));
    let d = s.claim(&w1, T0 + 5).unwrap().unwrap().assignment;
    assert_eq!(link(&d.job_id), "https://hoster.example/fight");
    assert!(by_link("br-720").repeated);
    assert_eq!(
        by_link("br-720").state,
        "pending",
        "not skipped, just later"
    );
}

#[test]
fn binary_dedup_two_phase_reuses_different_origin_link() {
    use reborn_coordinator::media::Kind;
    use reborn_protocol::{DuplicateCheckFile, DuplicateCheckRequest, DuplicateStatus};

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("c.db");
    let s = Store::open(&db_path, settings()).unwrap();
    // Two completely different links and even different TMDB ids pointing to the same binary.
    s.import_typed(
        "100,https://host-a.example/movie-a,5,1080p,spa",
        Kind::Movie,
        T0,
    )
    .unwrap();
    s.import_typed(
        "200,https://host-b.example/movie-b,0,1080p,spa",
        Kind::Movie,
        T0 + 1,
    )
    .unwrap();
    let (w, _) = worker(&s, "w1");

    // Complete job 1 with a sample_hash.
    let a1 = s.claim(&w, T0 + 2).unwrap().unwrap().assignment;
    let sample_a = "11".repeat(32);
    let mut req1 = complete_req(&a1, &"aa".repeat(32));
    req1.files[0].size = 500_000;
    req1.files[0].sample_hash = Some(sample_a.clone());
    let nzb1 = s.complete(&w, &req1, dir.path(), T0 + 3).unwrap();

    // Claim job 2.
    let a2 = s.claim(&w, T0 + 4).unwrap().unwrap().assignment;

    // Phase 1 with non-matching size -> Unique immediately.
    let st = s
        .check_duplicate(
            &w,
            &DuplicateCheckRequest {
                assignment_id: a2.assignment_id.clone(),
                lease_token: a2.lease_token.clone(),
                files: vec![DuplicateCheckFile {
                    size: 500_001,
                    sample_hash: None,
                }],
            },
            T0 + 5,
        )
        .unwrap();
    assert_eq!(st, DuplicateStatus::Unique);

    // Phase 1 with matching size -> NeedSamples.
    let st = s
        .check_duplicate(
            &w,
            &DuplicateCheckRequest {
                assignment_id: a2.assignment_id.clone(),
                lease_token: a2.lease_token.clone(),
                files: vec![DuplicateCheckFile {
                    size: 500_000,
                    sample_hash: None,
                }],
            },
            T0 + 5,
        )
        .unwrap();
    assert_eq!(st, DuplicateStatus::NeedSamples);

    // Phase 2 with same size but different sample_hash -> Unique (size collision).
    let st = s
        .check_duplicate(
            &w,
            &DuplicateCheckRequest {
                assignment_id: a2.assignment_id.clone(),
                lease_token: a2.lease_token.clone(),
                files: vec![DuplicateCheckFile {
                    size: 500_000,
                    sample_hash: Some("22".repeat(32)),
                }],
            },
            T0 + 5,
        )
        .unwrap();
    assert_eq!(st, DuplicateStatus::Unique);

    // Phase 2 with matching (size, sample_hash) -> Reused.
    let st = s
        .check_duplicate(
            &w,
            &DuplicateCheckRequest {
                assignment_id: a2.assignment_id.clone(),
                lease_token: a2.lease_token.clone(),
                files: vec![DuplicateCheckFile {
                    size: 500_000,
                    sample_hash: Some(sample_a),
                }],
            },
            T0 + 6,
        )
        .unwrap();
    assert_eq!(st, DuplicateStatus::Reused);

    let j2 = s.job(&a2.job_id).unwrap();
    assert_eq!(j2.state, "reused");
    assert_eq!(j2.nzb_id.as_deref(), Some(nzb1.as_str()));
    // TMDB mismatch was logged as informational without blocking dedup.
    let conn = reborn_coordinator::store::split::connect(&db_path).unwrap();
    let mismatch_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = 'reused_tmdb_mismatch'",
            [&a2.job_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mismatch_count, 1);
}

#[test]
fn binary_dedup_multifile_and_unavailable_nzb() {
    use reborn_protocol::{DuplicateCheckFile, DuplicateCheckRequest, DuplicateStatus};

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("c.db");
    let s = Store::open(&db_path, settings()).unwrap();
    s.import_links(
        "https://host-a.example/pack1\nhttps://host-b.example/pack2\nhttps://host-c.example/pack3",
        0,
        T0,
    )
    .unwrap();
    let (w, _) = worker(&s, "w1");

    // Complete a 2-file job.
    let a1 = s.claim(&w, T0 + 1).unwrap().unwrap().assignment;
    let xml = r#"<nzb><file poster="p" date="1" subject="&quot;f1.bin&quot; (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="100" number="1">m1@x.invalid</segment></segments></file><file poster="p" date="1" subject="&quot;f2.bin&quot; (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="200" number="1">m2@x.invalid</segment></segments></file></nzb>"#;
    let h1 = "33".repeat(32);
    let h2 = "44".repeat(32);
    let nzb1 = s
        .complete(
            &w,
            &CompleteRequest {
                assignment_id: a1.assignment_id.clone(),
                lease_token: a1.lease_token.clone(),
                nzb_xml: xml.into(),
                files: vec![
                    CompletedFile {
                        original_name: "f1.bin".into(),
                        publish_name: "f1.bin".into(),
                        size: 300_000,
                        sha256: "a1".repeat(32),
                        sample_hash: Some(h1.clone()),
                        original_path: vec![],
                        media_info: None,
                    },
                    CompletedFile {
                        original_name: "f2.bin".into(),
                        publish_name: "f2.bin".into(),
                        size: 400_000,
                        sha256: "b2".repeat(32),
                        sample_hash: Some(h2.clone()),
                        original_path: vec![],
                        media_info: None,
                    },
                ],
                source_id: None,
                bytes_downloaded: 700_000,
                bytes_uploaded: 700_000,
                verification: None,
            },
            dir.path(),
            T0 + 2,
        )
        .unwrap();

    // Job 2 with only 1 of the 2 files must NOT reuse the 2-file NZB.
    let a2 = s.claim(&w, T0 + 3).unwrap().unwrap().assignment;
    let st = s
        .check_duplicate(
            &w,
            &DuplicateCheckRequest {
                assignment_id: a2.assignment_id.clone(),
                lease_token: a2.lease_token.clone(),
                files: vec![DuplicateCheckFile {
                    size: 300_000,
                    sample_hash: Some(h1.clone()),
                }],
            },
            T0 + 4,
        )
        .unwrap();
    assert_eq!(st, DuplicateStatus::Unique);

    // Job 2 with both files (in reverse order) MUST reuse the 2-file NZB.
    let st = s
        .check_duplicate(
            &w,
            &DuplicateCheckRequest {
                assignment_id: a2.assignment_id.clone(),
                lease_token: a2.lease_token.clone(),
                files: vec![
                    DuplicateCheckFile {
                        size: 400_000,
                        sample_hash: Some(h2.clone()),
                    },
                    DuplicateCheckFile {
                        size: 300_000,
                        sample_hash: Some(h1.clone()),
                    },
                ],
            },
            T0 + 4,
        )
        .unwrap();
    assert_eq!(st, DuplicateStatus::Reused);
    assert_eq!(
        s.job(&a2.job_id).unwrap().nzb_id.as_deref(),
        Some(nzb1.as_str())
    );

    // Mark nzb1 unavailable: job 3 must NOT match it.
    let conn = reborn_coordinator::store::split::connect(&db_path).unwrap();
    conn.execute(
        "UPDATE nzbs SET state = 'unavailable' WHERE id = ?1",
        [&nzb1],
    )
    .unwrap();
    let a3 = s.claim(&w, T0 + 6).unwrap().unwrap().assignment;
    let st = s
        .check_duplicate(
            &w,
            &DuplicateCheckRequest {
                assignment_id: a3.assignment_id.clone(),
                lease_token: a3.lease_token.clone(),
                files: vec![
                    DuplicateCheckFile {
                        size: 300_000,
                        sample_hash: None,
                    },
                    DuplicateCheckFile {
                        size: 400_000,
                        sample_hash: None,
                    },
                ],
            },
            T0 + 7,
        )
        .unwrap();
    assert_eq!(st, DuplicateStatus::Unique);
}

#[test]
fn catalog_pages_by_title_and_films_are_not_buried_by_episodes() {
    use reborn_coordinator::media::{Kind, MediaMeta};
    let s = Store::open_in_memory(settings()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let add = |n: i64, meta: MediaMeta| {
        s.import_nzb(
            &nzb_xml(&format!("t{n}")),
            "indexer",
            None,
            "probable",
            dir.path(),
            T0 + n,
        )
        .unwrap();
        let id = s
            .catalog(None, None, 1000)
            .unwrap()
            .into_iter()
            .find(|r| r.published_at == T0 + n)
            .unwrap()
            .id;
        s.set_catalog_meta(id, meta).unwrap();
    };
    let film = MediaMeta {
        kind: Kind::Movie,
        tmdb_id: 10,
        season: None,
        episode: None,
        quality: "1080p".into(),
        audio: "spa".into(),
    };
    let episode = |tmdb_id: i64, episode: i64| MediaMeta {
        kind: Kind::Series,
        tmdb_id,
        season: Some(1),
        episode: Some(episode),
        ..film.clone()
    };
    // An old film, then more episodes than a page holds.
    add(0, film.clone());
    for e in 1..=3 {
        add(e, episode(20, e));
    }
    for e in 1..=2 {
        add(3 + e, episode(21, e));
    }
    let all = CatalogFilter::default();

    // Two titles per page: both series first (5 files), the film after.
    let (rows, total) = s.catalog_titles(&all, 2, 0).unwrap();
    assert_eq!(total, 3);
    assert_eq!(rows.len(), 5, "every file of the page's titles");
    assert!(rows.iter().all(|r| r.kind == Some(Kind::Series)));
    assert_eq!(rows[0].tmdb_id, Some(21), "newest title first");
    let (rows, _) = s.catalog_titles(&all, 2, 2).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.tmdb_id).collect::<Vec<_>>(),
        [Some(10)]
    );

    // Films are filtered by the server, so newer episodes cannot hide them.
    let films = CatalogFilter {
        kind: Some(Kind::Movie),
        ..all.clone()
    };
    let (rows, total) = s.catalog_titles(&films, 1, 0).unwrap();
    assert_eq!((rows.len(), total), (1, 1));
    assert_eq!(rows[0].tmdb_id, Some(10));

    // Search by TMDB id, and replica status (never checked = "unchecked").
    let by_id = CatalogFilter {
        search: Some("20".into()),
        ..all.clone()
    };
    let (rows, total) = s.catalog_titles(&by_id, 10, 0).unwrap();
    assert_eq!((rows.len(), total), (3, 1));
    // Same status the panel shows: the NZB's replica summary, else "unchecked".
    let film_nzb = s.catalog_titles(&films, 1, 0).unwrap().0[0].nzb_id.clone();
    let status = s
        .nzb_replica_summaries(std::slice::from_ref(&film_nzb))
        .unwrap()
        .get(&film_nzb)
        .map_or("unchecked".to_string(), |r| r.status.clone());
    let same = CatalogFilter {
        replica: Some(status),
        ..all.clone()
    };
    assert_eq!(s.catalog_titles(&same, 10, 0).unwrap().1, 3);
    let verified = CatalogFilter {
        replica: Some("verified".into()),
        ..all
    };
    let (rows, total) = s.catalog_titles(&verified, 10, 0).unwrap();
    assert!(rows.is_empty() && total == 0);
}

fn fail_down(s: &Store, w: &str, a: reborn_protocol::Assignment, account: Option<&str>, now: i64) {
    s.fail(
        w,
        &FailRequest {
            assignment_id: a.assignment_id,
            lease_token: a.lease_token,
            error: "LINK_DOWN".into(),
            retryable: true,
            retry_after_secs: Some(6 * 60 * 60),
            source_account: account.map(str::to_owned),
            release: false,
            source_banned: false,
        },
        now,
    )
    .unwrap();
}

const ACC1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The `n`-th test account fingerprint (32 hex digits).
fn acc(n: i64) -> String {
    format!("{n:032x}")
}
const H: i64 = 60 * 60;
const RECHECK: i64 = UNAVAILABLE_RECHECK_SECS as i64;

#[test]
fn unavailable_link_retry_is_delayed_and_bounded() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links(
        "https://hoster.example/dead\nhttps://hoster.example/live",
        0,
        T0,
    )
    .unwrap();
    // one worker per account; `w1b` shares the first account
    let accounts: Vec<String> = (1..=UNAVAILABLE_CONFIRMATIONS).map(acc).collect();
    let workers: Vec<String> = accounts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let (w, _) = worker(&s, &format!("w{i}"));
            s.set_worker_source_account(&w, Some(a)).unwrap();
            w
        })
        .collect();
    let (w1b, _) = worker(&s, "w1b");
    s.set_worker_source_account(&w1b, Some(&accounts[0]))
        .unwrap();
    let (w1, w2) = (&workers[0], &workers[1]);

    let a = s.claim(w1, T0).unwrap().unwrap().assignment;
    assert!(a.link.ends_with("/dead"), "pending jobs go first");
    let dead = a.job_id.clone();
    fail_down(&s, w1, a, Some(&accounts[0]), T0 + 1);
    let j = s.job(&dead).unwrap();
    assert_eq!(j.state, "retrying");
    assert_eq!(j.not_before, T0 + 1 + RECHECK);

    // the live job is served while the dead one waits
    let b = s.claim(w2, T0 + 2).unwrap().unwrap().assignment;
    assert!(b.link.ends_with("/live"));
    s.fail(
        w2,
        &FailRequest {
            assignment_id: b.assignment_id,
            lease_token: b.lease_token,
            error: "done with it".into(),
            retryable: false,
            retry_after_secs: None,
            source_account: None,
            release: false,
            source_banned: false,
        },
        T0 + 3,
    )
    .unwrap();

    // after the delay, the same account (another worker) does not get it…
    let mut t = T0 + 1 + RECHECK + 1;
    assert!(s.claim(&w1b, t).unwrap().is_none(), "same account waits");
    // …the other accounts re-check it one after another, without spending
    // the job's attempts (5)
    let last = workers.len() - 1;
    for (i, w) in workers.iter().enumerate().take(last).skip(1) {
        let c = s.claim(w, t).unwrap().unwrap().assignment;
        assert_eq!(c.job_id, dead);
        fail_down(&s, w, c, Some(&accounts[i]), t + 1);
        let j = s.job(&dead).unwrap();
        assert_eq!(j.state, "retrying", "{} accounts are not enough", i + 1);
        assert_eq!(j.attempts, 0);
        let wait = RECHECK;
        assert_eq!(j.not_before, t + 1 + wait);
        t += 1 + wait + 1;
    }

    // the last account takes the last check
    let d = s.claim(&workers[last], t).unwrap().unwrap().assignment;
    assert_eq!(d.job_id, dead);
    fail_down(&s, &workers[last], d, Some(&accounts[last]), t + 1);
    let j = s.job(&dead).unwrap();
    assert_eq!(j.state, "failed", "every account agrees: unavailable");
    assert!(
        j.last_error
            .as_deref()
            .is_some_and(|e| e.starts_with(LINK_UNAVAILABLE_ERROR)),
        "{j:?}"
    );
    assert_eq!(j.not_before, 0);

    // the admin retry clears the delay and the reports
    s.retry_job(&dead, t + 2).unwrap();
    let j = s.job(&dead).unwrap();
    assert_eq!(j.state, "pending");
    assert_eq!(j.not_before, 0);
    assert!(s.claim(w1, t + 3).unwrap().is_some(), "reports cleared");
}

#[test]
fn a_soft_banned_account_gets_no_hoster_jobs_and_its_reports_stop_counting() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("coordinator.db");
    let s = Store::open(&db, settings()).unwrap();
    let side = split::connect(&db).unwrap();
    s.import_links(
        "https://hoster.example/dead\nhttps://hoster.example/live\nhttps://nzbindex.com/download/123/x.nzb",
        0,
        T0,
    )
    .unwrap();
    // one more account than needed to give a link up; the first gets banned
    let accounts: Vec<String> = (1..=UNAVAILABLE_CONFIRMATIONS + 1).map(acc).collect();
    let workers: Vec<String> = accounts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let (w, _) = worker(&s, &format!("w{i}"));
            s.set_worker_source_account(&w, Some(a)).unwrap();
            w
        })
        .collect();
    let banned = &workers[0];

    // the first account reports the dead link down…
    let a = s.claim(banned, T0).unwrap().unwrap().assignment;
    assert!(a.link.ends_with("/dead"));
    let dead = a.job_id.clone();
    fail_down(&s, banned, a, Some(&accounts[0]), T0 + 1);

    // …then its next dead link turns out to be its account
    let b = s.claim(banned, T0 + 2).unwrap().unwrap().assignment;
    assert!(b.link.ends_with("/live"));
    let live = b.job_id.clone();
    s.fail(
        banned,
        &FailRequest {
            assignment_id: b.assignment_id,
            lease_token: b.lease_token,
            error: "AllDebrid account banned (known-good magnet refused: AUTH_USER_BANNED)".into(),
            retryable: true,
            retry_after_secs: None,
            source_account: Some(accounts[0].clone()),
            release: false,
            source_banned: true,
        },
        T0 + 3,
    )
    .unwrap();
    let j = s.job(&live).unwrap();
    assert_eq!(j.state, "pending", "back with its attempt: {j:?}");
    assert_eq!(j.attempts, 0);
    assert_eq!(j.not_before, 0, "no wait: the link was never checked");
    let row: (String, String) = side
        .query_row(
            "SELECT account, worker_id FROM banned_source_accounts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (format!("ad:{}", accounts[0]), banned.clone()));

    // no more hoster jobs for that account, on any of its workers; NZB jobs go on
    assert!(s.claim(banned, T0 + 4).unwrap().is_none());
    let (again, _) = worker(&s, "same-account");
    s.set_worker_source_account(&again, Some(&accounts[0]))
        .unwrap();
    assert!(s.claim(&again, T0 + 4).unwrap().is_none());
    let n = s
        .claim_with_sources(banned, T0 + 5, true, true)
        .unwrap()
        .unwrap()
        .assignment;
    assert!(n.link.contains("nzbindex.com"), "{}", n.link);

    // other accounts still get hoster jobs
    let c = s.claim(&workers[1], T0 + 6).unwrap().unwrap().assignment;
    assert_eq!(c.job_id, live);
    s.fail(
        &workers[1],
        &FailRequest {
            assignment_id: c.assignment_id,
            lease_token: c.lease_token,
            error: "done with it".into(),
            retryable: false,
            retry_after_secs: None,
            source_account: None,
            release: false,
            source_banned: false,
        },
        T0 + 7,
    )
    .unwrap();

    // the banned account's report does not count: as many other accounts as
    // needed, minus one, do not give the link up…
    let mut t = T0 + 1 + RECHECK + 1;
    for (i, w) in workers
        .iter()
        .enumerate()
        .skip(1)
        .take(UNAVAILABLE_CONFIRMATIONS as usize - 1)
    {
        let d = s.claim(w, t).unwrap().unwrap().assignment;
        assert_eq!(d.job_id, dead);
        fail_down(&s, w, d, Some(&accounts[i]), t + 1);
        assert_eq!(
            s.job(&dead).unwrap().state,
            "retrying",
            "{} accounts",
            i + 1
        );
        t += 1 + RECHECK + 1;
    }
    // …the next one does
    let last = workers.len() - 1;
    let d = s.claim(&workers[last], t).unwrap().unwrap().assignment;
    fail_down(&s, &workers[last], d, Some(&accounts[last]), t + 1);
    assert_eq!(s.job(&dead).unwrap().state, "failed");
}

#[test]
fn single_account_rechecks_after_the_exclusion_window() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/dead", 0, T0)
        .unwrap();
    let (w, _) = worker(&s, "w");
    s.set_worker_source_account(&w, Some(ACC1)).unwrap();
    let a = s.claim(&w, T0).unwrap().unwrap().assignment;
    fail_down(&s, &w, a, Some(ACC1), T0);
    // the only account in the network may not re-check before 48 h…
    assert!(s.claim(&w, T0 + 6 * H + 1).unwrap().is_none());
    assert!(
        s.claim(&w, T0 + UNAVAILABLE_SAME_ACCOUNT_SECS - 1)
            .unwrap()
            .is_none()
    );
    // …but then it does, so the job never gets stuck
    let b = s
        .claim(&w, T0 + UNAVAILABLE_SAME_ACCOUNT_SECS)
        .unwrap()
        .unwrap()
        .assignment;
    fail_down(
        &s,
        &w,
        b,
        Some(ACC1),
        T0 + UNAVAILABLE_SAME_ACCOUNT_SECS + 2,
    );
    let j = s.job(&a_job(&s)).unwrap();
    assert_eq!(j.state, "retrying", "one account counts once");
    assert_eq!(j.attempts, 1, "only the re-check spends an attempt");
}

#[test]
fn workers_without_fingerprint_count_as_their_own_account() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/dead", 0, T0)
        .unwrap();
    let (old1, _) = worker(&s, "old1");
    let (old2, _) = worker(&s, "old2");
    let a = s.claim(&old1, T0).unwrap().unwrap().assignment;
    fail_down(&s, &old1, a, None, T0);
    let t = T0 + 6 * H + 1;
    assert!(s.claim(&old1, t).unwrap().is_none(), "same worker waits");
    let b = s.claim(&old2, t).unwrap().unwrap().assignment;
    fail_down(&s, &old2, b, None, t);
    let j = s.job(&a_job(&s)).unwrap();
    assert_eq!(j.state, "retrying");
    assert_eq!(j.not_before, t + RECHECK);
    // a malformed fingerprint is not trusted as an account either
    s.set_worker_source_account(&old1, Some("not-hex!"))
        .unwrap();
    assert!(
        s.claim(&old1, t + RECHECK + 1).unwrap().is_none(),
        "falls back to the per-worker account, which already reported"
    );
}

fn a_job(s: &Store) -> String {
    s.list_jobs(None, None, 10, 0).unwrap()[0].id.clone()
}

#[test]
fn retry_after_is_clamped_and_absent_field_keeps_old_behaviour() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/a", 0, T0).unwrap();
    let (w, _) = worker(&s, "w");
    // untrusted value: clamped, and a link reported down is re-checked soon
    let a = s.claim(&w, T0).unwrap().unwrap().assignment;
    s.fail(
        &w,
        &FailRequest {
            assignment_id: a.assignment_id,
            lease_token: a.lease_token,
            error: "link down".into(),
            retryable: true,
            retry_after_secs: Some(365 * 24 * 60 * 60),
            source_account: None,
            release: false,
            source_banned: false,
        },
        T0 + 1,
    )
    .unwrap();
    let j = s.job(&a.job_id).unwrap();
    assert_eq!(j.state, "retrying");
    assert_eq!(
        j.not_before,
        T0 + 1 + RECHECK,
        "delay capped to the re-check"
    );
    // delay respected: not claimable, but the state still shows
    assert!(s.claim(&w, T0 + 2).unwrap().is_none(), "capped delay");
    // no field at all: exactly the old behaviour (retrying, claimable at once)
    let b = s
        .claim(&w, T0 + 1 + MAX_RETRY_AFTER_SECS as i64 + 1)
        .unwrap()
        .unwrap()
        .assignment;
    assert_eq!(b.job_id, a.job_id);
    s.fail(
        &w,
        &FailRequest {
            assignment_id: b.assignment_id,
            lease_token: b.lease_token,
            error: "boom".into(),
            retryable: true,
            retry_after_secs: None,
            source_account: None,
            release: false,
            source_banned: false,
        },
        T0 + 2 + MAX_RETRY_AFTER_SECS as i64,
    )
    .unwrap();
    let j = s.job(&b.job_id).unwrap();
    assert_eq!(j.state, "retrying");
    assert_eq!(j.not_before, 0, "no delay without the field");
    // a plain retryable failure keeps the old budget: still claimable
    assert!(
        s.claim(&w, T0 + 3 + MAX_RETRY_AFTER_SECS as i64)
            .unwrap()
            .is_some()
    );
    // a non-retryable failure is still final, delay or not
    let c = s
        .claim(&w, T0 + 4 + MAX_RETRY_AFTER_SECS as i64)
        .unwrap()
        .unwrap()
        .assignment;
    s.fail(
        &w,
        &FailRequest {
            assignment_id: c.assignment_id,
            lease_token: c.lease_token,
            error: "gone".into(),
            retryable: false,
            retry_after_secs: Some(6 * 60 * 60),
            source_account: None,
            release: false,
            source_banned: false,
        },
        T0 + 5 + MAX_RETRY_AFTER_SECS as i64,
    )
    .unwrap();
    let j = s.job(&c.job_id).unwrap();
    assert_eq!(j.state, "failed");
    assert_eq!(j.not_before, 0, "no delay on a final failure");
    assert!(
        s.claim(&w, T0 + 6 + MAX_RETRY_AFTER_SECS as i64)
            .unwrap()
            .is_none()
    );
}

#[test]
fn migration_adds_not_before_to_an_existing_database() {
    use rusqlite_migration::{M, Migrations};
    // Build a database at the previous schema version, then open it with the
    // current migrations: the `not_before` column must be added and usable.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("c.db");
    {
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        let prev = reborn_coordinator::store::MIGRATIONS;
        // before `not_before`, the per-account down reports and the
        // closed-round shard cleanup (and every later migration)
        let prev = &prev[..prev.len() - 4];
        Migrations::new(prev.iter().map(|m| M::up(m)).collect())
            .to_latest(&mut conn)
            .unwrap();
        // simulate data written by the previous version
        conn.execute(
            "INSERT INTO jobs (id, link, normalized_link, priority, state, attempts, max_attempts,
                created_at, updated_at) VALUES ('j1', 'l', 'l', 0, 'failed', 9, 5, 1, 1)",
            [],
        )
        .unwrap();
    }
    // reopening applies the new migration on top
    let s = Store::open(&db, settings()).unwrap();
    let j = s.job("j1").unwrap();
    assert_eq!(j.not_before, 0, "existing rows default to no delay");
    // the column participates in the normal flow
    let (w, _) = worker(&s, "w");
    assert!(s.claim(&w, 2).unwrap().is_none(), "failed job");
    s.retry_job("j1", 3).unwrap();
    let a = s.claim(&w, 4).unwrap().unwrap().assignment;
    assert_eq!(a.job_id, "j1");
    s.fail(
        &w,
        &FailRequest {
            assignment_id: a.assignment_id,
            lease_token: a.lease_token,
            error: "down".into(),
            retryable: true,
            retry_after_secs: Some(60),
            source_account: None,
            release: false,
            source_banned: false,
        },
        5,
    )
    .unwrap();
    // no wait for other accounts (`UNAVAILABLE_RECHECK_SECS`)
    assert_eq!(s.job("j1").unwrap().not_before, 5);
    assert!(s.claim(&w, 6).unwrap().is_none(), "same account skips it");
    // another account re-checks it after the delay
    let (w2, _) = worker(&s, "w2");
    assert!(
        s.claim(&w2, 66).unwrap().is_some(),
        "claimable after the delay"
    );
}

#[test]
fn migration_drops_segment_lists_of_closed_replica_rounds() {
    use rusqlite_migration::{M, Migrations};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("c.db");
    {
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        let migrations = reborn_coordinator::store::MIGRATIONS;
        let cleanup = migrations
            .iter()
            .position(|sql| sql.contains("DELETE FROM replica_shards WHERE nzb_id NOT IN"))
            .expect("replica shard cleanup migration");
        Migrations::new(migrations[..cleanup].iter().map(|m| M::up(m)).collect())
            .to_latest(&mut conn)
            .unwrap();
        // `open` has a task still waiting; `closed` finished its round.
        for (nzb, available) in [("open", Some(10)), ("closed", None)] {
            conn.execute(
                "INSERT INTO nzbs (id, provenance, state, size, xml_sha256, created_at)
                 VALUES (?1, 'manual_import', 'complete', 1, 'x', 1)",
                [nzb],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO replica_checks (nzb_id, status, version) VALUES (?1, 'verified', 1)",
                [nzb],
            )
            .unwrap();
            for first in [0, 1] {
                conn.execute(
                    "INSERT INTO replica_shards (nzb_id, version, first_segment, segments, segment_count, bodies)
                     VALUES (?1, 1, ?2, x'00', 1, '[]')",
                    rusqlite::params![nzb, first],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO replica_tasks (shard_id, first_idx, end_idx, maintenance, due_at, available_at, stage)
                     VALUES (last_insert_rowid(), 0, 1, 0, 1, ?1, ?2)",
                    rusqlite::params![
                        if first == 0 { available } else { None },
                        if first == 0 && available.is_some() { "primary" } else { "done" }
                    ],
                )
                .unwrap();
            }
        }
    }
    drop(Store::open(&db, settings()).unwrap());
    let conn = reborn_coordinator::store::split::connect(&db).unwrap();
    let count = |sql: &str, nzb: &str| -> i64 { conn.query_row(sql, [nzb], |r| r.get(0)).unwrap() };
    let shards = "SELECT COUNT(*) FROM replica_shards WHERE nzb_id = ?1";
    let tasks = "SELECT COUNT(*) FROM replica_tasks t JOIN replica_shards s ON s.id = t.shard_id
                 WHERE s.nzb_id = ?1";
    assert_eq!(count(shards, "open"), 2, "open rounds are untouched");
    assert_eq!(count(tasks, "open"), 2);
    assert_eq!(count(shards, "closed"), 0, "closed rounds lose their lists");
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM replica_tasks", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2,
        "finished tasks go with their shards"
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM replica_checks WHERE nzb_id = ?1",
            "closed"
        ),
        1,
        "the verdict is kept"
    );
}

#[test]
fn prefetch_grants_second_only_with_exactly_one_active() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links(
        "https://hoster.example/a\nhttps://hoster.example/b\n",
        0,
        T0,
    )
    .unwrap();
    let (w, _) = worker(&s, "w");
    // No assignment yet: a prefetch claim behaves like a normal one.
    let first = s
        .claim_for_worker(&w, T0, false, true, false, true)
        .unwrap();
    let a1 = first.assignment().expect("first job assigned");
    // Exactly one active: prefetch may take a second.
    let second = s
        .claim_for_worker(&w, T0, false, true, false, true)
        .unwrap();
    let a2 = second
        .assignment()
        .expect("second job assigned for prefetch");
    assert_ne!(a1.assignment_id, a2.assignment_id);
    // Two active: no third, even with prefetch.
    let third = s
        .claim_for_worker(&w, T0, false, true, false, true)
        .unwrap();
    assert!(third.assignment().is_none(), "never more than two active");
    // Without the prefetch flag, one active assignment already means busy.
    let s2 = Store::open_in_memory(settings()).unwrap();
    s2.import_links(
        "https://hoster.example/a\nhttps://hoster.example/b\n",
        0,
        T0,
    )
    .unwrap();
    let (w2, _) = worker(&s2, "w2");
    let only = s2
        .claim_for_worker(&w2, T0, false, true, false, false)
        .unwrap()
        .assignment()
        .expect("first job assigned")
        .clone();
    // Without the flag a worker holding a job is resuming it (restart): it
    // gets the same assignment back, never a second job.
    let again = s2
        .claim_for_worker(&w2, T0 + 1, false, true, false, false)
        .unwrap()
        .assignment()
        .expect("active assignment re-issued")
        .clone();
    assert_eq!(again.assignment_id, only.assignment_id);
    assert_eq!(again.job_id, only.job_id);
}

trait AssignmentOf {
    fn assignment(&self) -> Option<&reborn_protocol::Assignment>;
}

impl AssignmentOf for ClaimOutcome {
    fn assignment(&self) -> Option<&reborn_protocol::Assignment> {
        match self {
            ClaimOutcome::Assigned(c) => Some(&c.assignment),
            _ => None,
        }
    }
}

#[test]
fn release_requeues_without_spending_an_attempt() {
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/a", 0, T0).unwrap();
    let (w, _) = worker(&s, "w");
    // spend attempts down to the last one (max_attempts = 3)
    for t in 0..2 {
        let a = s.claim(&w, T0 + t).unwrap().unwrap().assignment;
        s.fail(
            &w,
            &FailRequest {
                assignment_id: a.assignment_id,
                lease_token: a.lease_token,
                error: "transient".into(),
                retryable: true,
                retry_after_secs: None,
                source_account: None,
                release: false,
                source_banned: false,
            },
            T0 + t,
        )
        .unwrap();
    }
    let last = s.claim(&w, T0 + 5).unwrap().unwrap().assignment;
    assert_eq!(last.attempt, 3);
    s.fail(
        &w,
        &FailRequest {
            assignment_id: last.assignment_id.clone(),
            lease_token: last.lease_token.clone(),
            error: "released".into(),
            retryable: true,
            retry_after_secs: None,
            source_account: None,
            release: true,
            source_banned: false,
        },
        T0 + 6,
    )
    .unwrap();
    let j = s.job(&last.job_id).unwrap();
    assert_eq!(j.state, "retrying", "a release never fails the job");
    assert_eq!(j.attempts, 2, "the attempt is given back");
    let again = s.claim(&w, T0 + 7).unwrap().unwrap().assignment;
    assert_eq!(again.job_id, last.job_id);
    assert_eq!(again.attempt, 3);

    // a job released on its first attempt is pending again
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_links("https://hoster.example/b", 0, T0).unwrap();
    let (w, _) = worker(&s, "w");
    let a = s.claim(&w, T0).unwrap().unwrap().assignment;
    s.fail(
        &w,
        &FailRequest {
            assignment_id: a.assignment_id,
            lease_token: a.lease_token,
            error: "released".into(),
            retryable: true,
            retry_after_secs: None,
            source_account: None,
            release: true,
            source_banned: false,
        },
        T0 + 1,
    )
    .unwrap();
    let j = s.job(&a.job_id).unwrap();
    assert_eq!((j.state.as_str(), j.attempts), ("pending", 0));
}

#[test]
fn one_worker_rotating_fingerprints_never_gives_a_link_up() {
    let s = Store::open_in_memory(QueueSettings {
        max_attempts: 10,
        ..settings()
    })
    .unwrap();
    s.import_links("https://hoster.example/dead", 0, T0)
        .unwrap();
    let (w, _) = worker(&s, "w");
    let mut t = T0;
    for n in 1..UNAVAILABLE_CONFIRMATIONS {
        let acc = acc(n);
        s.set_worker_source_account(&w, Some(&acc)).unwrap();
        let a = s.claim(&w, t).unwrap().unwrap().assignment;
        fail_down(&s, &w, a, Some(&acc), t);
        t += MAX_RETRY_AFTER_SECS as i64 + 1;
    }
    let j = s.job(&a_job(&s)).unwrap();
    assert_eq!(j.state, "retrying", "many accounts but one worker: {j:?}");
    // only its first report was free: the attempt budget still ends it
    assert_eq!(j.attempts, UNAVAILABLE_CONFIRMATIONS - 2);
    for n in UNAVAILABLE_CONFIRMATIONS..=UNAVAILABLE_CONFIRMATIONS + 1 {
        let a = s.claim(&w, t).unwrap().unwrap().assignment;
        fail_down(&s, &w, a, Some(&acc(n)), t);
        t += MAX_RETRY_AFTER_SECS as i64 + 1;
    }
    let j = s.job(&a_job(&s)).unwrap();
    assert_eq!(
        j.state, "failed",
        "out of attempts, not confirmed down: {j:?}"
    );
    assert!(!j.last_error.unwrap().starts_with(LINK_UNAVAILABLE_PREFIX));
}

#[test]
fn retry_rounds_skip_links_confirmed_unavailable() {
    let s = Store::open_in_memory(QueueSettings {
        max_attempts: 3,
        ..settings()
    })
    .unwrap();
    s.import_links("https://hoster.example/dead", 0, T0)
        .unwrap();
    let mut t = T0;
    for n in 1..=UNAVAILABLE_CONFIRMATIONS {
        let acc = acc(n);
        let (w, _) = worker(&s, &format!("w{n}"));
        s.set_worker_source_account(&w, Some(&acc)).unwrap();
        let a = s.claim(&w, t).unwrap().unwrap().assignment;
        fail_down(&s, &w, a, Some(&acc), t);
        t += MAX_RETRY_AFTER_SECS as i64 + 1;
    }
    let j = s.job(&a_job(&s)).unwrap();
    assert_eq!(j.state, "failed");
    assert_eq!(s.start_retry_round(t + 1_000_000).unwrap(), 0);
}

/// A catalog database like the one `import_catalog_meta` reads:
/// `(tmdb, fecha, genero)` for films and series.
fn catalog_db(path: &std::path::Path, films: &[(i64, &str, &str)], series: &[(i64, &str, &str)]) {
    let c = rusqlite::Connection::open(path).unwrap();
    c.execute_batch(
        "CREATE TABLE pelis (tmdb INTEGER NOT NULL UNIQUE, titulo TEXT NOT NULL DEFAULT '', fecha TEXT,
                             genero TEXT, categoria TEXT NOT NULL DEFAULT 'Película', plot TEXT, poster TEXT);
         CREATE TABLE series (tmdb INTEGER NOT NULL UNIQUE, titulo TEXT NOT NULL DEFAULT '', fecha TEXT,
                              genero TEXT, categoria TEXT NOT NULL DEFAULT 'General', plot TEXT, poster TEXT);",
    )
    .unwrap();
    for (table, rows) in [("pelis", films), ("series", series)] {
        for (id, date, genres) in rows {
            c.execute(
                &format!(
                    "INSERT INTO {table} (tmdb, fecha, genero, titulo, poster)
                     VALUES (?1, ?2, ?3, ?4, ?5)"
                ),
                rusqlite::params![
                    id,
                    date,
                    genres,
                    format!("Film {id}"),
                    format!("/p{id}.jpg")
                ],
            )
            .unwrap();
        }
    }
}

#[test]
fn films_and_episodes_alternate_oldest_release_first() {
    use reborn_coordinator::media::Kind;
    let s = Store::open_in_memory(settings()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    // films queued before their dates are known; film 4 never gets one
    s.import_typed(
        "1,https://hoster.example/f1,0,1080p,spa\n2,https://hoster.example/f2,0,1080p,spa\n\
         3,https://hoster.example/f3,0,1080p,spa\n4,https://hoster.example/f4,0,1080p,spa",
        Kind::Movie,
        T0,
    )
    .unwrap();
    let catalog = dir.path().join("catalog.db");
    catalog_db(
        &catalog,
        &[
            (1, "2001-01-01", "Drama"),
            (2, "1990-01-01", "Comedia"),
            (3, "2010-01-01", "Terror"),
        ],
        &[(10, "2005-01-01", "Drama"), (11, "1995-01-01", "Comedia")],
    );
    s.import_catalog_meta(&catalog, T0).unwrap();
    // episodes queued after the import, newest series and last episodes first
    let mut eps = String::new();
    for show in [10, 11] {
        for e in (1..=6).rev() {
            eps.push_str(&format!(
                "{show},1,{e},https://hoster.example/s{show}e{e},0,720p,spa\n"
            ));
        }
    }
    s.import_typed(&eps, Kind::Series, T0 + 1).unwrap();

    let mut order = Vec::new();
    for i in 0..17 {
        let (w, _) = worker(&s, &format!("w{i}"));
        match s.claim(&w, T0 + 2 + i).unwrap() {
            Some(c) => order.push(
                s.job(&c.assignment.job_id)
                    .unwrap()
                    .link
                    .trim_start_matches("https://hoster.example/")
                    .to_string(),
            ),
            None => break,
        }
    }
    assert_eq!(
        order,
        [
            "f2", "s11e1", "s11e2", "s11e3", "s11e4", "s11e5", //
            "f1", "s11e6", "s10e1", "s10e2", "s10e3", "s10e4", //
            "f3", "s10e5", "s10e6", // no more episodes: the film without a date
            "f4",
        ]
    );
}

#[test]
fn same_date_goes_1080p_first_then_best_to_worst_quality() {
    use reborn_coordinator::media::Kind;
    let s = Store::open_in_memory(settings()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    // queued worst first, so the age in the queue cannot explain the order
    let qualities = [
        "weird",
        "SD",
        "HD",
        "4K",
        "4K HDR10",
        "4K HDR10+",
        "DV HDR10",
        "8K HDR10",
        "1080p (R)",
    ];
    for (i, q) in qualities.iter().enumerate() {
        s.import_typed(
            &format!("1,https://hoster.example/q{i},0,{q},spa"),
            Kind::Movie,
            T0 + i as i64,
        )
        .unwrap();
    }
    // an older film still goes first, whatever its quality
    s.import_typed(
        "2,https://hoster.example/old,0,SD,spa",
        Kind::Movie,
        T0 + 20,
    )
    .unwrap();
    let catalog = dir.path().join("catalog.db");
    catalog_db(
        &catalog,
        &[(1, "2001-01-01", "Drama"), (2, "1990-01-01", "Drama")],
        &[],
    );
    s.import_catalog_meta(&catalog, T0).unwrap();

    let mut order = Vec::new();
    for i in 0..10 {
        let (w, _) = worker(&s, &format!("w{i}"));
        let c = s.claim(&w, T0 + 30 + i).unwrap().unwrap();
        let j = s.job(&c.assignment.job_id).unwrap();
        order.push(format!("{}:{}", j.tmdb_id.unwrap(), j.quality.unwrap()));
    }
    assert_eq!(
        order,
        [
            "2:SD",
            "1:1080p (R)",
            "1:8K HDR10",
            "1:DV HDR10",
            "1:4K HDR10+",
            "1:4K HDR10",
            "1:4K",
            "1:HD",
            "1:SD",
            "1:weird",
        ]
    );
}

#[test]
fn higher_priority_beats_the_turn_and_the_mix_can_be_turned_off() {
    use reborn_coordinator::media::Kind;
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_typed(
        "1,https://hoster.example/f1,0,1080p,spa\n2,https://hoster.example/f2,0,1080p,spa",
        Kind::Movie,
        T0,
    )
    .unwrap();
    s.import_typed(
        "10,1,1,https://hoster.example/e1,0,720p,spa\n10,1,2,https://hoster.example/e2,7,720p,spa",
        Kind::Series,
        T0 + 1,
    )
    .unwrap();
    let next = |i: i64| {
        let (w, _) = worker(&s, &format!("w{i}"));
        let c = s.claim(&w, T0 + 10 + i).unwrap().unwrap();
        s.job(&c.assignment.job_id).unwrap().link
    };
    // films' turn, but the episode with priority 7 goes first
    assert_eq!(next(0), "https://hoster.example/e2");
    s.set_setting(KEY_DISPATCH_MIX, Some("off")).unwrap();
    // off: priority, then age in the queue (the films were queued first)
    assert_eq!(next(1), "https://hoster.example/f1");
    assert_eq!(next(2), "https://hoster.example/f2");
    assert_eq!(next(3), "https://hoster.example/e1");
}

#[test]
fn catalog_meta_import_maps_genres_and_is_repeatable() {
    use reborn_coordinator::media::Kind;
    let s = Store::open_in_memory(settings()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("catalog.db");
    catalog_db(
        &catalog,
        &[
            (550, "1999-10-15", "Suspense#Drama"),
            (78, "1982/06/25", "Animacíon#Cocina"),
        ],
        &[(1399, "2011-04-17", "Acción#Drama#Drama")],
    );
    let r = s.import_catalog_meta(&catalog, T0).unwrap();
    assert_eq!((r.movies, r.series, r.without_date), (2, 1, 1));
    assert_eq!(r.genre_links, 5);
    assert_eq!(r.unknown_genres.get("Cocina"), Some(&1));
    assert_eq!(s.content_genres(Kind::Movie, 550).unwrap(), [18, 53]);
    assert_eq!(s.content_genres(Kind::Movie, 78).unwrap(), [16]);
    assert_eq!(s.content_genres(Kind::Series, 1399).unwrap(), [18, 10759]);
    assert_eq!(
        s.content_release_date(Kind::Movie, 550).unwrap().as_deref(),
        Some("1999-10-15")
    );
    assert_eq!(s.content_release_date(Kind::Movie, 78).unwrap(), None);
    // again: same result, nothing duplicated
    let again = s.import_catalog_meta(&catalog, T0 + 1).unwrap();
    assert_eq!(again.genre_links, 5);
    assert_eq!(s.content_genres(Kind::Movie, 550).unwrap(), [18, 53]);
}

#[test]
fn films_marked_down_go_back_to_the_queue() {
    use reborn_coordinator::media::Kind;
    let s = Store::open_in_memory(settings()).unwrap();
    s.import_typed(
        "1,https://hoster.example/down,0,1080p,spa\n2,https://hoster.example/broken,0,1080p,spa",
        Kind::Movie,
        T0,
    )
    .unwrap();
    s.import_typed(
        "10,1,1,https://hoster.example/ep-down,0,720p,spa",
        Kind::Series,
        T0,
    )
    .unwrap();
    s.set_setting(KEY_DISPATCH_MIX, Some("off")).unwrap();
    let (w, _) = worker(&s, "w");
    let by_link = |l: &str| s.list_jobs(None, Some(l), 10, 0).unwrap().pop().unwrap();
    // the two films and the episode reported down; "broken" fails otherwise
    for (i, link) in ["down", "broken", "ep-down"].iter().enumerate() {
        let now = T0 + 1 + i as i64;
        let a = s.claim(&w, now).unwrap().unwrap().assignment;
        assert_eq!(
            s.job(&a.job_id).unwrap().link,
            format!("https://hoster.example/{link}")
        );
        if *link == "broken" {
            s.fail(
                &w,
                &FailRequest {
                    assignment_id: a.assignment_id,
                    lease_token: a.lease_token,
                    error: "transfer: TLS error".into(),
                    retryable: true,
                    retry_after_secs: None,
                    source_account: None,
                    release: false,
                    source_banned: false,
                },
                now,
            )
            .unwrap();
        } else {
            fail_down(&s, &w, a, Some("acct"), now);
        }
    }
    assert_eq!(by_link("/down").state, "retrying");
    assert!(by_link("/down").not_before > T0);

    let dry = s.reset_unavailable(Kind::Movie, false, T0 + 10).unwrap();
    assert_eq!((dry.jobs, dry.applied), (1, false));
    assert_eq!(
        by_link("/down").state,
        "retrying",
        "a dry run changes nothing"
    );

    let done = s.reset_unavailable(Kind::Movie, true, T0 + 10).unwrap();
    assert_eq!((done.jobs, done.applied), (1, true));
    let film = by_link("/down");
    assert_eq!(
        (film.state.as_str(), film.attempts, film.not_before),
        ("pending", 0, 0)
    );
    assert_eq!(film.last_error, None);
    // other failures and other kinds are left alone
    assert_eq!(by_link("broken").state, "retrying");
    assert_eq!(by_link("ep-down").state, "retrying");
    // the same account gets it again at once: its down report is gone
    let a = s.claim(&w, T0 + 11).unwrap().unwrap().assignment;
    assert_eq!(a.job_id, film.id);
}

#[test]
fn reset_after_pruning_starts_a_new_unavailable_confirmation() {
    use reborn_coordinator::media::Kind;

    let s = Store::open_in_memory(settings()).unwrap();
    s.import_typed("1,https://hoster.example/down,0,1080p,spa", Kind::Movie, T0)
        .unwrap();
    let job_id = a_job(&s);
    let add_reporter = |i| {
        let account = acc(i);
        let (w, _) = worker(&s, &format!("reporter {i}"));
        s.set_worker_source_account(&w, Some(&account)).unwrap();
        (w, account)
    };
    let report = |w: &str, account: &str, now: i64| {
        let a = s.claim(w, now).unwrap().unwrap().assignment;
        assert_eq!(a.job_id, job_id);
        fail_down(&s, w, a, Some(account), now + 1);
    };
    let prune = |now| {
        let kind = Pruned::UnavailableReports;
        let mut cursor = s.prune_start(kind).unwrap();
        let mut deleted = 0;
        loop {
            let step = s.prune_step(kind, cursor, 2, now).unwrap();
            deleted += step.deleted;
            match step.next {
                Some(next) => cursor = next,
                None => return deleted,
            }
        }
    };

    let first = add_reporter(1);
    report(&first.0, &first.1, T0);
    assert!(s.claim(&first.0, T0 + 2).unwrap().is_none());
    for i in 2..UNAVAILABLE_CONFIRMATIONS {
        let (w, account) = add_reporter(i);
        report(&w, &account, T0 + i * 2);
        let job = s.job(&job_id).unwrap();
        assert_eq!((job.state.as_str(), job.attempts), ("retrying", 0));
    }

    // The old votes still count and the same account can re-check once
    // its exclusion expires. That re-check spends one attempt.
    let now = T0 + UNAVAILABLE_SAME_ACCOUNT_SECS + 60;
    assert_eq!(prune(now), 0);
    report(&first.0, &first.1, now);
    let retrying = s.job(&job_id).unwrap();
    assert_eq!(
        (retrying.state.as_str(), retrying.attempts),
        ("retrying", 1)
    );
    let last = add_reporter(UNAVAILABLE_CONFIRMATIONS);
    report(&last.0, &last.1, now + 2);
    let closed = s.job(&job_id).unwrap();
    assert_eq!((closed.state.as_str(), closed.attempts), ("failed", 1));
    assert!(
        closed
            .last_error
            .unwrap()
            .starts_with(LINK_UNAVAILABLE_ERROR)
    );

    let reset_at = now + UNAVAILABLE_SAME_ACCOUNT_SECS + 4;
    assert_eq!(prune(reset_at), UNAVAILABLE_CONFIRMATIONS as usize);
    let preview = s.reset_unavailable(Kind::Movie, false, reset_at).unwrap();
    assert_eq!((preview.jobs, preview.applied), (1, false));
    assert_eq!(s.job(&job_id).unwrap().state, "failed");
    let applied = s.reset_unavailable(Kind::Movie, true, reset_at).unwrap();
    assert_eq!((applied.jobs, applied.applied), (1, true));
    let reset = s.job(&job_id).unwrap();
    assert_eq!(
        (reset.state.as_str(), reset.attempts, reset.not_before),
        ("pending", 0, 0)
    );
    assert_eq!(reset.last_error, None);

    for i in 1..=UNAVAILABLE_CONFIRMATIONS {
        let (w, account) = add_reporter(UNAVAILABLE_CONFIRMATIONS + i);
        let at = reset_at + i * 2;
        report(&w, &account, at);
        let job = s.job(&job_id).unwrap();
        assert_eq!(job.attempts, 0);
        if i < UNAVAILABLE_CONFIRMATIONS {
            assert_eq!(job.state, "retrying", "new account {i}");
            assert!(s.claim(&w, at + 2).unwrap().is_none());
        } else {
            assert_eq!(job.state, "failed");
            assert!(job.last_error.unwrap().starts_with(LINK_UNAVAILABLE_ERROR));
        }
    }
}

#[test]
fn titles_tmdb_does_not_know_go_last() {
    use reborn_coordinator::media::Kind;
    use reborn_coordinator::tmdb::{Fetched, Wanted};
    let s = Store::open_in_memory(settings()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    s.set_setting(KEY_DISPATCH_MIX, Some("1:0")).unwrap();
    s.import_typed(
        "1,https://hoster.example/old-unknown,0,1080p,spa\n2,https://hoster.example/known,0,1080p,spa\n\
         3,https://hoster.example/later-unknown,0,1080p,spa",
        Kind::Movie,
        T0,
    )
    .unwrap();
    // TMDB already said it does not know film 1; film 3 is found unknown later
    s.tmdb_save(
        Wanted::Title {
            kind: Kind::Movie,
            id: 1,
        },
        Fetched::NotFound,
        T0,
    )
    .unwrap();
    let catalog = dir.path().join("catalog.db");
    catalog_db(
        &catalog,
        &[
            (1, "1913-01-01", "Drama"),
            (2, "2001-01-01", "Drama"),
            (3, "1950-01-01", "Drama"),
        ],
        &[],
    );
    s.import_catalog_meta(&catalog, T0).unwrap();
    s.tmdb_save(
        Wanted::Title {
            kind: Kind::Movie,
            id: 3,
        },
        Fetched::NotFound,
        T0,
    )
    .unwrap();
    // TMDB has nothing for it: the panel shows the catalog's title and poster
    let view = s.tmdb_views([(Kind::Movie, 1, None, None)]).unwrap();
    let view = &view[&(Kind::Movie, 1, None, None)];
    assert_eq!(view.status, "not_found");
    assert_eq!(view.title.as_deref(), Some("Film 1"));
    assert_eq!(view.year, Some(1913));
    assert_eq!(
        view.poster.as_deref().map(|p| p.ends_with("/p1.jpg")),
        Some(true)
    );
    let mut order = Vec::new();
    for i in 0..3 {
        let (w, _) = worker(&s, &format!("w{i}"));
        let c = s.claim(&w, T0 + 1 + i).unwrap().unwrap();
        order.push(s.job(&c.assignment.job_id).unwrap().link);
    }
    assert_eq!(
        order,
        [
            "https://hoster.example/known",
            "https://hoster.example/old-unknown",
            "https://hoster.example/later-unknown",
        ]
    );
}

/// The debrid adverts already published are removed from the catalog in
/// small steps and their jobs go back to the queue; real files stay.
#[tokio::test]
async fn advert_purge_removes_adverts_and_requeues_their_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let nzb_dir = dir.path().join("nzb");
    let s = Store::open(&dir.path().join("c.db"), settings()).unwrap();
    s.import_links(
        "https://hoster.example/ad\nhttps://hoster.example/real",
        0,
        T0,
    )
    .unwrap();
    let (w, _) = worker(&s, "w");
    let advert = reborn_protocol::FileMediaInfo {
        width: 640,
        height: 320,
        video_codec: "h264".into(),
        duration_secs: Some(10),
        container_ext: "mp4".into(),
        ..Default::default()
    };
    let mut ad_job = None;
    for (i, media) in [Some(advert), None].into_iter().enumerate() {
        let a = s.claim(&w, T0 + i as i64).unwrap().unwrap().assignment;
        let mut req = complete_req(&a, &format!("{i}").repeat(64));
        req.files[0].size = 6_394_281_517;
        req.files[0].media_info = media.clone();
        s.complete(&w, &req, &nzb_dir, T0 + 10 + i as i64).unwrap();
        if media.is_some() {
            ad_job = Some(a.job_id.clone());
        }
    }
    let ad_job = ad_job.unwrap();
    assert_eq!(s.catalog(None, None, 10).unwrap().len(), 2);
    assert_eq!(std::fs::read_dir(&nzb_dir).unwrap().count(), 2);

    let (checked, removed, requeued) =
        reborn_coordinator::purge_adverts(&s, &nzb_dir, 1, std::time::Duration::from_millis(1))
            .await;
    assert_eq!((checked, removed, requeued), (2, 1, 1));
    let cat = s.catalog(None, None, 10).unwrap();
    assert_eq!(cat.len(), 1, "the real file stays");
    assert_eq!(
        std::fs::read_dir(&nzb_dir).unwrap().count(),
        1,
        "advert NZB deleted"
    );
    let jobs = s.list_jobs(None, None, 10, 0).unwrap();
    let job = jobs.iter().find(|j| j.id == ad_job).unwrap();
    assert_eq!(job.state, "pending", "{job:?}");
    assert!(job.nzb_id.is_none());
    // Runs once: a later start does nothing.
    assert!(s.advert_purge_step(10, T0 + 100).unwrap().is_none());
}
