//! Open, read-only Newznab-compatible API over the published catalog
//! (`GET /api`), so existing Usenet tools and player add-ons can find NZBs
//! by TMDB, TVDB or IMDb id, season and episode. Every request needs an API key
//! (`apikey`, one per service, made in the admin panel; see
//! [`crate::public_keys`]); the download links of the results carry it.
//!
//! Functions: `t=caps`, `t=search` (`q`), `t=movie` (`tmdbid`, `imdbid`,
//! `q`), `t=tvsearch` (`tmdbid`, `tvdbid`, `imdbid`, `season`, `ep`, `q`) and
//! `t=get` (`id`). Several ids in one search match any of them. Common:
//! `cat`, `limit` (max [`MAX_LIMIT`]), `offset`.

use crate::media::Kind;
use crate::store::{PublicItem, PublicQuery};
use std::collections::HashMap;
use std::fmt::Write;

pub const MAX_LIMIT: i64 = 100;

pub const CAT_MOVIES: u32 = 2000;
pub const CAT_TV: u32 = 5000;

/// Newznab error codes used here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NzError {
    MissingParameter(&'static str),
    IncorrectParameter(&'static str),
    NoSuchFunction,
    NoSuchItem,
    IncorrectCredentials,
    AccountSuspended,
    InsufficientPrivileges,
    RequestLimit,
    DownloadLimit,
}

impl NzError {
    fn code(&self) -> u32 {
        match self {
            NzError::MissingParameter(_) => 200,
            NzError::IncorrectParameter(_) => 201,
            NzError::NoSuchFunction => 202,
            NzError::NoSuchItem => 300,
            NzError::IncorrectCredentials => 100,
            NzError::AccountSuspended => 101,
            NzError::InsufficientPrivileges => 102,
            NzError::RequestLimit => 500,
            NzError::DownloadLimit => 501,
        }
    }

    fn description(&self) -> String {
        match self {
            NzError::MissingParameter(p) => format!("Missing parameter ({p})"),
            NzError::IncorrectParameter(p) => format!("Incorrect parameter ({p})"),
            NzError::NoSuchFunction => "No such function".into(),
            NzError::NoSuchItem => "No such item".into(),
            NzError::IncorrectCredentials => "Incorrect user credentials".into(),
            NzError::AccountSuspended => "Account suspended".into(),
            NzError::InsufficientPrivileges => "Insufficient privileges/not authorized".into(),
            NzError::RequestLimit => "Request limit reached".into(),
            NzError::DownloadLimit => "Download limit reached".into(),
        }
    }

    pub fn to_xml(&self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"{}\" description=\"{}\"/>\n",
            self.code(),
            esc(&self.description())
        )
    }
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Caps,
    Search {
        query: PublicQuery,
        /// Newznab categories to keep (empty = all).
        cats: Vec<u32>,
    },
    Get {
        id: String,
    },
}

fn param<'a>(p: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    p.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
}

fn number(
    p: &HashMap<String, String>,
    name: &'static str,
    max: i64,
) -> Result<Option<i64>, NzError> {
    match param(p, name) {
        None => Ok(None),
        Some(v) => v
            .parse::<i64>()
            .ok()
            .filter(|n| (0..=max).contains(n))
            .map(Some)
            .ok_or(NzError::IncorrectParameter(name)),
    }
}

/// `tt0077094` / `0077094` → `tt0077094`.
fn imdb(p: &HashMap<String, String>) -> Result<Option<String>, NzError> {
    match param(p, "imdbid") {
        None => Ok(None),
        Some(v) => {
            let digits = v.strip_prefix("tt").unwrap_or(v);
            if (1..=10).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
                Ok(Some(format!("tt{digits}")))
            } else {
                Err(NzError::IncorrectParameter("imdbid"))
            }
        }
    }
}

/// `S01` / `1` → 1; `ep` may also be `E02` / `2`.
fn season_or_episode(
    p: &HashMap<String, String>,
    name: &'static str,
    max: i64,
) -> Result<Option<i64>, NzError> {
    match param(p, name) {
        None => Ok(None),
        Some(v) => v
            .trim_start_matches(['s', 'S', 'e', 'E'])
            .parse::<i64>()
            .ok()
            .filter(|n| (0..=max).contains(n))
            .map(Some)
            .ok_or(NzError::IncorrectParameter(name)),
    }
}

/// Parses the query string of `GET /api`.
pub fn parse(p: &HashMap<String, String>) -> Result<Request, NzError> {
    let t = param(p, "t").ok_or(NzError::MissingParameter("t"))?;
    let base = || -> Result<(PublicQuery, Vec<u32>), NzError> {
        let limit = number(p, "limit", i64::MAX)?
            .unwrap_or(MAX_LIMIT)
            .min(MAX_LIMIT);
        let offset = number(p, "offset", 1_000_000)?.unwrap_or(0);
        let cats = match param(p, "cat") {
            None => vec![],
            Some(v) => v
                .split(',')
                .map(|c| c.trim().parse::<u32>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| NzError::IncorrectParameter("cat"))?,
        };
        let title = param(p, "q").map(|q| q.chars().take(100).collect());
        Ok((
            PublicQuery {
                title,
                limit,
                offset,
                ..Default::default()
            },
            cats,
        ))
    };
    match t {
        "caps" => Ok(Request::Caps),
        "search" => {
            let (query, cats) = base()?;
            Ok(Request::Search { query, cats })
        }
        "movie" => {
            let (mut query, cats) = base()?;
            query.kind = Some(Kind::Movie);
            query.tmdb_id = number(p, "tmdbid", 99_999_999)?;
            query.imdb_id = imdb(p)?;
            Ok(Request::Search { query, cats })
        }
        "tvsearch" | "tv" => {
            let (mut query, cats) = base()?;
            query.kind = Some(Kind::Series);
            query.tmdb_id = number(p, "tmdbid", 99_999_999)?;
            query.tvdb_id = number(p, "tvdbid", 999_999_999)?;
            query.imdb_id = imdb(p)?;
            query.season = season_or_episode(p, "season", 999)?;
            query.episode = season_or_episode(p, "ep", 9_999)?;
            Ok(Request::Search { query, cats })
        }
        "get" => {
            let id = param(p, "id").ok_or(NzError::MissingParameter("id"))?;
            // NZB ids are ours: base32 lowercase.
            if id.len() > 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
            {
                return Err(NzError::NoSuchItem);
            }
            Ok(Request::Get { id: id.into() })
        }
        _ => Err(NzError::NoSuchFunction),
    }
}

