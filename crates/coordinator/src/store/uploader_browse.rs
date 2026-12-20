//! The «Catálogo» tab of the uploader tool: the whole catalogue by title,
//! filtered and paged, with every version (NZB) of each title.
//!
//! Filters read `catalog_facets`, one compact row per NZB derived from its
//! largest catalogue file with the normalisation of the public API
//! ([`media_attrs_with_quality`]). It is filled in the background with a
//! cursor over `catalog_files.id` (like the search index) and kept current:
//! writer triggers queue the NZBs whose files change in
//! `catalog_facets_dirty`, refreshed every few seconds, and copy NZB state
//! changes at once. Rows are computed on a reader connection and written in
//! one short transaction, so the writer is held only to store them.

use super::{Store, StoreError, media_attrs_with_quality, spools::omicron_available};
use reborn_protocol::{
    BROWSE_VERSIONS_PER_TITLE, CatalogBrowseRequest, CatalogBrowseResponse, CatalogBrowseVersion,
    CatalogFacetValue, CatalogFacetsResponse, CatalogGenreFacet, CatalogReviewFilter, CatalogSort,
    CatalogTitle, CatalogTitleVersionsRequest, CatalogTitleVersionsResponse, CatalogVersion,
    CatalogVersionsFilter, LocalMediaKind, MAX_BROWSE_FILTER_VALUES, MAX_BROWSE_PAGE_SIZE,
    PublicationReview, TITLE_VERSIONS_PAGE,
};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value};
use std::collections::HashMap;

/// Clears the facets so the background fill computes them again (after
/// a change in how sources or languages are read).
pub(super) const RECOMPUTE: &str = "
DELETE FROM cat.catalog_facets;
DELETE FROM cat.catalog_facets_dirty;
UPDATE cat.catalog_facets_progress SET last_id = NULL, ready = 0;
";

pub(super) const SCHEMA: &str = "
CREATE TABLE cat.catalog_facets (
    nzb_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    title_id INTEGER NOT NULL,
    season INTEGER,
    resolution TEXT,
    source TEXT,
    hdr TEXT,
    video TEXT,
    audio_langs TEXT,
    sub_langs TEXT,
    size INTEGER NOT NULL,
    published_at INTEGER NOT NULL,
    state TEXT NOT NULL,
    confirmed INTEGER NOT NULL,
    worker_id TEXT
) WITHOUT ROWID;
CREATE INDEX cat.catalog_facets_title ON catalog_facets(kind, title_id, state);
CREATE TABLE cat.catalog_facets_dirty (nzb_id TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE cat.catalog_facets_progress (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_id INTEGER,
    ready INTEGER NOT NULL
);
INSERT INTO cat.catalog_facets_progress VALUES (1, NULL, 0);
";

pub(super) const TRIGGERS: &str = "
CREATE TEMP TRIGGER IF NOT EXISTS catalog_facets_file_insert
AFTER INSERT ON cat.catalog_files BEGIN
    INSERT OR IGNORE INTO catalog_facets_dirty(nzb_id) VALUES (new.nzb_id);
END;
CREATE TEMP TRIGGER IF NOT EXISTS catalog_facets_file_update
AFTER UPDATE OF nzb_id, kind, tmdb_id, tvdb_id, season, episode, quality, audio,
    media_info_json, match_status, size, original_name, published_at, worker_id
ON cat.catalog_files BEGIN
    INSERT OR IGNORE INTO catalog_facets_dirty(nzb_id) VALUES (old.nzb_id);
    INSERT OR IGNORE INTO catalog_facets_dirty(nzb_id) VALUES (new.nzb_id);
END;
CREATE TEMP TRIGGER IF NOT EXISTS catalog_facets_file_delete
AFTER DELETE ON cat.catalog_files BEGIN
    INSERT OR IGNORE INTO catalog_facets_dirty(nzb_id) VALUES (old.nzb_id);
END;
CREATE TEMP TRIGGER IF NOT EXISTS catalog_facets_nzb_state
AFTER UPDATE OF state ON cat.nzbs WHEN old.state IS NOT new.state BEGIN
    UPDATE catalog_facets SET state = new.state WHERE nzb_id = new.id;
END;
CREATE TEMP TRIGGER IF NOT EXISTS catalog_facets_nzb_delete
AFTER DELETE ON cat.nzbs BEGIN
    DELETE FROM catalog_facets WHERE nzb_id = old.id;
END;
";

/// Longest text accepted in a filter value or the search.
const MAX_FILTER_TEXT: usize = 100;

/// A computed facet row, or the NZB to forget. Batches are short-lived (≤ 500).
#[allow(clippy::large_enum_variant)]
enum Facet {
    Row {
        nzb_id: String,
        kind: String,
        title_id: i64,
        season: Option<i64>,
        resolution: Option<String>,
        source: Option<String>,
        hdr: Option<String>,
        video: Option<String>,
        audio_langs: Option<String>,
        sub_langs: Option<String>,
        size: i64,
        published_at: i64,
        state: String,
        confirmed: bool,
        worker_id: Option<String>,
    },
    Gone(String),
}

/// `h265` for `hevc`/`x265`, `h264` for `avc`/`x264`, the rest lowercase.
fn video_label(video: &str) -> String {
    let v = video.trim().to_ascii_lowercase();
    match v.as_str() {
        "hevc" | "x265" | "h.265" | "h265" => "h265".into(),
        "avc" | "avc1" | "x264" | "h.264" | "h264" => "h264".into(),
        _ => v,
    }
}

/// One spelling per language (ISO 639-2/T): the catalogue writes Spanish
/// audio as `esp` and stream information as `spa`. `lat` (Latin American
/// Spanish) is kept apart.
fn lang_code(lang: &str) -> String {
    let l = lang.trim().to_ascii_lowercase();
    match l.as_str() {
        "esp" | "es" | "spa" => "spa",
        "en" | "eng" => "eng",
        "fre" | "fr" | "fra" => "fra",
        "ger" | "de" | "deu" => "deu",
        "ja" | "jp" | "jpn" => "jpn",
        "it" | "ita" => "ita",
        "pt" | "por" => "por",
        "ca" | "cat" => "cat",
        "ko" | "kor" => "kor",
        "zh" | "chi" | "zho" => "zho",
        "dut" | "nl" | "nld" => "nld",
        _ => return l,
    }
    .into()
}

/// Audio codecs that some catalogue rows list next to the languages.
const NOT_LANGUAGES: &[&str] = &[
    "aac", "ac3", "dd", "ddp", "dts", "mp2", "mp3", "pcm", "und", "mul", "unk", "xx",
];

/// `,spa,eng,` from `esp, ENG` (so `LIKE '%,spa,%'` finds one language);
/// codecs, channel counts and other words are skipped.
fn lang_list(list: Option<&str>) -> Option<String> {
    let mut langs: Vec<String> = vec![];
    for lang in list?.split([',', '|', ' ', '/', ';']).map(lang_code) {
        let word = (2..=3).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_lowercase());
        if word && !NOT_LANGUAGES.contains(&lang.as_str()) && !langs.contains(&lang) {
            langs.push(lang);
        }
    }
    (!langs.is_empty()).then(|| format!(",{},", langs.join(",")))
}

