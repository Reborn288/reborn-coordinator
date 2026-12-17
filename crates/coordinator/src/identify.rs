//! Automatic identification, cross-checking (duration + audio languages) and
//! Palantir-style canonical naming (`normalized_name`) for catalog entries,
//! backed by the shared [`reborn_media`] engine and persisted in `catalog_files`
//! + `catalog_events`.

use crate::media::Kind;
use crate::store::{CatalogPendingItem, Store, StoreError};
use crate::tmdb::{Fetched, TmdbClient, TmdbError, Wanted, api_key};
use reborn_core::Secret;
use reborn_media::{
    AudioTrack, MatchSource, MatchStatus, MediaProbeInfo, ProbeSource, SubtitleTrack,
};

fn to_probe(m: &reborn_protocol::FileMediaInfo) -> MediaProbeInfo {
    MediaProbeInfo {
        source: ProbeSource::Native,
        width: m.width,
        height: m.height,
        video_codec: m.video_codec.clone(),
        hdr_format: m.hdr_format.clone(),
        audio: m
            .audio
            .iter()
            .map(|a| AudioTrack {
                codec: a.codec.clone(),
                channels: a.channels,
                language: a.language.clone(),
            })
            .collect(),
        subtitles: m
            .subtitles
            .iter()
            .map(|s| SubtitleTrack {
                language: s.language.clone(),
                forced: s.forced,
            })
            .collect(),
        duration_secs: m.duration_secs,
        container_title: m.container_title.clone(),
        container_ext: m.container_ext.clone(),
    }
}

fn extension_of(original_name: &str, probe: Option<&MediaProbeInfo>) -> String {
    if let Some((_, ext)) = original_name.rsplit_once('.')
        && reborn_media::parse::KNOWN_MEDIA_EXTENSIONS
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    {
        return ext.to_ascii_lowercase();
    }
    if let Some(p) = probe {
        if !p.container_ext.is_empty() {
            return p.container_ext.clone();
        }
        if p.width > 0 {
            return "mkv".into();
        }
    }
    String::new()
}

/// Non-video sidecar/recovery extensions that must never trigger TMDB lookups.
const NON_VIDEO_EXTENSIONS: &[&str] = &[
    "par2", "nfo", "sfv", "srt", "ass", "ssa", "sub", "sup", "idx", "vtt", "smi", "txt", "xml",
    "jpg", "jpeg", "png", "webp", "gif", "nzb", "zip", "rar", "7z", "md5", "sha256",
];

fn is_non_video_or_extra(
    original_name: &str,
    original_path: &[String],
    probe: Option<&MediaProbeInfo>,
) -> bool {
    let stem = reborn_media::parse::strip_media_extension(original_name);
    let folder = original_path.last().map(String::as_str).unwrap_or("");
    if reborn_media::parse::video_role(stem, folder) != reborn_media::parse::VideoRole::Main {
        return true;
    }
    if probe.is_some_and(|p| p.width > 0 || !p.video_codec.is_empty()) {
        return false;
    }
    if let Some((_, ext)) = original_name.rsplit_once('.')
        && NON_VIDEO_EXTENSIONS
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    {
        return true;
    }
    false
}

/// Processes up to `batch` catalog rows that lack `tmdb_id` or `normalized_name`.
pub async fn identify_and_normalize_pending(
    store: &Store,
    client: &TmdbClient,
    batch: usize,
) -> Result<usize, StoreError> {
    let Some(key) = store.run(api_key).await? else {
        return Ok(0);
    };
    let items = store
        .run(move |s| s.catalog_needing_normalization(batch.max(1)))
        .await?;
    let mut done = 0usize;
    for item in items {
        match process_item(store, client, &key, item).await {
            Ok(true) => done += 1,
            Ok(false) => {}
            Err(IdentifyError::InvalidKey) => break,
            Err(IdentifyError::Store(e)) => return Err(e),
            Err(IdentifyError::Transient(e)) => {
                tracing::warn!(error = %e, "catalog identification transient error; will retry");
            }
        }
    }
    Ok(done)
}

/// Immediately runs identification and Palantir normalization for a single
/// catalog entry (used by `POST /api/v1/admin/catalog/{id}/reidentify`).
pub async fn reidentify_one(
    store: &Store,
    client: &TmdbClient,
    id: i64,
) -> Result<bool, StoreError> {
    let Some(key) = store.run(api_key).await? else {
        return Ok(false);
    };
    let Some(item) = store.run(move |s| s.catalog_pending_item(id)).await? else {
        return Err(StoreError::NotFound);
    };
    match process_item(store, client, &key, item).await {
        Ok(v) => Ok(v),
        Err(IdentifyError::Store(e)) => Err(e),
        Err(IdentifyError::InvalidKey | IdentifyError::Transient(_)) => Ok(false),
    }
}

