use super::*;
use crate::store::QueueSettings;

/// `(nzb, kind, tmdb, season, episode, quality, audio, size, published, state, confirmed, worker)`
type Seed<'a> = (
    &'a str,
    &'a str,
    i64,
    Option<i64>,
    Option<i64>,
    &'a str,
    &'a str,
    i64,
    i64,
    &'a str,
    bool,
    &'a str,
);

fn seed(store: &Store, rows: &[Seed]) {
    let c = store.conn.lock().unwrap();
    for (
        nzb,
        kind,
        tmdb,
        season,
        episode,
        quality,
        audio,
        size,
        published,
        state,
        confirmed,
        worker,
    ) in rows
    {
        c.execute(
            "INSERT INTO nzbs(id, provenance, state, size, xml_sha256, created_at)
             VALUES (?1, 'local_generated', ?2, ?3, 'sha', ?4)",
            params![nzb, state, size, published],
        )
        .unwrap();
        c.execute(
            "INSERT INTO catalog_files(nzb_id, original_name, publish_name, size, provenance,
                 confidence, published_at, kind, tmdb_id, season, episode, quality, audio,
                 match_status, worker_id)
             VALUES (?1, ?2, 'x', ?3, 'local_generated', 'confirmed', ?4, ?5, ?6, ?7, ?8, ?9,
                     ?10, ?11, ?12)",
            params![
                nzb,
                format!("{nzb}.{quality}.mkv"),
                size,
                published,
                kind,
                tmdb,
                season,
                episode,
                quality,
                audio,
                if *confirmed {
                    "confirmed"
                } else {
                    "unverified"
                },
                worker
            ],
        )
        .unwrap();
    }
    c.execute_batch(
        "INSERT OR IGNORE INTO tmdb_meta(kind, tmdb_id, status, title, year, poster_path, fetched_at) VALUES
            ('movie', 1, 'ok', 'Alien', 1979, '/alien.jpg', 1),
            ('movie', 2, 'ok', 'Blade Runner', 1982, NULL, 1),
            ('series', 3, 'ok', 'Cosmos', 2014, NULL, 1);
         INSERT OR IGNORE INTO content_genres(kind, tmdb_id, genre_id) VALUES
            ('movie', 1, 27), ('movie', 1, 878), ('movie', 2, 878), ('series', 3, 99);",
    )
    .unwrap();
}

fn fill(store: &Store) {
    while store.fill_catalog_facets_step(2).unwrap().is_some() {}
}

fn catalog() -> Store {
    let store = Store::open_in_memory(QueueSettings::default()).unwrap();
    seed(
        &store,
        &[
            (
                "alienuhd",
                "movie",
                1,
                None,
                None,
                "2160p Remux",
                "eng,esp",
                80,
                30,
                "verified",
                true,
                "w1",
            ),
            (
                "alienweb",
                "movie",
                1,
                None,
                None,
                "1080p WEB-DL",
                "eng",
                8,
                20,
                "complete",
                true,
                "w2",
            ),
            (
                "alienbad",
                "movie",
                1,
                None,
                None,
                "720p",
                "eng",
                2,
                40,
                "unavailable",
                true,
                "w2",
            ),
            (
                "blade",
                "movie",
                2,
                None,
                None,
                "1080p BDRip",
                "esp",
                10,
                10,
                "verified",
                false,
                "w1",
            ),
            (
                "cosmos1",
                "series",
                3,
                Some(1),
                Some(1),
                "1080p WEB-DL",
                "eng",
                3,
                50,
                "complete",
                true,
                "w2",
            ),
            (
                "cosmos2",
                "series",
                3,
                Some(1),
                Some(2),
                "1080p WEB-DL",
                "eng",
                3,
                51,
                "complete",
                true,
                "w2",
            ),
            (
                "cosmos3",
                "series",
                3,
                Some(2),
                Some(1),
                "2160p WEB-DL",
                "eng",
                6,
                52,
                "complete",
                true,
                "w2",
            ),
        ],
    );
    fill(&store);
    // What the writer triggers queued while seeding.
    store.refresh_catalog_facets(1000).unwrap();
    store
}