/// Where a version comes from, read from its quality tag and file name:
/// `Remux` (also Palantir's `(R)`/`(RM)`), `BluRay`, `WEB-DL`, `WEBRip`,
/// `WEB`, `HDTV`, `DVD` or `3D`. Other qualifiers (`(IMAX)`, sizes) are not
/// sources.
fn source_label(quality: Option<&str>, name: &str) -> Option<String> {
    let text = format!("{} {name}", quality.unwrap_or("")).to_ascii_lowercase();
    let tokens: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .filter(|t| !t.is_empty())
        .collect();
    let has = |t: &str| tokens.contains(&t);
    let found = if text.contains("remux") || text.contains("(r)") || text.contains("(rm)") {
        "Remux"
    } else if has("bluray") || has("blu-ray") || has("bdrip") || has("brrip") || has("bd") {
        "BluRay"
    } else if has("web-dl") || has("webdl") {
        "WEB-DL"
    } else if has("webrip") || has("web-rip") {
        "WEBRip"
    } else if has("web") {
        "WEB"
    } else if has("hdtv") {
        "HDTV"
    } else if has("dvdrip") || has("dvd") || has("dvd5") || has("dvd9") {
        "DVD"
    } else if text.contains("(3d)") || has("3d") {
        "3D"
    } else {
        return None;
    };
    Some(found.into())
}

/// Facets of `nzb_ids` read on `c`: the largest identified file of each.
fn compute(c: &Connection, nzb_ids: &[String]) -> Result<Vec<Facet>, StoreError> {
    let mut stmt = c.prepare_cached(
        "SELECT c.kind, COALESCE(c.tmdb_id, -c.tvdb_id), c.season, c.quality, c.audio,
                c.media_info_json, c.original_name,
                (SELECT SUM(size) FROM catalog_files WHERE nzb_id = ?1),
                (SELECT MAX(published_at) FROM catalog_files WHERE nzb_id = ?1),
                (SELECT MAX(COALESCE(match_status, 'confirmed') = 'confirmed')
                   FROM catalog_files WHERE nzb_id = ?1),
                COALESCE(c.worker_id,
                    (SELECT worker_id FROM local_publications WHERE nzb_id = ?1 LIMIT 1)),
                n.state
         FROM catalog_files c JOIN nzbs n ON n.id = c.nzb_id
         WHERE c.nzb_id = ?1 AND c.kind IS NOT NULL
           AND (c.tmdb_id IS NOT NULL OR c.tvdb_id IS NOT NULL)
         ORDER BY c.size DESC, c.id LIMIT 1",
    )?;
    let mut out = Vec::with_capacity(nzb_ids.len());
    for id in nzb_ids {
        let row = stmt
            .query_row([id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, Option<bool>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, String>(11)?,
                ))
            })
            .optional()?;
        let Some((
            kind,
            title_id,
            season,
            quality,
            audio,
            media_json,
            name,
            size,
            published,
            confirmed,
            worker,
            state,
        )) = row
        else {
            out.push(Facet::Gone(id.clone()));
            continue;
        };
        let attrs =
            media_attrs_with_quality(media_json.as_deref(), quality.as_deref(), Some(&name));
        out.push(Facet::Row {
            nzb_id: id.clone(),
            kind,
            title_id,
            season,
            resolution: attrs.resolution,
            source: source_label(quality.as_deref(), &name),
            hdr: attrs.hdr,
            video: attrs.video.as_deref().map(video_label),
            audio_langs: lang_list(audio.as_deref()),
            sub_langs: lang_list(attrs.subs.as_deref()),
            size: size.unwrap_or(0).max(0),
            published_at: published.unwrap_or(0),
            state,
            confirmed: confirmed.unwrap_or(false),
            worker_id: worker,
        });
    }
    Ok(out)
}

