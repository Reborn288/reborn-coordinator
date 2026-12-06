//! NZB backup to Telegram and the worker network overview, against a local
//! fake of the bot API (nothing is sent to Telegram).

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::routing::post;
use reborn_coordinator::telegram::TelegramEndpoint;
use reborn_coordinator::{api, serve, store};
use reborn_providers::net_guard::NetPolicy;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PW: &str = "correct horse battery staple";
const TOKEN: &str = "123456789:AAFakeTokenForTestsOnly_0123456789ab";

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, Vec<u8>)>>,
    /// Answer 500 to this many calls first.
    fail_first: Mutex<u32>,
}

async fn fake_handler(
    State(f): State<Arc<Fake>>,
    Path(path): Path<String>,
    body: Bytes,
) -> (axum::http::StatusCode, axum::Json<Value>) {
    f.calls.lock().unwrap().push((path, body.to_vec()));
    let mut n = f.fail_first.lock().unwrap();
    if *n > 0 {
        *n -= 1;
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"ok": false, "description": "boom"})),
        );
    }
    (axum::http::StatusCode::OK, axum::Json(json!({"ok": true})))
}

struct Env {
    base: String,
    fake: Arc<Fake>,
    c: reqwest::Client,
    session: String,
    csrf: String,
    _dir: tempfile::TempDir,
}

async fn start() -> Env {
    reborn_core::tls::install_default_provider();
    let fake = Arc::new(Fake::default());
    let app = Router::new()
        .route("/{*path}", post(fake_handler))
        .with_state(Arc::clone(&fake));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tg = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let st = store::Store::open(&dir.path().join("c.db"), store::QueueSettings::default()).unwrap();
    let salt = [7u8; 16];
    let state = api::state(
        st,
        api::AppConfig {
            nzb_dir: dir.path().join("nzb"),
            admin_password_hash: api::hash_password(&salt, PW),
            admin_salt: salt,
            secure_cookies: false,
            trust_proxy: false,
            offline_after_secs: 300,
            recommended: Default::default(),
            telegram: TelegramEndpoint {
                api_base: tg,
                policy: NetPolicy::LOCAL_TESTING,
                retry_delays: vec![Duration::from_millis(10); 3],
            },
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = serve(l, state).await;
    });
    let c = reqwest::Client::new();
    let r = c
        .post(format!("{base}/api/v1/admin/login"))
        .json(&json!({"password": PW}))
        .send()
        .await
        .unwrap();
    let session = r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let csrf = r.json::<Value>().await.unwrap()["csrf"]
        .as_str()
        .unwrap()
        .to_string();
    Env {
        base,
        fake,
        c,
        session,
        csrf,
        _dir: dir,
    }
}

