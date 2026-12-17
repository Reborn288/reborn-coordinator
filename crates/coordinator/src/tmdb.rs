//! TMDB metadata for the catalog and the jobs list: title, year, a short
//! synopsis and the poster of every film or series (and the name of every
//! episode), so the admin panel can show covers instead of bare ids.
//!
//! Optional: configured from the panel (API key, write-only, kept as a
//! [`Secret`]). Without a key nothing is requested and everything keeps
//! working with the TMDB id alone.
//!
//! Each id is requested once and cached in SQLite (`tmdb_meta`,
//! `tmdb_episode`); a background task fills in whatever is missing, including
//! links imported before the key was set. Requests go through
//! [`net_guard`](reborn_providers::net_guard), are spaced out (rate limit),
//! honour `429 Retry-After` and are retried on network errors; failures are
//! retried later with a growing back-off.

use crate::media::Kind;
use crate::store::{Store, StoreError};
use reborn_core::Secret;
use reborn_providers::net_guard::{NetPolicy, guarded_client};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;

/// Setting with the API key (v3 key or v4 read access token).
pub const KEY_API_KEY: &str = "tmdb_api_key";
/// Setting with the last problem talking to TMDB (`invalid_key`, `network`).
pub const KEY_LAST_ERROR: &str = "tmdb_last_error";
/// Posters as the panel shows them (342 px wide).
pub const POSTER_BASE: &str = "https://image.tmdb.org/t/p/w342";
/// Longest synopsis kept (characters).
const MAX_OVERVIEW: usize = 280;
const MAX_TITLE: usize = 200;

/// Where the TMDB API lives and how gently to use it; overridable for tests.
#[derive(Debug, Clone)]
pub struct TmdbEndpoint {
    pub api_base: String,
    /// Language of titles and synopses (`es-ES`).
    pub language: String,
    pub policy: NetPolicy,
    /// Minimum time between two requests.
    pub min_interval: Duration,
    /// Waits before each retry of a request that failed for a transient reason.
    pub retry_delays: Vec<Duration>,
    /// How long the background filler sleeps when there is nothing to do.
    pub idle: Duration,
}