fn browse(store: &Store, req: CatalogBrowseRequest) -> CatalogBrowseResponse {
    store
        .uploader_catalog_browse("w1", &req, 100, &|nzb| format!("t:{nzb}"))
        .unwrap()
}

fn titles(page: &CatalogBrowseResponse) -> Vec<String> {
    page.titles
        .iter()
        .map(|t| t.title.clone().unwrap_or_default())
        .collect()
}

#[test]
fn browse_groups_versions_by_title_newest_first() {
    let store = catalog();
    let page = browse(&store, CatalogBrowseRequest::default());
    assert_eq!(titles(&page), ["Cosmos", "Alien", "Blade Runner"]);
    assert_eq!(page.total, 3);
    assert!(!page.has_more);
    let alien = &page.titles[1];
    assert_eq!(alien.tmdb_id, Some(1));
    assert_eq!(alien.poster_path.as_deref(), Some("/alien.jpg"));
    assert_eq!(alien.genres, ["Ciencia ficción", "Terror"]);
    // The unavailable version is left out.
    assert_eq!(alien.version_count, 2);
    assert_eq!(alien.matching_count, 2);
    let first = &alien.versions[0].version;
    assert_eq!(first.resolution.as_deref(), Some("2160p"));
    assert_eq!(first.quality_extra.as_deref(), Some("Remux"));
    assert!(first.publication.visible_in_api);
    assert_eq!(alien.versions[0].preview, "t:alienuhd");
    assert!(alien.versions[0].mine);
    assert!(!alien.versions[1].mine);
    let cosmos = &page.titles[0];
    assert_eq!(cosmos.kind, LocalMediaKind::Tv);
    assert_eq!(cosmos.version_count, 3);
}

#[test]
fn version_filters_keep_titles_with_one_passing_version() {
    let store = catalog();
    let page = browse(
        &store,
        CatalogBrowseRequest {
            resolutions: vec!["2160p".into()],
            ..Default::default()
        },
    );
    assert_eq!(titles(&page), ["Cosmos", "Alien"]);
    // Every version is listed, those passing the filters first.
    let alien = &page.titles[1];
    assert_eq!((alien.version_count, alien.matching_count), (2, 1));
    assert!(alien.versions[0].matches && !alien.versions[1].matches);

    let spanish = browse(
        &store,
        CatalogBrowseRequest {
            audio_languages: vec!["esp".into(), "eng".into()],
            ..Default::default()
        },
    );
    assert_eq!(titles(&spanish), ["Alien"]);
    let sources = browse(
        &store,
        CatalogBrowseRequest {
            sources: vec!["BluRay".into()],
            ..Default::default()
        },
    );
    assert_eq!(titles(&sources), ["Blade Runner"]);
    let mine = browse(
        &store,
        CatalogBrowseRequest {
            mine: true,
            ..Default::default()
        },
    );
    assert_eq!(titles(&mine), ["Alien", "Blade Runner"]);
    let big = browse(
        &store,
        CatalogBrowseRequest {
            size_min: Some(9),
            size_max: Some(50),
            ..Default::default()
        },
    );
    assert_eq!(titles(&big), ["Blade Runner"]);
    let pending = browse(
        &store,
        CatalogBrowseRequest {
            review: Some(CatalogReviewFilter::Pending),
            kind: Some(LocalMediaKind::Movie),
            ..Default::default()
        },
    );
    assert_eq!(titles(&pending), ["Blade Runner"]);
    let unavailable = browse(
        &store,
        CatalogBrowseRequest {
            review: Some(CatalogReviewFilter::Unavailable),
            ..Default::default()
        },
    );
    assert_eq!(titles(&unavailable), ["Alien"]);
    assert_eq!(unavailable.titles[0].version_count, 3);
    assert!(
        unavailable.titles[0].versions[0]
            .version
            .publication
            .unavailable
    );
}

