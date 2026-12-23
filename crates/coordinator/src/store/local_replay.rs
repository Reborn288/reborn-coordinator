//! A worker's local publication («Subir») sent again under the same job id.
//!
//! The job id comes from the files (path, size, modification time), not from
//! what the uploader says they are. Adding the same files again under another
//! title or TMDB entry therefore keeps the id but brings a new NZB. That is a
//! correction of the entry already published, not a second copy: the first
//! NZB stays and only its identity changes.

use super::{StoreError, clip_str};
use reborn_protocol::{
    LocalMediaKind, LocalMediaMetadata, LocalPublicationConfidence, LocalPublicationManifest,
    LocalPublicationRequest,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// The catalogue columns that come from what the uploader confirmed.
#[derive(Default)]
pub(super) struct LocalIdentity {
    pub kind: Option<&'static str>,
    pub tmdb_id: Option<i64>,
    pub tvdb_id: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub quality: Option<String>,
    pub audio: Option<String>,
}

impl LocalIdentity {
    pub(super) fn of(metadata: Option<&LocalMediaMetadata>) -> Self {
        let Some(m) = metadata else {
            return Self::default();
        };
        let audio = m
            .audio_languages
            .iter()
            .take(16)
            .map(|l| clip_str(l.trim(), 8).to_ascii_lowercase())
            .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphabetic()))
            .collect::<Vec<_>>()
            .join(",");
        Self {
            kind: Some(match m.kind {
                LocalMediaKind::Movie => "movie",
                LocalMediaKind::Tv => "series",
            }),
            tmdb_id: m.tmdb_id.map(|x| x as i64),
            tvdb_id: m.tvdb_id.map(|x| x as i64),
            season: m.season.map(i64::from),
            episode: m.episodes.first().map(|x| i64::from(*x)),
            quality: m
                .quality
                .as_deref()
                .map(|q| clip_str(q.trim(), 32))
                .filter(|q| !q.is_empty()),
            audio: Some(audio).filter(|a| !a.is_empty()),
        }
    }
}

/// `local_publications.manifest_json`. The last element is only there after a
/// correction: the SHA-256 of the NZB that came with it, which is not stored
/// but may be sent again if the answer was lost.
#[derive(Serialize, Deserialize)]
struct StoredManifest(
    LocalPublicationManifest,
    Option<LocalMediaMetadata>,
    LocalPublicationConfidence,
    #[serde(default)] Option<String>,
);

