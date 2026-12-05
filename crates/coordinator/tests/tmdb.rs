//! TMDB metadata against a local fake of the TMDB API (nothing is sent to
//! TMDB): no key → ids only; one request per id; retries, 429 and 404; the
//! key never comes back from the API; titles and posters in the panel's lists.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use reborn_coordinator::tmdb::{TmdbEndpoint, fill_pending};
use reborn_coordinator::{api, serve, store};
use reborn_providers::net_guard::NetPolicy;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PW: &str = "correct horse battery staple";
/// Fake v3 key accepted by the fake server (not a real key).
const KEY: &str = "0123456789abcdef0123456789abcdef";
const WRONG_KEY: &str = "ffffffffffffffffffffffffffffffff";
const INTERVAL: Duration = Duration::from_millis(40);

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, Instant)>>,
    /// Remaining failures per path (500, or 429 for `/movie/429`).
    fail: Mutex<HashMap<String, u32>>,
}

async fn tmdb(
    State(f): State<Arc<Fake>>,
    Path(path): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let path = format!("/{path}");
    f.calls.lock().unwrap().push((path.clone(), Instant::now()));
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if q.get("api_key").map(String::as_str).or(bearer) != Some(KEY) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"status_code": 7})),
        )
            .into_response();
    }
    assert_eq!(q.get("language").map(String::as_str), Some("es-ES"));
    if let Some(n) = f.fail.lock().unwrap().get_mut(&path).filter(|n| **n > 0) {
        *n -= 1;
        return if path == "/movie/429" {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "1")],
                "slow down",
            )
                .into_response()
        } else {
            (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
        };
    }
    let body = match path.as_str() {
        "/configuration" => json!({"images": {}}),
        "/movie/78" => json!({"title": "Blade Runner", "release_date": "1982-06-25",
            "overview": "Los Ángeles, 2019.", "poster_path": "/63N9uy8nd9j7Eog2axPQ8lbr3Wj.jpg"}),
        "/movie/555" => {
            json!({"title": "Con reintento", "release_date": "2001-01-01", "poster_path": null})
        }
        "/movie/429" => json!({"title": "Tras esperar", "release_date": "2010-01-01"}),
        "/movie/999" => {
            json!({"title": "Póster raro", "poster_path": "https://evil.example/x.jpg"})
        }
        "/tv/1399" => json!({"name": "Juego de tronos", "first_air_date": "2011-04-17",
            "poster_path": "/1XS1oqL89opfnbLl8WnZY1O1uJx.jpg"}),
        "/tv/1399/season/1/episode/3" => json!({"name": "Lord Snow"}),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                axum::Json(json!({"status_code": 34})),
            )
                .into_response();
        }
    };
    axum::Json(body).into_response()
}

struct Env {
    base: String,
    fake: Arc<Fake>,
    state: api::Shared,
    c: reqwest::Client,
    cookie: String,
    csrf: String,
    _dir: tempfile::TempDir,
}

impl Env {
    async fn get(&self, p: &str) -> Value {
        let r = self
            .c
            .get(format!("{}/api/v1/admin{p}", self.base))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{p}");
        let text = r.text().await.unwrap();
        assert!(
            !text.contains(KEY) && !text.contains(WRONG_KEY),
            "key leaked in {p}"
        );
        serde_json::from_str(&text).unwrap()
    }
    async fn post(&self, p: &str, body: Value) -> reqwest::Response {
        self.c
            .post(format!("{}/api/v1/admin{p}", self.base))
            .header("cookie", &self.cookie)
            .header("x-csrf-token", &self.csrf)
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    async fn fill(&self) -> usize {
        let client = self.state.tmdb.clone().expect("TMDB client");
        fill_pending(&self.state.store, &client, 50).await.unwrap()
    }
    fn calls(&self, path: &str) -> usize {
        self.fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == path)
            .count()
    }
}