impl Default for TmdbEndpoint {
    fn default() -> Self {
        Self {
            api_base: "https://api.themoviedb.org/3".into(),
            language: "es-ES".into(),
            policy: NetPolicy::STRICT,
            // TMDB allows far more; four per second is plenty for a backfill.
            min_interval: Duration::from_millis(250),
            retry_delays: vec![
                Duration::from_secs(2),
                Duration::from_secs(10),
                Duration::from_secs(30),
            ],
            idle: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TmdbError {
    #[error("TMDB rejected the API key")]
    InvalidKey,
    #[error("not found on TMDB")]
    NotFound,
    #[error("TMDB is rate limiting; retry in {0} s")]
    RateLimited(u64),
    #[error("network: {0}")]
    Network(String),
    #[error("unexpected TMDB answer: {0}")]
    Rejected(String),
}

impl TmdbError {
    fn retryable(&self) -> bool {
        matches!(self, TmdbError::RateLimited(_) | TmdbError::Network(_))
    }
}

/// A v3 API key (32 hex characters) or a v4 read access token (a JWT).
pub fn valid_api_key(k: &str) -> bool {
    let k = k.trim();
    let v3 = k.len() == 32 && k.bytes().all(|b| b.is_ascii_hexdigit());
    let v4 = k.starts_with("eyJ")
        && (40..=1000).contains(&k.len())
        && k.matches('.').count() == 2
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    v3 || v4
}

/// What the panel shows for a film or series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TitleInfo {
    pub title: String,
    pub year: Option<i32>,
    pub overview: Option<String>,
    /// TMDB poster path (`/abc.jpg`), already checked.
    pub poster_path: Option<String>,
    /// Movie runtime in minutes when provided by `/movie/{id}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_mins: Option<i64>,
    /// Full release date (`YYYY-MM-DD`): a film's premiere or a series' first
    /// air date. Feeds the public "new releases" list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
}

/// What is cached for a series episode.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EpisodeInfo {
    /// `None` when TMDB has the episode but no name.
    pub name: Option<String>,
    /// Air date (`YYYY-MM-DD`), when TMDB has one.
    pub air_date: Option<String>,
}

/// Only `/name.ext` paths with safe characters are kept: the panel turns them
/// into image URLs.
pub fn clean_poster_path(p: &str) -> Option<String> {
    let name = p.strip_prefix('/')?;
    let (stem, ext) = name.rsplit_once('.')?;
    let ok = !stem.is_empty()
        && name.len() <= 100
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && ["jpg", "jpeg", "png", "webp"].contains(&ext);
    ok.then(|| p.to_string())
}

/// Full poster URL for a stored path.
pub fn poster_url(path: &str) -> String {
    format!("{POSTER_BASE}{path}")
}

pub(crate) fn clean_text(s: &str, max: usize) -> Option<String> {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() {
        return None;
    }
    if s.chars().count() <= max {
        return Some(s);
    }
    // Cut at a word boundary.
    let cut: String = s.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map(|(a, _)| a).unwrap_or(&cut);
    Some(format!("{}…", cut.trim_end_matches([',', '.', ';', ':'])))
}

/// A TMDB date (`YYYY-MM-DD`), checked; empty or malformed dates are dropped.
pub fn clean_date(date: &str) -> Option<String> {
    let d = date.trim();
    let b = d.as_bytes();
    let shape = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    if !shape {
        return None;
    }
    year_of(d)?;
    let month: u32 = d[5..7].parse().ok()?;
    let day: u32 = d[8..10].parse().ok()?;
    ((1..=12).contains(&month) && (1..=31).contains(&day)).then(|| d.to_string())
}

fn year_of(date: &str) -> Option<i32> {
    date.get(..4)?
        .parse()
        .ok()
        .filter(|y| (1870..=2200).contains(y))
}

fn parse_title(kind: Kind, v: &serde_json::Value) -> Result<TitleInfo, TmdbError> {
    let (name, date) = match kind {
        Kind::Movie => ("title", "release_date"),
        Kind::Series => ("name", "first_air_date"),
    };
    let original = if kind == Kind::Movie {
        "original_title"
    } else {
        "original_name"
    };
    let title = [name, original]
        .iter()
        .find_map(|f| v[*f].as_str().and_then(|t| clean_text(t, MAX_TITLE)))
        .ok_or_else(|| TmdbError::Rejected("answer without a title".into()))?;
    let runtime_mins = if kind == Kind::Movie {
        v["runtime"].as_i64().filter(|&r| (1..=1000).contains(&r))
    } else {
        None
    };
    Ok(TitleInfo {
        title,
        year: v[date].as_str().and_then(year_of),
        overview: v["overview"]
            .as_str()
            .and_then(|o| clean_text(o, MAX_OVERVIEW)),
        poster_path: v["poster_path"].as_str().and_then(clean_poster_path),
        runtime_mins,
        release_date: v[date].as_str().and_then(clean_date),
    })
}

fn parse_episode(v: &serde_json::Value) -> EpisodeInfo {
    EpisodeInfo {
        name: v["name"].as_str().and_then(|n| clean_text(n, MAX_TITLE)),
        air_date: v["air_date"].as_str().and_then(clean_date),
    }
}

pub struct TmdbClient {
    http: reqwest::Client,
    endpoint: TmdbEndpoint,
    /// When the last request started (rate limit) and until when TMDB asked
    /// us to wait.
    pacing: tokio::sync::Mutex<(Option<tokio::time::Instant>, Option<tokio::time::Instant>)>,
}

impl TmdbClient {
    pub fn new(endpoint: TmdbEndpoint) -> Result<Self, TmdbError> {
        let http = guarded_client(endpoint.policy, reborn_providers::http::USER_AGENT)
            .map_err(|e| TmdbError::Network(e.to_string()))?;
        Ok(Self {
            http,
            endpoint,
            pacing: tokio::sync::Mutex::new((None, None)),
        })
    }

    pub fn endpoint(&self) -> &TmdbEndpoint {
        &self.endpoint
    }