enum IdentifyError {
    InvalidKey,
    Transient(String),
    Store(StoreError),
}

impl From<StoreError> for IdentifyError {
    fn from(e: StoreError) -> Self {
        IdentifyError::Store(e)
    }
}

fn map_tmdb_err(e: TmdbError) -> IdentifyError {
    match e {
        TmdbError::InvalidKey => IdentifyError::InvalidKey,
        other => IdentifyError::Transient(other.to_string()),
    }
}

async fn ensure_tmdb_meta(
    store: &Store,
    client: &TmdbClient,
    key: &Secret,
    kind: Kind,
    tmdb_id: i64,
    season: Option<i64>,
    episode: Option<i64>,
) -> Result<Option<crate::store::CachedTmdbMeta>, IdentifyError> {
    if let Some(cached) = store
        .run(move |s| s.tmdb_cached_info(kind, tmdb_id, season, episode))
        .await?
        && (kind == Kind::Movie
            || season.is_none()
            || episode.is_none()
            || cached.episode_name.is_some())
    {
        return Ok(Some(cached));
    }
    let now = crate::api::now();
    match client.title(key, kind, tmdb_id).await {
        Ok(info) => {
            let fetched = Fetched::Title(info);
            store
                .run(move |s| s.tmdb_save(Wanted::Title { kind, id: tmdb_id }, fetched, now))
                .await?;
        }
        Err(TmdbError::NotFound) => {
            store
                .run(move |s| {
                    s.tmdb_save(Wanted::Title { kind, id: tmdb_id }, Fetched::NotFound, now)
                })
                .await?;
            return Ok(None);
        }
        Err(e) => return Err(map_tmdb_err(e)),
    }
    if let (Kind::Series, Some(se), Some(ep)) = (kind, season, episode) {
        match client.episode(key, tmdb_id, se, ep).await {
            Ok(info) => {
                let n2 = crate::api::now();
                store
                    .run(move |s| {
                        s.tmdb_save(
                            Wanted::Episode {
                                id: tmdb_id,
                                season: se,
                                episode: ep,
                            },
                            Fetched::Episode(info),
                            n2,
                        )
                    })
                    .await?;
            }
            Err(TmdbError::NotFound) => {}
            Err(e) => return Err(map_tmdb_err(e)),
        }
    }
    Ok(store
        .run(move |s| s.tmdb_cached_info(kind, tmdb_id, season, episode))
        .await?)
}