async fn start() -> Env {
    reborn_core::tls::install_default_provider();
    let fake = Arc::new(Fake::default());
    fake.fail
        .lock()
        .unwrap()
        .extend([("/movie/555".to_string(), 1), ("/movie/429".to_string(), 1)]);
    let app = Router::new()
        .route("/3/{*path}", get(tmdb))
        .with_state(Arc::clone(&fake));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_base = format!("http://{}/3", l.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let st = store::Store::open(&dir.path().join("c.db"), store::QueueSettings::default()).unwrap();
    let salt = [7u8; 16];
    let state = api::state_with_tmdb(
        st,
        api::AppConfig {
            nzb_dir: dir.path().join("nzb"),
            admin_password_hash: api::hash_password(&salt, PW),
            admin_salt: salt,
            secure_cookies: false,
            trust_proxy: false,
            offline_after_secs: 300,
            recommended: Default::default(),
            telegram: Default::default(),
        },
        vec![],
        TmdbEndpoint {
            api_base,
            policy: NetPolicy::LOCAL_TESTING,
            min_interval: INTERVAL,
            retry_delays: vec![Duration::from_millis(10); 2],
            idle: Duration::from_millis(50),
            ..Default::default()
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let served = Arc::clone(&state);
    tokio::spawn(async move {
        let _ = serve(l, served).await;
    });
    let c = reqwest::Client::new();
    let r = c
        .post(format!("{base}/api/v1/admin/login"))
        .json(&json!({"password": PW}))
        .send()
        .await
        .unwrap();
    let cookie = r.headers()["set-cookie"]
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
        state,
        c,
        cookie,
        csrf,
        _dir: dir,
    }
}

fn job<'a>(jobs: &'a Value, link: &str) -> &'a Value {
    jobs["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["link"] == link)
        .unwrap_or_else(|| panic!("no job {link}"))
}

#[tokio::test]
async fn metadata_is_fetched_once_per_id_and_shown_with_the_lists() {
    let e = start().await;
    let films = "78,https://hoster.example/a,0,1080p,spa\n78,https://hoster.example/b,0,720p,spa\n\
                 404000,https://hoster.example/c,0,1080p,spa\n555,https://hoster.example/d,0,1080p,spa\n\
                 429,https://hoster.example/e,0,1080p,spa\n999,https://hoster.example/f,0,1080p,spa";
    let r = e
        .post("/jobs/import", json!({"text": films, "kind": "movie"}))
        .await;
    assert_eq!(r.status(), 200);
    let r = e
        .post(
            "/jobs/import",
            json!({"text": "1399,1,3,https://hoster.example/got,0,720p,spa", "kind": "series"}),
        )
        .await;
    assert_eq!(r.status(), 200);

    // No key: nothing is requested and the lists still work with the id.
    assert_eq!(e.fill().await, 0);
    assert!(e.fake.calls.lock().unwrap().is_empty());
    let jobs = e.get("/jobs?kind=movie").await;
    let a = job(&jobs, "https://hoster.example/a");
    assert_eq!(a["tmdb_id"], 78);
    assert_eq!(a["tmdb"]["status"], "pending");
    assert!(a["tmdb"]["title"].is_null());
    let s = e.get("/settings").await;
    assert_eq!(s["tmdb_key_set"], false);

    // Keys are checked before they are stored.
    let r = e
        .post("/settings", json!({"tmdb_api_key": "not a key"}))
        .await;
    assert_eq!(r.status(), 400);
    assert_eq!(e.post("/tmdb/test", json!({})).await.status(), 400);

    // A wrong key stops the round and shows up in the settings.
    let r = e
        .post("/settings", json!({"tmdb_api_key": WRONG_KEY}))
        .await;
    assert_eq!(r.status(), 204);
    assert_eq!(e.fill().await, 0);
    assert_eq!(
        e.fake.calls.lock().unwrap().len(),
        1,
        "one request, then stop"
    );
    let s = e.get("/settings").await;
    assert_eq!(
        (s["tmdb_key_set"].as_bool(), s["tmdb_error"].as_str()),
        (Some(true), Some("invalid_key"))
    );
    assert_eq!(e.post("/tmdb/test", json!({})).await.status(), 502);

    // The right key: every id once (both "78" jobs share one request).
    assert_eq!(
        e.post("/settings", json!({"tmdb_api_key": KEY}))
            .await
            .status(),
        204
    );
    assert_eq!(e.post("/tmdb/test", json!({})).await.status(), 204);
    e.fake.calls.lock().unwrap().clear();
    let started = Instant::now();
    assert_eq!(e.fill().await, 7, "5 films, 1 series and 1 episode");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "429 Retry-After honoured"
    );
    assert_eq!(e.calls("/movie/78"), 1);
    assert_eq!(e.calls("/movie/555"), 2, "500 retried");
    assert_eq!(e.calls("/movie/429"), 2, "429 retried");
    assert_eq!(e.calls("/movie/404000"), 1);
    assert_eq!(e.calls("/tv/1399"), 1);
    assert_eq!(e.calls("/tv/1399/season/1/episode/3"), 1);
    // Rate limit: requests are spaced out.
    let times: Vec<Instant> = e.fake.calls.lock().unwrap().iter().map(|c| c.1).collect();
    for w in times.windows(2) {
        assert!(
            w[1] - w[0] >= INTERVAL - Duration::from_millis(5),
            "{:?}",
            w[1] - w[0]
        );
    }

    // Cached: a second round asks nothing.
    let before = e.fake.calls.lock().unwrap().len();
    assert_eq!(e.fill().await, 0);
    assert_eq!(e.fake.calls.lock().unwrap().len(), before);

    let jobs = e.get("/jobs").await;
    let a = job(&jobs, "https://hoster.example/a");
    assert_eq!(a["tmdb"]["status"], "ok");
    assert_eq!(a["tmdb"]["title"], "Blade Runner");
    assert_eq!(a["tmdb"]["year"], 1982);
    assert_eq!(a["tmdb"]["overview"], "Los Ángeles, 2019.");
    assert_eq!(
        a["tmdb"]["poster"],
        "https://image.tmdb.org/t/p/w342/63N9uy8nd9j7Eog2axPQ8lbr3Wj.jpg"
    );
    assert_eq!(
        job(&jobs, "https://hoster.example/b")["tmdb"]["title"],
        "Blade Runner"
    );
    assert_eq!(
        job(&jobs, "https://hoster.example/c")["tmdb"]["status"],
        "not_found"
    );
    assert_eq!(
        job(&jobs, "https://hoster.example/d")["tmdb"]["poster"],
        Value::Null
    );
    assert_eq!(
        job(&jobs, "https://hoster.example/f")["tmdb"]["poster"],
        Value::Null,
        "only TMDB image paths become URLs"
    );
    let got = job(&jobs, "https://hoster.example/got");
    assert_eq!(got["tmdb"]["title"], "Juego de tronos");
    assert_eq!(got["tmdb"]["episode_name"], "Lord Snow");

    let s = e.get("/settings").await;
    assert_eq!(s["tmdb_error"], Value::Null);
    assert_eq!(s["tmdb_cached"], 5);
    assert_eq!(s["tmdb_pending"], 0);

    // The panel's home and catalog answer with the same data; posters are
    // allowed by the CSP.
    let r =
        e.c.get(format!("{}/api/v1/admin/home", e.base))
            .header("cookie", &e.cookie)
            .send()
            .await
            .unwrap();
    assert!(
        r.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("img-src 'self' data: https://image.tmdb.org")
    );
    let home: Value = r.json().await.unwrap();
    assert_eq!(home["published_today"], 0);
    assert!(home["recent"].as_array().unwrap().is_empty());
    assert!(
        e.get("/catalog").await["files"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Removing the key: lists keep working, nothing more is requested.
    assert_eq!(
        e.post("/settings", json!({"tmdb_api_key": ""}))
            .await
            .status(),
        204
    );
    let r = e
        .post(
            "/jobs/import",
            json!({"text": "603,https://hoster.example/g,0,1080p,spa", "kind": "movie"}),
        )
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(e.fill().await, 0);
    assert_eq!(e.calls("/movie/603"), 0);
    let jobs = e.get("/jobs").await;
    assert_eq!(
        job(&jobs, "https://hoster.example/g")["tmdb"]["status"],
        "pending"
    );
    assert_eq!(
        job(&jobs, "https://hoster.example/a")["tmdb"]["title"],
        "Blade Runner"
    );
}

#[tokio::test]
async fn background_filler_picks_up_new_links() {
    let e = start().await;
    let _task = api::spawn_tmdb_filler(&e.state).unwrap();
    assert_eq!(
        e.post("/settings", json!({"tmdb_api_key": KEY}))
            .await
            .status(),
        204
    );
    let r = e
        .post(
            "/jobs/import",
            json!({"text": "78,https://hoster.example/a,0,1080p,spa", "kind": "movie"}),
        )
        .await;
    assert_eq!(r.status(), 200);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let jobs = e.get("/jobs").await;
        if job(&jobs, "https://hoster.example/a")["tmdb"]["title"] == "Blade Runner" {
            break;
        }
        assert!(Instant::now() < deadline, "filler did not run");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(e.calls("/movie/78"), 1);
}
