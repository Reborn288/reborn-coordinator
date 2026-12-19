//! Worker routes of the uploaders' «Catálogo» tab (see
//! [`crate::store`]'s `uploader_browse`): browse, facets, the further
//! versions of a title, and the NZB of a version to watch it.
//!
//! A version is named by a short-lived token signed with a key of this
//! process and bound to the worker it was given to, so the NZB route only
//! serves what the catalogue listed to that worker, for a few hours. The
//! NZB is for the app's player: each worker gets [`PREVIEWS_PER_HOUR`].

use crate::api::{ApiError, ApiResult, Shared, WorkerId, now, stored_nzb};
use axum::Json;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use reborn_protocol as proto;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a preview token works.
const TOKEN_TTL_SECS: i64 = 12 * 3600;
/// NZBs a worker may open to watch per hour.
pub const PREVIEWS_PER_HOUR: usize = 120;
/// How long a browse page is reused for the same worker and filters.
const BROWSE_CACHE: Duration = Duration::from_secs(60);
const BROWSE_CACHE_ENTRIES: usize = 128;
/// How long the filter values are reused.
const FACETS_CACHE: Duration = Duration::from_secs(600);

/// State of the catalogue tab routes.
pub struct UploaderCatalog {
    secret: [u8; 32],
    browse: Mutex<HashMap<String, (Instant, Arc<proto::CatalogBrowseResponse>)>>,
    facets: tokio::sync::Mutex<Option<(Instant, Arc<proto::CatalogFacetsResponse>)>>,
    previews: Mutex<HashMap<String, VecDeque<Instant>>>,
    /// Browse queries at once: they read the whole filter table.
    slots: tokio::sync::Semaphore,
}

impl Default for UploaderCatalog {
    fn default() -> Self {
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).expect("random key for catalogue previews");
        Self {
            secret,
            browse: Mutex::default(),
            facets: tokio::sync::Mutex::default(),
            previews: Mutex::default(),
            slots: tokio::sync::Semaphore::new(2),
        }
    }
}

impl UploaderCatalog {
    fn signature(&self, worker: &str, nzb: &str, expires: i64) -> String {
        let mut h = Sha256::new();
        h.update(self.secret);
        h.update(worker.as_bytes());
        h.update([0]);
        h.update(nzb.as_bytes());
        h.update([0]);
        h.update(expires.to_be_bytes());
        data_encoding::BASE32_NOPAD
            .encode(&h.finalize()[..15])
            .to_ascii_lowercase()
    }

    /// The preview token of `nzb` for `worker`, valid until `expires`.
    pub fn token(&self, worker: &str, nzb: &str, expires: i64) -> String {
        format!("{nzb}.{expires}.{}", self.signature(worker, nzb, expires))
    }

    /// The NZB a token of `worker` names, if it is genuine and not expired.
    pub fn check(&self, worker: &str, token: &str, now: i64) -> Option<String> {
        let mut parts = token.splitn(3, '.');
        let (nzb, expires, sig) = (parts.next()?, parts.next()?, parts.next()?);
        let expires: i64 = expires.parse().ok()?;
        if expires < now || nzb.is_empty() || nzb.len() > 64 {
            return None;
        }
        let expected = self.signature(worker, nzb, expires);
        // Constant-time comparison.
        let same = expected.len() == sig.len()
            && expected
                .bytes()
                .zip(sig.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0;
        same.then(|| nzb.to_string())
    }

    /// Counts one preview of `worker`; false over [`PREVIEWS_PER_HOUR`].
    fn allow_preview(&self, worker: &str) -> bool {
        let mut map = self.previews.lock().unwrap();
        let now = Instant::now();
        let hour = Duration::from_secs(3600);
        map.retain(|_, q| {
            while q.front().is_some_and(|t| now.duration_since(*t) > hour) {
                q.pop_front();
            }
            !q.is_empty()
        });
        let q = map.entry(worker.to_string()).or_default();
        if q.len() >= PREVIEWS_PER_HOUR {
            return false;
        }
        q.push_back(now);
        true
    }
}

fn token_fn(st: &Shared, worker: &str, now: i64) -> impl Fn(&str) -> String + Send + 'static {
    let st = Arc::clone(st);
    let worker = worker.to_string();
    let expires = now + TOKEN_TTL_SECS;
    move |nzb: &str| st.uploader_catalog.token(&worker, nzb, expires)
}

