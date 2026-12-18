//! Read-only catalogue and review queries for the desktop upload queue.

use super::{Store, StoreError, media_attrs_with_quality, spools::omicron_available};
use reborn_protocol::{
    CatalogIdentity, CatalogVersion, CatalogVersions, CatalogVersionsRequest,
    CatalogVersionsResponse, LocalMediaKind, LocalPublicationStatusRequest,
    LocalPublicationStatusResponse, MAX_CATALOG_QUERIES, MAX_PUBLICATION_STATUS_IDS,
    PublicationReview, PublicationReviewEntry,
};
use rusqlite::{Connection, params};

const PAGE: usize = 16;

fn sql_id(id: Option<u64>) -> Result<Option<i64>, StoreError> {
    id.map(|id| {
        i64::try_from(id)
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| StoreError::Invalid("invalid catalogue identifier".into()))
    })
    .transpose()
}

fn publication(state: &str, identification_confirmed: bool, gate: bool) -> PublicationReview {
    PublicationReview {
        visible_in_api: identification_confirmed
            && super::replica_tasks::nzb_state_visible(state, gate),
        verified: state == "verified",
        identification_confirmed,
        unavailable: state == "unavailable",
    }
}

impl Store {
    pub fn uploader_catalog_versions(
        &self,
        req: CatalogVersionsRequest,
        now: i64,
    ) -> Result<CatalogVersionsResponse, StoreError> {
        if req.queries.len() > MAX_CATALOG_QUERIES || req.offset > 10_000 {
            return Err(StoreError::Invalid("catalogue query exceeds limits".into()));
        }
        let c = self.read();
        let gate = omicron_available(&c, now)?;
        let results = req
            .queries
            .iter()
            .map(|query| versions(&c, query, req.offset, gate))
            .collect::<Result<_, _>>()?;
        Ok(CatalogVersionsResponse { results })
    }

