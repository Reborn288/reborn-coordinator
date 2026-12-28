//! HTTP API (Axum). Worker endpoints use Bearer tokens; admin endpoints use
//! a session cookie plus a CSRF header for every state-changing request.

use crate::store::{ExternalNzbBatch, Store, StoreError};
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use reborn_protocol as proto;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SESSION_COOKIE: &str = "reborn_session";
/// Browsers keep a cookie 400 days at most. Every visit starts it over, so a
/// session in use only ends by logging out or changing the password.
pub const SESSION_TTL: i64 = 400 * 86_400;
/// How long a computed community view is reused for every requester: the
/// coordinator does the work at most once per period, whatever the number
/// of collaborators looking at it.
pub const COMMUNITY_CACHE: Duration = Duration::from_secs(15);
/// Requests per minute to the public API (searches and NZB downloads
/// together): per key by default (each key may have its own), and per IP for
/// requests without a valid key.
pub const PUBLIC_API_PER_MINUTE: u32 = 120;
/// Requests per minute and address to any route (at most a sixth of it at
/// once, see [`crate::public_keys::Buckets`]).
pub const GLOBAL_PER_MINUTE: u32 = 600;
/// How often the usage counted per API key is written to the database.
pub const API_KEY_USAGE_FLUSH: Duration = Duration::from_secs(60);

pub struct AppConfig {
    pub nzb_dir: PathBuf,
    /// SHA-256 of `salt || password`, salt random per process.
    pub admin_password_hash: [u8; 32],
    pub admin_salt: [u8; 16],
    /// Add `Secure` to cookies (enable when served over HTTPS).
    pub secure_cookies: bool,
    /// Honour `X-Forwarded-For` (only behind a trusted reverse proxy).
    pub trust_proxy: bool,
    pub offline_after_secs: i64,
    pub recommended: proto::RecommendedLimits,
    /// Telegram bot API endpoint for NZB backups (configured in the panel).
    pub telegram: crate::telegram::TelegramEndpoint,
}

pub struct AppState {
    pub store: Store,
    pub cfg: AppConfig,
    pub indexers: Vec<reborn_indexers::NewznabClient>,
    /// Last search results by (indexer, guid): the NZB URL (with API key)
    /// stays server-side.
    candidates: Mutex<HashMap<(String, String), reborn_indexers::Candidate>>,
    /// Every route, per address: [`GLOBAL_PER_MINUTE`] in short bursts.
    limiter: crate::public_keys::Buckets<IpAddr>,
    /// Per-IP limit of the public API for requests without a valid key
    /// (keys have their own limit, see [`crate::public_keys`]).
    public_limiter: crate::public_keys::Buckets<IpAddr>,
    /// API keys of the public API, their limits and usage counters.
    pub public_keys: crate::public_keys::PublicKeys,
    /// Downloads already counted today, for "popular" (see [`GrabSeen`]).
    grab_seen: GrabSeen,
    login_failures: RateLimiter,
    /// Failed logins from all addresses (defence against IP rotation).
    login_failures_global: Mutex<(Instant, u32)>,
    complete_slots: Arc<tokio::sync::Semaphore>,
    pub(crate) telegram: Option<Arc<crate::telegram::TelegramClient>>,
    /// Last community view and when it was computed (see [`COMMUNITY_CACHE`]).
    community: tokio::sync::Mutex<Option<(Instant, Arc<crate::store::CommunitySnapshot>)>>,
    /// TMDB metadata (posters, titles); used only once a key is configured.
    pub tmdb: Option<Arc<crate::tmdb::TmdbClient>>,
    /// Wakes the TMDB filler (new links, new key).
    pub tmdb_wake: Arc<tokio::sync::Notify>,
    /// Telegram bots that talk (Ajustes → Bots).
    pub bots: Option<Arc<crate::bots::Bots>>,
    /// The Telegram summary's options changed.
    stats_wake: Arc<tokio::sync::Notify>,
    /// Wakes the replica verifier (new NZB, new account, check-now).
    pub replica_wake: Arc<tokio::sync::Notify>,
    /// Signed self-updater for the coordinator binary (+ embedded admin panel).
    pub updater: Arc<reborn_updater::Updater>,
    /// The uploaders' «Catálogo» tab: preview key, caches and limits.
    pub(crate) uploader_catalog: crate::uploader_catalog::UploaderCatalog,
}

pub type Shared = Arc<AppState>;

pub fn now() -> i64 {
    reborn_core::now_unix()
}

/// Fixed-window per-key counter.
struct RateLimiter {
    window: Duration,
    max: u32,
    map: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl RateLimiter {
    fn new(window: Duration, max: u32) -> Self {
        Self {
            window,
            max,
            map: Mutex::new(HashMap::new()),
        }
    }
    /// Counts a hit; returns false when over the limit.
    fn hit(&self, ip: IpAddr) -> bool {
        let mut m = self.map.lock().unwrap();
        if m.len() > 100_000 {
            let w = self.window;
            m.retain(|_, (t, _)| t.elapsed() < w);
        }
        let e = m.entry(ip).or_insert((Instant::now(), 0));
        if e.0.elapsed() >= self.window {
            *e = (Instant::now(), 0);
        }
        e.1 += 1;
        e.1 <= self.max
    }
    fn exceeded(&self, ip: IpAddr) -> bool {
        let m = self.map.lock().unwrap();
        m.get(&ip)
            .is_some_and(|(t, n)| t.elapsed() < self.window && *n >= self.max)
    }
}

/// Counts at most one download per address, NZB and UTC day, so one client
/// cannot push a title up the "popular" list. Kept in memory only (never
/// stored) and forgotten at the end of the day.
struct GrabSeen {
    seen: Mutex<(i64, std::collections::HashSet<(IpAddr, String)>)>,
}

/// Distinct downloads remembered per day; past it nothing more is counted.
const GRAB_SEEN_MAX: usize = 200_000;

impl GrabSeen {
    fn new() -> Self {
        Self {
            seen: Mutex::new((i64::MIN, std::collections::HashSet::new())),
        }
    }
    /// Whether this download is the first of the day from `ip` for `nzb_id`.
    fn first(&self, ip: IpAddr, nzb_id: &str, now: i64) -> bool {
        let day = crate::store::public_day(now);
        let mut g = self.seen.lock().unwrap();
        if g.0 != day {
            *g = (day, std::collections::HashSet::new());
        }
        if g.1.len() >= GRAB_SEEN_MAX {
            return false;
        }
        g.1.insert((ip, nzb_id.to_string()))
    }
}

pub fn hash_password(salt: &[u8; 16], pw: &str) -> [u8; 32] {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(salt);
    h.update(pw.as_bytes());
    h.finalize().into()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ───────────── errors ─────────────

pub struct ApiError(
    pub(crate) StatusCode,
    pub(crate) &'static str,
    pub(crate) String,
);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(proto::ApiErrorBody {
                error: self.2,
                code: self.1.into(),
            }),
        )
            .into_response()
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound => {
                ApiError(StatusCode::NOT_FOUND, "not_found", "not found".into())
            }
            StoreError::Unauthorized => ApiError(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "unauthorized".into(),
            ),
            StoreError::LeaseInvalid => ApiError(
                StatusCode::CONFLICT,
                "lease_invalid",
                "assignment is no longer valid; stop posting".into(),
            ),
            StoreError::Conflict => ApiError(
                StatusCode::CONFLICT,
                "conflict",
                "local publication job ID already has different NZB content".into(),
            ),
            StoreError::Invalid(m) => ApiError(StatusCode::BAD_REQUEST, "invalid", m),
            other => {
                tracing::error!(error = %other, "internal error");
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "internal error".into(),
                )
            }
        }
    }
}

pub(crate) type ApiResult<T> = Result<T, ApiError>;

fn bad(m: &str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid", m.into())
}

// ───────────── middleware ─────────────

/// Whether `peer` may be the reverse proxy: loopback or a private network
/// (same host, or a container network). A client that reaches the
/// coordinator directly from the Internet cannot choose its own address with
/// `X-Forwarded-For`, even with `trust_proxy` on.
fn proxy_peer(peer: IpAddr) -> bool {
    match peer.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

fn client_ip(st: &AppState, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    if st.cfg.trust_proxy
        && proxy_peer(peer.ip())
        && let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            // rightmost entry = address seen by our own reverse proxy;
            // leftmost entries are client-controlled
            .and_then(|v| v.rsplit(',').next())
            .and_then(|v| v.trim().parse().ok())
    {
        return ip;
    }
    peer.ip()
}

async fn rate_limit(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let ip = client_ip(&st, req.headers(), peer);
    if st
        .limiter
        .hit(&crate::public_keys::limit_addr(ip), GLOBAL_PER_MINUTE)
        .is_some()
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "30")],
            "too many requests",
        )
            .into_response();
    }
    next.run(req).await
}

async fn security_headers(req: Request<Body>, next: Next) -> Response {
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'self'; img-src 'self' data: https://image.tmdb.org; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

/// Authenticated worker id, inserted by [`worker_guard`].
#[derive(Clone)]
pub struct WorkerId(pub String);

/// Authenticates worker requests *before* their body is read, so
/// unauthenticated clients cannot make the server buffer large bodies.
/// Result submissions (large NZBs) are additionally limited in concurrency.
async fn worker_guard(State(st): State<Shared>, mut req: Request<Body>, next: Next) -> Response {
    // Passive UI queries should not keep an idle uploader online.
    let path = req.uri().path();
    let activity = ![
        "/community",
        "/profile",
        "/catalog-versions",
        "/local-publication-status",
        "/catalog-browse",
        "/catalog-facets",
        "/catalog-title-versions",
        "/catalog-preview",
    ]
    .iter()
    .any(|suffix| path.ends_with(suffix));
    let id = match worker_auth(&st, req.headers(), activity).await {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    let _permit = if req.uri().path().ends_with("/complete") {
        match Arc::clone(&st.complete_slots).try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "10")],
                    "busy",
                )
                    .into_response();
            }
        }
    } else {
        None
    };
    req.extensions_mut().insert(WorkerId(id));
    next.run(req).await
}

async fn worker_auth(st: &Shared, headers: &HeaderMap, activity: bool) -> ApiResult<String> {
    let token = bearer(headers).ok_or(StoreError::Unauthorized)?.to_string();
    if token.len() > 200 {
        return Err(StoreError::Unauthorized.into());
    }
    let n = activity.then(now);
    let version = worker_version(headers);
    Ok(st
        .store
        .run(move |s| s.authenticate_worker_seen(&token, n, version.as_deref()))
        .await?)
}

/// App version from the worker's `User-Agent` (`reborn/<version>`), which
/// every worker sends on every request.
fn worker_version(headers: &HeaderMap) -> Option<String> {
    let ua = headers.get(header::USER_AGENT)?.to_str().ok()?;
    let v = ua.split_whitespace().next()?.strip_prefix("reborn/")?;
    (v.len() <= 32 && reborn_protocol::parse_version(v).is_some()).then(|| v.to_string())
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
}

async fn admin_guard(State(st): State<Shared>, req: Request<Body>, next: Next) -> Response {
    let Some(token) = cookie(req.headers(), SESSION_COOKIE) else {
        return ApiError::from(StoreError::Unauthorized).into_response();
    };
    let n = now();
    let key = st.cfg.admin_password_hash;
    let csrf = match st.store.run(move |s| s.session_csrf(&token, &key, n)).await {
        Ok(c) => c,
        Err(e) => return ApiError::from(e).into_response(),
    };
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let sent = req
            .headers()
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !ct_eq(sent.as_bytes(), csrf.as_bytes()) {
            return ApiError(
                StatusCode::FORBIDDEN,
                "csrf",
                "missing or invalid CSRF token".into(),
            )
            .into_response();
        }
    }
    next.run(req).await
}

// ───────────── worker endpoints ─────────────

async fn register(
    State(st): State<Shared>,
    Json(r): Json<proto::RegisterRequest>,
) -> ApiResult<Json<proto::RegisterResponse>> {
    if r.protocol_version != proto::PROTOCOL_VERSION {
        return Err(bad("unsupported protocol version"));
    }
    if r.enrollment_token.len() > 200 || r.worker_name.trim().is_empty() {
        return Err(bad("invalid registration"));
    }
    let n = now();
    let (id, token) = st
        .store
        .run(move |s| {
            s.register_worker(
                &r.enrollment_token,
                &r.worker_name,
                &r.platform,
                &r.app_version,
                n,
            )
        })
        .await?;
    Ok(Json(proto::RegisterResponse {
        worker_id: id,
        worker_token: token,
    }))
}

