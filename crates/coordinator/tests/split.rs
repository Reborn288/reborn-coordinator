//! The single-file database splits into queue, catalog and history.

use reborn_coordinator::store::split::{self, CATALOG_TABLES, HISTORY_TABLES};
use reborn_coordinator::store::*;
use reborn_protocol::{CompleteRequest, CompletedFile, FailRequest};
use rusqlite::{Connection, params};
use rusqlite_migration::{M, Migrations};
use sha2::Digest;

const DAY: i64 = 24 * 60 * 60;

fn settings() -> QueueSettings {
    QueueSettings {
        lease_secs: 100,
        heartbeat_secs: 30,
        max_attempts: 3,
    }
}

fn now() -> i64 {
    reborn_coordinator::api::now()
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn digest(path: &std::path::Path) -> Vec<u8> {
    sha2::Sha256::digest(std::fs::read(path).unwrap()).to_vec()
}

fn nzb_xml(id: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;a.bin&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{id}@x</segment></segments></file></nzb>"#
    )
}

fn complete_req(a: &reborn_protocol::Assignment) -> CompleteRequest {
    CompleteRequest {
        assignment_id: a.assignment_id.clone(),
        lease_token: a.lease_token.clone(),
        nzb_xml: nzb_xml(&a.job_id),
        files: vec![CompletedFile {
            original_name: "a.bin".into(),
            publish_name: "a.bin".into(),
            size: 10,
            sha256: "c".repeat(64),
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

/// A `coordinator.db` as 0.1.51 leaves it, with rows in every file's tables.
fn legacy_db(path: &std::path::Path, t: i64) {
    let mut c = Connection::open(path).unwrap();
    c.pragma_update(None, "journal_mode", "WAL").unwrap();
    Migrations::new(MIGRATIONS.iter().map(|m| M::up(m)).collect())
        .to_latest(&mut c)
        .unwrap();
    c.execute_batch(&format!(
        "INSERT INTO workers (id, name, token_hash, platform, app_version, status, last_seen, created_at)
           VALUES ('w1', 'w', 'h', 'test', '0.1', 'available', {t}, {t});
         INSERT INTO jobs (id, link, normalized_link, state, created_at, updated_at, kind, tmdb_id, season, episode)
           VALUES ('j1', 'l1', 'l1', 'pending', {t}, {t}, 'series', 7, 1, 1),
                  ('j2', 'l2', 'l2', 'completed', {t}, {t}, 'movie', 8, NULL, NULL);
         INSERT INTO nzbs (id, job_id, provenance, state, size, xml_sha256, created_at)
           VALUES ('n2', 'j2', 'local_generated', 'complete', 1, 'x', {t});
         INSERT INTO catalog_files (id, job_id, nzb_id, original_name, publish_name, size, provenance,
             confidence, published_at, kind, tmdb_id)
           VALUES (41, 'j2', 'n2', 'a', 'a', 1, 'local_generated', 'confirmed', {t}, 'movie', 8);
         INSERT INTO job_unavailable_reports (job_id, account, worker_id, reported_at)
           VALUES ('j1', 'acc', 'w1', {t});
         INSERT INTO events (at, kind) VALUES ({old}, 'old'), ({t}, 'new');
         INSERT INTO content_genres (kind, tmdb_id, genre_id) VALUES ('movie', 8, 28);",
        old = t - 30 * DAY
    ))
    .unwrap();
}

#[test]
fn the_legacy_file_is_split_by_copy_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("coordinator.db");
    let t = now();
    legacy_db(&legacy, t);
    // as on a stopped coordinator: no WAL left behind
    Connection::open(&legacy)
        .unwrap()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
        .unwrap();
    let before = digest(&legacy);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let rows_before = count(
        &Connection::open(&legacy).unwrap(),
        "SELECT (SELECT COUNT(*) FROM jobs) + (SELECT COUNT(*) FROM catalog_files)",
    );
    let s = Store::open(&legacy, settings()).unwrap();
    // its data is left as it was; only the header says it was split, so a
    // coordinator up to 0.1.51 refuses it instead of running on stale data
    assert_ne!(digest(&legacy), before);
    {
        let mut old = Connection::open(&legacy).unwrap();
        assert_eq!(count(&old, "PRAGMA user_version"), split::LEGACY_SPLIT_MARK);
        assert_eq!(
            count(
                &old,
                "SELECT (SELECT COUNT(*) FROM jobs) + (SELECT COUNT(*) FROM catalog_files)"
            ),
            rows_before
        );
        assert!(
            Migrations::new(MIGRATIONS.iter().map(|m| M::up(m)).collect())
                .to_latest(&mut old)
                .is_err(),
            "the previous coordinator refuses the split file"
        );
    }
    let marked = digest(&legacy);
    for f in ["queue.db", "catalog.db", "history.db"] {
        assert!(dir.path().join(f).is_file(), "{f}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(f))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{f} keeps the old file's permissions");
        }
    }

    // each table landed in its own file
    let q = Connection::open(dir.path().join("queue.db")).unwrap();
    let cat = Connection::open(dir.path().join("catalog.db")).unwrap();
    let hist = Connection::open(dir.path().join("history.db")).unwrap();
    let has = |c: &Connection, t: &str| {
        count(
            c,
            &format!("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '{t}'"),
        ) == 1
    };
    for t in CATALOG_TABLES.iter().filter(|t| **t != "catalog_events") {
        assert!(has(&cat, t) && !has(&q, t) && !has(&hist, t), "{t}");
    }
    // the audit trail moves on to history.db right after the split (see
    // tests/slim.rs): its old rows wait in catalog.db to be moved over
    assert!(has(&hist, "catalog_events") && !has(&cat, "catalog_events"));
    assert!(has(&cat, "catalog_events_old"));
    for t in HISTORY_TABLES {
        assert!(has(&hist, t) && !has(&q, t) && !has(&cat, t), "{t}");
    }
    assert!(has(&q, "jobs") && has(&q, "workers") && has(&q, "replica_checks"));

    // rows came along (old events excepted), seeds and generated columns too
    assert_eq!(count(&q, "SELECT COUNT(*) FROM jobs"), 2);
    assert_eq!(count(&cat, "SELECT COUNT(*) FROM catalog_files"), 1);
    assert_eq!(count(&cat, "SELECT COUNT(*) FROM genres"), 27);
    assert_eq!(count(&cat, "SELECT COUNT(*) FROM content_genres"), 1);
    assert_eq!(
        count(&hist, "SELECT COUNT(*) FROM job_unavailable_reports"),
        1
    );
    assert_eq!(
        count(&hist, "SELECT COUNT(*) FROM events WHERE kind = 'new'"),
        1
    );
    assert_eq!(
        count(&hist, "SELECT COUNT(*) FROM events WHERE kind = 'old'"),
        0
    );
    assert!(
        count(
            &q,
            "SELECT COUNT(*) FROM jobs WHERE quality_rank IS NOT NULL"
        ) == 2
    );

    // AUTOINCREMENT goes on from the copied ids
    let side = split::connect(&legacy).unwrap();
    side.execute(
        "INSERT INTO catalog_files (nzb_id, original_name, publish_name, size, provenance, confidence, published_at)
         VALUES ('n2', 'b', 'b', 1, 'local_generated', 'confirmed', ?1)",
        [t],
    )
    .unwrap();
    assert!(count(&side, "SELECT MAX(id) FROM catalog_files") > 41);

    // reopening finds the split files and does not split again
    drop(side);
    drop(s);
    let again = Store::open(&legacy, settings()).unwrap();
    assert_eq!(again.job("j2").unwrap().state, "completed");
    assert_eq!(digest(&legacy), marked, "not written again");
    drop(again);

    // without the split files, the marked file is not split a second time
    for f in ["queue.db", "catalog.db", "history.db"] {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(dir.path().join(format!("{f}{suffix}")));
        }
    }
    assert!(Store::open(&legacy, settings()).is_err());
}

#[test]
fn a_half_split_store_refuses_to_start_over() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("catalog.db"), b"").unwrap();
    assert!(Store::open(&dir.path().join("coordinator.db"), settings()).is_err());
}

