use axum::body::Bytes;
use axum::extract::{Path as RoutePath, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use reborn_coordinator::external_nzb::ExternalNzbRunner;
use reborn_coordinator::store::{QueueSettings, Store};
use reborn_coordinator::telegram::{KEY_CHAT, KEY_TOKEN, TelegramEndpoint};
use reborn_coordinator::{api, serve};
use reborn_providers::net_guard::NetPolicy;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

const GUID: &str = "1a791e4e-295c-3f1c-80d7-64f5a5a7d1d8";
const PASSWORD: &str = "test administrator password";
const TEST_XML: &str = r#"<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file subject="&quot;La Odisea (2026).mkv&quot;" poster="fake" date="42">
    <groups><group>alt.binaries.test</group></groups>
    <segments><segment bytes="123" number="1">article@mock.example</segment></segments>
  </file>
</nzb>"#;

struct Mock {
    fetches: AtomicUsize,
    sends: Mutex<Vec<Bytes>>,
    telegram_status: StatusCode,
    telegram_response: Value,
}

async fn get_nzb(State(mock): State<Arc<Mock>>) -> &'static str {
    mock.fetches.fetch_add(1, Ordering::SeqCst);
    TEST_XML
}

async fn send_document(State(mock): State<Arc<Mock>>, body: Bytes) -> (StatusCode, Json<Value>) {
    mock.sends.lock().unwrap().push(body);
    (mock.telegram_status, Json(mock.telegram_response.clone()))
}

async fn mock_services(status: StatusCode, response: Value) -> (Arc<Mock>, String) {
    let mock = Arc::new(Mock {
        fetches: AtomicUsize::new(0),
        sends: Mutex::new(Vec::new()),
        telegram_status: status,
        telegram_response: response,
    });
    let upstream = Router::new()
        .route(&format!("/download/{GUID}.nzb"), get(get_nzb))
        .route("/botmock/sendDocument", post(send_document))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    (mock, base)
}

fn coordinator(dir: &Path, base: &str) -> api::Shared {
    let store = Store::open(&dir.join("coordinator.db"), QueueSettings::default()).unwrap();
    // Only the local Telegram mock receives these settings.
    store.set_setting(KEY_TOKEN, Some("mock")).unwrap();
    store.set_setting(KEY_CHAT, Some("-1001234567890")).unwrap();
    api::state(
        store,
        api::AppConfig {
            nzb_dir: dir.join("nzb"),
            admin_password_hash: api::hash_password(&[7; 16], PASSWORD),
            admin_salt: [7; 16],
            secure_cookies: false,
            trust_proxy: false,
            offline_after_secs: 300,
            recommended: Default::default(),
            telegram: TelegramEndpoint {
                api_base: base.into(),
                policy: NetPolicy::LOCAL_TESTING,
                retry_delays: vec![],
            },
        },
    )
}

fn job_json() -> Value {
    json!({"items": [{
        "guid": GUID,
        "title": "La Odisea",
        "source": "panel@plexenet.local",
        "media": [{
            "kind": "movie",
            "tmdb_id": 1368337,
            "quality": "1080p",
            "audio": "DUAL"
        }]
    }]})
}