#[test]
fn title_filters_sorting_and_pages() {
    let store = catalog();
    let scifi = browse(
        &store,
        CatalogBrowseRequest {
            genres: vec![878],
            year_min: Some(1980),
            ..Default::default()
        },
    );
    assert_eq!(titles(&scifi), ["Blade Runner"]);
    let search = browse(
        &store,
        CatalogBrowseRequest {
            search: Some("ali".into()),
            ..Default::default()
        },
    );
    assert_eq!(titles(&search), ["Alien"]);
    let by_id = browse(
        &store,
        CatalogBrowseRequest {
            search: Some("2".into()),
            ..Default::default()
        },
    );
    assert_eq!(titles(&by_id), ["Blade Runner"]);
    // an IMDb id finds the title of the files that carry it
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "UPDATE catalog_files SET imdb_id = 'tt0078748' WHERE tmdb_id = 1",
            [],
        )
        .unwrap();
    for q in ["tt0078748", "TT0078748"] {
        let by_imdb = browse(
            &store,
            CatalogBrowseRequest {
                search: Some(q.into()),
                ..Default::default()
            },
        );
        assert_eq!(titles(&by_imdb), ["Alien"], "{q}");
    }
    let unknown = browse(
        &store,
        CatalogBrowseRequest {
            search: Some("tt0000001".into()),
            ..Default::default()
        },
    );
    assert!(unknown.titles.is_empty());
    let single = browse(
        &store,
        CatalogBrowseRequest {
            versions: Some(CatalogVersionsFilter::Single),
            ..Default::default()
        },
    );
    assert_eq!(titles(&single), ["Blade Runner"]);
    let by_title = browse(
        &store,
        CatalogBrowseRequest {
            sort: CatalogSort::Title,
            page_size: 2,
            ..Default::default()
        },
    );
    assert_eq!(titles(&by_title), ["Alien", "Blade Runner"]);
    assert!(by_title.has_more);
    let second = browse(
        &store,
        CatalogBrowseRequest {
            sort: CatalogSort::Title,
            page_size: 2,
            page: 1,
            ..Default::default()
        },
    );
    assert_eq!(titles(&second), ["Cosmos"]);
    assert_eq!(second.total, 3);
    let past = browse(
        &store,
        CatalogBrowseRequest {
            page_size: 2,
            page: 5,
            ..Default::default()
        },
    );
    assert!(past.titles.is_empty());
    assert_eq!(past.total, 3);
    for sort in [
        CatalogSort::Oldest,
        CatalogSort::Largest,
        CatalogSort::Smallest,
        CatalogSort::Year,
        CatalogSort::Versions,
    ] {
        let page = browse(
            &store,
            CatalogBrowseRequest {
                sort,
                ..Default::default()
            },
        );
        assert_eq!(page.titles.len(), 3, "{sort:?}");
    }
    let versions = browse(
        &store,
        CatalogBrowseRequest {
            sort: CatalogSort::Versions,
            ..Default::default()
        },
    );
    assert_eq!(titles(&versions)[0], "Cosmos");
    let largest = browse(
        &store,
        CatalogBrowseRequest {
            sort: CatalogSort::Largest,
            ..Default::default()
        },
    );
    assert_eq!(titles(&largest)[0], "Alien");
}

#[test]
fn limits_are_enforced() {
    let store = catalog();
    let too_many = CatalogBrowseRequest {
        resolutions: vec!["x".into(); MAX_BROWSE_FILTER_VALUES + 1],
        ..Default::default()
    };
    assert!(
        store
            .uploader_catalog_browse("w1", &too_many, 100, &|n| n.into())
            .is_err()
    );
    let long = CatalogBrowseRequest {
        search: Some("x".repeat(MAX_FILTER_TEXT + 1)),
        ..Default::default()
    };
    assert!(
        store
            .uploader_catalog_browse("w1", &long, 100, &|n| n.into())
            .is_err()
    );
    // Wildcards are taken literally.
    let wild = browse(
        &store,
        CatalogBrowseRequest {
            search: Some("%".into()),
            ..Default::default()
        },
    );
    assert!(wild.titles.is_empty());
}