/// Settles a publication whose job id this worker already published: `false`
/// when it is a new one. A plain replay changes nothing, a correction updates
/// the existing entry, and anything else is a [`StoreError::Conflict`].
/// The caller commits.
pub(super) fn settle(
    c: &Connection,
    worker_id: &str,
    req: &LocalPublicationRequest,
    xml_sha: &str,
    now: i64,
) -> Result<bool, StoreError> {
    let prior: Option<(String, String, String, String, String)> = c
        .query_row(
            "SELECT p.nzb_id, n.xml_sha256, n.state, p.title, p.manifest_json
             FROM local_publications p JOIN nzbs n ON n.id = p.nzb_id
             WHERE p.worker_id = ?1 AND p.job_id = ?2",
            params![worker_id, req.manifest.job_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((nzb_id, prior_sha, state, title, manifest)) = prior else {
        return Ok(false);
    };
    let stored = serde_json::from_str::<StoredManifest>(&manifest).ok();
    let replay = prior_sha == xml_sha
        || stored
            .as_ref()
            .is_some_and(|s| s.3.as_deref() == Some(xml_sha));
    // An NZB no longer available is not worth renaming.
    if ["complete", "verified"].contains(&state.as_str())
        && let Some(stored) = stored
        && correct(c, worker_id, req, xml_sha, &nzb_id, &title, stored, now)?
    {
        return Ok(true);
    }
    if replay {
        Ok(true)
    } else {
        Err(StoreError::Conflict)
    }
}

/// Applies the identity in `req` to the entry `nzb_id`, if it is the same
/// content under another identity. `false` = it is not, nothing was changed.
#[allow(clippy::too_many_arguments)]
fn correct(
    c: &Connection,
    worker_id: &str,
    req: &LocalPublicationRequest,
    xml_sha: &str,
    nzb_id: &str,
    title: &str,
    StoredManifest(mut manifest, metadata, confidence, _): StoredManifest,
    now: i64,
) -> Result<bool, StoreError> {
    let Some(wanted) = req
        .metadata
        .as_ref()
        .filter(|m| m.tmdb_id.is_some() || m.tvdb_id.is_some())
    else {
        return Ok(false);
    };
    // The rows were inserted in manifest order.
    let rows = c
        .prepare_cached(
            "SELECT id, size, sha256, match_source FROM catalog_files WHERE nzb_id = ?1 ORDER BY id",
        )?
        .query_map([nzb_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let in_order = rows.len() == manifest.files.len()
        && rows.iter().zip(&manifest.files).all(|(row, file)| {
            row.1 == file.size as i64
                && row
                    .2
                    .as_deref()
                    .is_some_and(|sha| sha.eq_ignore_ascii_case(&file.sha256))
        });
    if !in_order || req.manifest.files.len() != manifest.files.len() {
        return Ok(false);
    }
    // Pair every file sent now with the same content published before.
    let mut renamed = title != req.title;
    let mut taken = vec![false; manifest.files.len()];
    for file in &req.manifest.files {
        let Some(i) = manifest.files.iter().enumerate().position(|(i, prior)| {
            !taken[i] && prior.size == file.size && prior.sha256.eq_ignore_ascii_case(&file.sha256)
        }) else {
            return Ok(false);
        };
        taken[i] = true;
        let prior = &mut manifest.files[i];
        renamed |= prior.original_name != file.original_name || prior.path != file.path;
        prior.original_name.clone_from(&file.original_name);
        prior.path.clone_from(&file.path);
    }
    if !renamed && metadata.as_ref() == Some(wanted) {
        return Ok(false);
    }
    // What an administrator set in the panel wins; the upload is already in.
    if rows.iter().any(|row| row.3.as_deref() == Some("manual")) {
        return Ok(true);
    }

    let identity = LocalIdentity::of(Some(wanted));
    let detail = format!(
        "kind={} tmdb_id={:?} tvdb_id={:?} season={:?} episode={:?}",
        identity.kind.unwrap_or_default(),
        identity.tmdb_id,
        identity.tvdb_id,
        identity.season,
        identity.episode
    );
    for (row, file) in rows.iter().zip(&manifest.files) {
        // As a new publication: it is named and confirmed again.
        c.execute(
            "UPDATE catalog_files SET original_name = ?2, original_path_json = ?3, kind = ?4,
                tmdb_id = ?5, tvdb_id = ?6, imdb_id = NULL, season = ?7, episode = ?8,
                quality = COALESCE(?9, quality), audio = COALESCE(?10, audio),
                normalized_name = NULL, warnings_json = NULL,
                match_source = 'local', match_status = 'unverified'
             WHERE id = ?1",
            params![
                row.0,
                file.original_name,
                serde_json::to_string(&file.path).ok(),
                identity.kind,
                identity.tmdb_id,
                identity.tvdb_id,
                identity.season,
                identity.episode,
                identity.quality,
                identity.audio,
            ],
        )?;
        c.execute(
            "INSERT INTO catalog_events (catalog_file_id, nzb_id, event_type, original_name, match_source, detail, created_at)
             VALUES (?1, ?2, 'uploader_correction', ?3, 'local', ?4, ?5)",
            params![row.0, nzb_id, file.original_name, detail, now],
        )?;
    }
    let manifest = serde_json::to_string(&StoredManifest(
        manifest,
        Some(wanted.clone()),
        confidence,
        Some(xml_sha.to_string()),
    ))
    .map_err(|e| StoreError::Invalid(e.to_string()))?;
    c.execute(
        "UPDATE local_publications SET title = ?3, manifest_json = ?4
         WHERE worker_id = ?1 AND job_id = ?2",
        params![worker_id, req.manifest.job_id, req.title, manifest],
    )?;
    tracing::info!(worker = %worker_id, nzb = %nzb_id, "local publication corrected by its uploader");
    Ok(true)
}
