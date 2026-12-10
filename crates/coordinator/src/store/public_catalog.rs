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
    /// From the TMDB cache, when already fetched; else from the imported
    /// catalog (see `meta_source`).
    pub title: Option<String>,
    pub year: Option<i64>,
    pub episode_name: Option<String>,
    /// Where `title`/`year` come from: `tmdb`, or `catalog` when TMDB does
    /// not know the id (the catalog's own titles). `None` = no data yet.
    pub meta_source: Option<String>,
    /// HDR formats, e.g. `DV HDR10+` (from the file's headers, else its name).
    pub hdr: Option<String>,
    /// Video codec, e.g. `h265`.
    pub video: Option<String>,
    /// Audio codecs of the tracks, in order and without repeats (`EAC3,AC3`).
    pub audio_codecs: Option<String>,
    /// Subtitle languages (`spa,eng`).
    pub subs: Option<String>,
}

/// What the public API tells about a file beyond its title.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MediaAttrs {
    pub hdr: Option<String>,
    pub video: Option<String>,
    pub audio_codecs: Option<String>,
    pub subs: Option<String>,
}

fn joined(values: impl IntoIterator<Item = String>) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        let v = v.trim().to_string();
        if !v.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(&v)) {
            out.push(v);
        }
    }
    (!out.is_empty()).then(|| out.join(","))
}

/// Media details of a file for the API: from its stored headers/MediaInfo,
/// each one completed from the tags in its name when missing there.
pub fn media_attrs(media_info_json: Option<&str>, name: Option<&str>) -> MediaAttrs {
    let info = media_info_json
        .and_then(|j| serde_json::from_str::<reborn_protocol::FileMediaInfo>(j).ok());
    let lower = name.unwrap_or("").to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '+' || c == '-'))
        .filter(|t| !t.is_empty())
        .collect();
    let video = info
        .as_ref()
        .map(|m| m.video_codec.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            tokens.iter().find_map(|t| match *t {
                "h265" | "x265" | "hevc" => Some("h265".to_string()),
                "h264" | "x264" | "avc" => Some("h264".to_string()),
                "av1" => Some("av1".to_string()),
                "vp9" => Some("vp9".to_string()),
                _ => None,
            })
        });
    let audio_codecs = info
        .as_ref()
        .and_then(|m| joined(m.audio.iter().map(|a| a.codec.clone())))
        .or_else(|| {
            joined(tokens.iter().filter_map(|t| {
                let c = match *t {
                    "atmos" => "Atmos",
                    "truehd" => "TrueHD",
                    "dtshd-ma" | "dts-hd" | "dtshd" => "DTSHD-MA",
                    "dts-x" | "dtsx" => "DTS-X",
                    "dts" => "DTS",
                    "eac3" | "ddp" | "dd+" => "EAC3",
                    "ac3" | "dd" => "AC3",
                    "aac" => "AAC",
                    "flac" => "FLAC",
                    "opus" => "Opus",
                    "mp3" => "MP3",
                    _ => return None,
                };
                Some(c.to_string())
            }))
        });
    let subs = info.as_ref().and_then(|m| {
        joined(
            m.subtitles
                .iter()
                .map(|s| s.language.to_ascii_lowercase())
                .filter(|l| l != "und"),
        )
    });
    MediaAttrs {
        hdr: hdr_label(media_info_json, name),
        video,
        audio_codecs,
        subs,
    }
}

