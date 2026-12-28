//! Copy queue: enqueue rules, claim with a lease, NZB fencing, report and fail.

use reborn_coordinator::store::{QueueSettings, Store};

const T0: i64 = 1_800_000_000;

fn nzb_xml(id: &str, publish_name: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;{publish_name}&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{id}@x</segment></segments></file></nzb>"#
    )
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

/// A local upload with a hash and `size`; returns its catalog_files id.
fn local_upload(f: &Fixture, job: &str, size: i64, sha: &str) -> i64 {
    let publish_name = format!("{job}.mkv");
    let req = reborn_protocol::LocalPublicationRequest {
        title: format!("Origen {job}"),
        metadata: Some(reborn_protocol::LocalMediaMetadata {
            kind: reborn_protocol::LocalMediaKind::Movie,
            tmdb_id: Some(27205),
            tvdb_id: None,
            season: None,
            episodes: vec![],
            audio_languages: vec!["spa".into()],
            quality: None,
        }),
        nzb_xml: nzb_xml(job, &publish_name),
        manifest: reborn_protocol::LocalPublicationManifest {
            format: "reborn-manifest/1".into(),
            job_id: job.into(),
            created_at: T0,
            files: vec![reborn_protocol::LocalPublicationFile {
                publish_name: publish_name.clone(),
                original_name: publish_name.clone(),
                path: vec!["source".into()],
                size: size as u64,
                sha256: sha.repeat(64),
                sample_hash: None,
                media_info: None,
            }],
        },
        confidence: reborn_protocol::LocalPublicationConfidence::Unverified,
    };
    f.store
        .publish_local(&f.worker, &req, &f.nzbs, T0)
        .expect("publish");
    f.store
        .catalog(None, None, 50)
        .expect("catalog")
        .into_iter()
        .find(|r| r.publish_name == publish_name)
        .expect("row")
        .id
}

#[test]
fn enqueue_rules() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");

    let task = f.store.enqueue_copy(id, T0).expect("enqueue");
    assert!(task > 0);
    assert!(matches!(
        f.store.enqueue_copy(id, T0 + 1),
        Err(reborn_coordinator::store::StoreError::Conflict)
    ));
    assert!(matches!(
        f.store.enqueue_copy(999_999, T0),
        Err(reborn_coordinator::store::StoreError::NotFound)
    ));
}

#[test]
fn claim_holds_a_lease_and_fences_the_nzb() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");

    let lease = f
        .store
        .claim_copy(&f.worker, T0)
        .expect("claim")
        .expect("lease");
    assert_eq!(lease.catalog_file_id, id);
    assert!(lease.lease_token.starts_with("lse_"));
    assert!(lease.lease_expires_at > T0);
    // No more work for this worker while the lease is live.
    assert!(f.store.claim_copy(&f.worker, T0).expect("claim").is_none());

    // The NZB only opens with the live lease of the worker holding it.
    assert!(
        f.store
            .copy_task_nzb(&f.worker, lease.task_id, "lse_wrong", T0)
            .is_err()
    );
    assert!(
        f.store
            .copy_task_nzb("other-worker", lease.task_id, &lease.lease_token, T0)
            .is_err()
    );
    assert_eq!(
        f.store
            .copy_task_nzb(&f.worker, lease.task_id, &lease.lease_token, T0)
            .expect("nzb"),
        lease.nzb_id
    );

    // An expired lease is reaped and offered again, with a fresh token.
    f.store
        .reap_expired(lease.lease_expires_at + 1)
        .expect("reap");
    let again = f
        .store
        .claim_copy(&f.worker, lease.lease_expires_at + 1)
        .expect("claim")
        .expect("re-lease");
    assert_eq!(again.task_id, lease.task_id);
    assert_ne!(again.lease_token, lease.lease_token);
}

