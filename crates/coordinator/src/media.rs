//! What a link is: a film or a series episode, with its TMDB id, quality and
//! audio. Every field is mandatory; a link without them is not accepted.
//!
//! Import formats (one line per link, CSV; quote fields that contain commas):
//! * films:  `tmdb,link,priority,quality,audio`
//! * series: `tmdb,season,episode,link,priority,quality,audio`

use serde::{Deserialize, Serialize};

const MAX_TEXT: usize = 64;
const MAX_TMDB: i64 = 99_999_999;
const MAX_SEASON: i64 = 999;
const MAX_EPISODE: i64 = 9_999;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Movie,
    Series,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Movie => "movie",
            Kind::Series => "series",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "movie" => Some(Kind::Movie),
            "series" => Some(Kind::Series),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaMeta {
    pub kind: Kind,
    pub tmdb_id: i64,
    /// Series only.
    #[serde(default)]
    pub season: Option<i64>,
    /// Series only.
    #[serde(default)]
    pub episode: Option<i64>,
    pub quality: String,
    pub audio: String,
}

/// Which field is missing or wrong (also the code the panel translates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Problem {
    Columns,
    Tmdb,
    Season,
    Episode,
    Link,
    Priority,
    Quality,
    Audio,
    /// The line has the columns of a film but series was chosen.
    LooksLikeMovie,
    /// The line has the columns of a series episode but films was chosen.
    LooksLikeSeries,
}

impl Problem {
    pub fn as_str(self) -> &'static str {
        match self {
            Problem::Columns => "columns",
            Problem::Tmdb => "tmdb",
            Problem::Season => "season",
            Problem::Episode => "episode",
            Problem::Link => "link",
            Problem::Priority => "priority",
            Problem::Quality => "quality",
            Problem::Audio => "audio",
            Problem::LooksLikeMovie => "looks_like_movie",
            Problem::LooksLikeSeries => "looks_like_series",
        }
    }
}

fn text(v: &str, p: Problem) -> Result<String, Problem> {
    let s: String = v.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim();
    if s.is_empty() || s.chars().count() > MAX_TEXT {
        return Err(p);
    }
    Ok(s.to_string())
}

impl MediaMeta {
    /// Checks every field: TMDB id > 0; season and episode present (and
    /// non-negative) for series, absent for films; quality and audio not
    /// empty and at most 64 characters.
    pub fn validate(self) -> Result<Self, Problem> {
        if !(1..=MAX_TMDB).contains(&self.tmdb_id) {
            return Err(Problem::Tmdb);
        }
        let (season, episode) = match self.kind {
            Kind::Movie => (None, None),
            Kind::Series => (
                Some(
                    self.season
                        .filter(|s| (0..=MAX_SEASON).contains(s))
                        .ok_or(Problem::Season)?,
                ),
                Some(
                    self.episode
                        .filter(|e| (0..=MAX_EPISODE).contains(e))
                        .ok_or(Problem::Episode)?,
                ),
            ),
        };
        Ok(Self {
            kind: self.kind,
            tmdb_id: self.tmdb_id,
            season,
            episode,
            quality: text(&self.quality, Problem::Quality)?,
            audio: text(&self.audio, Problem::Audio)?,
        })
    }
}

/// Typographic quotes that editors put instead of `"` (“ ” „ « »).
const QUOTE_LIKE: &[char] = &['\u{201c}', '\u{201d}', '\u{201e}', '\u{ab}', '\u{bb}'];

/// Splits a CSV line honouring double quotes (`""` is a literal quote).
/// Typographic quotes count as `"`.
fn csv_fields(line: &str) -> Vec<String> {
    let line: String = line
        .chars()
        .map(|c| if QUOTE_LIKE.contains(&c) { '"' } else { c })
        .collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out.into_iter().map(|f| f.trim().to_string()).collect()
}

fn int(v: &str, p: Problem) -> Result<i64, Problem> {
    v.parse().map_err(|_| p)
}

/// One import line of the given kind → (link, priority, metadata). The link
/// itself is checked by the caller.
pub fn parse_line(line: &str, kind: Kind) -> Result<(String, i64, MediaMeta), Problem> {
    let f = csv_fields(line);
    let (tmdb, season, episode, rest) = match kind {
        Kind::Movie if f.len() == 5 => (&f[0], None, None, &f[1..]),
        Kind::Series if f.len() == 7 => (&f[0], Some(&f[1]), Some(&f[2]), &f[3..]),
        Kind::Movie
            if f.len() == 7 && f[1].parse::<i64>().is_ok() && f[2].parse::<i64>().is_ok() =>
        {
            return Err(Problem::LooksLikeSeries);
        }
        Kind::Series if f.len() == 5 && f[2].parse::<i64>().is_ok() => {
            return Err(Problem::LooksLikeMovie);
        }
        _ => return Err(Problem::Columns),
    };
    let tmdb_id = int(tmdb, Problem::Tmdb)?;
    let season = season.map(|s| int(s, Problem::Season)).transpose()?;
    let episode = episode.map(|e| int(e, Problem::Episode)).transpose()?;
    let link = rest[0].clone();
    if link.is_empty() {
        return Err(Problem::Link);
    }
    let priority = int(&rest[1], Problem::Priority)?;
    if !(-1000..=1000).contains(&priority) {
        return Err(Problem::Priority);
    }
    let meta = MediaMeta {
        kind,
        tmdb_id,
        season,
        episode,
        quality: rest[2].clone(),
        audio: rest[3].clone(),
    }
    .validate()?;
    Ok((link, priority, meta))
}

