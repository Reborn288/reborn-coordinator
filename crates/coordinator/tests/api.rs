use reborn_coordinator::{api, serve, store};
use serde_json::{Value, json};

const PW: &str = "correct horse battery staple";

struct Srv {
    base: String,
    _dir: tempfile::TempDir,
    _task: tokio::task::JoinHandle<()>,
}

async fn start() -> Srv {
    serve_in(tempfile::tempdir().unwrap(), PW).await
}

/// A coordinator on the data of `dir`, like after a restart.
async fn serve_in(dir: tempfile::TempDir, password: &str) -> Srv {
    let st = store::Store::open(&dir.path().join("c.db"), store::QueueSettings::default()).unwrap();
    let salt = st.admin_salt().unwrap();
    let state = api::state(
        st,
        api::AppConfig {
            nzb_dir: dir.path().join("nzb"),
            admin_password_hash: api::hash_password(&salt, password),
            admin_salt: salt,
            secure_cookies: false,
            trust_proxy: false,
            offline_after_secs: 300,
            recommended: Default::default(),
            telegram: Default::default(),
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = serve(l, state).await;
    });
    Srv {
        base,
        _dir: dir,
        _task: task,
    }
}

fn client() -> reqwest::Client {
    reborn_core::tls::install_default_provider();
    reqwest::Client::builder().build().unwrap()
}