#[test]
fn report_validates_and_waits_for_verification() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");
    let lease = f
        .store
        .claim_copy(&f.worker, T0)
        .expect("claim")
        .expect("lease");

    let good = reborn_coordinator::store::CopyReport {
        staging_url: "https://1fichier.com/?abcdef123456".into(),
        remove_code: "rm".into(),
        size: 10,
        whirlpool: "wh".into(),
    };
    f.store
        .report_copy(&f.worker, lease.task_id, &lease.lease_token, &good, T0)
        .expect("report");

    // The same report again is accepted; a different one conflicts.
    f.store
        .report_copy(&f.worker, lease.task_id, &lease.lease_token, &good, T0 + 1)
        .expect("retry");
    let other = reborn_coordinator::store::CopyReport {
        remove_code: "other".into(),
        ..good.clone()
    };
    assert!(matches!(
        f.store
            .report_copy(&f.worker, lease.task_id, &lease.lease_token, &other, T0 + 2),
        Err(reborn_coordinator::store::StoreError::Conflict)
    ));

    // The task waits as `reported`, not done.
    let tasks = f.store.list_copy_tasks().expect("list");
    assert_eq!(tasks[0].state, "reported");
    assert_eq!(
        tasks[0].staging_url.as_deref(),
        Some("https://1fichier.com/?abcdef123456")
    );

    // The lease is spent: the NZB no longer opens and one report is the limit.
    assert!(
        f.store
            .copy_task_nzb(&f.worker, lease.task_id, &lease.lease_token, T0)
            .is_err()
    );
    assert!(f.store.claim_copy(&f.worker, T0).expect("claim").is_none());
}

#[test]
fn report_rejects_bad_url_and_size() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");
    let lease = f
        .store
        .claim_copy(&f.worker, T0)
        .expect("claim")
        .expect("lease");

    let bad_url = reborn_coordinator::store::CopyReport {
        staging_url: "https://evil.example/?abc".into(),
        remove_code: "rm".into(),
        size: 10,
        whirlpool: "wh".into(),
    };
    assert!(
        f.store
            .report_copy(&f.worker, lease.task_id, &lease.lease_token, &bad_url, T0)
            .is_err()
    );

    let bad_size = reborn_coordinator::store::CopyReport {
        staging_url: "https://1fichier.com/?abcdef123456".into(),
        remove_code: "rm".into(),
        size: 11,
        whirlpool: "wh".into(),
    };
    assert!(
        f.store
            .report_copy(&f.worker, lease.task_id, &lease.lease_token, &bad_size, T0)
            .is_err()
    );

    // The lease is still good after a rejected report.
    assert_eq!(
        f.store.list_copy_tasks().expect("list")[0].state,
        "assigned"
    );
}

#[test]
fn fail_requeues_and_gives_up() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");
    let lease = f
        .store
        .claim_copy(&f.worker, T0)
        .expect("claim")
        .expect("lease");

    f.store
        .fail_copy(
            &f.worker,
            lease.task_id,
            &lease.lease_token,
            "boom",
            false,
            T0,
        )
        .expect("fail");
    let task = &f.store.list_copy_tasks().expect("list")[0];
    assert_eq!(task.state, "pending");
    assert_eq!(task.attempts, 1);

    // Not offered again to the same worker, and not before the backoff.
    assert!(
        f.store
            .claim_copy(&f.worker, T0 + 3600)
            .expect("claim")
            .is_none()
    );
    assert!(
        f.store
            .claim_copy("worker-2", T0 + 1)
            .expect("claim")
            .is_none()
    );

    let other = f
        .store
        .claim_copy("worker-2", T0 + 61)
        .expect("claim")
        .expect("lease");
    f.store
        .fail_copy(
            "worker-2",
            other.task_id,
            &other.lease_token,
            "nope",
            false,
            T0 + 61,
        )
        .expect("fail");
    let task = &f.store.list_copy_tasks().expect("list")[0];
    assert_eq!(task.state, "pending");
    assert_eq!(task.attempts, 2);

    let third = f
        .store
        .claim_copy(&f.worker, T0 + 122)
        .expect("claim")
        .expect("lease");
    f.store
        .fail_copy(
            &f.worker,
            third.task_id,
            &third.lease_token,
            "boom",
            false,
            T0 + 122,
        )
        .expect("fail");
    let task = &f.store.list_copy_tasks().expect("list")[0];
    assert_eq!(task.state, "failed");
    assert_eq!(task.attempts, 3);
}

#[test]
fn one_task_at_a_time_and_lease_renewal() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");
    let second = local_upload(&f, "b", 20, "b");
    f.store.enqueue_copy(second, T0).expect("enqueue");

    let lease = f
        .store
        .claim_copy(&f.worker, T0)
        .expect("claim")
        .expect("lease");
    // A live lease blocks the next claim, even with another task pending.
    assert!(f.store.claim_copy(&f.worker, T0).expect("claim").is_none());
    // Another worker takes the second task.
    let other = f
        .store
        .claim_copy("worker-2", T0)
        .expect("claim")
        .expect("lease");
    assert_ne!(other.catalog_file_id, lease.catalog_file_id);

    // Renewing keeps the lease alive past its original expiry.
    let renewed = f
        .store
        .renew_copy(&f.worker, lease.task_id, &lease.lease_token, T0 + 10)
        .expect("renew");
    assert_eq!(renewed, T0 + 10 + 300);
    let report = reborn_coordinator::store::CopyReport {
        staging_url: "https://1fichier.com/?abcdef123456".into(),
        remove_code: "rm".into(),
        size: 10,
        whirlpool: "wh".into(),
    };
    f.store
        .report_copy(
            &f.worker,
            lease.task_id,
            &lease.lease_token,
            &report,
            T0 + 11,
        )
        .expect("report after renew");
}