/// Header lines (`tmdb,…`) are skipped.
pub fn is_header(line: &str) -> bool {
    line.to_ascii_lowercase().starts_with("tmdb,")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn films() {
        let (link, prio, m) = parse_line(
            r#"78,https://hoster.example/a,5,1080p,"spa, eng AC3 5.1""#,
            Kind::Movie,
        )
        .unwrap();
        assert_eq!((link.as_str(), prio), ("https://hoster.example/a", 5));
        assert_eq!(m.tmdb_id, 78);
        assert_eq!(m.audio, "spa, eng AC3 5.1");
        assert_eq!(m.season, None);
        let bad = |l: &str| parse_line(l, Kind::Movie).unwrap_err();
        // unquoted comma in the audio → wrong column count
        assert_eq!(bad("78,https://x/a,0,1080p,spa, eng"), Problem::Columns);
        assert_eq!(bad(",https://x/a,0,1080p,spa"), Problem::Tmdb);
        assert_eq!(bad("abc,https://x/a,0,1080p,spa"), Problem::Tmdb);
        assert_eq!(bad("0,https://x/a,0,1080p,spa"), Problem::Tmdb);
        assert_eq!(bad("78,,0,1080p,spa"), Problem::Link);
        assert_eq!(bad("78,https://x/a,,1080p,spa"), Problem::Priority);
        assert_eq!(bad("78,https://x/a,5000,1080p,spa"), Problem::Priority);
        assert_eq!(bad("78,https://x/a,0, ,spa"), Problem::Quality);
        assert_eq!(bad("78,https://x/a,0,1080p,"), Problem::Audio);
        assert!(is_header("TMDB,enlace,prioridad,calidad,audio"));
    }

    #[test]
    fn series() {
        let (_, _, m) = parse_line("1399,1,3,https://x/got,0,720p,spa", Kind::Series).unwrap();
        assert_eq!((m.season, m.episode), (Some(1), Some(3)));
        let bad = |l: &str| parse_line(l, Kind::Series).unwrap_err();
        assert_eq!(bad("1399,https://x/got,0,720p"), Problem::Columns);
        assert_eq!(bad("1399,,3,https://x/got,0,720p,spa"), Problem::Season);
        assert_eq!(bad("1399,1,x,https://x/got,0,720p,spa"), Problem::Episode);
        assert_eq!(bad("1399,-1,3,https://x/got,0,720p,spa"), Problem::Season);
        // a film line while "series" is chosen, and the other way round
        assert_eq!(bad("78,https://x/a,0,1080p,spa"), Problem::LooksLikeMovie);
        let line = r#"95396,1,1,https://1fichier.com/?mqqkqsm134ewmpyqsrzr,0,1080p,"eng,esp""#;
        assert_eq!(
            parse_line(line, Kind::Movie).unwrap_err(),
            Problem::LooksLikeSeries
        );
        assert_eq!(parse_line(line, Kind::Series).unwrap().2.audio, "eng,esp");
        // quotes typed by an editor (“ ”) work like "
        let smart = "95396,1,1,https://x/e1,0,1080p,\u{201c}eng, esp\u{201d}";
        assert_eq!(parse_line(smart, Kind::Series).unwrap().2.audio, "eng, esp");
        // spaces need no quotes; only commas do
        assert_eq!(
            parse_line(
                "95396,1,2,https://x/e2,0,1080p WEB-DL,eng esp",
                Kind::Series
            )
            .unwrap()
            .2
            .audio,
            "eng esp"
        );
    }

    #[test]
    fn validate_edits() {
        let m = MediaMeta {
            kind: Kind::Movie,
            tmdb_id: 78,
            season: Some(1),
            episode: Some(2),
            quality: " 1080p ".into(),
            audio: "spa".into(),
        }
        .validate()
        .unwrap();
        assert_eq!((m.season, m.episode), (None, None), "films have no episode");
        assert_eq!(m.quality, "1080p");
        let series = MediaMeta {
            kind: Kind::Series,
            season: None,
            ..m.clone()
        };
        assert_eq!(series.validate(), Err(Problem::Season));
        let long = MediaMeta {
            audio: "x".repeat(65),
            ..m
        };
        assert_eq!(long.validate(), Err(Problem::Audio));
    }
}
