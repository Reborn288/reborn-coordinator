//! Coordinator persistence and queue logic (SQLite, WAL).
//!
//! Every method takes `now` (unix seconds) so lease behaviour is testable.
//!
//! Guarantees enforced by the database itself:
//! * `jobs.normalized_link` is UNIQUE → a link is queued once.
//! * a partial UNIQUE index allows at most **one active assignment per job**
//!   (`assignments(job_id) WHERE state = 'active'`), so two workers can never
//!   hold a valid assignment for the same job, even under concurrency.
//! * assignment-scoped writes check `assignment_id + lease token hash +
//!   state = active + not expired` in the same transaction (fencing).

use crate::media::{self, Kind, MediaMeta, Problem};
use reborn_core::ids::random_token;
use reborn_media::{MatchSource, MatchStatus};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use sha2::Digest;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Schema history of the single-file database (`coordinator.db`) up to
/// 0.1.51. Frozen: the split files are built from its last version, and
/// later changes go to [`split::UPGRADES`].
pub const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE jobs (
    id TEXT PRIMARY KEY,
    link TEXT NOT NULL,
    normalized_link TEXT NOT NULL UNIQUE,
    source_id TEXT,
    priority INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL CHECK (state IN ('pending','resolving','searching','awaiting_verification','assigned',
        'running','paused','retrying','reused','completed','failed','cancelled')),
    attempts INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 5,
    last_error TEXT,
    worker_id TEXT,
    nzb_id TEXT,
    bytes_total INTEGER NOT NULL DEFAULT 0,
    bytes_confirmed INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    completed_at INTEGER
);
CREATE INDEX jobs_queue ON jobs(state, priority DESC, created_at);
CREATE INDEX jobs_source ON jobs(source_id);
CREATE TABLE workers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    platform TEXT NOT NULL,
    app_version TEXT NOT NULL,
    status TEXT NOT NULL,
    status_detail TEXT,
    revoked INTEGER NOT NULL DEFAULT 0,
    last_seen INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    bytes_downloaded INTEGER NOT NULL DEFAULT 0,
    bytes_uploaded INTEGER NOT NULL DEFAULT 0,
    jobs_completed INTEGER NOT NULL DEFAULT 0,
    jobs_failed INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE enrollment_tokens (
    token_hash TEXT PRIMARY KEY,
    label TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_at INTEGER,
    worker_id TEXT
);
CREATE TABLE assignments (
    id TEXT PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs(id),
    worker_id TEXT NOT NULL REFERENCES workers(id),
    lease_token_hash TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('active','completed','failed','expired','cancelled','released')),
    assigned_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    last_heartbeat INTEGER,
    ended_at INTEGER
);
CREATE UNIQUE INDEX one_active_assignment_per_job ON assignments(job_id) WHERE state = 'active';
CREATE INDEX assignments_expiry ON assignments(state, expires_at);
CREATE TABLE nzbs (
    id TEXT PRIMARY KEY,
    job_id TEXT,
    provenance TEXT NOT NULL CHECK (provenance IN ('local_generated','indexer','manual_import')),
    state TEXT NOT NULL CHECK (state IN ('partial','complete','verified','unavailable')),
    indexer TEXT,
    size INTEGER NOT NULL,
    xml_sha256 TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE catalog_files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id TEXT,
    nzb_id TEXT NOT NULL REFERENCES nzbs(id),
    original_name TEXT NOT NULL,
    publish_name TEXT NOT NULL,
    size INTEGER NOT NULL,
    sha256 TEXT,
    provenance TEXT NOT NULL,
    confidence TEXT NOT NULL CHECK (confidence IN ('confirmed','probable','unverified')),
    worker_id TEXT,
    published_at INTEGER NOT NULL,
    last_verified_at INTEGER
);
CREATE INDEX catalog_sha ON catalog_files(sha256, size);
CREATE TABLE events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    job_id TEXT,
    worker_id TEXT,
    kind TEXT NOT NULL,
    detail TEXT
);
CREATE TABLE admin_sessions (
    token_hash TEXT PRIMARY KEY,
    csrf TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
"#,
    // What each link is: film or series episode, TMDB id, quality and audio.
    r#"
ALTER TABLE jobs ADD COLUMN kind TEXT CHECK (kind IN ('movie','series'));
ALTER TABLE jobs ADD COLUMN tmdb_id INTEGER;
ALTER TABLE jobs ADD COLUMN season INTEGER;
ALTER TABLE jobs ADD COLUMN episode INTEGER;
ALTER TABLE jobs ADD COLUMN quality TEXT;
ALTER TABLE jobs ADD COLUMN audio TEXT;
ALTER TABLE catalog_files ADD COLUMN kind TEXT CHECK (kind IN ('movie','series'));
ALTER TABLE catalog_files ADD COLUMN tmdb_id INTEGER;
ALTER TABLE catalog_files ADD COLUMN season INTEGER;
ALTER TABLE catalog_files ADD COLUMN episode INTEGER;
ALTER TABLE catalog_files ADD COLUMN quality TEXT;
ALTER TABLE catalog_files ADD COLUMN audio TEXT;
CREATE INDEX jobs_kind ON jobs(kind, tmdb_id, season, episode);
CREATE INDEX catalog_kind ON catalog_files(kind, tmdb_id, season, episode);
"#,
    // Paging the jobs list (newest first) without sorting the whole table.
    r#"
CREATE INDEX jobs_created ON jobs(created_at);
CREATE INDEX jobs_kind_created ON jobs(kind, created_at);
CREATE INDEX jobs_state_created ON jobs(state, created_at);
"#,
    r#"
CREATE TABLE external_nzb_jobs (
    guid TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    source TEXT,
    state TEXT NOT NULL CHECK (state IN ('pending','stored','sending','sent','failed','uncertain')),
    nzb_id TEXT REFERENCES nzbs(id) ON DELETE SET NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    telegram_message_id INTEGER,
    retry_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE external_nzb_media (
    guid TEXT NOT NULL REFERENCES external_nzb_jobs(guid) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    tmdb_id INTEGER NOT NULL,
    season INTEGER,
    episode INTEGER,
    quality TEXT NOT NULL,
    audio TEXT NOT NULL
);
CREATE UNIQUE INDEX external_nzb_media_identity
    ON external_nzb_media(guid,kind,tmdb_id,COALESCE(season,-1),COALESCE(episode,-1),quality,audio);
CREATE INDEX external_nzb_queue ON external_nzb_jobs(state,created_at,guid);
CREATE INDEX external_nzb_recent ON external_nzb_jobs(created_at,guid);
"#,
    // Community view (D31): the nick each worker chooses (`nick_key` is its
    // lowercase form and groups the computers of one collaborator), the
    // upload speed measured between heartbeats, and a display title per job
    // (the main file name the worker reports).
    r#"
ALTER TABLE workers ADD COLUMN nick TEXT;
ALTER TABLE workers ADD COLUMN nick_key TEXT;
-- NULL = no figure yet (also for uploads already running when upgrading)
ALTER TABLE assignments ADD COLUMN hb_bytes_uploaded INTEGER;
ALTER TABLE assignments ADD COLUMN upload_bps INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN title TEXT;
CREATE INDEX jobs_completed_at ON jobs(state, completed_at);
CREATE INDEX catalog_job ON catalog_files(job_id);
"#,
    // TMDB cache (see `crate::tmdb`): one row per film/series and per episode.
    r#"
CREATE TABLE tmdb_meta (
    kind TEXT NOT NULL CHECK (kind IN ('movie','series')),
    tmdb_id INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('ok','not_found','error')),
    title TEXT,
    year INTEGER,
    overview TEXT,
    poster_path TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    fetched_at INTEGER NOT NULL,
    retry_at INTEGER,
    PRIMARY KEY (kind, tmdb_id)
);
CREATE TABLE tmdb_episode (
    tmdb_id INTEGER NOT NULL,
    season INTEGER NOT NULL,
    episode INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('ok','not_found','error')),
    name TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    fetched_at INTEGER NOT NULL,
    retry_at INTEGER,
    PRIMARY KEY (tmdb_id, season, episode)
);
CREATE INDEX catalog_published ON catalog_files(published_at);
"#,
    // Failed links get more rounds once the rest of the queue is done
    // (see `Store::start_retry_round`).
    r#"
ALTER TABLE jobs ADD COLUMN rounds INTEGER NOT NULL DEFAULT 0;
"#,
    // Media identification, Palantir normalized_name, streaming probe metadata
    // and persistent catalog audit log (`catalog_events`).
    r#"
ALTER TABLE catalog_files ADD COLUMN normalized_name TEXT;
ALTER TABLE catalog_files ADD COLUMN media_info_json TEXT;
ALTER TABLE catalog_files ADD COLUMN original_path_json TEXT;
ALTER TABLE catalog_files ADD COLUMN duration_secs INTEGER;
ALTER TABLE catalog_files ADD COLUMN match_source TEXT;
ALTER TABLE catalog_files ADD COLUMN match_status TEXT NOT NULL DEFAULT 'confirmed';
ALTER TABLE catalog_files ADD COLUMN warnings_json TEXT;
ALTER TABLE tmdb_meta ADD COLUMN runtime_mins INTEGER;
CREATE TABLE catalog_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    catalog_file_id INTEGER REFERENCES catalog_files(id) ON DELETE SET NULL,
    nzb_id TEXT,
    event_type TEXT NOT NULL,
    original_name TEXT,
    normalized_name TEXT,
    match_source TEXT,
    detail TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX catalog_events_file ON catalog_events(catalog_file_id);
CREATE INDEX catalog_events_nzb ON catalog_events(nzb_id);
CREATE INDEX catalog_pending_norm ON catalog_files(id) WHERE normalized_name IS NULL;
"#,
    // Optional replica verification across reference Usenet backbones
    // (`nzb_replicas`) and worker post-upload verification telemetry on `nzbs`.
    r#"
CREATE TABLE nzb_replicas (
    nzb_id TEXT NOT NULL REFERENCES nzbs(id) ON DELETE CASCADE,
    account_label TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending','ok','incomplete','corrupt','missing')),
    segments_total INTEGER NOT NULL DEFAULT 0,
    segments_present INTEGER NOT NULL DEFAULT 0,
    bodies_sampled INTEGER NOT NULL DEFAULT 0,
    bodies_ok INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    checked_at INTEGER,
    next_check_at INTEGER,
    last_error TEXT,
    first_failed_at INTEGER,
    check_duration_ms INTEGER,
    missing_json TEXT,
    PRIMARY KEY (nzb_id, account_label)
);
CREATE INDEX nzb_replicas_next_check ON nzb_replicas(next_check_at);
ALTER TABLE nzbs ADD COLUMN worker_checked INTEGER;
ALTER TABLE nzbs ADD COLUMN worker_not_propagated INTEGER;
ALTER TABLE nzbs ADD COLUMN worker_cross_server INTEGER;
ALTER TABLE nzbs ADD COLUMN worker_check_ms INTEGER;
"#,
    // Distributed Omicron checks and private spool fingerprints.
    r#"
ALTER TABLE jobs ADD COLUMN replica_generation INTEGER NOT NULL DEFAULT 0;
CREATE INDEX assignments_worker_job ON assignments(worker_id, job_id);
-- Legacy verified rows may have been checked on a different backbone.
UPDATE nzbs SET state = 'complete' WHERE state = 'verified';
-- Keep historic account checks and worker telemetry for existing databases.
ALTER TABLE assignments ADD COLUMN completed_nzb_id TEXT;

CREATE TABLE replica_checks (
    nzb_id TEXT PRIMARY KEY REFERENCES nzbs(id) ON DELETE CASCADE,
    status TEXT NOT NULL DEFAULT 'pending',
    -- Non-NULL until the planner has materialized the first tasks or the next
    -- maintenance sample. NULL means the current round has tasks or is closed.
    plan_at INTEGER,
    version INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    present INTEGER NOT NULL DEFAULT 0,
    checked_at INTEGER,
    force_full INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX replica_plan_due ON replica_checks(plan_at, nzb_id)
    WHERE plan_at IS NOT NULL AND (status != 'verified' OR force_full = 1);
CREATE INDEX replica_maintenance_due ON replica_checks(plan_at, nzb_id)
    WHERE plan_at IS NOT NULL AND status = 'verified' AND force_full = 0;
INSERT INTO replica_checks(nzb_id, status, plan_at)
    SELECT id, CASE state WHEN 'unavailable' THEN 'unavailable' ELSE 'pending' END,
           CASE state WHEN 'complete' THEN created_at + 3600 END
    FROM nzbs WHERE state IN ('complete', 'unavailable');

CREATE TABLE replica_shards (
    id INTEGER PRIMARY KEY,
    nzb_id TEXT NOT NULL REFERENCES replica_checks(nzb_id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    first_segment INTEGER NOT NULL,
    segments BLOB NOT NULL,
    segment_count INTEGER NOT NULL,
    bodies TEXT NOT NULL
);
CREATE INDEX replica_shards_nzb ON replica_shards(nzb_id, version);

CREATE TABLE replica_tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    shard_id INTEGER NOT NULL REFERENCES replica_shards(id) ON DELETE CASCADE,
    first_idx INTEGER NOT NULL,
    end_idx INTEGER NOT NULL,
    subset TEXT,
    maintenance INTEGER NOT NULL,
    stage TEXT NOT NULL DEFAULT 'primary',
    due_at INTEGER NOT NULL,
    available_at INTEGER,
    checker TEXT,
    account_id TEXT,
    token_hash TEXT,
    primary_checker TEXT,
    primary_bad TEXT,
    audit_checker TEXT,
    audit_bad TEXT,
    present INTEGER NOT NULL DEFAULT 0,
    bad_count INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX replica_tasks_due ON replica_tasks(available_at, id) WHERE available_at IS NOT NULL;
CREATE INDEX replica_tasks_shard ON replica_tasks(shard_id);
CREATE INDEX replica_tasks_checker ON replica_tasks(checker, available_at) WHERE checker IS NOT NULL;

CREATE TABLE replica_reports (
    id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL,
    nzb_id TEXT NOT NULL REFERENCES replica_checks(nzb_id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    first_segment INTEGER NOT NULL,
    stage TEXT NOT NULL,
    first_idx INTEGER NOT NULL,
    end_idx INTEGER NOT NULL,
    subset TEXT,
    checker TEXT NOT NULL,
    account_id TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    checked_at INTEGER NOT NULL,
    segments_present INTEGER NOT NULL,
    segments_total INTEGER NOT NULL,
    bodies_ok INTEGER NOT NULL,
    bodies_sampled INTEGER NOT NULL,
    result TEXT NOT NULL,
    elapsed_ms INTEGER NOT NULL
);
CREATE INDEX replica_reports_nzb ON replica_reports(nzb_id, version, id DESC);

CREATE TABLE replica_peers (
    worker_id TEXT PRIMARY KEY,
    seen_at INTEGER NOT NULL
);
CREATE TABLE replica_fingerprints (
    worker_id TEXT NOT NULL REFERENCES replica_peers(worker_id) ON DELETE CASCADE,
    account_id TEXT NOT NULL,
    measured_at INTEGER NOT NULL,
    high TEXT NOT NULL,
    rates TEXT NOT NULL,
    known INTEGER NOT NULL,
    capacity INTEGER NOT NULL,
    spool TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (worker_id, account_id)
);
CREATE INDEX replica_fingerprints_spool ON replica_fingerprints(spool, measured_at, worker_id);
"#,
    // Fast pre-upload binary deduplication across different links/providers:
    // 3-window sample hash indexed alongside exact byte size, plus index on
    // `catalog_files(nzb_id)` for O(log N) multi-file NZB verification.
    r#"
ALTER TABLE catalog_files ADD COLUMN sample_hash TEXT;
CREATE INDEX catalog_size_sample ON catalog_files(size, sample_hash)
    WHERE sample_hash IS NOT NULL;
CREATE INDEX catalog_nzb ON catalog_files(nzb_id);
"#,
    // Recent per-worker upload speed carried over from completed assignments
    // so fast small files (finishing before the first heartbeat) still count
    // toward live community speed while the worker is actively uploading.
    r#"
ALTER TABLE workers ADD COLUMN last_upload_bps INTEGER NOT NULL DEFAULT 0;
ALTER TABLE workers ADD COLUMN last_upload_bps_at INTEGER;
"#,
    // Public catalog lists: full TMDB dates for "new releases" (`dated_at`
    // NULL = cached before dates were kept; the TMDB filler sweeps those
    // again) and anonymous daily NZB download counts for "popular".
    r#"
ALTER TABLE tmdb_meta ADD COLUMN release_date TEXT;
ALTER TABLE tmdb_meta ADD COLUMN dated_at INTEGER;
ALTER TABLE tmdb_episode ADD COLUMN air_date TEXT;
ALTER TABLE tmdb_episode ADD COLUMN dated_at INTEGER;
CREATE TABLE nzb_grabs (
    nzb_id TEXT NOT NULL,
    day INTEGER NOT NULL,
    grabs INTEGER NOT NULL,
    PRIMARY KEY (nzb_id, day)
) WITHOUT ROWID;
CREATE INDEX nzb_grabs_day ON nzb_grabs(day);
"#,
    // A failed job whose worker asked to wait (e.g. a hoster link confirmed
    // down) is not handed out again until this Unix timestamp. 0 = no delay.
    r#"
ALTER TABLE jobs ADD COLUMN not_before INTEGER NOT NULL DEFAULT 0;
"#,
    // Which hoster accounts (anonymous fingerprints) reported a job's link
    // down: it is re-checked by other accounts before being given up.
    r#"
ALTER TABLE workers ADD COLUMN source_account TEXT;
CREATE TABLE job_unavailable_reports (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    account TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    reported_at INTEGER NOT NULL,
    PRIMARY KEY (job_id, account, worker_id)
);
"#,
    // Segment lists of closed Omicron rounds were kept forever (one copy of
    // every NZB's message-ids, gigabytes on busy coordinators). Only open
    // rounds need them; the next round rebuilds them from the NZB file.
    // Their finished tasks go with them (ON DELETE CASCADE).
    r#"
DELETE FROM replica_shards WHERE nzb_id NOT IN (
    SELECT s.nzb_id FROM replica_shards s JOIN replica_tasks t ON t.shard_id = s.id
    WHERE t.available_at IS NOT NULL);
"#,
    r#"
CREATE TABLE local_publications (
    worker_id TEXT NOT NULL REFERENCES workers(id),
    job_id TEXT NOT NULL,
    nzb_id TEXT NOT NULL REFERENCES nzbs(id) ON DELETE CASCADE,
    manifest_json TEXT NOT NULL,
    title TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (worker_id, job_id)
) WITHOUT ROWID;
"#,
    // PAR2 awareness for Omicron rounds: which segments belong to which
    // recovery set (`par2_map`), the losses a verified NZB is known to repair
    // with PAR2 (`known_bad`) and each finished task's remaining losses.
    r#"
ALTER TABLE replica_checks ADD COLUMN par2_map TEXT;
ALTER TABLE replica_checks ADD COLUMN known_bad TEXT;
ALTER TABLE replica_tasks ADD COLUMN final_bad TEXT;
"#,
    // Uploads from a worker arrived without quality/audio and identification
    // did not store what it read from the file name: identify them again so
    // the public API gets their languages.
    r#"
UPDATE catalog_files SET normalized_name = NULL
 WHERE provenance = 'local_generated' AND match_status = 'confirmed'
   AND (audio IS NULL OR audio = '' OR quality IS NULL OR quality = '');
"#,
    // Languages read from the file name of local uploads without stream
    // information missed many (Hungarian, Polish…): read them again.
    r#"
UPDATE catalog_files SET normalized_name = NULL, audio = NULL
 WHERE match_source = 'local' AND media_info_json IS NULL;
"#,
    // 0.1.30 turned Latino (`lat`) into `spa` when reading those names again.
    r#"
UPDATE catalog_files SET normalized_name = NULL, audio = NULL
 WHERE match_source = 'local' AND media_info_json IS NULL;
"#,
    // Upload speed per worker across jobs (see `upload_speed`): bytes each
    // report added, and the highest speed measured.
    r#"
CREATE TABLE worker_upload_samples (
    worker_id TEXT NOT NULL,
    at INTEGER NOT NULL,
    since INTEGER NOT NULL,
    bytes INTEGER NOT NULL
);
CREATE INDEX worker_upload_samples_at ON worker_upload_samples(at);
CREATE INDEX worker_upload_samples_worker ON worker_upload_samples(worker_id, at);
ALTER TABLE workers ADD COLUMN peak_upload_bps INTEGER NOT NULL DEFAULT 0;
ALTER TABLE workers ADD COLUMN peak_upload_bps_at INTEGER;
"#,
    // Content metadata imported from a catalog (see `store::content_meta`):
    // release date, category and genres as TMDB genre ids. Jobs copy the
    // release date into `dispatch_date` (kept in step by triggers) so the
    // queue walks one index: films and episodes alternate, oldest first.
    // `dispatch_date` = '9999-12-31' when unknown, so those go last.
    r#"
CREATE TABLE content_meta (
    kind TEXT NOT NULL CHECK (kind IN ('movie','series')),
    tmdb_id INTEGER NOT NULL,
    release_date TEXT,
    category TEXT,
    source TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (kind, tmdb_id)
) WITHOUT ROWID;
CREATE TABLE genres (
    id INTEGER PRIMARY KEY,
    name_es TEXT NOT NULL
);
INSERT INTO genres (id, name_es) VALUES
    (28, 'Acción'), (12, 'Aventura'), (16, 'Animación'), (35, 'Comedia'),
    (80, 'Crimen'), (99, 'Documental'), (18, 'Drama'), (10751, 'Familia'),
    (14, 'Fantasía'), (36, 'Historia'), (27, 'Terror'), (10402, 'Música'),
    (9648, 'Misterio'), (10749, 'Romance'), (878, 'Ciencia ficción'),
    (10770, 'Película de TV'), (53, 'Suspense'), (10752, 'Bélica'), (37, 'Western'),
    (10759, 'Acción y aventura'), (10762, 'Peques'), (10763, 'Actualidad'),
    (10764, 'Reality'), (10765, 'Ciencia ficción y fantasía'), (10766, 'Telenovela'),
    (10767, 'Programa de TV'), (10768, 'Bélica y política');
CREATE TABLE content_genres (
    kind TEXT NOT NULL CHECK (kind IN ('movie','series')),
    tmdb_id INTEGER NOT NULL,
    genre_id INTEGER NOT NULL REFERENCES genres(id),
    PRIMARY KEY (kind, tmdb_id, genre_id)
) WITHOUT ROWID;
CREATE INDEX content_genres_genre ON content_genres(genre_id, kind, tmdb_id);
ALTER TABLE jobs ADD COLUMN dispatch_date TEXT NOT NULL DEFAULT '9999-12-31';
CREATE INDEX jobs_dispatch ON jobs(state, kind, priority DESC, dispatch_date, season, episode, created_at);
UPDATE jobs SET dispatch_date = COALESCE(
    (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
      WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'ok'),
    '9999-12-31')
 WHERE kind IS NOT NULL AND tmdb_id IS NOT NULL;
CREATE TRIGGER jobs_dispatch_insert AFTER INSERT ON jobs
WHEN NEW.kind IS NOT NULL AND NEW.tmdb_id IS NOT NULL
BEGIN
    UPDATE jobs SET dispatch_date = COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = NEW.kind AND m.tmdb_id = NEW.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = NEW.kind AND t.tmdb_id = NEW.tmdb_id AND t.status = 'ok'),
        '9999-12-31')
     WHERE id = NEW.id;
END;
CREATE TRIGGER jobs_dispatch_media AFTER UPDATE OF kind, tmdb_id ON jobs
BEGIN
    UPDATE jobs SET dispatch_date = COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = NEW.kind AND m.tmdb_id = NEW.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = NEW.kind AND t.tmdb_id = NEW.tmdb_id AND t.status = 'ok'),
        '9999-12-31')
     WHERE id = NEW.id;
END;
CREATE TRIGGER content_meta_dispatch_insert AFTER INSERT ON content_meta
WHEN NULLIF(NEW.release_date, '') IS NOT NULL
BEGIN
    UPDATE jobs SET dispatch_date = NEW.release_date
     WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id AND dispatch_date IS NOT NEW.release_date;
END;
CREATE TRIGGER content_meta_dispatch_update AFTER UPDATE OF release_date ON content_meta
WHEN NULLIF(NEW.release_date, '') IS NOT NULL
BEGIN
    UPDATE jobs SET dispatch_date = NEW.release_date
     WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id AND dispatch_date IS NOT NEW.release_date;
END;
CREATE TRIGGER tmdb_meta_dispatch AFTER INSERT ON tmdb_meta
WHEN NEW.status = 'ok' AND NULLIF(NEW.release_date, '') IS NOT NULL
 AND NOT EXISTS (SELECT 1 FROM content_meta m WHERE m.kind = NEW.kind AND m.tmdb_id = NEW.tmdb_id
                 AND NULLIF(m.release_date, '') IS NOT NULL)
BEGIN
    UPDATE jobs SET dispatch_date = NEW.release_date
     WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id AND dispatch_date IS NOT NEW.release_date;
END;
"#,
    // Catalog title, synopsis and poster: shown when TMDB does not know an
    // id (the catalog's own series). Those titles (`not_found`) go last in
    // their kind whatever date the catalog gives them. One expression
    // decides a job's `dispatch_date` in every trigger.
    r#"
ALTER TABLE content_meta ADD COLUMN title TEXT;
ALTER TABLE content_meta ADD COLUMN overview TEXT;
ALTER TABLE content_meta ADD COLUMN poster_path TEXT;
DROP TRIGGER jobs_dispatch_insert;
DROP TRIGGER jobs_dispatch_media;
DROP TRIGGER content_meta_dispatch_insert;
DROP TRIGGER content_meta_dispatch_update;
DROP TRIGGER tmdb_meta_dispatch;
UPDATE jobs SET dispatch_date = CASE WHEN EXISTS (SELECT 1 FROM tmdb_meta t
                   WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'not_found')
     THEN '9999-12-31'
     ELSE COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = jobs.kind AND m.tmdb_id = jobs.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'ok'),
        '9999-12-31') END
 WHERE kind IS NOT NULL AND tmdb_id IS NOT NULL;