impl Env {
    fn admin_post(&self, p: &str) -> reqwest::RequestBuilder {
        self.c
            .post(format!("{}/api/v1/admin{p}", self.base))
            .header("cookie", &self.session)
            .header("x-csrf-token", &self.csrf)
    }
    async fn admin_get(&self, p: &str) -> Value {
        self.c
            .get(format!("{}/api/v1/admin{p}", self.base))
            .header("cookie", &self.session)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    /// Registers a worker, queues `links` and returns the worker token.
    async fn worker(&self, links: &str, version: &str) -> String {
        // a different TMDB id per link: each one is distinct content
        let text: String = links
            .lines()
            .enumerate()
            .map(|(i, l)| format!("{},{l},0,1080p,spa\n", 1000 + i))
            .collect();
        self.admin_post("/jobs/import")
            .json(&json!({"kind": "movie", "text": text}))
            .send()
            .await
            .unwrap();
        let enr: Value = self
            .admin_post("/enrollment-tokens")
            .json(&json!({"label": "w"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let w: Value = self
            .c
            .post(format!("{}/api/v1/worker/register", self.base))
            .json(&json!({"protocol_version": 1, "enrollment_token": enr["enrollment_token"], "worker_name": "w", "platform": "test", "app_version": version}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        w["worker_token"].as_str().unwrap().to_string()
    }
    async fn claim_and_complete(&self, token: &str, name: &str, size: u64) -> String {
        let claim: Value = self
            .c
            .post(format!("{}/api/v1/worker/claim", self.base))
            .bearer_auth(token)
            .json(&json!({"protocol_version": 1}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let a = &claim["assignment"];
        let body = json!({"assignment_id": a["assignment_id"], "lease_token": a["lease_token"], "nzb_xml": XML,
            "files": [{"original_name": name, "publish_name": "x.bin", "size": size, "sha256": "e".repeat(64)}],
            "source_id": null, "bytes_downloaded": 1, "bytes_uploaded": 1});
        let mut id = String::new();
        // twice: the repeat is idempotent and must not send a second backup
        for _ in 0..2 {
            let done: Value = self
                .c
                .post(format!("{}/api/v1/worker/complete", self.base))
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            id = done["nzb_id"].as_str().unwrap().to_string();
        }
        id
    }
}

const XML: &str = r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;x.bin&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">m1@x</segment></segments></file></nzb>"#;

async fn wait_calls(f: &Fake, n: usize) {
    // Two sends can wait 3.1 seconds each for the shared group limiter.
    for _ in 0..900 {
        if f.calls.lock().unwrap().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn completed_nzbs_are_backed_up_to_telegram() {
    let e = start().await;
    // not configured: nothing is sent
    let w = e
        .worker("https://h.example/1\nhttps://h.example/2", "0.1.1")
        .await;
    e.claim_and_complete(&w, "first.mkv", 10).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(e.fake.calls.lock().unwrap().is_empty());

    // invalid values are refused
    for bad in [
        json!({"telegram_bot_token": "nope"}),
        json!({"telegram_chat_id": "a b"}),
        json!({"latest_worker_version": "x"}),
    ] {
        let r = e.admin_post("/settings").json(&bad).send().await.unwrap();
        assert_eq!(r.status(), 400, "{bad}");
    }
    let r = e
        .admin_post("/settings")
        .json(&json!({"telegram_bot_token": TOKEN, "telegram_chat_id": "-1001234567890"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let s = e.admin_get("/settings").await;
    assert_eq!(s["telegram_chat_id"], "-1001234567890");
    assert_eq!(s["telegram_token_set"], true);
    assert!(
        !s.to_string().contains(TOKEN),
        "the token is never returned"
    );

    // test message
    let r = e.admin_post("/telegram/test").send().await.unwrap();
    assert_eq!(r.status(), 204);
    {
        let calls = e.fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, format!("bot{TOKEN}/sendMessage"));
    }

    // a completion is sent once, with the NZB and its info; first try fails
    *e.fake.fail_first.lock().unwrap() = 1;
    e.claim_and_complete(&w, "Atmósfera cero (1981).mkv", 5_210_277_942)
        .await;
    wait_calls(&e.fake, 3).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let calls = e.fake.calls.lock().unwrap();
    assert_eq!(
        calls.len(),
        3,
        "test + failed try + retry, and no duplicate"
    );
    let (path, body) = &calls[2];
    assert_eq!(path, &format!("bot{TOKEN}/sendDocument"));
    let body = String::from_utf8_lossy(body);
    assert!(body.contains("-1001234567890"));
    assert!(
        body.contains("filename=\"Atmósfera cero (1981).mkv.nzb\""),
        "{body}"
    );
    assert!(body.contains("5.21 GB"));
    assert!(body.contains(&"e".repeat(64)));
    assert!(body.contains("m1@x"), "the NZB itself is attached");
}

#[tokio::test]
async fn workers_see_only_aggregate_network_figures() {
    let e = start().await;
    let w = e
        .worker(
            "https://h.example/1\nhttps://h.example/2\nhttps://h.example/3",
            "0.1.0",
        )
        .await;
    let _w2 = e.worker("", "0.1.1").await;
    e.claim_and_complete(&w, "a.mkv", 1000).await;
    let get = |t: Option<&str>| {
        let mut r = e.c.get(format!("{}/api/v1/worker/overview", e.base));
        if let Some(t) = t {
            r = r.bearer_auth(t);
        }
        r.send()
    };
    assert_eq!(get(None).await.unwrap().status(), 401);
    let o: Value = get(Some(&w)).await.unwrap().json().await.unwrap();
    assert_eq!(o["jobs_pending"], 2);
    assert_eq!(o["jobs_active"], 0);
    assert_eq!(o["workers_active"], 2);
    assert_eq!(o["files_published_today"], 1);
    assert_eq!(o["bytes_published_today"], 1000);
    assert_eq!(
        o["latest_worker_version"], "0.1.1",
        "newest seen when not set"
    );
    assert!(!o.to_string().contains("h.example"), "no links");

    e.admin_post("/settings")
        .json(&json!({"latest_worker_version": "0.1.2"}))
        .send()
        .await
        .unwrap();
    let o: Value = get(Some(&w)).await.unwrap().json().await.unwrap();
    assert_eq!(o["latest_worker_version"], "0.1.2");
}

#[tokio::test]
async fn summary_chat_does_not_wait_behind_backups_to_another_chat() {
    use reborn_coordinator::telegram::{TelegramClient, TelegramConfig};
    reborn_core::tls::install_default_provider();
    let fake = Arc::new(Fake::default());
    let app = Router::new()
        .route("/{*path}", post(fake_handler))
        .with_state(Arc::clone(&fake));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    let client = Arc::new(
        TelegramClient::new(TelegramEndpoint {
            api_base: base,
            policy: NetPolicy::LOCAL_TESTING,
            retry_delays: vec![],
        })
        .unwrap(),
    );
    let cfg = |chat: &str| TelegramConfig {
        bot_token: reborn_core::Secret::new(TOKEN),
        chat_id: chat.into(),
    };

    // Three backups queue on the backup group: 3.1 s apart from each other.
    let started = tokio::time::Instant::now();
    let backups: Vec<_> = (0..3)
        .map(|i| {
            let (client, cfg) = (Arc::clone(&client), cfg("-1001111111111"));
            tokio::spawn(async move { client.send_message(&cfg, &format!("nzb {i}")).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The summary goes to its own group right away.
    let t = tokio::time::Instant::now();
    client
        .send_html(&cfg("-1002222222222"), None, "<b>resumen</b>")
        .await
        .unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "summary waited {:?}",
        t.elapsed()
    );

    // Backups to the same group are still spaced.
    for b in backups {
        b.await.unwrap().unwrap();
    }
    assert!(
        started.elapsed() >= Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(fake.calls.lock().unwrap().len(), 4);
}
