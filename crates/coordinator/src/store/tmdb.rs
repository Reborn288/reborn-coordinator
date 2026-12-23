//! TMDB cache (see [`crate::tmdb`]) and the read-only queries the admin
//! panel uses to show titles, covers and who is uploading what.

use super::{Store, StoreError};
use crate::media::Kind;
use crate::tmdb::{Fetched, TmdbView, Wanted, poster_url};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use std::collections::HashMap;

/// Back-off after a failed lookup: 10 min, doubling, at most a day.
fn retry_after_failure(attempts: i64) -> i64 {
    (600i64 << attempts.clamp(0, 8)).min(86_400)
}
/// Ids TMDB does not know are asked again after a week (they may be new).
const NOT_FOUND_RETRY: i64 = 7 * 86_400;

/// Key of a row's media for [`Store::tmdb_views`].
pub type MediaKey = (Kind, i64, Option<i64>, Option<i64>);

/// A worker's current job, for the panel's people list.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerActivity {
    /// Of the queue, or the manual upload's own id.
    pub job_id: String,
    /// From «Subir» in the app, not from the queue.
    pub manual: bool,
    pub title: Option<String>,
    pub kind: Option<Kind>,
    pub tmdb_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub upload_bps: i64,
    pub bytes_total: i64,
    pub bytes_confirmed: i64,
}