async fn process_item(
    store: &Store,
    client: &TmdbClient,
    key: &Secret,
    item: CatalogPendingItem,
) -> Result<bool, IdentifyError> {
    let probe = item.media_info.as_ref().map(to_probe);
    let now = crate::api::now();

    // Step 0: skip non-video sidecars (.par2/.nfo/.srt) and sample/extra clips
    // when the item has no explicit TMDB metadata from CSV/admin.
    if item.tmdb_id.is_none()
        && is_non_video_or_extra(&item.original_name, &item.original_path, probe.as_ref())
    {
        let id = item.id;
        store
            .run(move |s| {
                s.apply_catalog_identification(
                    id,
                    None,
                    None,
                    None,
                    None,
                    None,
                    "skipped_non_video",
                    "skipped",
                    &[],
                    "skipped",
                    Some("non-video sidecar or sample/extra"),
                    now,
                )
            })
            .await?;
        return Ok(true);
    }

    // Step 1: determine (kind, tmdb_id, season, episode, match_source, match_status)
    let (
        kind,
        tmdb_id,
        season,
        episode,
        match_source,
        match_status,
        event_type,
        extra_detail,
        (ext_tvdb, ext_imdb),
    ) = if let (Some(k), Some(tid)) = (item.kind, item.tmdb_id) {
        let src = item
            .match_source
            .clone()
            .unwrap_or_else(|| MatchSource::Csv.as_str().to_string());
        (
            k,
            tid,
            item.season,
            item.episode,
            src,
            MatchStatus::Confirmed.as_str().to_string(),
            "normalized",
            None,
            (None, None),
        )
    } else {
        match identify_unknown(client, key, &item, probe.as_ref()).await? {
            Identification::Matched {
                kind,
                tmdb_id,
                season,
                episode,
                source,
                detail,
                tvdb_id,
                imdb_id,
            } => (
                kind,
                tmdb_id,
                season,
                episode,
                source.as_str().to_string(),
                MatchStatus::Confirmed.as_str().to_string(),
                "identified",
                Some(detail),
                (tvdb_id, imdb_id),
            ),
            Identification::TvdbOnly {
                tvdb_id,
                season,
                episode,
                detail,
            } => {
                // Published under its TVDB id with the uploader's folder
                // name as title; an episode number is still required.
                let id = item.id;
                let (status, warnings) = if episode.is_some() {
                    (MatchStatus::Confirmed, vec!["tmdb_missing".to_string()])
                } else {
                    (
                        MatchStatus::NeedsReview,
                        vec!["tmdb_missing".to_string(), "episode_unknown".to_string()],
                    )
                };
                store
                    .run(move |s| {
                        s.set_catalog_external_ids(id, Some(tvdb_id), None)?;
                        s.apply_catalog_identification(
                            id,
                            Some(Kind::Series),
                            None,
                            season,
                            episode,
                            None,
                            MatchSource::TvdbTag.as_str(),
                            status.as_str(),
                            &warnings,
                            "identified",
                            Some(&detail),
                            now,
                        )
                    })
                    .await?;
                return Ok(true);
            }
            Identification::NeedsReview { source, detail } => {
                let id = item.id;
                let src = source.as_str().to_string();
                store
                    .run(move |s| {
                        s.apply_catalog_identification(
                            id,
                            None,
                            None,
                            None,
                            None,
                            None,
                            &src,
                            MatchStatus::NeedsReview.as_str(),
                            &[],
                            "needs_review",
                            Some(&detail),
                            now,
                        )
                    })
                    .await?;
                return Ok(true);
            }
            Identification::Unidentified { detail } => {
                let id = item.id;
                store
                    .run(move |s| {
                        s.apply_catalog_identification(
                            id,
                            None,
                            None,
                            None,
                            None,
                            None,
                            "unidentified_checked",
                            MatchStatus::Unidentified.as_str(),
                            &[],
                            "unidentified",
                            Some(&detail),
                            now,
                        )
                    })
                    .await?;
                return Ok(true);
            }
        }
    };

    // Step 2: load TMDB metadata and run cross-checks + Palantir formatting
    let Some(meta) = ensure_tmdb_meta(store, client, key, kind, tmdb_id, season, episode).await?
    else {
        // TMDB returned 404 (not found): mark `needs_review` so this row does
        // not re-query TMDB forever or starve older pending rows.
        let id = item.id;
        let warnings = vec!["tmdb_not_found".to_string()];
        let detail = format!("TMDB {} {} not found", kind.as_str(), tmdb_id);
        store
            .run(move |s| {
                s.apply_catalog_identification(
                    id,
                    Some(kind),
                    Some(tmdb_id),
                    season,
                    episode,
                    None,
                    &match_source,
                    MatchStatus::NeedsReview.as_str(),
                    &warnings,
                    "needs_review",
                    Some(&detail),
                    now,
                )
            })
            .await?;
        return Ok(true);
    };

    let mut warnings: Vec<String> = Vec::new();
    // Duration verification for movies
    if kind == Kind::Movie {
        let (_, mismatch) = reborn_media::score::duration_check(
            probe.as_ref().and_then(|p| p.duration_secs),
            meta.runtime_mins.map(|m| m as u64),
        );
        if mismatch {
            warnings.push("duration_mismatch".into());
        }
    }

    // Audio language cross-check (strip known TMDB title to avoid false hits)
    let fname_langs =
        reborn_media::lang::detect_filename_languages(&item.original_name, &[meta.title.as_str()]);
    let fallback_langs = if let Some(p) = &probe {
        let header_langs: Vec<String> = p.audio.iter().map(|a| a.language.clone()).collect();
        let xcheck = reborn_media::lang::cross_check_languages(&header_langs, &fname_langs);
        if xcheck.mismatch {
            warnings.push("audio_mismatch".into());
        }
        if xcheck.latino_hint {
            warnings.push("latino_audio".into());
        }
        keep_latino(xcheck.languages, &fname_langs)
    } else if !fname_langs.is_empty() {
        fname_langs
    } else if let Some(a) = &item.audio {
        reborn_media::lang::detect_filename_languages(a, &[])
    } else {
        Vec::new()
    };

    let fallback_fmt = item
        .quality
        .as_deref()
        .map(reborn_media::parse::detect_filename_resolution)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| reborn_media::parse::detect_filename_resolution(&item.original_name));
    let edition = reborn_media::parse::movie_edition(&item.original_name);
    let ext = extension_of(&item.original_name, probe.as_ref());

    // Series without a known episode number must NOT be named `01x01` or
    // auto-confirmed onto the public Newznab feed; flag for manual review.
    let mut final_status = match_status;
    let normalized = match kind {
        Kind::Movie => reborn_media::naming::format_palantir_movie(
            &meta.title,
            meta.year,
            &edition,
            tmdb_id,
            probe.as_ref(),
            &fallback_fmt,
            &fallback_langs,
            item.size,
            &ext,
        ),
        Kind::Series => {
            if let Some(ep) = episode {
                let se = season.unwrap_or(1);
                let ep_title = meta.episode_name.clone().unwrap_or_else(|| {
                    reborn_media::parse::clean_episode_title(&item.original_name, &meta.title)
                });
                reborn_media::naming::format_palantir_episode(
                    &meta.title,
                    meta.year,
                    tmdb_id,
                    se,
                    ep,
                    &ep_title,
                    probe.as_ref(),
                    &fallback_fmt,
                    &fallback_langs,
                    item.size,
                    &ext,
                )
            } else {
                final_status = MatchStatus::NeedsReview.as_str().to_string();
                warnings.push("episode_unknown".into());
                String::new()
            }
        }
    };

    let normalized_opt = (!normalized.is_empty()).then_some(normalized);
    let id = item.id;
    let detail = extra_detail
        .or_else(|| (!warnings.is_empty()).then(|| format!("warnings={}", warnings.join(","))));
    let audio = fallback_langs.join(",");
    store
        .run(move |s| {
            s.fill_catalog_media(id, Some(&fallback_fmt), Some(&audio))?;
            s.set_catalog_external_ids(id, ext_tvdb, ext_imdb.as_deref())?;
            s.apply_catalog_identification(
                id,
                Some(kind),
                Some(tmdb_id),
                season,
                episode,
                normalized_opt.as_deref(),
                &match_source,
                &final_status,
                &warnings,
                event_type,
                detail.as_deref(),
                now,
            )
        })
        .await?;
    Ok(true)
}

