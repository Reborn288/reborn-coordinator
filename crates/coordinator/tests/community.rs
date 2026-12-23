//! Community view (D31): nicks, live upload speed, ranking, catalog progress.

use reborn_coordinator::store::*;
use reborn_protocol::{Assignment, CompleteRequest, CompletedFile, ProgressReport};

const T0: i64 = 1_800_000_000;
const OFFLINE: i64 = 300;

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

fn progress(total: u64, confirmed: u64, uploaded: u64) -> ProgressReport {
    ProgressReport {
        bytes_total: total,
        bytes_confirmed: confirmed,
        bytes_downloaded: confirmed,
        bytes_uploaded: uploaded,
        segments_total: 1,
        segments_confirmed: 0,
    }
}

fn beat(s: &Store, w: &str, a: &Assignment, p: ProgressReport, title: Option<&str>, at: i64) {
    let (_, stop) = s
        .heartbeat_titled(w, &a.assignment_id, &a.lease_token, &p, None, title, at)
        .unwrap();
    assert!(stop.is_none());
}

fn complete(s: &Store, w: &str, a: &Assignment, files: &[(&str, u64)], uploaded: u64, at: i64) {
    let dir = tempfile::tempdir().unwrap();
    let mut xml =
        String::from(r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">"#);
    for (i, _) in files.iter().enumerate() {
        xml.push_str(&format!(
            r#"<file poster="p" date="1" subject="&quot;p{i}&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{}-{i}@x</segment></segments></file>"#,
            a.job_id
        ));
    }
    xml.push_str("</nzb>");
    let req = CompleteRequest {
        assignment_id: a.assignment_id.clone(),
        lease_token: a.lease_token.clone(),
        nzb_xml: xml,
        files: files
            .iter()
            .enumerate()
            .map(|(i, (name, size))| CompletedFile {
                original_name: name.to_string(),
                publish_name: format!("p{i}"),
                size: *size,
                sha256: format!("{:064x}", i + 1),
                sample_hash: None,
                original_path: Vec::new(),
                media_info: None,
            })
            .collect(),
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

#[test]
fn nicks_are_validated_normalized_and_cleared() {
    let s = store();
    let w = worker(&s, "laptop");
    s.set_worker_nick(&w, Some("  @Zeta ")).unwrap();
    let row = |s: &Store| {
        s.list_workers(T0, OFFLINE)
            .unwrap()
            .into_iter()
            .find(|r| r.id == w)
            .unwrap()
    };
    assert_eq!(row(&s).nick.as_deref(), Some("Zeta"));
    assert_eq!(row(&s).name, "laptop", "the computer name is untouched");
    for bad in ["a b", "<script>", &"x".repeat(33), "a\u{202e}b"] {
        assert!(
            matches!(
                s.set_worker_nick(&w, Some(bad)),
                Err(StoreError::Invalid(_))
            ),
            "{bad:?} must be rejected"
        );
    }
    assert_eq!(
        row(&s).nick.as_deref(),
        Some("Zeta"),
        "kept after a bad one"
    );
    s.set_worker_nick(&w, Some("")).unwrap();
    assert_eq!(row(&s).nick, None);
    s.set_worker_nick(&w, Some("x")).unwrap();
    s.set_worker_nick(&w, None).unwrap();
    assert_eq!(row(&s).nick, None);
    assert!(matches!(
        s.set_worker_nick("nobody", Some("x")),
        Err(StoreError::NotFound)
    ));
}

#[test]
fn empty_network() {
    let s = store();
    let c = s.community(T0, OFFLINE).unwrap().view("nobody");
    assert!(c.enabled);
    assert_eq!(c.generated_at, T0);
    assert_eq!(c.upload_bytes_per_sec, 0);
    assert_eq!((c.total_bytes_uploaded, c.total_jobs_completed), (0, 0));
    assert_eq!(
        (c.catalog.done, c.catalog.active, c.catalog.pending),
        (0, 0, 0)
    );
    assert!(c.online.is_empty() && c.ranking.is_empty() && c.recent.is_empty());
}

#[test]
fn collaborators_speed_titles_ranking_and_catalog() {
    let s = store();
    s.import_links(
        "https://h.example/1\nhttps://h.example/2\nhttps://h.example/3\nhttps://h.example/4\nhttps://h.example/5",
        0,
        T0,
    )
    .unwrap();
    // "Zeta" has two computers (nick case does not matter); "marta" one;
    // two computers without a nick; one computer offline.
    let x1 = worker(&s, "mac");
    let x2 = worker(&s, "vps");
    let m = worker(&s, "pc");
    let a1 = worker(&s, "anon1");
    let a2 = worker(&s, "anon2");
    let gone = worker(&s, "old");
    s.set_worker_nick(&x1, Some("Zeta")).unwrap();
    s.set_worker_nick(&x2, Some("@zeta")).unwrap();
    s.set_worker_nick(&m, Some("marta")).unwrap();
    s.set_worker_nick(&gone, Some("ghost")).unwrap();

    // History: marta and an anonymous computer finished one job each.
    let j = claim(&s, &m, T0 + 1);
    complete(
        &s,
        &m,
        &j,
        &[("Sintel.2010.mkv", 3_000), ("sintel.srt", 10)],
        9_000,
        T0 + 5,
    );
    let j = claim(&s, &a1, T0 + 6);
    complete(&s, &a1, &j, &[("Spring.2019.mkv", 1_000)], 4_000, T0 + 8);

    // Now uploading (after the offline computer's last contact expired):
    // both of Zeta's computers.
    let t = T0 + 1_000;
    let u1 = claim(&s, &x1, t);
    let u2 = claim(&s, &x2, t + 5);
    // first heartbeat: speed since the assignment started (10 s)
    beat(
        &s,
        &x1,
        &u1,
        progress(10_000, 2_000, 5_000),
        Some("Tears.of.Steel.2012.mkv"),
        t + 10,
    );
    // second heartbeat 20 s later: (25 000 - 5 000) / 20 = 1 000 B/s
    beat(
        &s,
        &x1,
        &u1,
        progress(10_000, 6_000, 25_000),
        Some("ignored, first title stays"),
        t + 30,
    );
    // 2 500 bytes in the 25 s since it started: 100 B/s
    beat(&s, &x2, &u2, progress(4_000, 1_000, 2_500), None, t + 30);

    // everybody but "gone" was seen recently
    for w in [&x1, &x2, &m, &a1, &a2] {
        s.set_worker_status(w, "available", None, t + 30).unwrap();
    }
    s.set_worker_status(&x2, "transferring", None, t + 30)
        .unwrap();
    s.set_worker_status(&a2, "resting", None, t + 30).unwrap();
    let now = t + 31;
    assert!(now - T0 > OFFLINE, "the offline computer is really offline");

    let snap = s.community(now, OFFLINE).unwrap();
    let c = snap.view(&x2);
    assert!(c.enabled);
    // network speed, each computer's average since it started uploading:
    // 25 000 B in 30 s (833) + 2 500 B in 25 s (100)
    assert_eq!(c.upload_bytes_per_sec, 933);
    assert_eq!(c.total_bytes_uploaded, 13_000);
    assert_eq!(c.total_jobs_completed, 2);
    assert_eq!(
        (c.catalog.done, c.catalog.active, c.catalog.pending),
        (2, 2, 1)
    );

    assert_eq!(c.online_count, 4);
    // Online: Zeta first (uploading), then marta, then the anonymous ones.
    let nicks: Vec<_> = c.online.iter().map(|o| o.nick.as_deref()).collect();
    assert_eq!(nicks, [Some("Zeta"), Some("marta"), None, None]);
    let me = &c.online[0];
    assert!(me.you, "both of Zeta's computers are the requester");
    assert_eq!(me.status, "transferring");
    assert_eq!(me.upload_bytes_per_sec, 933);
    assert_eq!(me.uploads.len(), 2);
    assert_eq!(
        me.uploads[0].title.as_deref(),
        Some("Tears.of.Steel.2012.mkv")
    );
    assert_eq!(
        (me.uploads[0].bytes_total, me.uploads[0].bytes_confirmed),
        (10_000, 6_000)
    );
    assert_eq!(me.uploads[1].title, None, "no file name reported yet");
    assert!(!c.online[1].you && c.online[1].status == "available");
    assert!(c.online[1].uploads.is_empty());
    let statuses: Vec<_> = c.online[2..].iter().map(|o| o.status.as_str()).collect();
    assert_eq!(statuses, ["available", "resting"]);

    // Ranking: marta 9 000, the anonymous group 4 000. Zeta and "ghost"
    // have uploaded nothing yet: not listed.
    let r: Vec<_> = c
        .ranking
        .iter()
        .map(|e| {
            (
                e.position,
                e.nick.as_deref(),
                e.bytes_uploaded,
                e.jobs_completed,
                e.you,
            )
        })
        .collect();
    assert_eq!(
        r,
        [
            (1, Some("marta"), 9_000, 1, false),
            (2, None, 4_000, 1, false)
        ]
    );
    // an anonymous requester is part of the anonymous group
    assert!(snap.view(&a2).ranking[1].you);
    assert!(snap.view(&a2).online.iter().filter(|o| o.you).count() == 1);

    // Recent uploads: newest first, title = largest file, uploader's nick.
    let recent: Vec<_> = c
        .recent
        .iter()
        .map(|r| (r.title.as_deref(), r.nick.as_deref(), r.completed_at))
        .collect();
    assert_eq!(
        recent,
        [
            (Some("Spring.2019.mkv"), None, T0 + 8),
            (Some("Sintel.2010.mkv"), Some("marta"), T0 + 5)
        ]
    );

    // Nothing identifies a computer: no worker ids or computer names.
    let json = serde_json::to_string(&c).unwrap();
    for secret in [&x1, &x2, &m, &a1, &a2, &gone] {
        assert!(!json.contains(secret.as_str()));
    }
    for name in ["\"mac\"", "\"vps\"", "anon1", "\"pc\""] {
        assert!(!json.contains(name), "{name} leaked");
    }
}

#[test]
fn speed_figures_go_stale_and_survive_restarts() {
    let s = store();
    s.import_links("https://h.example/1", 0, T0).unwrap();
    let w = worker(&s, "w");
    let a = claim(&s, &w, T0);
    beat(&s, &w, &a, progress(100_000, 0, 30_000), None, T0 + 30);
    assert_eq!(
        s.community(T0 + 31, OFFLINE).unwrap().upload_bytes_per_sec,
        1_000
    );
    // two heartbeats in the same second: the bytes of the second one count
    beat(&s, &w, &a, progress(100_000, 0, 31_000), None, T0 + 30);
    assert_eq!(
        s.community(T0 + 31, OFFLINE).unwrap().upload_bytes_per_sec,
        1_033
    );
    // the worker restarted the file: the counter went back, nothing counted
    beat(&s, &w, &a, progress(100_000, 0, 500), None, T0 + 60);
    assert_eq!(
        s.community(T0 + 61, OFFLINE).unwrap().upload_bytes_per_sec,
        1_033
    );
    // 6 000 more bytes: 37 000 B over the 90 s since the claim
    beat(&s, &w, &a, progress(100_000, 0, 6_500), None, T0 + 90);
    assert_eq!(
        s.community(T0 + 91, OFFLINE).unwrap().upload_bytes_per_sec,
        411
    );
    // no heartbeat for more than two intervals: the average falls…
    assert_eq!(
        s.community(T0 + 90 + 91, OFFLINE)
            .unwrap()
            .upload_bytes_per_sec,
        37_000 / 121
    );
    // …and is 0 once the window holds no report
    assert_eq!(
        s.community(T0 + 90 + SPEED_WINDOW_SECS, OFFLINE)
            .unwrap()
            .upload_bytes_per_sec,
        0
    );
}

#[test]
fn titles_are_cleaned() {
    let s = store();
    s.import_links("https://h.example/1\nhttps://h.example/2", 0, T0)
        .unwrap();
    let w = worker(&s, "w");
    let a = claim(&s, &w, T0);
    beat(
        &s,
        &w,
        &a,
        progress(1, 0, 0),
        Some(" \u{202e}bad\u{0}\nname.mkv "),
        T0 + 1,
    );
    let w2 = worker(&s, "w2");
    let b = claim(&s, &w2, T0);
    beat(
        &s,
        &w2,
        &b,
        progress(1, 0, 0),
        Some(&"y".repeat(500)),
        T0 + 2,
    );
    let c = s.community(T0 + 3, OFFLINE).unwrap().view(&w);
    let titles: Vec<_> = c
        .online
        .iter()
        .flat_map(|o| o.uploads.iter().map(|u| u.title.clone().unwrap()))
        .collect();
    assert!(titles.contains(&"badname.mkv".to_string()), "{titles:?}");
    assert!(titles.contains(&"y".repeat(200)));
    // a title made only of control characters is no title
    s.import_links("https://h.example/3", 0, T0).unwrap();
    let w3 = worker(&s, "w3");
    let a3 = claim(&s, &w3, T0 + 3);
    beat(&s, &w3, &a3, progress(1, 0, 0), Some("\u{0}\u{7}"), T0 + 4);
    assert_eq!(s.job(&a3.job_id).unwrap().state, "running");
    let c = s.community(T0 + 5, OFFLINE).unwrap().view(&w3);
    let mine = c.online.iter().find(|o| o.you).unwrap();
    assert_eq!(mine.uploads[0].title, None);
}

#[test]
fn everyone_gets_the_whole_ranking() {
    let s = store();
    let n = 120;
    let mut links = String::new();
    for i in 0..n {
        links.push_str(&format!("https://h.example/{i}\n"));
    }
    s.import_links(&links, 0, T0).unwrap();
    let mut last = String::new();
    for i in 0..n {
        let w = worker(&s, &format!("w{i}"));
        s.set_worker_nick(&w, Some(&format!("nick{i}"))).unwrap();
        let a = claim(&s, &w, T0 + 1);
        // nick0 uploaded the most, the last one the least
        complete(&s, &w, &a, &[("f.bin", 10)], (n - i) as u64 * 100, T0 + 2);
        last = w;
    }
    let snap = s.community(T0 + 3, OFFLINE).unwrap();
    let c = snap.view(&last);
    assert_eq!(c.ranking.len(), n);
    assert!((1..).zip(&c.ranking).all(|(i, r)| r.position == i));
    let mine = c.ranking.last().unwrap();
    assert!(mine.you);
    assert_eq!(mine.position, n as u64);
    assert_eq!(
        mine.nick.as_deref(),
        Some(format!("nick{}", n - 1).as_str())
    );
    assert_eq!(c.ranking.iter().filter(|r| r.you).count(), 1);
    // the others get the same, without a row of their own
    let first = snap.view("unknown worker");
    assert_eq!(first.ranking.len(), n);
    assert!(first.ranking.iter().all(|r| !r.you));
    assert_eq!(first.ranking[0].position, 1);
    assert_eq!(first.ranking[0].nick.as_deref(), Some("nick0"));
    assert_eq!(first.recent.len(), RECENT_LIMIT);
}

#[test]
fn administrator_can_hide_it() {
    let s = store();
    s.import_links("https://h.example/1", 0, T0).unwrap();
    let w = worker(&s, "w");
    s.set_worker_nick(&w, Some("someone")).unwrap();
    let a = claim(&s, &w, T0);
    complete(&s, &w, &a, &[("f.mkv", 10)], 50, T0 + 1);
    s.set_setting(KEY_COMMUNITY_HIDDEN, Some("1")).unwrap();
    let c = s.community(T0 + 2, OFFLINE).unwrap().view(&w);
    assert!(!c.enabled);
    assert!(c.online.is_empty() && c.ranking.is_empty() && c.recent.is_empty());
    assert_eq!(c.total_bytes_uploaded, 0);
    assert!(!serde_json::to_string(&c).unwrap().contains("someone"));
    s.set_setting(KEY_COMMUNITY_HIDDEN, None).unwrap();
    assert!(s.community(T0 + 2, OFFLINE).unwrap().enabled);
}

#[test]
fn revoked_and_offline_computers_keep_their_history_but_are_not_online() {
    let s = store();
    s.import_links("https://h.example/1", 0, T0).unwrap();
    let w = worker(&s, "w");
    s.set_worker_nick(&w, Some("veteran")).unwrap();
    let a = claim(&s, &w, T0);
    complete(&s, &w, &a, &[("f.mkv", 10)], 777, T0 + 1);
    s.revoke_worker(&w, T0 + 2).unwrap();
    let c = s.community(T0 + 3, OFFLINE).unwrap().view(&w);
    assert!(c.online.is_empty(), "revoked computers are not online");
    assert_eq!(c.ranking[0].nick.as_deref(), Some("veteran"));
    assert_eq!(c.ranking[0].bytes_uploaded, 777);
    assert_eq!(c.total_bytes_uploaded, 777);
}

#[test]
fn uploads_running_during_the_upgrade_get_no_fake_speed() {
    // An assignment that already had heartbeats before the upgrade has no
    // byte counter: its first new heartbeat must not divide the whole run's
    // bytes by one interval.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.db");
    let s = Store::open(
        &path,
        QueueSettings {
            lease_secs: 100,
            heartbeat_secs: 30,
            max_attempts: 3,
        },
    )
    .unwrap();
    s.import_links("https://h.example/1", 0, T0).unwrap();
    let w = worker(&s, "w");
    let a = claim(&s, &w, T0);
    // what an older coordinator left behind: a heartbeat, no counter
    reborn_coordinator::store::split::connect(&path)
        .unwrap()
        .execute(
            "UPDATE assignments SET last_heartbeat = ?1, hb_bytes_uploaded = NULL",
            [T0 + 30],
        )
        .unwrap();
    beat(
        &s,
        &w,
        &a,
        progress(10_000_000_000, 0, 3_000_000_000),
        None,
        T0 + 60,
    );
    assert_eq!(
        s.community(T0 + 61, OFFLINE).unwrap().upload_bytes_per_sec,
        0
    );
    // from then on, measured normally: 30 MB in 30 s
    beat(
        &s,
        &w,
        &a,
        progress(10_000_000_000, 0, 3_030_000_000),
        None,
        T0 + 90,
    );
    assert_eq!(
        s.community(T0 + 91, OFFLINE).unwrap().upload_bytes_per_sec,
        1_000_000
    );
    // A job completed before titles existed shows its largest file.
    complete(
        &s,
        &w,
        &a,
        &[("small.srt", 1), ("Old.Film.mkv", 9)],
        10,
        T0 + 95,
    );
    reborn_coordinator::store::split::connect(&path)
        .unwrap()
        .execute("UPDATE jobs SET title = NULL", [])
        .unwrap();
    let recent = s.community(T0 + 96, OFFLINE).unwrap().view(&w).recent;
    assert_eq!(recent[0].title.as_deref(), Some("Old.Film.mkv"));
}

#[test]
fn reading_the_view_is_not_activity() {
    let s = store();
    let e = s.create_enrollment_token("t", 3600, T0).unwrap();
    let (id, token) = s.register_worker(&e, "w", "test", "0.1", T0).unwrap();
    let seen = |s: &Store| {
        s.list_workers(T0, OFFLINE)
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap()
            .last_seen
    };
    assert_eq!(s.authenticate_worker_touch(&token, None).unwrap(), id);
    assert_eq!(seen(&s), T0, "looking does not count");
    // long after, someone only looking at Home is not online
    let later = T0 + OFFLINE + 1;
    s.authenticate_worker_touch(&token, None).unwrap();
    assert!(
        s.community(later, OFFLINE)
            .unwrap()
            .view(&id)
            .online
            .is_empty()
    );
    // working does
    s.authenticate_worker(&token, later).unwrap();
    assert_eq!(seen(&s), later);
    assert_eq!(
        s.community(later, OFFLINE).unwrap().view(&id).online.len(),
        1
    );
    assert!(matches!(
        s.authenticate_worker_touch("wkr_wrong", None),
        Err(StoreError::Unauthorized)
    ));
}

/// The version given at join time goes stale when the worker updates: each
/// working request carries the current one.
#[test]
fn worker_version_follows_updates() {
    let s = store();
    let e = s.create_enrollment_token("t", 3600, T0).unwrap();
    let (id, token) = s.register_worker(&e, "w", "test", "0.1.7", T0).unwrap();
    let version = |s: &Store| {
        s.list_workers(T0, OFFLINE)
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap()
            .app_version
    };
    s.authenticate_worker_seen(&token, Some(T0 + 1), Some("0.1.11"))
        .unwrap();
    assert_eq!(version(&s), "0.1.11");
    // only looking does not update it, and garbage is ignored
    s.authenticate_worker_seen(&token, None, Some("0.1.12"))
        .unwrap();
    s.authenticate_worker_seen(&token, Some(T0 + 2), Some("not-a-version"))
        .unwrap();
    assert_eq!(version(&s), "0.1.11");
}

/// Fast small files that complete before the first heartbeat still record
/// their upload speed, which stays while the worker is between jobs and
/// falls when it stops reporting.
#[test]
fn small_file_speed_carries_over_without_inflating_idle_or_stuck() {
    let s = store();
    let w = worker(&s, "fast");
    s.set_worker_nick(&w, Some("fast")).unwrap();
    s.import_links("https://h.example/small1\nhttps://h.example/small2", 0, T0)
        .unwrap();

    // Job 1 finishes in 15s (600 MB => 40 MB/s) without ever sending a heartbeat.
    let a1 = claim(&s, &w, T0);
    complete(
        &s,
        &w,
        &a1,
        &[("ep1.mkv", 600_000_000)],
        600_000_000,
        T0 + 15,
    );

    // Between two jobs the worker keeps the speed it was uploading at.
    let idle = s.community(T0 + 16, OFFLINE).unwrap().view(&w);
    assert_eq!(idle.upload_bytes_per_sec, 40_000_000);
    assert_eq!(idle.online[0].upload_bytes_per_sec, 40_000_000);

    // Immediately claims job 2: before its first heartbeat, carried-over speed applies.
    let a2 = claim(&s, &w, T0 + 16);
    let carried = s.community(T0 + 20, OFFLINE).unwrap().view(&w);
    assert_eq!(carried.upload_bytes_per_sec, 40_000_000);
    assert_eq!(carried.online[0].upload_bytes_per_sec, 40_000_000);

    // If job 2 sends no heartbeat, the figure falls as time passes (held for
    // two heartbeats, 60 s, after the last report)…
    let stale = s.community(T0 + 16 + 91, OFFLINE).unwrap().view(&w);
    assert_eq!(stale.upload_bytes_per_sec, 600_000_000 / 47);
    assert_eq!(stale.online[0].upload_bytes_per_sec, 600_000_000 / 47);
    // …and is 0 once the window holds no report.
    let gone = s
        .community(T0 + 15 + SPEED_WINDOW_SECS, OFFLINE)
        .unwrap()
        .view(&w);
    assert_eq!(gone.upload_bytes_per_sec, 0);

    // Job 2's heartbeat joins the average: 800 MB over 26 s.
    beat(
        &s,
        &w,
        &a2,
        progress(1_000_000_000, 200_000_000, 200_000_000),
        Some("ep2.mkv"),
        T0 + 26,
    );
    let live = s.community(T0 + 26, OFFLINE).unwrap().view(&w);
    assert_eq!(live.upload_bytes_per_sec, 800_000_000 / 26);
    assert_eq!(live.online[0].upload_bytes_per_sec, 800_000_000 / 26);
}
