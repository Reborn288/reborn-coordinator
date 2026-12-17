//! Public Newznab API (`GET /api`) over HTTP: search by TMDB, TVDB or IMDb
//! id, season and episode, download, unreviewed entries listed, API keys and their limits.

use reborn_coordinator::media::{Kind, MediaMeta};
use reborn_coordinator::tmdb::{Fetched, TitleInfo, Wanted};
use reborn_coordinator::{api, serve, store};

struct Srv {
    base: String,
    /// Key of the public API (no limits of its own).
    key: String,
    state: api::Shared,
    _dir: tempfile::TempDir,
    _task: tokio::task::JoinHandle<()>,
}

fn nzb(tag: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;{tag}.mkv&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="1000" number="1">{tag}@x</segment></segments></file></nzb>"#
    )
}

/// Publishes one NZB with its media; `confirm` imports it as `probable`
/// instead of `unverified` (both are public: there is no manual review).
fn publish(
    s: &store::Store,
    dir: &std::path::Path,
    tag: &str,
    meta: MediaMeta,
    now: i64,
    confirm: bool,
) -> String {
    let confidence = if confirm { "probable" } else { "unverified" };
    let id = s
        .import_nzb(&nzb(tag), "manual_import", None, confidence, dir, now)
        .unwrap();
    let row = s
        .catalog_in(None, None, None, 1000)
        .unwrap()
        .into_iter()
        .find(|r| r.nzb_id == id)
        .unwrap();
    s.set_catalog_meta(row.id, meta).unwrap();
    id
}

fn series(tmdb_id: i64, season: i64, episode: i64, quality: &str) -> MediaMeta {
    MediaMeta {
        kind: Kind::Series,
        tmdb_id,
        season: Some(season),
        episode: Some(episode),
        quality: quality.into(),
        audio: "esp,eng".into(),
    }
}