    pub fn uploader_publication_status(
        &self,
        worker_id: &str,
        request: LocalPublicationStatusRequest,
        now: i64,
    ) -> Result<LocalPublicationStatusResponse, StoreError> {
        if request.job_ids.len() > MAX_PUBLICATION_STATUS_IDS
            || request
                .job_ids
                .iter()
                .any(|id| id.is_empty() || id.len() > 128)
        {
            return Err(StoreError::Invalid(
                "invalid publication status query".into(),
            ));
        }
        let jobs = serde_json::to_string(&request.job_ids)
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let c = self.read();
        let gate = omicron_available(&c, now)?;
        let mut stmt = c.prepare_cached(
            "SELECT p.job_id, n.state, EXISTS (
                 SELECT 1 FROM catalog_files c WHERE c.nzb_id = p.nzb_id
                   AND c.kind IS NOT NULL AND (c.tmdb_id IS NOT NULL OR c.tvdb_id IS NOT NULL)
                   AND COALESCE(c.match_status, 'confirmed') = 'confirmed'
             )
             FROM local_publications p JOIN nzbs n ON n.id = p.nzb_id
             WHERE p.worker_id = ?1 AND p.job_id IN (SELECT value FROM json_each(?2))",
        )?;
        let publications = stmt
            .query_map(params![worker_id, jobs], |row| {
                let state: String = row.get(1)?;
                Ok(PublicationReviewEntry {
                    job_id: row.get(0)?,
                    publication: publication(&state, row.get(2)?, gate),
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(LocalPublicationStatusResponse { publications })
    }
}

fn versions(
    c: &Connection,
    query: &CatalogIdentity,
    offset: u32,
    gate: bool,
) -> Result<CatalogVersions, StoreError> {
    let tmdb = sql_id(query.tmdb_id)?;
    let tvdb = sql_id(query.tvdb_id)?;
    let (kind, season_filter) = match query.kind {
        LocalMediaKind::Movie if tmdb.is_some() => ("movie", "1"),
        LocalMediaKind::Tv
            if (tmdb.is_some() || tvdb.is_some())
                && query.season.is_some_and(|s| s <= 1000)
                && !query.episodes.is_empty()
                && query.episodes.len() <= 256
                && query.episodes.iter().all(|&e| e <= 10000) =>
        {
            ("series", "c.season = ?4")
        }
        _ => return Err(StoreError::Invalid("incomplete catalogue identity".into())),
    };
    let episodes =
        serde_json::to_string(&query.episodes).map_err(|e| StoreError::Invalid(e.to_string()))?;
    // Resolve only exact IDs and aliases already linked in the catalogue. The
    // two index branches keep TVDB lookup from scanning all rows of a kind.
    let mut stmt = c.prepare_cached(&format!(
        "WITH tmdb_ids(id) AS (
             SELECT ?2 WHERE ?2 IS NOT NULL
             UNION SELECT tmdb_id FROM catalog_files WHERE tvdb_id = ?3 AND kind = ?1 AND tmdb_id IS NOT NULL
         ), tvdb_ids(id) AS (
             SELECT ?3 WHERE ?3 IS NOT NULL
             UNION SELECT tvdb_id FROM catalog_files WHERE kind = ?1 AND tmdb_id = ?2 AND tvdb_id IS NOT NULL
         ), ids(id) AS (
             SELECT c.id FROM catalog_files c WHERE c.kind = ?1 AND c.tmdb_id IN (SELECT id FROM tmdb_ids)
               AND {season_filter}
             UNION SELECT c.id FROM catalog_files c WHERE c.tvdb_id IS NOT NULL
               AND c.tvdb_id IN (SELECT id FROM tvdb_ids) AND +c.kind = ?1 AND {season_filter}
         ), matches AS MATERIALIZED (
             SELECT c.id, c.nzb_id, c.size, c.published_at, c.episode,
                    COALESCE(c.match_status, 'confirmed') = 'confirmed' AS confirmed,
                    CASE WHEN c.kind = 'series' AND json_valid(p.manifest_json)
                           AND c.season = json_extract(p.manifest_json, '$[1].season')
                           AND (c.tmdb_id = json_extract(p.manifest_json, '$[1].tmdb_id')
                              OR c.tvdb_id = json_extract(p.manifest_json, '$[1].tvdb_id'))
                           AND c.episode IN (SELECT value FROM json_each(p.manifest_json, '$[1].episodes'))
                         THEN json_extract(p.manifest_json, '$[1].episodes') ELSE '[]' END AS manifest_episodes
             FROM ids JOIN catalog_files c ON c.id = ids.id
             JOIN nzbs n ON n.id = c.nzb_id AND n.state IN ('complete', 'verified')
             LEFT JOIN local_publications p ON p.nzb_id = c.nzb_id
         ), page AS (
             SELECT nzb_id, SUM(size) AS bytes, MAX(published_at) AS published,
                    json_group_array(DISTINCT episode) AS row_episodes,
                    json_group_array(DISTINCT manifest_episodes) AS local_episodes, MAX(confirmed) AS confirmed
             FROM matches
             GROUP BY nzb_id
             HAVING ?1 = 'movie' OR MAX(episode IN (SELECT value FROM json_each(?5))
                 OR EXISTS (SELECT 1 FROM json_each(manifest_episodes) e
                            WHERE e.value IN (SELECT value FROM json_each(?5))))
             ORDER BY published DESC, nzb_id
             LIMIT ?6 OFFSET ?7
         )
         SELECT COALESCE(tm.title, cm.title, p.title), COALESCE(tm.year, CAST(substr(cm.release_date,1,4) AS INTEGER)),
                c.season, page.row_episodes, page.local_episodes, c.quality, c.audio, c.media_info_json,
                c.original_name, page.bytes, page.published, n.state, page.confirmed
         FROM page JOIN nzbs n ON n.id = page.nzb_id
         JOIN catalog_files c ON c.id = (SELECT id FROM matches WHERE nzb_id = page.nzb_id ORDER BY size DESC, id LIMIT 1)
         LEFT JOIN local_publications p ON p.nzb_id = page.nzb_id
         LEFT JOIN tmdb_meta tm ON tm.kind = c.kind AND tm.tmdb_id = c.tmdb_id AND tm.status = 'ok'
         LEFT JOIN content_meta cm ON cm.kind = c.kind AND cm.tmdb_id = c.tmdb_id
         ORDER BY page.published DESC, page.nzb_id"
    ))?;
    let mut versions = stmt
        .query_map(
            params![
                kind,
                tmdb,
                tvdb,
                query.season,
                episodes,
                PAGE as i64 + 1,
                offset
            ],
            |row| {
                let row_episodes: String = row.get(3)?;
                let local_episodes: String = row.get(4)?;
                let mut episodes: Vec<u32> =
                    serde_json::from_str::<Vec<Option<u32>>>(&row_episodes)
                        .unwrap_or_default()
                        .into_iter()
                        .flatten()
                        .collect();
                for packed in
                    serde_json::from_str::<Vec<String>>(&local_episodes).unwrap_or_default()
                {
                    episodes.extend(serde_json::from_str::<Vec<u32>>(&packed).unwrap_or_default());
                }
                episodes.sort_unstable();
                episodes.dedup();
                let quality: Option<String> = row.get(5)?;
                let media_json: Option<String> = row.get(7)?;
                let name: String = row.get(8)?;
                let attrs = media_attrs_with_quality(
                    media_json.as_deref(),
                    quality.as_deref(),
                    Some(&name),
                );
                let media_info = media_json
                    .as_deref()
                    .and_then(super::media_json::parse)
                    .map(|mut info| {
                        info.container_title.clear();
                        info
                    });
                let state: String = row.get(11)?;
                let size: i64 = row.get(9)?;
                Ok(CatalogVersion {
                    title: row.get(0)?,
                    year: row.get(1)?,
                    season: row.get(2)?,
                    episodes,
                    resolution: attrs.resolution,
                    quality,
                    quality_extra: attrs.quality_extra,
                    edition: attrs.edition,
                    hdr: attrs.hdr,
                    video: attrs.video,
                    audio: row.get(6)?,
                    audio_codecs: attrs.audio_codecs,
                    audio_channels: attrs.audio_channels,
                    subtitles: attrs.subs,
                    media_info,
                    size_bytes: size.max(0) as u64,
                    published_at: row.get(10)?,
                    publication: publication(&state, row.get(12)?, gate),
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = versions.len() > PAGE;
    versions.truncate(PAGE);
    Ok(CatalogVersions { versions, has_more })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::QueueSettings;

    #[test]
    fn uploader_lookup_matches_all_local_episodes_and_scopes_review_to_owner() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let enrollment = store.create_enrollment_token("local", 3600, 10).unwrap();
        let (worker, _) = store
            .register_worker(&enrollment, "local", "test", "0.1", 10)
            .unwrap();
        let c = store.conn.lock().unwrap();
        c.execute_batch(
            "INSERT INTO nzbs(id, provenance, state, size, xml_sha256, created_at)
                VALUES ('show', 'local_generated', 'complete', 100, 'sha', 10),
                       ('other-season', 'manual_import', 'verified', 100, 'other', 11),
                       ('known', 'manual_import', 'verified', 100, 'third', 12);
             INSERT INTO catalog_files(nzb_id, original_name, publish_name, size, provenance, confidence,
                    published_at, kind, tmdb_id, tvdb_id, season, episode, quality, match_status)
                VALUES ('show','show.1080p.WEB-DL.mkv','obfuscated',100,'local_generated','unverified',10,'series',123,456,2,3,'1080p WEB-DL','unverified'),
                       ('other-season','show.2160p.mkv','other',100,'manual_import','confirmed',11,'series',123,456,1,4,'2160p','confirmed'),
                       ('known','show.2160p.Remux.mkv','known',100,'manual_import','confirmed',12,'series',123,NULL,2,4,'2160p Remux','confirmed');",
        ).unwrap();
        c.execute("INSERT INTO local_publications(worker_id,job_id,nzb_id,manifest_json,title,created_at)
            VALUES (?1,'local-job','show',?2,'The Show',10)", params![worker, r#"[{}, {"kind":"tv", "tmdb_id":123,"tvdb_id":456,"season":2,"episodes":[3,4]}, "unverified"]"#]).unwrap();
        drop(c);
        let query = |episodes| CatalogIdentity {
            kind: LocalMediaKind::Tv,
            tmdb_id: None,
            tvdb_id: Some(456),
            season: Some(2),
            episodes,
        };
        let request = CatalogVersionsRequest {
            queries: vec![query(vec![4, 5]), query(vec![5])],
            offset: 0,
        };
        let result = store.uploader_catalog_versions(request, 12).unwrap();
        assert_eq!(result.results[0].versions.len(), 2);
        let known = &result.results[0].versions[0];
        assert_eq!(known.resolution.as_deref(), Some("2160p"));
        assert_eq!(known.episodes, [4]);
        assert!(known.publication.visible_in_api);
        let local = &result.results[0].versions[1];
        assert_eq!(local.title.as_deref(), Some("The Show"));
        assert_eq!(local.resolution.as_deref(), Some("1080p"));
        assert_eq!(local.episodes, [3, 4]);
        assert!(!local.publication.visible_in_api);
        assert!(result.results[1].versions.is_empty());

        let statuses = |owner: &str| {
            store
                .uploader_publication_status(
                    owner,
                    LocalPublicationStatusRequest {
                        job_ids: vec!["local-job".into(), "absent".into()],
                    },
                    12,
                )
                .unwrap()
                .publications
        };
        assert!(statuses("another-worker").is_empty());
        let initial = statuses(&worker);
        assert_eq!(initial.len(), 1);
        assert!(!initial[0].publication.identification_confirmed);
        assert!(!initial[0].publication.verified);
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("UPDATE nzbs SET state='verified' WHERE id='show'")
            .unwrap();
        let verified = statuses(&worker)[0].publication;
        assert!(verified.verified);
        assert!(!verified.visible_in_api);
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("UPDATE catalog_files SET match_status='confirmed' WHERE nzb_id='show'")
            .unwrap();
        assert!(statuses(&worker)[0].publication.visible_in_api);
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("UPDATE nzbs SET state='unavailable' WHERE id='show'")
            .unwrap();
        assert!(statuses(&worker)[0].publication.unavailable);
        assert!(!statuses(&worker)[0].publication.visible_in_api);
    }

    #[test]
    fn uploader_movie_lookup_pages_versions_of_the_same_resolution() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let connection = store.conn.lock().unwrap();
        for id in 0..PAGE + 1 {
            connection.execute("INSERT INTO nzbs(id,provenance,state,size,xml_sha256,created_at) VALUES (?1,'manual_import','complete',100,'sha',?2)", params![id.to_string(), id as i64]).unwrap();
            connection.execute("INSERT INTO catalog_files(nzb_id,original_name,publish_name,size,provenance,confidence,published_at,kind,tmdb_id,quality,match_status) VALUES (?1,'Movie.2160p.mkv','x',100,'manual_import','confirmed',?2,'movie',1,'2160p','confirmed')", params![id.to_string(), id as i64]).unwrap();
        }
        drop(connection);
        let query = CatalogIdentity {
            kind: LocalMediaKind::Movie,
            tmdb_id: Some(1),
            tvdb_id: None,
            season: None,
            episodes: vec![],
        };
        let lookup = |offset| {
            store
                .uploader_catalog_versions(
                    CatalogVersionsRequest {
                        queries: vec![query.clone()],
                        offset,
                    },
                    100,
                )
                .unwrap()
                .results
                .remove(0)
        };
        let first = lookup(0);
        assert_eq!(first.versions.len(), PAGE);
        assert!(first.has_more);
        assert!(
            first
                .versions
                .iter()
                .all(|version| version.resolution.as_deref() == Some("2160p"))
        );
        let last = lookup(PAGE as u32);
        assert_eq!(last.versions.len(), 1);
        assert!(!last.has_more);
        assert!(first.versions[0].published_at > last.versions[0].published_at);
    }
}