fn store_facets(c: &Connection, facets: &[Facet]) -> Result<(), StoreError> {
    let mut insert = c.prepare_cached(
        "INSERT OR REPLACE INTO cat.catalog_facets
            (nzb_id, kind, title_id, season, resolution, source, hdr, video, audio_langs,
             sub_langs, size, published_at, state, confirmed, worker_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
    )?;
    let mut delete = c.prepare_cached("DELETE FROM cat.catalog_facets WHERE nzb_id = ?1")?;
    for facet in facets {
        match facet {
            Facet::Row {
                nzb_id,
                kind,
                title_id,
                season,
                resolution,
                source,
                hdr,
                video,
                audio_langs,
                sub_langs,
                size,
                published_at,
                state,
                confirmed,
                worker_id,
            } => {
                insert.execute(params![
                    nzb_id,
                    kind,
                    title_id,
                    season,
                    resolution,
                    source,
                    hdr,
                    video,
                    audio_langs,
                    sub_langs,
                    size,
                    published_at,
                    state,
                    confirmed,
                    worker_id
                ])?;
            }
            Facet::Gone(nzb_id) => {
                delete.execute([nzb_id])?;
            }
        }
    }
    Ok(())
}

fn publication(state: &str, confirmed: bool, gate: bool) -> PublicationReview {
    PublicationReview {
        visible_in_api: confirmed && super::replica_tasks::nzb_state_visible(state, gate),
        verified: state == "verified",
        identification_confirmed: confirmed,
        unavailable: state == "unavailable",
    }
}

/// SQL of a version filter on `f` (`catalog_facets`) and its parameters.
struct Predicate {
    sql: String,
    params: Vec<Value>,
}

fn check_list(values: &[String]) -> Result<(), StoreError> {
    if values.len() > MAX_BROWSE_FILTER_VALUES
        || values
            .iter()
            .any(|v| v.is_empty() || v.len() > MAX_FILTER_TEXT)
    {
        return Err(StoreError::Invalid(
            "catalogue filter exceeds limits".into(),
        ));
    }
    Ok(())
}

fn validate(req: &CatalogBrowseRequest) -> Result<(), StoreError> {
    for list in [
        &req.resolutions,
        &req.sources,
        &req.hdr,
        &req.video_codecs,
        &req.audio_languages,
        &req.subtitle_languages,
    ] {
        check_list(list)?;
    }
    if req.genres.len() > MAX_BROWSE_FILTER_VALUES
        || req.page > 100_000
        || req
            .search
            .as_ref()
            .is_some_and(|s| s.len() > MAX_FILTER_TEXT)
    {
        return Err(StoreError::Invalid(
            "catalogue filter exceeds limits".into(),
        ));
    }
    Ok(())
}

/// States listed for a title: unavailable versions only when asked for.
fn scope(req: &CatalogBrowseRequest) -> &'static str {
    if req.review == Some(CatalogReviewFilter::Unavailable) {
        "f.state IN ('complete', 'verified', 'unavailable')"
    } else {
        "f.state IN ('complete', 'verified')"
    }
}

fn kind_sql(kind: LocalMediaKind) -> &'static str {
    match kind {
        LocalMediaKind::Movie => "movie",
        LocalMediaKind::Tv => "series",
    }
}

fn in_list(column: &str, values: &[String], p: &mut Vec<Value>) -> String {
    let marks = vec!["?"; values.len()].join(", ");
    p.extend(values.iter().map(|v| Value::Text(v.clone())));
    format!("{column} IN ({marks})")
}

/// The version filters of `req` (without the state scope).
fn version_predicate(req: &CatalogBrowseRequest, worker: &str, gate: bool) -> Predicate {
    let mut parts: Vec<String> = vec![];
    let mut p: Vec<Value> = vec![];
    if let Some(kind) = req.kind {
        parts.push(format!("f.kind = '{}'", kind_sql(kind)));
    }
    if !req.resolutions.is_empty() {
        parts.push(in_list("f.resolution", &req.resolutions, &mut p));
    }
    if !req.sources.is_empty() {
        parts.push(in_list("f.source", &req.sources, &mut p));
    }
    if !req.hdr.is_empty() {
        let sdr = req.hdr.iter().any(|h| h.eq_ignore_ascii_case("SDR"));
        let named: Vec<String> = req
            .hdr
            .iter()
            .filter(|h| !h.eq_ignore_ascii_case("SDR"))
            .cloned()
            .collect();
        let mut any = vec![];
        if !named.is_empty() {
            any.push(in_list("f.hdr", &named, &mut p));
        }
        if sdr {
            any.push("f.hdr IS NULL".into());
        }
        parts.push(format!("({})", any.join(" OR ")));
    }
    if !req.video_codecs.is_empty() {
        let codecs: Vec<String> = req.video_codecs.iter().map(|v| video_label(v)).collect();
        parts.push(in_list("f.video", &codecs, &mut p));
    }
    for (column, langs) in [
        ("f.audio_langs", &req.audio_languages),
        ("f.sub_langs", &req.subtitle_languages),
    ] {
        for lang in langs {
            parts.push(format!("{column} LIKE ? ESCAPE '\\'"));
            p.push(Value::Text(format!(
                "%,{},%",
                like_escape(&lang_code(lang))
            )));
        }
    }
    if let Some(min) = req.size_min {
        parts.push("f.size >= ?".into());
        p.push(Value::Integer(min.min(i64::MAX as u64) as i64));
    }
    if let Some(max) = req.size_max {
        parts.push("f.size <= ?".into());
        p.push(Value::Integer(max.min(i64::MAX as u64) as i64));
    }
    let visible = if gate {
        "(f.confirmed = 1 AND f.state = 'verified')"
    } else {
        "(f.confirmed = 1 AND f.state IN ('verified', 'complete'))"
    };
    match req.review {
        None => {}
        Some(CatalogReviewFilter::Visible) => parts.push(visible.into()),
        Some(CatalogReviewFilter::Pending) => {
            parts.push(format!("(f.state <> 'unavailable' AND NOT {visible})"))
        }
        Some(CatalogReviewFilter::Verified) => parts.push("f.state = 'verified'".into()),
        Some(CatalogReviewFilter::Unavailable) => parts.push("f.state = 'unavailable'".into()),
    }
    if req.mine {
        parts.push("f.worker_id = ?".into());
        p.push(Value::Text(worker.to_string()));
    }
    Predicate {
        sql: if parts.is_empty() {
            "1".into()
        } else {
            parts.join(" AND ")
        },
        params: p,
    }
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn order_by(sort: CatalogSort) -> &'static str {
    match sort {
        CatalogSort::Newest => "t.pub DESC",
        CatalogSort::Oldest => "t.first ASC",
        CatalogSort::Largest => "t.big DESC",
        CatalogSort::Smallest => "t.small ASC",
        CatalogSort::Title => "t.title IS NULL, t.title COLLATE NOCASE ASC",
        CatalogSort::Year => "t.year IS NULL, t.year DESC, t.pub DESC",
        CatalogSort::Versions => "t.total DESC, t.pub DESC",
    }
}