async fn start() -> (Srv, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let nzb_dir = dir.path().join("nzb");
    let st = store::Store::open(&dir.path().join("c.db"), store::QueueSettings::default()).unwrap();
    let ids = vec![
        publish(&st, &nzb_dir, "a", series(137, 2, 8, "HD"), 1_000, true),
        publish(&st, &nzb_dir, "b", series(137, 2, 9, "1080p"), 2_000, true),
        publish(&st, &nzb_dir, "c", series(137, 3, 1, "SD"), 3_000, true),
        publish(
            &st,
            &nzb_dir,
            "d",
            MediaMeta {
                kind: Kind::Movie,
                tmdb_id: 603,
                season: None,
                episode: None,
                quality: "4k".into(),
                audio: "esp".into(),
            },
            4_000,
            true,
        ),
        // not reviewed: listed all the same
        publish(&st, &nzb_dir, "e", series(137, 2, 8, "HD"), 5_000, false),
    ];
    st.tmdb_save(
        Wanted::Title {
            kind: Kind::Series,
            id: 137,
        },
        Fetched::Title(TitleInfo {
            title: "W.I.T.C.H.".into(),
            year: Some(2004),
            overview: None,
            poster_path: None,
            runtime_mins: None,
            release_date: Some("2004-12-18".into()),
        }),
        10,
    )
    .unwrap();
    let (_, key) = st.create_api_key(&key_input("tests"), 1).unwrap();
    let salt = [7u8; 16];
    let state = api::state(
        st,
        api::AppConfig {
            nzb_dir,
            admin_password_hash: api::hash_password(&salt, "pw"),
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
    let srv_state = std::sync::Arc::clone(&state);
    let task = tokio::spawn(async move {
        let _ = serve(l, srv_state).await;
    });
    (
        Srv {
            base,
            key,
            state,
            _dir: dir,
            _task: task,
        },
        ids,
    )
}

fn key_input(name: &str) -> store::ApiKeyInput {
    store::ApiKeyInput {
        name: name.into(),
        can_search: true,
        can_get: true,
        per_minute: None,
        grabs_per_day: None,
        disabled: false,
        note: None,
    }
}

/// `GET /api?{query}` without adding a key.
async fn get_raw(base: &str, query: &str) -> (u16, String) {
    reborn_core::tls::install_default_provider();
    let r = reqwest::get(format!("{base}/api?{query}")).await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// `GET /api?{query}` with the test key.
async fn get(s: &Srv, query: &str) -> (u16, String) {
    get_raw(&s.base, &format!("{query}&apikey={}", s.key)).await
}

fn count_items(x: &str) -> usize {
    x.matches("<item>").count()
}

#[tokio::test]
async fn open_newznab_api() {
    let (s, ids) = start().await;

    let (code, caps) = get(&s, "t=caps").await;
    assert_eq!(code, 200);
    assert!(caps.contains("<tv-search available=\"yes\" supportedParams=\"q,tmdbid,season,ep\"/>"));

    // one episode, by TMDB id + season + episode
    let (_, x) = get(&s, "t=tvsearch&tmdbid=137&season=2&ep=8").await;
    assert_eq!(count_items(&x), 2, "{x}");
    assert!(
        x.contains("<title>W.I.T.C.H. (2004) S02E08 HD [spa,eng]</title>"),
        "{x}"
    );
    assert!(
        x.contains("<newznab:attr name=\"language\" value=\"spa,eng\"/>"),
        "{x}"
    );
    // the download links carry the caller's key
    assert!(x.contains(&format!(
        "{}/api?t=get&amp;id={}&amp;apikey={}",
        s.base, ids[0], s.key
    )));
    assert!(x.contains("total=\"2\""));

    // whole season, newest first; the whole show
    let (_, x) = get(&s, "t=tvsearch&tmdbid=137&season=S02").await;
    assert_eq!(count_items(&x), 3);
    assert!(x.find(&ids[1]).unwrap() < x.find(&ids[0]).unwrap());
    let (_, x) = get(&s, "t=tvsearch&tmdbid=137").await;
    assert_eq!(count_items(&x), 4);

    // category filter (HD = 5040 holds HD and 1080p)
    let (_, x) = get(&s, "t=tvsearch&tmdbid=137&cat=5040").await;
    assert_eq!(count_items(&x), 3);

    // films, by id; by title (series only have one)
    let (_, x) = get(&s, "t=movie&tmdbid=603").await;
    assert_eq!(count_items(&x), 1);
    assert!(x.contains("<newznab:attr name=\"category\" value=\"2045\"/>"));
    let (_, x) = get(&s, "t=search&q=w.i.t.c").await;
    assert_eq!(count_items(&x), 4);

    // ids we do not index return nothing rather than everything
    let (_, x) = get(&s, "t=tvsearch&tvmazeid=99").await;
    assert_eq!(count_items(&x), 0);
    // an IMDb / TVDB id nothing carries yet finds nothing either
    let (_, x) = get(&s, "t=movie&imdbid=tt0133093").await;
    assert_eq!(count_items(&x), 0);
    // latest, paginated; the unreviewed NZB is listed too
    let (_, x) = get(&s, "t=search&limit=2&offset=1").await;
    assert_eq!(count_items(&x), 2);
    assert!(x.contains("offset=\"1\" total=\"5\""));
    let (_, x) = get(&s, "t=search").await;
    assert!(x.contains(&ids[4]));

    // download
    reborn_core::tls::install_default_provider();
    let r = reqwest::get(format!(
        "{}/api?t=get&id={}&apikey={}",
        s.base, ids[0], s.key
    ))
    .await
    .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/x-nzb");
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
    assert!(r.text().await.unwrap().contains("a.mkv"));

    // errors in Newznab form
    let (_, x) = get(&s, "t=get&id=zzzzzz").await;
    assert!(x.contains("code=\"300\""));
    let (_, x) = get(&s, "t=nope").await;
    assert!(x.contains("code=\"202\""));

    // per-key limit
    let mut limited = false;
    for _ in 0..api::PUBLIC_API_PER_MINUTE {
        if get(&s, "t=caps").await.0 == 429 {
            limited = true;
            break;
        }
    }
    assert!(limited, "the public API must be rate limited");
}

#[tokio::test]
async fn search_by_tvdb_and_imdb_ids() {
    let (s, ids) = start().await;
    let (_, x) = get(&s, "t=tvsearch&tvdbid=555").await;
    assert_eq!(count_items(&x), 0);

    // one entry linking a TVDB / IMDb id to a TMDB title makes the whole
    // title findable by it
    let st = &s.state.store;
    let row = |nzb: &str| {
        st.catalog_in(None, None, None, 1000)
            .unwrap()
            .into_iter()
            .find(|r| r.nzb_id == nzb)
            .unwrap()
            .id
    };
    st.set_catalog_external_ids(row(&ids[0]), Some(555), None)
        .unwrap();
    st.set_catalog_external_ids(row(&ids[3]), None, Some("tt0133093"))
        .unwrap();
    let (_, x) = get(&s, "t=tvsearch&tvdbid=555").await;
    assert_eq!(count_items(&x), 4, "{x}");
    let (_, x) = get(&s, "t=tvsearch&tvdbid=555&season=2&ep=9").await;
    assert_eq!(count_items(&x), 1, "{x}");
    assert!(x.contains(&ids[1]));
    // several ids: any of them
    let (_, x) = get(&s, "t=tvsearch&tmdbid=1&tvdbid=555&season=3").await;
    assert_eq!(count_items(&x), 1, "{x}");
    let (_, x) = get(&s, "t=movie&imdbid=0133093").await;
    assert_eq!(count_items(&x), 1, "{x}");
    assert!(
        x.contains("<newznab:attr name=\"imdb\" value=\"0133093\"/>"),
        "{x}"
    );
    // TMDB and IMDb ids of a film and a series never mix
    let (_, x) = get(&s, "t=tvsearch&imdbid=tt0133093").await;
    assert_eq!(count_items(&x), 0, "{x}");

    // a series TMDB does not have: published by its TVDB id alone
    let lone = st
        .import_nzb(
            &nzb("f"),
            "manual_import",
            None,
            "probable",
            &s.state.cfg.nzb_dir,
            6_000,
        )
        .unwrap();
    let lone_row = row(&lone);
    st.apply_catalog_identification(
        lone_row,
        Some(Kind::Series),
        None,
        Some(1),
        Some(3),
        None,
        "tvdbid_tag",
        "confirmed",
        &[],
        "identified",
        None,
        6_000,
    )
    .unwrap();
    st.set_catalog_external_ids(lone_row, Some(102621), None)
        .unwrap();
    let (_, x) = get(&s, "t=tvsearch&tvdbid=102621&season=1&ep=3").await;
    assert_eq!(count_items(&x), 1, "{x}");
    assert!(x.contains("<title>TVDB 102621 S01E03</title>"), "{x}");
    assert!(
        x.contains("<newznab:attr name=\"tvdbid\" value=\"102621\"/>"),
        "{x}"
    );
    assert!(!x.contains("name=\"tmdbid\""), "{x}");
    // and listed among the newest
    let (_, x) = get(&s, "t=search&limit=1").await;
    assert!(x.contains(&lone), "{x}");
}

async fn list(s: &Srv, path: &str) -> (u16, Option<String>, serde_json::Value) {
    reborn_core::tls::install_default_provider();
    let r = reqwest::Client::new()
        .get(format!("{}/api/v1/public/catalog/{path}", s.base))
        .header("x-api-key", &s.key)
        .send()
        .await
        .unwrap();
    let cors = r
        .headers()
        .get("access-control-allow-origin")
        .map(|v| v.to_str().unwrap().to_string());
    (r.status().as_u16(), cors, r.json().await.unwrap())
}

#[tokio::test]
async fn public_catalog_lists() {
    let (s, ids) = start().await;

    // recent: one entry per title, newest added first
    let (code, cors, v) = list(&s, "recent?type=series").await;
    assert_eq!((code, cors.as_deref()), (200, Some("*")));
    assert_eq!(v["list"], "recent");
    assert_eq!(v["total"], 1);
    let e = &v["items"][0];
    assert_eq!(
        (
            &e["tmdbid"],
            &e["title"],
            &e["season"],
            &e["episode"],
            &e["nzbs"]
        ),
        (
            &137.into(),
            &"W.I.T.C.H.".into(),
            &2.into(),
            &8.into(),
            &4.into()
        )
    );
    assert_eq!(e["release_date"], "2004-12-18");
    let (_, _, v) = list(&s, "recent?type=movie").await;
    assert_eq!(v["items"][0]["tmdbid"], 603);
    assert!(v["items"][0].get("season").is_none());

    // new: needs a TMDB release date (series: an aired episode)
    let (_, _, v) = list(&s, "new?type=series").await;
    assert_eq!(v["total"], 0);

    // popular: one download per address, NZB and day
    let (_, _, v) = list(&s, "popular?type=series").await;
    assert_eq!(v["total"], 0);
    for _ in 0..2 {
        let (code, body) = get(&s, &format!("t=get&id={}", ids[1])).await;
        assert_eq!(code, 200);
        assert!(body.contains("<nzb"));
    }
    let (_, _, v) = list(&s, "popular?type=series&limit=5").await;
    assert_eq!((&v["total"], &v["limit"]), (&1.into(), &5.into()));
    assert_eq!(
        (&v["items"][0]["tmdbid"], &v["items"][0]["grabs"]),
        (&137.into(), &1.into())
    );

    // validation
    assert_eq!(list(&s, "trending?type=movie").await.0, 404);
    assert_eq!(list(&s, "recent").await.0, 400);
    assert_eq!(list(&s, "recent?type=movie&limit=-1").await.0, 400);
    let (_, _, v) = list(&s, "recent?type=tv&limit=500&offset=1").await;
    assert_eq!(
        (&v["limit"], &v["offset"], &v["type"]),
        (&100.into(), &1.into(), &"series".into())
    );
    assert_eq!(v["items"].as_array().unwrap().len(), 0);
}

/// Walking the whole catalog page by page (as mirrors do) returns every
/// published NZB once, newest first, with its metadata; also with a title.
#[test]
fn public_search_pages_cover_the_catalog_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let nzb_dir = dir.path().join("nzb");
    let st = store::Store::open(&dir.path().join("c.db"), store::QueueSettings::default()).unwrap();
    let mut ids = vec![];
    for i in 0..7 {
        ids.push(publish(
            &st,
            &nzb_dir,
            &format!("p{i}"),
            series(137, 1, i + 1, "1080p"),
            1_000 + i * 10,
            true,
        ));
    }
    st.tmdb_save(
        Wanted::Title {
            kind: Kind::Series,
            id: 137,
        },
        Fetched::Title(TitleInfo {
            title: "W.I.T.C.H.".into(),
            year: Some(2004),
            overview: None,
            poster_path: None,
            runtime_mins: None,
            release_date: Some("2004-12-18".into()),
        }),
        10,
    )
    .unwrap();
    let newest_first: Vec<String> = ids.iter().rev().cloned().collect();
    for title in [None, Some("w.i.t.c".to_string())] {
        let mut seen = vec![];
        for offset in (0..9).step_by(3) {
            let (items, total) = st
                .public_search(
                    &store::PublicQuery {
                        kind: None,
                        tmdb_id: None,
                        tvdb_id: None,
                        imdb_id: None,
                        season: None,
                        episode: None,
                        title: title.clone(),
                        limit: 3,
                        offset,
                    },
                    2_000,
                )
                .unwrap();
            assert_eq!(total, 7);
            for it in items {
                assert_eq!(it.title.as_deref(), Some("W.I.T.C.H."));
                assert_eq!(it.episode, Some(it.published_at / 10 - 99));
                seen.push(it.nzb_id);
            }
        }
        assert_eq!(seen, newest_first, "title filter: {title:?}");
    }
}

async fn reload_with(s: &Srv, input: store::ApiKeyInput) -> String {
    let (_, secret) = s.state.store.create_api_key(&input, 1).unwrap();
    api::reload_api_keys(&s.state).await.unwrap();
    secret
}

#[tokio::test]
async fn api_keys_gate_limit_and_count() {
    let (s, ids) = start().await;
    let grab = format!("t=get&id={}", ids[0]);

    // no key, unknown key
    let (_, x) = get_raw(&s.base, "t=caps").await;
    assert!(x.contains("code=\"100\""), "{x}");
    let (_, x) = get_raw(&s.base, "t=search&apikey=rbk_nope").await;
    assert!(x.contains("code=\"100\""), "{x}");

    // disabled
    let mut i = key_input("off");
    i.disabled = true;
    let off = reload_with(&s, i).await;
    let (_, x) = get_raw(&s.base, &format!("t=caps&apikey={off}")).await;
    assert!(x.contains("code=\"101\""), "{x}");

    // search only: no downloads
    let mut i = key_input("search only");
    i.can_get = false;
    let so = reload_with(&s, i).await;
    let (_, x) = get_raw(&s.base, &format!("{grab}&apikey={so}")).await;
    assert!(x.contains("code=\"102\""), "{x}");
    let (_, x) = get_raw(&s.base, &format!("t=search&apikey={so}")).await;
    assert!(x.contains("<item>"), "{x}");

    // one download a day
    let mut i = key_input("one a day");
    i.grabs_per_day = Some(1);
    let one = reload_with(&s, i).await;
    let (code, x) = get_raw(&s.base, &format!("{grab}&apikey={one}")).await;
    assert_eq!(code, 200);
    assert!(x.contains("<nzb"));
    let (code, x) = get_raw(&s.base, &format!("{grab}&apikey={one}")).await;
    assert_eq!(code, 429);
    assert!(x.contains("code=\"501\""), "{x}");

    // two requests a minute
    let mut i = key_input("slow");
    i.per_minute = Some(2);
    let slow = reload_with(&s, i).await;
    for _ in 0..2 {
        assert_eq!(
            get_raw(&s.base, &format!("t=caps&apikey={slow}")).await.0,
            200
        );
    }
    let (code, x) = get_raw(&s.base, &format!("t=caps&apikey={slow}")).await;
    assert_eq!(code, 429);
    assert!(x.contains("code=\"500\""), "{x}");

    // lists: key in the query too; refused without one or disabled
    reborn_core::tls::install_default_provider();
    let base = s.base.clone();
    let lists = |q: String| {
        let base = base.clone();
        async move {
            let r = reqwest::get(format!(
                "{base}/api/v1/public/catalog/recent?type=series{q}"
            ))
            .await
            .unwrap();
            let code = r.status().as_u16();
            (code, r.json::<serde_json::Value>().await.unwrap())
        }
    };
    let (code, v) = lists(String::new()).await;
    assert_eq!((code, &v["code"]), (401, &"api_key_required".into()));
    let (code, v) = lists(format!("&apikey={off}")).await;
    assert_eq!((code, &v["code"]), (403, &"api_key_disabled".into()));
    assert_eq!(lists(format!("&apikey={so}")).await.0, 200);

    // usage is counted per key and day
    api::flush_api_key_usage(&s.state).await.unwrap();
    let keys = s.state.store.list_api_keys().unwrap();
    let id = |name: &str| keys.iter().find(|k| k.name == name).unwrap().id.clone();
    let usage = |name: &str| {
        let u = s.state.store.api_key_usage(&id(name), 0).unwrap();
        assert_eq!(u.len(), 1, "{name}: {u:?}");
        (u[0].searches, u[0].lists, u[0].grabs, u[0].limited)
    };
    assert_eq!(usage("one a day"), (0, 0, 1, 1));
    assert_eq!(usage("search only"), (1, 1, 0, 0));
    assert_eq!(usage("slow"), (0, 0, 0, 1));
    let k = keys.iter().find(|k| k.name == "slow").unwrap();
    assert_eq!(k.last_ip.as_deref(), Some("127.0.0.1"));
    assert!(k.last_used_at.is_some());

    // without a valid key, the per-IP limit still applies
    let mut limited = false;
    for _ in 0..=api::PUBLIC_API_PER_MINUTE {
        if get_raw(&s.base, "t=caps").await.0 == 429 {
            limited = true;
            break;
        }
    }
    assert!(
        limited,
        "requests without a key must be rate limited per IP"
    );
}

#[tokio::test]
async fn admin_manages_api_keys() {
    let (s, _) = start().await;
    reborn_core::tls::install_default_provider();
    let c = reqwest::Client::new();
    let r = c
        .post(format!("{}/api/v1/admin/login", s.base))
        .json(&serde_json::json!({"password": "pw"}))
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
    let csrf = r.json::<serde_json::Value>().await.unwrap()["csrf"]
        .as_str()
        .unwrap()
        .to_string();
    let admin = |m: reqwest::Method, path: &str| {
        c.request(m, format!("{}/api/v1/admin{path}", s.base))
            .header("cookie", &cookie)
            .header("x-csrf-token", &csrf)
    };

    // created: shown once, works at once
    let v: serde_json::Value = admin(reqwest::Method::POST, "/api-keys")
        .json(&serde_json::json!({"name": "Addon", "per_minute": 50}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let secret = v["api_key"].as_str().unwrap().to_string();
    let id = v["key"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["key"]["per_minute"], 50);
    assert!(v["key"].get("key_hash").is_none());
    let (_, x) = get_raw(&s.base, &format!("t=search&apikey={secret}")).await;
    assert!(x.contains("<item>"), "{x}");

    // listed with today's use (pending counters included)
    let v: serde_json::Value = admin(reqwest::Method::GET, "/api-keys")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = v
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == id.as_str())
        .unwrap();
    assert_eq!(row["today"]["searches"], 1);
    assert_eq!(row["last_30_days"]["searches"], 1);
    let v: serde_json::Value = admin(
        reqwest::Method::GET,
        &format!("/api-keys/{id}/usage?days=7"),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(v.as_array().unwrap().len(), 7);
    assert_eq!(v[6]["searches"], 1);

    // disabled: refused at once
    let r = admin(reqwest::Method::PUT, &format!("/api-keys/{id}"))
        .json(&serde_json::json!({"name": "Addon", "disabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let (_, x) = get_raw(&s.base, &format!("t=search&apikey={secret}")).await;
    assert!(x.contains("code=\"101\""), "{x}");

    // rotated: the old secret stops working, the new one is enabled again
    admin(reqwest::Method::PUT, &format!("/api-keys/{id}"))
        .json(&serde_json::json!({"name": "Addon"}))
        .send()
        .await
        .unwrap();
    let v: serde_json::Value = admin(reqwest::Method::POST, &format!("/api-keys/{id}/rotate"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let new_secret = v["api_key"].as_str().unwrap();
    let (_, x) = get_raw(&s.base, &format!("t=search&apikey={secret}")).await;
    assert!(x.contains("code=\"100\""), "{x}");
    let (_, x) = get_raw(&s.base, &format!("t=search&apikey={new_secret}")).await;
    assert!(x.contains("<item>"), "{x}");

    // bad settings, then deleted
    let r = admin(reqwest::Method::POST, "/api-keys")
        .json(&serde_json::json!({"name": " "}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = admin(reqwest::Method::DELETE, &format!("/api-keys/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let (_, x) = get_raw(&s.base, &format!("t=search&apikey={new_secret}")).await;
    assert!(x.contains("code=\"100\""), "{x}");
}

/// 100 requests at once (as a script with many threads would send them):
/// only the short burst passes, with a key and without one, whatever
/// `X-Forwarded-For` says.
#[tokio::test]
async fn public_api_resists_bursts() {
    let (s, _) = start().await;
    reborn_core::tls::install_default_provider();
    let c = reqwest::Client::new();
    let burst = |query: String, spoof: bool| {
        let c = c.clone();
        let base = s.base.clone();
        async move {
            let tasks: Vec<_> = (0..100)
                .map(|i| {
                    let c = c.clone();
                    let url = format!("{base}/api?{query}");
                    tokio::spawn(async move {
                        let mut r = c.get(url);
                        if spoof {
                            r = r.header("x-forwarded-for", format!("203.0.113.{i}"));
                        }
                        let r = r.send().await.unwrap();
                        (r.status().as_u16(), r.text().await.unwrap())
                    })
                })
                .collect();
            let mut ok = 0;
            let mut limited = 0;
            for t in tasks {
                let (code, body) = t.await.unwrap();
                if code == 429 {
                    limited += 1;
                } else if !body.contains("code=\"500\"") {
                    ok += 1;
                }
            }
            (ok, limited)
        }
    };
    let (ok, limited) = burst(format!("t=caps&apikey={}", s.key), false).await;
    assert!(ok <= 21, "with a key: {ok} passed at once");
    assert_eq!(ok + limited, 100);
    let (ok, limited) = burst("t=caps".into(), true).await;
    assert!(ok <= 21, "without a key: {ok} passed at once");
    assert_eq!(ok + limited, 100);
}
