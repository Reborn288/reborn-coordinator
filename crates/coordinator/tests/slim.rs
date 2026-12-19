//! `catalog.db` slims down in the background: its audit trail moves to
//! `history.db` and technical sheets are rewritten in compact form, without
//! losing or changing what the panel and the API read.

use reborn_coordinator::store::split;
use reborn_coordinator::store::*;
use reborn_protocol::{AudioStreamInfo, FileMediaInfo, SubtitleStreamInfo};
use rusqlite::Connection;
use rusqlite_migration::{M, Migrations};
use std::time::Duration;

fn settings() -> QueueSettings {
    QueueSettings {
        lease_secs: 100,
        heartbeat_secs: 30,
        max_attempts: 3,
    }
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn sheet() -> FileMediaInfo {
    FileMediaInfo {
        width: 1920,
        height: 1080,
        video_codec: "h264".into(),
        hdr_format: String::new(),
        audio: vec![AudioStreamInfo {
            codec: "EAC3".into(),
            channels: 6,
            language: "spa".into(),
        }],
        subtitles: vec![SubtitleStreamInfo {
            language: "eng".into(),
            forced: false,
        }],
        duration_secs: Some(1374),
        container_title: String::new(),
        container_ext: "mkv".into(),
    }
}

/// A single-file database as 0.1.53 left it: three catalog files (the
/// first with a technical sheet written in full) and five audit events.
fn legacy_db(path: &std::path::Path, t: i64) -> String {
    let mut c = Connection::open(path).unwrap();
    c.pragma_update(None, "journal_mode", "WAL").unwrap();
    Migrations::new(MIGRATIONS.iter().map(|m| M::up(m)).collect())
        .to_latest(&mut c)
        .unwrap();
    let full = serde_json::to_string(&sheet()).unwrap();
    c.execute_batch(&format!(
        "INSERT INTO nzbs (id, provenance, state, size, xml_sha256, created_at)
           VALUES ('n1', 'local_generated', 'complete', 1, 'x', {t}),
                  ('n2', 'local_generated', 'complete', 1, 'y', {t});
         INSERT INTO catalog_files (id, nzb_id, original_name, publish_name, size, provenance,
             confidence, published_at, kind, tmdb_id)
           VALUES (11, 'n1', 'a.mkv', 'a', 1, 'local_generated', 'confirmed', {t}, 'movie', 8),
                  (12, 'n1', 'b.mkv', 'b', 1, 'local_generated', 'confirmed', {t}, 'movie', 8),
                  (13, 'n2', 'c.mkv', 'c', 1, 'local_generated', 'confirmed', {t}, 'movie', 9);
         INSERT INTO catalog_events (id, catalog_file_id, nzb_id, event_type, original_name, created_at)
           VALUES (1, 11, 'n1', 'published', 'a.mkv', {t}),
                  (2, 12, 'n1', 'published', 'b.mkv', {t}),
                  (3, 13, 'n2', 'published', 'c.mkv', {t}),
                  (4, 11, 'n1', 'identified', 'a.mkv', {t}),
                  (5, 12, 'n1', 'identified', 'b.mkv', {t});"
    ))
    .unwrap();
    c.execute(
        "UPDATE catalog_files SET media_info_json = ?1 WHERE id = 11",
        [&full],
    )
    .unwrap();
    full
}

fn event_ids(s: &Store, file: Option<i64>) -> Vec<i64> {
    s.catalog_events(file, 500)
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect()
}

#[test]
fn the_audit_trail_moves_to_history_without_losing_or_reusing_ids() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("coordinator.db");
    let t = reborn_coordinator::api::now();
    legacy_db(&legacy, t);
    let s = Store::open(&legacy, settings()).unwrap();
    let side = split::connect(&legacy).unwrap();

    // Starting the move only renamed the old table and made the new one.
    assert_eq!(
        count(&side, "SELECT COUNT(*) FROM cat.catalog_events_old"),
        5
    );
    assert_eq!(count(&side, "SELECT COUNT(*) FROM hist.catalog_events"), 0);
    // The following catalog upgrades add search and the uploaders' filters
    // without changing the audit trail.
    assert_eq!(count(&side, "PRAGMA cat.user_version"), 5);
    assert_eq!(count(&side, "PRAGMA hist.user_version"), 2);
    assert_eq!(event_ids(&s, None), vec![5, 4, 3, 2, 1]);

    // New events go to history.db, after the old ids.
    side.execute(
        "INSERT INTO catalog_events (catalog_file_id, nzb_id, event_type, created_at)
         VALUES (11, 'n1', 'renamed', ?1)",
        [t],
    )
    .unwrap();
    assert_eq!(count(&side, "SELECT MAX(id) FROM hist.catalog_events"), 6);
    assert_eq!(event_ids(&s, None), vec![6, 5, 4, 3, 2, 1]);
    let before = s.catalog_events(None, 500).unwrap();

    // The move, two rows at a time; the old table goes once it is empty.
    let mut steps = vec![];
    while let Some(n) = s.move_catalog_events_step(2).unwrap() {
        steps.push(n);
        // reads stay whole half way through
        assert_eq!(event_ids(&s, None), vec![6, 5, 4, 3, 2, 1]);
        assert_eq!(event_ids(&s, Some(11)), vec![6, 4, 1]);
    }
    assert_eq!(steps, vec![2, 2, 1, 0]);
    assert_eq!(
        count(
            &side,
            "SELECT COUNT(*) FROM cat.sqlite_master WHERE name LIKE 'catalog_events%'"
        ),
        0,
        "nothing of the audit trail is left in catalog.db"
    );
    assert_eq!(count(&side, "SELECT COUNT(*) FROM hist.catalog_events"), 6);
    let after = s.catalog_events(None, 500).unwrap();
    assert_eq!(
        format!("{after:?}"),
        format!("{before:?}"),
        "the panel reads the same events"
    );

    // Deleting a catalog entry still detaches its events, across files.
    s.delete_catalog(12, t).unwrap();
    assert_eq!(
        count(
            &side,
            "SELECT COUNT(*) FROM hist.catalog_events WHERE catalog_file_id = 12"
        ),
        0
    );
    assert_eq!(
        count(
            &side,
            "SELECT COUNT(*) FROM hist.catalog_events WHERE catalog_file_id IS NULL"
        ),
        2
    );

    // A restart does not start it over.
    drop(s);
    let s = Store::open(&legacy, settings()).unwrap();
    assert_eq!(s.move_catalog_events_step(2).unwrap(), None);
    assert_eq!(event_ids(&s, None), vec![6, 5, 4, 3, 2, 1]);
}

