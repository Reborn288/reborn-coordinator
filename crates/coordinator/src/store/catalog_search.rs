//! Trigram candidates for catalog LIKE queries. The source columns and LIKE
//! predicates remain the authority for which rows match.

use super::{Store, StoreError};
use rusqlite::{Connection, params};

pub(super) const SCHEMA: &str = "
CREATE VIRTUAL TABLE cat.catalog_file_search USING fts5(
    original_name, publish_name, normalized_name, original_path_json,
    tokenize='trigram remove_diacritics 1', content='', contentless_delete=1, detail=none
);
CREATE TABLE cat.catalog_file_search_progress (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_id INTEGER,
    ready INTEGER NOT NULL
);
INSERT INTO cat.catalog_file_search_progress VALUES (1, NULL, 0);
";

pub(super) const TRIGGERS: &str = "
CREATE TEMP TRIGGER IF NOT EXISTS catalog_file_search_insert
AFTER INSERT ON cat.catalog_files BEGIN
    INSERT INTO catalog_file_search(rowid, original_name, publish_name, normalized_name, original_path_json)
    VALUES (new.id, new.original_name, new.publish_name, new.normalized_name,
            CASE WHEN new.tmdb_id IS NULL AND new.tvdb_id IS NOT NULL THEN new.original_path_json END);
END;
CREATE TEMP TRIGGER IF NOT EXISTS catalog_file_search_update
AFTER UPDATE OF id, original_name, publish_name, normalized_name, tmdb_id, tvdb_id, original_path_json
ON cat.catalog_files
WHEN old.id IS NOT new.id OR old.original_name IS NOT new.original_name
  OR old.publish_name IS NOT new.publish_name OR old.normalized_name IS NOT new.normalized_name
  OR (CASE WHEN old.tmdb_id IS NULL AND old.tvdb_id IS NOT NULL THEN old.original_path_json END)
     IS NOT
     (CASE WHEN new.tmdb_id IS NULL AND new.tvdb_id IS NOT NULL THEN new.original_path_json END)
BEGIN
    DELETE FROM catalog_file_search WHERE rowid = old.id;
    INSERT INTO catalog_file_search(rowid, original_name, publish_name, normalized_name, original_path_json)
    VALUES (new.id, new.original_name, new.publish_name, new.normalized_name,
            CASE WHEN new.tmdb_id IS NULL AND new.tvdb_id IS NOT NULL THEN new.original_path_json END);
END;
CREATE TEMP TRIGGER IF NOT EXISTS catalog_file_search_delete
AFTER DELETE ON cat.catalog_files BEGIN
    DELETE FROM catalog_file_search WHERE rowid = old.id;
END;
";

/// Each chosen trigram is a literal substring in both the admin LIKE pattern
/// (which accepts wildcards) and the escaped Newznab pattern. SQLite LIKE
/// only folds ASCII case by default, so FTS's broader Unicode and accent
/// folding can admit extra rows but cannot discard a match for these anchors.
/// Other characters break a run, including LIKE wildcards and FTS operators.
fn match_expression(search: &str) -> Option<String> {
    if search.contains('\0') {
        return None;
    }
    let mut trigrams = Vec::new();
    for word in search.split(|c: char| !c.is_ascii_alphanumeric()) {
        for bytes in word.as_bytes().windows(3) {
            let trigram = std::str::from_utf8(bytes)
                .expect("ASCII alphanumeric run")
                .to_ascii_lowercase();
            if !trigrams.contains(&trigram) {
                trigrams.push(trigram);
            }
            if trigrams.len() == 24 {
                break;
            }
        }
        if trigrams.len() == 24 {
            break;
        }
    }
    (!trigrams.is_empty()).then(|| format!("\"{}\"", trigrams.join("\" AND \"")))
}