enum Identification {
    Matched {
        kind: Kind,
        tmdb_id: i64,
        season: Option<i64>,
        episode: Option<i64>,
        source: MatchSource,
        detail: String,
        /// Other ids learnt on the way, kept with the entry.
        tvdb_id: Option<i64>,
        imdb_id: Option<String>,
    },
    /// TMDB has no series for this TVDB id: publish it by TVDB alone
    /// rather than guess another title from the folder name.
    TvdbOnly {
        tvdb_id: i64,
        season: Option<i64>,
        episode: Option<i64>,
        detail: String,
    },
    NeedsReview {
        source: MatchSource,
        detail: String,
    },
    Unidentified {
        detail: String,
    },
}

async fn identify_unknown(
    client: &TmdbClient,
    key: &Secret,
    item: &CatalogPendingItem,
    probe: Option<&MediaProbeInfo>,
) -> Result<Identification, IdentifyError> {
    let rel_path = if item.original_path.is_empty() {
        item.original_name.clone()
    } else {
        format!("{}/{}", item.original_path.join("/"), item.original_name)
    };
    let parents_rev: Vec<&str> = item
        .original_path
        .iter()
        .rev()
        .map(String::as_str)
        .collect();
    let inferred_tv = item.kind == Some(Kind::Series)
        || (item.kind.is_none() && reborn_media::parse::looks_like_episode(&rel_path));
    let kind = if inferred_tv {
        Kind::Series
    } else {
        Kind::Movie
    };
    let pctx = reborn_media::parse::analyze_parent_folders(&parents_rev, inferred_tv);

    let (season, episode) = if kind == Kind::Series {
        let ep = reborn_media::parse::detect_episode(&rel_path, "");
        let se = if ep.season >= 0 {
            Some(i64::from(ep.season))
        } else {
            pctx.season.map(i64::from)
        };
        let e = ep.episodes.first().copied().map(i64::from);
        (se, e)
    } else {
        (None, None)
    };

    let tvdb_known = item.tvdb_id.filter(|v| *v > 0).or_else(|| {
        let f = reborn_media::parse::detect_tvdb_id(&item.original_name);
        let t = if f.is_empty() {
            pctx.tvdb_id.clone()
        } else {
            f
        };
        t.parse::<i64>().ok().filter(|v| *v > 0)
    });

    // 1. Explicit `[tmdbid=...]` / `{tmdb-...}` in filename or parent folders
    let tag_tmdb = {
        let f = reborn_media::parse::detect_tmdb_id(&item.original_name);
        if !f.is_empty() {
            f
        } else {
            pctx.tmdb_id.clone()
        }
    };
    if let Ok(tid) = tag_tmdb.parse::<i64>()
        && tid > 0
    {
        return Ok(Identification::Matched {
            kind,
            tmdb_id: tid,
            season,
            episode,
            source: MatchSource::TmdbTag,
            detail: format!("explicit tag tmdbid={tid}"),
            tvdb_id: tvdb_known,
            imdb_id: None,
        });
    }

    // 2. Explicit IMDb `tt...` id in filename or parent folders
    let tag_imdb = {
        let f = reborn_media::parse::detect_imdb_id(&item.original_name);
        if !f.is_empty() {
            f
        } else {
            pctx.imdb_id.clone()
        }
    };
    if reborn_media::parse::is_valid_imdb_id(&tag_imdb)
        && let Some((found_kind, tid)) = client
            .find_by_imdb(key, &tag_imdb)
            .await
            .map_err(map_tmdb_err)?
    {
        return Ok(Identification::Matched {
            kind: found_kind,
            tmdb_id: tid,
            season: if found_kind == Kind::Series {
                season
            } else {
                None
            },
            episode: if found_kind == Kind::Series {
                episode
            } else {
                None
            },
            source: MatchSource::ImdbTag,
            detail: format!("imdb={tag_imdb} -> tmdbid={tid}"),
            tvdb_id: tvdb_known,
            imdb_id: Some(tag_imdb),
        });
    }

    // 3. TVDB id from the uploader or a `[tvdbid=…]` tag (series only): the
    //    TMDB series linked to it, else the TVDB id alone. Never a guess by
    //    name: «Superman (1941)» once became TMDB's 1988 «Superman».
    if kind == Kind::Series
        && let Some(tvdb) = tvdb_known
    {
        return Ok(
            match client.find_by_tvdb(key, tvdb).await.map_err(map_tmdb_err)? {
                Some(tid) => Identification::Matched {
                    kind,
                    tmdb_id: tid,
                    season,
                    episode,
                    source: MatchSource::TvdbTag,
                    detail: format!("tvdb={tvdb} -> tmdbid={tid}"),
                    tvdb_id: Some(tvdb),
                    imdb_id: None,
                },
                None => Identification::TvdbOnly {
                    tvdb_id: tvdb,
                    season,
                    episode,
                    detail: format!("tvdb={tvdb}: TMDB has no such series"),
                },
            },
        );
    }

    // 4. Build candidate query sources in cascade order:
    //    filename (if not random) -> parent folders -> embedded MKV/MP4 container Title
    let mut queries: Vec<(MatchSource, String, i32)> = Vec::new();
    if !reborn_media::parse::looks_like_random_name(&item.original_name) {
        let (t, y) = reborn_media::parse::detect_clean_title_and_year(&item.original_name);
        if !t.trim().is_empty() {
            queries.push((MatchSource::Filename, t, y.parse().unwrap_or(0)));
        }
    }
    for folder in &pctx.folders {
        let (t, y) = reborn_media::parse::detect_clean_title_and_year(folder);
        if !t.trim().is_empty() {
            queries.push((MatchSource::ParentFolder, t, y.parse().unwrap_or(0)));
        }
    }
    if let Some(p) = probe
        && !p.container_title.trim().is_empty()
    {
        let (t, y) = reborn_media::parse::detect_clean_title_and_year(&p.container_title);
        if !t.trim().is_empty() {
            queries.push((MatchSource::ContainerTitle, t, y.parse().unwrap_or(0)));
        }
    }

    let mut best_ambiguous: Option<(MatchSource, String)> = None;
    for (src, raw_title, year) in queries {
        for variant in reborn_media::score::query_variants(&raw_title) {
            let candidates = client
                .search(key, kind, &variant)
                .await
                .map_err(map_tmdb_err)?;
            if candidates.is_empty() {
                continue;
            }
            let mut scored: Vec<(f32, &crate::tmdb::SearchCandidate)> = candidates
                .iter()
                .map(|c| {
                    let mut s = reborn_media::score::calculate_score(&variant, &c.title).max(
                        reborn_media::score::calculate_score(&variant, &c.original_title),
                    );
                    s -= reborn_media::score::year_penalty(year, c.year);
                    if !c.has_poster {
                        s -= 0.01;
                    }
                    (s, c)
                })
                .collect();
            scored.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.1.year.cmp(&b.1.year))
            });
            let (top_score, top) = scored[0];
            let tied = scored.len() > 1 && top_score == 1.0 && scored[1].0 == 1.0;
            // Always require a strong similarity threshold (1.0 for movies, 0.85
            // for series, even when only 1 candidate is returned) so weak matches
            // go to `needs_review` instead of publishing a wrong ID on Newznab.
            let threshold = if kind == Kind::Movie { 1.0 } else { 0.85 };
            // A year in the name that TMDB contradicts is another title
            // (a remake, a reboot), not a typo: leave it for review.
            let other_year = year_conflict(year, top.year);
            if !tied && top_score >= threshold && !other_year {
                // For movies without a year in the query, double-check runtime
                // against TMDB details (±5 min) when duration is known!
                if kind == Kind::Movie
                    && year == 0
                    && let Some(actual_secs) = probe.and_then(|p| p.duration_secs)
                    && let Ok(details) = client.title(key, Kind::Movie, top.id).await
                {
                    let (_, mismatch) = reborn_media::score::duration_check(
                        Some(actual_secs),
                        details.runtime_mins.map(|m| m as u64),
                    );
                    if mismatch {
                        best_ambiguous = Some((
                            src,
                            format!(
                                "candidate tmdbid={} ({}) rejected by duration ({}s vs {:?}m)",
                                top.id, top.title, actual_secs, details.runtime_mins
                            ),
                        ));
                        continue;
                    }
                }
                return Ok(Identification::Matched {
                    kind,
                    tmdb_id: top.id,
                    season,
                    episode,
                    source: src,
                    detail: format!(
                        "query={variant:?} score={top_score:.2} -> {} ({})",
                        top.title, top.year
                    ),
                    tvdb_id: None,
                    imdb_id: None,
                });
            }
            if top_score >= 0.65 && best_ambiguous.is_none() {
                best_ambiguous = Some((
                    src,
                    format!(
                        "ambiguous query={variant:?} top={} ({}) tmdbid={} score={top_score:.2}",
                        top.title, top.year, top.id
                    ),
                ));
            }
        }
    }

    if let Some((source, detail)) = best_ambiguous {
        Ok(Identification::NeedsReview { source, detail })
    } else {
        Ok(Identification::Unidentified {
            detail: format!("no TMDB match for {:?}", item.original_name),
        })
    }
}

