//! Upload speed per worker across jobs (average over a few minutes) and the
//! highest speed measured, shown in the panel's Workers page.

use reborn_coordinator::store::*;
use reborn_protocol::{Assignment, CompleteRequest, CompletedFile, ProgressReport};

const T0: i64 = 1_800_000_000;
const OFFLINE: i64 = 300;
const MB: u64 = 1_000_000;

fn store() -> Store {
    Store::open_in_memory(QueueSettings {
        lease_secs: 100,
        heartbeat_secs: 30,
        max_attempts: 3,
    })
    .unwrap()
}

fn worker(s: &Store, name: &str) -> String {
    let e = s.create_enrollment_token("t", 3600, T0).unwrap();
    s.register_worker(&e, name, "test", "0.1", T0).unwrap().0
}

fn beat(s: &Store, w: &str, a: &Assignment, uploaded: u64, at: i64) {
    let p = ProgressReport {
        bytes_total: 2_000 * MB,
        bytes_confirmed: uploaded,
        bytes_downloaded: uploaded,
        bytes_uploaded: uploaded,
        segments_total: 1,
        segments_confirmed: 0,
    };
    let (_, stop) = s
        .heartbeat(w, &a.assignment_id, &a.lease_token, &p, None, at)
        .unwrap();
    assert!(stop.is_none());
}

fn complete(s: &Store, w: &str, a: &Assignment, uploaded: u64, at: i64) {
    let dir = tempfile::tempdir().unwrap();
    let xml = format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;p0&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{}-0@x</segment></segments></file></nzb>"#,
        a.job_id
    );
    let req = CompleteRequest {
        assignment_id: a.assignment_id.clone(),
        lease_token: a.lease_token.clone(),
        nzb_xml: xml,
        files: vec![CompletedFile {
            original_name: "file.mkv".into(),
            publish_name: "p0".into(),
            size: uploaded,
            sha256: format!("{:064x}", 1),
            sample_hash: None,
            original_path: Vec::new(),
            media_info: None,
        }],
        source_id: None,
        bytes_downloaded: uploaded,
        bytes_uploaded: uploaded,
        verification: None,
    };
    s.complete(w, &req, dir.path(), at).unwrap();
}

fn claim(s: &Store, w: &str, at: i64) -> Assignment {
    s.claim(w, at).unwrap().expect("a job to claim").assignment
}

fn row(s: &Store, w: &str, at: i64) -> WorkerRow {
    s.list_workers(at, OFFLINE)
        .unwrap()
        .into_iter()
        .find(|r| r.id == w)
        .unwrap()
}

#[test]
fn average_spans_jobs_and_peak_keeps_the_best_heartbeat() {
    let s = store();
    let w = worker(&s, "uploader");
    let other = worker(&s, "idle");
    s.import_links("https://h.example/a\nhttps://h.example/b", 0, T0)
        .unwrap();

    // Job 1 at 10 MB/s, then completed.
    let a1 = claim(&s, &w, T0);
    beat(&s, &w, &a1, 300 * MB, T0 + 30);
    beat(&s, &w, &a1, 600 * MB, T0 + 60);
    complete(&s, &w, &a1, 700 * MB, T0 + 70);

    // Job 2 claimed, no heartbeat yet: the live figure of the job is 0, the
    // average across jobs still shows what the worker is doing.
    let a2 = claim(&s, &w, T0 + 70);
    let activity = s.worker_activity(T0 + 75).unwrap();
    assert_eq!(activity[&w].upload_bps, 0);
    assert_eq!(row(&s, &w, T0 + 75).upload_bps_avg, (10 * MB) as i64);
    assert_eq!(
        s.worker_upload_rates(T0 + 75).unwrap()[&w],
        (10 * MB) as i64
    );
    assert_eq!(row(&s, &w, T0 + 75).peak_upload_bps, (10 * MB) as i64);

    // Job 2 runs at 20 MB/s: a new peak, and the average rises.
    beat(&s, &w, &a2, 600 * MB, T0 + 100);
    let r = row(&s, &w, T0 + 100);
    assert_eq!(r.peak_upload_bps, (20 * MB) as i64);
    assert_eq!(r.peak_upload_bps_at, Some(T0 + 100));
    assert_eq!(r.upload_bps_avg, (1_300 * MB / 100) as i64);

    // A counter that went back (the worker restarted the file) is not a
    // sample: neither average nor peak jump.
    beat(&s, &w, &a2, 100 * MB, T0 + 130);
    beat(&s, &w, &a2, 400 * MB, T0 + 160);
    let r = row(&s, &w, T0 + 160);
    assert_eq!(r.peak_upload_bps, (20 * MB) as i64);
    assert_eq!(r.upload_bps_avg, (1_600 * MB / 160) as i64);

    // Stopped reporting: held for two heartbeats, then it falls, and 0 once
    // the window is empty. The peak stays.
    assert_eq!(
        row(&s, &w, T0 + 160 + 60).upload_bps_avg,
        (1_600 * MB / 160) as i64
    );
    assert!(row(&s, &w, T0 + 160 + 120).upload_bps_avg < (1_600 * MB / 160) as i64);
    let gone = row(&s, &w, T0 + 160 + SPEED_WINDOW_SECS);
    assert_eq!(gone.upload_bps_avg, 0);
    assert_eq!(gone.peak_upload_bps, (20 * MB) as i64);

    // A worker that never uploaded.
    let r = row(&s, &other, T0 + 100);
    assert_eq!((r.upload_bps_avg, r.peak_upload_bps), (0, 0));
    assert_eq!(r.peak_upload_bps_at, None);
}