/// True when a query that only uses ids we don't index (tvrage, tvmaze,
/// trakt, or `tvdbid` in a movie search) must return nothing rather than the
/// newest items.
pub fn asks_unsupported_id(p: &HashMap<String, String>) -> bool {
    let has = |k: &str| param(p, k).is_some();
    let tv = matches!(param(p, "t"), Some("tvsearch" | "tv"));
    let ours = has("tmdbid") || has("q") || has("imdbid") || (tv && has("tvdbid"));
    !ours
        && ["tvdbid", "rid", "tvmazeid", "traktid"]
            .iter()
            .any(|k| has(k))
}

/// Parameters a search is logged with, values included.
const LOGGED_PARAMS: [&str; 13] = [
    "t", "q", "tmdbid", "tvdbid", "imdbid", "rid", "tvmazeid", "traktid", "season", "ep", "cat",
    "limit", "offset",
];

/// What a search asked, for the log: the known parameters with their
/// values (clipped), then the names alone of any other parameter. Never the
/// key (`apikey`) or any value it does not know.
pub fn search_log_line(p: &HashMap<String, String>) -> String {
    let mut out = String::new();
    for k in LOGGED_PARAMS {
        if let Some(v) = param(p, k) {
            let v: String = v.chars().take(100).collect();
            let _ = write!(out, "{}{k}={v:?}", if out.is_empty() { "" } else { " " });
        }
    }
    let mut others: Vec<&str> = p
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "apikey" && !LOGGED_PARAMS.contains(k))
        .collect();
    if !others.is_empty() {
        others.sort_unstable();
        let names: Vec<String> = others
            .iter()
            .take(10)
            .map(|k| k.chars().take(32).filter(|c| !c.is_control()).collect())
            .collect();
        let _ = write!(
            out,
            "{}other={}",
            if out.is_empty() { "" } else { " " },
            names.join(",")
        );
    }
    out
}

/// Newznab sub-category from our quality label.
pub fn categories(kind: Kind, quality: Option<&str>) -> [u32; 2] {
    let base = match kind {
        Kind::Movie => CAT_MOVIES,
        Kind::Series => CAT_TV,
    };
    let q = quality.unwrap_or("").to_ascii_lowercase();
    let sub = if q.contains("4k")
        || q.contains("2160")
        || q.contains("uhd")
        || q.contains("8k")
        || q.contains("4320")
    {
        45
    } else if q.contains("sd") || q.contains("480") || q.contains("576") {
        30
    } else if q.is_empty() {
        0
    } else {
        40
    };
    [base, base + sub]
}

fn category_label(cat: u32) -> &'static str {
    match cat {
        2000 => "Movies",
        2030 => "Movies > SD",
        2040 => "Movies > HD",
        2045 => "Movies > UHD",
        5000 => "TV",
        5030 => "TV > SD",
        5040 => "TV > HD",
        5045 => "TV > UHD",
        _ => "Other",
    }
}

/// Newznab category pair for a published item. When no resolution could be
/// determined but the item carries HDR tags (e.g. a catalog `DV` entry without
/// `media_info`), classify it as UHD so clients requesting sub-categories
/// (Radarr/Sonarr) still match it.
pub fn item_categories(item: &PublicItem) -> [u32; 2] {
    let [parent, sub] = categories(item.kind, item.resolution.as_deref());
    if sub == parent && item.hdr.as_deref().is_some_and(|h| !h.trim().is_empty()) {
        [parent, parent + 45]
    } else {
        [parent, sub]
    }
}

/// Keeps the items in any of `cats` (a parent category matches its subs).
pub fn matches_cats(item: &PublicItem, cats: &[u32]) -> bool {
    if cats.is_empty() {
        return true;
    }
    let [parent, sub] = item_categories(item);
    cats.iter().any(|&c| c == parent || c == sub)
}