/// True when the year in the name and TMDB's year are both known and more
/// than two years apart.
fn year_conflict(wanted: i32, found: i32) -> bool {
    wanted > 0 && found > 0 && (wanted - found).abs() > 2
}

/// Latin American Spanish (`lat`) is never merged into `spa`: when the name
/// says Latino, the header's `spa` track is the Latino one, unless the name
/// also lists Castilian, in which case both are kept.
fn keep_latino(mut langs: Vec<String>, fname_langs: &[String]) -> Vec<String> {
    if !fname_langs.iter().any(|l| l == "lat") || langs.iter().any(|l| l == "lat") {
        return langs;
    }
    let castilian = fname_langs.iter().any(|l| l == "spa");
    match langs.iter().position(|l| l == "spa") {
        Some(i) if castilian => langs.insert(i + 1, "lat".into()),
        Some(i) => langs[i] = "lat".into(),
        None => langs.push("lat".into()),
    }
    langs
}

#[cfg(test)]
mod latino_tests {
    use super::keep_latino;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn latino_is_never_merged_into_spanish() {
        assert_eq!(
            keep_latino(v(&["spa", "eng"]), &v(&["lat", "eng"])),
            v(&["lat", "eng"])
        );
        assert_eq!(
            keep_latino(v(&["spa", "eng"]), &v(&["spa", "lat", "eng"])),
            v(&["spa", "lat", "eng"])
        );
        assert_eq!(keep_latino(v(&["eng"]), &v(&["lat"])), v(&["eng", "lat"]));
        assert_eq!(keep_latino(v(&["spa"]), &v(&["spa"])), v(&["spa"]));
    }
}
