//! Manual uploads («Subir» in the app) while they are running.
//!
//! They have no assignment, so nothing told the coordinator about them until
//! they were published: a collaborator uploading only this way looked idle
//! and its speed was missing from the network's. The app now reports each one
//! every half a minute. What it is uploading lives in memory only (it is
//! stale after a few minutes and worthless after a restart); the bytes go to
//! the same samples as the heartbeats' (see `upload_speed`), so the speed of
//! a worker sums both kinds of upload. Nothing here counts for the ranking or
//! the totals: that happens once, when the upload is published.

use super::upload_speed::SPEED_WINDOW_SECS;
use super::{Store, StoreError, WorkerActivity, clean_title, saturating_i64};
use serde::Deserialize;
use std::collections::HashMap;

/// Uploads remembered per worker (the app runs a handful at a time).
const MAX_PER_WORKER: usize = 16;
const MAX_ID_CHARS: usize = 64;
/// Faster than this (1 Tbit/s) is not an upload but a broken report.
const MAX_BYTES_PER_SEC: u64 = 125_000_000_000;

/// `POST /api/v1/worker/live-upload`. Same JSON as `LiveUploadRequest` in
/// `reborn-protocol`, which the pinned tag does not have yet: use that one
/// when the tag moves past it.
#[derive(Debug, Clone, Deserialize)]
pub struct LiveUploadReport {
    /// Tells apart the uploads of one worker.
    pub upload_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub bytes_total: u64,
    pub bytes_confirmed: u64,
    /// Posted since the previous report that got through…
    pub bytes_uploaded: u64,
    /// …and the seconds that took.
    pub elapsed_secs: u64,
    /// Finished, paused or cancelled: no longer uploading.
    #[serde(default)]
    pub ended: bool,
}

#[derive(Debug, Clone)]
pub(super) struct LiveUpload {
    pub title: Option<String>,
    pub bytes_total: u64,
    pub bytes_confirmed: u64,
    pub bps: u64,
    pub started_at: i64,
    at: i64,
}

/// worker id → upload id → upload.
pub(super) type LiveUploads = HashMap<String, HashMap<String, LiveUpload>>;

impl Store {
    pub fn report_live_upload(
        &self,
        worker_id: &str,
        report: &LiveUploadReport,
        now: i64,
    ) -> Result<(), StoreError> {
        let id = report.upload_id.as_str();
        if id.is_empty()
            || id.len() > MAX_ID_CHARS
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(StoreError::Invalid("invalid upload id".into()));
        }
        let secs = report.elapsed_secs;
        if report.bytes_uploaded > secs.max(1).saturating_mul(MAX_BYTES_PER_SEC) {
            return Err(StoreError::Invalid("invalid upload progress".into()));
        }
        let bps = report.bytes_uploaded / secs.max(1);
        if secs > 0 {
            // After a long time without contact, only what fits the window.
            let secs = secs.min(SPEED_WINDOW_SECS as u64);
            let bytes = report.bytes_uploaded.min(bps.saturating_mul(secs));
            let mut c = self.conn.lock().unwrap();
            let tx = c.transaction()?;
            Self::store_upload_sample(
                &self.settings,
                &tx,
                worker_id,
                now - secs as i64,
                saturating_i64(bytes),
                now,
            )?;
            tx.commit()?;
        }

        let stale = self.live_stale_before(now);
        let mut live = self.live.lock().unwrap();
        for uploads in live.values_mut() {
            uploads.retain(|_, u| u.at >= stale);
        }
        let mine = live.entry(worker_id.to_string()).or_default();
        if report.ended {
            mine.remove(id);
        } else if mine.contains_key(id) || mine.len() < MAX_PER_WORKER {
            let started_at = mine.get(id).map_or(now, |u| u.started_at);
            mine.insert(
                id.to_string(),
                LiveUpload {
                    title: report.title.as_deref().and_then(clean_title),
                    bytes_total: report.bytes_total,
                    bytes_confirmed: report.bytes_confirmed.min(report.bytes_total),
                    bps,
                    started_at,
                    at: now,
                },
            );
        }
        live.retain(|_, uploads| !uploads.is_empty());
        Ok(())
    }

    /// Like an assignment's speed: gone after three heartbeats of silence.
    fn live_stale_before(&self, now: i64) -> i64 {
        now - 3 * self.settings.heartbeat_secs as i64
    }

    /// Manual uploads running now, by worker, oldest first.
    pub(super) fn live_uploads(&self, now: i64) -> HashMap<String, Vec<(String, LiveUpload)>> {
        let stale = self.live_stale_before(now);
        let live = self.live.lock().unwrap();
        live.iter()
            .filter_map(|(worker, uploads)| {
                let mut fresh: Vec<_> = uploads
                    .iter()
                    .filter(|(_, u)| u.at >= stale)
                    .map(|(id, u)| (id.clone(), u.clone()))
                    .collect();
                fresh.sort_by(|(ia, a), (ib, b)| (a.started_at, ia).cmp(&(b.started_at, ib)));
                (!fresh.is_empty()).then(|| (worker.clone(), fresh))
            })
            .collect()
    }

    /// Adds the manual uploads to what each worker is doing: shown when it
    /// has no job from the queue, and always part of its speed.
    pub(super) fn add_live_uploads(
        &self,
        activity: &mut HashMap<String, WorkerActivity>,
        now: i64,
    ) {
        for (worker, uploads) in self.live_uploads(now) {
            for (id, u) in uploads {
                let bps = saturating_i64(u.bps);
                activity
                    .entry(worker.clone())
                    .and_modify(|a| a.upload_bps = a.upload_bps.saturating_add(bps))
                    .or_insert_with(|| WorkerActivity {
                        job_id: id,
                        manual: true,
                        title: u.title,
                        kind: None,
                        tmdb_id: None,
                        season: None,
                        episode: None,
                        upload_bps: bps,
                        bytes_total: saturating_i64(u.bytes_total),
                        bytes_confirmed: saturating_i64(u.bytes_confirmed),
                    });
            }
        }
    }
}