/// Human title: `Name (Year) S01E02 1080p H.265 EAC3 5.1 [spa,eng]`.
///
/// Codec, main audio track and its channels go in the title because most
/// clients (AIOStreams, Sonarr/Radarr custom formats) read them from the
/// name, not from the `video`/`audio` attributes.
pub fn display_title(i: &PublicItem) -> String {
    let mut t = match &i.title {
        Some(name) => name.clone(),
        None => match (i.tmdb_id, i.tvdb_id) {
            (Some(id), _) => format!("TMDB {id}"),
            (None, Some(id)) => format!("TVDB {id}"),
            (None, None) => "?".into(),
        },
    };
    if let Some(y) = i.year {
        let _ = write!(t, " ({y})");
    }
    match (i.kind, i.season, i.episode) {
        (Kind::Series, Some(s), Some(e)) => {
            let _ = write!(t, " S{s:02}E{e:02}");
        }
        (Kind::Series, Some(s), None) => {
            let _ = write!(t, " S{s:02}");
        }
        _ => {}
    }
    if let Some(r) = i.resolution.as_deref().filter(|r| !r.is_empty()) {
        let _ = write!(t, " {r}");
    }
    if let Some(h) = i.hdr.as_deref().filter(|h| !h.is_empty()) {
        let _ = write!(t, " {h}");
    }
    if let Some(extra) = i.quality_extra.as_deref().filter(|e| !e.is_empty()) {
        let _ = write!(t, " {extra}");
    }
    if let Some(edition) = i.edition.as_deref().filter(|e| !e.is_empty()) {
        let _ = write!(t, " {edition}");
    }
    if let Some(v) = i.video.as_deref().and_then(video_token) {
        let _ = write!(t, " {v}");
    }
    let main_audio = i
        .audio_codecs
        .as_deref()
        .and_then(|a| a.split(',').map(str::trim).find(|c| !c.is_empty()))
        .and_then(audio_token);
    if let Some(a) = main_audio {
        let _ = write!(t, " {a}");
        if let Some(ch) = i.audio_channels.as_deref().filter(|c| !c.is_empty()) {
            let _ = write!(t, " {ch}");
        }
    }
    if let Some(langs) = audio_langs(i.audio.as_deref()) {
        let _ = write!(t, " [{langs}]");
    }
    t
}

/// Release-name token for a stored video codec (`h265` → `H.265`); `None`
/// for a codec the usual name parsers would not recognise.
fn video_token(codec: &str) -> Option<&'static str> {
    Some(match codec.trim().to_ascii_lowercase().as_str() {
        "h265" | "hevc" | "x265" => "H.265",
        "h264" | "avc" | "x264" => "H.264",
        "av1" => "AV1",
        "vp9" => "VP9",
        "xvid" => "XviD",
        "mpeg-2" | "mpeg2" => "MPEG2",
        _ => return None,
    })
}

/// Release-name token for a stored audio codec (`DTSHD-MA` → `DTS-HD MA`);
/// `None` for one the usual name parsers would not recognise.
fn audio_token(codec: &str) -> Option<&'static str> {
    Some(match codec.trim().to_ascii_lowercase().as_str() {
        "atmos" => "Atmos",
        "truehd" => "TrueHD",
        "dtshd-ma" | "dts-hd ma" => "DTS-HD MA",
        "dtshd-hra" | "dts-hd hra" => "DTS-HD HRA",
        "dts-x" | "dtsx" => "DTS-X",
        "dts-es" => "DTS-ES",
        "dts" => "DTS",
        "eac3" | "e-ac-3" | "ddp" => "EAC3",
        "ac3" | "ac-3" => "AC3",
        "aac" => "AAC",
        "flac" => "FLAC",
        "opus" => "Opus",
        "mp3" => "MP3",
        "mp2" => "MP2",
        "pcm" | "lpcm" => "LPCM",
        _ => return None,
    })
}

/// Audio languages as published: trimmed, comma-separated and with the
/// catalogue's `esp` shown as the ISO 639-2 code `spa`. The stored value is
/// left as entered.
fn audio_langs(audio: Option<&str>) -> Option<String> {
    // ISO 639-2 codes, plus `lat` for Latin American Spanish, which must
    // never be merged into `spa`: house aliases mapped, codec names and
    // other non-language tokens dropped.
    const NOT_LANGUAGES: &[&str] = &[
        "aac", "dts", "pcm", "und", "mis", "mul", "zxx", "iii", "sub", "srt",
    ];
    let mut langs: Vec<String> = Vec::new();
    for raw in audio?.split(',') {
        let l = raw.trim().to_ascii_lowercase();
        let l = match l.as_str() {
            "esp" | "eesp" => "spa".to_string(),
            "val" => "cat".to_string(),
            _ => l,
        };
        if l.len() != 3 || !l.bytes().all(|b| b.is_ascii_lowercase()) {
            continue;
        }
        if NOT_LANGUAGES.contains(&l.as_str()) || langs.contains(&l) {
            continue;
        }
        langs.push(l);
    }
    (!langs.is_empty()).then(|| langs.join(","))
}

/// XML-escapes text and attribute values (drops control characters XML 1.0
/// does not allow).
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn rfc_date(unix: i64) -> String {
    jiff::Timestamp::from_second(unix)
        .map(|t| t.strftime("%a, %d %b %Y %H:%M:%S +0000").to_string())
        .unwrap_or_default()
}

/// `t=caps`. `tvdbid` and `imdbid` are accepted but not announced: few
/// entries carry them yet, and clients that see them (Sonarr, Prowlarr) may
/// search by them alone and miss everything found only by `tmdbid`.
pub fn caps_xml() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<caps>
  <server version="1.0" title="reborn" strapline="Open catalog of reborn NZBs (TMDB)"/>
  <limits max="{MAX_LIMIT}" default="{MAX_LIMIT}"/>
  <registration available="no" open="no"/>
  <searching>
    <search available="yes" supportedParams="q"/>
    <tv-search available="yes" supportedParams="q,tmdbid,season,ep"/>
    <movie-search available="yes" supportedParams="q,tmdbid"/>
    <audio-search available="no" supportedParams=""/>
    <book-search available="no" supportedParams=""/>
  </searching>
  <categories>
    <category id="2000" name="Movies">
      <subcat id="2030" name="SD"/>
      <subcat id="2040" name="HD"/>
      <subcat id="2045" name="UHD"/>
    </category>
    <category id="5000" name="TV">
      <subcat id="5030" name="SD"/>
      <subcat id="5040" name="HD"/>
      <subcat id="5045" name="UHD"/>
    </category>
  </categories>
