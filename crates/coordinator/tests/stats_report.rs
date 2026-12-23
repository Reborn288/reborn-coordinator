//! Telegram summary (D41): contents, terabytes and the first of the ranking.

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use reborn_coordinator::stats_report::{self, KEY_CHAT, KEY_TOPIC, Options, Previous};
use reborn_coordinator::store::*;
use reborn_coordinator::telegram::{KEY_TOKEN, TelegramClient, TelegramEndpoint};
use reborn_protocol::{Assignment, CompleteRequest, CompletedFile};
use reborn_providers::net_guard::NetPolicy;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// A summary slot: 2027-01-15 10:00 in Madrid (CET).
const T0: i64 = 1_800_003_600;
/// From one slot to the next (10:00 → 22:00 in winter).
const SLOT: i64 = 12 * 3600;
const OFFLINE: i64 = 300;
const TB: u64 = 1_000_000_000_000;

fn store() -> Store {
    Store::open_in_memory(QueueSettings {
        lease_secs: 100,
        heartbeat_secs: 30,
        max_attempts: 3,
    })
    .unwrap()
}

fn worker(s: &Store, name: &str, nick: Option<&str>) -> String {
    let e = s.create_enrollment_token("t", 3600, T0).unwrap();
    let w = s.register_worker(&e, name, "test", "0.1", T0).unwrap().0;
    s.set_worker_nick(&w, nick).unwrap();
    w
}