/// A bound MATCH expression, or None when the query must use LIKE alone.
pub(super) fn candidates(
    conn: &Connection,
    search: Option<&str>,
) -> Result<Option<String>, StoreError> {
    let Some(expression) = search.and_then(match_expression) else {
        return Ok(None);
    };
    let ready: bool = conn.query_row(
        "SELECT ready FROM cat.catalog_file_search_progress WHERE id = 1",
        [],
        |r| r.get(0),
    )?;
    Ok(ready.then_some(expression))
}

impl Store {
    /// Indexes the next batch from the catalog. Index and checkpoint commit
    /// together in cat, so a failed batch can be replayed after a restart.
    pub fn fill_catalog_search_step(&self, n: i64) -> Result<Option<usize>, StoreError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let (after, ready): (Option<i64>, bool) = tx.query_row(
            "SELECT last_id, ready FROM cat.catalog_file_search_progress WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if ready {
            return Ok(None);
        }
        let start = after.map_or(Some(i64::MIN), |id| id.checked_add(1));
        let (end, count): (Option<i64>, i64) = tx.query_row(
            "SELECT MAX(id), COUNT(*) FROM (
                SELECT id FROM cat.catalog_files WHERE id >= ?1 ORDER BY id LIMIT ?2
             )",
            params![start, n.max(1)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if let Some(end) = end {
            // Writer triggers may already have indexed some of these rows.
            tx.execute(
                "INSERT OR REPLACE INTO cat.catalog_file_search
                     (rowid, original_name, publish_name, normalized_name, original_path_json)
                 SELECT id, original_name, publish_name, normalized_name,
                        CASE WHEN tmdb_id IS NULL AND tvdb_id IS NOT NULL THEN original_path_json END
                 FROM cat.catalog_files WHERE id >= ?1 AND id <= ?2 ORDER BY id",
                params![start, end],
            )?;
            tx.execute(
                "UPDATE cat.catalog_file_search_progress SET last_id = ?1 WHERE id = 1",
                [end],
            )?;
        } else {
            tx.execute(
                "UPDATE cat.catalog_file_search_progress SET ready = 1 WHERE id = 1",
                [],
            )?;
        }
        tx.commit()?;
        Ok(Some(count as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::QueueSettings;

    fn seed(conn: &Connection, id: i64, original: &str, normalized: Option<&str>) {
        conn.execute(
            "INSERT OR IGNORE INTO nzbs (id, provenance, state, size, xml_sha256, created_at)
             VALUES ('test', 'manual_import', 'complete', 1, 'hash', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO catalog_files (id, nzb_id, original_name, publish_name, normalized_name,
                 size, sha256, provenance, confidence, kind, published_at)
             VALUES (?1, 'test', ?2, 'published-only.mkv', ?3, 1, 'exact-sha',
                     'manual_import', 'confirmed', 'movie', ?1)",
            params![id, original, normalized],
        )
        .unwrap();
    }

    fn fill(store: &Store) {
        while let Some(n) = store.fill_catalog_search_step(2).unwrap() {
            if n == 0 {
                break;
            }
        }
    }

    #[test]
    fn fts_candidates_cover_like_and_preserve_catalog_results() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let queries = [
            "matrix",
            "mAtRiX",
            "trix",
            "á",
            "a",
            "ñ",
            "n",
            "áé",
            "ña",
            "españ",
            "ESPAÑOL",
            "panol",
            "Café",
            "Cafe",
            "The Office",
            "THE OFFICE",
            "The%Office",
            "mat%ríx",
            "m_trix",
            "mat_ix",
            "%%",
            "_",
            "x.",
            "ix",
            "  ",
            "The.Office-",
            ".1080p",
            "-grp",
            "A+B",
            "A+B Plus",
            "++ plu",
            "\"quote\"",
            "AND",
            "file%_name",
            "a\\_file",
            "日本語",
            "e\u{301}cla",
            "exact-sha",
            "published-only",
            "else\0matrix",
            "",
        ];
        let names = [
            ("The.Matrix-1080p.mkv", Some("The Matrix")),
            ("matrÍx-x.mkv", Some("Español Café")),
            ("MaTRiX+cut.mkv", Some("The Office")),
            ("The.Office-Part-1-GRP.mkv", Some("The OffÍce")),
            ("A+B Plus--\"quote\" AND [x]", Some("El café  señorial")),
            ("España-Cafe.mkv", Some("e\u{301}clair")),
            ("prefix-日本語-suffix", None),
            ("file%_name.a\\_file", Some("spanish espanol")),
            ("else\0matrix.mkv", Some("lost after null")),
        ];
        {
            let c = store.conn.lock().unwrap();
            for (i, (name, normalized)) in names.into_iter().enumerate() {
                seed(&c, i as i64 - 2, name, normalized);
            }
            assert!(candidates(&c, Some("matrix")).unwrap().is_none());
        }
        let catalog_ids = |q| {
            store
                .catalog_in(
                    Some(q),
                    Some("confirmed"),
                    Some(crate::media::Kind::Movie),
                    4,
                )
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        let before: Vec<_> = queries.iter().map(|q| catalog_ids(q)).collect();
        fill(&store);
        for (q, expected) in queries.into_iter().zip(before) {
            let baseline = catalog_ids(q);
            assert_eq!(baseline, expected, "{q:?}");
            let c = store.conn.lock().unwrap();
            if let Some(grams) = candidates(&c, Some(q)).unwrap() {
                let missing: i64 = c.query_row(
                    "SELECT COUNT(*) FROM cat.catalog_files
                     WHERE (original_name LIKE '%' || ?1 || '%' OR normalized_name LIKE '%' || ?1 || '%')
                       AND id NOT IN (SELECT rowid FROM cat.catalog_file_search
                                      WHERE catalog_file_search MATCH ?2)",
                    params![q, grams],
                    |r| r.get(0),
                ).unwrap();
                assert_eq!(missing, 0, "FTS omitted LIKE matches for {q:?} ({grams})");
            }
        }
        let c = store.conn.lock().unwrap();
        for q in ["á", "ñ", "a", "ix", "%", "_", "日本語", "m_trix\0matrix"] {
            assert_eq!(candidates(&c, Some(q)).unwrap(), None, "{q:?}");
        }
        assert!(candidates(&c, Some("The.Office")).unwrap().is_some());
    }

    #[test]
    fn backfill_resumes_and_rollback_preserves_source_data() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("coordinator.db");
        let catalog = dir.path().join("catalog.db");
        // Newest first, as on the VPS: the uploaders' filters, then the search index.
        let rollback = [
            include_str!("../../../../deploy/vps/rollback-uploader-catalog.sql"),
            include_str!("../../../../deploy/vps/rollback-catalog-search.sql"),
        ]
        .concat();
        let open = || Store::open(&legacy, QueueSettings::default()).unwrap();
        drop(open());
        {
            // Seed rows in a v2 catalog, without a writer or its FTS triggers.
            let c = Connection::open(&catalog).unwrap();
            c.execute_batch(&rollback).unwrap();
            seed(&c, 1, "archive.matrix", None);
            seed(&c, 2, "second.matrix", None);
            seed(&c, 3, "delete.matrix", None);
        }
        let store = open();
        assert_eq!(store.fill_catalog_search_step(1).unwrap(), Some(1));
        {
            let c = store.conn.lock().unwrap();
            c.execute_batch(
                "UPDATE catalog_files SET normalized_name = 'active office' WHERE id = 2;
                 DELETE FROM catalog_files WHERE id = 3;",
            )
            .unwrap();
            seed(&c, 4, "new.office", None);
        }
        drop(store);
        let store = open();
        assert_eq!(store.fill_catalog_search_step(1).unwrap(), Some(1));
        {
            let c = store.conn.lock().unwrap();
            let last: i64 = c
                .query_row(
                    "SELECT last_id FROM cat.catalog_file_search_progress",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(last, 2);
            assert!(candidates(&c, Some("office")).unwrap().is_none());
        }
        fill(&store);
        assert_eq!(store.fill_catalog_search_step(1).unwrap(), None);
        let ids = |q| {
            let c = store.read();
            let grams = candidates(&c, Some(q)).unwrap().unwrap();
            c.prepare("SELECT rowid FROM cat.catalog_file_search WHERE catalog_file_search MATCH ?1 ORDER BY rowid")
                .unwrap().query_map([grams], |r| r.get::<_, i64>(0))
                .unwrap().collect::<Result<Vec<_>, _>>().unwrap()
        };
        assert_eq!(ids("matrix"), [1, 2]);
        assert_eq!(ids("office"), [2, 4]);
        {
            let c = store.conn.lock().unwrap();
            c.execute_batch(
                "UPDATE catalog_files SET original_name = 'renamed', normalized_name = NULL WHERE id = 2;
                 DELETE FROM catalog_files WHERE id = 4;",
            ).unwrap();
        }
        assert_eq!(ids("matrix"), [1]);
        assert!(ids("office").is_empty());
        drop(store);
        {
            let c = Connection::open(&catalog).unwrap();
            assert_eq!(
                c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                    .unwrap(),
                4
            );
            c.execute_batch(&rollback).unwrap();
            assert_eq!(
                c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                    .unwrap(),
                2
            );
            let tables: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE name GLOB 'catalog_file_search*'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tables, 0);
            let name: String = c
                .query_row(
                    "SELECT original_name FROM catalog_files WHERE id = 2",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(name, "renamed");
        }
        let store = open();
        fill(&store);
        assert_eq!(store.catalog(Some("renamed"), None, 100).unwrap().len(), 1);
    }

    #[test]
    fn newznab_search_preserves_metadata_precedence_and_literal_paths() {
        use crate::store::PublicQuery;

        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        {
            let c = store.conn.lock().unwrap();
            for (id, name, tmdb, tvdb) in [
                (1, "path", None, Some(11)),
                (2, "path", None, Some(22)),
                (3, "filename matrix", Some(3), None),
                (4, "unrelated name", Some(4), None),
            ] {
                seed(&c, id, name, None);
                c.execute(
                    "INSERT INTO nzbs (id, provenance, state, size, xml_sha256, created_at)
                     VALUES (?1, 'manual_import', 'complete', 1, 'hash', 1)",
                    [id.to_string()],
                )
                .unwrap();
                c.execute(
                    "UPDATE catalog_files SET nzb_id = ?1, tmdb_id = ?2, tvdb_id = ?3,
                         original_path_json = ?4 WHERE id = ?5",
                    params![id.to_string(), tmdb, tvdb, r#"["Folder%_Matrix-name"]"#, id],
                )
                .unwrap();
            }
            c.execute_batch(
                "INSERT INTO content_meta(kind, tmdb_id, title, source, updated_at) VALUES
                     ('movie', 3, 'Matrix overridden', 'test', 1),
                     ('movie', 4, 'Matrix fallback', 'test', 1);
                 INSERT INTO tmdb_meta(kind, tmdb_id, title, status, fetched_at)
                     VALUES ('movie', 3, 'Different title', 'ok', 1);",
            )
            .unwrap();
        }
        let queries = [
            "matrix",
            "Folder%_Matrix",
            "FolderXXMatrix",
            "ix",
            "filename matrix",
        ];
        let pages = |title: &str| {
            (0..4)
                .map(|offset| {
                    store
                        .public_search(
                            &PublicQuery {
                                title: Some(title.into()),
                                limit: 1,
                                offset,
                                ..Default::default()
                            },
                            1,
                        )
                        .unwrap()
                })
                .collect::<Vec<_>>()
        };
        let baseline = queries.map(pages);
        assert_eq!(baseline[0][0].1, 3);
        assert_eq!(baseline[1][0].1, 2);
        assert_eq!(baseline[2][0].1, 0);
        assert_eq!(baseline[4][0].1, 0);
        fill(&store);
        for (query, expected) in queries.into_iter().zip(baseline) {
            assert_eq!(pages(query), expected, "{query:?}");
        }
    }
}