#[test]
fn title_versions_pages_and_marks_matches() {
    let store = catalog();
    let all = store
        .uploader_catalog_title_versions(
            "w1",
            &CatalogTitleVersionsRequest {
                kind: LocalMediaKind::Tv,
                tmdb_id: Some(3),
                tvdb_id: None,
                season: None,
                offset: 0,
                filters: Some(CatalogBrowseRequest {
                    resolutions: vec!["2160p".into()],
                    ..Default::default()
                }),
            },
            100,
            &|n| n.into(),
        )
        .unwrap();
    assert_eq!(all.versions.len(), 3);
    assert!(!all.has_more);
    assert!(all.versions[0].matches);
    assert_eq!(all.versions[0].version.season, Some(2));
    assert!(!all.versions[1].matches);
    let season = store
        .uploader_catalog_title_versions(
            "w1",
            &CatalogTitleVersionsRequest {
                kind: LocalMediaKind::Tv,
                tmdb_id: Some(3),
                tvdb_id: None,
                season: Some(1),
                offset: 1,
                filters: None,
            },
            100,
            &|n| n.into(),
        )
        .unwrap();
    assert_eq!(season.versions.len(), 1);
    assert_eq!(season.versions[0].version.episodes, [1]);
}

#[test]
fn facets_list_values_and_counts() {
    let store = catalog();
    let f = store.uploader_catalog_facets().unwrap();
    assert!(f.complete);
    assert_eq!(f.versions, 6);
    assert_eq!(f.titles, 3);
    let count = |list: &[CatalogFacetValue], value: &str| {
        list.iter()
            .find(|v| v.value == value)
            .map(|v| v.count)
            .unwrap_or(0)
    };
    assert_eq!(count(&f.resolutions, "1080p"), 4);
    assert_eq!(count(&f.resolutions, "2160p"), 2);
    assert_eq!(count(&f.sources, "WEB-DL"), 4);
    assert_eq!(count(&f.hdr, "SDR"), 6);
    assert_eq!(count(&f.audio_languages, "eng"), 5);
    assert_eq!(count(&f.audio_languages, "spa"), 2, "esp and spa are one");
    assert_eq!(count(&f.sources, "Remux"), 1);
    assert_eq!(count(&f.sources, "BluRay"), 1, "BDRip");
    assert!(f.genres.iter().any(|g| g.id == 878 && g.count == 2));
    assert_eq!((f.year_min, f.year_max), (Some(1979), Some(2014)));
}

#[test]
fn writer_changes_reach_the_filters() {
    let store = catalog();
    {
        let c = store.conn.lock().unwrap();
        c.execute_batch(
            "UPDATE nzbs SET state = 'unavailable' WHERE id = 'blade';
             UPDATE catalog_files SET quality = '2160p WEB-DL' WHERE nzb_id = 'alienweb';
             INSERT INTO nzbs(id, provenance, state, size, xml_sha256, created_at)
                 VALUES ('new', 'local_generated', 'complete', 1, 'sha', 60);
             INSERT INTO catalog_files(nzb_id, original_name, publish_name, size, provenance,
                 confidence, published_at, kind, tmdb_id, quality, match_status)
                 VALUES ('new', 'new.720p.mkv', 'x', 1, 'local_generated', 'confirmed', 60,
                         'movie', 2, '720p', 'confirmed');",
        )
        .unwrap();
    }
    // State changes are copied at once; file changes wait for a refresh.
    let page = browse(&store, CatalogBrowseRequest::default());
    assert_eq!(titles(&page), ["Cosmos", "Alien"]);
    assert_eq!(store.refresh_catalog_facets(100).unwrap(), 2);
    assert_eq!(store.refresh_catalog_facets(100).unwrap(), 0);
    let page = browse(&store, CatalogBrowseRequest::default());
    assert_eq!(titles(&page), ["Blade Runner", "Cosmos", "Alien"]);
    let uhd = browse(
        &store,
        CatalogBrowseRequest {
            resolutions: vec!["2160p".into()],
            kind: Some(LocalMediaKind::Movie),
            ..Default::default()
        },
    );
    assert_eq!(uhd.titles[0].matching_count, 2);
    {
        let c = store.conn.lock().unwrap();
        c.execute_batch("DELETE FROM catalog_files WHERE nzb_id = 'new'")
            .unwrap();
    }
    store.refresh_catalog_facets(100).unwrap();
    assert_eq!(
        titles(&browse(&store, CatalogBrowseRequest::default())),
        ["Cosmos", "Alien"]
    );
}

