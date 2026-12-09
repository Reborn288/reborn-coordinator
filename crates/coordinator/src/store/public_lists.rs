//! Public catalog rows for streaming clients (`GET /api/v1/public/catalog/…`):
//! one entry per film or series (not per NZB), in three orders.
//!
//! - **Recent**: last added to Reborn (newest publication of any of its NZBs).
//! - **New**: newest releases already in Reborn: a film's premiere date or,
//!   for a series, the air date of its newest available episode. Only dates up
//!   to today count, and titles without a TMDB date are left out.
//! - **Popular**: most downloaded NZBs (`t=get`) over the last
//!   [`POPULAR_DAYS`] days. Only anonymous daily counts are kept.
//!
//! The same visibility rules as the Newznab search apply: confirmed catalog
//! entries of usable NZBs (`verified` only while an Omicron checker is active).

use super::{Store, StoreError};
use crate::media::Kind;
use rusqlite::params;
use rusqlite::types::Value;

/// Days of downloads that make a title popular.
pub const POPULAR_DAYS: i64 = 7;
/// Days of download counts kept.
pub const GRAB_RETENTION_DAYS: i64 = 30;

/// Which list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    Recent,
    New,
    Popular,
}

impl ListKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "recent" => Some(Self::Recent),
            "new" => Some(Self::New),
            "popular" => Some(Self::Popular),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::New => "new",
            Self::Popular => "popular",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListQuery {
    pub list: ListKind,
    pub kind: Kind,
    pub limit: i64,
    pub offset: i64,
}

/// One film or series in a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListEntry {
    pub kind: Kind,
    pub tmdb_id: i64,
    /// From the TMDB cache, when already fetched; else from the imported
    /// catalog (see `meta_source`).
    pub title: Option<String>,
    pub year: Option<i64>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    /// Film premiere or series first air date (`YYYY-MM-DD`).
    pub release_date: Option<String>,
    /// Series: the episode this entry stands for (newest added for
    /// `recent`, newest aired for `new`, newest added otherwise).
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub episode_name: Option<String>,
    pub air_date: Option<String>,
    /// Newest publication of any of its NZBs (unix seconds).
    pub added_at: i64,
    /// Usable NZBs of the title.
    pub nzbs: i64,
    /// Downloads over the last [`POPULAR_DAYS`] days (`popular` only).
    pub grabs: Option<i64>,
    /// Where title, year, overview, poster and date come from: `tmdb`, or
    /// `catalog` when TMDB does not know the id. `None` = no data yet.
    pub meta_source: Option<String>,
}

/// UTC day number of a unix time.
pub fn day_of(unix: i64) -> i64 {
    unix.div_euclid(86_400)
}