/// A version chosen for a page: its NZB and whether it passes the filters.
struct Chosen {
    nzb_id: String,
    matches: bool,
    worker_id: Option<String>,
}

fn kind_of(kind: &str) -> LocalMediaKind {
    if kind == "movie" {
        LocalMediaKind::Movie
    } else {
        LocalMediaKind::Tv
    }
}

/// The catalogue details of `nzb_id` (as `catalog-versions` gives them) and
/// how many catalogue files it has.
fn version_details(
    c: &Connection,
    nzb_id: &str,
    gate: bool,
) -> Result<Option<(CatalogVersion, u32)>, StoreError> {
    let mut stmt = c.prepare_cached(
        "SELECT COALESCE(tm.title, cm.title, p.title),
                COALESCE(tm.year, CAST(substr(cm.release_date, 1, 4) AS INTEGER)),
                c.season,
                (SELECT json_group_array(DISTINCT episode) FROM catalog_files WHERE nzb_id = ?1),
                CASE WHEN c.kind = 'series' AND json_valid(p.manifest_json)
                     THEN json_extract(p.manifest_json, '$[1].episodes') END,
                c.quality, c.audio, c.media_info_json, c.original_name,
                (SELECT SUM(size) FROM catalog_files WHERE nzb_id = ?1),
                (SELECT MAX(published_at) FROM catalog_files WHERE nzb_id = ?1),
                n.state,
                (SELECT MAX(COALESCE(match_status, 'confirmed') = 'confirmed')
                   FROM catalog_files WHERE nzb_id = ?1),
                (SELECT COUNT(*) FROM catalog_files WHERE nzb_id = ?1)
         FROM catalog_files c JOIN nzbs n ON n.id = c.nzb_id
         LEFT JOIN local_publications p ON p.nzb_id = c.nzb_id
         LEFT JOIN tmdb_meta tm ON tm.kind = c.kind AND tm.tmdb_id = c.tmdb_id AND tm.status = 'ok'
         LEFT JOIN content_meta cm ON cm.kind = c.kind AND cm.tmdb_id = c.tmdb_id
         WHERE c.nzb_id = ?1
         ORDER BY c.size DESC, c.id LIMIT 1",
    )?;
    Ok(stmt
        .query_row([nzb_id], |row| {
            let row_episodes: Option<String> = row.get(3)?;
            let local_episodes: Option<String> = row.get(4)?;
            let mut episodes: Vec<u32> = row_episodes
                .as_deref()
                .and_then(|j| serde_json::from_str::<Vec<Option<u32>>>(j).ok())
                .unwrap_or_default()
                .into_iter()
                .flatten()
                .collect();
            episodes.extend(
                local_episodes
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<Vec<u32>>(j).ok())
                    .unwrap_or_default(),
            );
            episodes.sort_unstable();
            episodes.dedup();
            let quality: Option<String> = row.get(5)?;
            let media_json: Option<String> = row.get(7)?;
            let name: String = row.get(8)?;
            let attrs =
                media_attrs_with_quality(media_json.as_deref(), quality.as_deref(), Some(&name));
            let media_info = media_json
                .as_deref()
                .and_then(super::media_json::parse)
                .map(|mut info| {
                    info.container_title.clear();
                    info
                });
            let state: String = row.get(11)?;
            let size: Option<i64> = row.get(9)?;
            let confirmed: Option<bool> = row.get(12)?;
            let files: i64 = row.get(13)?;
            Ok((
                CatalogVersion {
                    title: row.get(0)?,
                    year: row.get(1)?,
                    season: row.get(2)?,
                    episodes,
                    resolution: attrs.resolution,
                    quality,
                    quality_extra: attrs.quality_extra,
                    edition: attrs.edition,
                    hdr: attrs.hdr,
                    video: attrs.video,
                    audio: row.get(6)?,
                    audio_codecs: attrs.audio_codecs,
                    audio_channels: attrs.audio_channels,
                    subtitles: attrs.subs,
                    media_info,
                    size_bytes: size.unwrap_or(0).max(0) as u64,
                    published_at: row.get::<_, Option<i64>>(10)?.unwrap_or(0),
                    publication: publication(&state, confirmed.unwrap_or(false), gate),
                },
                files.max(0) as u32,
            ))
        })
        .optional()?)
}

