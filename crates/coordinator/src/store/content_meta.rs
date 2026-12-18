//! Content metadata (release date, category, genres) imported from an
//! external catalog, and the queue's film/episode mix.
//!
//! Genres are stored as TMDB genre ids (`genres`, `content_genres`), so a
//! "Drama" catalog is one indexed lookup and data read later from TMDB's API
//! (`genre_ids`) lands in the same place. Jobs copy the release date into
//! `jobs.dispatch_date` through triggers (see the migration).

use super::{Store, StoreError};
use crate::media::Kind;
use crate::tmdb::{clean_poster_path, clean_text};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Setting: films and episodes handed out per cycle, `"1:5"` (default) or
/// `"off"` (the plain priority/age order).
pub const KEY_DISPATCH_MIX: &str = "dispatch_mix";
/// Default mix: one film, then five episodes.
pub const DEFAULT_DISPATCH_MIX: (u32, u32) = (1, 5);
/// Setting: claims handed out so far (position in the mix cycle).
pub(crate) const KEY_DISPATCH_COUNTER: &str = "dispatch_counter";
/// Largest number accepted on either side of the mix.
const MAX_MIX_SIDE: u32 = 100;

/// Parses a mix setting: `"1:5"` → `Some((1, 5))`, `"off"` → `None`.
/// Absent = the default mix.
pub fn parse_dispatch_mix(v: Option<&str>) -> Result<Option<(u32, u32)>, String> {
    let Some(v) = v.map(str::trim) else {
        return Ok(Some(DEFAULT_DISPATCH_MIX));
    };
    if v.eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    let bad = || "mix must look like 1:5 (films:episodes) or off".to_string();
    let (m, s) = v.split_once(':').ok_or_else(bad)?;
    let (m, s): (u32, u32) = (
        m.trim().parse().map_err(|_| bad())?,
        s.trim().parse().map_err(|_| bad())?,
    );
    if m + s == 0 || m > MAX_MIX_SIDE || s > MAX_MIX_SIDE {
        return Err(bad());
    }
    Ok(Some((m, s)))
}

/// TMDB genre id for a Spanish genre name as written by the catalog (TMDB's
/// es-ES names). TV has combined genres where films have two: a series'
/// "Acción" is TMDB's TV "Action & Adventure".
pub fn genre_id(kind: Kind, name: &str) -> Option<i64> {
    let n = name.trim().to_lowercase();
    let tv = kind == Kind::Series;
    Some(match n.as_str() {
        "acción" | "accion" if tv => 10759,
        "aventura" if tv => 10759,
        "ciencia ficción" | "ciencia ficcion" if tv => 10765,
        "fantasía" | "fantasia" if tv => 10765,
        "bélica" | "belica" if tv => 10768,
        "acción" | "accion" => 28,
        "aventura" => 12,
        "ciencia ficción" | "ciencia ficcion" => 878,
        "fantasía" | "fantasia" => 14,
        "bélica" | "belica" => 10752,
        // "Animacíon" (typo) and "Dibujo" (cartoons) appear in the catalog
        "animación" | "animacion" | "animacíon" | "dibujo" => 16,
        "comedia" => 35,
        "crimen" => 80,
        "documental" => 99,
        "drama" => 18,
        "familia" => 10751,
        "historia" => 36,
        "terror" => 27,
        "música" | "musica" => 10402,
        "misterio" => 9648,
        "romance" => 10749,
        "película de tv" | "pelicula de tv" => 10770,
        "suspense" => 53,
        "western" => 37,
        "peques" => 10762,
        "actualidad" => 10763,
        "reality" => 10764,
        "telenovela" => 10766,
        "programa de tv" => 10767,
        _ => return None,
    })
}