    /// One GET with optional extra query parameters, spaced from the previous one.
    async fn get_once_query(
        &self,
        key: &Secret,
        path: &str,
        extra: &[(&str, &str)],
    ) -> Result<serde_json::Value, TmdbError> {
        {
            let mut p = self.pacing.lock().await;
            let now = tokio::time::Instant::now();
            let spaced = p.0.map(|t| t + self.endpoint.min_interval);
            let next = match (spaced, p.1) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            if let Some(next) = next.filter(|n| *n > now) {
                tokio::time::sleep_until(next).await;
            }
            *p = (Some(tokio::time::Instant::now()), None);
        }
        let base = format!("{}{path}", self.endpoint.api_base.trim_end_matches('/'));
        let k = key.expose().trim();
        let v4 = k.starts_with("eyJ");
        let mut query = vec![("language", self.endpoint.language.as_str())];
        query.extend_from_slice(extra);
        if !v4 {
            query.push(("api_key", k));
        }
        let url = reqwest::Url::parse_with_params(&base, &query)
            .map_err(|_| TmdbError::Rejected("invalid TMDB URL".into()))?;
        let mut req = self.http.get(url).timeout(Duration::from_secs(30));
        if v4 {
            req = req.bearer_auth(k);
        }
        let r = req
            .send()
            .await
            .map_err(|e| TmdbError::Network(e.without_url().to_string()))?;
        let status = r.status().as_u16();
        match status {
            200 => r
                .json()
                .await
                .map_err(|e| TmdbError::Network(e.without_url().to_string())),
            401 => Err(TmdbError::InvalidKey),
            404 => Err(TmdbError::NotFound),
            429 => {
                let secs = r
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(10)
                    .clamp(1, 600);
                self.pacing.lock().await.1 =
                    Some(tokio::time::Instant::now() + Duration::from_secs(secs));
                Err(TmdbError::RateLimited(secs))
            }
            s if s >= 500 => Err(TmdbError::Network(format!("HTTP {s}"))),
            s => Err(TmdbError::Rejected(format!("HTTP {s}"))),
        }
    }

    async fn get_once(&self, key: &Secret, path: &str) -> Result<serde_json::Value, TmdbError> {
        self.get_once_query(key, path, &[]).await
    }

    async fn get_query(
        &self,
        key: &Secret,
        path: &str,
        extra: &[(&str, &str)],
    ) -> Result<serde_json::Value, TmdbError> {
        let mut delays = self.endpoint.retry_delays.iter();
        loop {
            match self.get_once_query(key, path, extra).await {
                Err(e) if e.retryable() => match delays.next() {
                    Some(d) => {
                        tracing::debug!(error = %e, "TMDB request failed; retrying");
                        tokio::time::sleep(*d).await;
                    }
                    None => return Err(e),
                },
                r => return r,
            }
        }
    }

    /// [`Self::get_once`] with retries for transient failures.
    async fn get(&self, key: &Secret, path: &str) -> Result<serde_json::Value, TmdbError> {
        self.get_query(key, path, &[]).await
    }

    /// Title, year, synopsis and poster of a film or series.
    pub async fn title(&self, key: &Secret, kind: Kind, id: i64) -> Result<TitleInfo, TmdbError> {
        let path = match kind {
            Kind::Movie => format!("/movie/{id}"),
            Kind::Series => format!("/tv/{id}"),
        };
        parse_title(kind, &self.get(key, &path).await?)
    }

    /// Name and air date of a series episode.
    pub async fn episode(
        &self,
        key: &Secret,
        id: i64,
        season: i64,
        episode: i64,
    ) -> Result<EpisodeInfo, TmdbError> {
        let v = self
            .get(key, &format!("/tv/{id}/season/{season}/episode/{episode}"))
            .await?;
        Ok(parse_episode(&v))
    }

    /// Checks the key with a cheap request.
    pub async fn check_key(&self, key: &Secret) -> Result<(), TmdbError> {
        self.get_once(key, "/configuration").await.map(|_| ())
    }

    /// Searches TMDB movies or TV shows (first page, non-adult).
    pub async fn search(
        &self,
        key: &Secret,
        kind: Kind,
        query: &str,
    ) -> Result<Vec<SearchCandidate>, TmdbError> {
        let path = match kind {
            Kind::Movie => "/search/movie",
            Kind::Series => "/search/tv",
        };
        let v = self
            .get_query(key, path, &[("query", query), ("include_adult", "false")])
            .await?;
        let mut out = Vec::new();
        for item in v["results"].as_array().into_iter().flatten() {
            let Some(id) = item["id"].as_i64() else {
                continue;
            };
            let (title_k, orig_k, date_k) = match kind {
                Kind::Movie => ("title", "original_title", "release_date"),
                Kind::Series => ("name", "original_name", "first_air_date"),
            };
            let title = item[title_k].as_str().unwrap_or("").trim().to_string();
            let original_title = item[orig_k].as_str().unwrap_or("").trim().to_string();
            if title.is_empty() && original_title.is_empty() {
                continue;
            }
            out.push(SearchCandidate {
                id,
                title: if title.is_empty() {
                    original_title.clone()
                } else {
                    title
                },
                original_title,
                year: item[date_k].as_str().and_then(year_of).unwrap_or(0),
                has_poster: item["poster_path"].as_str().is_some_and(|p| !p.is_empty()),
            });
        }
        Ok(out)
    }