#[test]
fn sources_and_languages_are_read_from_real_names() {
    let src = |q: &str, name: &str| source_label(Some(q), name);
    assert_eq!(
        src("1080p (R)", "Serie 04x12 1080p (R) [spa, eng].mkv").as_deref(),
        Some("Remux")
    );
    assert_eq!(
        src("DV HDR10+ (RM)", "Film (RM) (h265).mkv").as_deref(),
        Some("Remux")
    );
    assert_eq!(
        src("1080p (3D)", "Film 1080p (3D).mkv").as_deref(),
        Some("3D")
    );
    assert_eq!(src("1080p (IMAX)", "Film 1080p (IMAX).mkv"), None);
    assert_eq!(
        src("1080p", "Film.2020.1080p.WEB-DL.mkv").as_deref(),
        Some("WEB-DL")
    );
    assert_eq!(src("720p", "Film.720p.mkv"), None);
    assert_eq!(lang_list(Some("spa AC3 2ch")).as_deref(), Some(",spa,"));
    assert_eq!(lang_list(Some("esp,tur")).as_deref(), Some(",spa,tur,"));
    assert_eq!(lang_list(Some("aac")), None);
    assert_eq!(
        lang_list(Some("eng AAC 2ch, lat")).as_deref(),
        Some(",eng,lat,")
    );
}

#[test]
fn preview_names_available_versions_only() {
    let store = catalog();
    assert_eq!(
        store
            .uploader_catalog_preview("alienuhd")
            .unwrap()
            .as_deref(),
        Some("Alien 2160p")
    );
    assert_eq!(store.uploader_catalog_preview("alienbad").unwrap(), None);
    assert_eq!(store.uploader_catalog_preview("nope").unwrap(), None);
}

#[test]
fn backfill_survives_restarts_and_rollback_script() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("coordinator.db");
    let open = || Store::open(&legacy, QueueSettings::default()).unwrap();
    let store = open();
    seed(
        &store,
        &[
            (
                "a", "movie", 1, None, None, "1080p", "eng", 1, 1, "complete", true, "w",
            ),
            (
                "b", "movie", 2, None, None, "720p", "eng", 1, 2, "complete", true, "w",
            ),
            (
                "c", "movie", 1, None, None, "2160p", "eng", 1, 3, "complete", true, "w",
            ),
        ],
    );
    // The writer triggers queued them; drop that so the backfill is tested.
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch("DELETE FROM cat.catalog_facets_dirty")
        .unwrap();
    assert_eq!(store.fill_catalog_facets_step(2).unwrap(), Some(2));
    drop(store);
    let store = open();
    assert_eq!(store.fill_catalog_facets_step(2).unwrap(), Some(1));
    assert_eq!(store.fill_catalog_facets_step(2).unwrap(), Some(0));
    assert_eq!(store.fill_catalog_facets_step(2).unwrap(), None);
    assert_eq!(browse(&store, CatalogBrowseRequest::default()).total, 2);
    drop(store);
    let rollback = include_str!("../../../../../deploy/vps/rollback-uploader-catalog.sql");
    let c = Connection::open(dir.path().join("catalog.db")).unwrap();
    c.execute_batch(rollback).unwrap();
    let tables: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'catalog_facets%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
    drop(c);
    // Opening again recreates the table and fills it from scratch.
    let store = open();
    fill(&store);
    assert_eq!(browse(&store, CatalogBrowseRequest::default()).total, 2);
}

