//! Read-only catalog lookups for the open Newznab API (`crate::newznab`):
//! published NZBs by TMDB, TVDB or IMDb id (and season/episode) or by title.

use super::{Store, StoreError};
use crate::media::Kind;
use rusqlite::types::Value;

/// What to look for. Every field narrows the result; none returns the newest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicQuery {
    pub kind: Option<Kind>,
    pub tmdb_id: Option<i64>,
    /// TVDB series id: entries stored with it, and every entry of the TMDB
    /// title another entry links to it.
    pub tvdb_id: Option<i64>,
    /// IMDb id (`tt…`), matched the same way as `tvdb_id`.
    pub imdb_id: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// Case-insensitive substring of the TMDB title (or, for an entry
    /// without TMDB id, of its folder names).
    pub title: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

/// One published NZB with what it contains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicItem {
    pub nzb_id: String,
    pub kind: Kind,
    /// `None` for a title TMDB does not have (published by `tvdb_id`).
    pub tmdb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub imdb_id: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// Clean resolution label (`2160p`, `1080p`, `720p`, `SD`…) derived from
    /// container dimensions, else the catalog `quality` tag or filename.
    pub resolution: Option<String>,
    /// Non-resolution, non-HDR qualifiers preserved from the catalog `quality`
    /// column (e.g. `Remux`, `BDRip`, `(R)`), shown in the title without
    /// polluting the `resolution` attribute.
    pub quality_extra: Option<String>,
    /// Movie edition taken from the uploaded file name (`IMAX`,
    /// `Extended Edition`, `Director's Cut`…), shown in the title.
    pub edition: Option<String>,
    pub audio: Option<String>,
    pub size: i64,
    pub published_at: i64,
    /// From the TMDB cache, when already fetched; else from the imported
    /// catalog (see `meta_source`).
    pub title: Option<String>,
    pub year: Option<i64>,
    pub episode_name: Option<String>,
    /// Where `title`/`year` come from: `tmdb`, `catalog` when TMDB does
    /// not know the id (the catalog's own titles), or `folder` for an entry
    /// without TMDB id (the uploader's folder name). `None` = no data yet.
    pub meta_source: Option<String>,
    /// HDR formats, e.g. `DV HDR10+` (from the file's headers, else its name).
    pub hdr: Option<String>,
    /// Video codec, e.g. `h265`.
    pub video: Option<String>,
    /// Audio codecs of the tracks, in order and without repeats (`EAC3,AC3`).
    pub audio_codecs: Option<String>,
    /// Channel layout of the first audio track (`5.1`, `2.0`).
    pub audio_channels: Option<String>,
    /// Subtitle languages (`spa,eng`).
    pub subs: Option<String>,
}

/// What the public API tells about a file beyond its title.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MediaAttrs {
    /// Clean resolution label (`4320p`, `2160p`, `1080p`, `720p`, `SD`…)
    /// derived from container headers (`height`/`width`), else the catalog
    /// quality tag or filename — never polluted with HDR tags (`DV`, `HDR10+`)
    /// or edition qualifiers (`Remux`, `BDRip`, `(R)`).
    pub resolution: Option<String>,
    /// Non-resolution, non-HDR qualifiers preserved from the catalog `quality`
    /// column (e.g. `Remux`, `BDRip`, `(R)`).
    pub quality_extra: Option<String>,
    /// Edition named in the file name (`IMAX`, `Extended Edition`…), unless
    /// `quality_extra` already says it.
    pub edition: Option<String>,
    pub hdr: Option<String>,
    pub video: Option<String>,
    pub audio_codecs: Option<String>,
    /// Channel layout of the first audio track (`7.1`, `5.1`, `2.0`).
    pub audio_channels: Option<String>,
    pub subs: Option<String>,
}

/// Channel layout label for a channel count: `8` → `7.1`, `6` → `5.1`,
/// `2` → `2.0`, `1` → `1.0`; `None` for an unknown count.
fn channel_layout(channels: i64) -> Option<String> {
    match channels {
        1 => Some("1.0".into()),
        2 => Some("2.0".into()),
        3 => Some("2.1".into()),
        6 => Some("5.1".into()),
        7 => Some("6.1".into()),
        8 => Some("7.1".into()),
        _ => None,
    }
}