    /// Finds a TMDB entry by IMDb ID (`tt...`).
    pub async fn find_by_imdb(
        &self,
        key: &Secret,
        imdb_id: &str,
    ) -> Result<Option<(Kind, i64)>, TmdbError> {
        let v = self
            .get_query(
                key,
                &format!("/find/{imdb_id}"),
                &[("external_source", "imdb_id")],
            )
            .await?;
        if let Some(id) = v["movie_results"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|m| m["id"].as_i64())
        {
            return Ok(Some((Kind::Movie, id)));
        }
        if let Some(id) = v["tv_results"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|m| m["id"].as_i64())
        {
            return Ok(Some((Kind::Series, id)));
        }
        Ok(None)
    }

    /// TMDB series linked to a TVDB series id, if TMDB knows it.
    pub async fn find_by_tvdb(&self, key: &Secret, tvdb_id: i64) -> Result<Option<i64>, TmdbError> {
        let v = self
            .get_query(
                key,
                &format!("/find/{tvdb_id}"),
                &[("external_source", "tvdb_id")],
            )
            .await?;
        // `tv_episode_results` may hold an unrelated episode with that number
        Ok(v["tv_results"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|m| m["id"].as_i64()))
    }
}

/// Candidate returned by [`TmdbClient::search`].
#[derive(Debug, Clone)]
pub struct SearchCandidate {
    pub id: i64,
    pub title: String,
    pub original_title: String,
    pub year: i32,
    pub has_poster: bool,
}

/// What still has to be asked to TMDB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    Title { kind: Kind, id: i64 },
    Episode { id: i64, season: i64, episode: i64 },
}

/// How a lookup ended, as stored in the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Title(TitleInfo),
    Episode(EpisodeInfo),
    NotFound,
    /// Transient failure: retried after a back-off.
    Failed,
}

/// The stored API key, if any.
pub fn api_key(s: &Store) -> Result<Option<Secret>, StoreError> {
    Ok(s.setting(KEY_API_KEY)?
        .filter(|k| !k.is_empty())
        .map(Secret::new))
}

/// Looks up up to `batch` missing entries and caches the answers. Returns how
/// many were looked up (0 = nothing to do, no key, or the key was rejected).
pub async fn fill_pending(
    store: &Store,
    client: &TmdbClient,
    batch: usize,
) -> Result<usize, StoreError> {
    let Some(key) = store.run(api_key).await? else {
        return Ok(0);
    };
    let n = crate::api::now();
    let wanted = store.run(move |s| s.tmdb_wanted(n, batch.max(1))).await?;
    let mut done = 0;
    let mut problem = None;
    for w in wanted {
        let result = match w {
            Wanted::Title { kind, id } => client.title(&key, kind, id).await.map(Fetched::Title),
            Wanted::Episode {
                id,
                season,
                episode,
            } => client
                .episode(&key, id, season, episode)
                .await
                .map(Fetched::Episode),
        };
        let fetched = match result {
            Ok(f) => {
                problem = Some(None);
                f
            }
            Err(TmdbError::NotFound) => {
                problem = Some(None);
                Fetched::NotFound
            }
            Err(TmdbError::InvalidKey) => {
                problem = Some(Some("invalid_key"));
                break;
            }
            Err(e) => {
                tracing::warn!(error = %e, "TMDB lookup failed; will retry later");
                problem = Some(Some("network"));
                Fetched::Failed
            }
        };
        let n = crate::api::now();
        store.run(move |s| s.tmdb_save(w, fetched, n)).await?;
        done += 1;
    }
    if let Some(p) = problem {
        store.run(move |s| s.set_setting(KEY_LAST_ERROR, p)).await?;
    }
    // A rejected key stops the round: wait for a new key instead of retrying.
    Ok(if problem == Some(Some("invalid_key")) {
        0
    } else {
        done
    })
}