/// Builds the listed versions of `chosen`, with a preview token each.
fn build_versions(
    c: &Connection,
    chosen: &[Chosen],
    worker: &str,
    gate: bool,
    token: &dyn Fn(&str) -> String,
) -> Result<Vec<CatalogBrowseVersion>, StoreError> {
    let mut out = Vec::with_capacity(chosen.len());
    for pick in chosen {
        if let Some((version, files)) = version_details(c, &pick.nzb_id, gate)? {
            out.push(CatalogBrowseVersion {
                version,
                preview: token(&pick.nzb_id),
                mine: pick.worker_id.as_deref() == Some(worker),
                matches: pick.matches,
                files,
            });
        }
    }
    Ok(out)
}

/// `title_id` of a title: its TMDB id, or minus its TVDB id without one.
fn title_id(tmdb: Option<u64>, tvdb: Option<u64>) -> Result<i64, StoreError> {
    let positive = |id: u64| {
        i64::try_from(id)
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| StoreError::Invalid("invalid catalogue identifier".into()))
    };
    match (tmdb, tvdb) {
        (Some(id), _) => positive(id),
        (None, Some(id)) => Ok(-positive(id)?),
        (None, None) => Err(StoreError::Invalid("incomplete catalogue identity".into())),
    }
}

fn ids_of(title_id: i64) -> (Option<u64>, Option<u64>) {
    if title_id >= 0 {
        (Some(title_id as u64), None)
    } else {
        (None, Some(title_id.unsigned_abs()))
    }
}