#[test]
fn deletes_clean_up_what_other_files_held() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("coordinator.db");
    let s = Store::open(&db, settings()).unwrap();
    let t = now();
    s.import_links("https://h.example/a\nhttps://h.example/b", 0, t)
        .unwrap();
    let e = s.create_enrollment_token("t", 3600, t).unwrap();
    let (w, _) = s.register_worker(&e, "w", "test", "0.1", t).unwrap();
    let done = s.claim(&w, t).unwrap().unwrap().assignment;
    let nzb = s
        .complete(&w, &complete_req(&done), dir.path(), t + 1)
        .unwrap();
    let other = s.claim(&w, t + 2).unwrap().unwrap().assignment;
    s.fail(
        &w,
        &FailRequest {
            assignment_id: other.assignment_id.clone(),
            lease_token: other.lease_token.clone(),
            error: "down".into(),
            retryable: true,
            retry_after_secs: Some(60),
            source_account: None,
            release: false,
            source_banned: false,
        },
        t + 3,
    )
    .unwrap();

    let side = split::connect(&db).unwrap();
    side.execute(
        "INSERT INTO replica_reports (task_id, nzb_id, version, first_segment, stage, first_idx, end_idx,
            checker, account_id, token_hash, checked_at, segments_present, segments_total, bodies_ok,
            bodies_sampled, result, elapsed_ms)
         VALUES (1, ?1, 0, 0, 'primary', 0, 1, 'c', 'acc', 'tok', ?2, 1, 1, 1, 1, 'ok', 1)",
        params![nzb, t],
    )
    .unwrap();
    assert_eq!(count(&side, "SELECT COUNT(*) FROM replica_checks"), 1);
    assert!(
        count(
            &side,
            &format!(
                "SELECT COUNT(*) FROM job_unavailable_reports WHERE job_id = '{}'",
                other.job_id
            )
        ) >= 1
    );

    // deleting the failed job drops its down reports (history.db)
    s.delete_job(&other.job_id, t + 4).unwrap();
    assert_eq!(
        count(&side, "SELECT COUNT(*) FROM job_unavailable_reports"),
        0
    );

    // deleting the last catalog entry of an NZB drops its replica checking
    // (queue.db) and reports (history.db)
    let file: i64 = side
        .query_row(
            "SELECT id FROM catalog_files WHERE nzb_id = ?1",
            [&nzb],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        s.delete_catalog(file, t + 5).unwrap().as_deref(),
        Some(nzb.as_str())
    );
    assert_eq!(count(&side, "SELECT COUNT(*) FROM replica_checks"), 0);
    assert_eq!(count(&side, "SELECT COUNT(*) FROM replica_reports"), 0);
    assert_eq!(count(&side, "SELECT COUNT(*) FROM nzbs"), 0);
}