/// Channel layout written in a file name (`DDP5.1`, `AAC 2.0`, `7.1`).
fn channel_layout_in_name(lower: &str) -> Option<String> {
    let b = lower.as_bytes();
    for layout in ["7.1", "5.1", "2.0"] {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(layout) {
            let at = from + pos;
            let end = at + layout.len();
            // not inside a longer number (`15.1`, `v1.5.1`, `5.10`); a
            // following `.1080p` or `.x265` is fine
            let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
            let before_ok =
                at == 0 || !(digit(at - 1) || (b[at - 1] == b'.' && at >= 2 && digit(at - 2)));
            let after_ok = !digit(end);
            if before_ok && after_ok {
                return Some(layout.to_string());
            }
            from = at + 1;
        }
    }
    None
}

/// Resolution label from container video dimensions (`height`/`width`),
/// handling cinema aspect ratios (e.g. `3840x1600` is 2160p, `1920x800` is
/// 1080p).
fn resolution_from_dims(width: i64, height: i64) -> Option<String> {
    if width <= 0 && height <= 0 {
        return None;
    }
    let label = if height >= 4000 || width >= 7000 {
        "4320p"
    } else if height >= 2000 || width >= 3500 {
        "2160p"
    } else if height >= 1000 || width >= 1800 {
        "1080p"
    } else if height >= 680 || width >= 1200 {
        "720p"
    } else if height >= 540 {
        "576p"
    } else if height >= 400 {
        "480p"
    } else {
        "SD"
    };
    Some(label.to_string())
}

/// Extracts a clean resolution token from a catalog quality label or filename
/// (ignoring HDR/edition markers like `DV`, `HDR10+`, `(R)`). Explicit pixel
/// resolutions (`2160p`, `1080p`…) take priority over generic words (`SD`,
/// `HD`, `8K`) that can appear inside a title like `SD.Gundam.Force`.
fn resolution_from_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '+'))
        .filter(|t| !t.is_empty())
        .collect();
    // Priority 1: explicit pixel-height tokens (unambiguous even in filenames).
    for t in &tokens {
        match *t {
            "4320p" => return Some("4320p".into()),
            "2160p" => return Some("2160p".into()),
            "1080p" | "m1080p" | "1080i" => return Some("1080p".into()),
            "720p" | "m720p" => return Some("720p".into()),
            "576p" => return Some("576p".into()),
            "480p" => return Some("480p".into()),
            _ => {}
        }
    }
    // Priority 2: explicit format tokens.
    for t in &tokens {
        match *t {
            "4k" | "uhd" => return Some("2160p".into()),
            "fullhd" | "fhd" => return Some("1080p".into()),
            _ => {}
        }
    }
    // Priority 3: generic labels (only when no explicit resolution appeared).
    for t in &tokens {
        match *t {
            "8k" => return Some("4320p".into()),
            "sd" | "dvdrip" => return Some("SD".into()),
            "hd" => return Some("HD".into()),
            _ => {}
        }
    }
    None
}

fn is_resolution_or_hdr_token(tok: &str, has_dolby_vision: bool, has_hdr10_plus: bool) -> bool {
    matches!(
        tok,
        "4320p"
            | "8k"
            | "2160p"
            | "4k"
            | "uhd"
            | "1080p"
            | "m1080p"
            | "1080i"
            | "fullhd"
            | "fhd"
            | "720p"
            | "m720p"
            | "576p"
            | "480p"
            | "sd"
            | "hd"
            | "dv"
            | "dovi"
            | "hdr10+"
            | "hdr10plus"
            | "hdr10"
            | "hlg"
            | "hdr"
            | "pq"
    ) || (has_dolby_vision && matches!(tok, "dolby" | "vision"))
        || (has_hdr10_plus && tok == "plus")
}

/// Preserves non-resolution, non-HDR qualifiers from the catalog's `quality`
/// column (such as `Remux`, `BDRip`, `WEB-DL`, `(R)`) so switching to probed
/// video dimensions does not drop catalog qualifiers from `<title>`.
fn quality_extra_from(quality: Option<&str>, resolved_resolution: Option<&str>) -> Option<String> {
    let raw = quality?.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let has_dolby_vision = lower.contains("dolby vision");
    let has_hdr10_plus = lower.contains("hdr10 plus");
    let mut kept: Vec<String> = Vec::new();
    for word in raw.split_whitespace() {
        let parts: Vec<&str> = word
            .split('-')
            .filter(|part| {
                let norm = part
                    .trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '+'))
                    .to_ascii_lowercase();
                !norm.is_empty()
                    && !is_resolution_or_hdr_token(&norm, has_dolby_vision, has_hdr10_plus)
            })
            .collect();
        if !parts.is_empty() {
            kept.push(parts.join("-"));
        }
    }
    if kept.is_empty() {
        return None;
    }
    let extra = kept.join(" ");
    if resolved_resolution.is_some_and(|r| r.eq_ignore_ascii_case(&extra)) {
        return None;
    }
    Some(extra)
}