/// `YYYY-MM-DD` with a plausible month and day; anything else is no date.
fn clean_date(s: &str) -> Option<String> {
    let s = s.trim();
    let b = s.as_bytes();
    let ok = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    if !ok {
        return None;
    }
    let (m, d): (u32, u32) = (s[5..7].parse().ok()?, s[8..10].parse().ok()?);
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| s.to_string())
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct MetaImportReport {
    pub movies: u64,
    pub series: u64,
    pub without_date: u64,
    pub genre_links: u64,
    /// Genre names with no TMDB id, and how often they appeared (skipped).
    pub unknown_genres: BTreeMap<String, u64>,
    /// Queued jobs that now have a release date to be ordered by.
    pub jobs_dated: u64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct UnavailableReset {
    /// Jobs that match (and were reset, unless it was a dry run).
    pub jobs: u64,
    pub applied: bool,
}

/// One catalog row.
struct CatalogRow {
    tmdb: i64,
    date: Option<String>,
    /// `#`-separated Spanish names.
    genres: Option<String>,
    category: Option<String>,
    title: Option<String>,
    overview: Option<String>,
    poster: Option<String>,
}

/// Longest catalog title and synopsis kept (characters).
const MAX_TITLE: usize = 200;
const MAX_OVERVIEW: usize = 2_000;

fn read_catalog(src: &Connection, table: &str) -> Result<Vec<CatalogRow>, StoreError> {
    let mut st = src.prepare(&format!(
        "SELECT tmdb, fecha, genero, categoria, titulo, plot, poster FROM {table} WHERE tmdb IS NOT NULL"
    ))?;
    let rows = st.query_map([], |r| {
        Ok(CatalogRow {
            tmdb: r.get(0)?,
            date: r.get(1)?,
            genres: r.get(2)?,
            category: r.get(3)?,
            title: r.get(4)?,
            overview: r.get(5)?,
            poster: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

impl Store {
    /// Imports release dates, categories and genres from a catalog database
    /// with `pelis` and `series` tables (`tmdb`, `fecha`, `genero` with
    /// `#`-separated Spanish names, `categoria`). Opened read-only; running
    /// it again replaces each title's data (nothing is duplicated).
    pub fn import_catalog_meta(
        &self,
        catalog: &Path,
        now: i64,
    ) -> Result<MetaImportReport, StoreError> {
        let src = Connection::open_with_flags(
            catalog,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let sets = [
            (Kind::Movie, read_catalog(&src, "pelis")?),
            (Kind::Series, read_catalog(&src, "series")?),
        ];
        drop(src);
        let mut report = MetaImportReport::default();
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        {
            let mut upsert = tx.prepare(
                "INSERT INTO content_meta (kind, tmdb_id, release_date, category, title, overview,
                                           poster_path, source, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'catalog', ?8)
                 ON CONFLICT (kind, tmdb_id) DO UPDATE SET
                    release_date = COALESCE(excluded.release_date, content_meta.release_date),
                    category = COALESCE(excluded.category, content_meta.category),
                    title = COALESCE(excluded.title, content_meta.title),
                    overview = COALESCE(excluded.overview, content_meta.overview),
                    poster_path = COALESCE(excluded.poster_path, content_meta.poster_path),
                    source = excluded.source, updated_at = excluded.updated_at",
            )?;
            let mut clear =
                tx.prepare("DELETE FROM content_genres WHERE kind = ?1 AND tmdb_id = ?2")?;
            let mut link = tx.prepare(
                "INSERT OR IGNORE INTO content_genres (kind, tmdb_id, genre_id) VALUES (?1, ?2, ?3)",
            )?;
            for (kind, rows) in &sets {
                for row in rows {
                    let tmdb = row.tmdb;
                    let date = row.date.as_deref().and_then(clean_date);
                    if date.is_none() {
                        report.without_date += 1;
                    }
                    let category = row.category.as_deref().and_then(|c| clean_text(c, 50));
                    let title = row.title.as_deref().and_then(|t| clean_text(t, MAX_TITLE));
                    let overview = row
                        .overview
                        .as_deref()
                        .and_then(|t| clean_text(t, MAX_OVERVIEW));
                    // only TMDB image paths: the panel turns them into URLs
                    let poster = row
                        .poster
                        .as_deref()
                        .and_then(|p| clean_poster_path(p.trim()));
                    upsert.execute(params![
                        kind.as_str(),
                        tmdb,
                        date,
                        category,
                        title,
                        overview,
                        poster,
                        now
                    ])?;
                    clear.execute(params![kind.as_str(), tmdb])?;
                    for name in row.genres.as_deref().unwrap_or("").split('#') {
                        let name = name.trim();
                        if name.is_empty() {
                            continue;
                        }
                        match genre_id(*kind, name) {
                            Some(id) => {
                                report.genre_links +=
                                    link.execute(params![kind.as_str(), tmdb, id])? as u64;
                            }
                            None => {
                                *report.unknown_genres.entry(name.to_string()).or_default() += 1
                            }
                        }
                    }
                    match kind {
                        Kind::Movie => report.movies += 1,
                        Kind::Series => report.series += 1,
                    }
                }
            }
        }
        report.jobs_dated = tx.query_row::<i64, _, _>(
            "SELECT COUNT(*) FROM jobs WHERE state IN ('pending','retrying')
               AND kind IS NOT NULL AND dispatch_date != '9999-12-31'",
            [],
            |r| r.get(0),
        )? as u64;
        Self::event(
            &tx,
            now,
            None,
            None,
            "catalog_meta_imported",
            Some(&format!(
                "{} films, {} series",
                report.movies, report.series
            )),
        );
        tx.commit()?;
        Ok(report)
    }

    /// TMDB genre ids of a title (sorted).
    pub fn content_genres(&self, kind: Kind, tmdb_id: i64) -> Result<Vec<i64>, StoreError> {
        let c = self.read();
        let mut st = c.prepare(
            "SELECT genre_id FROM content_genres WHERE kind = ?1 AND tmdb_id = ?2 ORDER BY genre_id",
        )?;
        let ids = st.query_map(params![kind.as_str(), tmdb_id], |r| r.get(0))?;
        Ok(ids.collect::<Result<_, _>>()?)
    }

    /// Stored release date of a title, if any.
    pub fn content_release_date(
        &self,
        kind: Kind,
        tmdb_id: i64,
    ) -> Result<Option<String>, StoreError> {
        let c = self.read();
        Ok(c.query_row(
            "SELECT release_date FROM content_meta WHERE kind = ?1 AND tmdb_id = ?2",
            params![kind.as_str(), tmdb_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
    }

    /// Jobs of `kind` given up or waiting because their link was reported
    /// down (`failed`/`retrying` with that error or with down reports).
    /// The error still identifies a confirmed link after its reports are pruned.
    /// With `apply` they go back to the queue as new: no attempts, error,
    /// delay or down reports. Other failures are left alone.
    pub fn reset_unavailable(
        &self,
        kind: Kind,
        apply: bool,
        now: i64,
    ) -> Result<UnavailableReset, StoreError> {
        const MATCH: &str = "kind = ?1 AND state IN ('failed','retrying')
            AND (last_error LIKE '%link unavailable%'
                 OR EXISTS (SELECT 1 FROM job_unavailable_reports r WHERE r.job_id = jobs.id))";
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let jobs = tx.query_row::<i64, _, _>(
            &format!("SELECT COUNT(*) FROM jobs WHERE {MATCH}"),
            [kind.as_str()],
            |r| r.get(0),
        )? as u64;
        if !apply {
            return Ok(UnavailableReset {
                jobs,
                applied: false,
            });
        }
        // Pick the jobs first: clearing their down reports would unmatch them.
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS reset_ids (id TEXT PRIMARY KEY); DELETE FROM reset_ids;",
        )?;
        tx.execute(
            &format!("INSERT INTO reset_ids (id) SELECT id FROM jobs WHERE {MATCH}"),
            [kind.as_str()],
        )?;
        tx.execute(
            "DELETE FROM job_unavailable_reports WHERE job_id IN (SELECT id FROM reset_ids)",
            [],
        )?;
        tx.execute(
            "UPDATE jobs SET state = 'pending', attempts = 0, last_error = NULL,
                not_before = 0, worker_id = NULL, updated_at = ?1
             WHERE id IN (SELECT id FROM reset_ids)",
            [now],
        )?;
        tx.execute("DELETE FROM reset_ids", [])?;
        Self::event(
            &tx,
            now,
            None,
            None,
            "unavailable_reset",
            Some(&format!("{} {} jobs", jobs, kind.as_str())),
        );
        tx.commit()?;
        Ok(UnavailableReset {
            jobs,
            applied: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genres_map_to_tmdb_ids() {
        assert_eq!(genre_id(Kind::Movie, "Acción"), Some(28));
        assert_eq!(genre_id(Kind::Series, "Acción"), Some(10759));
        assert_eq!(genre_id(Kind::Series, "Ciencia ficción"), Some(10765));
        assert_eq!(genre_id(Kind::Movie, "Ciencia ficción"), Some(878));
        assert_eq!(genre_id(Kind::Movie, "Suspense"), Some(53));
        assert_eq!(genre_id(Kind::Movie, "Animacíon"), Some(16));
        assert_eq!(genre_id(Kind::Series, "Dibujo"), Some(16));
        assert_eq!(genre_id(Kind::Series, " Peques "), Some(10762));
        assert_eq!(genre_id(Kind::Movie, "Película de TV"), Some(10770));
        assert_eq!(genre_id(Kind::Movie, "Cocina"), None);
    }

    #[test]
    fn dates_and_mix_are_validated() {
        assert_eq!(clean_date("1979-05-25").as_deref(), Some("1979-05-25"));
        assert_eq!(clean_date("1979"), None);
        assert_eq!(clean_date("1979-13-01"), None);
        assert_eq!(clean_date("1979/05/25"), None);
        assert_eq!(parse_dispatch_mix(None), Ok(Some((1, 5))));
        assert_eq!(parse_dispatch_mix(Some("2:3")), Ok(Some((2, 3))));
        assert_eq!(parse_dispatch_mix(Some("off")), Ok(None));
        assert!(parse_dispatch_mix(Some("0:0")).is_err());
        assert!(parse_dispatch_mix(Some("1-5")).is_err());
    }
}