/// The triggers that keep `jobs.repeated` current run on the store's
/// writer although jobs and catalog are in different files.
#[test]
fn publishing_marks_the_same_content_as_repeated_across_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("coordinator.db");
    let s = Store::open(&db, settings()).unwrap();
    let t = now();
    s.import_links("https://h.example/a\nhttps://h.example/b", 0, t)
        .unwrap();
    // both links are the same film (set without triggers on a plain
    // connection, as an identification would)
    let side = split::connect(&db).unwrap();
    side.execute("UPDATE jobs SET kind = 'movie', tmdb_id = 603", [])
        .unwrap();
    let e = s.create_enrollment_token("t", 3600, t).unwrap();
    let (w, _) = s.register_worker(&e, "w", "test", "0.1", t).unwrap();
    let a = s.claim(&w, t).unwrap().unwrap().assignment;
    let other: String = side
        .query_row("SELECT id FROM jobs WHERE id != ?1", [&a.job_id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        count(
            &side,
            &format!("SELECT repeated FROM jobs WHERE id = '{other}'")
        ),
        1,
        "the film is being uploaded (jobs_repeated_siblings)"
    );
    s.complete(&w, &complete_req(&a), dir.path(), t + 1)
        .unwrap();
    // the catalog now has it: still repeated, now through catalog_files
    side.execute(
        "UPDATE jobs SET state = 'cancelled' WHERE id = ?1",
        [&a.job_id],
    )
    .unwrap();
    s.retry_job(&other, t + 2).ok();
    assert_eq!(
        count(
            &side,
            &format!("SELECT repeated FROM jobs WHERE id = '{other}'")
        ),
        1,
        "catalog_files in catalog.db marks it (TEMP trigger on the writer)"
    );
}

