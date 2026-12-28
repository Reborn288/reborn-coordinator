//! End-to-end integration tests for coordinator media identification,
//! Palantir canonical naming, warning flags (audio/duration mismatch),
//! random-name MKV title fallback and persistent `catalog_events` audit log.

use axum::{Router, extract::Query, http::StatusCode, routing::get};
use reborn_coordinator::{
    identify::{identify_and_normalize_pending, reidentify_one},
    store::{QueueSettings, Store},
    tmdb::{KEY_API_KEY, TmdbClient, TmdbEndpoint},
};
use reborn_protocol::{AudioStreamInfo, CompleteRequest, CompletedFile, FileMediaInfo};
use reborn_providers::net_guard::NetPolicy;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::net::TcpListener;

const T0: i64 = 1_800_000_000;

#[derive(Deserialize)]
struct SearchQ {
    query: Option<String>,
}

async fn start_mock_tmdb() -> String {
    let app = Router::new()
        .route(
            "/movie/27205",
            get(|| async {
                axum::Json(serde_json::json!({
                    "id": 27205,
                    "title": "Origen",
                    "original_title": "Inception",
                    "release_date": "2010-07-16",
                    "overview": "Un ladrón de sueños.",
                    "poster_path": "/inception.jpg",
                    "runtime": 148
                }))
            }),
        )
        .route(
            "/find/tt1375666",
            get(|| async {
                axum::Json(serde_json::json!({
                    "movie_results": [{
                        "id": 27205,
                        "title": "Origen",
                        "original_title": "Inception",
                        "release_date": "2010-07-16",
                        "overview": "Un ladrón de sueños.",
                        "poster_path": "/inception.jpg"
                    }],
                    "tv_results": []
                }))
            }),
        )
        .route(
            "/search/movie",
            get(|Query(q): Query<SearchQ>| async move {
                let text = q.query.unwrap_or_default().to_lowercase();
                if text.contains("inception") || text.contains("origen") {
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "results": [{
                                "id": 27205,
                                "title": "Origen",
                                "original_title": "Inception",
                                "release_date": "2010-07-16",
                                "overview": "Un ladrón de sueños.",
                                "poster_path": "/inception.jpg"
                            }]
                        })),
                    )
                } else {
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({ "results": [] })),
                    )
                }
            }),
        )
        .route(
            "/search/tv",
            get(|Query(q): Query<SearchQ>| async move {
                let text = q.query.unwrap_or_default().to_lowercase();
                if text.contains("superman") {
                    // only the 1988 cartoon: never the 1941 one
                    return (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "results": [{
                                "id": 10223,
                                "name": "Superman",
                                "original_name": "Superman",
                                "first_air_date": "1988-09-17",
                                "poster_path": "/s.jpg"
                            }]
                        })),
                    );
                }
                if text.contains("breaking bad") {
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({
                            "results": [{
                                "id": 1396,
                                "name": "Breaking Bad",
                                "original_name": "Breaking Bad",
                                "first_air_date": "2008-01-20",
                                "overview": "Profesor de química.",
                                "poster_path": "/bb.jpg"
                            }]
                        })),
                    )
                } else {
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({ "results": [] })),
                    )
                }
            }),
        )
        .route(
            "/tv/1396",
            get(|| async {
                axum::Json(serde_json::json!({
                    "id": 1396,
                    "name": "Breaking Bad",
                    "original_name": "Breaking Bad",
                    "first_air_date": "2008-01-20",
                    "overview": "Profesor de química.",
                    "poster_path": "/bb.jpg"
                }))
            }),
        )
        .route(
            "/find/81189",
            get(|| async {
                axum::Json(serde_json::json!({
                    "movie_results": [],
                    "tv_results": [{ "id": 1396, "name": "Breaking Bad" }]
                }))
            }),
        )
        .route(
            "/find/102621",
            get(|| async {
                axum::Json(serde_json::json!({
                    "movie_results": [],
                    "tv_results": [],
                    "tv_episode_results": [{ "id": 953050, "name": "Unrelated" }]
                }))
            }),
        )
        .route(
            "/tv/1396/season/2/episode/5",
            get(|| async {
                axum::Json(serde_json::json!({
                    "name": "Rotura",
                    "air_date": "2009-04-05"
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn nzb_xml(id: &str, publish_name: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;{publish_name}&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="10" number="1">{id}@x</segment></segments></file></nzb>"#
    )
}

fn complete_one(
    store: &Store,
    worker_id: &str,
    nzb_dir: &Path,
    link: &str,
    file: CompletedFile,
    ts: i64,
) -> String {
    store.import_links(link, 0, ts).expect("import");
    let claimed = store
        .claim(worker_id, ts)
        .expect("claim")
        .expect("assignment");
    let req = CompleteRequest {
        assignment_id: claimed.assignment.assignment_id,
        lease_token: claimed.assignment.lease_token,
        nzb_xml: nzb_xml(&claimed.assignment.job_id, &file.publish_name),
        files: vec![file],
        source_id: None,
        bytes_downloaded: 1000,
        bytes_uploaded: 1000,
        verification: None,
    };
    store
        .complete(worker_id, &req, nzb_dir, ts + 1)
        .expect("complete")
}

#[tokio::test]
async fn identifies_normalizes_rescues_random_mkv_and_logs_audit_events() {
    let base = start_mock_tmdb().await;
    let client = TmdbClient::new(TmdbEndpoint {
        api_base: base,
        language: "es-ES".into(),
        policy: NetPolicy::LOCAL_TESTING,
        min_interval: Duration::ZERO,
        retry_delays: vec![Duration::ZERO],
        idle: Duration::from_secs(1),
    })
    .expect("client");

    let dir = tempfile::tempdir().expect("tmp");
    let nzb_dir = dir.path().join("nzbs");
    std::fs::create_dir_all(&nzb_dir).expect("mkdir");
    let store = Store::open(
        &dir.path().join("coord.db"),
        QueueSettings {
            lease_secs: 100,
            heartbeat_secs: 30,
            max_attempts: 3,
        },
    )
    .expect("open");
    store
        .set_setting(KEY_API_KEY, Some("0123456789abcdef0123456789abcdef"))
        .expect("set key");
    let tok = store.create_enrollment_token("t", 3600, T0).expect("tok");
    let (worker_id, _) = store
        .register_worker(&tok, "worker-1", "linux", "0.1.11", T0)
        .expect("worker");

    // 1. Standard filename + worker streaming probe with 1080p h265 + Spanish audio + matching duration
    let file_ok = CompletedFile {
        original_name: "Inception.2010.1080p.Castellano.mkv".into(),
        publish_name: "rand1.mkv".into(),
        size: 4_294_967_296,
        sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        sample_hash: None,
        original_path: vec!["Peliculas".into()],
        media_info: Some(FileMediaInfo {
            width: 1920,
            height: 1080,
            video_codec: "h265".into(),
            hdr_format: String::new(),
            audio: vec![AudioStreamInfo {
                codec: "EAC3".into(),
                channels: 6,
                language: "spa".into(),
            }],
            subtitles: vec![],
            duration_secs: Some(148 * 60),
            container_title: String::new(),
            container_ext: "mkv".into(),
        }),
    };

    // 2. Random extensionless filename rescued ONLY via embedded MKV container_title + duration mismatch
    let file_random = CompletedFile {
        original_name: "k9x4m2p8q1z7a0b3".into(),
        publish_name: "rand2.bin".into(),
        size: 8_589_934_592,
        sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        sample_hash: None,
        original_path: vec!["Descargas".into()],
        media_info: Some(FileMediaInfo {
            width: 3840,
            height: 2160,
            video_codec: "h265".into(),
            hdr_format: "HDR10".into(),
            audio: vec![AudioStreamInfo {
                codec: "AC3".into(),
                channels: 6,
                language: "eng".into(),
            }],
            subtitles: vec![],
            duration_secs: Some(90 * 60), // 58 min off from 148 min!
            container_title: "Inception (2010)".into(),
            container_ext: "mp4".into(),
        }),
    };

    // 3. TV episode in Spanish season folder ("Temporada 2") with audio mismatch (Castellano promised, only eng present)
    let file_tv = CompletedFile {
        original_name: "05.Castellano.mkv".into(),
        publish_name: "rand3.mkv".into(),
        size: 1_073_741_824,
        sha256: "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".into(),
        sample_hash: None,
        original_path: vec!["Series".into(), "Breaking Bad".into(), "Temporada 2".into()],
        media_info: Some(FileMediaInfo {
            width: 1920,
            height: 1080,
            video_codec: "h264".into(),
            hdr_format: String::new(),
            audio: vec![AudioStreamInfo {
                codec: "AAC".into(),
                channels: 2,
                language: "eng".into(),
            }],
            subtitles: vec![],
            duration_secs: Some(47 * 60),
            container_title: String::new(),
            container_ext: "mkv".into(),
        }),
    };

    let nzb1 = complete_one(
        &store,
        &worker_id,
        &nzb_dir,
        "https://example.org/1",
        file_ok,
        T0 + 10,
    );
    let nzb2 = complete_one(
        &store,
        &worker_id,
        &nzb_dir,
        "https://example.org/2",
        file_random,
        T0 + 20,
    );
    let nzb3 = complete_one(
        &store,
        &worker_id,
        &nzb_dir,
        "https://example.org/3",
        file_tv,
        T0 + 30,
    );

    // Run automatic identification & normalization pass
    let processed = identify_and_normalize_pending(&store, &client, 50)
        .await
        .expect("identify pending");
    assert_eq!(processed, 3);

    let rows = store.catalog(None, None, 100).expect("catalog");
    let by_nzb: HashMap<&str, _> = rows.iter().map(|r| (r.nzb_id.as_str(), r)).collect();

    // Verify #1: normal movie
    let r1 = by_nzb[nzb1.as_str()];
    assert_eq!(r1.tmdb_id, Some(27205));
    assert_eq!(r1.match_source.as_deref(), Some("filename"));
    assert_eq!(r1.match_status, "confirmed");
    assert!(r1.warnings.is_empty(), "warnings: {:?}", r1.warnings);
    let norm1 = r1.normalized_name.as_deref().expect("norm1");
    assert!(norm1.contains("Origen (2010)"), "{norm1}");
    assert!(norm1.contains("[tmdbid=27205]"), "{norm1}");
    assert!(norm1.contains("1080p"), "{norm1}");
    assert!(norm1.contains("h265"), "{norm1}");
    assert!(norm1.contains("EAC3"), "{norm1}");
    assert!(norm1.contains("spa"), "{norm1}");
    assert!(norm1.ends_with(".mkv"), "{norm1}");

    // Verify #2: random extensionless filename rescued via container_title + duration_mismatch flagged
    let r2 = by_nzb[nzb2.as_str()];
    assert_eq!(r2.tmdb_id, Some(27205));
    assert_eq!(r2.match_source.as_deref(), Some("container_title"));
    assert!(
        r2.warnings.iter().any(|w| w == "duration_mismatch"),
        "expected duration_mismatch, got {:?}",
        r2.warnings
    );
    let norm2 = r2.normalized_name.as_deref().expect("norm2");
    assert!(norm2.contains("Origen (2010) [tmdbid=27205]"), "{norm2}");
    assert!(norm2.contains("4k"), "{norm2}");
    assert!(norm2.contains("HDR10"), "{norm2}");
    assert!(
        norm2.ends_with(".mp4"),
        "expected .mp4 extension from container_ext, got {norm2}"
    );

    // Verify #3: TV episode in Spanish "Temporada 2" folder + audio_mismatch flagged
    let r3 = by_nzb[nzb3.as_str()];
    assert_eq!(r3.tmdb_id, Some(1396));
    assert_eq!(r3.season, Some(2));
    assert_eq!(r3.episode, Some(5));
    assert!(
        r3.warnings.iter().any(|w| w == "audio_mismatch"),
        "expected audio_mismatch, got {:?}",
        r3.warnings
    );
    let norm3 = r3.normalized_name.as_deref().expect("norm3");
    assert!(norm3.contains("02x05"), "{norm3}");
    assert!(norm3.contains("Rotura"), "{norm3}");

    // Verify audit events were recorded for each file and linked to nzb_id
    let ev1 = store.catalog_events(Some(r1.id), 50).expect("events");
    let types: Vec<&str> = ev1.iter().map(|e| e.event_type.as_str()).collect();
    assert!(types.contains(&"registered"), "events: {types:?}");
    assert!(types.contains(&"identified"), "events: {types:?}");
    assert!(
        ev1.iter()
            .all(|e| e.nzb_id.as_deref() == Some(nzb1.as_str()))
    );

    // Verify reidentify_one runs cleanly on demand
    let updated = reidentify_one(&store, &client, r1.id)
        .await
        .expect("reidentify");
    assert!(updated);
}

/// A worker upload («Subir») arrives with only its file name: identification
/// stores the quality and audio languages read from it, so the public API
/// can publish them.
#[tokio::test]
async fn local_upload_gets_languages_from_its_name() {
    let base = start_mock_tmdb().await;
    let client = TmdbClient::new(TmdbEndpoint {
        api_base: base,
        language: "es-ES".into(),
        policy: NetPolicy::LOCAL_TESTING,
        min_interval: Duration::ZERO,
        retry_delays: vec![Duration::ZERO],
        idle: Duration::from_secs(1),
    })
    .expect("client");
    let dir = tempfile::tempdir().expect("tmp");
    let store = Store::open(&dir.path().join("coord.db"), QueueSettings::default()).expect("open");
    store
        .set_setting(KEY_API_KEY, Some("0123456789abcdef0123456789abcdef"))
        .expect("set key");
    let tok = store.create_enrollment_token("t", 3600, T0).expect("tok");
    let (worker_id, _) = store
        .register_worker(&tok, "worker-1", "linux", "0.1.22", T0)
        .expect("worker");
    let name = "Origen (2010) [tmdbid=27205] 1080p [spa] [AAC] [2ch] (h264).mkv";
    let req = reborn_protocol::LocalPublicationRequest {
        title: "Origen".into(),
        metadata: Some(reborn_protocol::LocalMediaMetadata {
            kind: reborn_protocol::LocalMediaKind::Movie,
            tmdb_id: Some(27205),
            tvdb_id: None,
            season: None,
            episodes: vec![],
            // an older worker: nothing but the file name
            audio_languages: vec![],
            quality: None,
        }),
        nzb_xml: nzb_xml("local", "movie.mkv"),
        manifest: reborn_protocol::LocalPublicationManifest {
            format: "reborn-manifest/1".into(),
            job_id: "local-job".into(),
            created_at: T0,
            files: vec![reborn_protocol::LocalPublicationFile {
                publish_name: "movie.mkv".into(),
                original_name: name.into(),
                path: vec!["source".into()],
                size: 10,
                sha256: "a".repeat(64),
                sample_hash: None,
                media_info: None,
            }],
        },
        confidence: reborn_protocol::LocalPublicationConfidence::Unverified,
    };
    store
        .publish_local(&worker_id, &req, &dir.path().join("nzbs"), T0)
        .expect("publish");
    let before = &store.catalog(None, None, 10).expect("catalog")[0];
    assert_eq!(
        (before.quality.as_deref(), before.audio.as_deref()),
        (None, None)
    );

    identify_and_normalize_pending(&store, &client, 10)
        .await
        .expect("identify");
    let row = &store.catalog(None, None, 10).expect("catalog")[0];
    assert_eq!(
        row.match_status, "needs_review",
        "a title the uploader chose is not confirmed"
    );
    assert_eq!(row.audio.as_deref(), Some("spa"));
    assert_eq!(row.quality.as_deref(), Some("1080p"));
    let q = reborn_coordinator::store::PublicQuery {
        kind: Some(reborn_coordinator::media::Kind::Movie),
        tmdb_id: Some(27205),
        limit: 10,
        ..Default::default()
    };
    let (_, total) = store.public_search(&q, T0).expect("search");
    assert_eq!(total, 0, "not published until a moderator approves it");

    // A moderator approves the title in the panel.
    let meta = reborn_coordinator::media::MediaMeta {
        kind: reborn_coordinator::media::Kind::Movie,
        tmdb_id: 27205,
        season: None,
        episode: None,
        quality: "1080p".into(),
        audio: "spa".into(),
    };
    store.set_catalog_meta(row.id, meta).expect("approve");
    let approved = &store.catalog(None, None, 10).expect("catalog")[0];
    assert_eq!(approved.match_status, "confirmed");
    assert_eq!(approved.match_source.as_deref(), Some("manual"));
    let (_, total) = store.public_search(&q, T0).expect("search");
    assert_eq!(total, 1, "published after approval");
}

/// One episode published from a worker's «Subir» with this metadata.
/// An upload: top folder, file name, TVDB id, season and episode.
struct Upload<'a> {
    folder: &'a str,
    name: &'a str,
    tvdb_id: Option<u64>,
    season: u32,
    episode: u32,
}

fn local_episode(store: &Store, worker_id: &str, nzb_dir: &Path, job: &str, u: Upload<'_>) {
    let Upload {
        folder,
        name,
        tvdb_id,
        season,
        episode,
    } = u;
    let req = reborn_protocol::LocalPublicationRequest {
        title: format!("{folder} - {name}"),
        metadata: Some(reborn_protocol::LocalMediaMetadata {
            kind: reborn_protocol::LocalMediaKind::Tv,
            tmdb_id: None,
            tvdb_id,
            season: Some(season),
            episodes: vec![episode],
            audio_languages: vec!["spa".into()],
            quality: None,
        }),
        nzb_xml: nzb_xml(job, &format!("{job}.mkv")),
        manifest: reborn_protocol::LocalPublicationManifest {
            format: "reborn-manifest/1".into(),
            job_id: job.into(),
            created_at: T0,
            files: vec![reborn_protocol::LocalPublicationFile {
                publish_name: format!("{job}.mkv"),
                original_name: name.into(),
                path: vec![folder.into(), format!("Temporada {season}")],
                size: 10,
                sha256: "b".repeat(64),
                sample_hash: None,
                media_info: None,
            }],
        },
        confidence: reborn_protocol::LocalPublicationConfidence::Unverified,
    };
    store
        .publish_local(worker_id, &req, nzb_dir, T0)
        .expect("publish");
}

#[tokio::test]
async fn tvdb_ids_are_kept_and_never_replaced_by_a_guess() {
    let base = start_mock_tmdb().await;
    let client = TmdbClient::new(TmdbEndpoint {
        api_base: base,
        language: "es-ES".into(),
        policy: NetPolicy::LOCAL_TESTING,
        min_interval: Duration::ZERO,
        retry_delays: vec![Duration::ZERO],
        idle: Duration::from_secs(1),
    })
    .expect("client");
    let dir = tempfile::tempdir().expect("tmp");
    let nzbs = dir.path().join("nzbs");
    let store = Store::open(&dir.path().join("coord.db"), QueueSettings::default()).expect("open");
    store
        .set_setting(KEY_API_KEY, Some("0123456789abcdef0123456789abcdef"))
        .expect("set key");
    let tok = store.create_enrollment_token("t", 3600, T0).expect("tok");
    let (worker_id, _) = store
        .register_worker(&tok, "worker-1", "linux", "0.1.22", T0)
        .expect("worker");
    // TMDB has no series for TVDB 102621; a name search would say «Superman» (1988)
    local_episode(
        &store,
        &worker_id,
        &nzbs,
        "sup",
        Upload {
            folder: "Superman (1941) [tvdbid=102621]",
            name: "01x02 - Los monstruos mecánicos.mkv",
            tvdb_id: Some(102621),
            season: 1,
            episode: 2,
        },
    );
    // TMDB links TVDB 81189 to Breaking Bad
    local_episode(
        &store,
        &worker_id,
        &nzbs,
        "bb",
        Upload {
            folder: "Breaking Bad (2008) [tvdbid=81189]",
            name: "02x05 - Rotura.mkv",
            tvdb_id: Some(81189),
            season: 2,
            episode: 5,
        },
    );
    // no ids at all, and TMDB's only «Superman» is from another year
    local_episode(
        &store,
        &worker_id,
        &nzbs,
        "old",
        Upload {
            folder: "Superman (1941)",
            name: "01x03 - El tren.mkv",
            tvdb_id: None,
            season: 1,
            episode: 3,
        },
    );

    identify_and_normalize_pending(&store, &client, 10)
        .await
        .expect("identify");
    let rows = store.catalog(None, None, 10).expect("catalog");
    let by = |orig: &str| {
        rows.iter()
            .find(|r| r.original_name.starts_with(orig))
            .unwrap()
    };

    let sup = by("01x02");
    assert_eq!(sup.tmdb_id, None, "never TMDB's 1988 Superman");
    assert_eq!(sup.match_source.as_deref(), Some("tvdbid_tag"));
    assert_eq!(sup.match_status, "needs_review");
    assert!(sup.warnings.contains(&"tmdb_missing".to_string()));

    let bb = by("02x05");
    assert_eq!(bb.tmdb_id, Some(1396));
    assert_eq!(bb.match_source.as_deref(), Some("tvdbid_tag"));
    assert_eq!(bb.match_status, "needs_review");

    let old = by("01x03");
    assert_eq!(old.tmdb_id, None);
    assert_eq!(old.match_status, "needs_review", "1941 is not 1988");
    assert!(
        store.approve_catalog_entry(old.id).is_err(),
        "no id, nothing to approve"
    );

    // A moderator approves the two uploads; the third one is left out.
    store.approve_catalog_entry(sup.id).expect("approve sup");
    store.approve_catalog_entry(bb.id).expect("approve bb");

    // published and findable by TVDB id, with the folder's title
    let q = |tvdb: i64| reborn_coordinator::store::PublicQuery {
        kind: Some(reborn_coordinator::media::Kind::Series),
        tvdb_id: Some(tvdb),
        limit: 10,
        ..Default::default()
    };
    let (items, total) = store.public_search(&q(102621), T0).expect("search");
    assert_eq!(total, 1);
    assert_eq!(items[0].title.as_deref(), Some("Superman"));
    assert_eq!(items[0].year, Some(1941));
    assert_eq!(items[0].meta_source.as_deref(), Some("folder"));
    assert_eq!((items[0].season, items[0].episode), (Some(1), Some(2)));
    let (_, total) = store.public_search(&q(81189), T0).expect("search");
    assert_eq!(total, 1);
    // and by text
    let (items, _) = store
        .public_search(
            &reborn_coordinator::store::PublicQuery {
                title: Some("superman".into()),
                limit: 10,
                ..Default::default()
            },
            T0,
        )
        .expect("search");
    assert_eq!(items.len(), 1);

    // not asked to TMDB again on every pass
    identify_and_normalize_pending(&store, &client, 10)
        .await
        .expect("identify");
    let approved = store.catalog(None, None, 10).expect("catalog");
    let approved = approved
        .iter()
        .find(|r| r.original_name.starts_with("01x02"))
        .unwrap();
    assert_eq!(
        approved.match_status, "confirmed",
        "approval survives a pass"
    );
    assert_eq!(approved.match_source.as_deref(), Some("manual"));
    assert!(
        store
            .catalog_needing_normalization(10)
            .expect("pending")
            .iter()
            .all(|i| i.original_name != sup.original_name)
    );
}