impl Store {
    /// Films/series and episodes referenced by jobs or the catalog that are
    /// not cached yet (or whose retry time has come). Titles first.
    pub fn tmdb_wanted(&self, now: i64, limit: usize) -> Result<Vec<Wanted>, StoreError> {
        let c = self.read();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut out = Vec::new();
        let mut st = c.prepare_cached(
            "SELECT kind, tmdb_id FROM (
                SELECT kind, tmdb_id FROM jobs WHERE kind IS NOT NULL AND tmdb_id IS NOT NULL
                UNION SELECT kind, tmdb_id FROM catalog_files WHERE kind IS NOT NULL AND tmdb_id IS NOT NULL
             ) w WHERE NOT EXISTS (SELECT 1 FROM tmdb_meta m WHERE m.kind = w.kind AND m.tmdb_id = w.tmdb_id
                    AND ((m.retry_at IS NULL AND NOT (m.status = 'ok' AND m.dated_at IS NULL))
                         OR m.retry_at > ?1))
             -- never looked up first; then the date sweep of older cache rows
             ORDER BY EXISTS (SELECT 1 FROM tmdb_meta m WHERE m.kind = w.kind AND m.tmdb_id = w.tmdb_id)
             LIMIT ?2",
        )?;
        for r in st.query_map(params![now, limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (kind, id) = r?;
            if let Some(kind) = Kind::parse(&kind) {
                out.push(Wanted::Title { kind, id });
            }
        }
        let left = limit - out.len() as i64;
        if left > 0 {
            let mut st = c.prepare_cached(
                "SELECT tmdb_id, season, episode FROM (
                    SELECT tmdb_id, season, episode FROM jobs
                        WHERE kind = 'series' AND tmdb_id IS NOT NULL AND season IS NOT NULL AND episode IS NOT NULL
                    UNION SELECT tmdb_id, season, episode FROM catalog_files
                        WHERE kind = 'series' AND tmdb_id IS NOT NULL AND season IS NOT NULL AND episode IS NOT NULL
                 ) w
                 -- a series TMDB does not know has no episodes to ask for
                 WHERE NOT EXISTS (SELECT 1 FROM tmdb_meta m WHERE m.kind = 'series' AND m.tmdb_id = w.tmdb_id
                        AND m.status = 'not_found')
                   AND NOT EXISTS (SELECT 1 FROM tmdb_episode e WHERE e.tmdb_id = w.tmdb_id
                        AND e.season = w.season AND e.episode = w.episode
                        AND ((e.retry_at IS NULL AND NOT (e.status = 'ok' AND e.dated_at IS NULL))
                             OR e.retry_at > ?1))
                 ORDER BY EXISTS (SELECT 1 FROM tmdb_episode e WHERE e.tmdb_id = w.tmdb_id
                        AND e.season = w.season AND e.episode = w.episode)
                 LIMIT ?2",
            )?;
            for r in st.query_map(params![now, left], |r| {
                Ok(Wanted::Episode {
                    id: r.get(0)?,
                    season: r.get(1)?,
                    episode: r.get(2)?,
                })
            })? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Stores the answer for `w`. A failure keeps any data cached before.
    pub fn tmdb_save(&self, w: Wanted, f: Fetched, now: i64) -> Result<(), StoreError> {
        let c = self.conn.lock().unwrap();
        match (w, f) {
            (Wanted::Title { kind, id }, Fetched::Title(t)) => {
                c.execute(
                    "INSERT OR REPLACE INTO tmdb_meta
                        (kind, tmdb_id, status, title, year, overview, poster_path, runtime_mins,
                         release_date, dated_at, attempts, fetched_at, retry_at)
                     VALUES (?1, ?2, 'ok', ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?9, NULL)",
                    params![
                        kind.as_str(),
                        id,
                        t.title,
                        t.year,
                        t.overview,
                        t.poster_path,
                        t.runtime_mins,
                        t.release_date,
                        now
                    ],
                )?;
            }
            (
                Wanted::Episode {
                    id,
                    season,
                    episode,
                },
                Fetched::Episode(e),
            ) => {
                c.execute(
                    "INSERT OR REPLACE INTO tmdb_episode
                        (tmdb_id, season, episode, status, name, air_date, dated_at, attempts, fetched_at, retry_at)
                     VALUES (?1, ?2, ?3, 'ok', ?4, ?5, ?6, 0, ?6, NULL)",
                    params![id, season, episode, e.name, e.air_date, now],
                )?;
            }
            (w, f) => {
                let (status, not_found) = match f {
                    Fetched::NotFound => ("not_found", true),
                    _ => ("error", false),
                };
                let (table, key_sql, key): (&str, &str, Vec<rusqlite::types::Value>) = match w {
                    Wanted::Title { kind, id } => (
                        "tmdb_meta",
                        "kind = ?1 AND tmdb_id = ?2",
                        vec![kind.as_str().to_string().into(), id.into()],
                    ),
                    Wanted::Episode {
                        id,
                        season,
                        episode,
                    } => (
                        "tmdb_episode",
                        "tmdb_id = ?1 AND season = ?2 AND episode = ?3",
                        vec![id.into(), season.into(), episode.into()],
                    ),
                };
                let attempts: i64 = c
                    .query_row(
                        &format!("SELECT attempts FROM {table} WHERE {key_sql}"),
                        rusqlite::params_from_iter(&key),
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                let retry_at = now
                    + if not_found {
                        NOT_FOUND_RETRY
                    } else {
                        retry_after_failure(attempts)
                    };
                let (cols, marks) = match w {
                    Wanted::Title { .. } => ("kind, tmdb_id", "?1, ?2"),
                    Wanted::Episode { .. } => ("tmdb_id, season, episode", "?1, ?2, ?3"),
                };
                let n = key.len();
                let mut values = key;
                values.extend([
                    rusqlite::types::Value::from(status.to_string()),
                    (attempts + 1).into(),
                    now.into(),
                    retry_at.into(),
                ]);
                // Keep what was cached before a transient failure (a failed
                // date sweep only postpones the next try).
                let set = if not_found {
                    "status = excluded.status, attempts = excluded.attempts,
                     fetched_at = excluded.fetched_at, retry_at = excluded.retry_at"
                } else {
                    "status = CASE WHEN status = 'ok' THEN 'ok' ELSE excluded.status END,
                     attempts = excluded.attempts,
                     fetched_at = CASE WHEN status = 'ok' THEN fetched_at ELSE excluded.fetched_at END,
                     retry_at = excluded.retry_at"
                };
                c.execute(
                    &format!(
                        "INSERT INTO {table} ({cols}, status, attempts, fetched_at, retry_at)
                         VALUES ({marks}, ?{s}, ?{a}, ?{f}, ?{r})
                         ON CONFLICT DO UPDATE SET {set}",
                        s = n + 1,
                        a = n + 2,
                        f = n + 3,
                        r = n + 4,
                    ),
                    rusqlite::params_from_iter(&values),
                )?;
            }
        }
        Ok(())
    }

    /// Cached TMDB data for each media key (absent = not looked up yet).
    pub fn tmdb_views(
        &self,
        keys: impl IntoIterator<Item = MediaKey>,
    ) -> Result<HashMap<MediaKey, TmdbView>, StoreError> {
        let c = self.read();
        let mut title = c.prepare_cached(
            "SELECT status, title, year, overview, poster_path FROM tmdb_meta WHERE kind = ?1 AND tmdb_id = ?2",
        )?;
        let mut ep = c.prepare_cached(
            "SELECT status, name FROM tmdb_episode WHERE tmdb_id = ?1 AND season = ?2 AND episode = ?3",
        )?;
        // the catalog's own data when TMDB has none (e.g. ids it does not know)
        let mut catalog = c.prepare_cached(
            "SELECT title, CAST(substr(release_date, 1, 4) AS INTEGER), overview, poster_path
             FROM content_meta WHERE kind = ?1 AND tmdb_id = ?2",
        )?;
        let mut out = HashMap::new();
        for key in keys {
            if out.contains_key(&key) {
                continue;
            }
            let (kind, id, season, episode) = key;
            let mut v = title
                .query_row(params![kind.as_str(), id], |r| {
                    Ok(TmdbView {
                        status: r.get(0)?,
                        title: r.get(1)?,
                        year: r.get(2)?,
                        overview: r.get(3)?,
                        poster: r.get::<_, Option<String>>(4)?.map(|p| poster_url(&p)),
                        episode_name: None,
                    })
                })
                .optional()?
                .unwrap_or_else(|| TmdbView {
                    status: "pending".into(),
                    ..Default::default()
                });
            if v.title.is_none()
                && let Some((t, y, o, p)) = catalog
                    .query_row(params![kind.as_str(), id], |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<i32>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    })
                    .optional()?
            {
                v.title = t;
                v.year = v.year.or(y.filter(|y| *y > 0));
                v.overview = v.overview.or(o);
                v.poster = v.poster.or_else(|| p.map(|p| poster_url(&p)));
            }
            if let (Kind::Series, Some(s), Some(e)) = (kind, season, episode) {
                v.episode_name = ep
                    .query_row(params![id, s, e], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .optional()?
                    .and_then(|(status, name)| (status == "ok").then_some(name).flatten())
                    .filter(|n| !n.is_empty());
            }
            out.insert(key, v);
        }
        Ok(out)
    }

    /// (titles cached, ids still to look up) for the settings page.
    pub fn tmdb_counts(&self, now: i64) -> Result<(i64, i64), StoreError> {
        let cached: i64 = self.read().query_row(
            "SELECT COUNT(*) FROM tmdb_meta WHERE status = 'ok'",
            [],
            |r| r.get(0),
        )?;
        let pending = self.tmdb_wanted(now, 100_000)?.len() as i64;
        Ok((cached, pending))
    }

    /// Display titles that workers reported for these jobs.
    pub fn job_titles(&self, ids: &[String]) -> Result<HashMap<String, String>, StoreError> {
        let c = self.read();
        let mut st =
            c.prepare_cached("SELECT title FROM jobs WHERE id = ?1 AND title IS NOT NULL")?;
        let mut out = HashMap::new();
        for id in ids {
            if let Some(t) = st.query_row([id], |r| r.get::<_, String>(0)).optional()? {
                out.insert(id.clone(), t);
            }
        }
        Ok(out)
    }

    /// Catalog files published at or after `since`.
    pub fn published_since(&self, since: i64) -> Result<i64, StoreError> {
        Ok(self.read().query_row(
            "SELECT COUNT(*) FROM catalog_files WHERE published_at >= ?1",
            [since],
            |r| r.get(0),
        )?)
    }

    /// What every worker is uploading: its active assignment, or a manual
    /// upload.
    pub fn worker_activity(&self, now: i64) -> Result<HashMap<String, WorkerActivity>, StoreError> {
        let c = self.read();
        let mut st = c.prepare_cached(
            "SELECT a.worker_id, j.id, j.title, j.kind, j.tmdb_id, j.season, j.episode, a.upload_bps,
                    j.bytes_total, j.bytes_confirmed
             FROM assignments a JOIN jobs j ON j.id = a.job_id
             WHERE a.state = 'active' AND a.expires_at > ?1",
        )?;
        let rows = st.query_map([now], |r| {
            Ok((
                r.get::<_, String>(0)?,
                WorkerActivity {
                    job_id: r.get(1)?,
                    manual: false,
                    title: r.get(2)?,
                    kind: super::kind_at(r, 3)?,
                    tmdb_id: r.get(4)?,
                    season: r.get(5)?,
                    episode: r.get(6)?,
                    upload_bps: r.get(7)?,
                    bytes_total: r.get(8)?,
                    bytes_confirmed: r.get(9)?,
                },
            ))
        })?;
        let mut activity = rows.collect::<Result<_, _>>()?;
        self.add_live_uploads(&mut activity, now);
        Ok(activity)
    }
}