impl Store {
    /// One page of `q`, and how many titles the list has in all.
    pub fn public_list(
        &self,
        q: &ListQuery,
        now: i64,
    ) -> Result<(Vec<ListEntry>, i64), StoreError> {
        let c = self.conn.lock().unwrap();
        let state_filter = if super::spools::omicron_available(&c, now)? {
            "n.state = 'verified'"
        } else {
            "n.state IN ('complete','verified')"
        };
        // Visible (title, season, episode, NZB) rows, one per NZB file group.
        let visible = format!(
            "v AS (
                SELECT c.tmdb_id, c.season, c.episode, c.nzb_id, MAX(c.published_at) AS published_at
                FROM catalog_files c
                JOIN nzbs n ON n.id = c.nzb_id AND {state_filter}
                WHERE c.kind = ?1 AND c.tmdb_id IS NOT NULL
                  AND COALESCE(c.match_status, 'confirmed') = 'confirmed'
                GROUP BY c.tmdb_id, c.season, c.episode, c.nzb_id
             ),
             t AS (
                SELECT tmdb_id, MAX(published_at) AS added_at, COUNT(DISTINCT nzb_id) AS nzbs
                FROM v GROUP BY tmdb_id
             ),
             latest AS (
                -- newest added episode of each title (SQLite takes the bare
                -- columns from the MAX row)
                SELECT tmdb_id, season, episode, MAX(published_at) FROM v GROUP BY tmdb_id
             )"
        );
        let kind = q.kind.as_str();
        let today = day_of(now);
        // Per list: extra CTE, the joined row source, its filter and order.
        let (extra, pick, filter, order) = match (q.list, q.kind) {
            (ListKind::Recent, _) => (
                String::new(),
                "latest p ON p.tmdb_id = t.tmdb_id",
                "1",
                "t.added_at DESC, t.tmdb_id",
            ),
            (ListKind::New, Kind::Movie) => (
                String::new(),
                "latest p ON p.tmdb_id = t.tmdb_id",
                "m.release_date IS NOT NULL AND m.release_date <= date(?2 * 86400, 'unixepoch')",
                "m.release_date DESC, t.added_at DESC, t.tmdb_id",
            ),
            (ListKind::New, Kind::Series) => (
                ",
                 aired AS (
                    SELECT v.tmdb_id, v.season, v.episode, MAX(e.air_date) AS air_date
                    FROM v JOIN tmdb_episode e ON e.tmdb_id = v.tmdb_id AND e.season = v.season
                         AND e.episode = v.episode AND e.status = 'ok'
                    WHERE e.air_date IS NOT NULL AND e.air_date <= date(?2 * 86400, 'unixepoch')
                    GROUP BY v.tmdb_id
                 )"
                .to_string(),
                "aired p ON p.tmdb_id = t.tmdb_id",
                "1",
                "p.air_date DESC, t.added_at DESC, t.tmdb_id",
            ),
            (ListKind::Popular, _) => (
                format!(
                    ",
                     g AS (
                        SELECT d.tmdb_id, SUM(gr.grabs) AS grabs
                        FROM (SELECT DISTINCT tmdb_id, nzb_id FROM v) d
                        JOIN nzb_grabs gr ON gr.nzb_id = d.nzb_id AND gr.day > ?2 - {POPULAR_DAYS}
                        GROUP BY d.tmdb_id
                     )"
                ),
                "latest p ON p.tmdb_id = t.tmdb_id JOIN g ON g.tmdb_id = t.tmdb_id",
                "g.grabs > 0",
                "g.grabs DESC, t.added_at DESC, t.tmdb_id",
            ),
        };
        let grabs_col = if q.list == ListKind::Popular {
            "g.grabs"
        } else {
            "NULL"
        };
        let body = format!(
            "WITH {visible}{extra}
             SELECT t.tmdb_id, COALESCE(m.title, cm.title), COALESCE(m.year, CAST(substr(cm.release_date, 1, 4) AS INTEGER)),
                    COALESCE(m.overview, cm.overview), COALESCE(m.poster_path, cm.poster_path),
                    COALESCE(m.release_date, cm.release_date),
                    p.season, p.episode, e.name, e.air_date, t.added_at, t.nzbs, {grabs_col},
                    CASE WHEN m.title IS NOT NULL THEN 'tmdb' WHEN cm.title IS NOT NULL THEN 'catalog' END
             FROM t JOIN {pick}
             LEFT JOIN tmdb_meta m ON m.kind = ?1 AND m.tmdb_id = t.tmdb_id AND m.status = 'ok'
             LEFT JOIN content_meta cm ON cm.kind = ?1 AND cm.tmdb_id = t.tmdb_id
             LEFT JOIN tmdb_episode e ON ?1 = 'series' AND e.tmdb_id = t.tmdb_id
                  AND e.season = p.season AND e.episode = p.episode AND e.status = 'ok'
             -- every list binds today's day number (?2), even when unused
             WHERE {filter} AND ?2 = ?2"
        );
        let args = [Value::Text(kind.into()), Value::Integer(today)];
        let total: i64 = c.query_row(
            &format!("SELECT COUNT(*) FROM ({body})"),
            rusqlite::params_from_iter(args.iter()),
            |r| r.get(0),
        )?;
        let mut page = args.to_vec();
        page.push(Value::Integer(q.limit.clamp(0, 100)));
        page.push(Value::Integer(q.offset.max(0)));
        let mut st = c.prepare(&format!("{body} ORDER BY {order} LIMIT ?3 OFFSET ?4"))?;
        let rows = st
            .query_map(rusqlite::params_from_iter(page.iter()), |r| {
                let is_series = q.kind == Kind::Series;
                Ok(ListEntry {
                    kind: q.kind,
                    tmdb_id: r.get(0)?,
                    title: r.get(1)?,
                    year: r.get(2)?,
                    overview: r.get(3)?,
                    poster_path: r.get(4)?,
                    release_date: r.get(5)?,
                    season: if is_series { r.get(6)? } else { None },
                    episode: if is_series { r.get(7)? } else { None },
                    episode_name: r.get(8)?,
                    air_date: r.get(9)?,
                    added_at: r.get(10)?,
                    nzbs: r.get(11)?,
                    grabs: r.get(12)?,
                    meta_source: r.get(13)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((rows, total))
    }

    /// Counts one download of a published NZB and drops counts older than
    /// [`GRAB_RETENTION_DAYS`]. No requester data is stored.
    pub fn record_grab(&self, nzb_id: &str, now: i64) -> Result<(), StoreError> {
        let c = self.conn.lock().unwrap();
        let day = day_of(now);
        c.execute(
            "INSERT INTO nzb_grabs (nzb_id, day, grabs) VALUES (?1, ?2, 1)
             ON CONFLICT (nzb_id, day) DO UPDATE SET grabs = grabs + 1",
            params![nzb_id, day],
        )?;
        c.execute(
            "DELETE FROM nzb_grabs WHERE day <= ?1",
            [day - GRAB_RETENTION_DAYS],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_lists() {
        assert_eq!(day_of(0), 0);
        assert_eq!(day_of(86_399), 0);
        assert_eq!(day_of(86_400), 1);
        assert_eq!(day_of(-1), -1);
        for l in [ListKind::Recent, ListKind::New, ListKind::Popular] {
            assert_eq!(ListKind::parse(l.as_str()), Some(l));
        }
        assert_eq!(ListKind::parse("trending"), None);
    }

    use crate::media::MediaMeta;
    use crate::store::QueueSettings;
    use crate::tmdb::{EpisodeInfo, Fetched, TitleInfo, Wanted};

    /// A day well after every date used below (2030-01-01).
    const NOW: i64 = 1_893_456_000;

    fn nzb(tag: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file poster="p" date="1" subject="&quot;{tag}.mkv&quot; yEnc (1/1)"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="1000" number="1">{tag}@x</segment></segments></file></nzb>"#
        )
    }

    fn publish(s: &Store, dir: &std::path::Path, tag: &str, meta: MediaMeta, at: i64) -> String {
        let id = s
            .import_nzb(&nzb(tag), "manual_import", None, "probable", dir, at)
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

    fn movie(id: i64, quality: &str) -> MediaMeta {
        MediaMeta {
            kind: Kind::Movie,
            tmdb_id: id,
            season: None,
            episode: None,
            quality: quality.into(),
            audio: "esp".into(),
        }
    }

    fn episode(id: i64, season: i64, episode: i64) -> MediaMeta {
        MediaMeta {
            kind: Kind::Series,
            tmdb_id: id,
            season: Some(season),
            episode: Some(episode),
            quality: "1080p".into(),
            audio: "esp".into(),
        }
    }

    fn title(s: &Store, kind: Kind, id: i64, name: &str, date: Option<&str>) {
        s.tmdb_save(
            Wanted::Title { kind, id },
            Fetched::Title(TitleInfo {
                title: name.into(),
                year: date.and_then(|d| d[..4].parse().ok()),
                overview: None,
                poster_path: Some("/p.jpg".into()),
                runtime_mins: None,
                release_date: date.map(str::to_string),
            }),
            NOW,
        )
        .unwrap();
    }

    fn aired(s: &Store, id: i64, season: i64, episode: i64, date: &str) {
        s.tmdb_save(
            Wanted::Episode {
                id,
                season,
                episode,
            },
            Fetched::Episode(EpisodeInfo {
                name: Some(format!("E{episode}")),
                air_date: Some(date.into()),
            }),
            NOW,
        )
        .unwrap();
    }

    fn ids(s: &Store, list: ListKind, kind: Kind) -> Vec<(i64, Option<i64>, Option<i64>)> {
        let (rows, total) = s
            .public_list(
                &ListQuery {
                    list,
                    kind,
                    limit: 100,
                    offset: 0,
                },
                NOW,
            )
            .unwrap();
        assert_eq!(total, rows.len() as i64);
        rows.iter()
            .map(|r| (r.tmdb_id, r.season, r.episode))
            .collect()
    }

    #[test]
    fn recent_new_and_popular() {
        let s = Store::open_in_memory(QueueSettings::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // films: 603 twice (two qualities = one entry), 604 newest, 605 not out yet
        let m603 = publish(&s, d, "a", movie(603, "1080p"), 1_000);
        publish(&s, d, "b", movie(603, "4k"), 5_000);
        let m604 = publish(&s, d, "c", movie(604, "1080p"), 6_000);
        publish(&s, d, "d", movie(605, "1080p"), 2_000);
        title(&s, Kind::Movie, 603, "Matrix", Some("1999-03-31"));
        title(&s, Kind::Movie, 604, "Matrix Reloaded", Some("2003-05-15"));
        title(&s, Kind::Movie, 605, "Futura", Some("2999-01-01"));
        // series: 137 (S02E09 added last, S02E08 aired last); 200 without dates
        publish(&s, d, "e", episode(137, 2, 8), 3_000);
        publish(&s, d, "f", episode(137, 2, 9), 7_000);
        publish(&s, d, "g", episode(200, 1, 1), 4_000);
        aired(&s, 137, 2, 8, "2004-02-01");
        aired(&s, 137, 2, 9, "2999-01-01");

        assert_eq!(
            ids(&s, ListKind::Recent, Kind::Movie),
            [(604, None, None), (603, None, None), (605, None, None)]
        );
        let (rows, _) = s
            .public_list(
                &ListQuery {
                    list: ListKind::Recent,
                    kind: Kind::Movie,
                    limit: 1,
                    offset: 1,
                },
                NOW,
            )
            .unwrap();
        assert_eq!(
            (rows[0].tmdb_id, rows[0].nzbs, rows[0].added_at),
            (603, 2, 5_000)
        );
        assert_eq!(rows[0].title.as_deref(), Some("Matrix"));
        assert_eq!(
            ids(&s, ListKind::Recent, Kind::Series),
            [(137, Some(2), Some(9)), (200, Some(1), Some(1))]
        );

        // new: released up to today only, newest first; series by newest aired episode
        assert_eq!(
            ids(&s, ListKind::New, Kind::Movie),
            [(604, None, None), (603, None, None)]
        );
        let (rows, _) = s
            .public_list(
                &ListQuery {
                    list: ListKind::New,
                    kind: Kind::Series,
                    limit: 10,
                    offset: 0,
                },
                NOW,
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (
                rows[0].tmdb_id,
                rows[0].season,
                rows[0].episode,
                rows[0].air_date.as_deref(),
                rows[0].episode_name.as_deref()
            ),
            (137, Some(2), Some(8), Some("2004-02-01"), Some("E8"))
        );

        // popular: downloads of the last week only
        assert!(ids(&s, ListKind::Popular, Kind::Movie).is_empty());
        s.record_grab(&m603, NOW).unwrap();
        s.record_grab(&m604, NOW).unwrap();
        s.record_grab(&m604, NOW - 86_400).unwrap();
        s.record_grab(&m603, NOW - POPULAR_DAYS * 86_400).unwrap(); // too old to count
        let (rows, _) = s
            .public_list(
                &ListQuery {
                    list: ListKind::Popular,
                    kind: Kind::Movie,
                    limit: 10,
                    offset: 0,
                },
                NOW,
            )
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| (r.tmdb_id, r.grabs))
                .collect::<Vec<_>>(),
            [(604, Some(2)), (603, Some(1))]
        );
        assert!(ids(&s, ListKind::Popular, Kind::Series).is_empty());

        // counts older than the retention are dropped
        s.record_grab(&m603, NOW + GRAB_RETENTION_DAYS * 86_400)
            .unwrap();
        let left: i64 = s
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM nzb_grabs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1);
    }

    #[test]
    fn cached_titles_are_swept_for_dates() {
        let s = Store::open_in_memory(QueueSettings::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        publish(&s, dir.path(), "a", movie(603, "1080p"), 1_000);
        publish(&s, dir.path(), "b", episode(137, 1, 1), 1_000);
        title(&s, Kind::Movie, 603, "Matrix", None);
        title(&s, Kind::Series, 137, "Serie", Some("2004-01-01"));
        aired(&s, 137, 1, 1, "2004-01-01");
        assert!(s.tmdb_wanted(NOW, 10).unwrap().is_empty());

        // rows cached before dates were kept
        s.conn
            .lock()
            .unwrap()
            .execute_batch(
                "UPDATE tmdb_meta SET dated_at = NULL, release_date = NULL;
                 UPDATE tmdb_episode SET dated_at = NULL, air_date = NULL;",
            )
            .unwrap();
        let w = s.tmdb_wanted(NOW, 10).unwrap();
        assert_eq!(w.len(), 3, "{w:?}");

        // a failed sweep keeps the cached title and waits before retrying
        let m = Wanted::Title {
            kind: Kind::Movie,
            id: 603,
        };
        s.tmdb_save(m, Fetched::Failed, NOW).unwrap();
        assert!(!s.tmdb_wanted(NOW, 10).unwrap().contains(&m));
        let view = s.tmdb_views([(Kind::Movie, 603, None, None)]).unwrap();
        assert_eq!(
            view[&(Kind::Movie, 603, None, None)].title.as_deref(),
            Some("Matrix")
        );
        assert!(s.tmdb_wanted(NOW + 86_400, 10).unwrap().contains(&m));

        // once answered, it is dated and no longer wanted
        title(&s, Kind::Movie, 603, "Matrix", Some("1999-03-31"));
        title(&s, Kind::Series, 137, "Serie", Some("2004-01-01"));
        aired(&s, 137, 1, 1, "2004-01-01");
        assert!(s.tmdb_wanted(NOW + 86_400, 10).unwrap().is_empty());
        assert_eq!(ids(&s, ListKind::New, Kind::Movie), [(603, None, None)]);
    }

    #[test]
    fn unreviewed_uploads_are_public() {
        let s = Store::open_in_memory(QueueSettings::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = s
            .import_nzb(
                &nzb("u"),
                "manual_import",
                None,
                "unverified",
                dir.path(),
                1_000,
            )
            .unwrap();
        let row = s
            .catalog_in(None, None, None, 1000)
            .unwrap()
            .into_iter()
            .find(|r| r.nzb_id == id)
            .unwrap();
        s.set_catalog_meta(row.id, movie(603, "1080p")).unwrap();
        title(&s, Kind::Movie, 603, "Matrix", Some("1999-03-31"));
        let search = |s: &Store| {
            s.public_search(
                &crate::store::PublicQuery {
                    limit: 10,
                    ..Default::default()
                },
                NOW,
            )
            .unwrap()
            .1
        };

        // no manual review: usable NZBs are listed and searchable as they are
        assert_eq!(ids(&s, ListKind::Recent, Kind::Movie), [(603, None, None)]);
        assert_eq!(search(&s), 1);
    }
}
