//! Read-only catalog lookups for the open Newznab API (`crate::newznab`):
//! published NZBs by TMDB id (and season/episode) or by TMDB title.

use super::{Store, StoreError};
use crate::media::Kind;
use rusqlite::types::Value;

/// What to look for. Every field narrows the result; none returns the newest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicQuery {
    pub kind: Option<Kind>,
    pub tmdb_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// Case-insensitive substring of the TMDB title.
    pub title: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

/// One published NZB with what it contains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicItem {
    pub nzb_id: String,
    pub kind: Kind,
    pub tmdb_id: i64,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub quality: Option<String>,
    pub audio: Option<String>,
    pub size: i64,
    pub published_at: i64,
    /// From the TMDB cache, when already fetched.
    pub title: Option<String>,
    pub year: Option<i64>,
    pub episode_name: Option<String>,
}

fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('%');
    for ch in s.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

impl Store {
    /// Published NZBs matching `q`, newest first, and how many match in all.
    /// Only usable NZBs (`complete`/`verified`) with TMDB metadata are listed.
    pub fn public_search(
        &self,
        q: &PublicQuery,
        now: i64,
    ) -> Result<(Vec<PublicItem>, i64), StoreError> {
        let mut filters = vec![
            "c.tmdb_id IS NOT NULL",
            "c.kind IS NOT NULL",
            "c.confidence <> 'unverified'",
            "COALESCE(c.match_status, 'confirmed') = 'confirmed'",
        ];
        let mut args: Vec<Value> = vec![];
        if let Some(k) = q.kind {
            filters.push("c.kind = ?");
            args.push(Value::Text(k.as_str().into()));
        }
        if let Some(id) = q.tmdb_id {
            filters.push("c.tmdb_id = ?");
            args.push(Value::Integer(id));
        }
        if let Some(s) = q.season {
            filters.push("c.season = ?");
            args.push(Value::Integer(s));
        }
        if let Some(e) = q.episode {
            filters.push("c.episode = ?");
            args.push(Value::Integer(e));
        }
        if let Some(t) = q.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            filters.push("m.title LIKE ? ESCAPE '\\'");
            args.push(Value::Text(like_escape(t)));
        }
        let c = self.conn.lock().unwrap();
        let state_filter = if super::spools::omicron_available(&c, now)? {
            "n.state = 'verified'"
        } else {
            "n.state IN ('complete','verified')"
        };
        let from = format!(
            "FROM catalog_files c
             JOIN nzbs n ON n.id = c.nzb_id AND {state_filter}
             LEFT JOIN tmdb_meta m ON m.kind = c.kind AND m.tmdb_id = c.tmdb_id AND m.status = 'ok'
             LEFT JOIN tmdb_episode e ON c.kind = 'series' AND e.tmdb_id = c.tmdb_id
                  AND e.season = c.season AND e.episode = c.episode AND e.status = 'ok'
             WHERE {}",
            filters.join(" AND ")
        );
        let total: i64 = c.query_row(
            &format!("SELECT COUNT(DISTINCT c.nzb_id) {from}"),
            rusqlite::params_from_iter(args.iter()),
            |r| r.get(0),
        )?;
        let mut page = args.clone();
        page.push(Value::Integer(q.limit.clamp(0, 1000)));
        page.push(Value::Integer(q.offset.max(0)));
        let mut st = c.prepare(&format!(
            "SELECT c.nzb_id, c.kind, c.tmdb_id, c.season, c.episode, c.quality, c.audio,
                    SUM(c.size), MAX(c.published_at), m.title, m.year, e.name
             {from}
             GROUP BY c.nzb_id
             ORDER BY MAX(c.published_at) DESC, c.nzb_id
             LIMIT ? OFFSET ?"
        ))?;
        let items = st
            .query_map(rusqlite::params_from_iter(page.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    PublicItem {
                        nzb_id: String::new(),
                        kind: Kind::Movie,
                        tmdb_id: r.get(2)?,
                        season: r.get(3)?,
                        episode: r.get(4)?,
                        quality: r.get(5)?,
                        audio: r.get(6)?,
                        size: r.get(7)?,
                        published_at: r.get(8)?,
                        title: r.get(9)?,
                        year: r.get(10)?,
                        episode_name: r.get(11)?,
                    },
                ))
            })?
            .filter_map(|row| {
                let (id, kind, item) = match row {
                    Ok(x) => x,
                    Err(e) => return Some(Err(e)),
                };
                let kind = Kind::parse(&kind)?;
                Some(Ok(PublicItem {
                    nzb_id: id,
                    kind,
                    ..item
                }))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }
}
