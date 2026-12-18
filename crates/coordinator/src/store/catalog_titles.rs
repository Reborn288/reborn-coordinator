//! Admin catalog paged by title (`GET /api/v1/admin/catalog/titles`).
//!
//! The panel shows one card per film or series. Paging files would split a
//! series across pages and cap the catalog at the newest files, so the page is
//! a slice of titles (newest publication first) and carries every file of
//! those titles. Search and filters apply to files: a title is listed when at
//! least one of its files matches, and only the matching files come back.

use super::{CATALOG_COLUMNS, CatalogRow, Store, StoreError, catalog_row, catalog_search};
use crate::media::Kind;
use rusqlite::ToSql;

/// Largest page, in titles.
pub const MAX_TITLES_PER_PAGE: i64 = 200;

/// Which catalog files the admin is looking for.
#[derive(Debug, Default, Clone)]
pub struct CatalogFilter {
    /// Substring of the file, normalized or TMDB title/episode name; or an
    /// exact SHA-256 or TMDB id.
    pub search: Option<String>,
    pub confidence: Option<String>,
    pub kind: Option<Kind>,
    /// Replica verification status (`unchecked` when never checked).
    pub replica: Option<String>,
}

/// The files that pass a [`CatalogFilter`], with their title key (`kind:tmdb`
/// for identified media, `file:id` otherwise, as the panel groups them).
const FILES: &str = "SELECT cf.*,
        CASE WHEN cf.kind IS NOT NULL AND cf.tmdb_id IS NOT NULL AND cf.tmdb_id <> 0
             THEN cf.kind || ':' || cf.tmdb_id ELSE 'file:' || cf.id END AS title_key
     FROM catalog_files cf";

const VERIFY: &str = "(:search IS NULL
            OR cf.original_name LIKE '%' || :search || '%'
            OR cf.normalized_name LIKE '%' || :search || '%'
            OR cf.sha256 = :search
            OR CAST(cf.tmdb_id AS TEXT) = :search
            OR EXISTS (SELECT 1 FROM tmdb_meta m
                       WHERE m.kind = cf.kind AND m.tmdb_id = cf.tmdb_id
                         AND m.title LIKE '%' || :search || '%')
            OR EXISTS (SELECT 1 FROM tmdb_episode e
                       WHERE e.tmdb_id = cf.tmdb_id AND e.season = cf.season
                         AND e.episode = cf.episode AND e.name LIKE '%' || :search || '%'))
       AND (:confidence IS NULL OR cf.confidence = :confidence)
       AND (:kind IS NULL OR cf.kind = :kind)
       AND (:replica IS NULL OR COALESCE(
            (SELECT rc.status FROM replica_checks rc WHERE rc.nzb_id = cf.nzb_id),
            'unchecked') = :replica)";

// TMDB title/episode matches are independent of the file names. Drive the
// joins from those smaller tables. catalog_kind also supports an episode
// search by kind, so try all distinct kinds (including NULL, via IS).
// Scan only the covering index for the exact text form of a TMDB id.
const CANDIDATES: &str = "AND cf.id IN (
    SELECT rowid FROM cat.catalog_file_search WHERE catalog_file_search MATCH :trigrams
    UNION SELECT id FROM catalog_files WHERE sha256 = :search
    UNION SELECT id FROM catalog_files INDEXED BY catalog_kind WHERE CAST(tmdb_id AS TEXT) = :search
    UNION SELECT f.id FROM tmdb_meta m
      CROSS JOIN catalog_files f ON f.kind = m.kind AND f.tmdb_id = m.tmdb_id
      WHERE m.title LIKE '%' || :search || '%'
    UNION SELECT f.id FROM tmdb_episode e
      CROSS JOIN (SELECT DISTINCT kind FROM catalog_files) k
      CROSS JOIN catalog_files f
        ON f.kind IS k.kind AND f.tmdb_id = e.tmdb_id AND f.season = e.season AND f.episode = e.episode
      WHERE e.name LIKE '%' || :search || '%'
)";

impl Store {
    /// One page of titles (newest publication first) with all their matching
    /// files, newest first, and the number of matching titles.
    pub fn catalog_titles(
        &self,
        filter: &CatalogFilter,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<CatalogRow>, i64), StoreError> {
        let search = filter
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let c = self.read();
        let trigrams = catalog_search::candidates(&c, search)?;
        let kind = filter.kind.map(Kind::as_str);
        let mut args: Vec<(&str, &dyn ToSql)> = vec![
            (":search", &search),
            (":confidence", &filter.confidence),
            (":kind", &kind),
            (":replica", &filter.replica),
        ];
        let candidates = if let Some(trigrams) = &trigrams {
            args.push((":trigrams", trigrams));
            CANDIDATES
        } else {
            ""
        };
        let filtered = format!("{FILES} WHERE {VERIFY} {candidates}");
        let total: i64 = c.query_row(
            &format!("SELECT COUNT(DISTINCT title_key) FROM ({filtered})"),
            args.as_slice(),
            |r| r.get(0),
        )?;
        let mut st = c.prepare(&format!(
            "WITH f AS ({filtered}),
                  page AS (SELECT title_key FROM f GROUP BY title_key
                           ORDER BY MAX(published_at) DESC, title_key
                           LIMIT :limit OFFSET :offset)
             SELECT {CATALOG_COLUMNS} FROM f cf
             WHERE title_key IN (SELECT title_key FROM page)
             ORDER BY published_at DESC, id DESC"
        ))?;
        let limit = limit.clamp(1, MAX_TITLES_PER_PAGE);
        let offset = offset.max(0);
        args.extend([(":limit", &limit as &dyn ToSql), (":offset", &offset)]);
        let rows = st
            .query_map(args.as_slice(), catalog_row)?
            .collect::<Result<_, _>>()?;
        Ok((rows, total))
    }
}