/// The edition named in the file name (see `reborn_media::parse::movie_edition`),
/// dropped when the catalog qualifiers already carry it so the title never
/// says `IMAX IMAX`.
fn edition_from(name: Option<&str>, quality_extra: Option<&str>) -> Option<String> {
    let edition = reborn_media::parse::movie_edition(name?);
    if edition.is_empty() {
        return None;
    }
    let key = edition
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let already = quality_extra.is_some_and(|e| {
        e.split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
            .any(|w| w.to_ascii_lowercase() == key)
    });
    (!already).then_some(edition)
}

fn resolution_label_from(
    info: Option<&reborn_protocol::FileMediaInfo>,
    quality: Option<&str>,
    name: Option<&str>,
) -> Option<String> {
    if let Some(m) = info
        && let Some(r) = resolution_from_dims(m.width, m.height)
    {
        return Some(r);
    }
    if let Some(q) = quality
        && let Some(r) = resolution_from_text(q)
    {
        return Some(r);
    }
    if let Some(n) = name
        && let Some(r) = resolution_from_text(n)
    {
        return Some(r);
    }
    // Preserve an unrecognized non-HDR quality string verbatim, but never let
    // pure HDR labels (`DV`, `DV HDR10+`, `HDR10`) masquerade as resolution.
    quality
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .and_then(|q| {
            if extract_hdr_tags(q).is_some() {
                None
            } else {
                Some(q.to_string())
            }
        })
}

/// Clean resolution for the public API: prefers real video dimensions from
/// `media_info`, then explicit resolution tags in `quality`, then in the
/// original filename, and finally falls back to a trimmed non-HDR `quality`.
pub fn resolution_label(
    media_info_json: Option<&str>,
    quality: Option<&str>,
    name: Option<&str>,
) -> Option<String> {
    let info = media_info_json.and_then(super::media_json::parse);
    resolution_label_from(info.as_ref(), quality, name)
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
    media_attrs_with_quality(media_info_json, None, name)
}

/// Like [`media_attrs`], also considering the catalog's `quality` column so
/// HDR-only catalog labels (`DV HDR10+`, `DV`, `4K HDR10`) are split cleanly
/// into `resolution` + `hdr` without duplicating tokens or misclassifying UHD.
pub fn media_attrs_with_quality(
    media_info_json: Option<&str>,
    quality: Option<&str>,
    name: Option<&str>,
) -> MediaAttrs {
    let info = media_info_json.and_then(super::media_json::parse);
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
                // `ddp5`, `aac2` (from `DDP5.1`, `AAC2.0`): the codec with its
                // channels glued on; exact names (`ac3`, `mp3`) are tried first
                let bare = t.trim_end_matches(|c: char| c.is_ascii_digit());
                let t = if matches!(*t, "ac3" | "eac3" | "mp3") || bare.len() < 3 {
                    *t
                } else {
                    bare
                };
                let c = match t {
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
    let audio_channels = info
        .as_ref()
        .and_then(|m| m.audio.first())
        .and_then(|a| channel_layout(a.channels))
        .or_else(|| channel_layout_in_name(&lower));
    let subs = info.as_ref().and_then(|m| {
        joined(
            m.subtitles
                .iter()
                .map(|s| s.language.to_ascii_lowercase())
                .filter(|l| l != "und"),
        )
    });
    let resolution = resolution_label_from(info.as_ref(), quality, name);
    let quality_extra = quality_extra_from(quality, resolution.as_deref());
    let edition = edition_from(name, quality_extra.as_deref());
    MediaAttrs {
        resolution,
        quality_extra,
        edition,
        hdr: hdr_label_from(info.as_ref(), quality, name),
        video,
        audio_codecs,
        audio_channels,
        subs,
    }
}

fn collect_hdr_flags(
    text: &str,
    dv: &mut bool,
    hdr10plus: &mut bool,
    hdr10: &mut bool,
    hlg: &mut bool,
    generic: &mut bool,
) {
    let lower = text.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '+'))
        .filter(|t| !t.is_empty())
        .collect();
    let has = |t: &str| tokens.contains(&t);
    if has("dv") || has("dovi") || lower.contains("dolby vision") {
        *dv = true;
    }
    if has("hdr10+")
        || has("hdr10plus")
        || lower.contains("hdr10 plus")
        || lower.contains("hdr10+")
        || lower.contains("2094")
    {
        *hdr10plus = true;
    } else if has("hdr10") || lower.contains("smpte st 2086") {
        *hdr10 = true;
    }
    if has("hlg") {
        *hlg = true;
    }
    if has("hdr") || has("pq") {
        *generic = true;
    }
}

