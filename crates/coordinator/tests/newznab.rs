//! Open Newznab API (`GET /api`) over HTTP: search by TMDB id, season and
//! episode, download, unreviewed entries listed, and the per-IP limit.

use reborn_coordinator::media::{Kind, MediaMeta};
use reborn_coordinator::tmdb::{Fetched, TitleInfo, Wanted};
use reborn_coordinator::{api, serve, store};

struct Srv {
    base: String,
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
    let task = tokio::spawn(async move {
        let _ = serve(l, state).await;
    });
    (
        Srv {
            base,
            _dir: dir,
            _task: task,
        },
        ids,
    )
}

async fn get(base: &str, query: &str) -> (u16, String) {
    reborn_core::tls::install_default_provider();
    let r = reqwest::get(format!("{base}/api?{query}")).await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

fn count_items(x: &str) -> usize {
    x.matches("<item>").count()
}

#[tokio::test]
async fn open_newznab_api() {
    let (s, ids) = start().await;

    let (code, caps) = get(&s.base, "t=caps").await;
    assert_eq!(code, 200);
    assert!(caps.contains("<tv-search available=\"yes\" supportedParams=\"q,tmdbid,season,ep\"/>"));

    // one episode, by TMDB id + season + episode; apikey is ignored
    let (_, x) = get(
        &s.base,
        "t=tvsearch&tmdbid=137&season=2&ep=8&apikey=anything",
    )
    .await;
    assert_eq!(count_items(&x), 2, "{x}");
    assert!(
        x.contains("<title>W.I.T.C.H. (2004) S02E08 HD [spa,eng]</title>"),
        "{x}"
    );
    assert!(
        x.contains("<newznab:attr name=\"language\" value=\"spa,eng\"/>"),
        "{x}"
    );
    assert!(x.contains(&format!("{}/api?t=get&amp;id={}", s.base, ids[0])));
    assert!(x.contains("total=\"2\""));

    // whole season, newest first; the whole show
    let (_, x) = get(&s.base, "t=tvsearch&tmdbid=137&season=S02").await;
    assert_eq!(count_items(&x), 3);
    assert!(x.find(&ids[1]).unwrap() < x.find(&ids[0]).unwrap());
    let (_, x) = get(&s.base, "t=tvsearch&tmdbid=137").await;
    assert_eq!(count_items(&x), 4);

    // category filter (HD = 5040 holds HD and 1080p)
    let (_, x) = get(&s.base, "t=tvsearch&tmdbid=137&cat=5040").await;
    assert_eq!(count_items(&x), 3);

    // films, by id; by title (series only have one)
    let (_, x) = get(&s.base, "t=movie&tmdbid=603").await;
    assert_eq!(count_items(&x), 1);
    assert!(x.contains("<newznab:attr name=\"category\" value=\"2045\"/>"));
    let (_, x) = get(&s.base, "t=search&q=w.i.t.c").await;
    assert_eq!(count_items(&x), 4);

    // ids we do not index return nothing rather than everything
    let (_, x) = get(&s.base, "t=movie&imdbid=tt0133093").await;
    assert_eq!(count_items(&x), 0);

    // latest, paginated; the unreviewed NZB is listed too
    let (_, x) = get(&s.base, "t=search&limit=2&offset=1").await;
    assert_eq!(count_items(&x), 2);
    assert!(x.contains("offset=\"1\" total=\"5\""));
    let (_, x) = get(&s.base, "t=search").await;
    assert!(x.contains(&ids[4]));

    // download
    reborn_core::tls::install_default_provider();
    let r = reqwest::get(format!("{}/api?t=get&id={}", s.base, ids[0]))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/x-nzb");
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
    assert!(r.text().await.unwrap().contains("a.mkv"));

    // errors in Newznab form
    let (_, x) = get(&s.base, "t=get&id=zzzzzz").await;
    assert!(x.contains("code=\"300\""));
    let (_, x) = get(&s.base, "t=nope").await;
    assert!(x.contains("code=\"202\""));

    // per-IP limit
    let mut limited = false;
    for _ in 0..api::PUBLIC_API_PER_MINUTE {
        if get(&s.base, "t=caps").await.0 == 429 {
            limited = true;
            break;
        }
    }
    assert!(limited, "the open API must be rate limited");
}

async fn list(base: &str, path: &str) -> (u16, Option<String>, serde_json::Value) {
    reborn_core::tls::install_default_provider();
    let r = reqwest::get(format!("{base}/api/v1/public/catalog/{path}"))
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
    let (code, cors, v) = list(&s.base, "recent?type=series").await;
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
    let (_, _, v) = list(&s.base, "recent?type=movie").await;
    assert_eq!(v["items"][0]["tmdbid"], 603);
    assert!(v["items"][0].get("season").is_none());

    // new: needs a TMDB release date (series: an aired episode)
    let (_, _, v) = list(&s.base, "new?type=series").await;
    assert_eq!(v["total"], 0);

    // popular: one download per address, NZB and day
    let (_, _, v) = list(&s.base, "popular?type=series").await;
    assert_eq!(v["total"], 0);
    for _ in 0..2 {
        let (code, body) = get(&s.base, &format!("t=get&id={}", ids[1])).await;
        assert_eq!(code, 200);
        assert!(body.contains("<nzb"));
    }
    let (_, _, v) = list(&s.base, "popular?type=series&limit=5").await;
    assert_eq!((&v["total"], &v["limit"]), (&1.into(), &5.into()));
    assert_eq!(
        (&v["items"][0]["tmdbid"], &v["items"][0]["grabs"]),
        (&137.into(), &1.into())
    );

    // validation
    assert_eq!(list(&s.base, "trending?type=movie").await.0, 404);
    assert_eq!(list(&s.base, "recent").await.0, 400);
    assert_eq!(list(&s.base, "recent?type=movie&limit=-1").await.0, 400);
    let (_, _, v) = list(&s.base, "recent?type=tv&limit=500&offset=1").await;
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