/// Timing against a copy of the real catalogue (the nightly content export):
/// `REBORN_CATALOG_EXPORT=/path/contenido.db cargo test --release -p
/// reborn-coordinator real_catalog_timing -- --ignored --nocapture`.
#[test]
#[ignore]
fn real_catalog_timing() {
    let Ok(export) = std::env::var("REBORN_CATALOG_EXPORT") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("coordinator.db"), QueueSettings::default()).unwrap();
    {
        let c = store.conn.lock().unwrap();
        c.execute("ATTACH DATABASE ?1 AS src", [&export]).unwrap();
        c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        for (schema, table) in [
            ("cat", "nzbs"),
            ("cat", "catalog_files"),
            ("cat", "tmdb_meta"),
            ("cat", "content_meta"),
            ("cat", "content_genres"),
            ("main", "local_publications"),
        ] {
            let cols = |s: &str| -> Vec<String> {
                c.prepare(&format!("PRAGMA {s}.table_info({table})"))
                    .unwrap()
                    .query_map([], |r| r.get::<_, String>(1))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect()
            };
            let theirs = cols("src");
            let common: Vec<String> = cols(schema)
                .into_iter()
                .filter(|col| theirs.contains(col))
                .map(|col| format!("\"{col}\""))
                .collect();
            let list = common.join(", ");
            let t = std::time::Instant::now();
            c.execute_batch(&format!(
                "INSERT OR IGNORE INTO {schema}.{table} ({list}) SELECT {list} FROM src.{table}"
            ))
            .unwrap();
            eprintln!("copied {table} in {:?}", t.elapsed());
        }
        c.execute_batch(
            "DELETE FROM cat.catalog_facets_dirty; DETACH DATABASE src; PRAGMA foreign_keys = ON;",
        )
        .unwrap();
    }
    let t = std::time::Instant::now();
    let mut steps = 0;
    let mut slowest = std::time::Duration::ZERO;
    loop {
        let s = std::time::Instant::now();
        if store.fill_catalog_facets_step(500).unwrap().is_none() {
            break;
        }
        slowest = slowest.max(s.elapsed());
        steps += 1;
    }
    eprintln!(
        "backfill: {steps} steps in {:?}, slowest {slowest:?}",
        t.elapsed()
    );
    let time = |label: &str, req: CatalogBrowseRequest| {
        let t = std::time::Instant::now();
        let page = browse(&store, req);
        eprintln!(
            "{label}: {} of {} titles in {:?}",
            page.titles.len(),
            page.total,
            t.elapsed()
        );
    };
    time("default", CatalogBrowseRequest::default());
    time(
        "2160p + esp + single",
        CatalogBrowseRequest {
            resolutions: vec!["2160p".into()],
            audio_languages: vec!["esp".into()],
            versions: Some(CatalogVersionsFilter::Single),
            ..Default::default()
        },
    );
    time(
        "genre + years + title sort",
        CatalogBrowseRequest {
            genres: vec![28, 878],
            year_min: Some(1990),
            year_max: Some(2000),
            sort: CatalogSort::Title,
            ..Default::default()
        },
    );
    time(
        "search",
        CatalogBrowseRequest {
            search: Some("alien".into()),
            ..Default::default()
        },
    );
    time(
        "series, versions sort, page 20",
        CatalogBrowseRequest {
            kind: Some(LocalMediaKind::Tv),
            sort: CatalogSort::Versions,
            page: 20,
            ..Default::default()
        },
    );
    let t = std::time::Instant::now();
    let f = store.uploader_catalog_facets().unwrap();
    eprintln!(
        "facets in {:?}: {} versions, {} titles, res {:?}, src {:?}, hdr {:?}, video {:?}, audio {:?}, subs {:?}",
        t.elapsed(),
        f.versions,
        f.titles,
        f.resolutions.iter().take(8).collect::<Vec<_>>(),
        f.sources.iter().take(10).collect::<Vec<_>>(),
        f.hdr.iter().take(8).collect::<Vec<_>>(),
        f.video_codecs.iter().take(8).collect::<Vec<_>>(),
        f.audio_languages.iter().take(10).collect::<Vec<_>>(),
        f.subtitle_languages.iter().take(10).collect::<Vec<_>>(),
    );
    let c = store.read();
    for (label, sql) in [
        (
            "plan default",
            "EXPLAIN QUERY PLAN SELECT f.kind, f.title_id, MAX(f.published_at) FROM cat.catalog_facets f
             WHERE f.state IN ('complete','verified') GROUP BY f.kind, f.title_id",
        ),
        (
            "plan pick",
            "EXPLAIN QUERY PLAN SELECT f.nzb_id FROM json_each('[[\"movie\",1]]') j
             JOIN cat.catalog_facets f ON f.kind = json_extract(j.value, '$[0]')
              AND f.title_id = json_extract(j.value, '$[1]') WHERE f.state IN ('complete','verified')",
        ),
    ] {
        let plan: Vec<String> = c
            .prepare(sql)
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        eprintln!("{label}: {plan:?}");
    }
}
