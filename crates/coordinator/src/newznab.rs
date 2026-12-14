//! Open, read-only Newznab-compatible API over the published catalog
//! (`GET /api`), so existing Usenet tools and player add-ons can find NZBs
//! by TMDB id, season and episode. Every request needs an API key
//! (`apikey`, one per service, made in the admin panel; see
//! [`crate::public_keys`]); the download links of the results carry it.
//!
//! Functions: `t=caps`, `t=search` (`q`), `t=movie` (`tmdbid`, `q`),
//! `t=tvsearch` (`tmdbid`, `season`, `ep`, `q`) and `t=get` (`id`). Common:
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
            Ok(Request::Search { query, cats })
        }
        "tvsearch" | "tv" => {
            let (mut query, cats) = base()?;
            query.kind = Some(Kind::Series);
            query.tmdb_id = number(p, "tmdbid", 99_999_999)?;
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

/// True when a query that only uses ids we don't index (imdbid, tvdbid…)
/// must return nothing rather than the newest items.
pub fn asks_unsupported_id(p: &HashMap<String, String>) -> bool {
    let has = |k: &str| param(p, k).is_some();
    let ours = has("tmdbid") || has("q");
    !ours
        && ["imdbid", "tvdbid", "rid", "tvmazeid", "traktid"]
            .iter()
            .any(|k| has(k))
}

/// Newznab sub-category from our quality label.
pub fn categories(kind: Kind, quality: Option<&str>) -> [u32; 2] {
    let base = match kind {
        Kind::Movie => CAT_MOVIES,
        Kind::Series => CAT_TV,
    };
    let q = quality.unwrap_or("").to_ascii_lowercase();
    let sub = if q.contains("4k") || q.contains("2160") || q.contains("uhd") {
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

/// Keeps the items in any of `cats` (a parent category matches its subs).
pub fn matches_cats(item: &PublicItem, cats: &[u32]) -> bool {
    if cats.is_empty() {
        return true;
    }
    let [parent, sub] = categories(item.kind, item.quality.as_deref());
    cats.iter().any(|&c| c == parent || c == sub)
}

/// Human title: `Name (Year) S01E02 1080p [spa,eng]`.
pub fn display_title(i: &PublicItem) -> String {
    let mut t = match &i.title {
        Some(name) => name.clone(),
        None => format!("TMDB {}", i.tmdb_id),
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
    if let Some(q) = i.quality.as_deref().filter(|q| !q.is_empty()) {
        let _ = write!(t, " {q}");
    }
    if let Some(h) = i.hdr.as_deref() {
        let _ = write!(t, " {h}");
    }
    if let Some(langs) = audio_langs(i.audio.as_deref()) {
        let _ = write!(t, " [{langs}]");
    }
    t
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

/// `t=caps`.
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
        let [parent, sub] = categories(i.kind, i.quality.as_deref());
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
        attr("tmdbid", &i.tmdb_id.to_string());
        if let Some(src) = &i.meta_source {
            // `catalog`: TMDB does not know this id; the title is ours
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
        if let Some(q) = i.quality.as_deref().filter(|q| !q.trim().is_empty()) {
            attr("resolution", q);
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
            tmdb_id: 137,
            season: Some(2),
            episode: Some(8),
            quality: Some("HD".into()),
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
        let mut i = item();
        i.video = m.video;
        i.audio_codecs = m.audio_codecs;
        i.subs = m.subs;
        let x = results_xml("http://h", "k", &[i], 0, 1);
        assert!(x.contains(r#"name="video" value="h265""#), "{x}");
        assert!(x.contains(r#"name="audio" value="TrueHD,AC3""#), "{x}");
        assert!(x.contains(r#"name="subs" value="spa,eng""#), "{x}");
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
        // and HDR shows in the title after the quality
        let mut i = item();
        i.quality = Some("2160p".into());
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
    fn unsupported_ids_return_nothing() {
        assert!(asks_unsupported_id(&q(&[
            ("t", "movie"),
            ("imdbid", "tt1")
        ])));
        assert!(!asks_unsupported_id(&q(&[
            ("t", "movie"),
            ("imdbid", "tt1"),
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
        assert!(caps_xml().contains("tv-search available=\"yes\""));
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
}