pub async fn catalog_browse(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Json(req): Json<proto::CatalogBrowseRequest>,
) -> ApiResult<Json<proto::CatalogBrowseResponse>> {
    let key = format!(
        "{worker}\n{}",
        serde_json::to_string(&req).unwrap_or_default()
    );
    if let Some((at, page)) = st.uploader_catalog.browse.lock().unwrap().get(&key)
        && at.elapsed() < BROWSE_CACHE
    {
        return Ok(Json((**page).clone()));
    }
    let _slot = st
        .uploader_catalog
        .slots
        .acquire()
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "busy", "busy".into()))?;
    let n = now();
    let token = token_fn(&st, &worker, n);
    let owner = worker.clone();
    let page = st
        .store
        .run(move |s| s.uploader_catalog_browse(&owner, &req, n, &token))
        .await?;
    let page = Arc::new(page);
    {
        let mut cache = st.uploader_catalog.browse.lock().unwrap();
        cache.retain(|_, (at, _)| at.elapsed() < BROWSE_CACHE);
        if cache.len() >= BROWSE_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(key, (Instant::now(), Arc::clone(&page)));
    }
    Ok(Json((*page).clone()))
}

pub async fn catalog_title_versions(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Json(req): Json<proto::CatalogTitleVersionsRequest>,
) -> ApiResult<Json<proto::CatalogTitleVersionsResponse>> {
    let n = now();
    let token = token_fn(&st, &worker, n);
    Ok(Json(
        st.store
            .run(move |s| s.uploader_catalog_title_versions(&worker, &req, n, &token))
            .await?,
    ))
}

pub async fn catalog_facets(
    State(st): State<Shared>,
    Json(_): Json<proto::CatalogFacetsRequest>,
) -> ApiResult<Json<proto::CatalogFacetsResponse>> {
    let mut cached = st.uploader_catalog.facets.lock().await;
    if let Some((at, facets)) = cached.as_ref()
        && at.elapsed() < FACETS_CACHE
    {
        return Ok(Json((**facets).clone()));
    }
    let facets = Arc::new(st.store.run(|s| s.uploader_catalog_facets()).await?);
    // Not kept while still filling: the counts grow.
    if facets.complete {
        *cached = Some((Instant::now(), Arc::clone(&facets)));
    }
    Ok(Json((*facets).clone()))
}

pub async fn catalog_preview(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Json(req): Json<proto::CatalogPreviewRequest>,
) -> ApiResult<Json<proto::CatalogPreviewResponse>> {
    let Some(nzb) = st.uploader_catalog.check(&worker, &req.preview, now()) else {
        return Err(ApiError(
            StatusCode::GONE,
            "preview_expired",
            "preview token expired or invalid".into(),
        ));
    };
    let id = nzb.clone();
    let Some(name) = st
        .store
        .run(move |s| s.uploader_catalog_preview(&id))
        .await?
    else {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "preview_unavailable",
            "version not available".into(),
        ));
    };
    if !st.uploader_catalog.allow_preview(&worker) {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "preview_limit",
            "too many previews, try again later".into(),
        ));
    }
    let xml = stored_nzb(&st, nzb.clone()).await?;
    tracing::info!(worker = %worker, nzb = %nzb, "uploader catalogue preview");
    Ok(Json(proto::CatalogPreviewResponse {
        nzb_xml: String::from_utf8_lossy(&xml).into_owned(),
        name,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_bound_to_worker_nzb_and_time() {
        let c = UploaderCatalog::default();
        let t = c.token("w1", "abc234", 1_000);
        assert_eq!(c.check("w1", &t, 999).as_deref(), Some("abc234"));
        assert_eq!(c.check("w1", &t, 1_001), None, "expired");
        assert_eq!(c.check("w2", &t, 999), None, "another worker");
        let forged = t.replacen("abc234", "abc235", 1);
        assert_eq!(c.check("w1", &forged, 999), None, "another nzb");
        let later = t.replacen(".1000.", ".9999.", 1);
        assert_eq!(c.check("w1", &later, 999), None, "longer life");
        assert_eq!(c.check("w1", "garbage", 0), None);
        assert_eq!(
            UploaderCatalog::default().check("w1", &t, 999),
            None,
            "key of another process"
        );
    }

    #[test]
    fn previews_are_limited_per_worker() {
        let c = UploaderCatalog::default();
        for _ in 0..PREVIEWS_PER_HOUR {
            assert!(c.allow_preview("w1"));
        }
        assert!(!c.allow_preview("w1"));
        assert!(c.allow_preview("w2"));
    }
}
