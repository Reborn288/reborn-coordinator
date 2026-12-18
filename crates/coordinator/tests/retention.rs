//! History retention keeps what the queue still reads and drops the rest.

use reborn_coordinator::store::*;
use reborn_protocol::{CompleteRequest, CompletedFile};
use rusqlite::{Connection, params};

const T0: i64 = 1_800_000_000;
const DAY: i64 = 24 * 60 * 60;

fn settings() -> QueueSettings {
    QueueSettings {
        lease_secs: 100,
        heartbeat_secs: 30,
        max_attempts: 3,
    }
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

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Runs whole sweeps with a tiny window so the rowid paging is exercised.
fn prune_all(s: &Store, now: i64) -> Vec<(Pruned, usize)> {
    let mut out = Vec::new();
    for kind in Pruned::ALL {
        let mut cursor = s.prune_start(kind).unwrap();
        let mut total = 0;
        loop {
            let step = s.prune_step(kind, cursor, 3, now).unwrap();
            total += step.deleted;
            match step.next {
                Some(n) => cursor = n,
                None => break,
            }
        }
        out.push((kind, total));
    }
    out
}

#[test]
fn retention_keeps_open_work_and_recent_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("coordinator.db");
    let s = Store::open(&db, settings()).unwrap();
    // Events are appended in time order: old ones first.
    {
        let side = reborn_coordinator::store::split::connect(&db).unwrap();
        for i in 0..10 {
            side.execute(
                "INSERT INTO events (at, kind) VALUES (?1, 'old')",
                [T0 - 40 * DAY + i],
            )
            .unwrap();
        }
        // A week and a bit ago: past the events' 7 days (the rest keep 30).
        side.execute(
            "INSERT INTO events (at, kind) VALUES (?1, 'old')",
            [T0 - 8 * DAY],
        )
        .unwrap();
        // Within the week.
        side.execute(
            "INSERT INTO events (at, kind) VALUES (?1, 'new')",
            [T0 - 6 * DAY],
        )
        .unwrap();
    }
    s.import_links(
        "https://hoster.example/done\nhttps://hoster.example/open",
        0,
        T0,
    )
    .unwrap();
    let e = s.create_enrollment_token("t", 3600, T0).unwrap();
    let (w, _) = s.register_worker(&e, "w", "test", "0.1", T0).unwrap();
    let done = s.claim(&w, T0).unwrap().unwrap().assignment;
    let nzb = s
        .complete(&w, &complete_req(&done), dir.path(), T0 + 1)
        .unwrap();
    let open = s.claim(&w, T0 + 2).unwrap().unwrap().assignment;
    assert_ne!(done.job_id, open.job_id);

    let side = reborn_coordinator::store::split::connect(&db).unwrap();
    let old = T0 - 40 * DAY;
    // A closed lease of the finished job and one of the open job, both old.
    side.execute(
        "UPDATE assignments SET ended_at = ?1 WHERE id = ?2",
        params![old, done.assignment_id],
    )
    .unwrap();
    side.execute(
        "INSERT INTO assignments (id, job_id, worker_id, lease_token_hash, attempt, state, assigned_at, expires_at, ended_at)
         VALUES ('old-open', ?1, ?2, 'x', 1, 'expired', ?3, ?3, ?3)",
        params![open.job_id, w, old],
    )
    .unwrap();
    // Down reports: an old one of the finished job, a fresh one of it, and
    // an old one of the open job.
    for (job, account, at) in [
        (&done.job_id, "a1", old),
        (&done.job_id, "a2", T0),
        (&open.job_id, "a3", old),
    ] {
        side.execute(
            "INSERT INTO job_unavailable_reports (job_id, account, worker_id, reported_at) VALUES (?1, ?2, ?3, ?4)",
            params![job, account, w, at],
        )
        .unwrap();
    }
    side.execute("INSERT INTO events (at, kind) VALUES (?1, 'new')", [T0])
        .unwrap();
    // Replica reports: an old one of a past round, an old one of the
    // current round and a recent one of a past round.
    side.execute(
        "UPDATE replica_checks SET version = 2 WHERE nzb_id = ?1",
        [&nzb],
    )
    .unwrap();
    for (id, version, at) in [(1, 1, old), (2, 2, old), (3, 1, T0)] {
        side.execute(
            "INSERT INTO replica_reports (id, task_id, nzb_id, version, first_segment, stage, first_idx, end_idx,
                checker, account_id, token_hash, checked_at, segments_present, segments_total, bodies_ok,
                bodies_sampled, result, elapsed_ms)
             VALUES (?1, 1, ?2, ?3, 0, 'primary', 0, 1, 'c', 'acc', ?4, ?5, 1, 1, 1, 1, 'ok', 1)",
            params![id, nzb, version, format!("tok{id}"), at],
        )
        .unwrap();
    }
    let events_before = count(&side, "SELECT COUNT(*) FROM events");

    let pruned = prune_all(&s, T0);

    // Events older than a week gone, the week's kept.
    assert_eq!(
        count(&side, "SELECT COUNT(*) FROM events WHERE kind = 'new'"),
        2
    );
    assert_eq!(
        count(&side, "SELECT COUNT(*) FROM events WHERE kind = 'old'"),
        0
    );
    assert!(count(&side, "SELECT COUNT(*) FROM events") < events_before);
    // The finished job's closed lease goes; the open job keeps every lease,
    // the active one included.
    let left: Vec<String> = side
        .prepare("SELECT id FROM assignments ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut want = vec![open.assignment_id.clone(), "old-open".to_string()];
    want.sort();
    assert_eq!(left, want);
    // Down reports: the open job keeps its old one; the finished job keeps
    // only the one inside the grace period.
    let reports: Vec<String> = side
        .prepare("SELECT account FROM job_unavailable_reports ORDER BY account")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(reports, ["a2", "a3"]);
    // Replica reports: only the old one of a past round goes.
    let ids: Vec<i64> = side
        .prepare("SELECT id FROM replica_reports ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ids, [2, 3]);
    assert!(
        pruned
            .iter()
            .any(|(k, n)| *k == Pruned::ReplicaReports && *n == 1)
    );

    // A second sweep finds nothing more and the queue still works.
    assert!(prune_all(&s, T0).iter().all(|(_, n)| *n == 0));
    assert_eq!(s.job(&open.job_id).unwrap().id, open.job_id);
}

#[test]
fn confirmed_down_reports_wait_for_the_whole_jobs_grace_and_no_active_lease() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("coordinator.db");
    let s = Store::open(&db, settings()).unwrap();
    let cases = [
        ("eligible", "failed", LINK_UNAVAILABLE_ERROR),
        (
            "legacy",
            "failed",
            "link unavailable: reported down by 3 different accounts",
        ),
        ("fresh", "failed", LINK_UNAVAILABLE_ERROR),
        ("boundary", "failed", LINK_UNAVAILABLE_ERROR),
        ("leased", "failed", LINK_UNAVAILABLE_ERROR),
        ("other-error", "failed", "error: link unavailable"),
        ("retrying", "retrying", LINK_UNAVAILABLE_ERROR),
        ("pending", "pending", LINK_UNAVAILABLE_ERROR),
    ];
    let links = cases
        .iter()
        .map(|(name, _, _)| format!("https://hoster.example/{name}"))
        .collect::<Vec<_>>()
        .join("\n");
    s.import_links(&links, 0, T0).unwrap();
    let enrollment = s.create_enrollment_token("fixture", 3600, T0).unwrap();
    let (worker, _) = s
        .register_worker(&enrollment, "worker", "test", "0.1", T0)
        .unwrap();
    let side = split::connect(&db).unwrap();
    for (name, state, marker) in cases {
        side.execute(
            "UPDATE jobs SET state = ?2, last_error = ?3 WHERE link = ?1",
            params![format!("https://hoster.example/{name}"), state, marker],
        )
        .unwrap();
        side.execute(
            "INSERT INTO job_unavailable_reports (job_id, account, worker_id, reported_at)
             SELECT id, 'old', ?2, ?3 FROM jobs WHERE link = ?1",
            params![
                format!("https://hoster.example/{name}"),
                worker,
                T0 - 3 * DAY
            ],
        )
        .unwrap();
    }
    // Insert the newest evidence outside the rowid window with the older
    // reports. The cutoff applies to the whole job.
    for (name, reported_at) in [("fresh", T0 - DAY), ("boundary", T0 - 2 * DAY)] {
        side.execute(
            "INSERT INTO job_unavailable_reports (job_id, account, worker_id, reported_at)
             SELECT id, 'newer', ?2, ?3 FROM jobs WHERE link = ?1",
            params![
                format!("https://hoster.example/{name}"),
                worker,
                reported_at
            ],
        )
        .unwrap();
    }
    side.execute(
        "INSERT INTO assignments (id, job_id, worker_id, lease_token_hash, attempt,
             state, assigned_at, expires_at)
         SELECT 'active-lease', id, ?1, 'x', 1, 'active', ?2, ?2 + 100
         FROM jobs WHERE link = 'https://hoster.example/leased'",
        params![worker, T0],
    )
    .unwrap();
    let report_counts = || {
        side.prepare(
            "SELECT j.link, COUNT(*) FROM job_unavailable_reports r
             JOIN jobs j ON j.id = r.job_id GROUP BY j.link ORDER BY j.link",
        )
        .unwrap()
        .query_map([], |r| {
            let link: String = r.get(0)?;
            Ok((
                link.rsplit('/').next().unwrap().to_string(),
                r.get::<_, i64>(1)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    assert!(prune_all(&s, T0).contains(&(Pruned::UnavailableReports, 2)));
    let left = report_counts();
    assert_eq!(
        left.iter()
            .map(|(name, n)| (name.as_str(), *n))
            .collect::<Vec<_>>(),
        [
            ("boundary", 2),
            ("fresh", 2),
            ("leased", 1),
            ("other-error", 1),
            ("pending", 1),
            ("retrying", 1),
        ]
    );
    side.execute(
        "UPDATE assignments SET state = 'expired', ended_at = ?1 WHERE id = 'active-lease'",
        [T0 + 1],
    )
    .unwrap();
    assert!(prune_all(&s, T0 + 1).contains(&(Pruned::UnavailableReports, 3)));
    let left = report_counts();
    assert_eq!(
        left.iter()
            .map(|(name, n)| (name.as_str(), *n))
            .collect::<Vec<_>>(),
        [
            ("fresh", 2),
            ("other-error", 1),
            ("pending", 1),
            ("retrying", 1)
        ]
    );
}

/// A pass stops a table once it deleted `max_rows`; the next pass resumes.
#[tokio::test]
async fn a_pass_deletes_at_most_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("coordinator.db");
    let s = Store::open(&db, settings()).unwrap();
    let now = reborn_coordinator::api::now();
    let side = reborn_coordinator::store::split::connect(&db).unwrap();
    for i in 0..10 {
        side.execute(
            "INSERT INTO events (at, kind) VALUES (?1, 'old')",
            [now - 40 * DAY + i],
        )
        .unwrap();
    }
    let pause = std::time::Duration::ZERO;
    let first = reborn_coordinator::prune_history(&s, 2, 4, pause).await;
    assert!(first.contains(&(Pruned::Events, 4)), "{first:?}");
    assert_eq!(count(&side, "SELECT COUNT(*) FROM events"), 6);
    let second = reborn_coordinator::prune_history(&s, 2, 100, pause).await;
    assert!(second.contains(&(Pruned::Events, 6)), "{second:?}");
    assert_eq!(count(&side, "SELECT COUNT(*) FROM events"), 0);
}