</caps>
"#
    )
}

/// RSS result page. `base` is the public origin (`https://host`), used for
/// the absolute NZB links clients need.
/// RSS results; the download links carry `apikey`, the caller's key (one
/// this coordinator made, so URL-safe).
pub fn results_xml(
    base: &str,
    apikey: &str,
    items: &[PublicItem],
    offset: i64,
    total: i64,
) -> String {
    let mut x = String::with_capacity(512 + items.len() * 1024);
    let _ = write!(
        x,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">
<channel>
<title>reborn</title>
<description>reborn open NZB catalog</description>
<link>{base}/</link>
<atom:link href="{base}/api" rel="self" type="application/rss+xml"/>
<newznab:response offset="{offset}" total="{total}"/>
"#,
        base = esc(base),
    );
    for i in items {
        let url = format!("{base}/api?t=get&id={}&apikey={}", i.nzb_id, apikey);
        let [parent, sub] = item_categories(i);
        let title = display_title(i);
        let _ = write!(
            x,
            "<item>\n<title>{t}</title>\n<guid isPermaLink=\"false\">{id}</guid>\n<link>{u}</link>\n\
             <pubDate>{d}</pubDate>\n<category>{cl}</category>\n<description>{t}</description>\n\
             <size>{size}</size>\n<enclosure url=\"{u}\" length=\"{size}\" type=\"application/x-nzb\"/>\n",
            t = esc(&title),
            id = esc(&i.nzb_id),
            u = esc(&url),
            d = rfc_date(i.published_at),
            cl = category_label(sub),
            size = i.size,
        );
        let mut attr = |name: &str, value: &str| {
            let _ = writeln!(
                x,
                "<newznab:attr name=\"{name}\" value=\"{}\"/>",
                esc(value)
            );
        };
        attr("category", &parent.to_string());
        if sub != parent {
            attr("category", &sub.to_string());
        }
        attr("size", &i.size.to_string());
        if let Some(id) = i.tmdb_id {
            attr("tmdbid", &id.to_string());
        }
        if let Some(id) = i.tvdb_id {
            attr("tvdbid", &id.to_string());
        }
        if let Some(id) = &i.imdb_id {
            // Newznab's `imdb` attribute carries the digits alone
            attr("imdb", id.trim_start_matches("tt"));
        }
        if let Some(src) = &i.meta_source {
            // `catalog`: TMDB does not know this id, the title is ours;
            // `folder`: no TMDB id, the title is the uploader's folder
            attr("metasource", src);
        }
        if let Some(s) = i.season {
            attr("season", &format!("S{s:02}"));
        }
        if let Some(e) = i.episode {
            attr("episode", &format!("E{e:02}"));
        }
        if let Some(name) = &i.episode_name {
            attr("tvtitle", name);
        }
        if let Some(y) = i.year {
            attr("year", &y.to_string());
        }
        if let Some(a) = audio_langs(i.audio.as_deref()) {
            attr("language", &a);
        }
        if let Some(r) = i.resolution.as_deref().filter(|r| !r.trim().is_empty()) {
            attr("resolution", r);
        }
        if let Some(e) = i.edition.as_deref().filter(|e| !e.trim().is_empty()) {
            attr("edition", e);
        }
        if let Some(v) = &i.video {
            attr("video", v);
        }
        if let Some(a) = &i.audio_codecs {
            attr("audio", a);
        }
        if let Some(s) = &i.subs {
            attr("subs", s);
        }
        // read by AIOStreams for the age of a result; same moment as pubDate
        attr("usenetdate", &rfc_date(i.published_at));
        attr("files", "1");
        attr("grabs", "0");
        x.push_str("</item>\n");
    }
    x.push_str("</channel>\n</rss>\n");
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn item() -> PublicItem {
        PublicItem {
            nzb_id: "abc234".into(),
            kind: Kind::Series,
            tmdb_id: Some(137),
            tvdb_id: None,
            imdb_id: None,
            season: Some(2),
            episode: Some(8),
            resolution: Some("HD".into()),
            quality_extra: None,
            edition: None,
            audio: Some("fra,ita,esp".into()),
            size: 292_472_584,
            published_at: 1_796_400_000,
            title: Some("W.I.T.C.H. & co".into()),
            year: Some(2004),
            episode_name: Some("A <b> name".into()),
            meta_source: Some("catalog".into()),
            hdr: None,
            video: None,
            audio_codecs: None,
            audio_channels: None,
            subs: None,
        }
    }

    #[test]
    fn media_attrs_from_info_or_name() {
        use crate::store::media_attrs;
        // an old upload: only the name
        let name = "Regreso al futuro (1985) [tmdbid=105] 4k HDR10 HDR10+ [spa, eng] [Atmos, DTSHD-MA, AC3] [8ch, 6ch] (h265) (80,86 G).mkv";
        let m = media_attrs(None, Some(name));
        assert_eq!(m.hdr.as_deref(), Some("HDR10+"));
        assert_eq!(m.video.as_deref(), Some("h265"));
        assert_eq!(m.audio_codecs.as_deref(), Some("Atmos,DTSHD-MA,AC3"));
        assert_eq!(m.subs, None);
        // reported details win, and bring the subtitles
        let json = r#"{"width":3840,"height":2160,"video_codec":"h265","hdr_format":"HDR10+","audio":[{"codec":"TrueHD","channels":8,"language":"spa"},{"codec":"AC3","channels":6,"language":"eng"}],"subtitles":[{"language":"spa","forced":true},{"language":"eng","forced":false},{"language":"und","forced":false}]}"#;
        let m = media_attrs(Some(json), Some(name));
        assert_eq!(m.audio_codecs.as_deref(), Some("TrueHD,AC3"));
        assert_eq!(m.subs.as_deref(), Some("spa,eng"));
        assert_eq!(m.audio_channels.as_deref(), Some("7.1"));
        let mut i = item();
        i.video = m.video;
        i.audio_codecs = m.audio_codecs;
        i.audio_channels = m.audio_channels;
        i.subs = m.subs;
        assert_eq!(
            display_title(&i),
            "W.I.T.C.H. & co (2004) S02E08 HD H.265 TrueHD 7.1 [fra,ita,spa]"
        );
        let x = results_xml("http://h", "k", &[i], 0, 1);
        assert!(x.contains(r#"name="video" value="h265""#), "{x}");
        assert!(x.contains(r#"name="audio" value="TrueHD,AC3""#), "{x}");
        assert!(x.contains(r#"name="subs" value="spa,eng""#), "{x}");
    }

    #[test]
    fn edition_from_file_name_in_title_and_attr() {
        use crate::store::media_attrs_with_quality;
        let json =
            r#"{"width":3840,"height":2160,"video_codec":"h265","hdr_format":"","audio":[]}"#;
        let name = "Spider-Man - No Way Home (2021) (IMAX) [tmdbid=634649] 4k [eng, spa] [TrueHD, AC3] [8ch, 6ch] (h265) (110,45 G).mkv";
        let m = media_attrs_with_quality(Some(json), Some("2160p"), Some(name));
        assert_eq!(m.edition.as_deref(), Some("IMAX"));
        let mut i = item();
        i.kind = Kind::Movie;
        i.season = None;
        i.episode = None;
        i.episode_name = None;
        i.title = Some("Spider-Man: No Way Home".into());
        i.year = Some(2021);
        i.audio = Some("eng,spa".into());
        i.resolution = m.resolution;
        i.quality_extra = m.quality_extra;
        i.edition = m.edition;
        assert_eq!(
            display_title(&i),
            "Spider-Man: No Way Home (2021) 2160p IMAX [eng,spa]"
        );
        let x = results_xml("http://h", "k", &[i], 0, 1);
        assert!(x.contains(r#"name="edition" value="IMAX""#), "{x}");

        // longer editions keep their full name
        let m = media_attrs_with_quality(None, None, Some("Aliens.1986.Directors.Cut.1080p.mkv"));
        assert_eq!(m.edition.as_deref(), Some("Director's Cut"));
        // the catalog quality already says it: not repeated
        let m = media_attrs_with_quality(None, Some("2160p IMAX"), Some(name));
        assert_eq!(m.quality_extra.as_deref(), Some("IMAX"));
        assert_eq!(m.edition, None);
        // no edition in the name: no attribute, title unchanged
        let m = media_attrs_with_quality(
            Some(json),
            Some("2160p"),
            Some("Spider-Man - No Way Home (2021) [tmdbid=634649] 4k Dolby Vision.mkv"),
        );
        assert_eq!(m.edition, None);
        let x = results_xml("http://h", "k", &[item()], 0, 1);
        assert!(!x.contains(r#"name="edition""#), "{x}");
    }

    #[test]
    fn hdr_from_headers_or_name() {
        use crate::store::hdr_label;
        let name = "Regreso al futuro (1985) [tmdbid=105] 4k HDR10 HDR10+ [spa, eng] (h265).mkv";
        assert_eq!(hdr_label(None, Some(name)).as_deref(), Some("HDR10+"));
        assert_eq!(
            hdr_label(None, Some("Dune.2021.2160p.DV.HDR10.mkv")).as_deref(),
            Some("DV HDR10")
        );
        assert_eq!(hdr_label(None, Some("Alien (1979) 1080p [spa].mkv")), None);
        // the headers win over the name
        let json = r#"{"width":3840,"height":2160,"video_codec":"h265","hdr_format":"Dolby Vision, HDR10+"}"#;
        assert_eq!(
            hdr_label(Some(json), Some(name)).as_deref(),
            Some("DV HDR10+")
        );
        let json = r#"{"width":3840,"height":2160,"video_codec":"h265","hdr_format":"SMPTE ST 2094 App 4"}"#;
        assert_eq!(hdr_label(Some(json), None).as_deref(), Some("HDR10+"));
        // an explicit non-empty header (e.g. SDR) wins over HDR tags in the filename
        let sdr = r#"{"width":1920,"height":1080,"video_codec":"h264","hdr_format":"SDR"}"#;
        assert_eq!(hdr_label(Some(sdr), Some("Peli.1080p.HDR.mkv")), None);
        // and HDR shows in the title after the resolution
        let mut i = item();
        i.resolution = Some("2160p".into());
        i.hdr = Some("HDR10+".into());
        assert!(
            display_title(&i).contains("2160p HDR10+ ["),
            "{}",
            display_title(&i)
        );
    }

    #[test]
    fn parses_tv_search() {
        let r = parse(&q(&[
            ("t", "tvsearch"),
            ("tmdbid", "137"),
            ("season", "S02"),
            ("ep", "8"),
            ("apikey", "whatever"),
            ("limit", "500"),
        ]))
        .unwrap();
        let Request::Search { query, cats } = r else {
            panic!()
        };
        assert_eq!(query.kind, Some(Kind::Series));
        assert_eq!(query.tmdb_id, Some(137));
        assert_eq!(query.season, Some(2));
        assert_eq!(query.episode, Some(8));
        assert_eq!(query.limit, MAX_LIMIT);
        assert!(cats.is_empty());
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(parse(&q(&[])), Err(NzError::MissingParameter("t")));
        assert_eq!(parse(&q(&[("t", "nope")])), Err(NzError::NoSuchFunction));
        assert_eq!(
            parse(&q(&[("t", "movie"), ("tmdbid", "x")])),
            Err(NzError::IncorrectParameter("tmdbid"))
        );
        assert_eq!(
            parse(&q(&[("t", "get"), ("id", "../etc/passwd")])),
            Err(NzError::NoSuchItem)
        );
        assert_eq!(
            parse(&q(&[("t", "get")])),
            Err(NzError::MissingParameter("id"))
        );
        assert!(NzError::NoSuchFunction.to_xml().contains("code=\"202\""));
    }

    #[test]
    fn search_log_line_keeps_the_key_out() {
        let line = search_log_line(&q(&[
            ("t", "tvsearch"),
            ("imdbid", "tt0077094"),
            ("tvdbid", "84339"),
            ("season", "1"),
            ("ep", "2"),
            ("apikey", "rbk_secret"),
            ("extended", "1"),
            ("o", "json"),
        ]));
        assert_eq!(
            line,
            r#"t="tvsearch" tvdbid="84339" imdbid="tt0077094" season="1" ep="2" other=extended,o"#
        );
        assert!(!line.contains("rbk_secret"));
        assert!(!line.contains("apikey"));
    }

    #[test]
    fn parses_other_ids() {
        let Ok(Request::Search { query, .. }) = parse(&q(&[
            ("t", "tvsearch"),
            ("tvdbid", "102621"),
            ("imdbid", "0077094"),
            ("season", "1"),
        ])) else {
            panic!("not a search");
        };
        assert_eq!(query.tvdb_id, Some(102621));
        assert_eq!(query.imdb_id.as_deref(), Some("tt0077094"));
        assert_eq!(query.tmdb_id, None);
        let Ok(Request::Search { query, .. }) = parse(&q(&[
            ("t", "movie"),
            ("imdbid", "tt0133093"),
            ("tvdbid", "5"),
        ])) else {
            panic!("not a search");
        };
        assert_eq!(query.imdb_id.as_deref(), Some("tt0133093"));
        assert_eq!(query.tvdb_id, None, "films have no TVDB id");
        assert_eq!(
            parse(&q(&[("t", "movie"), ("imdbid", "tt12x")])),
            Err(NzError::IncorrectParameter("imdbid"))
        );
    }

    #[test]
    fn unsupported_ids_return_nothing() {
        assert!(asks_unsupported_id(&q(&[
            ("t", "tvsearch"),
            ("tvmazeid", "1")
        ])));
        assert!(asks_unsupported_id(&q(&[("t", "movie"), ("tvdbid", "1")])));
        assert!(!asks_unsupported_id(&q(&[
            ("t", "movie"),
            ("imdbid", "tt1")
        ])));
        assert!(!asks_unsupported_id(&q(&[
            ("t", "tvsearch"),
            ("tvdbid", "102621")
        ])));
        assert!(!asks_unsupported_id(&q(&[
            ("t", "tvsearch"),
            ("tvmazeid", "1"),
            ("tmdbid", "5")
        ])));
        assert!(!asks_unsupported_id(&q(&[("t", "search")])));
    }

    #[test]
    fn categories_follow_quality() {
        assert_eq!(categories(Kind::Movie, Some("1080p")), [2000, 2040]);
        assert_eq!(categories(Kind::Movie, Some("4k")), [2000, 2045]);
        assert_eq!(categories(Kind::Series, Some("SD")), [5000, 5030]);
        assert_eq!(categories(Kind::Series, Some("HD")), [5000, 5040]);
        assert!(matches_cats(&item(), &[5000]));
        assert!(matches_cats(&item(), &[5040, 2000]));
        assert!(!matches_cats(&item(), &[2000]));
    }

    #[test]
    fn rss_is_escaped_and_complete() {
        let x = results_xml("https://h.example", "rbk_x", &[item()], 0, 1);
        assert!(x.contains("<title>W.I.T.C.H. &amp; co (2004) S02E08 HD [fra,ita,spa]</title>"));
        assert!(x.contains("<newznab:attr name=\"language\" value=\"fra,ita,spa\"/>"));
        assert!(x.contains("<newznab:response offset=\"0\" total=\"1\"/>"));
        assert!(x.contains("url=\"https://h.example/api?t=get&amp;id=abc234&amp;apikey=rbk_x\""));
        assert!(x.contains("<newznab:attr name=\"tmdbid\" value=\"137\"/>"));
        assert!(x.contains("<newznab:attr name=\"metasource\" value=\"catalog\"/>"));
        assert!(x.contains("<newznab:attr name=\"season\" value=\"S02\"/>"));
        assert!(x.contains("<newznab:attr name=\"episode\" value=\"E08\"/>"));
        assert!(x.contains("<newznab:attr name=\"category\" value=\"5040\"/>"));
        assert!(x.contains("value=\"A &lt;b&gt; name\""));
        assert!(x.contains("<pubDate>"));
        assert!(
            x.contains(r#"<newznab:attr name="usenetdate" value=""#),
            "{x}"
        );
        assert!(caps_xml().contains("tv-search available=\"yes\""));
    }

    #[test]
    fn resolution_and_hdr_split_cleanly_for_catalog_labels() {
        use crate::store::media_attrs_with_quality;
        // Real P3 case: catalog quality is "DV HDR10+", container probe gives 3840x2160 + "Dolby Vision".
        let json_4k_dv = r#"{"width":3840,"height":2160,"video_codec":"h265","hdr_format":"Dolby Vision","audio":[{"codec":"TrueHD","channels":8,"language":"spa"}],"subtitles":[{"language":"spa","forced":false}]}"#;
        let m = media_attrs_with_quality(Some(json_4k_dv), Some("DV HDR10+"), None);
        assert_eq!(m.resolution.as_deref(), Some("2160p"));
        assert_eq!(m.quality_extra, None);
        assert_eq!(m.hdr.as_deref(), Some("DV HDR10+"));

        let mut i = item();
        i.kind = Kind::Movie;
        i.title = Some("Regreso al futuro".into());
        i.year = Some(1985);
        i.season = None;
        i.episode = None;
        i.audio = Some("spa,eng".into());
        i.resolution = m.resolution;
        i.quality_extra = m.quality_extra;
        i.hdr = m.hdr;
        assert_eq!(
            display_title(&i),
            "Regreso al futuro (1985) 2160p DV HDR10+ [spa,eng]"
        );
        assert_eq!(item_categories(&i), [2000, 2045]);

        // Catalog quality "4K HDR10" + probe "Dolby Vision" => no duplicate HDR, UHD category.
        let m2 = media_attrs_with_quality(Some(json_4k_dv), Some("4K HDR10"), None);
        assert_eq!(m2.resolution.as_deref(), Some("2160p"));
        assert_eq!(m2.quality_extra, None);
        assert_eq!(m2.hdr.as_deref(), Some("DV HDR10"));

        // Cinema-aspect 4K (3840x1600) with pure "DV" catalog quality still classifies as 2160p UHD.
        let json_scope =
            r#"{"width":3840,"height":1600,"video_codec":"h265","hdr_format":"Dolby Vision"}"#;
        let m3 = media_attrs_with_quality(Some(json_scope), Some("DV"), None);
        assert_eq!(m3.resolution.as_deref(), Some("2160p"));
        assert_eq!(m3.quality_extra, None);
        assert_eq!(m3.hdr.as_deref(), Some("DV"));
        assert_eq!(
            categories(Kind::Series, m3.resolution.as_deref()),
            [5000, 5045]
        );

        // Catalog qualifiers like Remux, BDRip, WEB-DL, (R) are kept in the title while
        // `resolution` stays clean.
        let m4 = media_attrs_with_quality(None, Some("1080p (R)"), None);
        assert_eq!(m4.resolution.as_deref(), Some("1080p"));
        assert_eq!(m4.quality_extra.as_deref(), Some("(R)"));
        assert_eq!(m4.hdr, None);

        let m_remux = media_attrs_with_quality(Some(json_4k_dv), Some("4K Remux DV HDR10+"), None);
        assert_eq!(m_remux.resolution.as_deref(), Some("2160p"));
        assert_eq!(m_remux.hdr.as_deref(), Some("DV HDR10+"));
        assert_eq!(m_remux.quality_extra.as_deref(), Some("Remux"));
        i.resolution = m_remux.resolution;
        i.hdr = m_remux.hdr;
        i.quality_extra = m_remux.quality_extra;
        assert_eq!(
            display_title(&i),
            "Regreso al futuro (1985) 2160p DV HDR10+ Remux [spa,eng]"
        );

        let json_1080 = r#"{"width":1920,"height":1080,"video_codec":"h264"}"#;
        let m_bdrip = media_attrs_with_quality(Some(json_1080), Some("BDRip"), None);
        assert_eq!(m_bdrip.resolution.as_deref(), Some("1080p"));
        assert_eq!(m_bdrip.quality_extra.as_deref(), Some("BDRip"));
        // Without probe/filename resolution, BDRip stays in `resolution` and is not duplicated.
        let m_bdrip_only = media_attrs_with_quality(None, Some("BDRip"), None);
        assert_eq!(m_bdrip_only.resolution.as_deref(), Some("BDRip"));
        assert_eq!(m_bdrip_only.quality_extra, None);

        // Hyphenated labels and filenames (`4K-HDR10`, `Peli.2160p-GRUPO.mkv`) split cleanly.
        let m_hyph = media_attrs_with_quality(None, Some("4K-HDR10"), None);
        assert_eq!(m_hyph.resolution.as_deref(), Some("2160p"));
        assert_eq!(m_hyph.hdr.as_deref(), Some("HDR10"));
        assert_eq!(m_hyph.quality_extra, None);
        let m_grp = media_attrs_with_quality(None, Some("DV"), Some("Peli.2160p-GRUPO.mkv"));
        assert_eq!(m_grp.resolution.as_deref(), Some("2160p"));
        assert_eq!(m_grp.hdr.as_deref(), Some("DV"));

        // Explicit pixel resolution in filename wins over generic words in the title ("SD").
        let m_title_sd = media_attrs_with_quality(
            None,
            Some("DV"),
            Some("SD.Gundam.Force.S01E01.2160p.DV.mkv"),
        );
        assert_eq!(m_title_sd.resolution.as_deref(), Some("2160p"));
        assert_eq!(m_title_sd.hdr.as_deref(), Some("DV"));

        // Catalog quality "DV HDR10" without media_info but with 4K in filename recovers 2160p.
        let m5 = media_attrs_with_quality(None, Some("DV HDR10"), Some("Show S01E01 4K DV.mkv"));
        assert_eq!(m5.resolution.as_deref(), Some("2160p"));
        assert_eq!(m5.hdr.as_deref(), Some("DV HDR10"));

        // Catalog quality "DV" without media_info or filename resolution never emits "DV" as
        // resolution, yet still gets a UHD subcategory for Radarr/Sonarr.
        let m6 = media_attrs_with_quality(None, Some("DV"), Some("plain.mkv"));
        assert_eq!(m6.resolution, None);
        assert_eq!(m6.hdr.as_deref(), Some("DV"));
        i.resolution = m6.resolution;
        i.hdr = m6.hdr;
        i.quality_extra = m6.quality_extra;
        assert_eq!(item_categories(&i), [2000, 2045]);
        assert!(matches_cats(&i, &[2045]));
        i.kind = Kind::Series;
        assert_eq!(item_categories(&i), [5000, 5045]);

        // Explicit SDR container header is never overridden by catalog quality or filename.
        let json_sdr = r#"{"width":1920,"height":1080,"video_codec":"h264","hdr_format":"SDR"}"#;
        let m_sdr =
            media_attrs_with_quality(Some(json_sdr), Some("DV"), Some("Peli.1080p.HDR.mkv"));
        assert_eq!(m_sdr.resolution.as_deref(), Some("1080p"));
        assert_eq!(m_sdr.hdr, None);

        // Unrecognized non-HDR quality (e.g. "HD") is preserved.
        let m7 = media_attrs_with_quality(None, Some("HD"), None);
        assert_eq!(m7.resolution.as_deref(), Some("HD"));
        assert_eq!(m7.quality_extra, None);

        // 8K / 4320p (catalog quality or probe dimensions) maps to 4320p UHD.
        let m8 = media_attrs_with_quality(None, Some("8K HDR"), None);
        assert_eq!(m8.resolution.as_deref(), Some("4320p"));
        assert_eq!(m8.hdr.as_deref(), Some("HDR"));
        assert_eq!(
            categories(Kind::Movie, m8.resolution.as_deref()),
            [2000, 2045]
        );
        let json_8k = r#"{"width":7680,"height":4320,"video_codec":"av1"}"#;
        let m9 = media_attrs_with_quality(Some(json_8k), Some("8K"), None);
        assert_eq!(m9.resolution.as_deref(), Some("4320p"));
    }

    #[test]
    fn audio_uses_iso_spanish() {
        assert_eq!(
            audio_langs(Some(" ESP , eng,,")).as_deref(),
            Some("spa,eng")
        );
        assert_eq!(audio_langs(Some("spa")).as_deref(), Some("spa"));
        assert_eq!(
            audio_langs(Some("esp,lat,eesp,val,aac,mpeg audio,eac3,pcm,iii,hun")).as_deref(),
            Some("spa,lat,cat,hun")
        );
        assert_eq!(audio_langs(Some(" , ")), None);
        assert_eq!(audio_langs(None), None);
    }

    #[test]
    fn codec_audio_and_channels_in_title() {
        use crate::store::media_attrs;
        // the name alone: channels written in it
        let m = media_attrs(
            None,
            Some("Verano.Azul.S01E01.1080p.WEB-DL.DDP5.1.x265.mkv"),
        );
        assert_eq!(m.video.as_deref(), Some("h265"));
        assert_eq!(m.audio_codecs.as_deref(), Some("EAC3"));
        assert_eq!(m.audio_channels.as_deref(), Some("5.1"));
        let m = media_attrs(None, Some("Peli.2021.AAC2.0.1080p.mkv"));
        assert_eq!(m.audio_codecs.as_deref(), Some("AAC"));
        assert_eq!(m.audio_channels.as_deref(), Some("2.0"));
        // a version or a longer number is no channel layout
        for name in ["Peli.v15.1.1080p.mkv", "Peli.v1.5.1.mkv", "Peli.5.10.mkv"] {
            assert_eq!(media_attrs(None, Some(name)).audio_channels, None, "{name}");
        }

        let mut i = item();
        i.video = Some("h265".into());
        i.audio_codecs = Some("DTSHD-MA,AC3".into());
        i.audio_channels = Some("5.1".into());
        assert_eq!(
            display_title(&i),
            "W.I.T.C.H. & co (2004) S02E08 HD H.265 DTS-HD MA 5.1 [fra,ita,spa]"
        );
        // unknown codecs stay out of the title (still in the attributes);
        // no channels without a known main audio codec
        i.video = Some("wmv3".into());
        i.audio_codecs = Some("WMA".into());
        assert_eq!(
            display_title(&i),
            "W.I.T.C.H. & co (2004) S02E08 HD [fra,ita,spa]"
        );
        let x = results_xml("http://h", "k", &[i], 0, 1);
        assert!(x.contains(r#"name="video" value="wmv3""#), "{x}");
        // no media details: title as before
        assert_eq!(
            display_title(&item()),
            "W.I.T.C.H. & co (2004) S02E08 HD [fra,ita,spa]"
        );
    }
}