#[test]
fn technical_sheets_are_compacted_and_read_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("coordinator.db");
    let t = reborn_coordinator::api::now();
    let full = legacy_db(&legacy, t);
    let s = Store::open(&legacy, settings()).unwrap();
    let side = split::connect(&legacy).unwrap();
    let read = |s: &Store| {
        s.catalog(None, None, 50)
            .unwrap()
            .into_iter()
            .find(|r| r.id == 11)
            .unwrap()
            .media_info
    };
    assert_eq!(read(&s), Some(sheet()));

    let mut seen = 0;
    while let Some(n) = s.compact_media_info_step(2).unwrap() {
        seen += n;
    }
    assert_eq!(seen, 3);
    let stored: String = side
        .query_row(
            "SELECT media_info_json FROM catalog_files WHERE id = 11",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(stored.len() < full.len(), "{stored}");
    assert!(!stored.contains("hdr_format"));
    assert_eq!(read(&s), Some(sheet()), "the API reads the same sheet");
    // done for good: the next start does not look again
    drop(s);
    let s = Store::open(&legacy, settings()).unwrap();
    assert_eq!(s.compact_media_info_step(2).unwrap(), None);
}

#[tokio::test]
async fn a_new_store_has_nothing_to_move() {
    let s = Store::open_in_memory(settings()).unwrap();
    assert_eq!(
        reborn_coordinator::slim_catalog(&s, 100, Duration::ZERO).await,
        (0, 0)
    );
    assert_eq!(s.move_catalog_events_step(100).unwrap(), None);
    assert_eq!(s.compact_media_info_step(100).unwrap(), None);
}

#[tokio::test]
async fn slimming_runs_both_jobs_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("coordinator.db");
    legacy_db(&legacy, reborn_coordinator::api::now());
    let s = Store::open(&legacy, settings()).unwrap();
    assert_eq!(
        reborn_coordinator::slim_catalog(&s, 2, Duration::ZERO).await,
        (5, 3)
    );
    assert_eq!(
        reborn_coordinator::slim_catalog(&s, 2, Duration::ZERO).await,
        (0, 0)
    );
}