/// HDR label of a file: its header `hdr_format` when known, else the tags in
/// its name. Strongest first: `DV`, `HDR10+` (or `HDR10`), `HLG`, else `HDR`.
pub fn hdr_label(media_info_json: Option<&str>, name: Option<&str>) -> Option<String> {
    let header = media_info_json
        .and_then(|j| serde_json::from_str::<reborn_protocol::FileMediaInfo>(j).ok())
        .map(|m| m.hdr_format)
        .filter(|h| !h.trim().is_empty());
    let text = header
        .or_else(|| name.map(str::to_string))?
        .to_ascii_lowercase();
    let tokens: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '+'))
        .filter(|t| !t.is_empty())
        .collect();
    let has = |t: &str| tokens.contains(&t);
    let mut out = Vec::new();
    if has("dv") || has("dovi") || text.contains("dolby vision") {
        out.push("DV");
    }
    if has("hdr10+")
        || has("hdr10plus")
        || text.contains("hdr10 plus")
        || text.contains("hdr10+")
        || text.contains("2094")
    {
        out.push("HDR10+");
    } else if has("hdr10") || text.contains("smpte st 2086") {
        out.push("HDR10");
    }
    if has("hlg") {
        out.push("HLG");
    }
    if out.is_empty() && (has("hdr") || has("pq")) {
        out.push("HDR");
    }
    (!out.is_empty()).then(|| out.join(" "))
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
            filters.push("COALESCE(m.title, cm.title) LIKE ? ESCAPE '\\'");
            args.push(Value::Text(like_escape(t)));
        }
        let c = self.conn.lock().unwrap();
        let state_filter = if super::spools::omicron_available(&c, now)? {
            "n.state = 'verified'"
        } else {
            "n.state IN ('complete','verified')"
        };
        let filter = filters.join(" AND ");
        // Title metadata is only needed to pick the page when a title is
        // searched (each join matches at most one row: counts never change).
        let title_joins = if filter.contains("m.title") {
            "LEFT JOIN tmdb_meta m ON m.kind = c.kind AND m.tmdb_id = c.tmdb_id AND m.status = 'ok'
             LEFT JOIN content_meta cm ON cm.kind = c.kind AND cm.tmdb_id = c.tmdb_id"
        } else {
            ""
        };
        let matching = format!(
            "FROM catalog_files c
             JOIN nzbs n ON n.id = c.nzb_id AND {state_filter}
             {title_joins}
             WHERE {filter}"
        );
        let total: i64 = c.query_row(
            &format!("SELECT COUNT(DISTINCT c.nzb_id) {matching}"),
            rusqlite::params_from_iter(args.iter()),
            |r| r.get(0),
        )?;
        // The page is picked from NZB ids and dates alone, and only those NZBs
        // are then joined with their metadata: sorting the whole catalog with
        // every column (media JSON included) took about a minute per deep page
        // in production and held the store for all of it.
        let mut page = args.clone();
        page.push(Value::Integer(q.limit.clamp(0, 1000)));
        page.push(Value::Integer(q.offset.max(0)));
        page.extend(args.iter().cloned());
        let mut st = c.prepare(&format!(
            "WITH pg AS (
                SELECT c.nzb_id, MAX(c.published_at) AS published_at {matching}
                GROUP BY c.nzb_id
                ORDER BY published_at DESC, c.nzb_id
                LIMIT ? OFFSET ?
             )
             SELECT c.nzb_id, c.kind, c.tmdb_id, c.season, c.episode, c.quality, c.audio,
                    SUM(c.size), MAX(c.published_at), COALESCE(m.title, cm.title),
                    COALESCE(m.year, CAST(substr(cm.release_date, 1, 4) AS INTEGER)), e.name,
                    MAX(c.media_info_json), MAX(c.original_name),
                    CASE WHEN m.title IS NOT NULL THEN 'tmdb' WHEN cm.title IS NOT NULL THEN 'catalog' END
             FROM pg
             JOIN catalog_files c ON c.nzb_id = pg.nzb_id
             JOIN nzbs n ON n.id = c.nzb_id AND {state_filter}
             LEFT JOIN tmdb_meta m ON m.kind = c.kind AND m.tmdb_id = c.tmdb_id AND m.status = 'ok'
             LEFT JOIN content_meta cm ON cm.kind = c.kind AND cm.tmdb_id = c.tmdb_id
             LEFT JOIN tmdb_episode e ON c.kind = 'series' AND e.tmdb_id = c.tmdb_id
                  AND e.season = c.season AND e.episode = c.episode AND e.status = 'ok'
             WHERE {filter}
             GROUP BY c.nzb_id
             ORDER BY MAX(pg.published_at) DESC, c.nzb_id"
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
                        meta_source: r.get(14)?,
                        hdr: None,
                        video: None,
                        audio_codecs: None,
                        subs: None,
                    },
                    media_attrs(
                        r.get::<_, Option<String>>(12)?.as_deref(),
                        r.get::<_, Option<String>>(13)?.as_deref(),
                    ),
                ))
            })?
            .filter_map(|row| {
                let (id, kind, item, media) = match row {
                    Ok(x) => x,
                    Err(e) => return Some(Err(e)),
                };
                let kind = Kind::parse(&kind)?;
                Some(Ok(PublicItem {
                    nzb_id: id,
                    kind,
                    hdr: media.hdr,
                    video: media.video,
                    audio_codecs: media.audio_codecs,
                    subs: media.subs,
                    ..item
                }))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }
}