#[tokio::test]
async fn queues_through_admin_and_resumes_delivery_after_reopen() {
    let (mock, base) = mock_services(
        StatusCode::OK,
        json!({"ok": true, "result": {"message_id": 321}}),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let state = coordinator(dir.path(), &base);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin = format!("http://{}/api/v1/admin", listener.local_addr().unwrap());
    let api = tokio::spawn(serve(listener, state.clone()));
    let http = reqwest::Client::new();

    let unauthorized = http
        .post(format!("{admin}/external-nzbs"))
        .json(&job_json())
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let login = http
        .post(format!("{admin}/login"))
        .json(&json!({"password": PASSWORD}))
        .send()
        .await
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let csrf = login.json::<Value>().await.unwrap()["csrf"]
        .as_str()
        .unwrap()
        .to_owned();
    for _ in 0..2 {
        let response = http
            .post(format!("{admin}/external-nzbs"))
            .header("Cookie", &cookie)
            .header("x-csrf-token", &csrf)
            .json(&job_json())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(
            response.json::<Value>().await.unwrap()["jobs"][0]["state"],
            "pending"
        );
    }

    let runner = ExternalNzbRunner::new(
        state.clone(),
        base.parse().unwrap(),
        NetPolicy::LOCAL_TESTING,
    )
    .unwrap();
    assert!(runner.step().await.unwrap().is_some());
    let stored = state.store.external_nzb_job(GUID).unwrap();
    assert_eq!(stored.state, "stored");
    let id = stored.nzb_id.unwrap();
    let nzb_response = http
        .get(format!("{admin}/nzbs/{id}"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(nzb_response.bytes().await.unwrap(), TEST_XML.as_bytes());
    assert_eq!(
        state.store.catalog(None, None, 100).unwrap()[0].tmdb_id,
        Some(1368337)
    );

    api.abort();
    let _ = api.await;
    drop(runner);
    drop(state);

    let restarted = coordinator(dir.path(), &base);
    let runner = ExternalNzbRunner::new(
        restarted.clone(),
        base.parse().unwrap(),
        NetPolicy::LOCAL_TESTING,
    )
    .unwrap();
    assert!(runner.step().await.unwrap().is_some());
    let job = restarted.store.external_nzb_job(GUID).unwrap();
    assert_eq!(job.state, "sent");
    assert_eq!(job.telegram_message_id, Some(321));
    assert_eq!(job.nzb_id.as_deref(), Some(id.as_str()));
    assert!(runner.step().await.unwrap().is_none());
    assert_eq!(mock.fetches.load(Ordering::SeqCst), 1);
    let sends = mock.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert!(
        sends[0]
            .windows(TEST_XML.len())
            .any(|part| part == TEST_XML.as_bytes())
    );
    let multipart = String::from_utf8_lossy(&sends[0]);
    assert!(multipart.contains("La Odisea (2026).nzb"));
    assert!(multipart.contains("La Odisea (2026).mkv"));
    assert!(multipart.contains("SHA-256 del NZB"));
    assert!(multipart.contains("1080p"));
}

#[tokio::test]
async fn background_queue_fetches_in_parallel_while_telegram_delivers() {
    let first_fetch = Arc::new(Notify::new());
    let second_fetch = Arc::new(Notify::new());
    let telegram_sent = Arc::new(Notify::new());
    let second_guid = "2a791e4e-295c-3f1c-80d7-64f5a5a7d1d8";
    let upstream = Router::new()
        .route(
            "/download/{file}",
            get({
                let first_fetch = first_fetch.clone();
                let second_fetch = second_fetch.clone();
                let telegram_sent = telegram_sent.clone();
                move |RoutePath(file): RoutePath<String>| {
                    let first_fetch = first_fetch.clone();
                    let second_fetch = second_fetch.clone();
                    let telegram_sent = telegram_sent.clone();
                    async move {
                        if file.starts_with(GUID) {
                            first_fetch.notify_one();
                            // Keep this request in flight until the other NZB has been sent.
                            telegram_sent.notified().await;
                        } else {
                            second_fetch.notify_one();
                        }
                        TEST_XML
                    }
                }
            }),
        )
        .route(
            "/botmock/sendDocument",
            post({
                let telegram_sent = telegram_sent.clone();
                move || {
                    let telegram_sent = telegram_sent.clone();
                    async move {
                        telegram_sent.notify_one();
                        Json(json!({"ok": true, "result": {"message_id": 321}}))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let state = coordinator(dir.path(), &base);
    let mut items = serde_json::from_value::<Vec<reborn_coordinator::store::ExternalNzbInput>>(
        job_json()["items"].clone(),
    )
    .unwrap();
    let mut other = items[0].clone();
    other.guid = second_guid.into();
    items.push(other);
    state
        .store
        .enqueue_external_nzbs(&items, api::now())
        .unwrap();

    let runner = ExternalNzbRunner::new(
        state.clone(),
        base.parse().unwrap(),
        NetPolicy::LOCAL_TESTING,
    )
    .unwrap()
    .spawn();
    tokio::time::timeout(Duration::from_secs(8), async {
        first_fetch.notified().await;
        second_fetch.notified().await;
        loop {
            let first = state.store.external_nzb_job(GUID).unwrap();
            let second = state.store.external_nzb_job(second_guid).unwrap();
            if first.nzb_id.is_some() && second.telegram_message_id == Some(321) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("both clients should advance while another request is in flight");

    runner.abort();
    server.abort();
}

#[tokio::test]
async fn telegram_rate_limit_preserves_xml_and_unknown_delivery_stops_automatic_retry() {
    for (status, response, expected) in [
        (
            StatusCode::TOO_MANY_REQUESTS,
            json!({"ok": false, "parameters": {"retry_after": 15}}),
            "stored",
        ),
        (StatusCode::OK, json!({"ok": true}), "uncertain"),
        (
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "description": "invalid document"}),
            "failed",
        ),
    ] {
        let (mock, base) = mock_services(status, response).await;
        let dir = tempfile::tempdir().unwrap();
        let state = coordinator(dir.path(), &base);
        let items = serde_json::from_value::<Vec<_>>(job_json()["items"].clone()).unwrap();
        state
            .store
            .enqueue_external_nzbs(&items, api::now())
            .unwrap();
        let runner = ExternalNzbRunner::new(
            state.clone(),
            base.parse().unwrap(),
            NetPolicy::LOCAL_TESTING,
        )
        .unwrap();
        runner.step().await.unwrap();
        runner.step().await.unwrap();
        let job = state.store.external_nzb_job(GUID).unwrap();
        assert_eq!(job.state, expected);
        assert!(job.nzb_id.is_some());
        assert_eq!(job.telegram_message_id, None);
        if status == StatusCode::TOO_MANY_REQUESTS {
            let reopened =
                Store::open(&dir.path().join("coordinator.db"), QueueSettings::default()).unwrap();
            assert!(reopened.external_nzb_telegram_retry_at().unwrap().unwrap() > api::now());
            assert!(
                reopened
                    .next_external_nzb_to_send(api::now())
                    .unwrap()
                    .is_none()
            );
        }
        assert!(runner.step().await.unwrap().is_none());
        assert_eq!(mock.fetches.load(Ordering::SeqCst), 1);
        assert_eq!(mock.sends.lock().unwrap().len(), 1);
    }
}