async fn worker_status(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<proto::StatusRequest>,
) -> ApiResult<StatusCode> {
    let n = now();
    st.store
        .run(move |s| s.set_worker_status(&id, r.status.as_str(), r.detail.as_deref(), n))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn claim(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<proto::ClaimRequest>,
) -> ApiResult<Json<proto::ClaimResponse>> {
    if r.protocol_version != proto::PROTOCOL_VERSION {
        return Err(bad("unsupported protocol version"));
    }
    let n = now();
    let (nzb, hoster) = (r.supports_nzb_source, r.supports_hoster_source);
    let outcome = st
        .store
        .run(move |s| {
            s.set_worker_source_account(&id, r.source_account.as_deref())?;
            s.claim_for_worker(
                &id,
                n,
                nzb,
                hoster,
                r.supports_replica_generation,
                r.prefetch,
            )
        })
        .await?;
    let resp = match outcome {
        crate::store::ClaimOutcome::Assigned(c) => proto::ClaimResponse {
            retry_after_secs: 0,
            assignment: Some(c.assignment),
            recommended_limits: st.cfg.recommended.clone(),
            accepts_par2_companions: true,
            update_required: false,
            min_worker_version: None,
        },
        crate::store::ClaimOutcome::Empty => proto::ClaimResponse {
            retry_after_secs: 60,
            assignment: None,
            recommended_limits: st.cfg.recommended.clone(),
            accepts_par2_companions: true,
            update_required: false,
            min_worker_version: None,
        },
        crate::store::ClaimOutcome::Outdated { min_version } => proto::ClaimResponse {
            retry_after_secs: 300,
            assignment: None,
            recommended_limits: st.cfg.recommended.clone(),
            accepts_par2_companions: true,
            update_required: true,
            min_worker_version: Some(min_version),
        },
    };
    Ok(Json(resp))
}

async fn check_duplicate(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<proto::DuplicateCheckQuery>,
) -> ApiResult<Json<proto::DuplicateCheckResponse>> {
    let n = now();
    let status = st
        .store
        .run(move |s| match r {
            proto::DuplicateCheckQuery::Assignment(r) => s.check_duplicate(&id, &r, n),
            proto::DuplicateCheckQuery::Local(r) => s.check_local_duplicate(&r),
        })
        .await?;
    Ok(Json(proto::DuplicateCheckResponse { status }))
}

async fn local_publication(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<proto::LocalPublicationRequest>,
) -> ApiResult<StatusCode> {
    if r.nzb_xml.len() > proto::MAX_NZB_BYTES {
        return Err(bad("NZB too large"));
    }
    let n = now();
    let dir = st.cfg.nzb_dir.clone();
    st.store
        .run(move |s| s.publish_local(&id, &r, &dir, n))
        .await?;
    st.replica_wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn uploader_catalog_versions(
    State(st): State<Shared>,
    Json(request): Json<proto::CatalogVersionsRequest>,
) -> ApiResult<Json<proto::CatalogVersionsResponse>> {
    Ok(Json(
        st.store
            .run(move |s| s.uploader_catalog_versions(request, now()))
            .await?,
    ))
}

async fn uploader_publication_status(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(request): Json<proto::LocalPublicationStatusRequest>,
) -> ApiResult<Json<proto::LocalPublicationStatusResponse>> {
    Ok(Json(
        st.store
            .run(move |s| s.uploader_publication_status(&id, request, now()))
            .await?,
    ))
}

async fn heartbeat(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<proto::HeartbeatRequest>,
) -> ApiResult<Json<proto::HeartbeatResponse>> {
    let n = now();
    let res = st
        .store
        .run(move |s| {
            // A paused queue stops new assignments; running jobs may finish.
            let sid = r.resolved.as_ref().and_then(|x| x.source_id.clone());
            // Display title: the main (largest) file of the link.
            let title = r
                .resolved
                .as_ref()
                .and_then(|x| x.files.iter().max_by_key(|f| f.size.unwrap_or(0)))
                .map(|f| f.name.clone());
            s.heartbeat_titled(
                &id,
                &r.assignment_id,
                &r.lease_token,
                &r.progress,
                sid.as_deref(),
                title.as_deref(),
                n,
            )
        })
        .await;
    match res {
        Ok((exp, stop)) => Ok(Json(proto::HeartbeatResponse {
            lease_expires_at: exp,
            stop,
        })),
        Err(StoreError::LeaseInvalid) => Ok(Json(proto::HeartbeatResponse {
            lease_expires_at: 0,
            stop: Some(proto::StopReason::LeaseLost),
        })),
        Err(e) => Err(e.into()),
    }
}

async fn complete(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<proto::CompleteRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    if r.nzb_xml.len() > proto::MAX_NZB_BYTES {
        return Err(bad("NZB too large"));
    }
    let n = now();
    // A debrid advert posted by an older worker: not published, and counted
    // as this account reporting the link down, so other accounts re-check it
    // and it is given up once enough of them agree. The worker gets a normal
    // answer and treats the result as delivered.
    if let Some(why) = crate::advert::advert_in(&r.files) {
        tracing::warn!(worker = %id, "{why}");
        let fail = proto::FailRequest {
            assignment_id: r.assignment_id.clone(),
            lease_token: r.lease_token.clone(),
            error: why.clone(),
            retryable: true,
            retry_after_secs: Some(crate::store::UNAVAILABLE_RECHECK_SECS),
            source_account: None,
            release: false,
            source_banned: false,
        };
        st.store.run(move |s| s.fail(&id, &fail, n)).await?;
        return Ok(Json(serde_json::json!({ "nzb_id": null, "rejected": why })));
    }
    let dir = st.cfg.nzb_dir.clone();
    let backup = (
        r.files
            .iter()
            .map(|f| crate::telegram::BackupFile {
                name: f.original_name.clone(),
                size: f.size,
                sha256: f.sha256.to_ascii_lowercase(),
            })
            .collect::<Vec<_>>(),
        r.nzb_xml.clone().into_bytes(),
    );
    let (nzb_id, newly) = st
        .store
        .run(move |s| s.complete_once(&id, &r, &dir, n))
        .await?;
    if newly {
        spawn_telegram_backup(&st, nzb_id.clone(), backup.0, backup.1, n);
        st.tmdb_wake.notify_one();
        st.replica_wake.notify_one();
    }
    Ok(Json(serde_json::json!({ "nzb_id": nzb_id })))
}

/// Telegram settings, if both are configured.
pub(crate) fn telegram_config(
    s: &Store,
) -> Result<Option<crate::telegram::TelegramConfig>, StoreError> {
    use crate::telegram::{KEY_CHAT, KEY_TOKEN, TelegramConfig};
    Ok(match (s.setting(KEY_TOKEN)?, s.setting(KEY_CHAT)?) {
        (Some(t), Some(c)) => Some(TelegramConfig {
            bot_token: reborn_core::Secret::new(t),
            chat_id: c,
        }),
        _ => None,
    })
}

/// Sends the NZB to Telegram in the background; failures are only logged
/// and recorded as events (the NZB is safe in the coordinator anyway).
fn spawn_telegram_backup(
    st: &Shared,
    nzb_id: String,
    files: Vec<crate::telegram::BackupFile>,
    xml: Vec<u8>,
    published_at: i64,
) {
    let Some(client) = st.telegram.clone() else {
        return;
    };
    let store = st.store.clone();
    tokio::spawn(async move {
        let cfg = match store.run(telegram_config).await {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(e) => {
                tracing::error!(error = %e, "cannot read Telegram settings");
                return;
            }
        };
        let title = files
            .first()
            .map(|f| f.name.clone())
            .unwrap_or_else(|| nzb_id.clone());
        let caption = crate::telegram::caption(&title, &files, published_at);
        let r = client.backup_nzb(&cfg, &title, xml, &caption).await;
        let (kind, detail) = match &r {
            Ok(()) => ("telegram_sent", nzb_id.clone()),
            Err(e) => {
                tracing::warn!(error = %e, nzb = %nzb_id, "Telegram backup failed");
                ("telegram_failed", format!("{nzb_id}: {e}"))
            }
        };
        let _ = store
            .run(move |s| {
                s.log_event(None, kind, Some(&detail), now());
                Ok(())
            })
            .await;
    });
}

async fn network_overview(State(st): State<Shared>) -> ApiResult<Json<proto::NetworkOverview>> {
    let (n, off) = (now(), st.cfg.offline_after_secs);
    let day_start = n - n.rem_euclid(86_400);
    Ok(Json(
        st.store
            .run(move |s| s.network_overview(n, off, day_start))
            .await?,
    ))
}

/// Progress of a manual upload (they have no assignment to report on).
async fn live_upload(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<crate::store::LiveUploadReport>,
) -> ApiResult<StatusCode> {
    let n = now();
    st.store
        .run(move |s| s.report_live_upload(&id, &r, n))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The nick this worker shows to other collaborators (empty = none).
async fn profile(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<proto::ProfileRequest>,
) -> ApiResult<StatusCode> {
    st.store
        .run(move |s| s.set_worker_nick(&id, r.nick.as_deref()))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Collaborators, ranking and catalog progress (see
/// [`proto::CommunityOverview`]), computed at most once per
/// [`COMMUNITY_CACHE`] for everyone.
async fn community(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
) -> ApiResult<Json<proto::CommunityOverview>> {
    let snapshot = {
        let mut cached = st.community.lock().await;
        match cached.as_ref() {
            Some((at, s)) if at.elapsed() < COMMUNITY_CACHE => Arc::clone(s),
            _ => {
                let (n, off) = (now(), st.cfg.offline_after_secs);
                let s = Arc::new(st.store.run(move |s| s.community(n, off)).await?);
                *cached = Some((Instant::now(), Arc::clone(&s)));
                s
            }
        }
    };
    Ok(Json(snapshot.view(&id)))
}

async fn fail(
    State(st): State<Shared>,
    Extension(WorkerId(id)): Extension<WorkerId>,
    Json(r): Json<proto::FailRequest>,
) -> ApiResult<StatusCode> {
    let n = now();
    st.store.run(move |s| s.fail(&id, &r, n)).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ───────────── admin endpoints ─────────────

#[derive(Deserialize)]
struct Login {
    password: String,
}

async fn login(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(l): Json<Login>,
) -> ApiResult<Response> {
    let ip = client_ip(&st, &headers, peer);
    const GLOBAL_WINDOW: Duration = Duration::from_secs(900);
    const GLOBAL_MAX: u32 = 50;
    let global_locked = {
        let mut g = st.login_failures_global.lock().unwrap();
        if g.0.elapsed() >= GLOBAL_WINDOW {
            *g = (Instant::now(), 0);
        }
        g.1 >= GLOBAL_MAX
    };
    if global_locked || st.login_failures.exceeded(ip) {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "locked",
            "too many failed logins; try again later".into(),
        ));
    }
    let ok = l.password.len() <= 1024
        && ct_eq(
            &hash_password(&st.cfg.admin_salt, &l.password),
            &st.cfg.admin_password_hash,
        );
    if !ok {
        st.login_failures.hit(ip);
        st.login_failures_global.lock().unwrap().1 += 1;
        tokio::time::sleep(Duration::from_millis(500)).await;
        return Err(StoreError::Unauthorized.into());
    }
    let n = now();
    let key = st.cfg.admin_password_hash;
    let (token, csrf) = st
        .store
        .run(move |s| s.create_session(&key, SESSION_TTL, n))
        .await?;
    Ok(session_response(&st, &token, &csrf))
}

/// The CSRF token for the panel, and the session cookie for another
/// [`SESSION_TTL`].
fn session_response(st: &Shared, token: &str, csrf: &str) -> Response {
    let secure = if st.cfg.secure_cookies {
        "; Secure"
    } else {
        ""
    };
    let c = format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_TTL}{secure}"
    );
    let mut r = Json(serde_json::json!({ "csrf": csrf })).into_response();
    if let Ok(c) = HeaderValue::from_str(&c) {
        r.headers_mut().insert(header::SET_COOKIE, c);
    }
    r
}

async fn logout(State(st): State<Shared>, headers: HeaderMap) -> ApiResult<Response> {
    if let Some(t) = cookie(&headers, SESSION_COOKIE) {
        let key = st.cfg.admin_password_hash;
        st.store.run(move |s| s.delete_session(&t, &key)).await?;
    }
    let mut r = StatusCode::NO_CONTENT.into_response();
    r.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("reborn_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"),
    );
    Ok(r)
}

/// Asked by the panel every time it opens: renews the session.
async fn session(State(st): State<Shared>, headers: HeaderMap) -> ApiResult<Response> {
    let t = cookie(&headers, SESSION_COOKIE).ok_or(StoreError::Unauthorized)?;
    let (n, key, token) = (now(), st.cfg.admin_password_hash, t.clone());
    let csrf = st
        .store
        .run(move |s| {
            let csrf = s.session_csrf(&token, &key, n)?;
            s.renew_session(&token, &key, SESSION_TTL, n)?;
            Ok(csrf)
        })
        .await?;
    Ok(session_response(&st, &t, &csrf))
}

#[derive(Deserialize)]
struct JobsQuery {
    state: Option<String>,
    kind: Option<crate::media::Kind>,
    search: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn list_jobs(
    State(st): State<Shared>,
    Query(q): Query<JobsQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let f = crate::store::JobFilter {
        state: q.state.filter(|v| !v.is_empty()),
        search: q.search.filter(|v| !v.is_empty()),
        kind: q.kind,
    };
    let (jobs, total) = st
        .store
        .run(move |s| {
            let (jobs, total) = s.jobs_page(&f, q.limit.unwrap_or(100), q.offset.unwrap_or(0))?;
            Ok((with_tmdb_jobs(s, jobs)?, total))
        })
        .await?;
    Ok(Json(serde_json::json!({ "jobs": jobs, "total": total })))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum BulkActionBody {
    Delete,
    Cancel,
    Retry,
    Priority,
}

/// Either `ids`, or `all: true` with the list filter (`state`, `search`, `kind`).
#[derive(Deserialize)]
struct BulkBody {
    action: BulkActionBody,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    all: bool,
    state: Option<String>,
    search: Option<String>,
    kind: Option<crate::media::Kind>,
    priority: Option<i64>,
}

async fn bulk_jobs(
    State(st): State<Shared>,
    Json(b): Json<BulkBody>,
) -> ApiResult<Json<crate::store::BulkReport>> {
    use crate::store::{BulkAction, JobFilter, JobSelection};
    let action = match b.action {
        BulkActionBody::Delete => BulkAction::Delete,
        BulkActionBody::Cancel => BulkAction::Cancel,
        BulkActionBody::Retry => BulkAction::Retry,
        BulkActionBody::Priority => {
            BulkAction::Priority(b.priority.ok_or_else(|| bad("priority required"))?)
        }
    };
    let selection = match (b.all, b.ids.is_empty()) {
        (true, true) => JobSelection::Filter(JobFilter {
            state: b.state.filter(|v| !v.is_empty()),
            search: b.search.filter(|v| !v.is_empty()),
            kind: b.kind,
        }),
        (false, false) => JobSelection::Ids(b.ids),
        _ => return Err(bad("give either ids or all")),
    };
    let n = now();
    Ok(Json(
        st.store
            .run(move |s| s.bulk_jobs(&selection, action, n))
            .await?,
    ))
}

#[derive(Deserialize)]
struct ImportBody {
    text: String,
    /// Films or series: decides the column format (see `media`).
    kind: crate::media::Kind,
}

async fn import_links(
    State(st): State<Shared>,
    Json(b): Json<ImportBody>,
) -> ApiResult<Json<crate::store::ImportReport>> {
    let n = now();
    let report = st
        .store
        .run(move |s| s.import_typed(&b.text, b.kind, n))
        .await?;
    st.tmdb_wake.notify_one();
    Ok(Json(report))
}

async fn cancel_job(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let n = now();
    st.store.run(move |s| s.cancel_job(&id, n)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_job_meta(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(m): Json<crate::media::MediaMeta>,
) -> ApiResult<StatusCode> {
    let n = now();
    st.store.run(move |s| s.set_job_meta(&id, m, n)).await?;
    st.tmdb_wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn set_catalog_meta(
    State(st): State<Shared>,
    Path(id): Path<i64>,
    Json(m): Json<crate::media::MediaMeta>,
) -> ApiResult<StatusCode> {
    st.store.run(move |s| s.set_catalog_meta(id, m)).await?;
    st.tmdb_wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_job(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let n = now();
    st.store.run(move |s| s.delete_job(&id, n)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct UnavailableBody {
    kind: crate::media::Kind,
    /// false = only count the jobs that would go back to the queue.
    #[serde(default)]
    apply: bool,
}

/// Jobs of one kind whose link was reported down go back to the queue as
/// new (attempts, error, delay and down reports cleared).
async fn reset_unavailable(
    State(st): State<Shared>,
    Json(b): Json<UnavailableBody>,
) -> ApiResult<Json<crate::store::UnavailableReset>> {
    let n = now();
    Ok(Json(
        st.store
            .run(move |s| s.reset_unavailable(b.kind, b.apply, n))
            .await?,
    ))
}

async fn retry_job(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let n = now();
    st.store.run(move |s| s.retry_job(&id, n)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct PriorityBody {
    priority: i64,
}

async fn set_priority(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(b): Json<PriorityBody>,
) -> ApiResult<StatusCode> {
    let n = now();
    st.store
        .run(move |s| s.set_priority(&id, b.priority, n))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn pause_queue(State(st): State<Shared>) -> ApiResult<StatusCode> {
    st.store.run(|s| s.set_queue_paused(true)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn resume_queue(State(st): State<Shared>) -> ApiResult<StatusCode> {
    st.store.run(|s| s.set_queue_paused(false)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_workers(State(st): State<Shared>) -> ApiResult<Json<serde_json::Value>> {
    let (n, off) = (now(), st.cfg.offline_after_secs);
    let (w, min_worker_version) = st
        .store
        .run(move |s| {
            let min_ver = s.setting(crate::store::KEY_MIN_WORKER_VERSION)?;
            let workers = s.list_workers(n, off)?;
            let mut activity = s.worker_activity(n)?;
            let views = s.tmdb_views(
                activity
                    .values()
                    .filter_map(|a| media_key(a.kind, a.tmdb_id, a.season, a.episode)),
            )?;
            let views = workers
                .into_iter()
                .map(|mut w| {
                    let current = activity.remove(&w.id);
                    // Its own status is the one of «Colaborar», which may be off.
                    if current.as_ref().is_some_and(|a| a.manual) && w.status != "disconnected" {
                        w.status = "transferring".into();
                    }
                    let current = current.map(|a| {
                        let tmdb = media_key(a.kind, a.tmdb_id, a.season, a.episode)
                            .and_then(|k| views.get(&k).cloned());
                        WithTmdb {
                            row: a,
                            tmdb,
                            display_title: None,
                            rounds: None,
                            replica: None,
                            uploader: None,
                        }
                    });
                    WorkerView { worker: w, current }
                })
                .collect::<Vec<_>>();
            Ok((views, min_ver))
        })
        .await?;
    Ok(Json(serde_json::json!({
        "workers": w,
        "min_worker_version": min_worker_version,
    })))
}

async fn revoke_worker(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let n = now();
    st.store.run(move |s| s.revoke_worker(&id, n)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_blocked_accounts(
    State(st): State<Shared>,
) -> ApiResult<Json<Vec<crate::store::BlockedAccount>>> {
    let n = now();
    Ok(Json(st.store.run(move |s| s.blocked_accounts(n)).await?))
}

async fn unblock_account(
    State(st): State<Shared>,
    Path(account): Path<String>,
) -> ApiResult<StatusCode> {
    let n = now();
    st.store
        .run(move |s| s.unblock_account(&account, n))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct EnrollBody {
    label: String,
    #[serde(default = "default_ttl_hours")]
    ttl_hours: i64,
}
fn default_ttl_hours() -> i64 {
    24
}

async fn create_enrollment(
    State(st): State<Shared>,
    Json(b): Json<EnrollBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let n = now();
    let ttl = b.ttl_hours.clamp(1, 24 * 30) * 3600;
    let t = st
        .store
        .run(move |s| s.create_enrollment_token(&b.label, ttl, n))
        .await?;
    Ok(Json(
        serde_json::json!({ "enrollment_token": t, "expires_in_secs": ttl }),
    ))
}

#[derive(Deserialize)]
struct CatalogQuery {
    search: Option<String>,
    confidence: Option<String>,
    kind: Option<crate::media::Kind>,
    limit: Option<i64>,
}

async fn catalog(
    State(st): State<Shared>,
    Query(q): Query<CatalogQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let c = st
        .store
        .run(move |s| {
            let rows = s.catalog_in(
                q.search.as_deref(),
                q.confidence.as_deref(),
                q.kind,
                q.limit.unwrap_or(100),
            )?;
            with_tmdb_catalog(s, rows)
        })
        .await?;
    Ok(Json(serde_json::json!({ "files": c })))
}

#[derive(Deserialize)]
struct CatalogTitlesQuery {
    search: Option<String>,
    confidence: Option<String>,
    kind: Option<crate::media::Kind>,
    replica: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

/// `GET /catalog/titles`: one page of titles with all their files (see
/// [`Store::catalog_titles`](crate::store::Store::catalog_titles)).
async fn catalog_titles(
    State(st): State<Shared>,
    Query(q): Query<CatalogTitlesQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let filter = crate::store::CatalogFilter {
        search: q.search,
        confidence: q.confidence,
        kind: q.kind,
        replica: q.replica,
    };
    let (files, total) = st
        .store
        .run(move |s| {
            let (rows, total) =
                s.catalog_titles(&filter, q.limit.unwrap_or(100), q.offset.unwrap_or(0))?;
            Ok((with_tmdb_catalog(s, rows)?, total))
        })
        .await?;
    Ok(Json(serde_json::json!({ "files": files, "total": total })))
}

async fn download_nzb(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<Response> {
    nzb_response(&st, id).await
}

/// The stored NZB `id` as plain XML, ready to download.
async fn nzb_response(st: &Shared, id: String) -> ApiResult<Response> {
    let name = format!("{id}.nzb");
    let bytes = stored_nzb(st, id).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-nzb".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

/// The plain XML of the stored NZB `id`.
pub(crate) async fn stored_nzb(st: &Shared, id: String) -> ApiResult<Vec<u8>> {
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
        || id.len() > 64
    {
        return Err(StoreError::NotFound.into());
    }
    let dir = st.cfg.nzb_dir.clone();
    let path = st.store.run(move |s| s.nzb_path(&dir, &id)).await?;
    let stored = tokio::fs::read(&path)
        .await
        .map_err(|_| ApiError::from(StoreError::NotFound))?;
    // Stored compressed (zstd); clients always get plain XML.
    let bytes = tokio::task::spawn_blocking(move || {
        crate::nzb_storage::decode(&stored, proto::MAX_NZB_BYTES)
    })
    .await
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "storage", e.to_string()))?;
    Ok(bytes)
}

async fn import_nzb(State(st): State<Shared>, body: String) -> ApiResult<Json<serde_json::Value>> {
    let n = now();
    let dir = st.cfg.nzb_dir.clone();
    let id = st
        .store
        .run(move |s| s.import_nzb(&body, "manual_import", None, "unverified", &dir, n))
        .await?;
    st.replica_wake.notify_one();
    Ok(Json(serde_json::json!({ "nzb_id": id })))
}

#[derive(Deserialize)]
struct ExternalNzbListQuery {
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn external_nzbs(
    State(st): State<Shared>,
    Query(query): Query<ExternalNzbListQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let (jobs, counts) = st
        .store
        .run(move |s| {
            let jobs = s.external_nzb_jobs(
                query.limit.unwrap_or(50).clamp(1, 200),
                query.offset.unwrap_or_default().max(0),
            )?;
            Ok((jobs, s.external_nzb_counts()?))
        })
        .await?;
    Ok(Json(serde_json::json!({ "jobs": jobs, "counts": counts })))
}

async fn enqueue_external_nzbs(
    State(st): State<Shared>,
    Json(body): Json<ExternalNzbBatch>,
) -> ApiResult<Json<serde_json::Value>> {
    let jobs = st
        .store
        .run(move |s| s.enqueue_external_nzbs(&body.items, now()))
        .await?;
    Ok(Json(serde_json::json!({ "jobs": jobs })))
}

async fn external_nzb_job(
    State(st): State<Shared>,
    Path(guid): Path<String>,
) -> ApiResult<Json<crate::store::ExternalNzbJob>> {
    Ok(Json(
        st.store.run(move |s| s.external_nzb_job(&guid)).await?,
    ))
}

async fn retry_external_nzb(
    State(st): State<Shared>,
    Path(guid): Path<String>,
) -> ApiResult<StatusCode> {
    st.store
        .run(move |s| s.retry_external_nzb(&guid, now()))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn stats(State(st): State<Shared>) -> ApiResult<Json<crate::store::Stats>> {
    let (n, off) = (now(), st.cfg.offline_after_secs);
    Ok(Json(st.store.run(move |s| s.stats(n, off)).await?))
}

/// Home page of the panel: today's figures and recent activity with covers.
async fn home(State(st): State<Shared>) -> ApiResult<Json<serde_json::Value>> {
    let (n, off) = (now(), st.cfg.offline_after_secs);
    Ok(Json(
        st.store
            .run(move |s| {
                let stats = s.stats(n, off)?;
                let day_start = n - n.rem_euclid(86_400);
                let recent = with_tmdb_catalog(s, s.catalog(None, None, 12)?)?;
                let active = with_tmdb_jobs(
                    s,
                    s.jobs_page(
                        &crate::store::JobFilter {
                            state: Some("running".into()),
                            ..Default::default()
                        },
                        12,
                        0,
                    )?
                    .0,
                )?;
                let upload_bps: i64 = s.worker_activity(n)?.values().map(|a| a.upload_bps).sum();
                // Across jobs, over the last minutes: not hidden by a worker
                // that is between two jobs at this very moment.
                let upload_bps_avg: i64 = s.worker_upload_rates(n)?.values().sum();
                let replica = s.replica_stats(n)?;
                let spools = s.replica_spools(n)?;
                Ok(serde_json::json!({
                    "stats": stats,
                    "replica": replica,
                    "spools": spools,
                    "published_today": s.published_since(day_start)?,
                    "upload_bps": upload_bps,
                    "upload_bps_avg": upload_bps_avg,
                    "recent": recent,
                    "active": active,
                }))
            })
            .await?,
    ))
}

async fn export(State(st): State<Shared>) -> ApiResult<Json<serde_json::Value>> {
    let (jobs, files) = st
        .store
        .run(|s| {
            Ok((
                s.list_jobs(None, None, 1000, 0)?,
                s.catalog(None, None, 1000)?,
            ))
        })
        .await?;
    Ok(Json(serde_json::json!({ "jobs": jobs, "catalog": files })))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
}

async fn search(
    State(st): State<Shared>,
    Query(q): Query<SearchQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let query = q.q.trim().to_string();
    if query.is_empty() || query.len() > 200 {
        return Err(bad("invalid query"));
    }
    // 1. internal catalog
    let qq = query.clone();
    let internal = st
        .store
        .run(move |s| s.catalog(Some(&qq), None, 50))
        .await?;
    // 2. external indexers (optional)
    let (cands, errs) = reborn_indexers::search_all(&st.indexers, &query).await;
    {
        let mut m = st.candidates.lock().unwrap();
        if m.len() > 5000 {
            m.clear();
        }
        for c in &cands {
            m.insert((c.indexer.clone(), c.guid.clone()), c.clone());
        }
    }
    let external: Vec<_> = cands
        .iter()
        .map(|c| serde_json::json!({ "indexer": c.indexer, "guid": c.guid, "title": c.title, "size": c.size,
            "category": c.category, "pub_date": c.pub_date, "match": "unverified" }))
        .collect();
    Ok(Json(serde_json::json!({
        "internal": internal,
        "external": external,
        "errors": errs.iter().map(|e| e.to_string()).collect::<Vec<_>>(),
        "indexers_configured": st.indexers.len(),
    })))
}

#[derive(Deserialize)]
struct ImportCandidate {
    indexer: String,
    guid: String,
}

async fn import_candidate(
    State(st): State<Shared>,
    Json(b): Json<ImportCandidate>,
) -> ApiResult<Json<serde_json::Value>> {
    let cand = st
        .candidates
        .lock()
        .unwrap()
        .get(&(b.indexer.clone(), b.guid.clone()))
        .cloned()
        .ok_or(StoreError::NotFound)?;
    let client = st
        .indexers
        .iter()
        .find(|c| c.cfg.name == b.indexer)
        .ok_or(StoreError::NotFound)?;
    let nzb = client
        .fetch_nzb(&cand)
        .await
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, "indexer", e.to_string()))?;
    let xml = nzb.to_xml().map_err(|e| bad(&e.to_string()))?;
    let (n, dir, name) = (now(), st.cfg.nzb_dir.clone(), b.indexer.clone());
    // Name/size similarity is not identity: imported as `probable` for review.
    let id = st
        .store
        .run(move |s| s.import_nzb(&xml, "indexer", Some(&name), "probable", &dir, n))
        .await?;
    st.replica_wake.notify_one();
    Ok(Json(
        serde_json::json!({ "nzb_id": id, "confidence": "probable" }),
    ))
}

#[derive(Deserialize)]
struct CatalogEventsQuery {
    catalog_file_id: Option<i64>,
    limit: Option<i64>,
}

async fn catalog_events(
    State(st): State<Shared>,
    Query(q): Query<CatalogEventsQuery>,
) -> ApiResult<Json<Vec<crate::store::CatalogEventRow>>> {
    let rows = st
        .store
        .run(move |s| s.catalog_events(q.catalog_file_id, q.limit.unwrap_or(100)))
        .await?;
    Ok(Json(rows))
}

async fn reidentify_catalog(
    State(st): State<Shared>,
    Path(id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = st
        .tmdb
        .clone()
        .ok_or_else(|| bad("TMDB client unavailable"))?;
    let updated = crate::identify::reidentify_one(&st.store, &client, id).await?;
    Ok(Json(serde_json::json!({ "updated": updated })))
}

async fn delete_catalog(State(st): State<Shared>, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    let n = now();
    let removed = st.store.run(move |s| s.delete_catalog(id, n)).await?;
    if let Some(nzb) = removed {
        // Current compressed file, or a plain one stored by older versions.
        for name in [crate::nzb_storage::file_name(&nzb), format!("{nzb}.nzb")] {
            let path = st.cfg.nzb_dir.join(name);
            if let Err(e) = tokio::fs::remove_file(&path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(error = %e, nzb = %nzb, "cannot delete NZB file");
            }
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

const KEY_LATEST_VERSION: &str = "latest_worker_version";

#[derive(serde::Serialize)]
struct SettingsView {
    telegram_chat_id: Option<String>,
    /// Whether a bot token is stored (the token itself is never returned).
    telegram_token_set: bool,
    /// Whether the summary has its own bot (its token is never returned).
    telegram_stats_token_set: bool,
    /// Group and forum topic of the Telegram summary (D41).
    telegram_stats_chat_id: Option<String>,
    telegram_stats_topic_id: Option<String>,
    telegram_stats_options: crate::stats_report::Options,
    latest_worker_version: Option<String>,
    min_worker_version: Option<String>,
    /// Whether collaborators see each other on the app's Home (D31).
    community_visible: bool,
    /// Whether a TMDB key is stored (the key itself is never returned).
    tmdb_key_set: bool,
    /// Whether the 1Fichier key of the central account is stored.
    onefichier_key_set: bool,
    /// Titles with cached TMDB data and ids still to look up.
    tmdb_cached: i64,
    tmdb_pending: i64,
    /// Last problem talking to TMDB (`invalid_key`, `network`), if any.
    tmdb_error: Option<String>,
    /// Films and episodes handed out per cycle (`"1:5"`), or `"off"`.
    dispatch_mix: String,
}

async fn get_settings(State(st): State<Shared>) -> ApiResult<Json<SettingsView>> {
    use crate::telegram::{KEY_CHAT, KEY_TOKEN};
    let n = now();
    Ok(Json(
        st.store
            .run(move |s| {
                let (tmdb_cached, tmdb_pending) = s.tmdb_counts(n)?;
                Ok(SettingsView {
                    tmdb_key_set: s.setting(crate::tmdb::KEY_API_KEY)?.is_some(),
                    onefichier_key_set: s.setting(crate::store::KEY_ONEFICHIER_API_KEY)?.is_some(),
                    tmdb_cached,
                    tmdb_pending,
                    tmdb_error: s.setting(crate::tmdb::KEY_LAST_ERROR)?,
                    telegram_chat_id: s.setting(KEY_CHAT)?,
                    telegram_token_set: s.setting(KEY_TOKEN)?.is_some(),
                    telegram_stats_token_set: s.setting(crate::stats_report::KEY_TOKEN)?.is_some(),
                    telegram_stats_chat_id: s.setting(crate::stats_report::KEY_CHAT)?,
                    telegram_stats_topic_id: s.setting(crate::stats_report::KEY_TOPIC)?,
                    telegram_stats_options: crate::stats_report::Options::load(s)?,
                    latest_worker_version: s.setting(KEY_LATEST_VERSION)?,
                    min_worker_version: s.setting(crate::store::KEY_MIN_WORKER_VERSION)?,
                    community_visible: s.setting(crate::store::KEY_COMMUNITY_HIDDEN)?.as_deref()
                        != Some("1"),
                    dispatch_mix: match crate::store::parse_dispatch_mix(
                        s.setting(crate::store::KEY_DISPATCH_MIX)?.as_deref(),
                    ) {
                        Ok(Some((m, e))) => format!("{m}:{e}"),
                        Ok(None) => "off".into(),
                        Err(_) => {
                            let (m, e) = crate::store::DEFAULT_DISPATCH_MIX;
                            format!("{m}:{e}")
                        }
                    },
                })
            })
            .await?,
    ))
}

#[derive(Deserialize)]
struct SettingsBody {
    /// Absent = keep; empty = remove.
    telegram_bot_token: Option<String>,
    telegram_chat_id: Option<String>,
    /// Absent = keep; empty = remove (the NZB backup's bot posts it).
    telegram_stats_bot_token: Option<String>,
    /// Absent = keep; empty = remove.
    telegram_stats_chat_id: Option<String>,
    telegram_stats_topic_id: Option<String>,
    /// Absent = keep.
    telegram_stats_options: Option<crate::stats_report::Options>,
    latest_worker_version: Option<String>,
    min_worker_version: Option<String>,
    /// Absent = keep.
    community_visible: Option<bool>,
    /// Absent = keep; empty = remove.
    tmdb_api_key: Option<String>,
    /// Absent = keep; empty = remove. API key of the central 1Fichier account.
    onefichier_api_key: Option<String>,
    /// Absent = keep; `"1:5"` (films:episodes) or `"off"`.
    dispatch_mix: Option<String>,
}

async fn save_settings(
    State(st): State<Shared>,
    Json(b): Json<SettingsBody>,
) -> ApiResult<StatusCode> {
    use crate::telegram::{KEY_CHAT, KEY_TOKEN, valid_bot_token, valid_chat_id};
    let norm = |v: Option<String>| v.map(|v| v.trim().to_string());
    let (token, chat, ver, min_ver, tmdb_key, onefichier_key) = (
        norm(b.telegram_bot_token),
        norm(b.telegram_chat_id),
        norm(b.latest_worker_version),
        norm(b.min_worker_version),
        norm(b.tmdb_api_key),
        norm(b.onefichier_api_key),
    );
    if let Some(k) = &tmdb_key
        && !k.is_empty()
        && !crate::tmdb::valid_api_key(k)
    {
        return Err(bad("invalid TMDB API key"));
    }
    let tmdb_changed = tmdb_key.is_some();
    if let Some(t) = &token
        && !t.is_empty()
        && !valid_bot_token(t)
    {
        return Err(bad("invalid Telegram bot token"));
    }
    if let Some(c) = &chat
        && !c.is_empty()
        && !valid_chat_id(c)
    {
        return Err(bad("invalid Telegram chat id"));
    }
    let (stats_token, stats_chat, stats_topic) = (
        norm(b.telegram_stats_bot_token),
        norm(b.telegram_stats_chat_id),
        norm(b.telegram_stats_topic_id),
    );
    if let Some(t) = &stats_token
        && !t.is_empty()
        && !valid_bot_token(t)
    {
        return Err(bad("invalid Telegram bot token for the summary"));
    }
    if let Some(c) = &stats_chat
        && !c.is_empty()
        && !valid_chat_id(c)
    {
        return Err(bad("invalid Telegram chat id for the summary"));
    }
    if let Some(t) = &stats_topic
        && !t.is_empty()
        && !crate::stats_report::valid_topic_id(t)
    {
        return Err(bad("invalid Telegram topic id"));
    }
    let stats_options = b
        .telegram_stats_options
        .map(|o| o.checked())
        .transpose()
        .map_err(bad)?
        .map(|o| serde_json::to_string(&o))
        .transpose()
        .map_err(|e| bad(&e.to_string()))?;
    let stats_changed = stats_options.is_some();
    if let Some(v) = &ver
        && !v.is_empty()
        && proto::parse_version(v).is_none()
    {
        return Err(bad("version must look like 0.1.2"));
    }
    if let Some(v) = &min_ver
        && !v.is_empty()
        && proto::parse_version(v).is_none()
    {
        return Err(bad("minimum version must look like 0.1.2"));
    }
    let community = b.community_visible;
    let mix = match b.dispatch_mix.as_deref().map(str::trim) {
        None => None,
        Some(v) => Some(
            match crate::store::parse_dispatch_mix(Some(v)).map_err(|e| bad(&e))? {
                Some((m, e)) => format!("{m}:{e}"),
                None => "off".to_string(),
            },
        ),
    };
    st.store
        .run(move |s| {
            for (k, v) in [
                (KEY_TOKEN, token),
                (KEY_CHAT, chat),
                (crate::stats_report::KEY_TOKEN, stats_token),
                (crate::stats_report::KEY_CHAT, stats_chat),
                (crate::stats_report::KEY_TOPIC, stats_topic),
                (crate::stats_report::KEY_OPTIONS, stats_options),
                (KEY_LATEST_VERSION, ver),
                (crate::store::KEY_MIN_WORKER_VERSION, min_ver),
                (crate::tmdb::KEY_API_KEY, tmdb_key),
                (crate::store::KEY_ONEFICHIER_API_KEY, onefichier_key),
                (crate::store::KEY_DISPATCH_MIX, mix),
            ] {
                if let Some(v) = v {
                    s.set_setting(k, (!v.is_empty()).then_some(v.as_str()))?;
                }
            }
            if tmdb_changed {
                s.set_setting(crate::tmdb::KEY_LAST_ERROR, None)?;
            }
            if let Some(visible) = community {
                s.set_setting(
                    crate::store::KEY_COMMUNITY_HIDDEN,
                    (!visible).then_some("1"),
                )?;
            }
            Ok(())
        })
        .await?;
    // show or hide the community view at once, not after the cache expires
    if community.is_some() {
        *st.community.lock().await = None;
    }
    if tmdb_changed {
        st.tmdb_wake.notify_one();
    }
    if stats_changed {
        st.stats_wake.notify_one();
    }
    Ok(StatusCode::NO_CONTENT)
}

fn bots(st: &Shared) -> ApiResult<Arc<crate::bots::Bots>> {
    st.bots
        .clone()
        .ok_or_else(|| bad("Telegram bots unavailable"))
}

async fn list_bots(State(st): State<Shared>) -> ApiResult<Json<serde_json::Value>> {
    let list = bots(&st)?.list().await?;
    Ok(Json(
        serde_json::json!({ "bots": list, "max": crate::bots::MAX_BOTS }),
    ))
}

async fn save_bot(
    State(st): State<Shared>,
    Json(b): Json<crate::bots::BotInput>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = bots(&st)?.save(b).await?;
    Ok(Json(serde_json::json!({ "id": id })))
}

async fn delete_bot(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    bots(&st)?.delete(id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct BotTestBody {
    bot: crate::bots::BotInput,
    text: String,
    /// Ask the reserve AI instead of the main one.
    #[serde(default)]
    reserve: bool,
}

/// What the bot would answer, without writing on Telegram.
async fn test_bot(
    State(st): State<Shared>,
    Json(b): Json<BotTestBody>,
) -> ApiResult<Json<crate::bots::TestAnswer>> {
    let text = b.text.trim();
    if text.is_empty() || text.chars().count() > 2_000 {
        return Err(bad("write a message of at most 2000 characters"));
    }
    Ok(Json(bots(&st)?.test(b.bot, text, b.reserve).await?))
}

async fn check_bot_telegram(
    State(st): State<Shared>,
    Json(b): Json<crate::bots::BotInput>,
) -> ApiResult<Json<crate::bots::TelegramCheck>> {
    let r = bots(&st)?.check_telegram(b).await?;
    r.map(Json)
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, "telegram", e))
}

/// Checks the stored TMDB key with one request.
async fn tmdb_test(State(st): State<Shared>) -> ApiResult<StatusCode> {
    let client = st
        .tmdb
        .clone()
        .ok_or_else(|| bad("TMDB client unavailable"))?;
    let key = st
        .store
        .run(crate::tmdb::api_key)
        .await?
        .ok_or_else(|| bad("configure the TMDB API key first"))?;
    client
        .check_key(&key)
        .await
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, "tmdb", e.to_string()))?;
    st.tmdb_wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

/// Sends a short test message with the stored Telegram settings.
async fn telegram_test(State(st): State<Shared>) -> ApiResult<StatusCode> {
    let client = st
        .telegram
        .clone()
        .ok_or_else(|| bad("Telegram client unavailable"))?;
    let cfg = st
        .store
        .run(telegram_config)
        .await?
        .ok_or_else(|| bad("configure the bot token and chat id first"))?;
    client
        .send_message(&cfg, "✅ reborn: prueba de respaldo de NZB")
        .await
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, "telegram", e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Sends the summary right now (it does not count as the slot's).
async fn telegram_stats_test(State(st): State<Shared>) -> ApiResult<StatusCode> {
    let client = st
        .telegram
        .clone()
        .ok_or_else(|| bad("Telegram client unavailable"))?;
    let sent =
        crate::stats_report::send(&st.store, &client, st.cfg.offline_after_secs, now(), false)
            .await
            .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, "telegram", e))?;
    if !sent {
        return Err(bad(
            "configure the bot token and the summary's chat id first",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The summary as these options would send it now (nothing is sent or saved).
async fn telegram_stats_preview(
    State(st): State<Shared>,
    Json(options): Json<crate::stats_report::Options>,
) -> ApiResult<Json<serde_json::Value>> {
    let options = options.checked().map_err(bad)?;
    let off = st.cfg.offline_after_secs;
    let html = st
        .store
        .run(move |s| crate::stats_report::preview(s, &options, off, now()))
        .await?;
    Ok(Json(serde_json::json!({ "html": html })))
}

// ───────────── replica verification endpoints ─────────────

async fn replica_poll(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Json(poll): Json<proto::ReplicaPoll>,
) -> ApiResult<Json<proto::ReplicaPollResponse>> {
    let n = now();
    let (assignment, next_poll_secs) = st
        .store
        .run(move |s| {
            s.record_replica_poll(&worker, &poll, n)?;
            let assignment = s
                .claim_replica(&worker, n)?
                .map(|lease| lease.assignment())
                .transpose()?;
            // Without a task, tell the worker when to come back.
            let next = match assignment {
                Some(_) => None,
                None => Some(s.replica_poll_hint(&worker, n)?),
            };
            Ok::<_, StoreError>((assignment, next))
        })
        .await?;
    Ok(Json(proto::ReplicaPollResponse {
        assignment,
        next_poll_secs,
    }))
}

async fn replica_report(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Json(report): Json<proto::ReplicaReport>,
) -> ApiResult<StatusCode> {
    st.store
        .run(move |s| s.report_replica(&worker, &report, now()))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
pub struct CopyReportBody {
    lease_token: String,
    staging_url: String,
    remove_code: String,
    size: i64,
    whirlpool: String,
}

#[derive(serde::Deserialize)]
pub struct CopyFailBody {
    lease_token: String,
    error: String,
    /// True when the worker could not do the task (IP lock, NNTP down): the
    /// task goes back to the queue without spending an attempt.
    #[serde(default)]
    release: bool,
}

#[derive(serde::Deserialize)]
pub struct CopyRenewBody {
    lease_token: String,
}

#[derive(serde::Deserialize)]
pub struct EnqueueCopyBody {
    catalog_file_id: i64,
}

async fn copy_claim(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
) -> ApiResult<Json<serde_json::Value>> {
    let n = now();
    let assignment = st.store.run(move |s| s.claim_copy(&worker, n)).await?;
    Ok(Json(serde_json::json!({
        "assignment": assignment,
        "retry_after_secs": 30,
    })))
}

async fn copy_nzb(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Path(task_id): Path<i64>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Response> {
    let token = headers
        .get("x-lease-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let n = now();
    let nzb_id = st
        .store
        .run(move |s| s.copy_task_nzb(&worker, task_id, &token, n))
        .await?;
    let bytes = stored_nzb(&st, nzb_id).await?;
    Ok((
        [(header::CONTENT_TYPE, "application/x-nzb".to_string())],
        bytes,
    )
        .into_response())
}

async fn copy_report(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Path(task_id): Path<i64>,
    Json(body): Json<CopyReportBody>,
) -> ApiResult<StatusCode> {
    let CopyReportBody {
        lease_token,
        staging_url,
        remove_code,
        size,
        whirlpool,
    } = body;
    let report = crate::store::CopyReport {
        staging_url,
        remove_code,
        size,
        whirlpool,
    };
    let n = now();
    st.store
        .run(move |s| s.report_copy(&worker, task_id, &lease_token, &report, n))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn copy_fail(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Path(task_id): Path<i64>,
    Json(body): Json<CopyFailBody>,
) -> ApiResult<StatusCode> {
    let n = now();
    st.store
        .run(move |s| {
            s.fail_copy(
                &worker,
                task_id,
                &body.lease_token,
                &body.error,
                body.release,
                n,
            )
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn copy_renew(
    State(st): State<Shared>,
    Extension(WorkerId(worker)): Extension<WorkerId>,
    Path(task_id): Path<i64>,
    Json(body): Json<CopyRenewBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let n = now();
    let expires = st
        .store
        .run(move |s| s.renew_copy(&worker, task_id, &body.lease_token, n))
        .await?;
    Ok(Json(serde_json::json!({ "lease_expires_at": expires })))
}

async fn enqueue_copy(
    State(st): State<Shared>,
    Json(body): Json<EnqueueCopyBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let n = now();
    let id = st
        .store
        .run(move |s| s.enqueue_copy(body.catalog_file_id, n))
        .await?;
    Ok(Json(serde_json::json!({ "id": id })))
}

async fn list_copy_tasks(State(st): State<Shared>) -> ApiResult<Json<serde_json::Value>> {
    let tasks = st.store.run(|s| s.list_copy_tasks()).await?;
    Ok(Json(serde_json::json!({ "tasks": tasks })))
}

async fn list_replica_accounts(State(st): State<Shared>) -> ApiResult<Json<serde_json::Value>> {
    let accounts = st.store.run(|s| s.replica_account_views()).await?;
    Ok(Json(serde_json::json!({
        "accounts": accounts,
        "max_accounts": crate::store::MAX_REPLICA_ACCOUNTS,
    })))
}

async fn save_replica_account(
    State(st): State<Shared>,
    Json(input): Json<crate::store::ReplicaAccountInput>,
) -> ApiResult<Json<serde_json::Value>> {
    let account = st.store.run(move |s| s.save_replica_account(input)).await?;
    st.replica_wake.notify_one();
    Ok(Json(serde_json::json!({ "account": account })))
}

async fn delete_replica_account(
    State(st): State<Shared>,
    Path(label): Path<String>,
) -> ApiResult<StatusCode> {
    st.store
        .run(move |s| s.delete_replica_account(&label))
        .await?;
    st.replica_wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn test_replica_account(
    State(st): State<Shared>,
    Json(input): Json<crate::store::ReplicaAccountTestInput>,
) -> ApiResult<Json<crate::replica::TestAccountResult>> {
    let account = st
        .store
        .run(move |s| s.resolve_replica_account_for_test(&input))
        .await?;
    let res = crate::replica::test_account_connection(&account)
        .await
        .map_err(|e| {
            ApiError(
                StatusCode::BAD_GATEWAY,
                "nntp",
                reborn_core::redact(&e.to_string()),
            )
        })?;
    Ok(Json(res))
}

async fn check_nzb_now(
    State(st): State<Shared>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let n = now();
    let outcome = st
        .store
        .run(move |s| s.trigger_replica_check_now(&id, n))
        .await?;
    st.replica_wake.notify_one();
    let queued = u32::from(outcome != crate::store::CheckNow::Running);
    Ok(Json(
        serde_json::json!({ "queued": queued, "outcome": outcome }),
    ))
}

// ───────────── API keys of the public API (admin) ─────────────

/// A key with its usage, for the panel.
#[derive(serde::Serialize)]
struct ApiKeyView {
    #[serde(flatten)]
    key: crate::store::ApiKey,
    today: crate::store::ApiKeyUsage,
    last_7_days: crate::store::ApiKeyUsage,
    last_30_days: crate::store::ApiKeyUsage,
}

/// Reloads the API keys from the database (after a change in the panel, so
/// the change applies at once).
pub async fn reload_api_keys(st: &AppState) -> Result<(), StoreError> {
    let keys = st.store.run(|s| s.api_keys_by_hash()).await?;
    st.public_keys.set_keys(keys);
    Ok(())
}

async fn list_api_keys(State(st): State<Shared>) -> ApiResult<Json<Vec<ApiKeyView>>> {
    if let Err(e) = flush_api_key_usage(&st).await {
        tracing::warn!(error = %e, "could not write the API key usage");
    }
    let today = crate::store::public_day(now());
    let (keys, usage) = st
        .store
        .run(move |s| Ok((s.list_api_keys()?, s.api_keys_usage_since(today - 29)?)))
        .await?;
    let mut sums: HashMap<String, [crate::store::ApiKeyUsage; 3]> = HashMap::new();
    for (id, u) in usage {
        let e = sums.entry(id).or_default();
        if u.day == today {
            e[0].add(&u);
        }
        if u.day > today - 7 {
            e[1].add(&u);
        }
        e[2].add(&u);
    }
    Ok(Json(
        keys.into_iter()
            .map(|key| {
                let [mut t, mut w, mut m] = sums.remove(&key.id).unwrap_or_default();
                t.day = today;
                w.day = today - 6;
                m.day = today - 29;
                ApiKeyView {
                    key,
                    today: t,
                    last_7_days: w,
                    last_30_days: m,
                }
            })
            .collect(),
    ))
}

async fn create_api_key(
    State(st): State<Shared>,
    Json(b): Json<crate::store::ApiKeyInput>,
) -> ApiResult<Json<serde_json::Value>> {
    let n = now();
    let (key, secret) = st.store.run(move |s| s.create_api_key(&b, n)).await?;
    reload_api_keys(&st).await?;
    Ok(Json(serde_json::json!({ "key": key, "api_key": secret })))
}

async fn update_api_key(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(b): Json<crate::store::ApiKeyInput>,
) -> ApiResult<Json<crate::store::ApiKey>> {
    let key = st.store.run(move |s| s.update_api_key(&id, &b)).await?;
    reload_api_keys(&st).await?;
    Ok(Json(key))
}

async fn rotate_api_key(
    State(st): State<Shared>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let (key, secret) = st.store.run(move |s| s.rotate_api_key(&id)).await?;
    reload_api_keys(&st).await?;
    Ok(Json(serde_json::json!({ "key": key, "api_key": secret })))
}

async fn delete_api_key(State(st): State<Shared>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    st.store.run(move |s| s.delete_api_key(&id)).await?;
    reload_api_keys(&st).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct UsageQuery {
    days: Option<i64>,
}

/// Daily usage of a key over the last `days` (default 30), oldest first,
/// with days without use as zeros.
async fn api_key_usage(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<UsageQuery>,
) -> ApiResult<Json<Vec<crate::store::ApiKeyUsage>>> {
    if let Err(e) = flush_api_key_usage(&st).await {
        tracing::warn!(error = %e, "could not write the API key usage");
    }
    let days = q
        .days
        .unwrap_or(30)
        .clamp(1, crate::store::API_KEY_USAGE_RETENTION_DAYS);
    let today = crate::store::public_day(now());
    let from = today - days + 1;
    let rows = st
        .store
        .run(move |s| {
            s.api_key(&id)?;
            s.api_key_usage(&id, from)
        })
        .await?;
    let mut by_day: HashMap<i64, crate::store::ApiKeyUsage> =
        rows.into_iter().map(|u| (u.day, u)).collect();
    Ok(Json(
        (from..=today)
            .map(|day| {
                by_day.remove(&day).unwrap_or(crate::store::ApiKeyUsage {
                    day,
                    ..Default::default()
                })
            })
            .collect(),
    ))
}

// ───────────── public API (Newznab and catalog lists) ─────────────

/// The API key sent with a public request: `apikey` in the query, else the
/// `X-Api-Key` header.
fn sent_key<'a>(headers: &'a HeaderMap, query: Option<&'a str>) -> Option<&'a str> {
    query
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()))
}

fn user_agent(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
}

/// Public origin for absolute links (`https://host`), from the request.
fn public_base(st: &AppState, headers: &HeaderMap) -> String {
    let fwd = |name: &str| {
        st.cfg
            .trust_proxy
            .then(|| headers.get(name).and_then(|v| v.to_str().ok()))
            .flatten()
            .and_then(|v| v.split(',').next())
            .map(str::trim)
    };
    let scheme = match fwd("x-forwarded-proto") {
        Some(p @ ("http" | "https")) => p,
        _ if st.cfg.secure_cookies => "https",
        _ => "http",
    };
    let host = fwd("x-forwarded-host")
        .or_else(|| headers.get(header::HOST).and_then(|v| v.to_str().ok()))
        .filter(|h| {
            !h.is_empty()
                && h.len() <= 255
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        })
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn xml(status: StatusCode, body: String) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        body,
    )
        .into_response()
}

#[derive(Deserialize)]
struct PublicListParams {
    #[serde(rename = "type")]
    kind: Option<String>,
    limit: Option<String>,
    offset: Option<String>,
    apikey: Option<String>,
}

/// Default and largest page of the public lists.
const PUBLIC_LIST_DEFAULT: i64 = 20;
const PUBLIC_LIST_MAX: i64 = 100;

fn public_json(status: StatusCode, v: serde_json::Value) -> Response {
    (
        status,
        [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
        Json(v),
    )
        .into_response()
}

/// `GET /api/v1/public/catalog/{recent|new|popular}?type=movie|series`:
/// open, read-only rows of films or series for streaming clients (see
/// [`crate::store::ListKind`]). Shares the Newznab API's per-IP limit.
async fn public_catalog_list(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(list): Path<String>,
    Query(p): Query<PublicListParams>,
) -> Response {
    use crate::media::Kind;
    use crate::public_keys::{Refusal, Use};
    use crate::store::{ListKind, ListQuery};
    let ip = client_ip(&st, &headers, peer);
    let n = now();
    let key = match st.public_keys.check(
        sent_key(&headers, p.apikey.as_deref()),
        Use::List,
        n,
        &ip.to_string(),
        user_agent(&headers),
    ) {
        Ok(k) => k,
        Err(refusal) => {
            let unauthenticated = matches!(refusal, Refusal::Missing | Refusal::Unknown);
            let (status, msg, code, wait) = match refusal {
                _ if unauthenticated
                    && st
                        .public_limiter
                        .hit(&crate::public_keys::limit_addr(ip), PUBLIC_API_PER_MINUTE)
                        .is_some() =>
                {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        "request limit reached",
                        "rate_limited",
                        Some(60),
                    )
                }
                Refusal::Missing => (
                    StatusCode::UNAUTHORIZED,
                    "an API key is required (apikey or X-Api-Key)",
                    "api_key_required",
                    None,
                ),
                Refusal::Unknown => (
                    StatusCode::UNAUTHORIZED,
                    "unknown API key",
                    "api_key_invalid",
                    None,
                ),
                Refusal::Disabled => (
                    StatusCode::FORBIDDEN,
                    "this API key is disabled",
                    "api_key_disabled",
                    None,
                ),
                Refusal::NotAllowed | Refusal::GrabLimit(_) => (
                    StatusCode::FORBIDDEN,
                    "this API key may not read the catalog",
                    "api_key_forbidden",
                    None,
                ),
                Refusal::RateLimited(w) => (
                    StatusCode::TOO_MANY_REQUESTS,
                    "request limit reached",
                    "rate_limited",
                    Some(w),
                ),
            };
            let mut r = public_json(status, serde_json::json!({"error": msg, "code": code}));
            if let Some(w) = wait {
                r.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(w));
            }
            return r;
        }
    };
    let bad = |msg: &str| {
        public_json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": msg, "code": "invalid"}),
        )
    };
    let Some(list) = ListKind::parse(&list) else {
        return public_json(
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": "unknown list (recent, new, popular)", "code": "not_found"}),
        );
    };
    let kind = match p.kind.as_deref().map(str::trim) {
        Some("movie" | "movies") => Kind::Movie,
        Some("series" | "tv") => Kind::Series,
        _ => return bad("type must be movie or series"),
    };
    let number = |v: Option<&str>, default: i64| -> Option<i64> {
        match v.map(str::trim).filter(|v| !v.is_empty()) {
            None => Some(default),
            Some(v) => v.parse::<i64>().ok().filter(|n| *n >= 0),
        }
    };
    let Some(limit) = number(p.limit.as_deref(), PUBLIC_LIST_DEFAULT) else {
        return bad("limit must be a non-negative number");
    };
    let Some(offset) = number(p.offset.as_deref(), 0) else {
        return bad("offset must be a non-negative number");
    };
    let q = ListQuery {
        list,
        kind,
        limit: limit.min(PUBLIC_LIST_MAX),
        offset,
    };
    let limit = q.limit;
    match st.store.run(move |s| s.public_list(&q, n)).await {
        Ok((items, total)) => {
            st.public_keys.count(&key.id, Use::List, n);
            let items: Vec<_> = items
                .into_iter()
                .map(|e| {
                    let mut v = serde_json::json!({
                        "tmdbid": e.tmdb_id,
                        "type": e.kind.as_str(),
                        "title": e.title,
                        "year": e.year,
                        "overview": e.overview,
                        "poster": e.poster_path.as_deref().map(crate::tmdb::poster_url),
                        "release_date": e.release_date,
                        "added_at": e.added_at,
                        "nzbs": e.nzbs,
                        // "catalog": TMDB does not know this id (our own title)
                        "meta_source": e.meta_source,
                    });
                    if kind == Kind::Series {
                        v["season"] = e.season.into();
                        v["episode"] = e.episode.into();
                        v["episode_name"] = e.episode_name.into();
                        v["air_date"] = e.air_date.into();
                    }
                    if let Some(g) = e.grabs {
                        v["grabs"] = g.into();
                    }
                    v
                })
                .collect();
            public_json(
                StatusCode::OK,
                serde_json::json!({
                    "list": list.as_str(),
                    "type": kind.as_str(),
                    "offset": offset,
                    "limit": limit,
                    "total": total,
                    "items": items,
                }),
            )
        }
        Err(e) => ApiError::from(e).into_response(),
    }
}

/// `GET /api`: open, read-only Newznab API (see [`crate::newznab`]).
async fn newznab_api(
    State(st): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    use crate::newznab::{self as nz, NzError, Request as NzRequest};
    use crate::public_keys::{Refusal, Use};
    let ip = client_ip(&st, &headers, peer);
    let parsed = nz::parse(&params);
    let what = match &parsed {
        Ok(NzRequest::Get { .. }) => Use::Grab,
        Ok(NzRequest::Search { .. }) => Use::Search,
        Ok(NzRequest::Caps) | Err(_) => Use::Caps,
    };
    let n = now();
    let secret = sent_key(&headers, params.get("apikey").map(String::as_str));
    let key = match st
        .public_keys
        .check(secret, what, n, &ip.to_string(), user_agent(&headers))
    {
        Ok(k) => k,
        Err(refusal) => {
            if matches!(refusal, Refusal::Missing | Refusal::Unknown)
                && st
                    .public_limiter
                    .hit(&crate::public_keys::limit_addr(ip), PUBLIC_API_PER_MINUTE)
                    .is_some()
            {
                let mut r = xml(
                    StatusCode::TOO_MANY_REQUESTS,
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"500\" description=\"Request limit reached\"/>\n".into(),
                );
                r.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
                return r;
            }
            let (status, err, wait) = match refusal {
                Refusal::Missing | Refusal::Unknown => {
                    (StatusCode::OK, NzError::IncorrectCredentials, None)
                }
                Refusal::Disabled => (StatusCode::OK, NzError::AccountSuspended, None),
                Refusal::NotAllowed => (StatusCode::OK, NzError::InsufficientPrivileges, None),
                Refusal::RateLimited(w) => (
                    StatusCode::TOO_MANY_REQUESTS,
                    NzError::RequestLimit,
                    Some(w),
                ),
                Refusal::GrabLimit(w) => (
                    StatusCode::TOO_MANY_REQUESTS,
                    NzError::DownloadLimit,
                    Some(w),
                ),
            };
            let mut r = xml(status, err.to_xml());
            if let Some(w) = wait {
                r.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(w));
            }
            return r;
        }
    };
    // a valid key: its own secret goes into the download links
    let secret = secret.unwrap_or_default().trim().to_string();
    let req = match parsed {
        Ok(r) => r,
        Err(e) => return xml(StatusCode::OK, e.to_xml()),
    };
    match req {
        NzRequest::Caps => xml(StatusCode::OK, nz::caps_xml()),
        NzRequest::Get { id } => {
            let check_id = id.clone();
            match st
                .store
                .run(move |s| s.public_nzb_visible_at(&check_id, now()))
                .await
            {
                Ok(true) => match nzb_response(&st, id.clone()).await {
                    Ok(mut r) => {
                        r.headers_mut().insert(
                            header::ACCESS_CONTROL_ALLOW_ORIGIN,
                            HeaderValue::from_static("*"),
                        );
                        st.public_keys.count(&key.id, Use::Grab, n);
                        if st.grab_seen.first(ip, &id, n)
                            && let Err(e) = st.store.run(move |s| s.record_grab(&id, n)).await
                        {
                            tracing::warn!(error = %e, "could not count an NZB download");
                        }
                        r
                    }
                    Err(ApiError(StatusCode::NOT_FOUND, ..)) => {
                        xml(StatusCode::OK, NzError::NoSuchItem.to_xml())
                    }
                    Err(e) => e.into_response(),
                },
                Ok(false) => xml(StatusCode::OK, NzError::NoSuchItem.to_xml()),
                Err(e) => ApiError::from(e).into_response(),
            }
        }
        NzRequest::Search { query, cats } => {
            let base = public_base(&st, &headers);
            // what clients ask (ids, season…), to see which ids they send
            let asked = nz::search_log_line(&params);
            if nz::asks_unsupported_id(&params) {
                tracing::info!(target: "newznab", key = %key.name, total = 0, unsupported = true, "search {asked}");
                st.public_keys.count(&key.id, Use::Search, n);
                return xml(
                    StatusCode::OK,
                    nz::results_xml(&base, &secret, &[], query.offset, 0),
                );
            }
            let offset = query.offset;
            let res = if cats.is_empty() {
                st.store.run(move |s| s.public_search(&query, now())).await
            } else {
                // Category is derived from the quality label: filter after
                // reading, over a bounded window.
                let mut wide = query.clone();
                wide.limit = 1000;
                wide.offset = 0;
                st.store
                    .run(move |s| s.public_search(&wide, now()))
                    .await
                    .map(|(items, _)| {
                        let kept: Vec<_> = items
                            .into_iter()
                            .filter(|i| nz::matches_cats(i, &cats))
                            .collect();
                        let total = kept.len() as i64;
                        let page = kept
                            .into_iter()
                            .skip(query.offset as usize)
                            .take(query.limit as usize)
                            .collect();
                        (page, total)
                    })
            };
            match res {
                Ok((items, total)) => {
                    tracing::info!(target: "newznab", key = %key.name, total, "search {asked}");
                    st.public_keys.count(&key.id, Use::Search, n);
                    xml(
                        StatusCode::OK,
                        nz::results_xml(&base, &secret, &items, offset, total),
                    )
                }
                Err(e) => ApiError::from(e).into_response(),
            }
        }
    }
}

async fn healthz() -> &'static str {
    "ok"
}

async fn index() -> Response {
    crate::admin_ui::index()
}

pub fn router(state: Shared) -> Router {
    let worker = Router::new()
        .route("/status", post(worker_status))
        .route("/claim", post(claim))
        .route("/check-duplicate", post(check_duplicate))
        .route(
            "/local-publication",
            post(local_publication).layer(DefaultBodyLimit::max(proto::MAX_NZB_BYTES * 2)),
        )
        .route(
            "/catalog-versions",
            post(uploader_catalog_versions).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/local-publication-status",
            post(uploader_publication_status).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/catalog-browse",
            post(crate::uploader_catalog::catalog_browse).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/catalog-facets",
            post(crate::uploader_catalog::catalog_facets).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/catalog-title-versions",
            post(crate::uploader_catalog::catalog_title_versions)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/catalog-preview",
            post(crate::uploader_catalog::catalog_preview).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/heartbeat", post(heartbeat))
        .route(
            "/live-upload",
            post(live_upload).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/fail", post(fail))
        .route("/overview", get(network_overview))
        .route(
            "/replica/poll",
            post(replica_poll).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/replica/report", post(replica_report))
        .route(
            "/copy/claim",
            post(copy_claim).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/copy/{task_id}/nzb", get(copy_nzb))
        .route(
            "/copy/{task_id}/report",
            post(copy_report).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/copy/{task_id}/fail",
            post(copy_fail).layer(DefaultBodyLimit::max(4096)),
        )
        .route(
            "/copy/{task_id}/renew",
            post(copy_renew).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/profile", post(profile))
        .route("/community", get(community))
        .route(
            "/complete",
            post(complete).layer(DefaultBodyLimit::max(proto::MAX_NZB_BYTES * 2)),
        )
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            worker_guard,
        ))
        .route("/register", post(register));
    let admin = Router::new()
        .route("/jobs", get(list_jobs))
        .route(
            "/jobs/import",
            post(import_links).layer(DefaultBodyLimit::max(17 * 1024 * 1024)),
        )
        .route("/jobs/bulk", post(bulk_jobs))
        .route("/jobs/reset-unavailable", post(reset_unavailable))
        .route("/jobs/{id}", delete(delete_job))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/jobs/{id}/meta", post(set_job_meta))
        .route("/jobs/{id}/retry", post(retry_job))
        .route("/jobs/{id}/priority", post(set_priority))
        .route("/queue/pause", post(pause_queue))
        .route("/queue/resume", post(resume_queue))
        .route("/workers", get(list_workers))
        .route("/workers/{id}/revoke", post(revoke_worker))
        .route("/blocked-accounts", get(list_blocked_accounts))
        .route("/blocked-accounts/{account}", delete(unblock_account))
        .route("/enrollment-tokens", post(create_enrollment))
        .route("/api-keys", get(list_api_keys).post(create_api_key))
        .route("/api-keys/{id}", put(update_api_key).delete(delete_api_key))
        .route("/api-keys/{id}/rotate", post(rotate_api_key))
        .route("/api-keys/{id}/usage", get(api_key_usage))
        .route("/catalog", get(catalog))
        .route("/catalog/titles", get(catalog_titles))
        .route("/catalog/events", get(catalog_events))
        .route("/nzbs/{id}", get(download_nzb))
        .route("/nzbs/{id}/check-now", post(check_nzb_now))
        .route(
            "/nzbs/import",
            post(import_nzb).layer(DefaultBodyLimit::max(proto::MAX_NZB_BYTES)),
        )
        .route(
            "/external-nzbs",
            get(external_nzbs).post(enqueue_external_nzbs),
        )
        .route("/external-nzbs/{guid}", get(external_nzb_job))
        .route("/external-nzbs/{guid}/retry", post(retry_external_nzb))
        .route("/stats", get(stats))
        .route("/search", get(search))
        .route("/search/import", post(import_candidate))
        .route("/catalog/{id}", delete(delete_catalog))
        .route("/catalog/{id}/meta", post(set_catalog_meta))
        .route("/copy", get(list_copy_tasks).post(enqueue_copy))
        .route("/catalog/{id}/reidentify", post(reidentify_catalog))
        .route("/export", get(export))
        .route("/settings", get(get_settings).post(save_settings))
        .route(
            "/replica-accounts",
            get(list_replica_accounts).post(save_replica_account),
        )
        .route("/replica-accounts/test", post(test_replica_account))
        .route("/replica-accounts/{label}", delete(delete_replica_account))
        .route("/telegram/test", post(telegram_test))
        .route("/telegram/stats-test", post(telegram_stats_test))
        .route("/telegram/stats-preview", post(telegram_stats_preview))
        .route("/bots", get(list_bots).post(save_bot))
        .route("/bots/test", post(test_bot))
        .route("/bots/check-telegram", post(check_bot_telegram))
        .route("/bots/{id}", delete(delete_bot))
        .route("/tmdb/test", post(tmdb_test))
        .route("/home", get(home))
        .route("/update", get(admin_update_status))
        .route("/update/check", post(admin_update_check))
        .route("/update/apply", post(admin_update_apply))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            admin_guard,
        ));
    let auth = Router::new()
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/session", get(session));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api", get(newznab_api))
        .route("/api/v1/public/catalog/{list}", get(public_catalog_list))
        .route("/", get(index))
        .nest("/api/v1/worker", worker)
        .nest("/api/v1/admin", admin.merge(auth))
        .fallback(crate::admin_ui::static_or_index)
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            rate_limit,
        ))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

pub fn state(store: Store, cfg: AppConfig) -> Shared {
    state_with_indexers(store, cfg, vec![])
}

pub fn state_with_indexers(
    store: Store,
    cfg: AppConfig,
    indexers: Vec<reborn_indexers::NewznabClient>,
) -> Shared {
    state_with_tmdb(store, cfg, indexers, Default::default())
}

/// Like [`state_with_indexers`], with a given TMDB endpoint (tests).
pub fn state_with_tmdb(
    store: Store,
    cfg: AppConfig,
    indexers: Vec<reborn_indexers::NewznabClient>,
    tmdb: crate::tmdb::TmdbEndpoint,
) -> Shared {
    let cfg_telegram = cfg.telegram.clone();
    let public_keys = crate::public_keys::PublicKeys::new(PUBLIC_API_PER_MINUTE);
    match store.api_keys_by_hash() {
        Ok(keys) => public_keys.set_keys(keys),
        Err(e) => tracing::error!(error = %e, "could not load the public API keys"),
    }
    let today = crate::store::public_day(now());
    match store.api_keys_usage_since(today) {
        Ok(rows) => public_keys.seed_grabs(today, rows.into_iter().map(|(id, u)| (id, u.grabs))),
        Err(e) => tracing::error!(error = %e, "could not load today's API key usage"),
    }
    let bots = crate::bots::Bots::new(
        store.clone(),
        cfg.offline_after_secs,
        cfg.telegram.clone(),
        Default::default(),
    )
    .map_err(|e| tracing::error!(error = %e, "Telegram bots unavailable"))
    .ok()
    .map(Arc::new);
    Arc::new(AppState {
        store,
        cfg,
        bots,
        indexers,
        candidates: Mutex::new(HashMap::new()),
        limiter: Default::default(),
        public_limiter: Default::default(),
        public_keys,
        grab_seen: GrabSeen::new(),
        login_failures: RateLimiter::new(Duration::from_secs(900), 5),
        login_failures_global: Mutex::new((Instant::now(), 0)),
        complete_slots: Arc::new(tokio::sync::Semaphore::new(4)),
        telegram: crate::telegram::TelegramClient::new(cfg_telegram)
            .map_err(|e| tracing::error!(error = %e, "Telegram client unavailable"))
            .ok()
            .map(Arc::new),
        community: tokio::sync::Mutex::new(None),
        uploader_catalog: Default::default(),
        tmdb: crate::tmdb::TmdbClient::new(tmdb)
            .map_err(|e| tracing::error!(error = %e, "TMDB client unavailable"))
            .ok()
            .map(Arc::new),
        tmdb_wake: Arc::new(tokio::sync::Notify::new()),
        stats_wake: Arc::new(tokio::sync::Notify::new()),
        replica_wake: Arc::new(tokio::sync::Notify::new()),
        updater: Arc::new(
            reborn_updater::Updater::new(updater_config())
                .expect("coordinator updater initialization"),
        ),
    })
}

#[cfg(test)]
mod proxy_peer_tests {
    use super::proxy_peer;

    #[test]
    fn only_local_peers_may_forward_addresses() {
        for ip in [
            "127.0.0.1",
            "10.0.0.2",
            "172.18.0.3",
            "192.168.1.9",
            "::1",
            "fd00::1",
        ] {
            assert!(proxy_peer(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["77.90.8.196", "8.8.8.8", "2001:db8::1", "::ffff:8.8.8.8"] {
            assert!(!proxy_peer(ip.parse().unwrap()), "{ip}");
        }
    }
}

#[cfg(test)]
mod local_publication_endpoint_tests {
    use super::*;
    use crate::store::QueueSettings;
    use axum::body::Body;
    use tower::ServiceExt;

    #[tokio::test]
    async fn worker_can_publish_and_run_read_only_local_duplicate_check() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let enrollment = store.create_enrollment_token("local", 3600, now()).unwrap();
        let (_worker, token) = store
            .register_worker(&enrollment, "local", "test", "0.1", now())
            .unwrap();
        let enrollment = store.create_enrollment_token("other", 3600, now()).unwrap();
        let (_, other_token) = store
            .register_worker(&enrollment, "other", "test", "0.1", now())
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let state = state(
            store,
            AppConfig {
                nzb_dir: tmp.path().to_path_buf(),
                admin_password_hash: [0; 32],
                admin_salt: [0; 16],
                secure_cookies: false,
                trust_proxy: false,
                offline_after_secs: 300,
                recommended: proto::RecommendedLimits::default(),
                telegram: crate::telegram::TelegramEndpoint::default(),
            },
        );
        let app = router(state);
        let publication = proto::LocalPublicationRequest {
            title: "Local title".into(), metadata: Some(proto::LocalMediaMetadata {
                kind: proto::LocalMediaKind::Movie, tmdb_id: Some(348), tvdb_id: None, season: None, episodes: vec![],
                audio_languages: vec!["spa".into()], quality: Some("1080p".into()),
            }),
            nzb_xml: "<nzb><file subject=\"&quot;movie.mkv&quot; yEnc\"><groups><group>alt.test</group></groups><segments><segment bytes=\"10\" number=\"1\">m@example.test</segment></segments></file></nzb>".into(),
            manifest: proto::LocalPublicationManifest { format: "reborn-manifest/1".into(), job_id: "local-job".into(), created_at: 10,
                files: vec![proto::LocalPublicationFile { publish_name: "movie.mkv".into(), original_name: "Movie.mkv".into(), path: vec!["source".into()], size: 10, sha256: "a".repeat(64), sample_hash: Some("b".repeat(64)), media_info: None }] },
            confidence: proto::LocalPublicationConfidence::Unverified,
        };
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/worker/local-publication")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&publication).unwrap()))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "{}",
            String::from_utf8_lossy(
                &axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap()
            )
        );
        let job_ids = serde_json::json!({"job_ids": ["local-job"]});
        let request = |path, token: Option<&str>, body: serde_json::Value| {
            let mut builder = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(token) = token {
                builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            let mut request = builder.body(Body::from(body.to_string())).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
            request
        };
        let lookup = "/api/v1/worker/local-publication-status";
        let result = app
            .clone()
            .oneshot(request(lookup, None, job_ids.clone()))
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
        for (requester, expected) in [(token.as_str(), 1), (other_token.as_str(), 0)] {
            let result = app
                .clone()
                .oneshot(request(lookup, Some(requester), job_ids.clone()))
                .await
                .unwrap();
            assert_eq!(result.status(), StatusCode::OK);
            let body = axum::body::to_bytes(result.into_body(), 4096)
                .await
                .unwrap();
            let response: proto::LocalPublicationStatusResponse =
                serde_json::from_slice(&body).unwrap();
            assert_eq!(response.publications.len(), expected);
            assert!(
                response
                    .publications
                    .iter()
                    .all(|entry| !entry.publication.visible_in_api)
            );
        }
        let result = app
            .clone()
            .oneshot(request(
                "/api/v1/worker/catalog-versions",
                Some(&other_token),
                serde_json::json!({"queries": [{"kind":"movie", "tmdb_id":348}]}),
            ))
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        let body = axum::body::to_bytes(result.into_body(), 4096)
            .await
            .unwrap();
        let response: proto::CatalogVersionsResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(response.results[0].versions.len(), 1);
        assert_eq!(
            response.results[0].versions[0].resolution.as_deref(),
            Some("1080p")
        );
        assert!(
            !response.results[0].versions[0]
                .publication
                .identification_confirmed
        );

        let query = proto::LocalDuplicateCheckRequest {
            scope: proto::LocalDuplicateScope::Local,
            files: vec![proto::DuplicateCheckFile {
                size: 10,
                sample_hash: Some("b".repeat(64)),
            }],
        };
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/worker/check-duplicate")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&query).unwrap()))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let response: proto::DuplicateCheckResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            response.status,
            proto::DuplicateStatus::Unique,
            "unverified entries are never duplicate candidates"
        );
    }

    /// Catalog rows sent to the admin panel name the worker that published them.
    #[test]
    fn catalog_rows_carry_their_uploader() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let enrollment = store.create_enrollment_token("Ana", 3600, now()).unwrap();
        let (worker, _) = store
            .register_worker(&enrollment, "ana-mac", "test", "0.1", now())
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let publication = proto::LocalPublicationRequest {
            title: "Local title".into(), metadata: None,
            nzb_xml: "<nzb><file subject=\"&quot;movie.mkv&quot; yEnc\"><groups><group>alt.test</group></groups><segments><segment bytes=\"10\" number=\"1\">m@example.test</segment></segments></file></nzb>".into(),
            manifest: proto::LocalPublicationManifest { format: "reborn-manifest/1".into(), job_id: "who-job".into(), created_at: 10,
                files: vec![proto::LocalPublicationFile { publish_name: "movie.mkv".into(), original_name: "Movie.mkv".into(), path: vec![], size: 10, sha256: "a".repeat(64), sample_hash: None, media_info: None }] },
            confidence: proto::LocalPublicationConfidence::Unverified,
        };
        store
            .publish_local(&worker, &publication, tmp.path(), now())
            .unwrap();
        let (rows, _) = store
            .catalog_titles(&crate::store::CatalogFilter::default(), 10, 0)
            .unwrap();
        let json = serde_json::to_value(with_tmdb_catalog(&store, rows).unwrap()).unwrap();
        assert_eq!(json[0]["uploader"]["id"], worker.as_str());
        assert_eq!(json[0]["uploader"]["name"], "ana-mac");
        assert_eq!(json[0]["uploader"]["invite"], "Ana");
        assert_eq!(json[0]["uploader"]["revoked"], false);
    }
}

/// Coordinator releases live in their own repository, apart from the tool's.
pub const UPDATE_MANIFEST_URL: &str =
    "https://github.com/Reborn288/reborn-coordinator/releases/latest/download/latest.json";

/// Self-update settings: this repository's manifest unless `REBORN_UPDATE_URL`
/// points elsewhere.
fn updater_config() -> reborn_updater::UpdaterConfig {
    let mut cfg = reborn_updater::UpdaterConfig::for_component(
        reborn_updater::Component::Coordinator,
        env!("CARGO_PKG_VERSION"),
        std::env::var("REBORN_COORDINATOR_AUTO_UPDATE")
            .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
            .unwrap_or(true),
    );
    if std::env::var("REBORN_UPDATE_URL").map_or(true, |u| u.trim().is_empty()) {
        cfg.manifest_url = UPDATE_MANIFEST_URL.to_string();
    }
    cfg
}

async fn admin_update_status(State(st): State<Shared>) -> Json<reborn_updater::UpdateStatus> {
    Json(st.updater.status())
}

async fn admin_update_check(
    State(st): State<Shared>,
) -> ApiResult<Json<reborn_updater::UpdateStatus>> {
    st.updater
        .check_now()
        .await
        .map(Json)
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, "update_error", e.to_string()))
}

async fn admin_update_apply(
    State(st): State<Shared>,
) -> ApiResult<Json<reborn_updater::UpdateStatus>> {
    st.updater
        .prepare_and_schedule_restart(Duration::from_millis(350))
        .await
        .map(Json)
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, "update_error", e.to_string()))
}

/// Starts filling the TMDB cache in the background (idle without a key).
pub fn spawn_tmdb_filler(state: &Shared) -> Option<tokio::task::JoinHandle<()>> {
    let client = state.tmdb.clone()?;
    Some(crate::tmdb::spawn_filler(
        state.store.clone(),
        client,
        Arc::clone(&state.tmdb_wake),
    ))
}

/// Verifies the reported copy tasks every `copy_verify::EVERY_SECS` while a
/// 1Fichier API key is configured.
pub fn spawn_copy_verifier(state: &Shared) -> tokio::task::JoinHandle<()> {
    let store = state.store.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(
                crate::copy_verify::EVERY_SECS,
            ))
            .await;
            let key = match store
                .run(|s| s.setting(crate::store::KEY_ONEFICHIER_API_KEY))
                .await
            {
                Ok(Some(k)) if !k.trim().is_empty() => k,
                _ => continue,
            };
            let client = match crate::onefichier::OneFichier::new(
                key,
                reborn_providers::net_guard::NetPolicy::STRICT,
            ) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "copy verifier: no client");
                    continue;
                }
            };
            match crate::copy_verify::verify_reported_copies(&store, &client, 10, now()).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(verified = n, "copy tasks verified"),
                Err(e) => tracing::warn!(error = %e, "copy verification failed"),
            }
        }
    })
}

/// Writes the usage counted per API key since the last call. Counters that
/// cannot be written are kept for the next try.
pub async fn flush_api_key_usage(st: &AppState) -> Result<(), StoreError> {
    let batches = st.public_keys.take_usage();
    if batches.is_empty() {
        return Ok(());
    }
    let today = crate::store::public_day(now());
    let kept = batches.clone();
    match st
        .store
        .run(move |s| s.record_api_key_usage(&batches, today))
        .await
    {
        Ok(()) => Ok(()),
        Err(e) => {
            st.public_keys.restore_usage(kept);
            Err(e)
        }
    }
}

/// Writes the API key usage every [`API_KEY_USAGE_FLUSH`].
pub fn spawn_api_key_usage_flush(state: &Shared) -> tokio::task::JoinHandle<()> {
    let st = Arc::clone(state);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(API_KEY_USAGE_FLUSH).await;
            if let Err(e) = flush_api_key_usage(&st).await {
                tracing::warn!(error = %e, "could not write the API key usage");
            }
        }
    })
}

/// Starts the Telegram summary (idle until it is configured).
pub fn spawn_stats_report(state: &Shared) -> Option<tokio::task::JoinHandle<()>> {
    Some(crate::stats_report::spawn(
        state.store.clone(),
        state.telegram.clone()?,
        state.cfg.offline_after_secs,
        Arc::clone(&state.stats_wake),
    ))
}

/// Starts the Omicron task planner and optional NNTP fallback.
pub fn spawn_replica_checker(state: &Shared) -> tokio::task::JoinHandle<()> {
    crate::replica::spawn_checker(
        state.store.clone(),
        state.cfg.nzb_dir.clone(),
        Arc::clone(&state.replica_wake),
    )
}

/// A worker and what it is uploading right now.
#[derive(serde::Serialize)]
struct WorkerView {
    #[serde(flatten)]
    worker: crate::store::WorkerRow,
    current: Option<WithTmdb<crate::store::WorkerActivity>>,
}

/// A row plus its TMDB data (and, for jobs, the title the worker reported).
#[derive(serde::Serialize)]
struct WithTmdb<T: serde::Serialize> {
    #[serde(flatten)]
    row: T,
    tmdb: Option<crate::tmdb::TmdbView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_title: Option<String>,
    /// Jobs: extra retry rounds used (see `store::MAX_ROUNDS`).
    #[serde(skip_serializing_if = "Option::is_none")]
    rounds: Option<i64>,
    /// Catalog rows: batched replica verification summary (zero N+1).
    #[serde(skip_serializing_if = "Option::is_none")]
    replica: Option<crate::store::NzbReplicaSummary>,
    /// Catalog rows: the worker that published the file (batched).
    #[serde(skip_serializing_if = "Option::is_none")]
    uploader: Option<crate::store::WorkerIdentity>,
}

fn media_key(
    kind: Option<crate::media::Kind>,
    tmdb_id: Option<i64>,
    season: Option<i64>,
    episode: Option<i64>,
) -> Option<crate::store::MediaKey> {
    Some((kind?, tmdb_id?, season, episode))
}

fn with_tmdb_catalog(
    s: &Store,
    rows: Vec<crate::store::CatalogRow>,
) -> Result<Vec<WithTmdb<crate::store::CatalogRow>>, StoreError> {
    let views = s.tmdb_views(
        rows.iter()
            .filter_map(|r| media_key(r.kind, r.tmdb_id, r.season, r.episode)),
    )?;
    let nzb_ids: Vec<String> = rows.iter().map(|r| r.nzb_id.clone()).collect();
    let replicas = s.nzb_replica_summaries(&nzb_ids)?;
    let worker_ids: Vec<String> = rows.iter().filter_map(|r| r.worker_id.clone()).collect();
    let uploaders = s.worker_identities(&worker_ids)?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let replica = replicas.get(&r.nzb_id).cloned();
            let uploader = r.worker_id.as_ref().and_then(|w| uploaders.get(w).cloned());
            WithTmdb {
                uploader,
                tmdb: media_key(r.kind, r.tmdb_id, r.season, r.episode)
                    .and_then(|k| views.get(&k).cloned()),
                row: r,
                display_title: None,
                rounds: None,
                replica,
            }
        })
        .collect())
}

fn with_tmdb_jobs(
    s: &Store,
    rows: Vec<crate::store::JobRow>,
) -> Result<Vec<WithTmdb<crate::store::JobRow>>, StoreError> {
    let views = s.tmdb_views(
        rows.iter()
            .filter_map(|r| media_key(r.kind, r.tmdb_id, r.season, r.episode)),
    )?;
    let ids = rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
    let mut titles = s.job_titles(&ids)?;
    let rounds = s.job_rounds(&ids)?;
    Ok(rows
        .into_iter()
        .map(|r| WithTmdb {
            tmdb: media_key(r.kind, r.tmdb_id, r.season, r.episode)
                .and_then(|k| views.get(&k).cloned()),
            display_title: titles.remove(&r.id),
            rounds: rounds.get(&r.id).copied(),
            replica: None,
            uploader: None,
            row: r,
        })
        .collect())
}