fn format_hdr_flags(
    dv: bool,
    hdr10plus: bool,
    hdr10: bool,
    hlg: bool,
    generic: bool,
) -> Option<String> {
    let mut out = Vec::new();
    if dv {
        out.push("DV");
    }
    if hdr10plus {
        out.push("HDR10+");
    } else if hdr10 {
        out.push("HDR10");
    }
    if hlg {
        out.push("HLG");
    }
    if out.is_empty() && generic {
        out.push("HDR");
    }
    (!out.is_empty()).then(|| out.join(" "))
}

fn extract_hdr_tags(text: &str) -> Option<String> {
    let (mut dv, mut hdr10plus, mut hdr10, mut hlg, mut generic) =
        (false, false, false, false, false);
    collect_hdr_flags(
        text,
        &mut dv,
        &mut hdr10plus,
        &mut hdr10,
        &mut hlg,
        &mut generic,
    );
    format_hdr_flags(dv, hdr10plus, hdr10, hlg, generic)
}

/// HDR label of a file: its header `hdr_format` when known, else the tags in
/// its name. Strongest first: `DV`, `HDR10+` (or `HDR10`), `HLG`, else `HDR`.
pub fn hdr_label(media_info_json: Option<&str>, name: Option<&str>) -> Option<String> {
    hdr_label_with_quality(media_info_json, None, name)
}

fn hdr_label_from(
    info: Option<&reborn_protocol::FileMediaInfo>,
    quality: Option<&str>,
    name: Option<&str>,
) -> Option<String> {
    let header = info.map(|m| m.hdr_format.trim()).filter(|h| !h.is_empty());
    // When container headers explicitly report SDR, trust the probed stream
    // over catalog labels or filenames.
    if header.is_some_and(|h| h.eq_ignore_ascii_case("sdr")) {
        return None;
    }
    let (mut dv, mut hdr10plus, mut hdr10, mut hlg, mut generic) =
        (false, false, false, false, false);
    if let Some(h) = header {
        collect_hdr_flags(
            h,
            &mut dv,
            &mut hdr10plus,
            &mut hdr10,
            &mut hlg,
            &mut generic,
        );
    }
    if let Some(q) = quality {
        collect_hdr_flags(
            q,
            &mut dv,
            &mut hdr10plus,
            &mut hdr10,
            &mut hlg,
            &mut generic,
        );
    }
    // Only fall back to the filename when container headers had no hdr_format
    // (preserving original hdr_label behavior when headers are non-empty).
    if header.is_none()
        && !dv
        && !hdr10plus
        && !hdr10
        && !hlg
        && !generic
        && let Some(n) = name
    {
        collect_hdr_flags(
            n,
            &mut dv,
            &mut hdr10plus,
            &mut hdr10,
            &mut hlg,
            &mut generic,
        );
    }
    format_hdr_flags(dv, hdr10plus, hdr10, hlg, generic)
}

/// HDR label combining header `hdr_format`, catalog `quality` (when it carries
/// HDR tags like `DV HDR10+` that a container header probe missed), and
/// filename fallback. Strongest first, deduplicated: `DV`, `HDR10+` (or
/// `HDR10`), `HLG`, else `HDR`.
pub fn hdr_label_with_quality(
    media_info_json: Option<&str>,
    quality: Option<&str>,
    name: Option<&str>,
) -> Option<String> {
    let info = media_info_json.and_then(super::media_json::parse);
    hdr_label_from(info.as_ref(), quality, name)
}