/// What a crash in the middle of a commit across files can leave behind is
/// repaired at start; finished work is left alone.
#[test]
fn reconcile_repairs_half_written_publishes_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("coordinator.db");
    let s = Store::open(&db, settings()).unwrap();
    let t = now();
    s.import_links(
        "https://h.example/a\nhttps://h.example/b\nhttps://h.example/c",
        0,
        t,
    )
    .unwrap();
    let e = s.create_enrollment_token("t", 3600, t).unwrap();
    let (w, _) = s.register_worker(&e, "w", "test", "0.1", t).unwrap();
    let mut done = vec![];
    for i in 0..3 {
        let a = s.claim(&w, t + i).unwrap().unwrap().assignment;
        let nzb = s
            .complete(&w, &complete_req(&a), dir.path(), t + i)
            .unwrap();
        done.push((a, nzb));
    }
    assert_eq!(s.reconcile(t + 10).unwrap(), split::Reconciled::default());

    let side = split::connect(&db).unwrap();
    // 0: only the catalog half was kept (the queue still has it running)
    let (a0, nzb0) = &done[0];
    side.execute_batch(&format!(
        "UPDATE jobs SET state = 'running', nzb_id = NULL, completed_at = NULL WHERE id = '{job}';
         UPDATE assignments SET state = 'active', completed_nzb_id = NULL, ended_at = NULL WHERE id = '{asg}';
         DELETE FROM job_nzbs WHERE nzb_id = '{nzb0}';",
        job = a0.job_id,
        asg = a0.assignment_id
    ))
    .unwrap();
    // 1: only the queue half was kept
    let (a1, nzb1) = &done[1];
    side.execute("DELETE FROM catalog_files WHERE nzb_id = ?1", [nzb1])
        .unwrap();
    side.execute("DELETE FROM nzbs WHERE id = ?1", [nzb1])
        .unwrap();

    let r = s.reconcile(t + 20).unwrap();
    assert_eq!(r.orphan_nzbs, vec![nzb0.clone()]);
    assert_eq!(r.lost_jobs, vec![a1.job_id.clone()]);
    assert_eq!(
        count(
            &side,
            &format!("SELECT COUNT(*) FROM catalog_files WHERE nzb_id = '{nzb0}'")
        ),
        0
    );
    assert_eq!(s.job(&a1.job_id).unwrap().state, "failed");
    // 2: untouched
    let (a2, nzb2) = &done[2];
    assert_eq!(s.job(&a2.job_id).unwrap().state, "completed");
    assert_eq!(
        count(
            &side,
            &format!("SELECT COUNT(*) FROM nzbs WHERE id = '{nzb2}'")
        ),
        1
    );
    // the worker's retry publishes job 0 again
    let again = s
        .complete(&w, &complete_req(a0), dir.path(), t + 30)
        .unwrap();
    assert_ne!(&again, nzb0);
    assert_eq!(s.job(&a0.job_id).unwrap().state, "completed");
    // and a second pass finds nothing
    assert_eq!(s.reconcile(t + 40).unwrap(), split::Reconciled::default());
    // a deleted job leaves its NZB in the catalog, untouched by reconcile
    side.execute(
        "UPDATE jobs SET state = 'cancelled' WHERE id = ?1",
        [&a2.job_id],
    )
    .unwrap();
    s.delete_job(&a2.job_id, t + 50).unwrap();
    assert_eq!(s.reconcile(t + 60).unwrap(), split::Reconciled::default());
    assert_eq!(
        count(
            &side,
            &format!("SELECT COUNT(*) FROM nzbs WHERE id = '{nzb2}'")
        ),
        1
    );
}

/// The catalog names no job: a «Colaborar» upload and a manual one leave
/// rows of the same shape, and which job produced an NZB is the queue's.
#[test]
fn the_catalog_holds_no_queue_ids() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("coordinator.db");
    let s = Store::open(&db, settings()).unwrap();
    let t = now();
    s.import_links("https://h.example/a", 0, t).unwrap();
    let e = s.create_enrollment_token("t", 3600, t).unwrap();
    let (w, _) = s.register_worker(&e, "w", "test", "0.1", t).unwrap();
    let a = s.claim(&w, t).unwrap().unwrap().assignment;
    let nzb = s
        .complete(&w, &complete_req(&a), dir.path(), t + 1)
        .unwrap();
    let cat = Connection::open(dir.path().join("catalog.db")).unwrap();
    for table in ["nzbs", "catalog_files"] {
        let cols: Vec<String> = cat
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap()
            .query_map([], |r| r.get(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!cols.iter().any(|c| c == "job_id"), "{table}: {cols:?}");
    }
    let side = split::connect(&db).unwrap();
    let producer: String = side
        .query_row(
            "SELECT job_id FROM job_nzbs WHERE nzb_id = ?1",
            [&nzb],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(producer, a.job_id);
    // the panel still sees the job of each catalog row
    let rows = s.catalog(None, None, 10).unwrap();
    assert_eq!(rows[0].job_id.as_deref(), Some(a.job_id.as_str()));
}

#[test]
fn empty_files_next_to_the_old_database_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("coordinator.db");
    legacy_db(&legacy, now());
    for f in ["queue.db", "catalog.db", "history.db"] {
        std::fs::write(dir.path().join(f), b"").unwrap();
    }
    assert!(Store::open(&legacy, settings()).is_err());
}