fn complete(s: &Store, w: &str, a: &Assignment, uploaded: u64, at: i64) {
    let dir = tempfile::tempdir().unwrap();
    let xml = format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;p0&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{}@x</segment></segments></file></nzb>"#,
        a.job_id
    );
    let req = CompleteRequest {
        assignment_id: a.assignment_id.clone(),
        lease_token: a.lease_token.clone(),
        nzb_xml: xml,
        files: vec![CompletedFile {
            original_name: format!("{}.mkv", a.job_id),
            publish_name: "p0".into(),
            size: 10,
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

/// `w` claims the next job and finishes it having uploaded `bytes`.
fn upload(s: &Store, w: &str, bytes: u64, at: i64) {
    let a = s.claim(w, at).unwrap().expect("a job").assignment;
    complete(s, w, &a, bytes, at);
}

fn top3() -> Options {
    Options {
        top: 3,
        ..Default::default()
    }
}

fn links(s: &Store, n: usize) {
    let text: Vec<String> = (0..n).map(|i| format!("https://h.example/{i}")).collect();
    s.import_links(&text.join("\n"), 0, T0).unwrap();
}

#[test]
fn renders_contents_terabytes_and_top_three() {
    let s = store();
    links(&s, 6);
    let marta = worker(&s, "a", Some("marta"));
    let pepe = worker(&s, "b", Some("pepe"));
    let anon = worker(&s, "c", None);
    let luis = worker(&s, "d", Some("luis"));
    upload(&s, &marta, 3 * TB, T0 + 1);
    upload(&s, &marta, 2 * TB, T0 + 2);
    upload(&s, &pepe, 4 * TB, T0 + 3);
    upload(&s, &anon, TB, T0 + 4);
    upload(&s, &luis, TB / 2, T0 + 5);

    let snap = s.community_report(T0 + 10, OFFLINE).unwrap();
    let text = stats_report::render(&snap, None, T0 + 10, &top3());
    assert!(text.contains("Contenidos: <b>5</b>"), "{text}");
    assert!(text.contains("Subido: <b>10,50 TB</b>"), "{text}");
    assert!(
        text.contains("🥇 <b>marta</b> — 5,00 TB · 2 contenidos"),
        "{text}"
    );
    assert!(
        text.contains("🥈 <b>pepe</b> — 4,00 TB"),
        "nicks are escaped: {text}"
    );
    assert!(text.contains("🥉 <b>Anónimos</b> — 1,00 TB"), "{text}");
    assert!(!text.contains("luis"), "only the top 3: {text}");
    assert!(
        !text.contains("(+"),
        "no gains without a previous summary: {text}"
    );

    // At 22:00 pepe has overtaken marta.
    let prev = Previous::of(&snap, T0);
    links(&s, 1);
    upload(&s, &pepe, 3 * TB / 2, T0 + SLOT);
    let snap = s.community_report(T0 + SLOT + 1, OFFLINE).unwrap();
    let text = stats_report::render(&snap, Some(&prev), T0 + SLOT + 1, &top3());
    assert!(text.contains("Contenidos: <b>6</b> (+1)"), "{text}");
    assert!(
        text.contains("Subido: <b>12,00 TB</b> (+1,50 TB)"),
        "{text}"
    );
    assert!(
        text.contains("🥇 <b>pepe</b> — 5,50 TB · 2 contenidos (+1,50 TB) ⬆️"),
        "{text}"
    );
    assert!(
        text.contains("🥈 <b>marta</b> — 5,00 TB · 2 contenidos\n"),
        "{text}"
    );
    assert!(
        text.contains("🔥 Más rápido desde las 10:00: <b>pepe</b> (+1,50 TB)"),
        "{text}"
    );
}

/// `w` publishes a manual upload («Subir» in the app).
fn publish(s: &Store, w: &str, id: &str, at: i64) {
    let dir = tempfile::tempdir().unwrap();
    let xml = format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;{id}.mkv&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{id}@x</segment></segments></file></nzb>"#
    );
    let req = reborn_protocol::LocalPublicationRequest {
        title: id.into(),
        metadata: None,
        nzb_xml: xml,
        manifest: reborn_protocol::LocalPublicationManifest {
            format: "reborn-manifest/1".into(),
            job_id: id.into(),
            created_at: at,
            files: vec![reborn_protocol::LocalPublicationFile {
                publish_name: format!("{id}.mkv"),
                original_name: format!("{id}.mkv"),
                path: vec![],
                size: 10,
                sha256: "a".repeat(64),
                sample_hash: None,
                media_info: None,
            }],
        },
        confidence: reborn_protocol::LocalPublicationConfidence::Unverified,
    };
    s.publish_local(w, &req, dir.path(), at).unwrap();
}

#[test]
fn manual_uploads_are_contents_too() {
    let s = store();
    links(&s, 2);
    let marta = worker(&s, "a", Some("marta"));
    upload(&s, &marta, TB, T0 + 1);
    publish(&s, &marta, "one", T0 + 2);
    publish(&s, &marta, "two", T0 + 3);
    let snap = s.community_report(T0 + 4, OFFLINE).unwrap();
    let text = stats_report::render(&snap, None, T0 + 4, &top3());
    assert!(text.contains("Contenidos: <b>3</b>"), "{text}");
    assert!(text.contains("· 3 contenidos"), "same as the top 3: {text}");

    // The first summary after the change: the old ones are no gain.
    let mut old = serde_json::to_value(Previous::of(&snap, T0)).unwrap();
    old.as_object_mut().unwrap().remove("manual_contents");
    let old: Previous = serde_json::from_value(old).unwrap();
    let text = stats_report::render(&snap, Some(&old), T0 + SLOT, &top3());
    assert!(text.contains("Contenidos: <b>3</b>\n"), "{text}");
    // From then on they are.
    let prev = Previous::of(&snap, T0);
    publish(&s, &marta, "three", T0 + 5);
    upload(&s, &marta, TB, T0 + 6);
    let snap = s.community_report(T0 + SLOT, OFFLINE).unwrap();
    let text = stats_report::render(&snap, Some(&prev), T0 + SLOT, &top3());
    assert!(text.contains("Contenidos: <b>5</b> (+2)"), "{text}");
}

#[test]
fn hidden_community_still_reports_and_empty_ranking_is_friendly() {
    let s = store();
    s.set_setting(KEY_COMMUNITY_HIDDEN, Some("1")).unwrap();
    let text = stats_report::render(&s.community_report(T0, OFFLINE).unwrap(), None, T0, &top3());
    assert!(text.contains("Aún no ha subido nadie"), "{text}");
    links(&s, 1);
    let w = worker(&s, "a", Some("marta"));
    upload(&s, &w, TB, T0 + 1);
    let snap = s.community_report(T0 + 2, OFFLINE).unwrap();
    assert!(stats_report::render(&snap, None, T0 + 2, &top3()).contains("marta"));
    assert!(
        s.community(T0 + 2, OFFLINE)
            .unwrap()
            .view(&w)
            .ranking
            .is_empty()
    );
}

#[tokio::test]
async fn sends_to_the_topic_once_per_slot() {
    let sent: Arc<Mutex<Vec<Value>>> = Arc::default();
    let app = Router::new()
        .route(
            "/botmock/sendMessage",
            post(
                |State(sent): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    sent.lock().unwrap().push(body);
                    Json(json!({"ok": true, "result": {"message_id": 1}}))
                },
            ),
        )
        .with_state(sent.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = TelegramClient::new(TelegramEndpoint {
        api_base: base,
        policy: NetPolicy::LOCAL_TESTING,
        retry_delays: vec![],
    })
    .unwrap();

    let s = store();
    // Not configured: nothing is sent.
    assert!(
        !stats_report::send(&s, &client, OFFLINE, T0, true)
            .await
            .unwrap()
    );
    s.set_setting(KEY_TOKEN, Some("mock")).unwrap();
    s.set_setting(KEY_CHAT, Some("-1001234567890")).unwrap();
    s.set_setting(KEY_TOPIC, Some("42")).unwrap();
    links(&s, 1);
    let w = worker(&s, "a", Some("marta"));
    upload(&s, &w, 2 * TB, T0 + 1);

    assert!(
        stats_report::send(&s, &client, OFFLINE, T0 + 1, true)
            .await
            .unwrap()
    );
    // A restart within the same slot does not repeat it…
    assert!(
        !stats_report::send(&s, &client, OFFLINE, T0 + 5, true)
            .await
            .unwrap()
    );
    // …nor does the next hour: the next one is at 22:00…
    assert!(
        !stats_report::send(&s, &client, OFFLINE, T0 + 3601, true)
            .await
            .unwrap()
    );
    // …but a manual one is always sent and does not reset the baseline.
    assert!(
        stats_report::send(&s, &client, OFFLINE, T0 + 6, false)
            .await
            .unwrap()
    );
    assert!(
        stats_report::send(&s, &client, OFFLINE, T0 + SLOT + 1, true)
            .await
            .unwrap()
    );

    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 3);
    for m in sent.iter() {
        assert_eq!(m["chat_id"], "-1001234567890");
        assert_eq!(m["message_thread_id"], 42);
        assert_eq!(m["parse_mode"], "HTML");
        assert!(
            m["text"]
                .as_str()
                .unwrap()
                .contains("🥇 <b>marta</b> — 2,00 TB")
        );
    }
}

/// Someone entering the remembered ranking from further down gains only
/// what they uploaded since the previous summary, never their whole history.
#[test]
fn fastest_counts_only_since_the_previous_summary_for_newcomers_from_below() {
    let s = store();
    links(&s, 60);
    let first = worker(&s, "w0", Some("w0"));
    upload(&s, &first, 2 * TB, T0 + 1);
    for i in 1..55 {
        let w = worker(&s, &format!("w{i}"), Some(&format!("w{i}")));
        upload(&s, &w, 2 * TB, T0 + 1);
    }
    let rafa = worker(&s, "rafa", Some("rafa"));
    upload(&s, &rafa, TB, T0 + 2);
    let snap = s.community_report(T0 + 10, OFFLINE).unwrap();
    let prev = Previous::of(&snap, T0);
    assert!(prev.complete && prev.ranking.len() > 50, "{prev:?}");

    upload(&s, &rafa, 3 * TB / 2, T0 + SLOT);
    upload(&s, &first, TB / 2, T0 + SLOT + 1);
    let snap = s.community_report(T0 + SLOT + 2, OFFLINE).unwrap();
    let text = stats_report::render(&snap, Some(&prev), T0 + SLOT + 2, &top3());
    assert!(
        text.contains("Subido: <b>113,00 TB</b> (+2,00 TB)"),
        "{text}"
    );
    assert!(
        text.contains("🔥 Más rápido desde las 10:00: <b>rafa</b> (+1,50 TB)"),
        "{text}"
    );

    // A summary saved by an older coordinator kept only the first 50: an
    // entry missing from it has no known gain and is left out.
    let mut legacy = prev.clone();
    legacy.complete = false;
    legacy.ranking.retain(|_, e| e.position <= 50);
    assert!(
        !legacy.ranking.values().any(|e| e.bytes == TB),
        "{legacy:?}"
    );
    let text = stats_report::render(&snap, Some(&legacy), T0 + SLOT + 2, &top3());
    assert!(
        text.contains("🔥 Más rápido desde las 10:00: <b>w0</b> (+500,00 GB)"),
        "{text}"
    );

    // And no one can gain more than the whole community did.
    let mut stale = prev;
    stale.total_bytes = snap.total_bytes_uploaded - TB;
    let text = stats_report::render(&snap, Some(&stale), T0 + SLOT + 2, &top3());
    assert!(
        text.contains("🔥 Más rápido desde las 10:00: <b>rafa</b> (+1,00 TB)"),
        "{text}"
    );
}

/// After the update, the last summary of the hourly coordinator is still a
/// baseline if it is newer than the previous slot; an older one is not.
#[test]
fn an_hourly_baseline_still_gives_gains_until_the_previous_slot() {
    let s = store();
    links(&s, 2);
    let w = worker(&s, "a", Some("marta"));
    upload(&s, &w, TB, T0 - 4 * 3600);
    let snap = s.community_report(T0 - 3 * 3600, OFFLINE).unwrap();
    // sent at 07:00 by an hourly coordinator
    let hourly = Previous::of(&snap, T0 - 3 * 3600);
    upload(&s, &w, TB, T0 - 60);
    let snap = s.community_report(T0 + 1, OFFLINE).unwrap();
    let text = stats_report::render(&snap, Some(&hourly), T0 + 1, &top3());
    assert!(text.contains("Subido: <b>2,00 TB</b> (+1,00 TB)"), "{text}");
    assert!(
        text.contains("🔥 Más rápido desde las 07:00: <b>marta</b> (+1,00 TB)"),
        "{text}"
    );

    // one from before yesterday's 22:00 is too old
    let mut old = hourly;
    old.hour = T0 - SLOT - 3600;
    let text = stats_report::render(&snap, Some(&old), T0 + 1, &top3());
    assert!(!text.contains("(+"), "{text}");
}

#[test]
fn every_part_can_be_chosen() {
    let s = store();
    links(&s, 26);
    let mut first = String::new();
    for i in 0..25u64 {
        let w = worker(&s, &format!("w{i}"), Some(&format!("w{i}")));
        upload(&s, &w, (100 - i) * TB, T0 + 1);
        if i == 0 {
            first = w;
        }
    }
    let snap = s.community_report(T0 + 10, OFFLINE).unwrap();
    let text = stats_report::render(&snap, None, T0 + 10, &Options::default());
    assert!(text.contains("🏆 <b>Top 10</b>"), "{text}");
    assert!(
        text.contains("🥉 <b>w2</b> — 98,00 TB · 1 contenidos\n4. <b>w3</b>"),
        "{text}"
    );
    assert!(
        text.contains("10. <b>w9</b>") && !text.contains("w10"),
        "{text}"
    );

    // Everything at its longest still fits in one Telegram message.
    let prev = Previous::of(&snap, T0);
    s.set_worker_status(&first, "available", None, T0 + SLOT)
        .unwrap();
    s.report_live_upload(
        &first,
        &LiveUploadReport {
            upload_id: "film".into(),
            title: None,
            bytes_total: 100,
            bytes_confirmed: 10,
            bytes_uploaded: 3_000_000_000,
            elapsed_secs: 30,
            ended: false,
        },
        T0 + SLOT,
    )
    .unwrap();
    upload(&s, &first, TB, T0 + SLOT);
    let snap = s.community_report(T0 + SLOT, OFFLINE).unwrap();
    let all = Options {
        top: 20,
        now: true,
        ..Default::default()
    };
    let text = stats_report::render(&snap, Some(&prev), T0 + SLOT, &all);
    assert!(text.contains("🚀 Ahora: <b>1</b> subiendo a "), "{text}");
    assert!(text.contains("20. <b>w19</b>"), "{text}");
    assert!(text.contains("(+1,00 TB)") && text.contains("🔥"), "{text}");
    assert!(text.chars().count() < 4_096, "{}", text.chars().count());

    // Only the ranking, without figures of change.
    let few = Options {
        top: 5,
        contents: false,
        uploaded: false,
        top_contents: false,
        gains: false,
        fastest: false,
        ..Default::default()
    };
    let text = stats_report::render(&snap, Some(&prev), T0 + SLOT, &few);
    assert_eq!(
        text,
        "📊 <b>Reborn · 22:00</b>\n\n🏆 <b>Top 5</b>\n🥇 <b>w0</b> — 101,00 TB\n🥈 <b>w1</b> — 99,00 TB\n🥉 <b>w2</b> — 98,00 TB\n4. <b>w3</b> — 97,00 TB\n5. <b>w4</b> — 96,00 TB"
    );
}