CREATE TRIGGER jobs_dispatch_insert AFTER INSERT ON jobs
WHEN NEW.kind IS NOT NULL AND NEW.tmdb_id IS NOT NULL
BEGIN
    UPDATE jobs SET dispatch_date = CASE WHEN EXISTS (SELECT 1 FROM tmdb_meta t
                   WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'not_found')
     THEN '9999-12-31'
     ELSE COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = jobs.kind AND m.tmdb_id = jobs.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'ok'),
        '9999-12-31') END WHERE id = NEW.id;
END;
CREATE TRIGGER jobs_dispatch_media AFTER UPDATE OF kind, tmdb_id ON jobs
BEGIN
    UPDATE jobs SET dispatch_date = CASE WHEN EXISTS (SELECT 1 FROM tmdb_meta t
                   WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'not_found')
     THEN '9999-12-31'
     ELSE COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = jobs.kind AND m.tmdb_id = jobs.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'ok'),
        '9999-12-31') END WHERE id = NEW.id;
END;
CREATE TRIGGER content_meta_dispatch_insert AFTER INSERT ON content_meta
BEGIN
    UPDATE jobs SET dispatch_date = CASE WHEN EXISTS (SELECT 1 FROM tmdb_meta t
                   WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'not_found')
     THEN '9999-12-31'
     ELSE COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = jobs.kind AND m.tmdb_id = jobs.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'ok'),
        '9999-12-31') END WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id;
END;
CREATE TRIGGER content_meta_dispatch_update AFTER UPDATE OF release_date ON content_meta
BEGIN
    UPDATE jobs SET dispatch_date = CASE WHEN EXISTS (SELECT 1 FROM tmdb_meta t
                   WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'not_found')
     THEN '9999-12-31'
     ELSE COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = jobs.kind AND m.tmdb_id = jobs.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'ok'),
        '9999-12-31') END WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id;
END;
CREATE TRIGGER tmdb_meta_dispatch AFTER INSERT ON tmdb_meta
BEGIN
    UPDATE jobs SET dispatch_date = CASE WHEN EXISTS (SELECT 1 FROM tmdb_meta t
                   WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'not_found')
     THEN '9999-12-31'
     ELSE COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = jobs.kind AND m.tmdb_id = jobs.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'ok'),
        '9999-12-31') END WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id;
END;
CREATE TRIGGER tmdb_meta_dispatch_update AFTER UPDATE OF status, release_date ON tmdb_meta
BEGIN
    UPDATE jobs SET dispatch_date = CASE WHEN EXISTS (SELECT 1 FROM tmdb_meta t
                   WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'not_found')
     THEN '9999-12-31'
     ELSE COALESCE(
        (SELECT NULLIF(m.release_date, '') FROM content_meta m
          WHERE m.kind = jobs.kind AND m.tmdb_id = jobs.tmdb_id),
        (SELECT NULLIF(t.release_date, '') FROM tmdb_meta t
          WHERE t.kind = jobs.kind AND t.tmdb_id = jobs.tmdb_id AND t.status = 'ok'),
        '9999-12-31') END WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id;
END;
"#,
    // Quality as a dispatch tie-break after the release date (and season and
    // episode): 1080p first, then from best to worst (8K, Dolby Vision, 4K
    // HDR10+, 4K HDR, 4K, HD, SD), unknown labels last. Virtual column, so
    // it follows `quality` with no triggers; the dispatch index gains it.
    r#"
ALTER TABLE jobs ADD COLUMN quality_rank INTEGER GENERATED ALWAYS AS (CASE
    WHEN quality LIKE '1080%' THEN 0
    WHEN quality LIKE '8K%' THEN 1
    WHEN quality LIKE 'DV%' THEN 2
    WHEN quality LIKE '4K%HDR10+%' THEN 3
    WHEN quality LIKE '4K%HDR%' THEN 4
    WHEN quality LIKE '4K%' THEN 5
    WHEN quality LIKE 'HD%' OR quality LIKE '720%' THEN 6
    WHEN quality LIKE 'SD%' THEN 7
    ELSE 8 END) VIRTUAL;
DROP INDEX jobs_dispatch;
CREATE INDEX jobs_dispatch ON jobs(state, kind, priority DESC, dispatch_date, season, episode, quality_rank, created_at);
"#,
    // `REPEATED` stored in `jobs.repeated` for the jobs waiting in the queue
    // (pending and retrying), so the first claim pass ("new content first")
    // walks only new jobs instead of every repeated one before them (176k
    // repeated series made each claim scan for ~0.5 s with the single DB
    // connection held). Triggers refresh the waiting jobs of a content key
    // whenever the catalog or another job of that key changes; the claim still
    // checks `REPEATED` itself, so the flag only narrows the scan. The
    // expression below must stay equal to `REPEATED` (a test checks it).
    r#"
ALTER TABLE jobs ADD COLUMN repeated INTEGER NOT NULL DEFAULT 0;
UPDATE jobs SET repeated = 1 WHERE state IN ('pending','retrying') AND (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)));
CREATE INDEX jobs_dispatch_new ON jobs(state, kind, repeated, priority DESC, dispatch_date, season, episode, quality_rank, created_at);
CREATE TRIGGER jobs_repeated_insert AFTER INSERT ON jobs
WHEN NEW.kind IS NOT NULL AND NEW.tmdb_id IS NOT NULL
BEGIN
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id AND season IS NEW.season AND episode IS NEW.episode
       AND state IN ('pending','retrying');
END;
CREATE TRIGGER jobs_repeated_self AFTER UPDATE OF state, kind, tmdb_id, season, episode ON jobs
WHEN NEW.state IN ('pending','retrying')
BEGIN
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE id = NEW.id;
END;
CREATE TRIGGER jobs_repeated_siblings AFTER UPDATE OF state, kind, tmdb_id, season, episode ON jobs
WHEN (OLD.state IN ('assigned','running','completed','reused')) IS NOT (NEW.state IN ('assigned','running','completed','reused'))
  OR OLD.kind IS NOT NEW.kind OR OLD.tmdb_id IS NOT NEW.tmdb_id
  OR OLD.season IS NOT NEW.season OR OLD.episode IS NOT NEW.episode
BEGIN
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE kind = OLD.kind AND tmdb_id = OLD.tmdb_id AND season IS OLD.season AND episode IS OLD.episode
       AND state IN ('pending','retrying');
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id AND season IS NEW.season AND episode IS NEW.episode
       AND state IN ('pending','retrying');
END;
CREATE TRIGGER jobs_repeated_delete AFTER DELETE ON jobs
WHEN OLD.state IN ('assigned','running','completed','reused')
BEGIN
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE kind = OLD.kind AND tmdb_id = OLD.tmdb_id AND season IS OLD.season AND episode IS OLD.episode
       AND state IN ('pending','retrying');
END;
CREATE TRIGGER catalog_repeated_insert AFTER INSERT ON catalog_files
WHEN NEW.kind IS NOT NULL AND NEW.tmdb_id IS NOT NULL
BEGIN
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id AND season IS NEW.season AND episode IS NEW.episode
       AND state IN ('pending','retrying');
END;
CREATE TRIGGER catalog_repeated_delete AFTER DELETE ON catalog_files
WHEN OLD.kind IS NOT NULL AND OLD.tmdb_id IS NOT NULL
BEGIN
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE kind = OLD.kind AND tmdb_id = OLD.tmdb_id AND season IS OLD.season AND episode IS OLD.episode
       AND state IN ('pending','retrying');
END;
CREATE TRIGGER catalog_repeated_update AFTER UPDATE OF job_id, kind, tmdb_id, season, episode ON catalog_files
BEGIN
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE kind = OLD.kind AND tmdb_id = OLD.tmdb_id AND season IS OLD.season AND episode IS OLD.episode
       AND state IN ('pending','retrying');
    UPDATE jobs SET repeated = (jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.job_id IS NOT jobs.id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))
     WHERE kind = NEW.kind AND tmdb_id = NEW.tmdb_id AND season IS NEW.season AND episode IS NEW.episode
       AND state IN ('pending','retrying');
END;
"#,
    // API keys of the public API (one per service) and their daily usage.
    r#"
CREATE TABLE api_keys (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    key_hash TEXT NOT NULL UNIQUE,
    key_prefix TEXT NOT NULL,
    can_search INTEGER NOT NULL DEFAULT 1,
    can_get INTEGER NOT NULL DEFAULT 1,
    per_minute INTEGER,
    grabs_per_day INTEGER,
    disabled INTEGER NOT NULL DEFAULT 0,
    note TEXT,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    last_ip TEXT,
    last_ua TEXT
);
CREATE TABLE api_key_usage (
    key_id TEXT NOT NULL,
    day INTEGER NOT NULL,
    searches INTEGER NOT NULL DEFAULT 0,
    lists INTEGER NOT NULL DEFAULT 0,
    grabs INTEGER NOT NULL DEFAULT 0,
    limited INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (key_id, day)
) WITHOUT ROWID;
CREATE INDEX api_key_usage_day ON api_key_usage(day);
"#,
    // Other ids of a catalog entry, so titles TMDB does not have (or not yet)
    // can still be published and searched: TVDB from the uploader's
    // manifest or a `[tvdbid=…]` tag, IMDb (`tt…`) from a tag.
    r#"
ALTER TABLE catalog_files ADD COLUMN tvdb_id INTEGER;
ALTER TABLE catalog_files ADD COLUMN imdb_id TEXT;
UPDATE catalog_files SET tvdb_id = s.tvdb
  FROM (SELECT nzb_id, CAST(json_extract(manifest_json, '$[1].tvdb_id') AS INTEGER) AS tvdb
          FROM local_publications
         WHERE json_extract(manifest_json, '$[1].tvdb_id') IS NOT NULL) AS s
 WHERE catalog_files.nzb_id = s.nzb_id;
CREATE INDEX catalog_tvdb ON catalog_files(tvdb_id, season, episode) WHERE tvdb_id IS NOT NULL;
CREATE INDEX catalog_imdb ON catalog_files(imdb_id) WHERE imdb_id IS NOT NULL;
"#,
    "CREATE INDEX local_publications_nzb ON local_publications(nzb_id);",
];

mod advert_purge;
mod api_keys;
mod catalog_search;
mod catalog_titles;
mod content_meta;
mod external_nzb;
mod live_uploads;
mod local_replay;
mod media_json;
mod public_catalog;
mod public_lists;
mod replica;
mod replica_tasks;
mod retention;
mod rounds;
mod slim;
mod source_blocks;
pub mod split;
mod spools;
mod tmdb;
mod upload_speed;
mod uploader;
mod uploader_browse;
mod uploaders;
pub use api_keys::{
    API_KEY_MAX_PER_MINUTE, API_KEY_USAGE_RETENTION_DAYS, ApiKey, ApiKeyInput, ApiKeyUsage,
    ApiKeyUsageBatch,
};
pub use catalog_titles::{CatalogFilter, MAX_TITLES_PER_PAGE};
pub use content_meta::{
    DEFAULT_DISPATCH_MIX, KEY_DISPATCH_MIX, MetaImportReport, UnavailableReset, genre_id,
    parse_dispatch_mix,
};
pub use external_nzb::{ExternalNzbBatch, ExternalNzbInput, ExternalNzbJob};
pub use live_uploads::LiveUploadReport;
pub use public_catalog::{
    MediaAttrs, PublicItem, PublicQuery, hdr_label, hdr_label_with_quality, media_attrs,
    media_attrs_with_quality, resolution_label,
};
pub use public_lists::{
    GRAB_RETENTION_DAYS, ListEntry, ListKind, ListQuery, POPULAR_DAYS, day_of as public_day,
};
pub use replica::{
    MAX_REPLICA_ACCOUNTS, ReplicaAccount, ReplicaAccountInput, ReplicaAccountTestInput,
};
pub use replica_tasks::{
    CheckNow, NzbReplicaSummary, ReplicaLease, ReplicaPlan, ReplicaShard, enqueue_replica,
};
pub use retention::{EVENTS_RETENTION_SECS, PruneStep, Pruned, RETENTION_SECS};
pub use rounds::MAX_ROUNDS;
pub use source_blocks::{ACCOUNT_BAN_SECS, ACCOUNT_REFUSED_SECS, BlockedAccount, is_account_ban};
pub(crate) use spools::FALLBACK;
pub use tmdb::{MediaKey, WorkerActivity};
pub use upload_speed::{AverageSpeed, SAMPLE_RETENTION_SECS, SPEED_WINDOW_SECS};
pub use uploaders::WorkerIdentity;

/// Setting that hides the community view from workers (absent = shown).
pub const KEY_COMMUNITY_HIDDEN: &str = "community_hidden";
/// Setting that sets the minimum worker version allowed to claim new jobs.
pub const KEY_MIN_WORKER_VERSION: &str = "min_worker_version";
/// Online collaborators returned.
pub const ONLINE_LIMIT: usize = 100;
/// Latest completed jobs returned.
pub const RECENT_LIMIT: usize = 8;
/// Longest job title kept (characters).
const MAX_TITLE_CHARS: usize = 200;
/// Upper bound for a worker-supplied `retry_after_secs` (an untrusted value):
/// a longer requested delay is clamped to one week.
pub const MAX_RETRY_AFTER_SECS: u64 = 7 * 24 * 60 * 60;
/// A link reported down (e.g. AllDebrid `LINK_DOWN`) by this many different
/// hoster accounts is given up as unavailable. The first report of each new
/// account (from a new worker) does not spend one of the job's attempts, so
/// the attempt budget does not end the link before they all checked it.
pub const UNAVAILABLE_CONFIRMATIONS: i64 = 10;
/// How long a link reported down waits before another account re-checks it:
/// none (the worker asks for hours; missing content should not wait while
/// other qualities of uploaded content are handed out). The reporting
/// account itself still skips it for [`UNAVAILABLE_SAME_ACCOUNT_SECS`].
pub const UNAVAILABLE_RECHECK_SECS: u64 = 0;
/// An account that reported a link down is not handed that link again for
/// this long (other accounts check it first). Past it the same account may
/// re-check, so a network with a single account never gets stuck; the
/// job's normal attempt budget still ends it.
pub const UNAVAILABLE_SAME_ACCOUNT_SECS: i64 = 48 * 60 * 60;
/// Error recorded on a link given up as unavailable.
pub const LINK_UNAVAILABLE_ERROR: &str = "link unavailable: reported down by 10 different accounts";
/// Start shared by [`LINK_UNAVAILABLE_ERROR`] and the errors stored when the
/// threshold was lower ("… by 3 different accounts").
pub const LINK_UNAVAILABLE_PREFIX: &str = "link unavailable: reported down by ";

/// The account a worker checks hoster links with: its anonymous fingerprint
/// when it sent a well-formed one, else one pseudo-account per worker.
fn account_key(source_account: Option<&str>, worker_id: &str) -> String {
    match source_account {
        Some(a) if (8..=64).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_hexdigit()) => {
            format!("ad:{}", a.to_ascii_lowercase())
        }
        _ => format!("worker:{worker_id}"),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("migration: {0}")]
    Migration(#[from] rusqlite_migration::Error),
    #[error("not found")]
    NotFound,
    #[error("unauthorized")]
    Unauthorized,
    #[error("lease invalid or expired")]
    LeaseInvalid,
    #[error("conflicting local publication replay")]
    Conflict,
    #[error("invalid input: {0}")]
    Invalid(String),
}

pub fn hash_token(t: &str) -> String {
    data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(t.as_bytes()))
}

fn new_id() -> String {
    reborn_core::ids::random_name_id()
}

#[derive(Debug, Clone, Copy)]
pub struct QueueSettings {
    pub lease_secs: i64,
    pub heartbeat_secs: u64,
    pub max_attempts: i64,
}