async fn login(c: &reqwest::Client, base: &str) -> (String, String) {
    let r = c
        .post(format!("{base}/api/v1/admin/login"))
        .json(&json!({"password": PW}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let cookie = r
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    let session = cookie.split(';').next().unwrap().to_string();
    let csrf = r.json::<Value>().await.unwrap()["csrf"]
        .as_str()
        .unwrap()
        .to_string();
    (session, csrf)
}

#[tokio::test]
async fn admin_requires_session_and_csrf() {
    let s = start().await;
    let c = client();
    let r = c
        .get(format!("{}/api/v1/admin/jobs", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let (session, csrf) = login(&c, &s.base).await;
    let r = c
        .get(format!("{}/api/v1/admin/jobs", s.base))
        .header("cookie", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers().get("x-frame-options").unwrap(), "DENY");
    // state change without CSRF header is refused
    let r = c
        .post(format!("{}/api/v1/admin/queue/pause", s.base))
        .header("cookie", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = c
        .post(format!("{}/api/v1/admin/queue/pause", s.base))
        .header("cookie", &session)
        .header("x-csrf-token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
}

/// The administrator logs in once: only another password (or logging out)
/// ends the session, not time nor a restart.
#[tokio::test]
async fn the_session_lasts_until_the_password_changes() {
    let mut s = start().await;
    let c = client();
    let (cookie, _) = login(&c, &s.base).await;
    let open = |base: &str| {
        c.get(format!("{base}/api/v1/admin/session"))
            .header("cookie", &cookie)
            .send()
    };
    // Opening the panel starts the 400 days over.
    let r = open(&s.base).await.unwrap();
    assert_eq!(r.status(), 200);
    let renewed = r.headers()["set-cookie"].to_str().unwrap();
    assert!(renewed.starts_with(&cookie), "{renewed}");
    assert!(renewed.contains("Max-Age=34560000"), "{renewed}");

    // After a restart it is still open…
    s._task.abort();
    s = serve_in(s._dir, PW).await;
    assert_eq!(open(&s.base).await.unwrap().status(), 200);
    // …with another password it is not, nor for anything else.
    s._task.abort();
    s = serve_in(s._dir, "another password").await;
    assert_eq!(open(&s.base).await.unwrap().status(), 401);
    let jobs = c
        .get(format!("{}/api/v1/admin/jobs", s.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(jobs.status(), 401);
}

#[tokio::test]
async fn login_brute_force_is_throttled() {
    let s = start().await;
    let c = client();
    for _ in 0..5 {
        let r = c
            .post(format!("{}/api/v1/admin/login", s.base))
            .json(&json!({"password": "nope"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
    }
    // even the right password is refused while locked out
    let r = c
        .post(format!("{}/api/v1/admin/login", s.base))
        .json(&json!({"password": PW}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
}

#[tokio::test]
async fn full_worker_flow_over_http() {
    let s = start().await;
    let c = client();
    let (session, csrf) = login(&c, &s.base).await;
    let admin = |p: &str| {
        c.post(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
            .header("x-csrf-token", &csrf)
    };
    let r: Value = admin("/jobs/import")
        .json(&json!({"kind": "movie", "text": "tmdb,enlace,prioridad,calidad,audio\n78,https://hoster.example/a,0,1080p,spa\n78,https://hoster.example/a,0,1080p,spa\nhttps://hoster.example/b\n78,https://hoster.example/c,0,1080p,"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["added"], 1);
    assert_eq!(r["duplicates"], 1);
    // incomplete lines are rejected, with the line and the reason
    assert_eq!(r["invalid"], 2);
    assert_eq!(
        r["rejected"],
        json!([{"line": 4, "problem": "columns"}, {"line": 5, "problem": "audio"}])
    );
    // without a kind nothing is imported
    let r = admin("/jobs/import")
        .json(&json!({"text": "https://hoster.example/d"}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_client_error(), "{}", r.status());
    let enr: Value = admin("/enrollment-tokens")
        .json(&json!({"label": "laptop"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let enr = enr["enrollment_token"].as_str().unwrap();

    let w: Value = c
        .post(format!("{}/api/v1/worker/register", s.base))
        .json(&json!({"protocol_version": 1, "enrollment_token": enr, "worker_name": "laptop", "platform": "test", "app_version": "0"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = w["worker_token"].as_str().unwrap().to_string();

    // no token / bad token
    let r = c
        .post(format!("{}/api/v1/worker/claim", s.base))
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = c
        .post(format!("{}/api/v1/worker/claim", s.base))
        .bearer_auth("wkr_fake")
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    let claim: Value = c
        .post(format!("{}/api/v1/worker/claim", s.base))
        .bearer_auth(&token)
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let a = &claim["assignment"];
    assert_eq!(a["link"], "https://hoster.example/a");
    let hb: Value = c
        .post(format!("{}/api/v1/worker/heartbeat", s.base))
        .bearer_auth(&token)
        .json(&json!({"assignment_id": a["assignment_id"], "lease_token": a["lease_token"], "progress": {"bytes_total": 10, "bytes_confirmed": 5, "bytes_downloaded": 5, "bytes_uploaded": 6, "segments_total": 2, "segments_confirmed": 1}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(hb["stop"].is_null());
    // wrong lease token → told to stop
    let hb: Value = c
        .post(format!("{}/api/v1/worker/heartbeat", s.base))
        .bearer_auth(&token)
        .json(&json!({"assignment_id": a["assignment_id"], "lease_token": "lse_wrong", "progress": {"bytes_total": 0, "bytes_confirmed": 0, "bytes_downloaded": 0, "bytes_uploaded": 0, "segments_total": 0, "segments_confirmed": 0}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hb["stop"], "lease_lost");

    let xml = r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;a.bin&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">m1@x</segment></segments></file></nzb>"#;
    let done: Value = c
        .post(format!("{}/api/v1/worker/complete", s.base))
        .bearer_auth(&token)
        .json(&json!({"assignment_id": a["assignment_id"], "lease_token": a["lease_token"], "nzb_xml": xml,
            "files": [{"original_name": "a.bin", "publish_name": "a.bin", "size": 10, "sha256": "e".repeat(64)}],
            "source_id": null, "bytes_downloaded": 10, "bytes_uploaded": 12}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nzb_id = done["nzb_id"].as_str().unwrap();
    let r = c
        .get(format!("{}/api/v1/admin/nzbs/{nzb_id}", s.base))
        .header("cookie", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.headers()["content-disposition"],
        format!("attachment; filename=\"{nzb_id}.nzb\"").as_str()
    );
    assert_eq!(r.text().await.unwrap(), xml);
    // Stored compressed on disk; the download above is plain XML.
    let stored =
        std::fs::read(s._dir.path().join("nzb").join(format!("{nzb_id}.nzb.zst"))).unwrap();
    assert!(reborn_coordinator::nzb_storage::is_compressed(&stored));
    // path traversal attempts never reach the filesystem
    let r = c
        .get(format!("{}/api/v1/admin/nzbs/..%2F..%2Fc.db", s.base))
        .header("cookie", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let stats: Value = c
        .get(format!("{}/api/v1/admin/stats", s.base))
        .header("cookie", &session)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats["jobs_completed"], 1);
    assert_eq!(stats["bytes_uploaded"], 12);
    // search without indexers: internal catalog only
    let found: Value = c
        .get(format!("{}/api/v1/admin/search?q=a.bin", s.base))
        .header("cookie", &session)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(found["internal"].as_array().unwrap().len(), 1);
    assert_eq!(found["indexers_configured"], 0);
    // worker list never exposes token hashes
    let wl = c
        .get(format!("{}/api/v1/admin/workers", s.base))
        .header("cookie", &session)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!wl.contains("token"));
    // deleting a bad upload from the catalog removes its NZB and frees the job
    let get = |p: &str| {
        c.get(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
    };
    let cat: Value = get("/catalog").send().await.unwrap().json().await.unwrap();
    let entry = cat["files"][0]["id"].as_i64().unwrap();
    let del = |id: i64| {
        c.delete(format!("{}/api/v1/admin/catalog/{id}", s.base))
            .header("cookie", &session)
    };
    assert_eq!(del(entry).send().await.unwrap().status(), 403, "needs CSRF");
    let r = del(entry)
        .header("x-csrf-token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = del(entry)
        .header("x-csrf-token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    let cat: Value = get("/catalog").send().await.unwrap().json().await.unwrap();
    assert!(cat["files"].as_array().unwrap().is_empty());
    let r = get(&format!("/nzbs/{nzb_id}")).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let jobs: Value = get("/jobs").send().await.unwrap().json().await.unwrap();
    assert_eq!(jobs["jobs"][0]["state"], "failed");
    assert!(jobs["jobs"][0]["nzb_id"].is_null());
    let r = admin(&format!(
        "/jobs/{}/retry",
        jobs["jobs"][0]["id"].as_str().unwrap()
    ))
    .send()
    .await
    .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
}

#[tokio::test]
async fn oversized_requests_are_rejected() {
    let s = start().await;
    let c = client();
    let big = "x".repeat(2 * 1024 * 1024);
    let r = c
        .post(format!("{}/api/v1/worker/register", s.base))
        .header("content-type", "application/json")
        .body(format!("{{\"a\":\"{big}\"}}"))
        .send()
        .await;
    // The server answers 413 as soon as the limit is exceeded; depending on
    // timing the client either receives it or sees the connection reset while
    // still uploading (seen on macOS CI). Both mean the body was refused.
    match r {
        Ok(r) => assert_eq!(r.status(), 413),
        Err(e) => assert!(e.is_request(), "unexpected error: {e}"),
    }
}

#[tokio::test]
async fn unauthenticated_uploads_are_rejected_before_reading_the_body() {
    let s = start().await;
    let c = client();
    let big = format!("{{\"nzb_xml\":\"{}\"}}", "x".repeat(8 * 1024 * 1024));
    let r = c
        .post(format!("{}/api/v1/worker/complete", s.base))
        .header("content-type", "application/json")
        .body(big)
        .send()
        .await;
    // The server answers 401 without reading the body; depending on timing
    // the client either receives the 401 or sees the connection closed while
    // still uploading. Both prove the body was not buffered.
    match r {
        Ok(r) => assert_eq!(r.status(), 401),
        Err(e) => assert!(e.is_request(), "unexpected error: {e}"),
    }
}

#[tokio::test]
async fn paginated_list_and_bulk_actions() {
    let s = start().await;
    let c = client();
    let (session, csrf) = login(&c, &s.base).await;
    let post = |p: &str| {
        c.post(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
            .header("x-csrf-token", &csrf)
    };
    let text: String = (1..=30)
        .map(|i| format!("{i},https://hoster.example/m{i},0,1080p,spa\n"))
        .collect();
    let r: Value = post("/jobs/import")
        .json(&json!({"kind": "movie", "text": text}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["added"], 30);
    let page: Value = c
        .get(format!(
            "{}/api/v1/admin/jobs?kind=movie&limit=10&offset=25",
            s.base
        ))
        .header("cookie", &session)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["total"], 30);
    assert_eq!(page["jobs"].as_array().unwrap().len(), 5);
    // neither ids nor all → rejected
    let r = post("/jobs/bulk")
        .json(&json!({"action": "delete"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r: Value = post("/jobs/bulk")
        .json(&json!({"action": "delete", "all": true, "kind": "movie", "search": "m1"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["done"], 11, "m1, m10…m19");
    let r: Value = post("/jobs/bulk")
        .json(&json!({"action": "delete", "all": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["done"], 19);
}

#[tokio::test]
async fn community_view_over_http() {
    let s = start().await;
    let c = client();
    let (session, csrf) = login(&c, &s.base).await;
    let admin_post = |p: &str| {
        c.post(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
            .header("x-csrf-token", &csrf)
    };
    let admin_get = |p: &str| {
        c.get(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
    };
    let mut tokens = vec![];
    for name in ["mac", "vps"] {
        let enr: Value = admin_post("/enrollment-tokens")
            .json(&json!({"label": name}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let w: Value = c
            .post(format!("{}/api/v1/worker/register", s.base))
            .json(&json!({"protocol_version": 1, "enrollment_token": enr["enrollment_token"], "worker_name": name, "platform": "test", "app_version": "0"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        tokens.push(w["worker_token"].as_str().unwrap().to_string());
    }
    let community = |t: &str| {
        c.get(format!("{}/api/v1/worker/community", s.base))
            .bearer_auth(t)
            .send()
    };
    let profile = |t: &str, nick: Value| {
        c.post(format!("{}/api/v1/worker/profile", s.base))
            .bearer_auth(t)
            .json(&json!({ "nick": nick }))
            .send()
    };
    // only enrolled workers
    let r = c
        .get(format!("{}/api/v1/worker/community", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(profile("wkr_fake", json!("x")).await.unwrap().status(), 401);
    // a nick is validated
    let r = profile(&tokens[0], json!("no spaces")).await.unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        profile(&tokens[0], json!("@Zeta")).await.unwrap().status(),
        204
    );
    assert_eq!(
        profile(&tokens[1], json!(null)).await.unwrap().status(),
        204
    );

    let v: Value = community(&tokens[0]).await.unwrap().json().await.unwrap();
    assert_eq!(v["enabled"], true, "shown by default");
    let online = v["online"].as_array().unwrap();
    assert_eq!(online.len(), 2);
    assert_eq!(online[0]["nick"], "Zeta");
    assert_eq!(online[0]["you"], true);
    assert!(online[1]["nick"].is_null());
    assert_eq!(online[1]["you"], false);
    // cached for everyone: a nick change shows after the cache period
    let first_at = v["generated_at"].clone();
    profile(&tokens[1], json!("other")).await.unwrap();
    let v: Value = community(&tokens[1]).await.unwrap().json().await.unwrap();
    assert_eq!(v["generated_at"], first_at);
    assert!(v["online"][1]["nick"].is_null());
    assert_eq!(v["online"][1]["you"], true, "marked per requester");
    // the admin panel shows nicks and can hide the view at once
    let workers: Value = admin_get("/workers")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut nicks: Vec<_> = workers["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["nick"].as_str().unwrap().to_string())
        .collect();
    nicks.sort();
    assert_eq!(nicks, ["Zeta", "other"]);
    let st: Value = admin_get("/settings")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["community_visible"], true);
    let r = admin_post("/settings")
        .json(&json!({"community_visible": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let v: Value = community(&tokens[0]).await.unwrap().json().await.unwrap();
    assert_eq!(v["enabled"], false);
    assert!(v["online"].as_array().unwrap().is_empty());
    let st: Value = admin_get("/settings")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["community_visible"], false);
    // saving other settings keeps the choice
    admin_post("/settings")
        .json(&json!({"latest_worker_version": "0.1.2"}))
        .send()
        .await
        .unwrap();
    let st: Value = admin_get("/settings")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(st["community_visible"], false);
    admin_post("/settings")
        .json(&json!({"community_visible": true}))
        .send()
        .await
        .unwrap();
    let v: Value = community(&tokens[0]).await.unwrap().json().await.unwrap();
    assert_eq!(v["enabled"], true);
    // recomputed after the change; nicks ignore case when sorting
    assert_eq!(v["online"][0]["nick"], "other");
    assert_eq!(v["online"][1]["nick"], "Zeta");
    // a heartbeat's resolved file names give the job its title
    admin_post("/jobs/import")
        .json(&json!({"kind": "movie", "text": "78,https://hoster.example/a,0,1080p,spa"}))
        .send()
        .await
        .unwrap();
    let claim: Value = c
        .post(format!("{}/api/v1/worker/claim", s.base))
        .bearer_auth(&tokens[0])
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let a = &claim["assignment"];
    let r = c
        .post(format!("{}/api/v1/worker/heartbeat", s.base))
        .bearer_auth(&tokens[0])
        .json(&json!({"assignment_id": a["assignment_id"], "lease_token": a["lease_token"],
            "progress": {"bytes_total": 10, "bytes_confirmed": 5, "bytes_downloaded": 5, "bytes_uploaded": 6, "segments_total": 2, "segments_confirmed": 1},
            "resolved": {"source_id": null, "files": [{"name": "sample.mkv", "size": 1}, {"name": "Film.2020.mkv", "size": 9}]}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    // hide/show again only to drop the cache
    for v in [false, true] {
        admin_post("/settings")
            .json(&json!({"community_visible": v}))
            .send()
            .await
            .unwrap();
    }
    let v: Value = community(&tokens[0]).await.unwrap().json().await.unwrap();
    assert_eq!(v["online"][0]["uploads"][0]["title"], "Film.2020.mkv");
    assert_eq!(v["catalog"]["active"], 1);
    // reading the view or sharing a nick does not count as activity (an app
    // left open on Home must not look online); working does
    let last_seen = || async {
        let w: Value = admin_get("/workers")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        w["workers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["last_seen"].as_i64().unwrap())
            .max()
            .unwrap()
    };
    let before = last_seen().await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    community(&tokens[1]).await.unwrap();
    profile(&tokens[1], json!("other")).await.unwrap();
    assert_eq!(last_seen().await, before);
    c.get(format!("{}/api/v1/worker/overview", s.base))
        .bearer_auth(&tokens[1])
        .send()
        .await
        .unwrap();
    assert!(last_seen().await > before);
}

/// What the Telegram summary says and when is chosen in the panel.
#[tokio::test]
async fn telegram_summary_options_over_http() {
    let s = start().await;
    let c = client();
    let (cookie, csrf) = login(&c, &s.base).await;
    let post = |path: &str, body: Value| {
        c.post(format!("{}/api/v1/admin{path}", s.base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &csrf)
            .json(&body)
            .send()
    };
    let saved = || async {
        let v: Value = c
            .get(format!("{}/api/v1/admin/settings", s.base))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        v["telegram_stats_options"].clone()
    };
    let default = saved().await;
    assert_eq!(
        (&default["hours"], &default["top"]),
        (&json!([10, 22]), &json!(10))
    );

    let mut options = default.clone();
    options["hours"] = json!([23, 0, 12, 12]);
    options["top"] = json!(20);
    options["fastest"] = json!(false);
    let r = post("/settings", json!({"telegram_stats_options": options}))
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let now = saved().await;
    assert_eq!(now["hours"], json!([0, 12, 23]));
    assert_eq!((&now["top"], &now["fastest"]), (&json!(20), &json!(false)));
    // Saving something else keeps them.
    post("/settings", json!({"community_visible": true}))
        .await
        .unwrap();
    assert_eq!(saved().await, now);
    for bad in [json!({"hours": [24]}), json!({"top": 50})] {
        let r = post("/settings", json!({"telegram_stats_options": bad}))
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
    }

    // The preview shows other options without saving them.
    let r = post(
        "/telegram/stats-preview",
        json!({"top": 5, "contents": false}),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    let html = v["html"].as_str().unwrap();
    assert!(
        html.contains("Top 5") && !html.contains("Contenidos"),
        "{html}"
    );
    assert_eq!(saved().await, now);
}

/// The app reports a manual upload every half a minute.
#[tokio::test]
async fn live_manual_uploads_over_http() {
    let s = start().await;
    let c = client();
    let (cookie, csrf) = login(&c, &s.base).await;
    let enr: Value = c
        .post(format!("{}/api/v1/admin/enrollment-tokens", s.base))
        .header("cookie", &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({"label": "a"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let w: Value = c
        .post(format!("{}/api/v1/worker/register", s.base))
        .json(&json!({"protocol_version": 1, "enrollment_token": enr["enrollment_token"], "worker_name": "a", "platform": "test", "app_version": "0"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = w["worker_token"].as_str().unwrap();
    let send = |t: &str, id: &str| {
        c.post(format!("{}/api/v1/worker/live-upload", s.base))
            .bearer_auth(t)
            .json(&json!({"upload_id": id, "title": "Film.mkv", "bytes_total": 100, "bytes_confirmed": 40, "bytes_uploaded": 60_000_000, "elapsed_secs": 30, "ended": false}))
            .send()
    };
    assert_eq!(send("wkr_fake", "f1").await.unwrap().status(), 401);
    assert_eq!(send(token, "no/slash").await.unwrap().status(), 400);
    assert_eq!(send(token, "f1").await.unwrap().status(), 204);
    let v: Value = c
        .get(format!("{}/api/v1/worker/community", s.base))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["online"][0]["status"], "transferring");
    assert_eq!(v["online"][0]["uploads"][0]["title"], "Film.mkv");
    assert!(v["upload_bytes_per_sec"].as_u64().unwrap() > 0);
    // And in the panel's list of people.
    let v: Value = c
        .get(format!("{}/api/v1/admin/workers", s.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["workers"][0]["status"], "transferring");
    assert_eq!(v["workers"][0]["current"]["title"], "Film.mkv");
}

#[tokio::test]
async fn min_worker_version_blocks_outdated_workers() {
    let s = start().await;
    let c = client();
    let (session, csrf) = login(&c, &s.base).await;
    let admin_post = |p: &str| {
        c.post(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
            .header("x-csrf-token", &csrf)
    };
    let admin_get = |p: &str| {
        c.get(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
    };

    // Invalid minimum version is rejected.
    let bad = admin_post("/settings")
        .json(&json!({"min_worker_version": "not-a-version"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);

    // Configure minimum required worker version 0.1.15.
    let ok = admin_post("/settings")
        .json(&json!({"min_worker_version": "0.1.15"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 204);

    // Register an outdated worker (0.1.14) and an up-to-date worker (0.1.16).
    let mut tokens = Vec::new();
    for (name, ver) in [("old", "0.1.14"), ("new", "0.1.16")] {
        let enr: Value = admin_post("/enrollment-tokens")
            .json(&json!({"label": name}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let reg: Value = c
            .post(format!("{}/api/v1/worker/register", s.base))
            .json(&json!({
                "protocol_version": 1,
                "enrollment_token": enr["enrollment_token"],
                "worker_name": name,
                "platform": "test",
                "app_version": ver,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        tokens.push(reg["worker_token"].as_str().unwrap().to_string());
    }

    // Queue a job.
    admin_post("/jobs/import")
        .json(&json!({"kind": "movie", "text": "99,https://hoster.example/minver,0,1080p,spa"}))
        .send()
        .await
        .unwrap();

    // Outdated worker gets no assignment and update_required = true.
    let old_claim: Value = c
        .post(format!("{}/api/v1/worker/claim", s.base))
        .header("user-agent", "reborn/0.1.14")
        .bearer_auth(&tokens[0])
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(old_claim["assignment"].is_null());
    assert_eq!(old_claim["update_required"], true);
    assert_eq!(old_claim["min_worker_version"], "0.1.15");
    assert_eq!(old_claim["retry_after_secs"], 300);

    // Overview and admin endpoints expose min_worker_version.
    let ov: Value = c
        .get(format!("{}/api/v1/worker/overview", s.base))
        .bearer_auth(&tokens[0])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ov["min_worker_version"], "0.1.15");

    let workers_res: Value = admin_get("/workers")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(workers_res["min_worker_version"], "0.1.15");

    // Up-to-date worker claims the job normally.
    let new_claim: Value = c
        .post(format!("{}/api/v1/worker/claim", s.base))
        .header("user-agent", "reborn/0.1.16")
        .bearer_auth(&tokens[1])
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(new_claim["assignment"].is_object());
    assert_eq!(new_claim["update_required"], false);

    // Clearing min_worker_version unblocks the older worker.
    admin_post("/settings")
        .json(&json!({"min_worker_version": ""}))
        .send()
        .await
        .unwrap();
    admin_post("/jobs/import")
        .json(&json!({"kind": "movie", "text": "100,https://hoster.example/minver2,0,1080p,spa"}))
        .send()
        .await
        .unwrap();
    let unblocked: Value = c
        .post(format!("{}/api/v1/worker/claim", s.base))
        .header("user-agent", "reborn/0.1.14")
        .bearer_auth(&tokens[0])
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(unblocked["assignment"].is_object());
    assert_eq!(unblocked["update_required"], false);
}

/// An older worker reporting the debrid advert as a finished upload: nothing
/// is published, the worker gets a normal answer, and the job goes back to
/// the queue as a link this account reported down.
#[tokio::test]
async fn debrid_advert_is_not_published() {
    let s = start().await;
    let c = client();
    let (session, csrf) = login(&c, &s.base).await;
    let admin = |p: &str| {
        c.post(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
            .header("x-csrf-token", &csrf)
    };
    admin("/jobs/import")
        .json(&json!({"kind": "movie", "text": "tmdb,enlace,prioridad,calidad,audio\n1366,https://hoster.example/rocky,0,1080p,spa"}))
        .send()
        .await
        .unwrap();
    let enr: Value = admin("/enrollment-tokens")
        .json(&json!({"label": "w"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let w: Value = c
        .post(format!("{}/api/v1/worker/register", s.base))
        .json(&json!({"protocol_version": 1, "enrollment_token": enr["enrollment_token"], "worker_name": "w", "platform": "test", "app_version": "0"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = w["worker_token"].as_str().unwrap().to_string();
    let claim: Value = c
        .post(format!("{}/api/v1/worker/claim", s.base))
        .bearer_auth(&token)
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let a = &claim["assignment"];
    let xml = r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;r.mkv&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">ad@x</segment></segments></file></nzb>"#;
    let r = c
        .post(format!("{}/api/v1/worker/complete", s.base))
        .bearer_auth(&token)
        .json(&json!({"assignment_id": a["assignment_id"], "lease_token": a["lease_token"], "nzb_xml": xml,
            "files": [{"original_name": "Rocky (1976).mkv", "publish_name": "r.mkv", "size": 6394281517u64, "sha256": "e".repeat(64),
                "media_info": {"width": 640, "height": 320, "video_codec": "h264", "audio": [{"codec": "AAC", "channels": 2, "language": ""}],
                    "duration_secs": 10, "container_ext": "mp4"}}],
            "source_id": null, "bytes_downloaded": 10, "bytes_uploaded": 12}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "older workers must take it as delivered");
    let done: Value = r.json().await.unwrap();
    assert!(done["nzb_id"].is_null());
    assert!(
        done["rejected"]
            .as_str()
            .unwrap()
            .starts_with("ALLDEBRID_AD")
    );

    let get = |p: &str| {
        c.get(format!("{}/api/v1/admin{p}", s.base))
            .header("cookie", &session)
    };
    let cat: Value = get("/catalog").send().await.unwrap().json().await.unwrap();
    assert!(cat["files"].as_array().unwrap().is_empty(), "{cat}");
    let jobs: Value = get("/jobs").send().await.unwrap().json().await.unwrap();
    let job = &jobs["jobs"][0];
    assert_eq!(job["state"], "retrying", "{job}");
    assert!(job["nzb_id"].is_null());
    assert!(
        job["last_error"]
            .as_str()
            .unwrap()
            .starts_with("ALLDEBRID_AD"),
        "{job}"
    );
}

/// The uploaders' «Catálogo» routes end to end over HTTP: a worker publishes
/// a version, browses it (marked as its own), reads the facets and more
/// versions, and gets the NZB only with its preview token.
#[tokio::test]
async fn uploader_catalogue_tab_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("c.db");
    let st = store::Store::open(&db, store::QueueSettings::default()).unwrap();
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
            telegram: Default::default(),
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let _task = tokio::spawn(async move {
        let _ = serve(l, state).await;
    });
    let c = client();
    let (session, csrf) = login(&c, &base).await;
    let admin = |p: &str| {
        c.post(format!("{base}/api/v1/admin{p}"))
            .header("cookie", &session)
            .header("x-csrf-token", &csrf)
    };
    admin("/jobs/import")
        .json(&json!({"kind": "movie", "text": "tmdb,enlace,prioridad,calidad,audio\n1366,https://hoster.example/rocky,0,2160p,spa"}))
        .send()
        .await
        .unwrap();
    let mut tokens = vec![];
    for name in ["w1", "w2"] {
        let enr: Value = admin("/enrollment-tokens")
            .json(&json!({"label": name}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let w: Value = c
            .post(format!("{base}/api/v1/worker/register"))
            .json(&json!({"protocol_version": 1, "enrollment_token": enr["enrollment_token"], "worker_name": name, "platform": "test", "app_version": "0"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        tokens.push(w["worker_token"].as_str().unwrap().to_string());
    }
    let claim: Value = c
        .post(format!("{base}/api/v1/worker/claim"))
        .bearer_auth(&tokens[0])
        .json(&json!({"protocol_version": 1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let a = &claim["assignment"];
    let xml = r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;r.mkv&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">rocky@x</segment></segments></file></nzb>"#;
    let r = c
        .post(format!("{base}/api/v1/worker/complete"))
        .bearer_auth(&tokens[0])
        .json(&json!({"assignment_id": a["assignment_id"], "lease_token": a["lease_token"], "nzb_xml": xml,
            "files": [{"original_name": "Rocky (1976) 2160p (R) [spa, eng].mkv", "publish_name": "r.mkv", "size": 60_000_000_000u64, "sha256": "e".repeat(64),
                "media_info": {"width": 3840, "height": 2160, "video_codec": "hevc", "audio": [{"codec": "TrueHD", "channels": 8, "language": "spa"}, {"codec": "AC3", "channels": 6, "language": "eng"}],
                    "duration_secs": 7200, "container_ext": "mkv"}}],
            "source_id": null, "bytes_downloaded": 10, "bytes_uploaded": 12}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let done: Value = r.json().await.unwrap();
    assert!(done["nzb_id"].is_string(), "{done}");

    // The background fill, as the coordinator runs it.
    let side = store::Store::open(&db, store::QueueSettings::default()).unwrap();
    while side.fill_catalog_facets_step(500).unwrap().is_some() {}

    let post = |route: &str, token: Option<&str>, body: Value| {
        let mut req = c.post(format!("{base}/api/v1/worker/{route}")).json(&body);
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        req.send()
    };
    for route in [
        "catalog-browse",
        "catalog-facets",
        "catalog-title-versions",
        "catalog-preview",
    ] {
        assert_eq!(
            post(route, None, json!({})).await.unwrap().status(),
            401,
            "{route}"
        );
    }
    let page: reborn_protocol::CatalogBrowseResponse = post(
        "catalog-browse",
        Some(&tokens[0]),
        json!({"resolutions": ["2160p"], "sources": ["Remux"], "audio_languages": ["spa"], "mine": true}),
    )
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(page.total, 1, "{page:?}");
    let version = &page.titles[0].versions[0];
    assert!(version.mine && version.matches);
    assert_eq!(page.titles[0].tmdb_id, Some(1366));
    let other: reborn_protocol::CatalogBrowseResponse =
        post("catalog-browse", Some(&tokens[1]), json!({"mine": true}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(other.total, 0, "only the uploader's own versions");

    let facets: reborn_protocol::CatalogFacetsResponse =
        post("catalog-facets", Some(&tokens[1]), json!({}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert!(facets.complete);
    assert_eq!(facets.versions, 1);
    assert!(
        facets.sources.iter().any(|v| v.value == "Remux"),
        "{facets:?}"
    );

    let more: reborn_protocol::CatalogTitleVersionsResponse = post(
        "catalog-title-versions",
        Some(&tokens[1]),
        json!({"kind": "movie", "tmdb_id": 1366, "tvdb_id": null}),
    )
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(more.versions.len(), 1);

    // The token is the uploader's: another worker gets 410, the owner the NZB.
    let token = json!({"preview": version.preview});
    assert_eq!(
        post("catalog-preview", Some(&tokens[1]), token.clone())
            .await
            .unwrap()
            .status(),
        410
    );
    let r = post("catalog-preview", Some(&tokens[0]), token)
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let preview: reborn_protocol::CatalogPreviewResponse = r.json().await.unwrap();
    assert!(preview.nzb_xml.contains("rocky@x"));
    assert_eq!(
        post(
            "catalog-preview",
            Some(&tokens[0]),
            json!({"preview": "x.1.y"})
        )
        .await
        .unwrap()
        .status(),
        410
    );
}