impl Store {
    /// Indexes the next `n` catalogue files (by id) into `catalog_facets`;
    /// `None` once every file has been seen.
    pub fn fill_catalog_facets_step(&self, n: i64) -> Result<Option<usize>, StoreError> {
        let (after, ready): (Option<i64>, bool) = self.conn.lock().unwrap().query_row(
            "SELECT last_id, ready FROM cat.catalog_facets_progress WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if ready {
            return Ok(None);
        }
        let start = after.map_or(Some(i64::MIN), |id| id.checked_add(1));
        let (end, nzbs, facets) = {
            let c = self.read();
            let (end, nzbs): (Option<i64>, Vec<String>) = {
                let mut stmt = c.prepare_cached(
                    "SELECT id, nzb_id FROM cat.catalog_files WHERE id >= ?1 ORDER BY id LIMIT ?2",
                )?;
                let rows = stmt
                    .query_map(params![start, n.max(1)], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let end = rows.last().map(|(id, _)| *id);
                let mut nzbs: Vec<String> = rows.into_iter().map(|(_, nzb)| nzb).collect();
                nzbs.sort_unstable();
                nzbs.dedup();
                (end, nzbs)
            };
            let facets = compute(&c, &nzbs)?;
            (end, nzbs, facets)
        };
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        match end {
            Some(end) => {
                store_facets(&tx, &facets)?;
                tx.execute(
                    "UPDATE cat.catalog_facets_progress SET last_id = ?1 WHERE id = 1",
                    [end],
                )?;
            }
            None => {
                tx.execute(
                    "UPDATE cat.catalog_facets_progress SET ready = 1 WHERE id = 1",
                    [],
                )?;
            }
        }
        tx.commit()?;
        Ok(Some(nzbs.len()))
    }

    /// Recomputes up to `n` NZBs queued by the writer triggers; how many.
    pub fn refresh_catalog_facets(&self, n: i64) -> Result<usize, StoreError> {
        let ids: Vec<String> = {
            let c = self.read();
            let mut stmt =
                c.prepare_cached("SELECT nzb_id FROM cat.catalog_facets_dirty LIMIT ?1")?;
            stmt.query_map([n.max(1)], |r| r.get(0))?
                .collect::<Result<_, _>>()?
        };
        if ids.is_empty() {
            return Ok(0);
        }
        let facets = compute(&self.read(), &ids)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        store_facets(&tx, &facets)?;
        {
            let mut done =
                tx.prepare_cached("DELETE FROM cat.catalog_facets_dirty WHERE nzb_id = ?1")?;
            for id in &ids {
                done.execute([id])?;
            }
        }
        tx.commit()?;
        Ok(ids.len())
    }

    /// One page of titles for the «Catálogo» tab of `worker`.
    pub fn uploader_catalog_browse(
        &self,
        worker: &str,
        req: &CatalogBrowseRequest,
        now: i64,
        token: &dyn Fn(&str) -> String,
    ) -> Result<CatalogBrowseResponse, StoreError> {
        validate(req)?;
        let size = match req.page_size {
            0 => MAX_BROWSE_PAGE_SIZE,
            n => n.min(MAX_BROWSE_PAGE_SIZE),
        } as i64;
        let c = self.read();
        let gate = omicron_available(&c, now)?;
        let filter = version_predicate(req, worker, gate);
        let scope = scope(req);
        let mut title_parts: Vec<String> = vec![];
        let mut title_params: Vec<Value> = vec![];
        if !req.genres.is_empty() {
            let marks = vec!["?"; req.genres.len()].join(", ");
            title_parts.push(format!(
                "EXISTS (SELECT 1 FROM content_genres g WHERE g.kind = t.kind
                         AND g.tmdb_id = t.title_id AND g.genre_id IN ({marks}))"
            ));
            title_params.extend(req.genres.iter().map(|&g| Value::Integer(g.into())));
        }
        if let Some(min) = req.year_min {
            title_parts.push("t.year >= ?".into());
            title_params.push(Value::Integer(min));
        }
        if let Some(max) = req.year_max {
            title_parts.push("t.year <= ?".into());
            title_params.push(Value::Integer(max));
        }
        if let Some(search) = req
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let imdb = search
                .strip_prefix("tt")
                .or_else(|| search.strip_prefix("TT"))
                .filter(|d| (1..=10).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()));
            match (imdb, search.parse::<i64>()) {
                // an IMDb id: the titles of the files that carry it
                (Some(digits), _) => {
                    title_parts.push(
                        "t.title_id IN (
                             SELECT CASE WHEN tmdb_id IS NOT NULL THEN tmdb_id ELSE -tvdb_id END
                             FROM cat.catalog_files
                             WHERE imdb_id = ? AND (tmdb_id IS NOT NULL OR tvdb_id IS NOT NULL))"
                            .into(),
                    );
                    title_params.push(Value::Text(format!("tt{digits}")));
                }
                // a TMDB id, or a title that is a number («1917», «300»)
                (None, Ok(id)) if id > 0 => {
                    title_parts.push("(t.title_id = ? OR t.title LIKE ? ESCAPE '\\')".into());
                    title_params.push(Value::Integer(id));
                    title_params.push(Value::Text(format!("%{}%", like_escape(search))));
                }
                _ => {
                    title_parts.push("t.title LIKE ? ESCAPE '\\'".into());
                    title_params.push(Value::Text(format!("%{}%", like_escape(search))));
                }
            }
        }
        let needs_total = req.versions.is_some() || req.sort == CatalogSort::Versions;
        match req.versions {
            Some(CatalogVersionsFilter::Single) => title_parts.push("t.total = 1".into()),
            Some(CatalogVersionsFilter::Multiple) => title_parts.push("t.total >= 2".into()),
            None => {}
        }
        let total_sql = if needs_total {
            format!(
                "(SELECT COUNT(*) FROM cat.catalog_facets f WHERE f.kind = v.kind
                   AND f.title_id = v.title_id AND {scope})"
            )
        } else {
            "0".into()
        };
        let title_where = if title_parts.is_empty() {
            "1".into()
        } else {
            title_parts.join(" AND ")
        };
        let sql = format!(
            "WITH v AS (
                 SELECT f.kind, f.title_id, MAX(f.published_at) AS pub,
                        MIN(f.published_at) AS first, MAX(f.size) AS big, MIN(f.size) AS small
                 FROM cat.catalog_facets f WHERE {scope} AND {filter}
                 GROUP BY f.kind, f.title_id
             ), t AS (
                 SELECT v.*, {total_sql} AS total,
                        COALESCE(tm.title, cm.title) AS title,
                        COALESCE(tm.year, CAST(substr(cm.release_date, 1, 4) AS INTEGER)) AS year,
                        tm.poster_path AS poster
                 FROM v
                 LEFT JOIN tmdb_meta tm ON tm.kind = v.kind AND tm.tmdb_id = v.title_id
                       AND tm.status = 'ok'
                 LEFT JOIN content_meta cm ON cm.kind = v.kind AND cm.tmdb_id = v.title_id
             )
             SELECT t.kind, t.title_id, t.title, t.year, t.poster, COUNT(*) OVER ()
             FROM t WHERE {title_where}
             ORDER BY {order}, t.kind, t.title_id
             LIMIT ? OFFSET ?",
            filter = filter.sql,
            order = order_by(req.sort),
        );
        let mut all: Vec<Value> = filter.params.clone();
        all.extend(title_params);
        all.push(Value::Integer(size));
        all.push(Value::Integer(i64::from(req.page) * size));
        let mut total: u64 = 0;
        type TitleRow = (String, i64, Option<String>, Option<i64>, Option<String>);
        let rows: Vec<TitleRow> = {
            let mut stmt = c.prepare(&sql)?;
            stmt.query_map(params_from_iter(all.iter()), |r| {
                total = r.get::<_, i64>(5)?.max(0) as u64;
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<Result<_, _>>()?
        };
        if rows.is_empty() && req.page > 0 {
            // Past the end: report the total all the same.
            total = self.uploader_catalog_count(&c, &sql, &all, size)?;
        }
        let keys = serde_json::to_string(
            &rows
                .iter()
                .map(|(k, id, ..)| (k.clone(), *id))
                .collect::<Vec<_>>(),
        )
        .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let (picks, counts) = pick_versions(&c, &keys, scope, &filter, BROWSE_VERSIONS_PER_TITLE)?;
        let mut genres = c.prepare_cached(
            "SELECT g.name_es FROM content_genres cg JOIN genres g ON g.id = cg.genre_id
             WHERE cg.kind = ?1 AND cg.tmdb_id = ?2 ORDER BY g.name_es",
        )?;
        let mut titles = Vec::with_capacity(rows.len());
        for (kind, id, title, year, poster) in rows {
            let key = (kind.clone(), id);
            let chosen = picks.get(&key).map(Vec::as_slice).unwrap_or(&[]);
            let versions = build_versions(&c, chosen, worker, gate, token)?;
            let (version_count, matching_count) = counts.get(&key).copied().unwrap_or((0, 0));
            let (tmdb_id, tvdb_id) = ids_of(id);
            let genre_names = genres
                .query_map(params![kind, id], |r| r.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            titles.push(CatalogTitle {
                kind: kind_of(&kind),
                tmdb_id,
                tvdb_id,
                title: title.or_else(|| versions.first().and_then(|v| v.version.title.clone())),
                year: year.or_else(|| versions.first().and_then(|v| v.version.year)),
                poster_path: poster,
                genres: genre_names,
                version_count,
                matching_count,
                versions,
            });
        }
        let has_more = (u64::from(req.page) + 1) * (size as u64) < total;
        Ok(CatalogBrowseResponse {
            titles,
            total,
            has_more,
        })
    }

    fn uploader_catalog_count(
        &self,
        c: &Connection,
        sql: &str,
        all: &[Value],
        _size: i64,
    ) -> Result<u64, StoreError> {
        let mut params: Vec<Value> = all.to_vec();
        let n = params.len();
        params[n - 2] = Value::Integer(1);
        params[n - 1] = Value::Integer(0);
        let mut stmt = c.prepare(sql)?;
        let mut rows = stmt.query(params_from_iter(params.iter()))?;
        Ok(match rows.next()? {
            Some(r) => r.get::<_, i64>(5)?.max(0) as u64,
            None => 0,
        })
    }

    /// Every version of one title, newest first, a page at a time.
    pub fn uploader_catalog_title_versions(
        &self,
        worker: &str,
        req: &CatalogTitleVersionsRequest,
        now: i64,
        token: &dyn Fn(&str) -> String,
    ) -> Result<CatalogTitleVersionsResponse, StoreError> {
        if req.offset > 100_000 || req.season.is_some_and(|s| s > 1000) {
            return Err(StoreError::Invalid("catalogue query exceeds limits".into()));
        }
        let id = title_id(req.tmdb_id, req.tvdb_id)?;
        let default = CatalogBrowseRequest::default();
        let filters = req.filters.as_ref().unwrap_or(&default);
        validate(filters)?;
        let c = self.read();
        let gate = omicron_available(&c, now)?;
        let filter = version_predicate(filters, worker, gate);
        let scope = scope(filters);
        let season = if req.season.is_some() {
            " AND f.season = ?"
        } else {
            ""
        };
        let sql = format!(
            "SELECT nzb_id, m, worker_id FROM (
                 SELECT f.nzb_id, f.worker_id, f.published_at, ({filter}) AS m
                 FROM cat.catalog_facets f
                 WHERE f.kind = ? AND f.title_id = ? AND {scope}{season}
             ) ORDER BY m DESC, published_at DESC, nzb_id LIMIT ? OFFSET ?",
            filter = filter.sql,
        );
        let mut all = filter.params.clone();
        all.push(Value::Text(kind_sql(req.kind).into()));
        all.push(Value::Integer(id));
        if let Some(season) = req.season {
            all.push(Value::Integer(season.into()));
        }
        all.push(Value::Integer(i64::from(TITLE_VERSIONS_PAGE) + 1));
        all.push(Value::Integer(req.offset.into()));
        let mut chosen: Vec<Chosen> = {
            let mut stmt = c.prepare(&sql)?;
            stmt.query_map(params_from_iter(all.iter()), |r| {
                Ok(Chosen {
                    nzb_id: r.get(0)?,
                    matches: r.get(1)?,
                    worker_id: r.get(2)?,
                })
            })?
            .collect::<Result<_, _>>()?
        };
        let has_more = chosen.len() > TITLE_VERSIONS_PAGE as usize;
        chosen.truncate(TITLE_VERSIONS_PAGE as usize);
        let versions = build_versions(&c, &chosen, worker, gate, token)?;
        Ok(CatalogTitleVersionsResponse { versions, has_more })
    }

    /// The values the filters of the tab can take.
    pub fn uploader_catalog_facets(&self) -> Result<CatalogFacetsResponse, StoreError> {
        let c = self.read();
        let scope = "f.state IN ('complete', 'verified')";
        let group = |column: &str| -> Result<Vec<CatalogFacetValue>, StoreError> {
            let mut stmt = c.prepare(&format!(
                "SELECT {column}, COUNT(*) FROM cat.catalog_facets f
                 WHERE {scope} AND {column} IS NOT NULL
                 GROUP BY {column} ORDER BY COUNT(*) DESC LIMIT 200"
            ))?;
            Ok(stmt
                .query_map([], |r| {
                    Ok(CatalogFacetValue {
                        value: r.get(0)?,
                        count: r.get::<_, i64>(1)?.max(0) as u64,
                    })
                })?
                .collect::<Result<_, _>>()?)
        };
        let resolutions = group("f.resolution")?;
        let sources = group("f.source")?;
        let mut hdr = group("f.hdr")?;
        let sdr: i64 = c.query_row(
            &format!("SELECT COUNT(*) FROM cat.catalog_facets f WHERE {scope} AND f.hdr IS NULL"),
            [],
            |r| r.get(0),
        )?;
        if sdr > 0 {
            hdr.push(CatalogFacetValue {
                value: "SDR".into(),
                count: sdr as u64,
            });
        }
        let video_codecs = group("f.video")?;
        let mut audio: HashMap<String, u64> = HashMap::new();
        let mut subs: HashMap<String, u64> = HashMap::new();
        let (versions, titles): (i64, i64) = {
            let mut stmt = c.prepare(&format!(
                "SELECT f.audio_langs, f.sub_langs FROM cat.catalog_facets f WHERE {scope}
                   AND (f.audio_langs IS NOT NULL OR f.sub_langs IS NOT NULL)"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                for (i, map) in [(0, &mut audio), (1, &mut subs)] {
                    if let Some(list) = r.get::<_, Option<String>>(i)? {
                        for lang in list.split(',').filter(|l| !l.is_empty()) {
                            *map.entry(lang.to_string()).or_default() += 1;
                        }
                    }
                }
            }
            c.query_row(
                &format!(
                    "SELECT COUNT(*), COUNT(DISTINCT f.kind || ':' || f.title_id)
                     FROM cat.catalog_facets f WHERE {scope}"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
        };
        let sorted = |map: HashMap<String, u64>| {
            let mut v: Vec<CatalogFacetValue> = map
                .into_iter()
                .map(|(value, count)| CatalogFacetValue { value, count })
                .collect();
            v.sort_by(|a, b| b.count.cmp(&a.count).then(a.value.cmp(&b.value)));
            v.truncate(200);
            v
        };
        let genres = {
            let mut stmt = c.prepare(&format!(
                "SELECT g.id, g.name_es, COUNT(*) FROM
                    (SELECT DISTINCT f.kind, f.title_id FROM cat.catalog_facets f WHERE {scope}) t
                 JOIN content_genres cg ON cg.kind = t.kind AND cg.tmdb_id = t.title_id
                 JOIN genres g ON g.id = cg.genre_id
                 GROUP BY g.id ORDER BY g.name_es"
            ))?;
            stmt.query_map([], |r| {
                Ok(CatalogGenreFacet {
                    id: r.get::<_, i64>(0)?.max(0) as u32,
                    name: r.get(1)?,
                    count: r.get::<_, i64>(2)?.max(0) as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        let (year_min, year_max): (Option<i64>, Option<i64>) = c.query_row(
            &format!(
                "SELECT MIN(tm.year), MAX(tm.year) FROM
                    (SELECT DISTINCT f.kind, f.title_id FROM cat.catalog_facets f WHERE {scope}) t
                 JOIN tmdb_meta tm ON tm.kind = t.kind AND tm.tmdb_id = t.title_id
                 WHERE tm.status = 'ok' AND tm.year > 1800"
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let complete: bool = c.query_row(
            "SELECT ready FROM cat.catalog_facets_progress WHERE id = 1",
            [],
            |r| r.get(0),
        )?;
        Ok(CatalogFacetsResponse {
            resolutions,
            sources,
            hdr,
            video_codecs,
            audio_languages: sorted(audio),
            subtitle_languages: sorted(subs),
            genres,
            year_min,
            year_max,
            versions: versions.max(0) as u64,
            titles: titles.max(0) as u64,
            complete,
        })
    }

    /// State and a display name of a version to watch, when it can be.
    pub fn uploader_catalog_preview(&self, nzb_id: &str) -> Result<Option<String>, StoreError> {
        let c = self.read();
        let row: Option<(String, Option<String>, Option<String>)> = c
            .query_row(
                "SELECT f.state, COALESCE(tm.title, cm.title), f.resolution
                 FROM cat.catalog_facets f
                 LEFT JOIN tmdb_meta tm ON tm.kind = f.kind AND tm.tmdb_id = f.title_id
                       AND tm.status = 'ok'
                 LEFT JOIN content_meta cm ON cm.kind = f.kind AND cm.tmdb_id = f.title_id
                 WHERE f.nzb_id = ?1",
                [nzb_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(match row {
            Some((state, title, resolution)) if state != "unavailable" && state != "partial" => {
                Some(
                    [title, resolution]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" "),
                )
            }
            _ => None,
        })
    }
}

/// For each title of `keys` (JSON `[[kind, title_id], …]`): its first
/// `per_title` versions (those passing `filter` first, then newest) and its
/// `(versions, matching)` counts.
#[allow(clippy::type_complexity)]
fn pick_versions(
    c: &Connection,
    keys: &str,
    scope: &str,
    filter: &Predicate,
    per_title: usize,
) -> Result<
    (
        HashMap<(String, i64), Vec<Chosen>>,
        HashMap<(String, i64), (u32, u32)>,
    ),
    StoreError,
> {
    let sql = format!(
        "SELECT nzb_id, kind, title_id, m, worker_id, rn, cnt, mc FROM (
             SELECT x.*, ROW_NUMBER() OVER (PARTITION BY kind, title_id
                        ORDER BY m DESC, published_at DESC, nzb_id) AS rn,
                    COUNT(*) OVER (PARTITION BY kind, title_id) AS cnt,
                    SUM(m) OVER (PARTITION BY kind, title_id) AS mc
             FROM (
                 SELECT f.nzb_id, f.kind, f.title_id, f.published_at, f.worker_id,
                        ({filter}) AS m
                 FROM json_each(?) j
                 JOIN cat.catalog_facets f ON f.kind = json_extract(j.value, '$[0]')
                      AND f.title_id = json_extract(j.value, '$[1]')
                 WHERE {scope}
             ) x
         ) WHERE rn <= ?",
        filter = filter.sql,
    );
    let mut all = filter.params.clone();
    all.push(Value::Text(keys.to_string()));
    all.push(Value::Integer(per_title as i64));
    let mut picks: HashMap<(String, i64), Vec<Chosen>> = HashMap::new();
    let mut counts = HashMap::new();
    let mut stmt = c.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(all.iter()))?;
    while let Some(r) = rows.next()? {
        let key: (String, i64) = (r.get(1)?, r.get(2)?);
        counts.insert(
            key.clone(),
            (
                r.get::<_, i64>(6)?.max(0) as u32,
                r.get::<_, i64>(7)?.max(0) as u32,
            ),
        );
        picks.entry(key).or_default().push(Chosen {
            nzb_id: r.get(0)?,
            matches: r.get(3)?,
            worker_id: r.get(4)?,
        });
    }
    Ok((picks, counts))
}

#[cfg(test)]
mod tests;
