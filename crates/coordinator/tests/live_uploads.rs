//! Manual uploads («Subir» in the app) in the network's speed and in who is
//! uploading now.

use reborn_coordinator::store::*;
use reborn_protocol::ProgressReport;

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
    let w = s.register_worker(&e, name, "test", "0.1", T0).unwrap().0;
    s.set_worker_nick(&w, Some(name)).unwrap();
    w
}

fn report(id: &str, uploaded: u64, secs: u64) -> LiveUploadReport {
    LiveUploadReport {
        upload_id: id.into(),
        title: Some(format!("{id}.mkv")),
        bytes_total: 1_000 * MB,
        bytes_confirmed: 300 * MB,
        bytes_uploaded: uploaded,
        elapsed_secs: secs,
        ended: false,
    }
}

#[test]
fn a_manual_upload_counts_in_the_network_speed_and_who_is_uploading() {
    let s = store();
    let ana = worker(&s, "ana");
    s.report_live_upload(&ana, &report("film", 300 * MB, 30), T0 + 30)
        .unwrap();

    let v = s.community(T0 + 31, OFFLINE).unwrap().view(&ana);
    assert_eq!(v.upload_bytes_per_sec, 10 * MB);
    assert_eq!(v.online[0].nick.as_deref(), Some("ana"));
    assert_eq!(v.online[0].status, "transferring");
    assert_eq!(v.online[0].upload_bytes_per_sec, 10 * MB);
    let up = &v.online[0].uploads[0];
    assert_eq!(up.title.as_deref(), Some("film.mkv"));
    assert_eq!((up.bytes_total, up.bytes_confirmed), (1_000 * MB, 300 * MB));
    // The totals only move when it is published.
    assert_eq!((v.total_bytes_uploaded, v.total_jobs_completed), (0, 0));
    assert!(v.ranking.is_empty());

    // The panel's list of people shows it too.
    let a = &s.worker_activity(T0 + 31).unwrap()[&ana];
    assert_eq!(a.title.as_deref(), Some("film.mkv"));
    assert_eq!(a.upload_bps, 10 * MB as i64);
    let row = &s.list_workers(T0 + 31, OFFLINE).unwrap()[0];
    assert_eq!(row.upload_bps_avg, 10 * MB as i64);
    assert_eq!(row.peak_upload_bps, 10 * MB as i64);
}

#[test]
fn it_adds_to_a_job_of_the_queue_and_to_other_manual_uploads() {
    let s = store();
    let ana = worker(&s, "ana");
    s.import_links("https://h.example/1", 0, T0).unwrap();
    let a = s.claim(&ana, T0).unwrap().unwrap().assignment;
    let p = ProgressReport {
        bytes_total: 1_000 * MB,
        bytes_confirmed: 600 * MB,
        bytes_downloaded: 600 * MB,
        bytes_uploaded: 600 * MB,
        segments_total: 1,
        segments_confirmed: 0,
    };
    s.heartbeat(&ana, &a.assignment_id, &a.lease_token, &p, None, T0 + 30)
        .unwrap();
    s.report_live_upload(&ana, &report("one", 300 * MB, 30), T0 + 30)
        .unwrap();
    s.report_live_upload(&ana, &report("two", 150 * MB, 30), T0 + 30)
        .unwrap();

    let v = s.community(T0 + 30, OFFLINE).unwrap().view(&ana);
    assert_eq!(v.upload_bytes_per_sec, 35 * MB);
    assert_eq!(v.online[0].uploads.len(), 3);
    // The panel keeps showing the job, with the speed of everything.
    let act = &s.worker_activity(T0 + 30).unwrap()[&ana];
    assert_eq!(act.job_id, a.job_id);
    assert_eq!(act.upload_bps, 35 * MB as i64);
}

#[test]
fn it_goes_away_when_it_ends_or_stops_reporting() {
    let s = store();
    let ana = worker(&s, "ana");
    let uploading = |at: i64| {
        let v = s.community(at, OFFLINE).unwrap().view(&ana);
        v.online.first().map_or(0, |o| o.uploads.len())
    };
    s.report_live_upload(&ana, &report("film", 0, 0), T0)
        .unwrap();
    assert_eq!(uploading(T0), 1, "announced before the first bytes");
    let mut end = report("film", 50 * MB, 5);
    end.ended = true;
    s.report_live_upload(&ana, &end, T0 + 5).unwrap();
    assert_eq!(uploading(T0 + 5), 0);

    s.report_live_upload(&ana, &report("film", 300 * MB, 30), T0 + 30)
        .unwrap();
    assert_eq!(uploading(T0 + 30 + 90), 1);
    assert_eq!(uploading(T0 + 30 + 91), 0, "three heartbeats of silence");
}

#[test]
fn broken_reports_cannot_distort_the_network() {
    let s = store();
    let ana = worker(&s, "ana");
    for bad in [
        report("", 1, 1),
        report("../x", 1, 1),
        report(&"a".repeat(65), 1, 1),
        report("film", u64::MAX, 1),
    ] {
        assert!(matches!(
            s.report_live_upload(&ana, &bad, T0 + 30),
            Err(StoreError::Invalid(_))
        ));
    }
    let v = s.community(T0 + 30, OFFLINE).unwrap().view(&ana);
    assert_eq!(v.upload_bytes_per_sec, 0);
    assert!(v.online[0].uploads.is_empty());

    // An hour without contact: its speed, not an hour of bytes in 5 minutes.
    s.report_live_upload(&ana, &report("film", 36_000 * MB, 3_600), T0 + 3_600)
        .unwrap();
    let v = s.community(T0 + 3_600, 7_200).unwrap().view(&ana);
    assert_eq!(v.upload_bytes_per_sec, 10 * MB);
    // A worker cannot fill the memory with uploads.
    for i in 0..100 {
        s.report_live_upload(&ana, &report(&format!("u{i}"), 0, 0), T0 + 3_600)
            .unwrap();
    }
    let v = s.community(T0 + 3_600, 7_200).unwrap().view(&ana);
    assert_eq!(v.online[0].uploads.len(), 16);
}