#[test]
fn expired_leases_spend_attempts() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");
    let mut t = T0;
    for _ in 0..3 {
        let lease = f
            .store
            .claim_copy(&f.worker, t)
            .expect("claim")
            .expect("lease");
        t = lease.lease_expires_at + 1;
        f.store.reap_expired(t).expect("reap");
    }
    let task = &f.store.list_copy_tasks().expect("list")[0];
    assert_eq!(task.state, "failed");
    assert_eq!(task.attempts, 3);
}

#[test]
fn a_late_report_from_an_expired_lease_is_lease_invalid() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");
    let a = f
        .store
        .claim_copy("worker-a", T0)
        .expect("claim")
        .expect("lease");
    let t = a.lease_expires_at + 1;
    f.store.reap_expired(t).expect("reap");
    let b = f
        .store
        .claim_copy("worker-b", t)
        .expect("claim")
        .expect("lease");
    assert_eq!(b.task_id, a.task_id);

    let report = reborn_coordinator::store::CopyReport {
        staging_url: "https://1fichier.com/?abcdef123456".into(),
        remove_code: "rm".into(),
        size: 10,
        whirlpool: "wh".into(),
    };
    assert!(matches!(
        f.store
            .report_copy("worker-a", a.task_id, &a.lease_token, &report, t),
        Err(reborn_coordinator::store::StoreError::LeaseInvalid)
    ));
}

#[test]
fn release_returns_the_task_without_spending_an_attempt() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");
    let lease = f
        .store
        .claim_copy(&f.worker, T0)
        .expect("claim")
        .expect("lease");

    // The claim says which file of the NZB to upload.
    assert_eq!(lease.publish_name, "a.mkv");
    assert_eq!(lease.size, 10);
    assert_eq!(
        lease.sha256.as_deref(),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );

    f.store
        .fail_copy(
            &f.worker,
            lease.task_id,
            &lease.lease_token,
            "ip locked",
            true,
            T0 + 1,
        )
        .expect("release");
    let task = &f.store.list_copy_tasks().expect("list")[0];
    assert_eq!(task.state, "pending");
    assert_eq!(task.attempts, 0);

    // Released for anyone, the same worker included.
    let again = f
        .store
        .claim_copy(&f.worker, T0 + 2)
        .expect("claim")
        .expect("lease");
    assert_eq!(again.task_id, lease.task_id);
}

#[test]
fn deferred_copies_give_up_and_reset() {
    let f = setup();
    let id = local_upload(&f, "a", 10, "a");
    f.store.enqueue_copy(id, T0).expect("enqueue");
    let lease = f
        .store
        .claim_copy(&f.worker, T0)
        .expect("claim")
        .expect("lease");
    let report = reborn_coordinator::store::CopyReport {
        staging_url: "https://1fichier.com/?abcdef123456".into(),
        remove_code: "rm".into(),
        size: 10,
        whirlpool: "wh".into(),
    };
    f.store
        .report_copy(&f.worker, lease.task_id, &lease.lease_token, &report, T0)
        .expect("report");

    for i in 0..4 {
        assert!(
            !f.store
                .defer_copy(lease.task_id, "net", T0 + 10 + i, T0 + 10 + i)
                .expect("defer")
        );
    }
    assert!(
        f.store
            .defer_copy(lease.task_id, "net", T0 + 20, T0 + 20)
            .expect("defer")
    );
    f.store
        .reject_copy(lease.task_id, "copy: net", T0 + 21)
        .expect("reject");
    let task = &f.store.list_copy_tasks().expect("list")[0];
    assert_eq!(task.state, "pending");
    assert_eq!(task.attempts, 1);

    // Re-reported: the deferral count starts again.
    let again = f
        .store
        .claim_copy(&f.worker, T0 + 100)
        .expect("claim")
        .expect("lease");
    f.store
        .report_copy(
            &f.worker,
            again.task_id,
            &again.lease_token,
            &report,
            T0 + 100,
        )
        .expect("report");
    assert!(
        !f.store
            .defer_copy(again.task_id, "net", T0 + 110, T0 + 110)
            .expect("defer")
    );
}