/// Keeps the cache filled in the background. Wakes up when `wake` is
/// notified (new links, new key) or every [`TmdbEndpoint::idle`].
pub fn spawn_filler(
    store: Store,
    client: Arc<TmdbClient>,
    wake: Arc<tokio::sync::Notify>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let done = match fill_pending(&store, &client, 20).await {
                Ok(n) => n,
                Err(e) => {
                    tracing::error!(error = %e, "TMDB filler failed");
                    0
                }
            };
            let norm_done =
                match crate::identify::identify_and_normalize_pending(&store, &client, 20).await {
                    Ok(n) => n,
                    Err(e) => {
                        tracing::error!(error = %e, "catalog identification/normalization failed");
                        0
                    }
                };
            if done == 0 && norm_done == 0 {
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(client.endpoint.idle) => {}
                }
            }
        }
    })
}

/// TMDB data attached to a catalog entry, a job or a worker's current job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TmdbView {
    pub title: Option<String>,
    pub year: Option<i32>,
    pub overview: Option<String>,
    /// Full `image.tmdb.org` URL (w342).
    pub poster: Option<String>,
    /// Series only.
    pub episode_name: Option<String>,
    /// `ok`, `not_found`, `pending` (not looked up yet) or `error`.
    pub status: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys() {
        assert!(valid_api_key("0123456789abcdef0123456789ABCDEF"));
        assert!(!valid_api_key("0123456789abcdef"));
        assert!(!valid_api_key("0123456789abcdef0123456789abcdeg"));
        let jwt = format!("eyJhbGciOiJIUzI1NiJ9.{}.sig_nat-ure", "a".repeat(40));
        assert!(valid_api_key(&jwt));
        assert!(!valid_api_key("eyJ.a b.c"));
    }

    #[test]
    fn posters_are_checked() {
        assert_eq!(
            clean_poster_path("/abc_D-1.jpg").as_deref(),
            Some("/abc_D-1.jpg")
        );
        assert_eq!(clean_poster_path("abc.jpg"), None);
        assert_eq!(clean_poster_path("/../x.jpg"), None);
        assert_eq!(clean_poster_path("/a.svg"), None);
        assert_eq!(clean_poster_path("//evil.example/a.jpg"), None);
        assert_eq!(
            poster_url("/a.jpg"),
            "https://image.tmdb.org/t/p/w342/a.jpg"
        );
    }

    #[test]
    fn parses_films_and_series() {
        let m = parse_title(
            Kind::Movie,
            &json!({"title": "Alien, el octavo pasajero", "release_date": "1979-05-25",
                "overview": "Una nave\ncomercial…", "poster_path": "/vfrQk5IPloGg1v9Rzbh2Eg3VGyM.jpg"}),
        )
        .unwrap();
        assert_eq!(m.title, "Alien, el octavo pasajero");
        assert_eq!(m.year, Some(1979));
        assert_eq!(m.overview.as_deref(), Some("Una nave comercial…"));
        assert!(m.poster_path.is_some());
        assert_eq!(m.release_date.as_deref(), Some("1979-05-25"));
        let s = parse_title(
            Kind::Series,
            &json!({"name": "", "original_name": "Dark", "first_air_date": "", "poster_path": null}),
        )
        .unwrap();
        assert_eq!(
            (s.title.as_str(), s.year, s.poster_path),
            ("Dark", None, None)
        );
        assert_eq!(s.release_date, None);
        assert!(parse_title(Kind::Movie, &json!({})).is_err());
        let long = parse_title(
            Kind::Movie,
            &json!({"title": "x", "overview": "palabra ".repeat(100)}),
        )
        .unwrap()
        .overview
        .unwrap();
        assert!(
            long.chars().count() <= MAX_OVERVIEW + 1 && long.ends_with('…'),
            "{long}"
        );
    }

    #[test]
    fn dates_are_checked() {
        assert_eq!(clean_date("2024-02-29").as_deref(), Some("2024-02-29"));
        assert_eq!(clean_date(" 2024-12-05 ").as_deref(), Some("2024-12-05"));
        for bad in [
            "",
            "2024",
            "2024-13-01",
            "2024-00-10",
            "2024-01-32",
            "24-01-01x",
            "2024/01/01",
            "1500-01-01",
        ] {
            assert_eq!(clean_date(bad), None, "{bad}");
        }
        let e = parse_episode(&json!({"name": "Piloto", "air_date": "2017-12-01"}));
        assert_eq!(
            (e.name.as_deref(), e.air_date.as_deref()),
            (Some("Piloto"), Some("2017-12-01"))
        );
        assert_eq!(
            parse_episode(&json!({"air_date": null})),
            EpisodeInfo::default()
        );
    }
}