impl Default for QueueSettings {
    fn default() -> Self {
        Self {
            lease_secs: 300,
            heartbeat_secs: 60,
            max_attempts: 5,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ImportReport {
    pub added: usize,
    pub duplicates: usize,
    pub invalid: usize,
    /// Added lines whose content was already uploaded or being uploaded
    /// (they go after the new content).
    pub existing: usize,
    /// Why lines were rejected (first 100), by line number (1-based).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<Rejected>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Rejected {
    pub line: usize,
    pub problem: Problem,
}

const MAX_REJECTED: usize = 100;
const MAX_BULK: usize = 10_000;

/// Filter of the jobs list (also "every job matching" for bulk actions).
#[derive(Debug, Clone, Default)]
pub struct JobFilter {
    pub state: Option<String>,
    pub search: Option<String>,
    pub kind: Option<Kind>,
}

impl JobFilter {
    /// The `WHERE` clause and its parameters, with only the conditions that
    /// were asked for. `(?1 IS NULL OR state = ?1)`-style clauses cannot use
    /// an index: every refresh of the admin's job list read all of `jobs`
    /// (600k rows on a spinning disk, minutes) while holding the store.
    fn sql(&self) -> (String, Vec<rusqlite::types::Value>) {
        use rusqlite::types::Value;
        let (mut conds, mut args) = (vec![], vec![]);
        if let Some(s) = &self.state {
            conds.push("state = ?");
            args.push(Value::Text(s.clone()));
        }
        if let Some(q) = &self.search {
            conds.push("link LIKE '%' || ? || '%'");
            args.push(Value::Text(q.clone()));
        }
        if let Some(k) = self.kind {
            conds.push("kind = ?");
            args.push(Value::Text(k.as_str().into()));
        }
        let filter = if conds.is_empty() {
            "1".to_string()
        } else {
            conds.join(" AND ")
        };
        (filter, args)
    }
}

pub enum JobSelection {
    Ids(Vec<String>),
    Filter(JobFilter),
}

#[derive(Debug, Clone, Copy)]
pub enum BulkAction {
    Delete,
    Cancel,
    Retry,
    Priority(i64),
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct BulkReport {
    pub done: usize,
    pub skipped: usize,
}

/// Whether a job's content is repeated: already in the catalog (from another
/// job or an import) or being/already uploaded by another job. Same content =
/// same kind and TMDB id, and for series the same season and episode (quality
/// and audio do not matter). Repeated jobs are uploaded too, after the new ones.
const REPEATED: &str = "(jobs.kind IS NOT NULL AND (
    EXISTS (SELECT 1 FROM catalog_files c WHERE c.nzb_id IS NOT jobs.nzb_id
        AND c.kind = jobs.kind AND c.tmdb_id = jobs.tmdb_id AND c.season IS jobs.season AND c.episode IS jobs.episode)
    OR EXISTS (SELECT 1 FROM jobs o WHERE o.id != jobs.id AND o.state IN ('assigned','running','completed','reused')
        AND o.kind = jobs.kind AND o.tmdb_id = jobs.tmdb_id AND o.season IS jobs.season AND o.episode IS jobs.episode)))";

#[derive(Debug, Clone, Serialize)]
pub struct JobRow {
    pub id: String,
    pub link: String,
    pub normalized_link: String,
    pub source_id: Option<String>,
    pub priority: i64,
    pub state: String,
    pub attempts: i64,
    pub max_attempts: i64,
    pub last_error: Option<String>,
    pub worker_id: Option<String>,
    pub nzb_id: Option<String>,
    pub bytes_total: i64,
    pub bytes_confirmed: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
    pub kind: Option<Kind>,
    pub tmdb_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub quality: Option<String>,
    pub audio: Option<String>,
    /// Content already uploaded or being uploaded by another job: this job
    /// waits until the new content is done.
    pub repeated: bool,
    /// Unix seconds before which a delayed retry is not handed out
    /// (0 = no delay; e.g. a hoster link the worker confirmed down).
    pub not_before: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkerRow {
    pub id: String,
    pub name: String,
    /// Nick shown to other collaborators (chosen by the worker).
    pub nick: Option<String>,
    pub platform: String,
    pub app_version: String,
    pub status: String,
    pub status_detail: Option<String>,
    pub revoked: bool,
    pub last_seen: i64,
    pub created_at: i64,
    pub bytes_downloaded: i64,
    pub bytes_uploaded: i64,
    pub jobs_completed: i64,
    pub jobs_failed: i64,
    /// Average upload speed over the last [`SPEED_WINDOW_SECS`], across jobs.
    pub upload_bps_avg: i64,
    /// Highest upload speed measured (over one heartbeat).
    pub peak_upload_bps: i64,
    pub peak_upload_bps_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogRow {
    pub id: i64,
    pub job_id: Option<String>,
    pub nzb_id: String,
    pub original_name: String,
    pub publish_name: String,
    pub size: i64,
    pub sha256: Option<String>,
    pub provenance: String,
    pub confidence: String,
    pub worker_id: Option<String>,
    pub published_at: i64,
    pub kind: Option<Kind>,
    pub tmdb_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub quality: Option<String>,
    pub audio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normalized_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_info: Option<reborn_protocol::FileMediaInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_source: Option<String>,
    pub match_status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Persistent audit event for a catalog entry (linked to `catalog_files.id` and `nzb_id`).
#[derive(Debug, Clone, Serialize)]
pub struct CatalogEventRow {
    pub id: i64,
    pub catalog_file_id: Option<i64>,
    pub nzb_id: Option<String>,
    pub event_type: String,
    pub original_name: Option<String>,
    pub normalized_name: Option<String>,
    pub match_source: Option<String>,
    pub detail: Option<String>,
    pub created_at: i64,
}

/// Internal row loaded for automatic identification and Palantir normalization.
#[derive(Debug, Clone)]
pub struct CatalogPendingItem {
    pub id: i64,
    pub nzb_id: String,
    pub original_name: String,
    pub original_path: Vec<String>,
    pub size: u64,
    pub kind: Option<Kind>,
    pub tmdb_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub quality: Option<String>,
    pub audio: Option<String>,
    pub media_info: Option<reborn_protocol::FileMediaInfo>,
    pub match_source: Option<String>,
    pub normalized_name: Option<String>,
    /// TVDB id sent by the uploader (or found earlier in a tag).
    pub tvdb_id: Option<i64>,
}

/// Cached TMDB metadata used to compute Palantir `normalized_name` and check duration.
#[derive(Debug, Clone)]
pub struct CachedTmdbMeta {
    pub title: String,
    pub year: Option<i32>,
    pub runtime_mins: Option<i64>,
    pub episode_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Stats {
    pub workers_registered: i64,
    pub workers_connected: i64,
    pub workers_available: i64,
    pub workers_resting: i64,
    pub jobs_pending: i64,
    pub jobs_active: i64,
    pub jobs_completed: i64,
    pub jobs_failed: i64,
    pub jobs_reused: i64,
    pub files_processed: i64,
    pub bytes_downloaded: i64,
    pub bytes_uploaded: i64,
    pub nzbs_generated: i64,
    pub nzbs_imported: i64,
    pub matches_pending_verification: i64,
    /// Estimate: size of content found already published (not measured traffic).
    pub estimated_bytes_saved: i64,
    /// No new jobs are handed out while set; running ones may finish.
    pub queue_paused: bool,
}

/// Community figures (see [`reborn_protocol::CommunityOverview`]) with each
/// collaborator's grouping key, so one computation can be cached and then
/// shown to every requester with its own entries marked as "you".
#[derive(Debug, Clone, Default)]
pub struct CommunitySnapshot {
    pub enabled: bool,
    pub generated_at: i64,
    pub upload_bytes_per_sec: u64,
    pub total_bytes_uploaded: u64,
    pub total_jobs_completed: u64,
    pub catalog: reborn_protocol::CatalogProgress,
    /// Manual uploads in the catalog (`catalog` counts jobs of the queue only).
    pub manual_contents: u64,
    /// Who uploaded fastest, first one first (filled in only for the Telegram
    /// summary, which knows over how long: see `stats_report::report`).
    pub fastest: Vec<AverageSpeed>,
    /// (key, collaborator), already sorted.
    online: Vec<(String, reborn_protocol::OnlineCollaborator)>,
    /// (key, entry) for every collaborator with uploads, already sorted.
    ranking: Vec<(String, reborn_protocol::RankingEntry)>,
    recent: Vec<reborn_protocol::RecentUpload>,
    /// worker id → (online key, ranking key).
    keys: std::collections::HashMap<String, (String, String)>,
}

/// Ranking key of every worker without a nick (grouped in one entry).
const ANONYMOUS: &str = "anon";

/// Order of availability states, most available first.
fn availability_rank(status: &str) -> u8 {
    match status {
        "transferring" => 0,
        "available" => 1,
        "resting" => 2,
        "outside_schedule" => 3,
        "quota_reached" => 4,
        "paused" => 5,
        _ => 6,
    }
}

impl CommunitySnapshot {
    /// Every collaborator with uploads, best first, with its grouping key
    /// (`n:<nick>` or the shared anonymous key).
    pub fn ranking_with_keys(&self) -> &[(String, reborn_protocol::RankingEntry)] {
        &self.ranking
    }

    /// Collaborators with an upload in progress.
    pub fn uploading_now(&self) -> usize {
        self.online
            .iter()
            .filter(|(_, c)| !c.uploads.is_empty())
            .count()
    }

    /// What `worker_id` sees: the whole ranking and the first ones online,
    /// with its own entries marked, and its own online entry appended when it
    /// is not among the first ones.
    pub fn view(&self, worker_id: &str) -> reborn_protocol::CommunityOverview {
        let (online_key, rank_key) = self
            .keys
            .get(worker_id)
            .cloned()
            .unwrap_or_else(|| (format!("w:{worker_id}"), ANONYMOUS.to_string()));
        fn pick<T: Clone>(
            all: &[(String, T)],
            limit: usize,
            me: &str,
            mark: impl Fn(&mut T),
        ) -> Vec<T> {
            let mut out: Vec<T> = Vec::with_capacity(limit.min(all.len()) + 1);
            for (i, (k, v)) in all.iter().enumerate() {
                if i < limit || k == me {
                    let mut v = v.clone();
                    if k == me {
                        mark(&mut v);
                    }
                    out.push(v);
                    if i >= limit {
                        break;
                    }
                }
            }
            out
        }
        reborn_protocol::CommunityOverview {
            enabled: self.enabled,
            generated_at: self.generated_at,
            upload_bytes_per_sec: self.upload_bytes_per_sec,
            total_bytes_uploaded: self.total_bytes_uploaded,
            total_jobs_completed: self.total_jobs_completed,
            catalog: self.catalog.clone(),
            online_count: self.online.len() as u64,
            online: pick(&self.online, ONLINE_LIMIT, &online_key, |c| c.you = true),
            // Complete: whoever just arrived sees its place and who is next.
            ranking: pick(&self.ranking, usize::MAX, &rank_key, |r| r.you = true),
            recent: self.recent.clone(),
        }
    }
}

pub struct ClaimedAssignment {
    pub assignment: reborn_protocol::Assignment,
}

/// Outcome of a worker attempting to claim a job.
pub enum ClaimOutcome {
    Assigned(ClaimedAssignment),
    Empty,
    /// Worker is below the coordinator's configured `min_worker_version`.
    Outdated {
        min_version: String,
    },
}

#[derive(Clone)]
pub struct Store {
    /// The only connection that writes (claims, heartbeats, publications…).
    conn: Arc<Mutex<Connection>>,
    /// Read-only connections next to the writer: in WAL mode they read while
    /// it writes, so public searches and panel listings no longer queue
    /// behind claims and heartbeats (nor a slow search behind the queue).
    readers: Arc<Readers>,
    /// Manual uploads running now (see `live_uploads`).
    live: Arc<Mutex<live_uploads::LiveUploads>>,
    pub settings: QueueSettings,
}

/// Default number of read-only connections of a file-backed store.
pub const DEFAULT_READERS: usize = 4;

#[derive(Default)]
struct Readers {
    conns: Vec<Mutex<Connection>>,
    next: std::sync::atomic::AtomicUsize,
}

/// Per-connection settings: a bounded WAL (when SQLite's own automatic
/// checkpoint lets it start over, the file is truncated back to this size
/// instead of staying at its peak) and memory-mapped reads.
///
/// Per-connection settings. Only the writer gets a large page cache: each
/// reader's would be memory taken from the operating system's file cache,
/// which all connections share (with 64 MB per connection, 0.1.51 grew past
/// 1.6 GB on a 3.8 GB server and the disk got busier). Sorts and temporary
/// tables spill to a file instead of growing in memory.
fn tune(conn: &Connection, writer: bool) -> Result<(), rusqlite::Error> {
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    // (schema, cache MB for the writer, for a reader, mmap MB): the catalog
    // is the one searched the most, the history is mostly appended to.
    for (schema, writer_mb, reader_mb, mmap_mb) in
        [("main", 32, 8, 128), ("cat", 32, 8, 256), ("hist", 4, 1, 0)]
    {
        let cache_mb = if writer { writer_mb } else { reader_mb };
        conn.execute_batch(&format!(
            "PRAGMA {schema}.journal_size_limit = {};
             PRAGMA {schema}.cache_size = -{};
             PRAGMA {schema}.mmap_size = {};",
            64 * 1024 * 1024,
            cache_mb * 1024,
            mmap_mb * 1024 * 1024
        ))?;
    }
    Ok(())
}

fn job_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
    Ok(JobRow {
        id: r.get(0)?,
        link: r.get(1)?,
        normalized_link: r.get(2)?,
        source_id: r.get(3)?,
        priority: r.get(4)?,
        state: r.get(5)?,
        attempts: r.get(6)?,
        max_attempts: r.get(7)?,
        last_error: r.get(8)?,
        worker_id: r.get(9)?,
        nzb_id: r.get(10)?,
        bytes_total: r.get(11)?,
        bytes_confirmed: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
        completed_at: r.get(15)?,
        kind: kind_at(r, 16)?,
        tmdb_id: r.get(17)?,
        season: r.get(18)?,
        episode: r.get(19)?,
        quality: r.get(20)?,
        audio: r.get(21)?,
        repeated: r.get(22)?,
        not_before: r.get(23)?,
    })
}

/// Columns of [`JobRow`], read `FROM jobs` (the table must not be aliased).
static JOB_COLS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "id, link, normalized_link, source_id, priority, state, attempts, max_attempts, last_error,
        worker_id, nzb_id, bytes_total, bytes_confirmed, created_at, updated_at, completed_at,
        kind, tmdb_id, season, episode, quality, audio, {REPEATED}, not_before"
    )
});

fn invalid_meta(p: Problem) -> StoreError {
    StoreError::Invalid(format!("invalid {}", p.as_str()))
}

/// A title fit to show to other collaborators: no control or bidirectional
/// override characters, trimmed, bounded. `None` if nothing is left.
fn clean_title(s: &str) -> Option<String> {
    let t: String = s
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(MAX_TITLE_CHARS)
        .collect();
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn saturating_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Columns read by [`catalog_row`], in order.
/// Bounded copy of worker-sent text.
fn clip_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}
/// Worker-sent media details, bounded before they are stored.
fn sanitize_media_info(m: &reborn_protocol::FileMediaInfo) -> reborn_protocol::FileMediaInfo {
    reborn_protocol::FileMediaInfo {
        width: m.width.clamp(0, 65535),
        height: m.height.clamp(0, 65535),
        video_codec: clip_str(&m.video_codec, 64),
        hdr_format: clip_str(&m.hdr_format, 64),
        audio: m
            .audio
            .iter()
            .take(32)
            .map(|a| reborn_protocol::AudioStreamInfo {
                codec: clip_str(&a.codec, 64),
                channels: a.channels.clamp(0, 64),
                language: clip_str(&a.language, 32),
            })
            .collect(),
        subtitles: m
            .subtitles
            .iter()
            .take(64)
            .map(|s| reborn_protocol::SubtitleStreamInfo {
                language: clip_str(&s.language, 32),
                forced: s.forced,
            })
            .collect(),
        duration_secs: m.duration_secs.filter(|&d| d <= 864_000),
        container_title: clip_str(&m.container_title, 512),
        container_ext: clip_str(&m.container_ext, 16),
    }
}

pub(crate) const CATALOG_COLUMNS: &str = "id, (SELECT o.job_id FROM job_nzbs o JOIN jobs j ON j.id = o.job_id WHERE o.nzb_id = cf.nzb_id) AS job_id, nzb_id, original_name, publish_name, size, sha256, provenance, confidence, worker_id, published_at,
                kind, tmdb_id, season, episode, quality, audio,
                normalized_name, media_info_json, duration_secs, match_source, match_status, warnings_json";

/// One `catalog_files` row selected with [`CATALOG_COLUMNS`].
pub(crate) fn catalog_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CatalogRow> {
    let media_info_json: Option<String> = r.get(18)?;
    let warnings_json: Option<String> = r.get(22)?;
    Ok(CatalogRow {
        id: r.get(0)?,
        job_id: r.get(1)?,
        nzb_id: r.get(2)?,
        original_name: r.get(3)?,
        publish_name: r.get(4)?,
        size: r.get(5)?,
        sha256: r.get(6)?,
        provenance: r.get(7)?,
        confidence: r.get(8)?,
        worker_id: r.get(9)?,
        published_at: r.get(10)?,
        kind: kind_at(r, 11)?,
        tmdb_id: r.get(12)?,
        season: r.get(13)?,
        episode: r.get(14)?,
        quality: r.get(15)?,
        audio: r.get(16)?,
        normalized_name: r.get(17)?,
        media_info: media_info_json.as_deref().and_then(media_json::parse),
        duration_secs: r.get(19)?,
        match_source: r.get(20)?,
        match_status: r
            .get::<_, Option<String>>(21)?
            .unwrap_or_else(|| "confirmed".into()),
        warnings: warnings_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .unwrap_or_default(),
    })
}

fn kind_at(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<Kind>> {
    Ok(r.get::<_, Option<String>>(i)?
        .as_deref()
        .and_then(Kind::parse))
}

impl Store {
    /// Opens the store whose single-file database is (or was) at `path`:
    /// `queue.db`, `catalog.db` and `history.db` in the same directory (see
    /// [`split`]). An existing `coordinator.db` there is split into them on
    /// the first open and left as it was.
    pub fn open(path: &Path, settings: QueueSettings) -> Result<Self, StoreError> {
        Self::open_with_readers(path, settings, DEFAULT_READERS)
    }

    /// Opens a file-backed store with `readers` read-only connections (0
    /// reads through the writer, like an in-memory store).
    pub fn open_with_readers(
        path: &Path,
        settings: QueueSettings,
        readers: usize,
    ) -> Result<Self, StoreError> {
        let layout = split::Layout::beside(path);
        if let split::Start::Split = split::start(&layout)? {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            tracing::info!(legacy = %layout.legacy.display(), "splitting the database into queue, catalog and history");
            let report = split::split_legacy(&layout, now)?;
            tracing::info!(millis = report.millis as u64, tables = ?report.tables, "database split");
        }
        let mut store = Self::init(split::open_attached(&layout)?, settings)?;
        let mut conns = Vec::with_capacity(readers);
        for _ in 0..readers {
            let c = split::open_attached(&layout)?;
            tune(&c, false)?;
            // Belt and braces: a statement on a reader can never write.
            c.pragma_update(None, "query_only", "ON")?;
            conns.push(Mutex::new(c));
        }
        store.readers = Arc::new(Readers {
            conns,
            next: Default::default(),
        });
        Ok(store)
    }

    pub fn open_in_memory(settings: QueueSettings) -> Result<Self, StoreError> {
        Self::init(split::open_in_memory()?, settings)
    }

    fn init(conn: Connection, settings: QueueSettings) -> Result<Self, StoreError> {
        for schema in ["main", "cat", "hist"] {
            conn.query_row(&format!("PRAGMA {schema}.journal_mode = WAL"), [], |_| {
                Ok(())
            })?;
            conn.execute_batch(&format!("PRAGMA {schema}.synchronous = NORMAL"))?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        tune(&conn, true)?;
        split::ensure_schema(&conn)?;
        // No ANALYZE here: on a cold spinning disk it read sample pages of
        // every index for minutes before the coordinator could listen (the
        // 0.1.50 start, rolled back). Planner statistics are a separate,
        // planned step.
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            readers: Arc::default(),
            live: Arc::default(),
            settings,
        })
    }

    /// A connection for statements that only read. A free reader if there
    /// is one, else waits for one; stores without readers (in memory) read
    /// through the writer.
    pub(crate) fn read(&self) -> std::sync::MutexGuard<'_, Connection> {
        use std::sync::TryLockError;
        let conns = &self.readers.conns;
        if conns.is_empty() {
            return self.conn.lock().unwrap();
        }
        let start = self
            .readers
            .next
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % conns.len();
        for i in 0..conns.len() {
            match conns[(start + i) % conns.len()].try_lock() {
                Ok(g) => return g,
                Err(TryLockError::Poisoned(p)) => return p.into_inner(),
                Err(TryLockError::WouldBlock) => {}
            }
        }
        conns[start].lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Runs `f` on the blocking pool (rusqlite is synchronous).
    pub async fn run<R: Send + 'static>(
        &self,
        f: impl FnOnce(&Store) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, StoreError> {
        let s = self.clone();
        tokio::task::spawn_blocking(move || f(&s))
            .await
            .expect("store task panicked")
    }

    /// Records an event not tied to a transaction.
    pub fn log_event(&self, job: Option<&str>, kind: &str, detail: Option<&str>, now: i64) {
        let c = self.conn.lock().unwrap();
        Self::event(&c, now, job, None, kind, detail);
    }

    fn event(
        conn: &Connection,
        now: i64,
        job: Option<&str>,
        worker: Option<&str>,
        kind: &str,
        detail: Option<&str>,
    ) {
        let _ = conn.execute(
            "INSERT INTO events (at, job_id, worker_id, kind, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![now, job, worker, kind, detail],
        );
    }

    // ───────────── settings ─────────────

    pub fn queue_paused(&self) -> Result<bool, StoreError> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row(
            "SELECT value FROM settings WHERE key = 'queue_paused'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .is_some_and(|v| v == "1"))
    }

    pub fn set_queue_paused(&self, paused: bool) -> Result<(), StoreError> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO settings (key, value) VALUES ('queue_paused', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [if paused { "1" } else { "0" }],
        )?;
        Ok(())
    }

    /// Free-form setting (`None` if unset).
    pub fn setting(&self, key: &str) -> Result<Option<String>, StoreError> {
        let c = self.conn.lock().unwrap();
        Ok(
            c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?,
        )
    }

    /// Sets (`Some`) or removes (`None`) a setting.
    pub fn set_setting(&self, key: &str, value: Option<&str>) -> Result<(), StoreError> {
        let c = self.conn.lock().unwrap();
        match value {
            Some(v) => c.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, v],
            )?,
            None => c.execute("DELETE FROM settings WHERE key = ?1", [key])?,
        };
        Ok(())
    }

    /// Aggregate figures for workers (no identities). `day_start` is the
    /// unix time of the current day's 00:00 UTC.
    pub fn network_overview(
        &self,
        now: i64,
        offline_after: i64,
        day_start: i64,
    ) -> Result<reborn_protocol::NetworkOverview, StoreError> {
        let c = self.read();
        let q = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> Result<u64, StoreError> {
            Ok(c.query_row(sql, p, |r| r.get::<_, Option<i64>>(0))?
                .unwrap_or(0)
                .max(0) as u64)
        };
        let latest = match c
            .query_row(
                "SELECT value FROM settings WHERE key = 'latest_worker_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            Some(v) => Some(v),
            None => {
                let mut st = c.prepare("SELECT app_version FROM workers WHERE revoked = 0")?;
                let versions = st
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                versions
                    .into_iter()
                    .filter_map(|v| reborn_protocol::parse_version(&v).map(|p| (p, v)))
                    .max_by_key(|(p, _)| *p)
                    .map(|(_, v)| v)
            }
        };
        let min_worker_version = c
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [KEY_MIN_WORKER_VERSION],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(reborn_protocol::NetworkOverview {
            jobs_pending: q(
                "SELECT COUNT(*) FROM jobs WHERE state IN ('pending','retrying')",
                &[],
            )?,
            jobs_active: q(
                "SELECT COUNT(*) FROM jobs WHERE state IN ('assigned','running')",
                &[],
            )?,
            workers_active: q(
                "SELECT COUNT(*) FROM workers WHERE revoked = 0 AND last_seen > ?1",
                &[&(now - offline_after)],
            )?,
            files_published_today: q(
                "SELECT COUNT(*) FROM catalog_files WHERE provenance = 'local_generated' AND published_at >= ?1",
                &[&day_start],
            )?,
            bytes_published_today: q(
                "SELECT SUM(size) FROM catalog_files WHERE provenance = 'local_generated' AND published_at >= ?1",
                &[&day_start],
            )?,
            latest_worker_version: latest,
            min_worker_version,
        })
    }

    /// Everything the community view shows (see [`CommunitySnapshot`]).
    /// A handful of indexed queries; the API caches the result for a few
    /// seconds, so its cost does not grow with the number of viewers.
    pub fn community(&self, now: i64, offline_after: i64) -> Result<CommunitySnapshot, StoreError> {
        self.community_snapshot(now, offline_after, true)
    }

    /// Like [`Store::community`], but computed even when the community view
    /// is hidden from workers (for the admin's own Telegram summary).
    pub fn community_report(
        &self,
        now: i64,
        offline_after: i64,
    ) -> Result<CommunitySnapshot, StoreError> {
        self.community_snapshot(now, offline_after, false)
    }

    fn community_snapshot(
        &self,
        now: i64,
        offline_after: i64,
        respect_hidden: bool,
    ) -> Result<CommunitySnapshot, StoreError> {
        use reborn_protocol::{ActiveUpload, OnlineCollaborator, RankingEntry, RecentUpload};
        use std::collections::HashMap;
        let c = self.read();
        let hidden = respect_hidden
            && c.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [KEY_COMMUNITY_HIDDEN],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some_and(|v| v == "1");
        if hidden {
            return Ok(CommunitySnapshot {
                generated_at: now,
                ..Default::default()
            });
        }
        let to_u64 = |v: i64| v.max(0) as u64;
        // Speed of each worker over the last minutes, across jobs (see
        // `upload_speed`): a worker between two jobs at this very moment does
        // not drop to 0.
        let rates = self.upload_rates_in(&c, now)?;

        // Workers: grouping keys, totals, ranking and who is online.
        struct W {
            id: String,
            nick: Option<String>,
            nick_key: Option<String>,
            status: String,
            online: bool,
            last_upload_bps: u64,
            last_upload_bps_at: Option<i64>,
        }
        let mut workers = vec![];
        let mut ranking: HashMap<String, (Option<String>, i64, u64, u64)> = HashMap::new();
        let (mut total_bytes, mut total_jobs) = (0u64, 0u64);
        {
            let mut st = c.prepare(
                "SELECT id, nick, nick_key, status, last_seen, revoked, bytes_uploaded, jobs_completed,
                        last_upload_bps, last_upload_bps_at
                 FROM workers",
            )?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                let w = W {
                    id: r.get(0)?,
                    nick: r.get(1)?,
                    nick_key: r.get(2)?,
                    status: r.get(3)?,
                    online: r.get::<_, i64>(5)? == 0 && r.get::<_, i64>(4)? > now - offline_after,
                    last_upload_bps: to_u64(r.get(8)?),
                    last_upload_bps_at: r.get(9)?,
                };
                let last_seen: i64 = r.get(4)?;
                let (bytes, jobs) = (to_u64(r.get(6)?), to_u64(r.get(7)?));
                total_bytes = total_bytes.saturating_add(bytes);
                total_jobs = total_jobs.saturating_add(jobs);
                let key = w
                    .nick_key
                    .as_ref()
                    .map_or_else(|| ANONYMOUS.to_string(), |k| format!("n:{k}"));
                let e = ranking.entry(key).or_insert((None, i64::MIN, 0, 0));
                // shown as the nick of the group's most recently seen computer
                if w.nick.is_some() && last_seen > e.1 {
                    e.0 = w.nick.clone();
                    e.1 = last_seen;
                }
                e.2 = e.2.saturating_add(bytes);
                e.3 = e.3.saturating_add(jobs);
                workers.push(w);
            }
        }
        let mut ranking: Vec<(String, RankingEntry)> = ranking
            .into_iter()
            .filter(|(_, (_, _, bytes, jobs))| *bytes > 0 || *jobs > 0)
            .map(|(k, (nick, _, bytes, jobs))| {
                let nick = if k == ANONYMOUS { None } else { nick };
                (
                    k,
                    RankingEntry {
                        position: 0,
                        nick,
                        you: false,
                        bytes_uploaded: bytes,
                        jobs_completed: jobs,
                    },
                )
            })
            .collect();
        ranking.sort_by(|(ka, a), (kb, b)| {
            b.bytes_uploaded
                .cmp(&a.bytes_uploaded)
                .then(b.jobs_completed.cmp(&a.jobs_completed))
                .then(ka.cmp(kb))
        });
        for (i, (_, e)) in ranking.iter_mut().enumerate() {
            e.position = i as u64 + 1;
        }

        // Uploads in progress, with the speed measured between heartbeats
        // (a figure older than three heartbeats no longer counts); replaced
        // below by each worker's average across jobs when it has one.
        let fresh_after = now - 3 * self.settings.heartbeat_secs as i64;
        #[derive(Default)]
        struct WorkerUploads {
            bps: u64,
            fresh_claim: bool,
            active: Vec<(i64, ActiveUpload)>,
        }
        let mut uploads: HashMap<String, WorkerUploads> = HashMap::new();
        let mut network_bps = 0u64;
        {
            let mut st = c.prepare(
                "SELECT a.worker_id, a.upload_bps, a.last_heartbeat, j.title, j.bytes_total, j.bytes_confirmed,
                    a.assigned_at
                 FROM assignments a JOIN jobs j ON j.id = a.job_id
                 WHERE a.state = 'active' AND a.expires_at > ?1",
            )?;
            let mut rows = st.query([now])?;
            while let Some(r) = rows.next()? {
                let worker: String = r.get(0)?;
                let last_hb: Option<i64> = r.get(2)?;
                let assigned_at: i64 = r.get(6)?;
                let fresh = last_hb.is_some_and(|t| t >= fresh_after);
                let bps = if fresh { to_u64(r.get(1)?) } else { 0 };
                let e = uploads.entry(worker).or_default();
                e.bps = e.bps.saturating_add(bps);
                if last_hb.is_none() && assigned_at >= fresh_after {
                    e.fresh_claim = true;
                }
                e.active.push((
                    assigned_at,
                    ActiveUpload {
                        title: r.get(3)?,
                        bytes_total: to_u64(r.get(4)?),
                        bytes_confirmed: to_u64(r.get(5)?),
                    },
                ));
            }
        }

        // Manual uploads («Subir») show like the jobs of the queue.
        for (worker, live) in self.live_uploads(now) {
            let e = uploads.entry(worker).or_default();
            for (_, u) in live {
                e.bps = e.bps.saturating_add(u.bps);
                e.active.push((
                    u.started_at,
                    ActiveUpload {
                        title: u.title,
                        bytes_total: u.bytes_total,
                        bytes_confirmed: u.bytes_confirmed,
                    },
                ));
            }
        }

        // Online collaborators, grouped by nick (anonymous computers apart).
        let mut keys = HashMap::with_capacity(workers.len());
        let mut online: HashMap<String, (OnlineCollaborator, Vec<(i64, ActiveUpload)>)> =
            HashMap::new();
        for w in workers {
            let (online_key, rank_key) = match &w.nick_key {
                Some(k) => (format!("n:{k}"), format!("n:{k}")),
                None => (format!("w:{}", w.id), ANONYMOUS.to_string()),
            };
            keys.insert(w.id.clone(), (online_key.clone(), rank_key));
            if !w.online {
                continue;
            }
            let WorkerUploads {
                mut bps,
                fresh_claim,
                active: ups,
            } = uploads.remove(&w.id).unwrap_or_default();
            // Carry over speed from a recently completed upload while a freshly
            // claimed job is waiting for its first heartbeat (small files often
            // finish before the first heartbeat fires).
            if bps == 0
                && fresh_claim
                && w.last_upload_bps > 0
                && w.last_upload_bps_at.is_some_and(|t| t >= fresh_after)
            {
                bps = w.last_upload_bps;
            }
            // The average across jobs when the worker has one; the figure of
            // its last heartbeats otherwise (reports from before the average
            // existed).
            if let Some(avg) = rates.get(&w.id) {
                bps = to_u64(*avg);
            }
            network_bps = network_bps.saturating_add(bps);
            let (e, all_ups) = online.entry(online_key).or_insert_with(|| {
                (
                    OnlineCollaborator {
                        nick: w.nick.clone(),
                        you: false,
                        status: String::new(),
                        upload_bytes_per_sec: 0,
                        uploads: vec![],
                    },
                    vec![],
                )
            });
            e.upload_bytes_per_sec = e.upload_bytes_per_sec.saturating_add(bps);
            all_ups.extend(ups);
            // the most available state among the collaborator's computers
            // ("transferring" without an upload in progress = available)
            let status = if w.status == "transferring" {
                "available".to_string()
            } else {
                w.status
            };
            if e.status.is_empty() || availability_rank(&status) < availability_rank(&e.status) {
                e.status = status;
            }
        }
        let mut online: Vec<(String, OnlineCollaborator)> = online
            .into_iter()
            .map(|(k, (mut v, mut ups))| {
                ups.sort_by_key(|(at, _)| *at);
                v.uploads = ups.into_iter().map(|(_, u)| u).collect();
                if !v.uploads.is_empty() {
                    v.status = "transferring".into();
                }
                (k, v)
            })
            .collect();
        // uploading first (fastest first), then the most available, then by
        // nick, ignoring case (the key is "n:" + lowercase nick; anonymous
        // computers last)
        online.sort_by(|(ka, a), (kb, b)| {
            availability_rank(&a.status)
                .cmp(&availability_rank(&b.status))
                .then(b.upload_bytes_per_sec.cmp(&a.upload_bytes_per_sec))
                .then(a.nick.is_none().cmp(&b.nick.is_none()))
                .then(ka.cmp(kb))
        });

        // One indexed count per state: ~10× faster than one pass over every
        // job evaluating the state of each (35 ms vs 360 ms, 300 000 jobs).
        let mut catalog = reborn_protocol::CatalogProgress::default();
        {
            let mut st = c.prepare_cached("SELECT COUNT(*) FROM jobs WHERE state = ?1")?;
            for (state, done, active) in [
                ("completed", true, false),
                ("reused", true, false),
                ("assigned", false, true),
                ("running", false, true),
                ("pending", false, false),
                ("retrying", false, false),
                ("resolving", false, false),
                ("searching", false, false),
                ("awaiting_verification", false, false),
                ("paused", false, false),
            ] {
                let n = to_u64(st.query_row([state], |r| r.get(0))?);
                let slot = if done {
                    &mut catalog.done
                } else if active {
                    &mut catalog.active
                } else {
                    &mut catalog.pending
                };
                *slot += n;
            }
        }
        let manual_contents =
            to_u64(c.query_row("SELECT COUNT(*) FROM local_publications", [], |r| r.get(0))?);
        let recent = {
            let mut st = c.prepare(
                // jobs completed before titles existed (D31): their largest file
                "SELECT COALESCE(j.title, (SELECT c.original_name FROM catalog_files c
                        WHERE c.nzb_id = j.nzb_id ORDER BY c.size DESC LIMIT 1)),
                    w.nick, j.completed_at
                 FROM jobs j LEFT JOIN workers w ON w.id = j.worker_id
                 WHERE j.state = 'completed' AND j.completed_at IS NOT NULL
                 ORDER BY j.completed_at DESC LIMIT ?1",
            )?;
            st.query_map([RECENT_LIMIT as i64], |r| {
                Ok(RecentUpload {
                    title: r
                        .get::<_, Option<String>>(0)?
                        .as_deref()
                        .and_then(clean_title),
                    nick: r.get(1)?,
                    completed_at: r.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        Ok(CommunitySnapshot {
            enabled: true,
            generated_at: now,
            upload_bytes_per_sec: network_bps,
            total_bytes_uploaded: total_bytes,
            total_jobs_completed: total_jobs,
            catalog,
            manual_contents,
            fastest: Vec::new(),
            online,
            ranking,
            recent,
            keys,
        })
    }

    // ───────────── links / jobs ─────────────

    /// Adds bare links without metadata (CSV `link,priority` accepted). Only for
    /// tests and tooling: the admin API requires [`Store::import_typed`].
    /// Lines starting with `#` and blank lines are ignored. Duplicates are
    /// detected by the normalized form.
    pub fn import_links(
        &self,
        text: &str,
        default_priority: i64,
        now: i64,
    ) -> Result<ImportReport, StoreError> {
        self.import_lines(text, now, |line| {
            if line.eq_ignore_ascii_case("link,priority") {
                return Err(None);
            }
            let (link, prio) = match line.rsplit_once(',') {
                Some((l, p)) if p.trim().parse::<i64>().is_ok() => {
                    (l.trim().trim_matches('"'), p.trim().parse().unwrap())
                }
                _ => (line.trim_matches('"'), default_priority),
            };
            Ok((link.to_string(), prio.clamp(-1000, 1000), None))
        })
    }

    /// Adds films or series episodes, every line complete (see
    /// [`crate::media`] for the formats). Incomplete lines are rejected and
    /// reported with the reason.
    pub fn import_typed(
        &self,
        text: &str,
        kind: Kind,
        now: i64,
    ) -> Result<ImportReport, StoreError> {
        self.import_lines(text, now, |line| {
            if media::is_header(line) {
                return Err(None);
            }
            let (link, prio, meta) = media::parse_line(line, kind).map_err(Some)?;
            Ok((link, prio, Some(meta)))
        })
    }

    /// `parse` returns `Err(None)` to skip a line, `Err(Some(p))` to reject it.
    fn import_lines(
        &self,
        text: &str,
        now: i64,
        parse: impl Fn(&str) -> Result<(String, i64, Option<MediaMeta>), Option<Problem>>,
    ) -> Result<ImportReport, StoreError> {
        if text.len() > 16 * 1024 * 1024 {
            return Err(StoreError::Invalid("import too large".into()));
        }
        let mut rep = ImportReport::default();
        let reject = |rep: &mut ImportReport, line: usize, problem: Problem| {
            rep.invalid += 1;
            if rep.rejected.len() < MAX_REJECTED {
                rep.rejected.push(Rejected { line, problem });
            }
        };
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (link, prio, meta) = match parse(line) {
                Ok(v) => v,
                Err(None) => continue,
                Err(Some(p)) => {
                    reject(&mut rep, n + 1, p);
                    continue;
                }
            };
            let Some(norm) = reborn_provider_alldebrid::normalize_link(&link) else {
                reject(&mut rep, n + 1, Problem::Link);
                continue;
            };
            let m = meta.as_ref();
            // Repeated content is added too (it goes after the new content);
            // the report only says how many.
            if let Some(m) = m {
                let uploaded: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM catalog_files
                        WHERE kind = ?1 AND tmdb_id = ?2 AND season IS ?3 AND episode IS ?4)
                     OR EXISTS (SELECT 1 FROM jobs WHERE state IN ('assigned','running','completed','reused')
                        AND kind = ?1 AND tmdb_id = ?2 AND season IS ?3 AND episode IS ?4)",
                    params![m.kind.as_str(), m.tmdb_id, m.season, m.episode],
                    |r| r.get(0),
                )?;
                if uploaded {
                    rep.existing += 1;
                }
            }
            let inserted = tx.execute(
                "INSERT INTO jobs (id, link, normalized_link, priority, state, max_attempts, created_at, updated_at,
                    kind, tmdb_id, season, episode, quality, audio)
                 VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(normalized_link) DO NOTHING",
                params![
                    new_id(),
                    link,
                    norm,
                    prio,
                    self.settings.max_attempts,
                    now,
                    m.map(|m| m.kind.as_str()),
                    m.map(|m| m.tmdb_id),
                    m.and_then(|m| m.season),
                    m.and_then(|m| m.episode),
                    m.map(|m| m.quality.as_str()),
                    m.map(|m| m.audio.as_str())
                ],
            )?;
            if inserted == 1 {
                rep.added += 1
            } else {
                rep.duplicates += 1
            }
        }
        tx.commit()?;
        Ok(rep)
    }

    pub fn job(&self, id: &str) -> Result<JobRow, StoreError> {
        let c = self.read();
        c.query_row(
            &format!("SELECT {} FROM jobs WHERE id = ?1", *JOB_COLS),
            [id],
            job_from_row,
        )
        .optional()?
        .ok_or(StoreError::NotFound)
    }

    pub fn list_jobs(
        &self,
        state: Option<&str>,
        search: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<JobRow>, StoreError> {
        self.list_jobs_in(state, search, None, limit, offset)
    }

    /// Like [`Store::list_jobs`], optionally only films or only series.
    pub fn list_jobs_in(
        &self,
        state: Option<&str>,
        search: Option<&str>,
        kind: Option<Kind>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<JobRow>, StoreError> {
        let f = JobFilter {
            state: state.map(Into::into),
            search: search.map(Into::into),
            kind,
        };
        Ok(self.jobs_page(&f, limit, offset)?.0)
    }

    /// One page of the jobs matching `f` (newest first) and how many match.
    pub fn jobs_page(
        &self,
        f: &JobFilter,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<JobRow>, i64), StoreError> {
        let (filter, args) = f.sql();
        let c = self.read();
        let total: i64 = c.query_row(
            &format!("SELECT COUNT(*) FROM jobs WHERE {filter}"),
            rusqlite::params_from_iter(args.iter()),
            |r| r.get(0),
        )?;
        let mut st = c.prepare(&format!(
            "SELECT {} FROM jobs WHERE {filter}
             ORDER BY created_at DESC, rowid DESC LIMIT ? OFFSET ?",
            *JOB_COLS
        ))?;
        let mut page = args;
        page.push(limit.clamp(1, 1000).into());
        page.push(offset.max(0).into());
        let rows = st
            .query_map(rusqlite::params_from_iter(page.iter()), job_from_row)?
            .collect::<Result<_, _>>()?;
        Ok((rows, total))
    }

    /// Sets what a job is (validated) and copies it to its catalog entries.
    pub fn set_job_meta(&self, id: &str, meta: MediaMeta, now: i64) -> Result<(), StoreError> {
        let m = meta.validate().map_err(invalid_meta)?;
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let n = tx.execute(
            "UPDATE jobs SET kind = ?2, tmdb_id = ?3, season = ?4, episode = ?5, quality = ?6, audio = ?7,
                updated_at = ?8 WHERE id = ?1",
            params![id, m.kind.as_str(), m.tmdb_id, m.season, m.episode, m.quality, m.audio, now],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        tx.execute(
            "UPDATE catalog_files SET kind = ?2, tmdb_id = ?3, season = ?4, episode = ?5, quality = ?6, audio = ?7,
                normalized_name = NULL, match_source = 'manual', match_status = 'confirmed'
             WHERE nzb_id IN (SELECT nzb_id FROM job_nzbs WHERE job_id = ?1)",
            params![id, m.kind.as_str(), m.tmdb_id, m.season, m.episode, m.quality, m.audio],
        )?;
        tx.execute(
            "INSERT INTO catalog_events (catalog_file_id, nzb_id, event_type, original_name, match_source, detail, created_at)
             SELECT id, nzb_id, 'manual_override', original_name, 'manual', ?2, ?3
             FROM catalog_files WHERE nzb_id IN (SELECT nzb_id FROM job_nzbs WHERE job_id = ?1)",
            params![
                id,
                format!("job_meta kind={} tmdb={}", m.kind.as_str(), m.tmdb_id),
                now
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Sets what one catalog entry is (validated), marks it as manual, clears
    /// its `normalized_name` so it is recomputed with the new TMDB entry, and
    /// records a `manual_override` audit event.
    pub fn set_catalog_meta(&self, id: i64, meta: MediaMeta) -> Result<(), StoreError> {
        let m = meta.validate().map_err(invalid_meta)?;
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT nzb_id, original_name FROM catalog_files WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((nzb_id, original_name)) = row else {
            return Err(StoreError::NotFound);
        };
        tx.execute(
            "UPDATE catalog_files SET kind = ?2, tmdb_id = ?3, season = ?4, episode = ?5,
                quality = ?6, audio = ?7, normalized_name = NULL, match_source = 'manual',
                match_status = 'confirmed'
             WHERE id = ?1",
            params![
                id,
                m.kind.as_str(),
                m.tmdb_id,
                m.season,
                m.episode,
                m.quality,
                m.audio
            ],
        )?;
        let detail = format!(
            "kind={} tmdb_id={} season={:?} episode={:?}",
            m.kind.as_str(),
            m.tmdb_id,
            m.season,
            m.episode
        );
        tx.execute(
            "INSERT INTO catalog_events (catalog_file_id, nzb_id, event_type, original_name, match_source, detail, created_at)
             VALUES (?1, ?2, 'manual_override', ?3, 'manual', ?4, ?5)",
            params![id, nzb_id, original_name, detail, crate::api::now()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A moderator approves the identity already stored (an upload whose
    /// identity has no TMDB id, e.g. TVDB only).
    pub fn approve_catalog_entry(&self, id: i64) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT nzb_id, original_name FROM catalog_files WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((nzb_id, original_name)) = row else {
            return Err(StoreError::NotFound);
        };
        let n = tx.execute(
            "UPDATE catalog_files SET match_source = 'manual', match_status = 'confirmed'
             WHERE id = ?1 AND (tmdb_id IS NOT NULL OR tvdb_id IS NOT NULL)
               AND (kind = 'movie' OR (kind = 'series' AND episode IS NOT NULL))",
            [id],
        )?;
        if n == 0 {
            return Err(StoreError::Invalid(
                "no complete identity to approve".into(),
            ));
        }
        tx.execute(
            "INSERT INTO catalog_events (catalog_file_id, nzb_id, event_type, original_name, match_source, detail, created_at)
             VALUES (?1, ?2, 'manual_override', ?3, 'manual', 'approved', ?4)",
            params![id, nzb_id, original_name, crate::api::now()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_priority(&self, id: &str, priority: i64, now: i64) -> Result<(), StoreError> {
        Self::priority_tx(&self.conn.lock().unwrap(), id, priority, now)
    }

    fn priority_tx(c: &Connection, id: &str, priority: i64, now: i64) -> Result<(), StoreError> {
        let n = c.execute(
            "UPDATE jobs SET priority = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, priority.clamp(-1000, 1000), now],
        )?;
        if n == 0 {
            Err(StoreError::NotFound)
        } else {
            Ok(())
        }
    }

    /// Cancels a job. An active assignment is ended: the worker learns it at
    /// its next heartbeat and its lease token stops being accepted.
    pub fn cancel_job(&self, id: &str, now: i64) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        Self::cancel_tx(&tx, id, now)?;
        tx.commit()?;
        Ok(())
    }

    fn cancel_tx(tx: &Connection, id: &str, now: i64) -> Result<(), StoreError> {
        let n = tx.execute(
            "UPDATE jobs SET state = 'cancelled', updated_at = ?2 WHERE id = ?1
                AND state NOT IN ('completed','reused','cancelled')",
            params![id, now],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        tx.execute(
            "UPDATE assignments SET state = 'cancelled', ended_at = ?2 WHERE job_id = ?1 AND state = 'active'",
            params![id, now],
        )?;
        Self::event(tx, now, Some(id), None, "cancelled", None);
        Ok(())
    }

    /// Removes a job that no worker is working on. Its published NZB and
    /// catalog entries stay (they are removed from the catalog); the link can
    /// be imported again afterwards.
    pub fn delete_job(&self, id: &str, now: i64) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        Self::delete_tx(&tx, id, now)?;
        tx.commit()?;
        Ok(())
    }

    fn delete_tx(tx: &Connection, id: &str, now: i64) -> Result<(), StoreError> {
        let busy: bool = tx
            .query_row(
                "SELECT state IN ('assigned','running')
                    OR EXISTS (SELECT 1 FROM assignments WHERE job_id = ?1 AND state = 'active')
                 FROM jobs WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        if busy {
            return Err(StoreError::Invalid(
                "the job is in progress: cancel it first".into(),
            ));
        }
        tx.execute("DELETE FROM assignments WHERE job_id = ?1", [id])?;
        // Its NZBs stay in the catalog; `job_nzbs` keeps the record of
        // which job produced them (readers join `jobs`, so it reads as no job).
        // history.db: no cascade across files
        tx.execute(
            "DELETE FROM job_unavailable_reports WHERE job_id = ?1",
            [id],
        )?;
        tx.execute("DELETE FROM jobs WHERE id = ?1", [id])?;
        Self::event(tx, now, Some(id), None, "deleted", None);
        Ok(())
    }

    /// Puts a failed/cancelled job back in the queue with a fresh attempt budget.
    pub fn retry_job(&self, id: &str, now: i64) -> Result<(), StoreError> {
        Self::retry_tx(&self.conn.lock().unwrap(), id, now)
    }

    fn retry_tx(c: &Connection, id: &str, now: i64) -> Result<(), StoreError> {
        let n = c.execute(
            "UPDATE jobs SET state = 'pending', attempts = 0, last_error = NULL,
                not_before = 0, updated_at = ?2
             WHERE id = ?1 AND state IN ('failed','cancelled')",
            params![id, now],
        )?;
        if n == 0 {
            Err(StoreError::NotFound)
        } else {
            c.execute(
                "DELETE FROM job_unavailable_reports WHERE job_id = ?1",
                [id],
            )?;
            Ok(())
        }
    }

    /// Applies one action to the selected jobs (explicit ids, or every job
    /// matching a filter) in a single transaction, with set-based SQL so even
    /// hundreds of thousands of jobs take little time. Jobs the action does
    /// not apply to (e.g. deleting one in progress) are skipped and counted.
    pub fn bulk_jobs(
        &self,
        selection: &JobSelection,
        action: BulkAction,
        now: i64,
    ) -> Result<BulkReport, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS bulk_ids (id TEXT PRIMARY KEY); DELETE FROM bulk_ids;",
        )?;
        let selected = match selection {
            JobSelection::Ids(ids) => {
                let mut ins = tx.prepare("INSERT OR IGNORE INTO bulk_ids (id) VALUES (?1)")?;
                for id in ids.iter().take(MAX_BULK) {
                    ins.execute([id])?;
                }
                ids.len().min(MAX_BULK)
            }
            JobSelection::Filter(f) => {
                let (filter, args) = f.sql();
                tx.execute(
                    &format!("INSERT INTO bulk_ids (id) SELECT id FROM jobs WHERE {filter}"),
                    rusqlite::params_from_iter(args.iter()),
                )?
            }
        };
        const IN_BULK: &str = "id IN (SELECT id FROM bulk_ids)";
        let done = match action {
            BulkAction::Delete => {
                // never a job a worker holds
                tx.execute(
                    "DELETE FROM bulk_ids WHERE id IN (SELECT id FROM jobs WHERE state IN ('assigned','running'))
                        OR id IN (SELECT job_id FROM assignments WHERE state = 'active')",
                    [],
                )?;
                tx.execute(
                    "DELETE FROM assignments WHERE job_id IN (SELECT id FROM bulk_ids)",
                    [],
                )?;
                // history.db: no cascade across files
                tx.execute(
                    "DELETE FROM job_unavailable_reports WHERE job_id IN (SELECT id FROM bulk_ids)",
                    [],
                )?;
                tx.execute(&format!("DELETE FROM jobs WHERE {IN_BULK}"), [])?
            }
            BulkAction::Cancel => {
                let open = "state NOT IN ('completed','reused','cancelled')";
                tx.execute(
                    &format!(
                        "UPDATE assignments SET state = 'cancelled', ended_at = ?1 WHERE state = 'active'
                         AND job_id IN (SELECT id FROM jobs WHERE {IN_BULK} AND {open})"
                    ),
                    [now],
                )?;
                tx.execute(
                    &format!("UPDATE jobs SET state = 'cancelled', updated_at = ?1 WHERE {IN_BULK} AND {open}"),
                    [now],
                )?
            }
            BulkAction::Retry => {
                tx.execute(
                    &format!(
                        "DELETE FROM job_unavailable_reports
                         WHERE job_id IN (SELECT id FROM jobs
                                          WHERE {IN_BULK} AND state IN ('failed','cancelled'))"
                    ),
                    [],
                )?;
                tx.execute(
                    &format!(
                        "UPDATE jobs SET state = 'pending', attempts = 0, last_error = NULL,
                            not_before = 0, updated_at = ?1
                         WHERE {IN_BULK} AND state IN ('failed','cancelled')"
                    ),
                    [now],
                )?
            }
            BulkAction::Priority(p) => tx.execute(
                &format!("UPDATE jobs SET priority = ?1, updated_at = ?2 WHERE {IN_BULK}"),
                params![p.clamp(-1000, 1000), now],
            )?,
        };
        tx.execute("DELETE FROM bulk_ids", [])?;
        Self::event(
            &tx,
            now,
            None,
            None,
            "bulk",
            Some(&format!("{action:?}: {done} of {selected}")),
        );
        tx.commit()?;
        Ok(BulkReport {
            done,
            skipped: selected.saturating_sub(done),
        })
    }

    // ───────────── workers ─────────────

    pub fn create_enrollment_token(
        &self,
        label: &str,
        ttl_secs: i64,
        now: i64,
    ) -> Result<String, StoreError> {
        let token = format!("enr_{}", random_token());
        self.conn.lock().unwrap().execute(
            "INSERT INTO enrollment_tokens (token_hash, label, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![hash_token(&token), label.chars().take(100).collect::<String>(), now, now + ttl_secs],
        )?;
        Ok(token)
    }

    /// One-time enrollment: consumes the enrollment token, returns (id, token).
    pub fn register_worker(
        &self,
        enrollment_token: &str,
        name: &str,
        platform: &str,
        app_version: &str,
        now: i64,
    ) -> Result<(String, String), StoreError> {
        let clean = |s: &str| {
            s.chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
        };
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE enrollment_tokens SET used_at = ?2 WHERE token_hash = ?1 AND used_at IS NULL AND expires_at > ?2",
            params![hash_token(enrollment_token), now],
        )?;
        if n != 1 {
            return Err(StoreError::Unauthorized);
        }
        let id = new_id();
        let token = format!("wkr_{}", random_token());
        tx.execute(
            "INSERT INTO workers (id, name, token_hash, platform, app_version, status, last_seen, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'available', ?6, ?6)",
            params![id, clean(name), hash_token(&token), clean(platform), clean(app_version), now],
        )?;
        tx.execute(
            "UPDATE enrollment_tokens SET worker_id = ?2 WHERE token_hash = ?1",
            params![hash_token(enrollment_token), id],
        )?;
        Self::event(&tx, now, None, Some(&id), "worker_registered", None);
        tx.commit()?;
        Ok((id, token))
    }

    /// Resolves a worker token to a non-revoked worker id and records last_seen.
    pub fn authenticate_worker(&self, token: &str, now: i64) -> Result<String, StoreError> {
        self.authenticate_worker_touch(token, Some(now))
    }

    /// Like [`Store::authenticate_worker`], but `last_seen` is only recorded
    /// with `Some(now)`: looking at the community view (the app's Home) is
    /// not working, and must not make an idle computer appear online.
    pub fn authenticate_worker_touch(
        &self,
        token: &str,
        now: Option<i64>,
    ) -> Result<String, StoreError> {
        self.authenticate_worker_seen(token, now, None)
    }

    /// Like [`Store::authenticate_worker_touch`], and with `Some(now)` also
    /// records the app version the worker reports on this request. The
    /// version given at join time goes stale as soon as the worker updates,
    /// so the panel would keep showing the old one.
    pub fn authenticate_worker_seen(
        &self,
        token: &str,
        now: Option<i64>,
        app_version: Option<&str>,
    ) -> Result<String, StoreError> {
        let c = self.conn.lock().unwrap();
        let id: Option<String> = c
            .query_row(
                "SELECT id FROM workers WHERE token_hash = ?1 AND revoked = 0",
                [hash_token(token)],
                |r| r.get(0),
            )
            .optional()?;
        let id = id.ok_or(StoreError::Unauthorized)?;
        if let Some(now) = now {
            c.execute(
                "UPDATE workers SET last_seen = ?2 WHERE id = ?1",
                params![id, now],
            )?;
            if let Some(v) = app_version.filter(|v| reborn_protocol::parse_version(v).is_some()) {
                c.execute(
                    "UPDATE workers SET app_version = ?2 WHERE id = ?1 AND app_version <> ?2",
                    params![id, v],
                )?;
            }
        }
        Ok(id)
    }

    pub fn set_worker_status(
        &self,
        id: &str,
        status: &str,
        detail: Option<&str>,
        now: i64,
    ) -> Result<(), StoreError> {
        let detail = detail.map(|d| reborn_core::redact(d).chars().take(300).collect::<String>());
        self.conn.lock().unwrap().execute(
            "UPDATE workers SET status = ?2, status_detail = ?3, last_seen = ?4 WHERE id = ?1",
            params![id, status, detail, now],
        )?;
        Ok(())
    }

    /// Sets (`Some`) or clears (`None`) the nick a worker shows to other
    /// collaborators. Validated with [`reborn_protocol::normalize_nick`].
    pub fn set_worker_nick(&self, id: &str, nick: Option<&str>) -> Result<(), StoreError> {
        let nick = reborn_protocol::normalize_nick(nick.unwrap_or(""))
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let key = nick.as_deref().map(str::to_lowercase);
        let n = self.conn.lock().unwrap().execute(
            "UPDATE workers SET nick = ?2, nick_key = ?3 WHERE id = ?1",
            params![id, nick, key],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Revokes a worker; its active assignments are released immediately.
    pub fn revoke_worker(&self, id: &str, now: i64) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let n = tx.execute("UPDATE workers SET revoked = 1 WHERE id = ?1", [id])?;
        Self::remove_replica_peer(&tx, id, now)?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        let jobs: Vec<String> = {
            let mut st = tx.prepare(
                "SELECT job_id FROM assignments WHERE worker_id = ?1 AND state = 'active'",
            )?;
            st.query_map([id], |r| r.get(0))?
                .collect::<Result<_, _>>()?
        };
        tx.execute(
            "UPDATE assignments SET state = 'released', ended_at = ?2 WHERE worker_id = ?1 AND state = 'active'",
            params![id, now],
        )?;
        for j in jobs {
            tx.execute(
                "UPDATE jobs SET state = CASE WHEN attempts < max_attempts THEN 'retrying' ELSE 'failed' END,
                    worker_id = NULL, updated_at = ?2 WHERE id = ?1 AND state IN ('assigned','running')",
                params![j, now],
            )?;
        }
        Self::event(&tx, now, None, Some(id), "worker_revoked", None);
        tx.commit()?;
        Ok(())
    }

    pub fn list_workers(&self, now: i64, offline_after: i64) -> Result<Vec<WorkerRow>, StoreError> {
        let c = self.read();
        let rates = self.upload_rates_in(&c, now)?;
        let mut st = c.prepare(
            "SELECT id, name, platform, app_version, status, status_detail, revoked, last_seen, created_at,
                    bytes_downloaded, bytes_uploaded, jobs_completed, jobs_failed, nick,
                    peak_upload_bps, peak_upload_bps_at FROM workers ORDER BY created_at",
        )?;
        let rows = st.query_map([], |r| {
            let last_seen: i64 = r.get(7)?;
            let status: String = r.get(4)?;
            let id: String = r.get(0)?;
            Ok(WorkerRow {
                upload_bps_avg: rates.get(&id).copied().unwrap_or(0),
                peak_upload_bps: r.get(14)?,
                peak_upload_bps_at: r.get(15)?,
                id,
                name: r.get(1)?,
                platform: r.get(2)?,
                app_version: r.get(3)?,
                status: if now - last_seen > offline_after {
                    "disconnected".into()
                } else {
                    status
                },
                status_detail: r.get(5)?,
                revoked: r.get::<_, i64>(6)? != 0,
                last_seen,
                created_at: r.get(8)?,
                bytes_downloaded: r.get(9)?,
                bytes_uploaded: r.get(10)?,
                jobs_completed: r.get(11)?,
                jobs_failed: r.get(12)?,
                nick: r.get(13)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ───────────── assignments (pull + leases) ─────────────

    /// Atomically assigns the highest-priority runnable job to `worker_id`.
    /// Next job to hand out: new content first, repeated content only when no
    /// new content is waiting. With the film/episode mix on (default 1:5, see
    /// [`KEY_DISPATCH_MIX`]) the kind whose turn it is goes first, then the
    /// other one and jobs not identified yet, so no worker waits while there
    /// is work (a higher manual priority still goes first, whatever its
    /// kind); within a kind by priority, then newest release
    /// (`dispatch_date`, undated last), season, episode and age. With the mix off: priority
    /// and age. One query per state and kind so SQLite walks an index in
    /// order and stops at the first match instead of sorting every pending
    /// job.
    fn next_job(
        tx: &Connection,
        worker_id: &str,
        supports_nzb_source: bool,
        supports_hoster_source: bool,
        fresh_checkpoint: bool,
        now: i64,
    ) -> Result<Option<(String, String, i64)>, StoreError> {
        let source_account: Option<String> = tx
            .query_row(
                "SELECT source_account FROM workers WHERE id = ?1",
                [worker_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let account = account_key(source_account.as_deref(), worker_id);
        // A blocked hoster account gets NZB jobs only.
        let supports_hoster_source =
            supports_hoster_source && !source_blocks::is_blocked(tx, &account, now)?;
        let compatible_source = match (supports_nzb_source, supports_hoster_source) {
            (true, true) => "",
            (false, true) => "AND normalized_link NOT LIKE 'https://nzbindex.com/download/%'",
            (true, false) => "AND normalized_link LIKE 'https://nzbindex.com/download/%'",
            (false, false) => return Ok(None),
        };
        let setting = |key: &str| -> Result<Option<String>, StoreError> {
            Ok(tx
                .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                    r.get(0)
                })
                .optional()?)
        };
        // An unreadable mix setting falls back to the default (never stalls the queue).
        let mix = parse_dispatch_mix(setting(KEY_DISPATCH_MIX)?.as_deref())
            .unwrap_or(Some(DEFAULT_DISPATCH_MIX));
        let counter: u64 = setting(content_meta::KEY_DISPATCH_COUNTER)?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let (kinds, order): (&[&str], &str) = match mix {
            None => (&[""], "priority DESC, created_at ASC"),
            Some((films, episodes)) => {
                let films_turn = counter % u64::from(films + episodes) < u64::from(films);
                (
                    if films_turn {
                        &[
                            "AND kind = 'movie'",
                            "AND kind = 'series'",
                            "AND kind IS NULL",
                        ]
                    } else {
                        &[
                            "AND kind = 'series'",
                            "AND kind = 'movie'",
                            "AND kind IS NULL",
                        ]
                    },
                    "priority DESC, dispatch_undated, dispatch_date DESC, season, episode, quality_rank, created_at",
                )
            }
        };
        for only_new in [true, false] {
            let new_filter = if only_new {
                // `repeated = 0` lets the walk use `jobs_dispatch_new` and
                // skip the repeated jobs; `REPEATED` stays the real check.
                format!("AND repeated = 0 AND NOT {REPEATED}")
            } else {
                String::new()
            };
            // A link that failed waits until every pending one was tried:
            // pending first, then retrying.
            for state in ["pending", "retrying"] {
                // The best job of each kind; the kind whose turn it is wins
                // unless another has a higher manual priority.
                let mut best: Option<(i64, String, String, i64)> = None;
                for kind_filter in kinds {
                    let sql = format!(
                        "SELECT priority, id, link, attempts FROM jobs
                         WHERE state = ?1 {kind_filter} AND attempts < max_attempts
                           AND NOT EXISTS (SELECT 1 FROM assignments a WHERE a.job_id = jobs.id AND a.state = 'active')
                           AND (?2 OR replica_generation = 0 OR NOT EXISTS (
                               SELECT 1 FROM assignments old WHERE old.worker_id = ?3 AND old.job_id = jobs.id
                           ))
                           AND not_before <= ?4
                           AND NOT EXISTS (
                               SELECT 1 FROM job_unavailable_reports r
                               WHERE r.job_id = jobs.id AND r.account = ?5 AND r.reported_at > ?6
                           )
                           {new_filter} {compatible_source}
                         ORDER BY {order} LIMIT 1"
                    );
                    let row: Option<(i64, String, String, i64)> = tx
                        .query_row(
                            &sql,
                            params![
                                state,
                                fresh_checkpoint,
                                worker_id,
                                now,
                                account,
                                now - UNAVAILABLE_SAME_ACCOUNT_SECS
                            ],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()?;
                    if let Some(r) = row
                        && best.as_ref().is_none_or(|b| r.0 > b.0)
                    {
                        best = Some(r);
                    }
                }
                if let Some((_, id, link, attempts)) = best {
                    if mix.is_some() {
                        tx.execute(
                            "INSERT INTO settings (key, value) VALUES (?1, ?2)
                             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                            params![
                                content_meta::KEY_DISPATCH_COUNTER,
                                counter.wrapping_add(1).to_string()
                            ],
                        )?;
                    }
                    return Ok(Some((id, link, attempts)));
                }
            }
        }
        Ok(None)
    }

    pub fn claim(
        &self,
        worker_id: &str,
        now: i64,
    ) -> Result<Option<ClaimedAssignment>, StoreError> {
        self.claim_with_nzb_source(worker_id, now, false)
    }

    /// Claims a job the worker can fetch: NZBs (needs a Usenet source
    /// account) and/or hoster links (needs AllDebrid).
    pub fn claim_with_nzb_source(
        &self,
        worker_id: &str,
        now: i64,
        supports_nzb_source: bool,
    ) -> Result<Option<ClaimedAssignment>, StoreError> {
        self.claim_with_sources(worker_id, now, supports_nzb_source, true)
    }

    /// Claims a job while respecting which sources the worker supports.
    /// `claim` remains the conservative behavior for existing callers.
    pub fn claim_with_sources(
        &self,
        worker_id: &str,
        now: i64,
        supports_nzb_source: bool,
        supports_hoster_source: bool,
    ) -> Result<Option<ClaimedAssignment>, StoreError> {
        self.claim_with_replica(
            worker_id,
            now,
            supports_nzb_source,
            supports_hoster_source,
            true,
            false,
        )
    }

    /// Old workers can still take fresh jobs and repair jobs they have never
    /// held. A repair must not reuse a completed checkpoint on its old worker.
    pub fn claim_with_replica(
        &self,
        worker_id: &str,
        now: i64,
        supports_nzb_source: bool,
        supports_hoster_source: bool,
        fresh_checkpoint: bool,
        prefetch: bool,
    ) -> Result<Option<ClaimedAssignment>, StoreError> {
        match self.claim_for_worker(
            worker_id,
            now,
            supports_nzb_source,
            supports_hoster_source,
            fresh_checkpoint,
            prefetch,
        )? {
            ClaimOutcome::Assigned(a) => Ok(Some(a)),
            ClaimOutcome::Empty | ClaimOutcome::Outdated { .. } => Ok(None),
        }
    }

    /// Remembers the anonymous hoster-account fingerprint a worker claims
    /// with, so links it reported down go to other accounts first.
    pub fn set_worker_source_account(
        &self,
        worker_id: &str,
        source_account: Option<&str>,
    ) -> Result<(), StoreError> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE workers SET source_account = ?2 WHERE id = ?1",
            params![
                worker_id,
                source_account.map(|a| a.chars().take(64).collect::<String>())
            ],
        )?;
        Ok(())
    }

    /// Claims a job if the queue is active and the worker meets
    /// `min_worker_version` (when configured). With `prefetch` a worker
    /// holding exactly one active assignment may receive a second one to
    /// prepare (resolve its link) while it finishes the first — never more
    /// than two.
    pub fn claim_for_worker(
        &self,
        worker_id: &str,
        now: i64,
        supports_nzb_source: bool,
        supports_hoster_source: bool,
        fresh_checkpoint: bool,
        prefetch: bool,
    ) -> Result<ClaimOutcome, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Workers only report their status while they can't work, so a claim
        // is what says one is available again (after a pause, rest, quota or
        // restart). Without this the panel kept showing the last "paused"
        // until a job was handed out, forever if the queue was paused or empty.
        tx.execute(
            "UPDATE workers SET status = 'available', status_detail = NULL
             WHERE id = ?1 AND NOT EXISTS (
               SELECT 1 FROM assignments
               WHERE worker_id = ?1 AND state = 'active' AND expires_at > ?2)",
            params![worker_id, now],
        )?;
        let min_version: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [KEY_MIN_WORKER_VERSION],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(min_ver) = min_version.filter(|v| reborn_protocol::parse_version(v).is_some()) {
            let worker_ver: String = tx
                .query_row(
                    "SELECT app_version FROM workers WHERE id = ?1",
                    [worker_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or_default();
            if !reborn_protocol::version_meets_minimum(&worker_ver, &min_ver) {
                tx.commit()?;
                return Ok(ClaimOutcome::Outdated {
                    min_version: min_ver,
                });
            }
        }
        let paused = tx
            .query_row(
                "SELECT value FROM settings WHERE key = 'queue_paused'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some_and(|v| v == "1");
        if paused {
            tx.commit()?;
            return Ok(ClaimOutcome::Empty);
        }
        // One active job per worker; with `prefetch` the worker may hold a
        // second assignment to prepare while it finishes the first — never
        // more than two.
        let busy: i64 = tx.query_row(
            "SELECT COUNT(*) FROM assignments WHERE worker_id = ?1 AND state = 'active' AND expires_at > ?2",
            params![worker_id, now],
            |r| r.get(0),
        )?;
        if prefetch && busy >= 2 {
            // A prefetch claim never grants a third active assignment.
            return Ok(ClaimOutcome::Empty);
        }
        if busy > 0 && !prefetch {
            // A restart (or crash before lease expiry) must resume, not
            // requeue: re-issue the worker's oldest active assignment with a
            // fresh lease token (fencing the old one) and an extended lease.
            // `attempts` stays unchanged — this is a resume, not a retry.
            let a = tx
                .query_row(
                    "SELECT a.id, a.job_id, a.attempt, j.link, j.replica_generation, a.assigned_at
                     FROM assignments a JOIN jobs j ON j.id = a.job_id
                     WHERE a.worker_id = ?1 AND a.state = 'active' AND a.expires_at > ?2
                     ORDER BY a.assigned_at ASC, a.id ASC LIMIT 1",
                    params![worker_id, now],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((
                assignment_id,
                job_id,
                attempt,
                link,
                replica_generation,
                _first_assigned,
            )) = a
            {
                let lease_token = format!("lse_{}", random_token());
                let expires = now + self.settings.lease_secs;
                tx.execute(
                    "UPDATE assignments SET lease_token_hash = ?2, expires_at = ?3 WHERE id = ?1",
                    params![assignment_id, hash_token(&lease_token), expires],
                )?;
                tx.execute(
                    "UPDATE workers SET status = 'transferring', status_detail = NULL WHERE id = ?1",
                    [worker_id],
                )?;
                Self::event(
                    &tx,
                    now,
                    Some(&job_id),
                    Some(worker_id),
                    "resumed",
                    Some(&format!("attempt {attempt}")),
                );
                tx.commit()?;
                return Ok(ClaimOutcome::Assigned(ClaimedAssignment {
                    assignment: reborn_protocol::Assignment {
                        job_id,
                        assignment_id,
                        lease_token,
                        attempt: attempt as u32,
                        link,
                        // The worker derives the lease length from
                        // `lease_expires_at - assigned_at`: report when this
                        // lease was granted, not when the job first started.
                        assigned_at: now,
                        lease_expires_at: expires,
                        heartbeat_interval_secs: self.settings.heartbeat_secs,
                        replica_generation: replica_generation as u32,
                    },
                }));
            }
        }
        let job = Self::next_job(
            &tx,
            worker_id,
            supports_nzb_source,
            supports_hoster_source,
            fresh_checkpoint,
            now,
        )?;
        let Some((job_id, link, attempts)) = job else {
            tx.commit()?;
            return Ok(ClaimOutcome::Empty);
        };
        let replica_generation = tx.query_row(
            "SELECT replica_generation FROM jobs WHERE id = ?1",
            [&job_id],
            |r| r.get(0),
        )?;
        let assignment_id = new_id();
        let lease_token = format!("lse_{}", random_token());
        let attempt = attempts + 1;
        let expires = now + self.settings.lease_secs;
        tx.execute(
            "INSERT INTO assignments (id, job_id, worker_id, lease_token_hash, attempt, state, assigned_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6, ?7)",
            params![assignment_id, job_id, worker_id, hash_token(&lease_token), attempt, now, expires],
        )?;
        tx.execute(
            "UPDATE jobs SET state = 'assigned', attempts = ?2, worker_id = ?3, updated_at = ?4 WHERE id = ?1",
            params![job_id, attempt, worker_id, now],
        )?;
        tx.execute(
            "UPDATE workers SET status = 'transferring', status_detail = NULL WHERE id = ?1",
            [worker_id],
        )?;
        Self::event(
            &tx,
            now,
            Some(&job_id),
            Some(worker_id),
            "assigned",
            Some(&format!("attempt {attempt}")),
        );
        tx.commit()?;
        Ok(ClaimOutcome::Assigned(ClaimedAssignment {
            assignment: reborn_protocol::Assignment {
                job_id,
                assignment_id,
                lease_token,
                attempt: attempt as u32,
                link,
                assigned_at: now,
                lease_expires_at: expires,
                heartbeat_interval_secs: self.settings.heartbeat_secs,
                replica_generation,
            },
        }))
    }

    /// Validates the fencing triple and returns the job id.
    fn check_lease(
        tx: &Connection,
        worker_id: &str,
        assignment_id: &str,
        lease_token: &str,
        now: i64,
    ) -> Result<String, StoreError> {
        let row: Option<(String, String, String, i64)> = tx
            .query_row(
                "SELECT job_id, worker_id, state, expires_at FROM assignments WHERE id = ?1 AND lease_token_hash = ?2",
                params![assignment_id, hash_token(lease_token)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        match row {
            Some((job, w, state, exp)) if w == worker_id && state == "active" && exp > now => {
                Ok(job)
            }
            Some((_, w, _, _)) if w != worker_id => Err(StoreError::Unauthorized),
            _ => Err(StoreError::LeaseInvalid),
        }
    }

    /// Renews the lease and records progress. `Err(LeaseInvalid)` means the
    /// worker must stop posting at once.
    pub fn heartbeat(
        &self,
        worker_id: &str,
        assignment_id: &str,
        lease_token: &str,
        p: &reborn_protocol::ProgressReport,
        source_id: Option<&str>,
        now: i64,
    ) -> Result<(i64, Option<reborn_protocol::StopReason>), StoreError> {
        self.heartbeat_titled(
            worker_id,
            assignment_id,
            lease_token,
            p,
            source_id,
            None,
            now,
        )
    }

    /// [`Store::heartbeat`] that also records the job's display title (the
    /// main file name, kept from the first report that has one).
    #[allow(clippy::too_many_arguments)]
    pub fn heartbeat_titled(
        &self,
        worker_id: &str,
        assignment_id: &str,
        lease_token: &str,
        p: &reborn_protocol::ProgressReport,
        source_id: Option<&str>,
        title: Option<&str>,
        now: i64,
    ) -> Result<(i64, Option<reborn_protocol::StopReason>), StoreError> {
        let title = title.and_then(clean_title);
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let job = Self::check_lease(&tx, worker_id, assignment_id, lease_token, now)?;
        let expires = now + self.settings.lease_secs;
        Self::record_upload_sample(
            &self.settings,
            &tx,
            worker_id,
            assignment_id,
            saturating_i64(p.bytes_uploaded),
            now,
        )?;
        // Upload speed since the previous heartbeat (or since the assignment
        // started). Same second: keep the last figure; the counter went back
        // (the worker restarted the file), or a heartbeat but no counter yet
        // (an upload running when the coordinator was upgraded): unknown, 0.
        tx.execute(
            "UPDATE assignments SET expires_at = ?2, last_heartbeat = ?3,
                upload_bps = CASE
                    WHEN last_heartbeat IS NOT NULL AND hb_bytes_uploaded IS NULL THEN 0
                    WHEN ?3 = COALESCE(last_heartbeat, assigned_at) THEN upload_bps
                    WHEN ?3 > COALESCE(last_heartbeat, assigned_at) AND ?4 >= COALESCE(hb_bytes_uploaded, 0)
                        THEN (?4 - COALESCE(hb_bytes_uploaded, 0)) / (?3 - COALESCE(last_heartbeat, assigned_at))
                    ELSE 0 END,
                hb_bytes_uploaded = ?4
             WHERE id = ?1",
            params![
                assignment_id,
                expires,
                now,
                saturating_i64(p.bytes_uploaded)
            ],
        )?;
        tx.execute(
            "UPDATE jobs SET state = 'running', bytes_total = ?2, bytes_confirmed = ?3, updated_at = ?4,
                source_id = COALESCE(?5, source_id), title = COALESCE(title, ?6) WHERE id = ?1",
            params![job, p.bytes_total as i64, p.bytes_confirmed as i64, now, source_id, title],
        )?;
        // Content already published by another job (same provider id)?
        let mut stop = None;
        if let Some(sid) = source_id {
            let other: Option<String> = tx
                .query_row(
                    "SELECT j.id FROM jobs j JOIN nzbs n ON n.id = j.nzb_id
                     WHERE j.source_id = ?1 AND j.id != ?2 AND j.state IN ('completed','reused')
                       AND n.state IN ('complete','verified') LIMIT 1",
                    params![sid, job],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(o) = other {
                tx.execute(
                    "UPDATE jobs SET state = 'reused', nzb_id = o.nzb_id, completed_at = ?3, updated_at = ?3,
                        kind = COALESCE(jobs.kind, o.kind), tmdb_id = COALESCE(jobs.tmdb_id, o.tmdb_id),
                        season = COALESCE(jobs.season, o.season), episode = COALESCE(jobs.episode, o.episode),
                        quality = COALESCE(jobs.quality, o.quality), audio = COALESCE(jobs.audio, o.audio)
                     FROM (SELECT nzb_id, kind, tmdb_id, season, episode, quality, audio FROM jobs WHERE id = ?2) AS o
                     WHERE jobs.id = ?1",
                    params![job, o, now],
                )?;
                tx.execute(
                    "UPDATE assignments SET state = 'released', ended_at = ?2 WHERE id = ?1",
                    params![assignment_id, now],
                )?;
                Self::event(&tx, now, Some(&job), Some(worker_id), "reused", Some(&o));
                stop = Some(reborn_protocol::StopReason::AlreadyAvailable);
            }
        }
        tx.commit()?;
        Ok((expires, stop))
    }

    /// Two-phase pre-upload binary duplicate detector.
    ///
    /// * **Phase 1** (sizes only, no `sample_hash` yet): runs read-only index
    ///   lookups against `catalog_size_sample`. Returns `Unique` immediately if
    ///   any file size has no healthy catalog match (zero source bytes read).
    ///   Returns `NeedSamples` only when every file size matches at least one
    ///   healthy catalog entry with a `sample_hash`.
    /// * **Phase 2** (`sample_hash` supplied for every file): checks whether a
    ///   single healthy NZB (`complete`/`verified`) has the exact same multiset
    ///   of `(size, sample_hash)`. If so, marks the job `reused`, releases the
    ///   assignment atomically, and returns `Reused`.
    pub fn check_duplicate(
        &self,
        worker_id: &str,
        req: &reborn_protocol::DuplicateCheckRequest,
        now: i64,
    ) -> Result<reborn_protocol::DuplicateStatus, StoreError> {
        use reborn_protocol::DuplicateStatus;
        if req.files.is_empty() {
            return Ok(DuplicateStatus::Unique);
        }
        if req.files.len() > 1024 {
            return Err(StoreError::Invalid("too many files".into()));
        }
        for f in &req.files {
            if f.size > i64::MAX as u64 {
                return Err(StoreError::Invalid("invalid file size".into()));
            }
            if let Some(h) = &f.sample_hash
                && (h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(StoreError::Invalid("invalid sample_hash".into()));
            }
        }

        let all_have_samples = req.files.iter().all(|f| f.sample_hash.is_some());
        if !all_have_samples {
            // Phase 1: fast read-only check on exact file sizes.
            let c = self.conn.lock().unwrap();
            let job = Self::check_lease(&c, worker_id, &req.assignment_id, &req.lease_token, now)?;
            let mut stmt = c.prepare_cached(
                "SELECT 1 FROM catalog_files c
                 JOIN nzbs n ON n.id = c.nzb_id
                 WHERE c.size = ?1 AND c.sample_hash IS NOT NULL
                   AND n.state IN ('complete','verified')
                   AND (c.confidence <> 'unverified' OR n.state = 'verified')
                   AND c.nzb_id NOT IN (SELECT nzb_id FROM job_nzbs WHERE job_id = ?2)
                 LIMIT 1",
            )?;
            for f in &req.files {
                let exists = stmt
                    .query_row(params![f.size as i64, job], |_| Ok(()))
                    .optional()?
                    .is_some();
                if !exists {
                    return Ok(DuplicateStatus::Unique);
                }
            }
            return Ok(DuplicateStatus::NeedSamples);
        }

        // Phase 2: exact multiset verification on (size, sample_hash).
        let mut wanted: Vec<(i64, String)> = req
            .files
            .iter()
            .map(|f| {
                (
                    f.size as i64,
                    f.sample_hash.as_deref().unwrap().to_ascii_lowercase(),
                )
            })
            .collect();
        wanted.sort_unstable();
        let (anchor_size, anchor_hash) = wanted.last().unwrap();

        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let job = Self::check_lease(&tx, worker_id, &req.assignment_id, &req.lease_token, now)?;

        let candidates: Vec<String> = {
            let mut stmt = tx.prepare_cached(
                "SELECT DISTINCT c.nzb_id
                 FROM catalog_files c
                 JOIN nzbs n ON n.id = c.nzb_id
                 WHERE c.size = ?1 AND c.sample_hash = ?2
                   AND n.state IN ('complete','verified')
                   AND (c.confidence <> 'unverified' OR n.state = 'verified')
                   AND c.nzb_id NOT IN (SELECT nzb_id FROM job_nzbs WHERE job_id = ?3)
                 LIMIT 32",
            )?;
            let rows = stmt.query_map(params![anchor_size, anchor_hash, job], |r| r.get(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let mut matched_nzb: Option<String> = None;
        {
            let mut files_stmt =
                tx.prepare_cached("SELECT size, sample_hash FROM catalog_files WHERE nzb_id = ?1")?;
            for cand_nzb in candidates {
                let rows = files_stmt.query_map([&cand_nzb], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
                })?;
                let mut cand_files = Vec::with_capacity(wanted.len());
                let mut complete = true;
                for row in rows {
                    let (sz, sh) = row?;
                    let Some(sh) = sh else {
                        complete = false;
                        break;
                    };
                    cand_files.push((sz, sh));
                }
                if !complete || cand_files.len() != wanted.len() {
                    continue;
                }
                cand_files.sort_unstable();
                if cand_files == wanted {
                    matched_nzb = Some(cand_nzb);
                    break;
                }
            }
        }

        let Some(matched_nzb) = matched_nzb else {
            return Ok(DuplicateStatus::Unique);
        };

        // Check if job and matched catalog disagree on TMDB (informational warning only).
        let job_tmdb: Option<i64> = tx
            .query_row("SELECT tmdb_id FROM jobs WHERE id = ?1", [&job], |r| {
                r.get(0)
            })
            .optional()?
            .flatten();
        #[derive(Default)]
        struct CatMeta {
            kind: Option<String>,
            tmdb_id: Option<i64>,
            season: Option<i64>,
            episode: Option<i64>,
            quality: Option<String>,
            audio: Option<String>,
        }
        let cat_meta = tx
            .query_row(
                "SELECT kind, tmdb_id, season, episode, quality, audio
                 FROM catalog_files WHERE nzb_id = ?1 LIMIT 1",
                [&matched_nzb],
                |r| {
                    Ok(CatMeta {
                        kind: r.get(0)?,
                        tmdb_id: r.get(1)?,
                        season: r.get(2)?,
                        episode: r.get(3)?,
                        quality: r.get(4)?,
                        audio: r.get(5)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default();
        if let (Some(jt), Some(ct)) = (job_tmdb, cat_meta.tmdb_id)
            && jt != ct
        {
            Self::event(
                &tx,
                now,
                Some(&job),
                Some(worker_id),
                "reused_tmdb_mismatch",
                Some(&format!("job={jt} catalog={ct} nzb={matched_nzb}")),
            );
        }
        let total_bytes: i64 = req
            .files
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.size))
            .min(i64::MAX as u64) as i64;
        tx.execute(
            "UPDATE jobs SET state = 'reused', nzb_id = ?2, completed_at = ?3, updated_at = ?3,
                bytes_total = CASE WHEN bytes_total = 0 THEN ?10 ELSE bytes_total END,
                kind = COALESCE(kind, ?4), tmdb_id = COALESCE(tmdb_id, ?5),
                season = COALESCE(season, ?6), episode = COALESCE(episode, ?7),
                quality = COALESCE(quality, ?8), audio = COALESCE(audio, ?9)
             WHERE id = ?1",
            params![
                job,
                matched_nzb,
                now,
                cat_meta.kind,
                cat_meta.tmdb_id,
                cat_meta.season,
                cat_meta.episode,
                cat_meta.quality,
                cat_meta.audio,
                total_bytes,
            ],
        )?;
        tx.execute(
            "UPDATE assignments SET state = 'released', ended_at = ?2 WHERE id = ?1",
            params![req.assignment_id, now],
        )?;
        Self::event(
            &tx,
            now,
            Some(&job),
            Some(worker_id),
            "reused",
            Some(&format!("sample:{matched_nzb}")),
        );
        tx.commit()?;
        Ok(DuplicateStatus::Reused)
    }

    pub fn check_local_duplicate(
        &self,
        req: &reborn_protocol::LocalDuplicateCheckRequest,
    ) -> Result<reborn_protocol::DuplicateStatus, StoreError> {
        use reborn_protocol::DuplicateStatus;
        if req.files.len() > 1024 {
            return Err(StoreError::Invalid("too many files".into()));
        }
        if req.files.is_empty() {
            return Ok(DuplicateStatus::Unique);
        }
        for f in &req.files {
            if f.size > i64::MAX as u64 {
                return Err(StoreError::Invalid("invalid file size".into()));
            }
            if let Some(h) = &f.sample_hash
                && (h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(StoreError::Invalid("invalid sample_hash".into()));
            }
        }
        let c = self.read();
        if req.files.iter().any(|f| f.sample_hash.is_none()) {
            let mut s = c.prepare_cached("SELECT 1 FROM catalog_files f JOIN nzbs n ON n.id=f.nzb_id WHERE f.size=?1 AND f.sample_hash IS NOT NULL AND n.state IN ('complete','verified') AND (f.confidence <> 'unverified' OR n.state='verified') LIMIT 1")?;
            for f in &req.files {
                if s.query_row([f.size as i64], |_| Ok(()))
                    .optional()?
                    .is_none()
                {
                    return Ok(DuplicateStatus::Unique);
                }
            }
            return Ok(DuplicateStatus::NeedSamples);
        }
        let mut wanted: Vec<_> = req
            .files
            .iter()
            .map(|f| {
                (
                    f.size as i64,
                    f.sample_hash.as_deref().unwrap().to_ascii_lowercase(),
                )
            })
            .collect();
        wanted.sort_unstable();
        let (size, hash) = wanted.last().unwrap();
        let mut s = c.prepare_cached("SELECT DISTINCT f.nzb_id FROM catalog_files f JOIN nzbs n ON n.id=f.nzb_id WHERE f.size=?1 AND f.sample_hash=?2 AND n.state IN ('complete','verified') AND (f.confidence <> 'unverified' OR n.state='verified') LIMIT 32")?;
        let ids = s
            .query_map(params![size, hash], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for id in ids {
            let mut s =
                c.prepare_cached("SELECT size,sample_hash FROM catalog_files WHERE nzb_id=?1")?;
            let rows = s
                .query_map([id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            if rows.len() == wanted.len() && rows.iter().all(|(_, h)| h.is_some()) {
                let mut got: Vec<_> = rows.into_iter().map(|(z, h)| (z, h.unwrap())).collect();
                got.sort_unstable();
                if got == wanted {
                    return Ok(DuplicateStatus::Reused);
                }
            }
        }
        Ok(DuplicateStatus::Unique)
    }

    pub fn publish_local(
        &self,
        worker_id: &str,
        req: &reborn_protocol::LocalPublicationRequest,
        nzb_dir: &Path,
        now: i64,
    ) -> Result<(), StoreError> {
        use reborn_protocol::LocalPublicationConfidence;
        if req.confidence != LocalPublicationConfidence::Unverified
            || req.title.trim().is_empty()
            || req.title.len() > 512
            || req.manifest.job_id.trim().is_empty()
            || req.manifest.job_id.len() > 200
            || req.manifest.format != "reborn-manifest/1"
            || req.manifest.files.is_empty()
            || req.manifest.files.len() > 1024
        {
            return Err(StoreError::Invalid(
                "invalid local publication manifest".into(),
            ));
        }
        let nzb = reborn_nzb::Nzb::parse(req.nzb_xml.as_bytes())
            .map_err(|e| StoreError::Invalid(format!("NZB: {e}")))?;
        let xml_sha = data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(req.nzb_xml.as_bytes()));
        if nzb.files.len() < req.manifest.files.len()
            || nzb.files.len() > req.manifest.files.len().saturating_add(256)
        {
            return Err(StoreError::Invalid("file list does not match NZB".into()));
        }
        let mut names = std::collections::HashMap::<&str, usize>::new();
        for f in &req.manifest.files {
            let valid_component = |p: &str| {
                !p.trim().is_empty()
                    && p.len() <= 255
                    && p != "."
                    && p != ".."
                    && !p.contains(['/', '\\'])
                    && !p.chars().any(char::is_control)
            };
            if !valid_component(&f.publish_name)
                || !valid_component(&f.original_name)
                || f.path.len() > 16
                || f.path.iter().any(|p| !valid_component(p))
                || f.sha256.len() != 64
                || !f.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                || f.sample_hash
                    .as_ref()
                    .is_some_and(|h| h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
                || f.size > i64::MAX as u64
                || f.size == 0
            {
                return Err(StoreError::Invalid("invalid manifest file".into()));
            }
            *names.entry(&f.publish_name).or_default() += 1;
        }
        let mut data_bases: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for f in &req.manifest.files {
            if !is_par2_ext(&f.publish_name) {
                data_bases.insert(f.publish_name.as_str());
                if let Some((stem, ext)) = f.publish_name.rsplit_once('.')
                    && !stem.is_empty()
                    && !ext.is_empty()
                {
                    data_bases.insert(stem);
                }
            }
        }
        let mut companions = std::collections::HashSet::new();
        for f in &nzb.files {
            let name = reborn_nzb::published_file_name(&f.subject);
            if let Some(n) = names.get_mut(name) {
                if *n == 0 {
                    return Err(StoreError::Invalid("file list does not match NZB".into()));
                }
                *n -= 1;
            } else {
                let Some(base) = par2_companion_base(name) else {
                    return Err(StoreError::Invalid("file list does not match NZB".into()));
                };
                if !data_bases.contains(base) || !companions.insert(name) {
                    return Err(StoreError::Invalid("file list does not match NZB".into()));
                }
            }
        }
        if names.values().any(|n| *n != 0) {
            return Err(StoreError::Invalid("file list does not match NZB".into()));
        }
        if req.metadata.as_ref().is_some_and(|m| {
            m.episodes.len() > 256
                || m.season.is_some_and(|v| v > 1000)
                || m.episodes.iter().any(|v| *v > 10000)
                || m.tmdb_id.is_some_and(|v| v > i64::MAX as u64)
                || m.tvdb_id.is_some_and(|v| v > i64::MAX as u64)
        }) {
            return Err(StoreError::Invalid("invalid media metadata".into()));
        }
        {
            let mut c = self.conn.lock().unwrap();
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if local_replay::settle(&tx, worker_id, req, &xml_sha, now)? {
                tx.commit()?;
                return Ok(());
            }
        }
        let stored = crate::nzb_storage::compress(req.nzb_xml.as_bytes())
            .map_err(|e| StoreError::Invalid(format!("storage: {e}")))?;
        std::fs::create_dir_all(nzb_dir)
            .map_err(|e| StoreError::Invalid(format!("storage: {e}")))?;
        let id = new_id();
        let path = nzb_dir.join(crate::nzb_storage::file_name(&id));
        std::fs::write(&path, stored).map_err(|e| StoreError::Invalid(format!("storage: {e}")))?;
        let result = (|| {
            let mut c = self.conn.lock().unwrap();
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if local_replay::settle(&tx, worker_id, req, &xml_sha, now)? {
                tx.commit()?;
                return Ok(false);
            }
            tx.execute("INSERT INTO nzbs(id,provenance,state,size,xml_sha256,created_at) VALUES(?1,'local_generated','complete',?2,?3,?4)",params![id,req.nzb_xml.len() as i64,xml_sha,now])?;
            enqueue_replica(
                &tx,
                &id,
                nzb.files.iter().map(|f| f.segments.len()).sum(),
                now.saturating_add(3600),
            )?;
            let manifest = serde_json::to_string(&(&req.manifest, &req.metadata, req.confidence))
                .map_err(|e| StoreError::Invalid(e.to_string()))?;
            tx.execute("INSERT INTO local_publications(worker_id,job_id,nzb_id,manifest_json,title,created_at) VALUES(?1,?2,?3,?4,?5,?6)",params![worker_id,req.manifest.job_id,id,manifest,req.title,req.manifest.created_at])?;
            // Counts for the ranking like a «Colaborar» job: one more job and
            // what was posted (every NZB segment, PAR2 included). Only here,
            // the first time: a replay of the same publication returns above.
            let posted: u64 = nzb
                .files
                .iter()
                .flat_map(|f| &f.segments)
                .map(|s| s.bytes)
                .fold(0u64, u64::saturating_add);
            tx.execute(
                "UPDATE workers SET jobs_completed = jobs_completed + 1, bytes_uploaded = bytes_uploaded + ?2 WHERE id = ?1",
                params![worker_id, saturating_i64(posted)],
            )?;
            let identity = local_replay::LocalIdentity::of(req.metadata.as_ref());
            for f in &req.manifest.files {
                let safe_media = f.media_info.as_ref().map(sanitize_media_info);
                let media_json = safe_media.as_ref().and_then(media_json::to_json);
                let duration_secs = safe_media
                    .as_ref()
                    .and_then(|m| m.duration_secs)
                    .map(|d| d as i64);
                tx.execute("INSERT INTO catalog_files(nzb_id,original_name,publish_name,size,sha256,sample_hash,provenance,confidence,worker_id,published_at,kind,tmdb_id,season,episode,original_path_json,match_source,match_status,quality,audio,media_info_json,duration_secs,tvdb_id) VALUES(?1,?2,?3,?4,?5,?6,'local_generated','unverified',?7,?8,?9,?10,?11,?12,?13,'local','unverified',?14,?15,?16,?17,?18)",params![id,f.original_name,f.publish_name,f.size as i64,f.sha256.to_ascii_lowercase(),f.sample_hash.as_deref().map(str::to_ascii_lowercase),worker_id,now,identity.kind,identity.tmdb_id,identity.season,identity.episode,serde_json::to_string(&f.path).ok(),identity.quality,identity.audio,media_json,duration_secs,identity.tvdb_id])?;
            }
            tx.commit()?;
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            let _ = std::fs::remove_file(path);
        }
        result.map(|_| ())
    }

    /// Stores the NZB and completes the job. Idempotent: repeating the same
    /// completion for an already-completed assignment succeeds.
    pub fn complete(
        &self,
        worker_id: &str,
        req: &reborn_protocol::CompleteRequest,
        nzb_dir: &Path,
        now: i64,
    ) -> Result<String, StoreError> {
        self.complete_once(worker_id, req, nzb_dir, now)
            .map(|(id, _)| id)
    }

    /// The NZB id if this assignment was already completed (same worker and
    /// lease token).
    fn completed_nzb(
        c: &Connection,
        worker_id: &str,
        req: &reborn_protocol::CompleteRequest,
    ) -> Result<Option<String>, StoreError> {
        let done: Option<(String, String)> = c
            .query_row(
                "SELECT a.state, COALESCE(a.completed_nzb_id, j.nzb_id)
                 FROM assignments a JOIN jobs j ON j.id = a.job_id
                 WHERE a.id = ?1 AND a.lease_token_hash = ?2 AND a.worker_id = ?3",
                params![req.assignment_id, hash_token(&req.lease_token), worker_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    ))
                },
            )
            .optional()?;
        Ok(done
            .filter(|(state, _)| state == "completed")
            .map(|(_, nzb_id)| nzb_id))
    }

    /// Like [`Store::complete`]; the flag is `true` only for the call that
    /// actually completed the job (not for an idempotent repeat).
    pub fn complete_once(
        &self,
        worker_id: &str,
        req: &reborn_protocol::CompleteRequest,
        nzb_dir: &Path,
        now: i64,
    ) -> Result<(String, bool), StoreError> {
        let nzb = reborn_nzb::Nzb::parse(req.nzb_xml.as_bytes())
            .map_err(|e| StoreError::Invalid(format!("NZB: {e}")))?;
        if !nzb_matches_completed_files(&nzb, &req.files) {
            return Err(StoreError::Invalid("file list does not match NZB".into()));
        }
        for f in &req.files {
            if f.sha256.len() != 64 || !f.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(StoreError::Invalid("invalid sha256".into()));
            }
            if let Some(sh) = &f.sample_hash
                && (sh.len() != 64 || !sh.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(StoreError::Invalid("invalid sample_hash".into()));
            }
        }
        // Idempotency: already completed by this same assignment? Checked
        // before compressing too, so a worker retrying after a timeout gets
        // its answer at once instead of waiting for another compression.
        {
            let c = self.conn.lock().unwrap();
            if let Some(nzb_id) = Self::completed_nzb(&c, worker_id, req)? {
                return Ok((nzb_id, false));
            }
            Self::check_lease(&c, worker_id, &req.assignment_id, &req.lease_token, now)?;
        }
        // Compressed outside the database lock (0.05 s for the NZB of a
        // 10 GB file, 0.6 s for a 215 GB upload; see `nzb_storage`).
        let stored = crate::nzb_storage::compress(req.nzb_xml.as_bytes())
            .map_err(|e| StoreError::Invalid(format!("storage: {e}")))?;
        let nzb_id = new_id();
        let xml_sha = data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(req.nzb_xml.as_bytes()));
        std::fs::create_dir_all(nzb_dir)
            .map_err(|e| StoreError::Invalid(format!("storage: {e}")))?;
        let path = nzb_dir.join(crate::nzb_storage::file_name(&nzb_id));
        std::fs::write(&path, &stored).map_err(|e| StoreError::Invalid(format!("storage: {e}")))?;
        let result = (|| {
            let mut c = self.conn.lock().unwrap();
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(id) = Self::completed_nzb(&tx, worker_id, req)? {
                return Ok((id, false));
            }
            let job = Self::check_lease(&tx, worker_id, &req.assignment_id, &req.lease_token, now)?;
            tx.execute(
                "INSERT INTO nzbs (id, provenance, state, size, xml_sha256, created_at)
                 VALUES (?1, 'local_generated', 'complete', ?2, ?3, ?4)",
                params![nzb_id, req.nzb_xml.len() as i64, xml_sha, now],
            )?;
            tx.execute(
                "INSERT INTO job_nzbs (nzb_id, job_id) VALUES (?1, ?2)",
                params![nzb_id, job],
            )?;
            enqueue_replica(
                &tx,
                &nzb_id,
                nzb.files.iter().map(|f| f.segments.len()).sum(),
                now.saturating_add(3600),
            )?;
            // The catalog entries take what the job is (set at import), plus any
            // streaming container probe metadata the worker extracted before sanitization.
            let job_has_tmdb: Option<i64> = tx
                .query_row("SELECT tmdb_id FROM jobs WHERE id = ?1", [&job], |r| {
                    r.get(0)
                })
                .optional()?
                .flatten();
            for f in &req.files {
                let safe_media = f.media_info.as_ref().map(sanitize_media_info);
                let safe_path: Vec<String> = f
                    .original_path
                    .iter()
                    .take(8)
                    .map(|p| clip_str(p, 256))
                    .collect();
                let media_json = safe_media.as_ref().and_then(media_json::to_json);
                let path_json = (!safe_path.is_empty())
                    .then(|| serde_json::to_string(&safe_path).ok())
                    .flatten();
                let duration_secs = safe_media
                    .as_ref()
                    .and_then(|m| m.duration_secs)
                    .map(|d| d as i64);
                let (match_source, match_status) = if job_has_tmdb.is_some() {
                    ("csv", "confirmed")
                } else {
                    ("unidentified", "unidentified")
                };
                let sha_lower = f.sha256.to_ascii_lowercase();
                let sample_lower = f.sample_hash.as_deref().map(str::to_ascii_lowercase);
                tx.execute(
                "INSERT INTO catalog_files (nzb_id, original_name, publish_name, size, sha256, sample_hash, provenance,
                    confidence, worker_id, published_at, kind, tmdb_id, season, episode, quality, audio,
                    media_info_json, original_path_json, duration_secs, match_source, match_status)
                 SELECT ?2, ?3, ?4, ?5, ?6, ?7, 'local_generated', 'confirmed', ?8, ?9,
                    kind, tmdb_id, season, episode, quality, audio, ?10, ?11, ?12, ?13, ?14
                 FROM jobs WHERE id = ?1",
                params![
                    job,
                    nzb_id,
                    f.original_name,
                    f.publish_name,
                    f.size as i64,
                    sha_lower,
                    sample_lower,
                    worker_id,
                    now,
                    media_json,
                    path_json,
                    duration_secs,
                    match_source,
                    match_status,
                ],
            )?;
                let catalog_file_id = tx.last_insert_rowid();
                // Backfill sample_hash on legacy catalog rows sharing the exact
                // cryptographic (sha256, size) using the existing `catalog_sha` index.
                if let Some(sh) = &sample_lower {
                    tx.execute(
                        "UPDATE catalog_files SET sample_hash = ?1
                         WHERE sha256 = ?2 AND size = ?3 AND sample_hash IS NULL",
                        params![sh, sha_lower, f.size as i64],
                    )?;
                }
                let detail = f.media_info.as_ref().map(|m| {
                    format!(
                        "{}x{} {} dur={:?}s title={:?}",
                        m.width, m.height, m.video_codec, m.duration_secs, m.container_title
                    )
                });
                tx.execute(
                "INSERT INTO catalog_events (catalog_file_id, nzb_id, event_type, original_name, match_source, detail, created_at)
                 VALUES (?1, ?2, 'registered', ?3, ?4, ?5, ?6)",
                params![
                    catalog_file_id,
                    nzb_id,
                    f.original_name,
                    match_source,
                    detail,
                    now,
                ],
            )?;
            }
            let uploaded_i64 = saturating_i64(req.bytes_uploaded);
            Self::record_upload_sample(
                &self.settings,
                &tx,
                worker_id,
                &req.assignment_id,
                uploaded_i64,
                now,
            )?;
            tx.execute(
                "UPDATE assignments
                 SET state = 'completed',
                     ended_at = ?2,
                     completed_nzb_id = ?3,
                     upload_bps = CASE
                         WHEN last_heartbeat IS NOT NULL AND hb_bytes_uploaded IS NULL THEN upload_bps
                         WHEN ?2 > COALESCE(last_heartbeat, assigned_at)
                              AND ?4 > COALESCE(hb_bytes_uploaded, 0)
                             THEN (?4 - COALESCE(hb_bytes_uploaded, 0)) / (?2 - COALESCE(last_heartbeat, assigned_at))
                         ELSE upload_bps END,
                     hb_bytes_uploaded = ?4
                 WHERE id = ?1",
                params![req.assignment_id, now, nzb_id, uploaded_i64],
            )?;
            let completed_bps: i64 = tx.query_row(
                "SELECT upload_bps FROM assignments WHERE id = ?1",
                [&req.assignment_id],
                |r| r.get(0),
            )?;
            // Display title: the main (largest) file, unless a heartbeat set one.
            let title = req
                .files
                .iter()
                .max_by_key(|f| f.size)
                .and_then(|f| clean_title(&f.original_name));
            tx.execute(
            "UPDATE jobs SET state = 'completed', nzb_id = ?2, completed_at = ?3, updated_at = ?3,
                source_id = COALESCE(?4, source_id), bytes_confirmed = bytes_total,
                title = COALESCE(title, ?5) WHERE id = ?1",
            params![job, nzb_id, now, req.source_id, title],
        )?;
            tx.execute(
            "UPDATE workers SET jobs_completed = jobs_completed + 1, bytes_downloaded = bytes_downloaded + ?2,
                bytes_uploaded = bytes_uploaded + ?3, status = 'available',
                last_upload_bps = CASE WHEN ?4 > 0 THEN ?4 ELSE last_upload_bps END,
                last_upload_bps_at = CASE WHEN ?4 > 0 THEN ?5 ELSE last_upload_bps_at END
             WHERE id = ?1",
            params![
                worker_id,
                req.bytes_downloaded as i64,
                req.bytes_uploaded as i64,
                completed_bps,
                now,
            ],
        )?;
            Self::event(
                &tx,
                now,
                Some(&job),
                Some(worker_id),
                "completed",
                Some(&nzb_id),
            );
            tx.commit()?;
            Ok((nzb_id, true))
        })();
        if !matches!(&result, Ok((_, true))) {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    pub fn fail(
        &self,
        worker_id: &str,
        req: &reborn_protocol::FailRequest,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let job = Self::check_lease(&tx, worker_id, &req.assignment_id, &req.lease_token, now)?;
        if req.release {
            // A prepared job handed back before it started (worker stopping,
            // pausing or updating): requeue it and give back the attempt the
            // claim spent, so shutdowns never exhaust a job's budget.
            tx.execute(
                "UPDATE assignments SET state = 'released', ended_at = ?2 WHERE id = ?1",
                params![req.assignment_id, now],
            )?;
            tx.execute(
                "UPDATE jobs SET attempts = MAX(attempts - 1, 0),
                    state = CASE WHEN attempts - 1 <= 0 THEN 'pending' ELSE 'retrying' END,
                    worker_id = NULL, updated_at = ?2
                 WHERE id = ?1 AND state IN ('assigned','running')",
                params![job, now],
            )?;
            Self::event(&tx, now, Some(&job), Some(worker_id), "released", None);
            tx.commit()?;
            return Ok(());
        }
        let err = reborn_core::redact(&req.error)
            .chars()
            .take(500)
            .collect::<String>();
        tx.execute(
            "UPDATE assignments SET state = 'failed', ended_at = ?2 WHERE id = ?1",
            params![req.assignment_id, now],
        )?;
        if req.source_banned {
            // AllDebrid refused the worker's hoster account: the link was
            // never really checked. The account gets no hoster jobs for a
            // while (see `source_blocks`) and the job goes back with its
            // attempt. If it is suspended, its "link down" reports stop
            // counting towards giving a link up (they stay until retention
            // removes them: deleting them here would scan the whole table).
            let stored: Option<String> = tx
                .query_row(
                    "SELECT source_account FROM workers WHERE id = ?1",
                    [worker_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let account = account_key(
                req.source_account.as_deref().or(stored.as_deref()),
                worker_id,
            );
            source_blocks::block(&tx, &account, worker_id, &err, now)?;
            tx.execute(
                "UPDATE jobs SET attempts = MAX(attempts - 1, 0),
                    state = CASE WHEN attempts - 1 <= 0 THEN 'pending' ELSE 'retrying' END,
                    last_error = ?3, worker_id = NULL, updated_at = ?2, not_before = 0
                 WHERE id = ?1 AND state IN ('assigned','running')",
                params![job, now, err],
            )?;
            Self::event(
                &tx,
                now,
                Some(&job),
                Some(worker_id),
                "source_banned",
                Some(&format!("{account}: {err}")),
            );
            tx.commit()?;
            tracing::warn!(worker = %worker_id, %account, reason = %err, "hoster account refused: no hoster jobs for it for a while");
            return Ok(());
        }
        // A worker-reported delay marks a hoster link reported down. Each
        // report is recorded per account (anonymous fingerprint): the link is
        // re-checked later by a different account, and given up once
        // `UNAVAILABLE_CONFIRMATIONS` different accounts agree.
        let mut delay = req.retry_after_secs.map(|s| s.min(MAX_RETRY_AFTER_SECS));
        let mut confirmed_down = false;
        if delay.is_some() && req.retryable {
            let stored: Option<String> = tx
                .query_row(
                    "SELECT source_account FROM workers WHERE id = ?1",
                    [worker_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let account = account_key(
                req.source_account.as_deref().or(stored.as_deref()),
                worker_id,
            );
            // A new account on a new worker checks for free: only re-checks
            // (or one worker rotating fingerprints) spend attempts.
            let fresh: bool = tx.query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM job_unavailable_reports
                    WHERE job_id = ?1 AND (account = ?2 OR worker_id = ?3))",
                params![job, account, worker_id],
                |r| r.get(0),
            )?;
            if fresh {
                tx.execute(
                    "UPDATE jobs SET attempts = MAX(attempts - 1, 0) WHERE id = ?1",
                    [&job],
                )?;
            }
            tx.execute(
                "INSERT INTO job_unavailable_reports (job_id, account, worker_id, reported_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (job_id, account, worker_id) DO UPDATE
                 SET reported_at = excluded.reported_at",
                params![job, account, worker_id, now],
            )?;
            let (accounts, workers) = source_blocks::down_reports(&tx, &job)?;
            // The fingerprint is the worker's word: a single enrolled worker
            // (e.g. after rotating its key) never gives a link up alone.
            confirmed_down = accounts as i64 >= UNAVAILABLE_CONFIRMATIONS && workers >= 2;
            delay = Some(UNAVAILABLE_RECHECK_SECS);
        }
        let err = if confirmed_down {
            format!("{LINK_UNAVAILABLE_ERROR} (last: {err})")
                .chars()
                .take(500)
                .collect()
        } else {
            err
        };
        let not_before = delay.map_or(0, |s| now + s as i64);
        tx.execute(
            "UPDATE jobs SET state = CASE
                    WHEN NOT ?2 OR attempts >= max_attempts OR ?5 THEN 'failed'
                    ELSE 'retrying' END,
                last_error = ?3, worker_id = NULL, updated_at = ?4,
                not_before = CASE
                    WHEN ?2 AND attempts < max_attempts AND NOT ?5 THEN ?6
                    ELSE 0 END
             WHERE id = ?1",
            params![job, req.retryable, err, now, confirmed_down, not_before],
        )?;
        tx.execute(
            "UPDATE workers SET jobs_failed = jobs_failed + 1 WHERE id = ?1",
            [worker_id],
        )?;
        Self::event(&tx, now, Some(&job), Some(worker_id), "failed", Some(&err));
        tx.commit()?;
        Ok(())
    }

    /// Expires leases past their deadline and requeues their jobs (or fails
    /// them when out of attempts). Returns the number of expired leases.
    pub fn reap_expired(&self, now: i64) -> Result<usize, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let expired: Vec<(String, String)> = {
            let mut st = tx.prepare(
                "SELECT id, job_id FROM assignments WHERE state = 'active' AND expires_at <= ?1",
            )?;
            st.query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?
        };
        for (a, job) in &expired {
            tx.execute(
                "UPDATE assignments SET state = 'expired', ended_at = ?2 WHERE id = ?1",
                params![a, now],
            )?;
            tx.execute(
                "UPDATE jobs SET state = CASE WHEN attempts < max_attempts THEN 'retrying' ELSE 'failed' END,
                    last_error = 'lease expired (worker stopped responding)', worker_id = NULL, updated_at = ?2
                 WHERE id = ?1 AND state IN ('assigned','running')",
                params![job, now],
            )?;
            Self::event(&tx, now, Some(job), None, "lease_expired", Some(a));
        }
        tx.commit()?;
        Ok(expired.len())
    }

    // ───────────── NZB / catalog / stats ─────────────

    pub fn nzb_path(&self, nzb_dir: &Path, id: &str) -> Result<std::path::PathBuf, StoreError> {
        let c = self.read();
        let exists: Option<String> = c
            .query_row("SELECT id FROM nzbs WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        let id = exists.ok_or(StoreError::NotFound)?;
        drop(c);
        // ids are generated by us ([a-z2-7]); never derived from user input.
        Ok(crate::nzb_storage::stored_path(nzb_dir, &id))
    }

    /// Imports an NZB that was not generated by our workers. `provenance` is
    /// `manual_import` or `indexer`; `confidence` starts as `unverified` (or
    /// `probable` after evaluation) and only becomes `confirmed` through a
    /// verification or an explicit admin review.
    pub fn import_nzb(
        &self,
        xml: &str,
        provenance: &str,
        indexer: Option<&str>,
        confidence: &str,
        nzb_dir: &Path,
        now: i64,
    ) -> Result<String, StoreError> {
        if !["manual_import", "indexer"].contains(&provenance)
            || !["unverified", "probable"].contains(&confidence)
        {
            return Err(StoreError::Invalid("invalid provenance/confidence".into()));
        }
        let nzb = reborn_nzb::Nzb::parse(xml.as_bytes())
            .map_err(|e| StoreError::Invalid(format!("NZB: {e}")))?;
        let id = new_id();
        let stored = crate::nzb_storage::compress(xml.as_bytes())
            .map_err(|e| StoreError::Invalid(format!("storage: {e}")))?;
        std::fs::create_dir_all(nzb_dir).map_err(|e| StoreError::Invalid(e.to_string()))?;
        std::fs::write(nzb_dir.join(crate::nzb_storage::file_name(&id)), stored)
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO nzbs (id, provenance, state, indexer, size, xml_sha256, created_at) VALUES (?1, ?2, 'complete', ?3, ?4, ?5, ?6)",
            params![id, provenance, indexer, xml.len() as i64, data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(xml.as_bytes())), now],
        )?;
        enqueue_replica(
            &tx,
            &id,
            nzb.files.iter().map(|f| f.segments.len()).sum(),
            now.saturating_add(3600),
        )?;
        for f in &nzb.files {
            let name = f
                .subject
                .split('"')
                .nth(1)
                .unwrap_or(&f.subject)
                .to_string();
            tx.execute(
                "INSERT INTO catalog_files (nzb_id, original_name, publish_name, size, provenance, confidence, published_at)
                 VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6)",
                params![id, name, f.segments.iter().map(|s| s.bytes).sum::<u64>() as i64, provenance, confidence, now],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// What referenced an NZB from the queue and history files, which
    /// SQLite cannot cascade across files: its replica checking (rounds,
    /// shards and tasks go with `replica_checks`), its reports, the receipt
    /// of a manual upload, and the external fetch that produced it (kept,
    /// unlinked).
    fn delete_nzb_dependants(tx: &Connection, nzb_id: &str) -> Result<(), StoreError> {
        tx.execute("DELETE FROM replica_reports WHERE nzb_id = ?1", [nzb_id])?;
        tx.execute("DELETE FROM replica_checks WHERE nzb_id = ?1", [nzb_id])?;
        tx.execute("DELETE FROM nzb_replicas WHERE nzb_id = ?1", [nzb_id])?;
        tx.execute("DELETE FROM local_publications WHERE nzb_id = ?1", [nzb_id])?;
        tx.execute("DELETE FROM job_nzbs WHERE nzb_id = ?1", [nzb_id])?;
        tx.execute(
            "UPDATE external_nzb_jobs SET nzb_id = NULL WHERE nzb_id = ?1",
            [nzb_id],
        )?;
        Ok(())
    }

    /// Removes a catalog entry (e.g. a bad upload). When it was the last entry
    /// of its NZB, the NZB record goes too and the jobs that pointed to it are
    /// marked failed so they can be retried. Returns the id of the removed NZB,
    /// whose file the caller deletes.
    pub fn delete_catalog(&self, id: i64, now: i64) -> Result<Option<String>, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let removed = Self::delete_catalog_tx(&tx, id, now)?;
        tx.commit()?;
        Ok(removed)
    }

    /// [`Store::delete_catalog`] inside the caller's transaction.
    fn delete_catalog_tx(
        tx: &rusqlite::Transaction<'_>,
        id: i64,
        now: i64,
    ) -> Result<Option<String>, StoreError> {
        let (nzb_id, name): (String, String) = tx
            .query_row(
                "SELECT nzb_id, original_name FROM catalog_files WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        // The audit trail is in history.db, out of reach of the foreign key
        // that used to clear it.
        tx.execute(
            "UPDATE catalog_events SET catalog_file_id = NULL WHERE catalog_file_id = ?1",
            [id],
        )?;
        tx.execute("DELETE FROM catalog_files WHERE id = ?1", [id])?;
        let left: i64 = tx.query_row(
            "SELECT COUNT(*) FROM catalog_files WHERE nzb_id = ?1",
            [&nzb_id],
            |r| r.get(0),
        )?;
        let removed = if left == 0 {
            tx.execute(
                "UPDATE jobs SET state = 'failed', nzb_id = NULL, last_error = 'removed from catalog',
                    completed_at = NULL, updated_at = ?2
                 WHERE nzb_id = ?1 AND state IN ('completed','reused')",
                params![nzb_id, now],
            )?;
            Self::delete_nzb_dependants(tx, &nzb_id)?;
            tx.execute("DELETE FROM nzbs WHERE id = ?1", [&nzb_id])?;
            Some(nzb_id)
        } else {
            None
        };
        Self::event(tx, now, None, None, "catalog_deleted", Some(&name));
        Ok(removed)
    }

    pub fn catalog(
        &self,
        search: Option<&str>,
        confidence: Option<&str>,
        limit: i64,
    ) -> Result<Vec<CatalogRow>, StoreError> {
        self.catalog_in(search, confidence, None, limit)
    }

    /// Like [`Store::catalog`], optionally only films or only series.
    pub fn catalog_in(
        &self,
        search: Option<&str>,
        confidence: Option<&str>,
        kind: Option<Kind>,
        limit: i64,
    ) -> Result<Vec<CatalogRow>, StoreError> {
        let c = self.read();
        let trigrams = catalog_search::candidates(&c, search)?;
        let kind = kind.map(Kind::as_str);
        let limit = limit.clamp(1, 1000);
        let mut args: Vec<&dyn rusqlite::ToSql> = vec![&search, &confidence, &limit, &kind];
        let candidates = if let Some(trigrams) = &trigrams {
            args.push(trigrams);
            "AND cf.id IN (
                SELECT rowid FROM cat.catalog_file_search WHERE catalog_file_search MATCH ?5
                UNION SELECT id FROM cat.catalog_files WHERE sha256 = ?1
            )"
        } else {
            ""
        };
        let mut st = c.prepare(&format!(
            "SELECT {CATALOG_COLUMNS}
             FROM catalog_files cf WHERE (?1 IS NULL OR original_name LIKE '%' || ?1 || '%' OR normalized_name LIKE '%' || ?1 || '%' OR sha256 = ?1)
               AND (?2 IS NULL OR confidence = ?2) AND (?4 IS NULL OR kind = ?4)
               {candidates}
             ORDER BY published_at DESC, cf.id DESC LIMIT ?3"
        ))?;
        let rows = st.query_map(args.as_slice(), catalog_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Persistent audit events for the catalog (all entries or filtered by `catalog_file_id`).
    pub fn catalog_events(
        &self,
        catalog_file_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<CatalogEventRow>, StoreError> {
        let c = self.read();
        // While the old audit table is still being moved to history.db (see
        // `slim`), events live in both.
        let from = if slim::old_events_left(&c)? {
            format!(
                "(SELECT {cols} FROM catalog_events UNION SELECT {cols} FROM cat.catalog_events_old)",
                cols = slim::EVENT_COLUMNS
            )
        } else {
            "catalog_events".to_string()
        };
        let mut st = c.prepare(&format!(
            "SELECT id, catalog_file_id, nzb_id, event_type, original_name, normalized_name, match_source, detail, created_at
             FROM {from}
             WHERE (?1 IS NULL OR catalog_file_id = ?1)
             ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![catalog_file_id, limit.clamp(1, 500)], |r| {
            Ok(CatalogEventRow {
                id: r.get(0)?,
                catalog_file_id: r.get(1)?,
                nzb_id: r.get(2)?,
                event_type: r.get(3)?,
                original_name: r.get(4)?,
                normalized_name: r.get(5)?,
                match_source: r.get(6)?,
                detail: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Catalog entries that either lack `tmdb_id` (not yet checked) or have a
    /// `tmdb_id` whose Palantir `normalized_name` has not been computed yet.
    pub fn catalog_needing_normalization(
        &self,
        limit: usize,
    ) -> Result<Vec<CatalogPendingItem>, StoreError> {
        let c = self.read();
        let now = crate::api::now();
        let mut st = c.prepare(
            "SELECT cf.id, cf.nzb_id, cf.original_name, cf.original_path_json, cf.size, cf.kind, cf.tmdb_id,
                cf.season, cf.episode, cf.quality, cf.audio, cf.media_info_json, cf.match_source, cf.normalized_name,
                cf.tvdb_id
             FROM catalog_files cf
             LEFT JOIN tmdb_meta tm ON tm.kind = cf.kind AND tm.tmdb_id = cf.tmdb_id
             WHERE cf.normalized_name IS NULL
               AND cf.match_status NOT IN ('needs_review', 'skipped')
               AND COALESCE(cf.match_source, '') NOT IN ('unidentified_checked', 'skipped_non_video')
               -- published by its TVDB id because TMDB has no such title, or
               -- approved by a moderator: asked again only from the panel
               AND NOT (cf.tmdb_id IS NULL AND cf.tvdb_id IS NOT NULL AND cf.match_source IN ('tvdbid_tag', 'manual'))
               AND (cf.tmdb_id IS NULL OR tm.status IS NULL OR tm.status = 'ok'
                    OR (tm.status = 'error' AND COALESCE(tm.retry_at, 0) <= ?2))
             ORDER BY cf.id DESC LIMIT ?1",
        )?;
        let rows = st.query_map(params![limit as i64, now], Self::pending_item_from_row)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn catalog_pending_item(&self, id: i64) -> Result<Option<CatalogPendingItem>, StoreError> {
        let c = self.read();
        c.query_row(
            "SELECT id, nzb_id, original_name, original_path_json, size, kind, tmdb_id, season, episode,
                quality, audio, media_info_json, match_source, normalized_name, tvdb_id
             FROM catalog_files WHERE id = ?1",
            [id],
            Self::pending_item_from_row,
        )
        .optional()
        .map_err(Into::into)
    }

    fn pending_item_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CatalogPendingItem> {
        let path_json: Option<String> = r.get(3)?;
        let media_json: Option<String> = r.get(11)?;
        Ok(CatalogPendingItem {
            id: r.get(0)?,
            nzb_id: r.get(1)?,
            original_name: r.get(2)?,
            original_path: path_json
                .as_deref()
                .and_then(|j| serde_json::from_str(j).ok())
                .unwrap_or_default(),
            size: r.get::<_, i64>(4)?.max(0) as u64,
            kind: kind_at(r, 5)?,
            tmdb_id: r.get(6)?,
            season: r.get(7)?,
            episode: r.get(8)?,
            quality: r.get(9)?,
            audio: r.get(10)?,
            media_info: media_json
                .as_deref()
                .and_then(|j| serde_json::from_str(j).ok()),
            match_source: r.get(12)?,
            normalized_name: r.get(13)?,
            tvdb_id: r.get(14)?,
        })
    }

    /// Reads cached TMDB title/year/runtime/episode_name from SQLite if `status = 'ok'`.
    pub fn tmdb_cached_info(
        &self,
        kind: Kind,
        tmdb_id: i64,
        season: Option<i64>,
        episode: Option<i64>,
    ) -> Result<Option<CachedTmdbMeta>, StoreError> {
        let c = self.read();
        let row: Option<(String, Option<i32>, Option<i64>)> = c
            .query_row(
                "SELECT title, year, runtime_mins FROM tmdb_meta
                 WHERE kind = ?1 AND tmdb_id = ?2 AND status = 'ok' AND title IS NOT NULL",
                params![kind.as_str(), tmdb_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((title, year, runtime_mins)) = row else {
            return Ok(None);
        };
        let episode_name = if let (Kind::Series, Some(s), Some(e)) = (kind, season, episode) {
            c.query_row(
                "SELECT name FROM tmdb_episode
                 WHERE tmdb_id = ?1 AND season = ?2 AND episode = ?3 AND status = 'ok'",
                params![tmdb_id, s, e],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
        } else {
            None
        };
        Ok(Some(CachedTmdbMeta {
            title,
            year,
            runtime_mins,
            episode_name,
        }))
    }

    /// Fills quality and audio languages read during identification, only
    /// where the entry has none (an uploader's or CSV value is kept).
    pub fn fill_catalog_media(
        &self,
        id: i64,
        quality: Option<&str>,
        audio: Option<&str>,
    ) -> Result<(), StoreError> {
        let quality = quality.map(str::trim).filter(|q| !q.is_empty());
        let audio = audio.map(str::trim).filter(|a| !a.is_empty());
        self.conn.lock().unwrap().execute(
            "UPDATE catalog_files
             SET quality = COALESCE(NULLIF(quality, ''), ?2),
                 audio = COALESCE(NULLIF(audio, ''), ?3)
             WHERE id = ?1",
            params![id, quality, audio],
        )?;
        Ok(())
    }

    /// Persists automatic identification, Palantir `normalized_name`, warnings
    /// and an audit row in `catalog_events`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_catalog_identification(
        &self,
        id: i64,
        kind: Option<Kind>,
        tmdb_id: Option<i64>,
        season: Option<i64>,
        episode: Option<i64>,
        normalized_name: Option<&str>,
        match_source: &str,
        match_status: &str,
        warnings: &[String],
        event_type: &str,
        detail: Option<&str>,
        now: i64,
    ) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let row: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT nzb_id, original_name, match_source FROM catalog_files WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((nzb_id, original_name, current_source)) = row else {
            return Err(StoreError::NotFound);
        };
        // A title from a local upload is not confirmed until a moderator
        // approves it in the panel: every automatic result waits as
        // `needs_review`.
        let local = tx
            .query_row(
                "SELECT 1 FROM local_publications WHERE nzb_id = ?1",
                [&nzb_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        let match_status = if local
            && match_status == MatchStatus::Confirmed.as_str()
            && current_source.as_deref() != Some(MatchSource::Manual.as_str())
        {
            MatchStatus::NeedsReview.as_str()
        } else {
            match_status
        };
        // A moderator's approval keeps the source `manual` across passes.
        let match_source = if current_source.as_deref() == Some(MatchSource::Manual.as_str()) {
            MatchSource::Manual.as_str()
        } else {
            match_source
        };
        let warnings_json = (!warnings.is_empty())
            .then(|| serde_json::to_string(warnings).ok())
            .flatten();
        let clear_se = matches!(kind, Some(Kind::Movie));
        tx.execute(
            "UPDATE catalog_files
             SET kind = COALESCE(?2, kind),
                 tmdb_id = COALESCE(?3, tmdb_id),
                 season = CASE WHEN ?10 THEN NULL ELSE COALESCE(?4, season) END,
                 episode = CASE WHEN ?10 THEN NULL ELSE COALESCE(?5, episode) END,
                 normalized_name = COALESCE(?6, normalized_name),
                 match_source = ?7,
                 match_status = ?8,
                 warnings_json = ?9
             WHERE id = ?1",
            params![
                id,
                kind.map(Kind::as_str),
                tmdb_id,
                season,
                episode,
                normalized_name,
                match_source,
                match_status,
                warnings_json,
                clear_se,
            ],
        )?;
        tx.execute(
            "INSERT INTO catalog_events (catalog_file_id, nzb_id, event_type, original_name, normalized_name, match_source, detail, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                nzb_id,
                event_type,
                original_name,
                normalized_name,
                match_source,
                detail,
                now,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Records the TVDB / IMDb ids found for a catalog entry (a `None`
    /// keeps what is stored).
    pub fn set_catalog_external_ids(
        &self,
        id: i64,
        tvdb_id: Option<i64>,
        imdb_id: Option<&str>,
    ) -> Result<(), StoreError> {
        if tvdb_id.is_none() && imdb_id.is_none() {
            return Ok(());
        }
        let c = self.conn.lock().unwrap();
        c.execute(
            "UPDATE catalog_files SET tvdb_id = COALESCE(?2, tvdb_id), imdb_id = COALESCE(?3, imdb_id)
             WHERE id = ?1",
            params![id, tvdb_id, imdb_id],
        )?;
        Ok(())
    }

    /// Confirmed catalog entry with exactly this SHA-256 and size.
    pub fn find_confirmed(
        &self,
        sha256: &str,
        size: u64,
    ) -> Result<Option<CatalogRow>, StoreError> {
        Ok(self
            .catalog(Some(sha256), Some("confirmed"), 50)?
            .into_iter()
            .find(|r| r.size == size as i64))
    }

    pub fn stats(&self, now: i64, offline_after: i64) -> Result<Stats, StoreError> {
        let c = self.read();
        let q = |sql: &str| -> Result<i64, StoreError> {
            Ok(c.query_row(sql, [], |r| r.get::<_, Option<i64>>(0))?
                .unwrap_or(0))
        };
        let online = format!("revoked = 0 AND last_seen > {}", now - offline_after);
        Ok(Stats {
            workers_registered: q("SELECT COUNT(*) FROM workers WHERE revoked = 0")?,
            workers_connected: q(&format!("SELECT COUNT(*) FROM workers WHERE {online}"))?,
            workers_available: q(&format!(
                "SELECT COUNT(*) FROM workers WHERE {online} AND status = 'available'"
            ))?,
            workers_resting: q(&format!(
                "SELECT COUNT(*) FROM workers WHERE {online} AND status = 'resting'"
            ))?,
            jobs_pending: q("SELECT COUNT(*) FROM jobs WHERE state IN ('pending','retrying')")?,
            jobs_active: q("SELECT COUNT(*) FROM jobs WHERE state IN ('assigned','running')")?,
            jobs_completed: q("SELECT COUNT(*) FROM jobs WHERE state = 'completed'")?,
            jobs_failed: q("SELECT COUNT(*) FROM jobs WHERE state = 'failed'")?,
            jobs_reused: q("SELECT COUNT(*) FROM jobs WHERE state = 'reused'")?,
            files_processed: q(
                "SELECT COUNT(*) FROM catalog_files WHERE provenance = 'local_generated'",
            )?,
            bytes_downloaded: q("SELECT SUM(bytes_downloaded) FROM workers")?,
            bytes_uploaded: q("SELECT SUM(bytes_uploaded) FROM workers")?,
            nzbs_generated: q("SELECT COUNT(*) FROM nzbs WHERE provenance = 'local_generated'")?,
            nzbs_imported: q(
                "SELECT COUNT(*) FROM nzbs WHERE provenance IN ('manual_import','indexer')",
            )?,
            matches_pending_verification: q(
                "SELECT COUNT(*) FROM catalog_files WHERE confidence = 'probable'",
            )?,
            estimated_bytes_saved: q(
                "SELECT SUM(c.size) FROM jobs j JOIN catalog_files c ON c.nzb_id = j.nzb_id WHERE j.state = 'reused'",
            )?,
            queue_paused: c
                .query_row(
                    "SELECT value FROM settings WHERE key = 'queue_paused'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .is_some_and(|v| v == "1"),
        })
    }

    // ───────────── admin sessions ─────────────

    /// What is stored of a session: its token together with the admin password
    /// (`key`, see [`Store::admin_salt`]), so changing the password ends every
    /// session. Without the token it says nothing about the password.
    fn session_hash(token: &str, key: &[u8; 32]) -> String {
        hash_token(&format!("{token}:{}", data_encoding::HEXLOWER.encode(key)))
    }

    /// Salt of the admin password's hash, the same after every restart.
    pub fn admin_salt(&self) -> Result<[u8; 16], StoreError> {
        const KEY: &str = "admin_salt";
        if let Some(salt) = self
            .setting(KEY)?
            .and_then(|v| data_encoding::HEXLOWER.decode(v.as_bytes()).ok())
            .and_then(|v| v.try_into().ok())
        {
            return Ok(salt);
        }
        let salt = reborn_core::ids::random_bytes::<16>();
        self.set_setting(KEY, Some(&data_encoding::HEXLOWER.encode(&salt)))?;
        Ok(salt)
    }

    pub fn create_session(
        &self,
        key: &[u8; 32],
        ttl: i64,
        now: i64,
    ) -> Result<(String, String), StoreError> {
        let token = random_token();
        let csrf = random_token();
        self.conn.lock().unwrap().execute(
            "INSERT INTO admin_sessions (token_hash, csrf, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![Self::session_hash(&token, key), csrf, now, now + ttl],
        )?;
        Ok((token, csrf))
    }

    /// A valid session lasts `ttl` from now.
    pub fn renew_session(
        &self,
        token: &str,
        key: &[u8; 32],
        ttl: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        self.conn.lock().unwrap().execute(
            "UPDATE admin_sessions SET expires_at = ?3 WHERE token_hash = ?1 AND expires_at > ?2",
            params![Self::session_hash(token, key), now, now + ttl],
        )?;
        Ok(())
    }

    /// Returns the CSRF token of a valid session.
    pub fn session_csrf(
        &self,
        token: &str,
        key: &[u8; 32],
        now: i64,
    ) -> Result<String, StoreError> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT csrf FROM admin_sessions WHERE token_hash = ?1 AND expires_at > ?2",
                params![Self::session_hash(token, key), now],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::Unauthorized)
    }

    pub fn delete_session(&self, token: &str, key: &[u8; 32]) -> Result<(), StoreError> {
        self.conn.lock().unwrap().execute(
            "DELETE FROM admin_sessions WHERE token_hash = ?1",
            [Self::session_hash(token, key)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod claim_capability_tests {
    use super::*;

    #[test]
    fn legacy_claim_skips_nzbindex_sources_but_capable_claim_can_take_them() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let token = store.create_enrollment_token("test", 3600, 100).unwrap();
        let (worker, _) = store
            .register_worker(&token, "worker", "test", "0.1", 100)
            .unwrap();
        let nzb_link = "https://nzbindex.com/download/123e4567-e89b-12d3-a456-426614174000.nzb";
        store
            .import_links(&format!("{nzb_link}\nhttps://example.com/older"), 0, 100)
            .unwrap();

        let ordinary = store.claim(&worker, 100).unwrap().unwrap().assignment;
        assert_eq!(ordinary.link, "https://example.com/older");

        let (capable_worker, _) = store
            .register_worker(
                &store.create_enrollment_token("capable", 3600, 100).unwrap(),
                "capable",
                "test",
                "0.1",
                100,
            )
            .unwrap();
        let capable = store
            .claim_with_nzb_source(&capable_worker, 100, true)
            .unwrap()
            .unwrap()
            .assignment;
        assert_eq!(capable.link, nzb_link);
    }

    /// Workers report nothing when they become available again, so a claim
    /// must clear a stale "paused" even when no job is handed out.
    #[test]
    fn claim_marks_a_paused_worker_available() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let token = store.create_enrollment_token("test", 3600, 100).unwrap();
        let (worker, _) = store
            .register_worker(&token, "worker", "test", "0.1", 100)
            .unwrap();
        let status = |s: &Store| {
            let w = s.list_workers(200, 3600).unwrap();
            let w = w.into_iter().find(|w| w.id == worker).unwrap();
            (w.status, w.status_detail)
        };
        store
            .set_worker_status(&worker, "paused", Some("worker stopped"), 100)
            .unwrap();
        store.set_queue_paused(true).unwrap();
        assert!(store.claim(&worker, 110).unwrap().is_none());
        assert_eq!(status(&store), ("available".into(), None));

        store.set_queue_paused(false).unwrap();
        store.import_links("https://example.com/a", 0, 120).unwrap();
        let first = store.claim(&worker, 130).unwrap().unwrap().assignment;
        assert_eq!(status(&store).0, "transferring");
        // A claim while the job is still leased no longer returns Empty: the
        // worker is resuming after a restart, so the same assignment is
        // re-issued with a rotated lease token and "transferring" is kept.
        let resumed = store.claim(&worker, 140).unwrap().unwrap().assignment;
        assert_eq!(resumed.job_id, first.job_id);
        assert_eq!(resumed.assignment_id, first.assignment_id);
        assert_ne!(resumed.lease_token, first.lease_token);
        assert_eq!(status(&store).0, "transferring");
    }

    /// A worker with only a Usenet source (no AllDebrid) must never get a
    /// hoster link, and one with nothing usable gets nothing.
    #[test]
    fn usenet_only_workers_never_get_hoster_links() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let nzb_link = "https://nzbindex.com/download/123e4567-e89b-12d3-a456-426614174000.nzb";
        store
            .import_links(&format!("https://example.com/first\n{nzb_link}"), 0, 100)
            .unwrap();
        let worker = |name: &str| {
            store
                .register_worker(
                    &store.create_enrollment_token(name, 3600, 100).unwrap(),
                    name,
                    "test",
                    "0.1",
                    100,
                )
                .unwrap()
                .0
        };
        let nothing = worker("nothing");
        assert!(
            store
                .claim_with_sources(&nothing, 100, false, false)
                .unwrap()
                .is_none()
        );
        let usenet = worker("usenet");
        let got = store
            .claim_with_sources(&usenet, 100, true, false)
            .unwrap()
            .unwrap()
            .assignment;
        assert_eq!(got.link, nzb_link);
        let another = worker("another");
        assert!(
            store
                .claim_with_sources(&another, 100, true, false)
                .unwrap()
                .is_none(),
            "only the hoster link is left"
        );
    }
}

#[cfg(test)]
mod local_publication_tests {
    use super::*;

    fn setup() -> (Store, String) {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let enrollment = store.create_enrollment_token("local", 3600, 100).unwrap();
        let (worker, _) = store
            .register_worker(&enrollment, "local", "test", "0.1", 100)
            .unwrap();
        (store, worker)
    }

    fn request(job_id: &str) -> reborn_protocol::LocalPublicationRequest {
        reborn_protocol::LocalPublicationRequest {
            title: "Local title".into(),
            metadata: Some(reborn_protocol::LocalMediaMetadata { kind: reborn_protocol::LocalMediaKind::Movie, tmdb_id: Some(42), tvdb_id: None, season: None, episodes: vec![], audio_languages: vec![], quality: None }),
            nzb_xml: "<nzb><file subject=\"&quot;movie.mkv&quot; yEnc\"><groups><group>alt.test</group></groups><segments><segment bytes=\"10\" number=\"1\">m@example.test</segment></segments></file></nzb>".into(),
            manifest: reborn_protocol::LocalPublicationManifest {
                format: "reborn-manifest/1".into(), job_id: job_id.into(), created_at: 100,
                files: vec![reborn_protocol::LocalPublicationFile { publish_name: "movie.mkv".into(), original_name: "Movie.mkv".into(), path: vec!["source".into(), "Movie.mkv".into()], size: 10, sha256: "a".repeat(64), sample_hash: Some("b".repeat(64)), media_info: None }],
            },
            confidence: reborn_protocol::LocalPublicationConfidence::Unverified,
        }
    }

    /// The admin catalog can tell who published a local upload.
    #[test]
    fn local_publication_names_its_uploader() {
        let (store, worker) = setup();
        let dir = tempfile::tempdir().unwrap();
        store
            .publish_local(&worker, &request("who-job"), dir.path(), 101)
            .unwrap();
        let (rows, _) = store
            .catalog_titles(&CatalogFilter::default(), 10, 0)
            .unwrap();
        assert_eq!(rows[0].worker_id.as_deref(), Some(worker.as_str()));
        store.set_worker_nick(&worker, Some("Ana")).unwrap();
        let ids = vec![worker.clone(), worker.clone(), "unknown".to_string()];
        let who = store.worker_identities(&ids).unwrap();
        assert_eq!(who.len(), 1);
        let w = &who[&worker];
        assert_eq!(
            (
                w.name.as_str(),
                w.nick.as_deref(),
                w.invite.as_deref(),
                w.revoked
            ),
            ("local", Some("Ana"), Some("local"), false)
        );
        store.revoke_worker(&worker, 200).unwrap();
        assert!(store.worker_identities(&ids).unwrap()[&worker].revoked);
    }

    #[test]
    fn local_publication_is_unverified_and_idempotent() {
        let (store, worker) = setup();
        let dir = tempfile::tempdir().unwrap();
        let req = request("local-job");
        store.publish_local(&worker, &req, dir.path(), 101).unwrap();
        let mut replay = req.clone();
        replay.manifest.created_at += 1;
        store
            .publish_local(&worker, &replay, dir.path(), 102)
            .unwrap();
        replay.nzb_xml.push(' ');
        assert!(matches!(
            store.publish_local(&worker, &replay, dir.path(), 103),
            Err(StoreError::Conflict)
        ));
        let c = store.conn.lock().unwrap();
        let (publications, files, confidence, state): (i64, i64, String, String) = c.query_row(
            "SELECT (SELECT COUNT(*) FROM local_publications),(SELECT COUNT(*) FROM catalog_files), (SELECT confidence FROM catalog_files LIMIT 1),(SELECT state FROM nzbs LIMIT 1)", [],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
        ).unwrap();
        assert_eq!(
            (publications, files, confidence.as_str(), state.as_str()),
            (1, 1, "unverified", "complete")
        );
        // counted once for the ranking, like a «Colaborar» job: the NZB's
        // posted bytes (10) and one job, not again on the replay
        let (bytes, jobs): (i64, i64) = c
            .query_row(
                "SELECT bytes_uploaded, jobs_completed FROM workers WHERE id = ?1",
                [&worker],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((bytes, jobs), (10, 1));
    }

    /// Episode 1 as one TMDB entry or another; the same file each time, but
    /// uploaded again (other article names, so another NZB).
    fn episode(tmdb_id: u64, name: &str, upload: &str) -> reborn_protocol::LocalPublicationRequest {
        let mut req = request("episode-job");
        req.title = format!("Show [tmdbid={tmdb_id}] - {name}");
        req.metadata = Some(reborn_protocol::LocalMediaMetadata {
            kind: reborn_protocol::LocalMediaKind::Tv,
            tmdb_id: Some(tmdb_id),
            tvdb_id: None,
            season: Some(1),
            episodes: vec![1],
            audio_languages: vec!["spa".into()],
            quality: Some("1080p".into()),
        });
        req.nzb_xml = req.nzb_xml.replace("movie.mkv", &format!("{upload}.mkv"));
        req.nzb_xml = req
            .nzb_xml
            .replace("m@example.test", &format!("{upload}@example.test"));
        let file = &mut req.manifest.files[0];
        file.publish_name = format!("{upload}.mkv");
        file.original_name = format!("{name}.mkv");
        file.path = vec![format!("Show [tmdbid={tmdb_id}]"), "Temporada 1".into()];
        req
    }

    /// Adding the same file again under the right title corrects the entry
    /// already published: it used to be refused, whatever the retries.
    #[test]
    fn uploader_corrects_the_identity_of_an_upload() {
        let (store, worker) = setup();
        let dir = tempfile::tempdir().unwrap();
        let wrong = episode(328552, "01x01 - Wrong", "first");
        let right = episode(329424, "01x01 - Right", "second");
        store
            .publish_local(&worker, &wrong, dir.path(), 101)
            .unwrap();
        let before = store.catalog(None, None, 10).unwrap().remove(0);
        store
            .apply_catalog_identification(
                before.id,
                None,
                None,
                None,
                None,
                Some("01x01 - Wrong.mkv"),
                "local",
                "confirmed",
                &[],
                "normalized",
                None,
                102,
            )
            .unwrap();
        // the correction, and the same request again (a lost answer)
        for now in [103, 104] {
            store
                .publish_local(&worker, &right, dir.path(), now)
                .unwrap();
        }

        let rows = store.catalog(None, None, 10).unwrap();
        assert_eq!(rows.len(), 1, "corrected, not published twice");
        let row = &rows[0];
        assert_eq!((row.id, &row.nzb_id), (before.id, &before.nzb_id));
        assert_eq!(row.original_name, "01x01 - Right.mkv");
        assert_eq!(
            (row.tmdb_id, row.season, row.episode),
            (Some(329424), Some(1), Some(1))
        );
        // named again with the new entry, like a new publication
        let pending = store.catalog_needing_normalization(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].original_path[0], "Show [tmdbid=329424]");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "the first NZB stays, the second is not stored"
        );

        let c = store.conn.lock().unwrap();
        let (title, manifest, jobs, corrections): (String, String, i64, i64) = c
            .query_row(
                "SELECT p.title, p.manifest_json,
                        (SELECT jobs_completed FROM workers WHERE id = p.worker_id),
                        (SELECT COUNT(*) FROM catalog_events WHERE event_type = 'uploader_correction')
                 FROM local_publications p",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(title, right.title);
        assert_eq!((jobs, corrections), (1, 1));
        // the manifest keeps the names of the articles that were kept
        let manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        let file = &manifest[0]["files"][0];
        assert_eq!(file["publish_name"], "first.mkv");
        assert_eq!(file["original_name"], "01x01 - Right.mkv");
        assert_eq!(manifest[1]["tmdb_id"], 329424);
    }

    /// Only the same content can be corrected.
    #[test]
    fn other_content_under_the_same_job_is_still_a_conflict() {
        let (store, worker) = setup();
        let dir = tempfile::tempdir().unwrap();
        store
            .publish_local(&worker, &episode(328552, "01x01", "first"), dir.path(), 101)
            .unwrap();
        let mut other = episode(329424, "01x01", "second");
        other.manifest.files[0].sha256 = "c".repeat(64);
        assert!(matches!(
            store.publish_local(&worker, &other, dir.path(), 102),
            Err(StoreError::Conflict)
        ));
        let mut unidentified = episode(329424, "01x01", "second");
        unidentified.metadata = None;
        assert!(matches!(
            store.publish_local(&worker, &unidentified, dir.path(), 103),
            Err(StoreError::Conflict)
        ));
        let row = store.catalog(None, None, 10).unwrap().remove(0);
        assert_eq!(row.tmdb_id, Some(328552));
    }

    /// A correction made in the panel is not undone by the uploader.
    #[test]
    fn uploader_does_not_override_the_panel() {
        let (store, worker) = setup();
        let dir = tempfile::tempdir().unwrap();
        store
            .publish_local(&worker, &episode(328552, "01x01", "first"), dir.path(), 101)
            .unwrap();
        let id = store.catalog(None, None, 10).unwrap()[0].id;
        store
            .set_catalog_meta(
                id,
                MediaMeta {
                    kind: Kind::Series,
                    tmdb_id: 555,
                    season: Some(1),
                    episode: Some(1),
                    quality: "1080p".into(),
                    audio: "spa".into(),
                },
            )
            .unwrap();
        store
            .publish_local(
                &worker,
                &episode(329424, "01x01", "second"),
                dir.path(),
                102,
            )
            .unwrap();
        let row = store.catalog(None, None, 10).unwrap().remove(0);
        assert_eq!(row.tmdb_id, Some(555));
        assert_eq!(row.original_name, "01x01.mkv");
    }

    /// Season packs: every file is matched by its content, in any order.
    #[test]
    fn uploader_corrects_every_file_of_an_upload() {
        let (store, worker) = setup();
        let dir = tempfile::tempdir().unwrap();
        let pack = |tmdb_id: u64, upload: &str, order: [usize; 2]| {
            let mut req = episode(tmdb_id, "pack", upload);
            let file = req.manifest.files.remove(0);
            for n in order {
                let mut f = file.clone();
                f.publish_name = format!("{upload}{n}.mkv");
                f.original_name = format!("{tmdb_id} part {n}.mkv");
                f.sha256 = n.to_string().repeat(64);
                req.manifest.files.push(f);
            }
            req.nzb_xml = order
                .iter()
                .fold(String::from("<nzb>"), |xml, n| {
                    xml + &format!("<file subject=\"&quot;{upload}{n}.mkv&quot; yEnc\"><groups><group>alt.test</group></groups><segments><segment bytes=\"10\" number=\"1\">{upload}{n}@example.test</segment></segments></file>")
                })
                + "</nzb>";
            req
        };
        store
            .publish_local(&worker, &pack(1, "a", [1, 2]), dir.path(), 101)
            .unwrap();
        store
            .publish_local(&worker, &pack(2, "b", [2, 1]), dir.path(), 102)
            .unwrap();
        let c = store.conn.lock().unwrap();
        let rows: Vec<(String, String, i64)> = c
            .prepare("SELECT publish_name, original_name, tmdb_id FROM catalog_files ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("a1.mkv".into(), "2 part 1.mkv".into(), 2),
                ("a2.mkv".into(), "2 part 2.mkv".into(), 2),
            ]
        );
    }

    /// What the uploader confirmed (languages, quality) and what the worker
    /// read from the file are stored with the entry.
    #[test]
    fn local_publication_keeps_reported_media() {
        let (store, worker) = setup();
        let dir = tempfile::tempdir().unwrap();
        let mut req = request("media-job");
        let meta = req.metadata.as_mut().unwrap();
        meta.audio_languages = vec!["SPA".into(), "eng".into(), "x;y".into()];
        meta.quality = Some("4k".into());
        req.manifest.files[0].media_info = Some(reborn_protocol::FileMediaInfo {
            width: 3840,
            height: 2160,
            video_codec: "h265".into(),
            hdr_format: "HDR10".into(),
            audio: vec![reborn_protocol::AudioStreamInfo {
                codec: "EAC3".into(),
                channels: 6,
                language: "spa".into(),
            }],
            subtitles: vec![],
            duration_secs: Some(5400),
            container_title: String::new(),
            container_ext: "mkv".into(),
        });
        store.publish_local(&worker, &req, dir.path(), 101).unwrap();
        let row = &store.catalog(None, None, 10).unwrap()[0];
        assert_eq!(row.audio.as_deref(), Some("spa,eng"));
        assert_eq!(row.quality.as_deref(), Some("4k"));
        assert_eq!(row.duration_secs, Some(5400));
        assert_eq!(row.media_info.as_ref().map(|m| m.width), Some(3840));
    }

    #[test]
    fn local_duplicate_check_is_read_only() {
        let (store, worker) = setup();
        let dir = tempfile::tempdir().unwrap();
        store
            .publish_local(&worker, &request("local-job"), dir.path(), 101)
            .unwrap();
        let query = reborn_protocol::LocalDuplicateCheckRequest {
            scope: reborn_protocol::LocalDuplicateScope::Local,
            files: vec![reborn_protocol::DuplicateCheckFile {
                size: 10,
                sample_hash: Some("b".repeat(64)),
            }],
        };
        assert_eq!(
            store.check_local_duplicate(&query).unwrap(),
            reborn_protocol::DuplicateStatus::Unique
        );
        let c = store.conn.lock().unwrap();
        c.execute("UPDATE nzbs SET state='verified'", []).unwrap();
        drop(c);
        assert_eq!(
            store.check_local_duplicate(&query).unwrap(),
            reborn_protocol::DuplicateStatus::Reused
        );
        let c = store.conn.lock().unwrap();
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM local_publications", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}

/// Validates that `nzb.files` matches `files` (catalog entries).
///
/// * Every `files[*].publish_name` must match a distinct entry in `nzb.files`.
/// * Any extra NZB entry must be a unique `.par2` companion whose base stem
///   matches one of the job's non-PAR2 catalog files (so jobs whose source
///   already included `.par2` files also pass cleanly, while mismatched names
///   or duplicate companion entries are rejected).
fn nzb_matches_completed_files(
    nzb: &reborn_nzb::Nzb,
    files: &[reborn_protocol::CompletedFile],
) -> bool {
    if files.is_empty() || nzb.files.len() < files.len() {
        return false;
    }
    let mut expected: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut catalog_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut allowed_bases: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for f in files {
        *expected.entry(f.publish_name.as_str()).or_insert(0) += 1;
        catalog_names.insert(f.publish_name.as_str());
        if !is_par2_ext(&f.publish_name) {
            allowed_bases.insert(f.publish_name.as_str());
            if files.len() == 1
                && let Some((stem, ext)) = f.publish_name.rsplit_once('.')
                && !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 8
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                allowed_bases.insert(stem);
            }
        }
    }
    let mut seen_companions: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for nf in &nzb.files {
        let name = reborn_nzb::published_file_name(&nf.subject);
        if let Some(rem) = expected.get_mut(name)
            && *rem > 0
        {
            *rem -= 1;
            continue;
        }
        if catalog_names.contains(name) || !seen_companions.insert(name) {
            return false;
        }
        let Some(base) = par2_companion_base(name) else {
            return false;
        };
        if !allowed_bases.contains(base) {
            return false;
        }
    }
    expected.values().all(|&rem| rem == 0)
}

fn is_par2_ext(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("par2"))
}

/// Extracts `<base>` from `<base>.par2` or `<base>.vol<digits>+<digits>.par2`.
fn par2_companion_base(name: &str) -> Option<&str> {
    let (without_ext, ext) = name.rsplit_once('.')?;
    if !ext.eq_ignore_ascii_case("par2") || without_ext.is_empty() {
        return None;
    }
    if let Some((base, vol)) = without_ext.rsplit_once('.')
        && let Some(rest) = vol.strip_prefix("vol").or_else(|| vol.strip_prefix("VOL"))
        && let Some((a, b)) = rest.split_once('+')
        && !base.is_empty()
        && !a.is_empty()
        && !b.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.bytes().all(|c| c.is_ascii_digit())
    {
        return Some(base);
    }
    Some(without_ext)
}

#[cfg(test)]
mod par2_match_tests {
    use super::*;
    use reborn_nzb::{Nzb, NzbFile, Segment};
    use reborn_protocol::CompletedFile;

    fn nzb_with(names: &[&str]) -> Nzb {
        Nzb {
            meta: vec![],
            files: names
                .iter()
                .enumerate()
                .map(|(i, n)| NzbFile {
                    poster: "p@x.net".into(),
                    date: 1,
                    subject: format!("\"{n}\" yEnc (1/1)"),
                    groups: vec!["alt.binaries.test".into()],
                    segments: vec![Segment {
                        number: 1,
                        bytes: 10,
                        message_id: format!("m{i}@x.net"),
                    }],
                })
                .collect(),
        }
    }

    fn completed(names: &[&str]) -> Vec<CompletedFile> {
        names
            .iter()
            .map(|n| CompletedFile {
                original_name: (*n).into(),
                publish_name: (*n).into(),
                size: 10,
                sha256: "a".repeat(64),
                sample_hash: None,
                original_path: Vec::new(),
                media_info: None,
            })
            .collect()
    }

    #[test]
    fn validates_single_file_with_par2_companions() {
        let nzb = nzb_with(&["abc.mkv", "abc.par2", "abc.vol0+1.par2", "abc.vol1+2.par2"]);
        assert!(nzb_matches_completed_files(&nzb, &completed(&["abc.mkv"])));
    }

    #[test]
    fn validates_source_containing_preexisting_par2_plus_generated_companions() {
        // Source release had movie.mkv + movie.par2; worker published both and
        // generated PAR2 companions for movie.mkv only.
        let nzb = nzb_with(&[
            "abc-1.mkv",
            "abc.par2",
            "abc-1.mkv.par2",
            "abc-1.mkv.vol0+1.par2",
        ]);
        assert!(nzb_matches_completed_files(
            &nzb,
            &completed(&["abc-1.mkv", "abc.par2"])
        ));
    }

    #[test]
    fn rejects_unrelated_or_missing_entries() {
        let bogus_par2 = nzb_with(&["abc.mkv", "other.par2"]);
        assert!(!nzb_matches_completed_files(
            &bogus_par2,
            &completed(&["abc.mkv"])
        ));
        let missing_catalog = nzb_with(&["wrong.mkv", "abc.par2"]);
        assert!(!nzb_matches_completed_files(
            &missing_catalog,
            &completed(&["abc.mkv"])
        ));
        let extra_video = nzb_with(&["abc.mkv", "extra.mkv"]);
        assert!(!nzb_matches_completed_files(
            &extra_video,
            &completed(&["abc.mkv"])
        ));
        let dup_companion = nzb_with(&["abc.mkv", "abc.par2", "abc.par2"]);
        assert!(!nzb_matches_completed_files(
            &dup_companion,
            &completed(&["abc.mkv"])
        ));
        let equal_count_wrong_name = nzb_with(&["wrong.mkv"]);
        assert!(!nzb_matches_completed_files(
            &equal_count_wrong_name,
            &completed(&["abc.mkv"])
        ));
        let equal_count_par2_only = nzb_with(&["abc.par2"]);
        assert!(!nzb_matches_completed_files(
            &equal_count_par2_only,
            &completed(&["abc.mkv"])
        ));
    }
}

#[cfg(test)]
mod repeated_flag_tests {
    use super::*;
    use crate::media::Kind;

    fn squash(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The stored flag is only a shortcut for `REPEATED`: the triggers that
    /// keep it (TEMP triggers of the split files) must use the very same
    /// expression.
    #[test]
    fn triggers_use_the_repeated_expression() {
        let inner = squash(REPEATED);
        assert!(inner.contains(crate::store::split::OWN_FILES));
        let triggers = squash(&crate::store::split::trigger_sql().join("\n"));
        let uses = triggers
            .matches("EXISTS (SELECT 1 FROM catalog_files c")
            .count();
        assert!(uses > 0);
        // every catalog lookup in them is the whole expression
        assert_eq!(triggers.matches(&inner).count(), uses);
    }

    fn mismatches(store: &Store) -> i64 {
        store
            .conn
            .lock()
            .unwrap()
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM jobs WHERE state IN ('pending','retrying')
                      AND repeated IS NOT {REPEATED}"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn sql(store: &Store, q: &str) {
        store.conn.lock().unwrap().execute_batch(q).unwrap();
    }

    fn flag(store: &Store, link: &str) -> bool {
        store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT repeated FROM jobs WHERE link LIKE '%' || ?1",
                [link],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn flag_follows_the_catalog_and_the_other_jobs() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        sql(&store, "PRAGMA foreign_keys = OFF");
        store
            .import_typed(
                "78,https://hoster.example/br-1080,0,1080p,spa\n78,https://hoster.example/br-2160,5,2160p,spa",
                Kind::Movie,
                100,
            )
            .unwrap();
        store
            .import_typed(
                "1399,1,3,https://hoster.example/got-a,0,720p,spa\n1399,1,3,https://hoster.example/got-b,0,1080p,spa",
                Kind::Series,
                100,
            )
            .unwrap();
        assert_eq!(mismatches(&store), 0);
        assert!(!flag(&store, "br-1080"));

        // a claimed sibling makes the other link repeated
        let token = store.create_enrollment_token("t", 3600, 100).unwrap();
        let (w, _) = store
            .register_worker(&token, "w", "test", "0.1", 100)
            .unwrap();
        let a = store.claim(&w, 101).unwrap().unwrap().assignment;
        assert_eq!(a.link, "https://hoster.example/br-2160");
        assert!(flag(&store, "br-1080"));
        assert_eq!(mismatches(&store), 0);

        // back to the queue: nothing else holds the film
        sql(
            &store,
            "UPDATE jobs SET state = 'retrying' WHERE link LIKE '%br-2160'",
        );
        assert!(!flag(&store, "br-1080"));
        assert!(!flag(&store, "br-2160"));
        assert_eq!(mismatches(&store), 0);

        // the episode enters the catalog from an import (no job)
        sql(
            &store,
            "INSERT INTO catalog_files (nzb_id, original_name, publish_name, size, provenance,
                 confidence, published_at, kind, tmdb_id, season, episode)
             VALUES ('n1', 'got.mkv', 'got.mkv', 1, 'import', 'confirmed', 1, 'series', 1399, 1, 3)",
        );
        assert!(flag(&store, "got-a") && flag(&store, "got-b"));
        assert_eq!(mismatches(&store), 0);
        // it is re-identified as another episode, then removed
        sql(&store, "UPDATE catalog_files SET episode = 4");
        assert!(!flag(&store, "got-a"));
        sql(&store, "UPDATE catalog_files SET episode = 3");
        assert!(flag(&store, "got-a"));
        sql(&store, "DELETE FROM catalog_files");
        assert!(!flag(&store, "got-a"));
        assert_eq!(mismatches(&store), 0);

        // a completed job of the film, then deleted
        sql(
            &store,
            "UPDATE jobs SET state = 'completed' WHERE link LIKE '%br-2160'",
        );
        assert!(flag(&store, "br-1080"));
        sql(&store, "DELETE FROM jobs WHERE link LIKE '%br-2160'");
        assert!(!flag(&store, "br-1080"));
        // a job moved onto a held content key, and back
        sql(
            &store,
            "UPDATE jobs SET state = 'running' WHERE link LIKE '%got-b'",
        );
        sql(
            &store,
            "UPDATE jobs SET kind = 'series', tmdb_id = 1399, season = 1, episode = 3 WHERE link LIKE '%br-1080'",
        );
        assert!(flag(&store, "br-1080") && flag(&store, "got-a"));
        sql(
            &store,
            "UPDATE jobs SET kind = 'movie', tmdb_id = 78, season = NULL, episode = NULL WHERE link LIKE '%br-1080'",
        );
        assert!(!flag(&store, "br-1080"));
        assert_eq!(mismatches(&store), 0);
    }

    /// The first claim pass must walk the index that skips repeated jobs.
    #[test]
    fn new_content_pass_uses_the_repeated_index() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let c = store.conn.lock().unwrap();
        let plan: Vec<String> = c
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT id FROM jobs
                  WHERE state = 'pending' AND kind = 'series' AND repeated = 0 AND NOT {REPEATED}
                  ORDER BY priority DESC, dispatch_undated, dispatch_date DESC, season, episode, quality_rank, created_at LIMIT 1"
            ))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter().any(|l| l.contains("jobs_dispatch_new")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|l| l.contains("TEMP B-TREE")), "{plan:?}");
    }

    /// The admin's job list is refreshed every few seconds: without a text
    /// search, neither its count nor its page may read the whole table.
    #[test]
    fn job_list_does_not_scan_the_table() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let c = store.conn.lock().unwrap();
        let plan = |sql: &str, args: &[rusqlite::types::Value]| -> Vec<String> {
            c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let filters = [
            JobFilter::default(),
            JobFilter {
                state: Some("completed".into()),
                ..Default::default()
            },
            JobFilter {
                kind: Some(Kind::Series),
                ..Default::default()
            },
            JobFilter {
                state: Some("pending".into()),
                kind: Some(Kind::Movie),
                ..Default::default()
            },
        ];
        for f in filters {
            let (filter, args) = f.sql();
            for sql in [
                format!("SELECT COUNT(*) FROM jobs WHERE {filter}"),
                format!(
                    "SELECT id FROM jobs WHERE {filter} ORDER BY created_at DESC, rowid DESC LIMIT 100"
                ),
            ] {
                let p = plan(&sql, &args);
                assert!(
                    p.iter()
                        .all(|l| !l.starts_with("SCAN jobs") || l.contains("INDEX")),
                    "{sql}: {p:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod reader_pool_tests {
    use super::*;
    use std::time::Duration;

    fn settings() -> QueueSettings {
        QueueSettings {
            lease_secs: 100,
            heartbeat_secs: 30,
            max_attempts: 3,
        }
    }

    /// A read answers while the writer is held (a long claim or a slow
    /// write), because it goes through a reader connection.
    #[test]
    fn reads_do_not_wait_for_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("c.db"), settings()).unwrap();
        s.import_links("https://hoster.example/a", 0, 1).unwrap();
        let id = s.jobs_page(&JobFilter::default(), 10, 0).unwrap().0[0]
            .id
            .clone();

        let writer = s.conn.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = s.clone();
        let t = std::thread::spawn(move || {
            tx.send(reader.job(&id).map(|j| j.id)).unwrap();
        });
        let got = rx.recv_timeout(Duration::from_secs(5));
        drop(writer);
        t.join().unwrap();
        assert!(got.expect("read waited for the writer").is_ok());
    }

    /// Readers can never write, even by mistake.
    #[test]
    fn readers_are_query_only() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("c.db"), settings()).unwrap();
        let err = s
            .read()
            .execute("INSERT INTO settings (key, value) VALUES ('x', 'y')", [])
            .unwrap_err();
        assert!(err.to_string().contains("readonly"), "{err}");
        // An in-memory store reads through its writer.
        let m = Store::open_in_memory(settings()).unwrap();
        assert!(m.readers.conns.is_empty());
        m.read()
            .execute("INSERT INTO settings (key, value) VALUES ('x', 'y')", [])
            .unwrap();
    }
}