/// Title and year of an entry without TMDB id from the uploader's top
/// folder (`Superman (1941) [tvdbid=102621]` → `Superman`, 1941).
fn folder_title(path_json: Option<&str>) -> Option<(String, Option<i64>)> {
    let path: Vec<String> = serde_json::from_str(path_json?).ok()?;
    let top = path.first()?;
    let (t, y) = reborn_media::parse::detect_clean_title_and_year(top);
    let t = t.trim();
    (!t.is_empty()).then(|| (t.to_string(), y.parse().ok().filter(|y: &i64| *y > 0)))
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
    /// Only usable NZBs (`complete`/`verified`) identified by TMDB or TVDB id
    /// are listed. Several ids in one query match any of them.
    pub fn public_search(
        &self,
        q: &PublicQuery,
        now: i64,
    ) -> Result<(Vec<PublicItem>, i64), StoreError> {
        // With a TVDB or IMDb id the matching rows are picked by id through
        // their own indexes (`c.id IN (…)`), and the outer kind/season/episode
        // tests are kept off the indexes (`+c.…`): otherwise SQLite walks
        // every entry of the kind (all series) for each search, which in
        // production took minutes and held the store (0.1.46).
        let by_ids = q.tvdb_id.is_some() || q.imdb_id.is_some();
        let p = if by_ids { "+" } else { "" };
        let mut filters: Vec<String> = vec![
            "(c.tmdb_id IS NOT NULL OR c.tvdb_id IS NOT NULL)".into(),
            format!("{p}c.kind IS NOT NULL"),
            "COALESCE(c.match_status, 'confirmed') = 'confirmed'".into(),
        ];
        let mut args: Vec<Value> = vec![];
        if let Some(k) = q.kind {
            filters.push(format!("{p}c.kind = ?"));
            args.push(Value::Text(k.as_str().into()));
        }
        if by_ids {
            // any of the ids asked; an entry linking a TVDB/IMDb id to a
            // TMDB title makes every entry of that title match it
            let mut parts: Vec<&str> = vec![];
            if let Some(id) = q.tmdb_id {
                // `catalog_kind` starts with the kind
                match q.kind {
                    Some(k) => {
                        parts.push("SELECT id FROM catalog_files WHERE kind = ? AND tmdb_id = ?");
                        args.push(Value::Text(k.as_str().into()));
                    }
                    None => parts.push(
                        "SELECT id FROM catalog_files WHERE kind IN ('movie','series') AND tmdb_id = ?",
                    ),
                }
                args.push(Value::Integer(id));
            }
            if let Some(id) = q.tvdb_id {
                parts.push("SELECT id FROM catalog_files WHERE tvdb_id = ?");
                parts.push(
                    "SELECT y.id FROM catalog_files y WHERE (y.kind, y.tmdb_id) IN
                        (SELECT x.kind, x.tmdb_id FROM catalog_files x
                          WHERE x.tvdb_id = ? AND x.tmdb_id IS NOT NULL)",
                );
                args.push(Value::Integer(id));
                args.push(Value::Integer(id));
            }
            if let Some(id) = q.imdb_id.as_deref() {
                parts.push("SELECT id FROM catalog_files WHERE imdb_id = ?");
                parts.push(
                    "SELECT y.id FROM catalog_files y WHERE (y.kind, y.tmdb_id) IN
                        (SELECT x.kind, x.tmdb_id FROM catalog_files x
                          WHERE x.imdb_id = ? AND x.tmdb_id IS NOT NULL)",
                );
                args.push(Value::Text(id.into()));
                args.push(Value::Text(id.into()));
            }
            filters.push(format!("c.id IN ({})", parts.join(" UNION ALL ")));
        } else if let Some(id) = q.tmdb_id {
            filters.push("c.tmdb_id = ?".into());
            args.push(Value::Integer(id));
        }
        if let Some(s) = q.season {
            filters.push(format!("{p}c.season = ?"));
            args.push(Value::Integer(s));
        }
        if let Some(e) = q.episode {
            filters.push(format!("{p}c.episode = ?"));
            args.push(Value::Integer(e));
        }
        let c = self.read();
        let mut candidate_filter = "";
        let mut candidate_args = Vec::new();
        if let Some(t) = q.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            let pattern = like_escape(t);
            // The search index only narrows the rows considered. Keep the
            // original LIKE predicates below as the authority for matches.
            // External-id queries already have selective id indexes and do
            // not need the additional candidate lookup.
            if !by_ids
                && q.tmdb_id.is_none()
                && let Some(match_query) = super::catalog_search::candidates(&c, Some(t))?
            {
                candidate_filter = "AND c.id IN (
                    SELECT rowid FROM cat.catalog_file_search WHERE catalog_file_search MATCH ?
                    UNION
                    SELECT cf.id FROM tmdb_meta tm
                    CROSS JOIN catalog_files cf ON cf.kind = tm.kind AND cf.tmdb_id = tm.tmdb_id
                    WHERE tm.status = 'ok' AND tm.title LIKE ? ESCAPE '\\'
                    UNION
                    SELECT cf.id FROM content_meta cm
                    CROSS JOIN catalog_files cf ON cf.kind = cm.kind AND cf.tmdb_id = cm.tmdb_id
                    WHERE cm.title LIKE ? ESCAPE '\\'
                )";
                candidate_args = vec![
                    Value::Text(match_query),
                    Value::Text(pattern.clone()),
                    Value::Text(pattern.clone()),
                ];
            }
            filters.push(
                "(COALESCE(m.title, cm.title) LIKE ? ESCAPE '\\'
                  OR (c.tmdb_id IS NULL AND c.original_path_json LIKE ? ESCAPE '\\'))"
                    .into(),
            );
            args.push(Value::Text(pattern.clone()));
            args.push(Value::Text(pattern));
        }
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
             WHERE {filter} {candidate_filter}"
        );
        let matching_args: Vec<_> = args.iter().chain(&candidate_args).collect();
        let total: i64 = c.query_row(
            &format!("SELECT COUNT(DISTINCT c.nzb_id) {matching}"),
            rusqlite::params_from_iter(matching_args),
            |r| r.get(0),
        )?;
        // The page is picked from NZB ids and dates alone, and only those NZBs
        // are then joined with their metadata: sorting the whole catalog with
        // every column (media JSON included) took about a minute per deep page
        // in production and held the store for all of it.
        let mut page = args.clone();
        page.extend(candidate_args);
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
                    CASE WHEN m.title IS NOT NULL THEN 'tmdb' WHEN cm.title IS NOT NULL THEN 'catalog' END,
                    MAX(c.tvdb_id), MAX(c.imdb_id), MAX(c.original_path_json)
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
                let raw_quality: Option<String> = r.get(5)?;
                let media_json: Option<String> = r.get(12)?;
                let orig_name: Option<String> = r.get(13)?;
                let tmdb_id: Option<i64> = r.get(2)?;
                let mut title: Option<String> = r.get(9)?;
                let mut year: Option<i64> = r.get(10)?;
                let mut meta_source: Option<String> = r.get(14)?;
                if tmdb_id.is_none() && title.is_none() {
                    let path: Option<String> = r.get(17)?;
                    if let Some((t, y)) = folder_title(path.as_deref()) {
                        title = Some(t);
                        year = y;
                        meta_source = Some("folder".into());
                    }
                }
                let media = media_attrs_with_quality(
                    media_json.as_deref(),
                    raw_quality.as_deref(),
                    orig_name.as_deref(),
                );
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    PublicItem {
                        nzb_id: String::new(),
                        kind: Kind::Movie,
                        tmdb_id,
                        tvdb_id: r.get(15)?,
                        imdb_id: r.get(16)?,
                        season: r.get(3)?,
                        episode: r.get(4)?,
                        resolution: media.resolution,
                        quality_extra: media.quality_extra,
                        edition: media.edition,
                        audio: r.get(6)?,
                        size: r.get(7)?,
                        published_at: r.get(8)?,
                        title,
                        year,
                        episode_name: r.get(11)?,
                        meta_source,
                        hdr: media.hdr,
                        video: media.video,
                        audio_codecs: media.audio_codecs,
                        audio_channels: media.audio_channels,
                        subs: media.subs,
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

#[cfg(test)]
mod tests {
    use super::folder_title;

    #[test]
    fn title_from_the_uploaders_top_folder() {
        assert_eq!(
            folder_title(Some(
                r#"["Superman (1941) [tvdbid=102621]","Temporada 1 1080p"]"#
            )),
            Some(("Superman".to_string(), Some(1941)))
        );
        assert_eq!(folder_title(Some("[]")), None);
        assert_eq!(folder_title(None), None);
        assert_eq!(folder_title(Some("not json")), None);
    }
}
