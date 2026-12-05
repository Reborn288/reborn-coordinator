use super::{ImportReport, Store, StoreError, new_id};
use crate::media::{Kind, MediaMeta};
use reborn_nzb::published_file_name;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::BTreeMap;
use std::path::Path;

const MAX_BATCH: usize = 500;
const MAX_TITLE: usize = 512;
const MAX_ERROR: usize = 2048;
const TELEGRAM_RETRY_KEY: &str = "external_nzb_telegram_retry_at";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalNzbInput {
    pub guid: String,
    pub title: String,
    pub source: Option<String>,
    pub media: Vec<MediaMeta>,
}

#[derive(Deserialize)]
pub struct ExternalNzbBatch {
    pub items: Vec<ExternalNzbInput>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalNzbJob {
    pub guid: String,
    pub title: String,
    pub source: Option<String>,
    pub state: String,
    pub nzb_id: Option<String>,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub telegram_message_id: Option<i64>,
}

fn canonical_guid(s: &str) -> Result<String, StoreError> {
    let b = s.as_bytes();
    if b.len() != 36
        || ![8, 13, 18, 23].iter().all(|i| b[*i] == b'-')
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| [8, 13, 18, 23].contains(&i) || c.is_ascii_hexdigit())
    {
        return Err(StoreError::Invalid("GUID must be a canonical UUID".into()));
    }
    Ok(s.to_ascii_lowercase())
}
fn clean(s: &str, max: usize, name: &str) -> Result<String, StoreError> {
    let redacted = reborn_core::redact(s);
    let v: String = redacted.chars().filter(|c| !c.is_control()).collect();
    let v = v.trim();
    if v.is_empty() || v.chars().count() > max {
        return Err(StoreError::Invalid(format!("invalid {name}")));
    }
    Ok(v.into())
}
fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ExternalNzbJob> {
    Ok(ExternalNzbJob {
        guid: r.get(0)?,
        title: r.get(1)?,
        source: r.get(2)?,
        state: r.get(3)?,
        nzb_id: r.get(4)?,
        attempts: r.get(5)?,
        last_error: r.get(6)?,
        telegram_message_id: r.get(7)?,
    })
}
const COLS: &str = "guid,title,source,state,nzb_id,attempts,last_error,telegram_message_id";
fn get(c: &rusqlite::Connection, g: &str) -> Result<ExternalNzbJob, StoreError> {
    c.query_row(
        &format!("SELECT {COLS} FROM external_nzb_jobs WHERE guid=?1"),
        [g],
        row,
    )
    .optional()?
    .ok_or(StoreError::NotFound)
}

impl Store {
    /// Queue the indexer URLs as worker jobs instead of fetching the NZBs
    /// in the coordinator. A collection with multiple associations stays
    /// unclassified so the job cannot label every file as the same episode.
    pub fn import_external_nzb_links(
        &self,
        inputs: &[ExternalNzbInput],
        now: i64,
    ) -> Result<ImportReport, StoreError> {
        if inputs.len() > MAX_BATCH {
            return Err(StoreError::Invalid("external NZB batch too large".into()));
        }
        let mut guids = String::new();
        let mut media = BTreeMap::new();
        for item in inputs {
            let guid = canonical_guid(&item.guid)?;
            let meta = match item.media.as_slice() {
                [only] => Some(
                    only.clone()
                        .validate()
                        .map_err(|p| StoreError::Invalid(format!("invalid {}", p.as_str())))?,
                ),
                _ => None,
            };
            guids.push_str(&guid);
            guids.push('\n');
            media.insert(guid, meta);
        }
        self.import_lines(&guids, now, |guid| {
            Ok((
                format!("https://nzbindex.com/download/{guid}.nzb"),
                0,
                media[guid].clone(),
            ))
        })
    }

    pub fn enqueue_external_nzbs(
        &self,
        inputs: &[ExternalNzbInput],
        now: i64,
    ) -> Result<Vec<ExternalNzbJob>, StoreError> {
        if inputs.len() > MAX_BATCH {
            return Err(StoreError::Invalid("external NZB batch too large".into()));
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let mut gs = Vec::new();
        for i in inputs {
            let g = canonical_guid(&i.guid)?;
            let t = clean(&i.title, MAX_TITLE, "title")?;
            if i.media.is_empty() || i.media.len() > 100 {
                return Err(StoreError::Invalid("invalid media list".into()));
            }
            let src = i
                .source
                .as_deref()
                .map(|s| clean(s, 256, "source"))
                .transpose()?;
            tx.execute("INSERT INTO external_nzb_jobs(guid,title,source,state,created_at,updated_at) VALUES(?1,?2,?3,'pending',?4,?4) ON CONFLICT(guid) DO UPDATE SET title=excluded.title,source=COALESCE(excluded.source,external_nzb_jobs.source),updated_at=excluded.updated_at",params![g,t,src,now])?;
            for m in &i.media {
                let m = m
                    .clone()
                    .validate()
                    .map_err(|p| StoreError::Invalid(format!("invalid {}", p.as_str())))?;
                tx.execute("INSERT OR IGNORE INTO external_nzb_media(guid,kind,tmdb_id,season,episode,quality,audio) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![g,m.kind.as_str(),m.tmdb_id,m.season,m.episode,m.quality,m.audio])?;
            }
            let stored: Option<String> = tx.query_row(
                "SELECT nzb_id FROM external_nzb_jobs WHERE guid=?1",
                [&g],
                |r| r.get(0),
            )?;
            if let Some(nzb_id) = stored {
                tx.execute(
                    "INSERT INTO catalog_files(job_id,nzb_id,original_name,publish_name,size,provenance,confidence,published_at,kind,tmdb_id,season,episode,quality,audio)
                     SELECT NULL,?1,c.original_name,c.publish_name,c.size,'indexer','unverified',?3,m.kind,m.tmdb_id,m.season,m.episode,m.quality,m.audio
                     FROM catalog_files c CROSS JOIN external_nzb_media m
                     WHERE c.nzb_id=?1 AND m.guid=?2 AND NOT EXISTS (
                       SELECT 1 FROM catalog_files x WHERE x.nzb_id=c.nzb_id AND x.original_name=c.original_name
                       AND x.kind=m.kind AND x.tmdb_id=m.tmdb_id AND x.season IS m.season AND x.episode IS m.episode
                       AND x.quality=m.quality AND x.audio=m.audio)",
                    params![nzb_id, g, now],
                )?;
            }
            if !gs.contains(&g) {
                gs.push(g)
            }
        }
        let mut out = Vec::new();
        for g in gs {
            out.push(get(&tx, &g)?)
        }
        tx.commit()?;
        Ok(out)
    }
    pub fn external_nzb_jobs(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ExternalNzbJob>, StoreError> {
        let c = self.conn.lock().unwrap();
        let mut s = c.prepare(&format!(
            "SELECT {COLS} FROM external_nzb_jobs ORDER BY created_at DESC,guid DESC LIMIT ?1 OFFSET ?2"
        ))?;
        Ok(
            s.query_map(params![limit.clamp(1, 500), offset.max(0)], row)?
                .collect::<Result<Vec<_>, _>>()?,
        )
    }

    pub fn external_nzb_counts(&self) -> Result<BTreeMap<String, i64>, StoreError> {
        let c = self.conn.lock().unwrap();
        let mut stmt = c.prepare("SELECT state, COUNT(*) FROM external_nzb_jobs GROUP BY state")?;
        Ok(stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?)
    }
    pub fn external_nzb_job(&self, g: &str) -> Result<ExternalNzbJob, StoreError> {
        get(&self.conn.lock().unwrap(), &canonical_guid(g)?)
    }
    pub fn external_nzb_media(&self, g: &str) -> Result<Vec<MediaMeta>, StoreError> {
        let g = canonical_guid(g)?;
        let c = self.conn.lock().unwrap();
        let mut s=c.prepare("SELECT kind,tmdb_id,season,episode,quality,audio FROM external_nzb_media WHERE guid=?1 ORDER BY kind,tmdb_id,season,episode")?;
        let rows = s.query_map([g], |r| {
            let k: String = r.get(0)?;
            Ok(MediaMeta {
                kind: if k == "movie" {
                    Kind::Movie
                } else {
                    Kind::Series
                },
                tmdb_id: r.get(1)?,
                season: r.get(2)?,
                episode: r.get(3)?,
                quality: r.get(4)?,
                audio: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    pub fn next_external_nzb(
        &self,
        now: i64,
        allow_send: bool,
    ) -> Result<Option<ExternalNzbJob>, StoreError> {
        let c = self.conn.lock().unwrap();
        let states: &[_] = if allow_send {
            &["stored", "pending"]
        } else {
            &["pending"]
        };
        let mut stmt = c.prepare_cached(&format!(
            "SELECT {COLS} FROM external_nzb_jobs
             WHERE state=?1 AND (retry_at IS NULL OR retry_at<=?2)
             ORDER BY created_at,guid LIMIT 1"
        ))?;
        for state in states {
            if let Some(job) = stmt.query_row(params![state, now], row).optional()? {
                return Ok(Some(job));
            }
        }
        Ok(None)
    }

    /// Fetch pending work in FIFO order without letting the runner create more
    /// ready Telegram work than its configured backlog can hold.
    pub fn next_external_nzb_fetches(
        &self,
        now: i64,
        limit: usize,
        max_backlog: usize,
    ) -> Result<Vec<ExternalNzbJob>, StoreError> {
        let c = self.conn.lock().unwrap();
        let backlog_cap = max_backlog.min(i64::MAX as usize) as i64;
        if limit == 0 || backlog_cap == 0 {
            return Ok(Vec::new());
        }

        // Include deferred sends so a prolonged Telegram cooldown cannot
        // grow the buffer past its cap.
        let ready_backlog: i64 = if max_backlog == usize::MAX {
            0
        } else {
            c.query_row(
                "SELECT COUNT(*) FROM (
                     SELECT 1 FROM external_nzb_jobs
                     WHERE state IN ('stored','sending') AND nzb_id IS NOT NULL
                     LIMIT ?1
                 )",
                [backlog_cap],
                |r| r.get(0),
            )?
        };
        let available = backlog_cap.saturating_sub(ready_backlog);
        let batch_limit = (limit.min(MAX_BATCH) as i64).min(available);
        if batch_limit == 0 {
            return Ok(Vec::new());
        }

        let mut stmt = c.prepare_cached(&format!(
            "SELECT {COLS} FROM external_nzb_jobs
             WHERE state='pending' AND (retry_at IS NULL OR retry_at<=?1)
             ORDER BY created_at,guid LIMIT ?2"
        ))?;
        Ok(stmt
            .query_map(params![now, batch_limit], row)?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// Return the next stored job that is ready to be sent to Telegram.
    pub fn next_external_nzb_to_send(
        &self,
        now: i64,
    ) -> Result<Option<ExternalNzbJob>, StoreError> {
        let c = self.conn.lock().unwrap();
        Ok(c.query_row(
            &format!(
                "SELECT {COLS} FROM external_nzb_jobs
                 WHERE state='stored' AND nzb_id IS NOT NULL
                   AND (retry_at IS NULL OR retry_at<=?1)
                 ORDER BY created_at,guid LIMIT 1"
            ),
            [now],
            row,
        )
        .optional()?)
    }

    pub fn persist_external_nzb(
        &self,
        g: &str,
        xml: &str,
        dir: &Path,
        now: i64,
    ) -> Result<String, StoreError> {
        let g = canonical_guid(g)?;
        let (nzb, repaired) = reborn_nzb::Nzb::parse_indexer(xml.as_bytes())
            .map_err(|e| StoreError::Invalid(format!("NZB: {e}")))?;
        if nzb.files.iter().all(|file| {
            published_file_name(&file.subject)
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("bin"))
        }) {
            return Err(StoreError::Invalid("NZB only contains .bin files".into()));
        }
        let normalized;
        let xml = if repaired {
            normalized = nzb
                .to_xml()
                .map_err(|e| StoreError::Invalid(format!("NZB: {e}")))?;
            if normalized.len() > reborn_protocol::MAX_NZB_BYTES {
                return Err(StoreError::Invalid(
                    "NZB exceeds the import size limit after normalization".into(),
                ));
            }
            normalized.as_str()
        } else {
            xml
        };
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let old: Option<String> = tx.query_row(
            "SELECT nzb_id FROM external_nzb_jobs WHERE guid=?1",
            [&g],
            |r| r.get(0),
        )?;
        if let Some(id) = old {
            tx.commit()?;
            std::fs::create_dir_all(dir).map_err(|e| StoreError::Invalid(e.to_string()))?;
            let dest = dir.join(format!("{id}.nzb"));
            if !dest.exists() {
                std::fs::write(&dest, xml).map_err(|e| StoreError::Invalid(e.to_string()))?;
            }
            return Ok(id);
        }
        let id = new_id();
        std::fs::create_dir_all(dir).map_err(|e| StoreError::Invalid(e.to_string()))?;
        let dest = dir.join(format!("{id}.nzb"));
        let tmp = dir.join(format!(".{id}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, xml).map_err(|e| StoreError::Invalid(e.to_string()))?;
        tx.execute("INSERT INTO nzbs(id,provenance,state,indexer,size,xml_sha256,created_at) VALUES(?1,'indexer','complete','NZBIndex',?2,?3,?4)",params![id,xml.len() as i64,data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(xml.as_bytes())),now])?;
        let mut media=tx.prepare("SELECT kind,tmdb_id,season,episode,quality,audio FROM external_nzb_media WHERE guid=?1")?;
        let metas = media
            .query_map([&g], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(media);
        for f in &nzb.files {
            let name = published_file_name(&f.subject);
            let size = f.segments.iter().map(|s| s.bytes).sum::<u64>() as i64;
            for m in &metas {
                tx.execute("INSERT INTO catalog_files(job_id,nzb_id,original_name,publish_name,size,provenance,confidence,published_at,kind,tmdb_id,season,episode,quality,audio) VALUES(NULL,?1,?2,?2,?3,'indexer','unverified',?4,?5,?6,?7,?8,?9,?10)",params![id,name,size,now,m.0,m.1,m.2,m.3,m.4,m.5])?;
            }
        }
        tx.execute("UPDATE external_nzb_jobs SET nzb_id=?2,state='stored',attempts=0,last_error=NULL,retry_at=NULL,updated_at=?3 WHERE guid=?1",params![g,id,now])?;
        std::fs::rename(&tmp, &dest).map_err(|e| StoreError::Invalid(e.to_string()))?;
        if let Err(e) = tx.commit() {
            let _ = std::fs::remove_file(dest);
            return Err(e.into());
        }
        Ok(id)
    }
    pub fn record_external_nzb_failure(
        &self,
        g: &str,
        error: &str,
        retry_at: Option<i64>,
        now: i64,
    ) -> Result<(), StoreError> {
        let g = canonical_guid(g)?;
        let e = clean(error, MAX_ERROR, "error")?;
        let c = self.conn.lock().unwrap();
        c.execute("UPDATE external_nzb_jobs SET attempts=attempts+1,last_error=?2,retry_at=?3,state=CASE WHEN ?3 IS NOT NULL AND nzb_id IS NOT NULL THEN 'stored' WHEN ?3 IS NOT NULL THEN 'pending' ELSE 'failed' END,updated_at=?4 WHERE guid=?1 AND state IN ('pending','stored','sending')",params![g,e,retry_at,now])?;
        Ok(())
    }
    pub fn retry_external_nzb(&self, g: &str, now: i64) -> Result<(), StoreError> {
        let g = canonical_guid(g)?;
        let c = self.conn.lock().unwrap();
        c.execute("UPDATE external_nzb_jobs SET state=CASE WHEN nzb_id IS NULL THEN 'pending' ELSE 'stored' END,attempts=0,retry_at=NULL,last_error=NULL,updated_at=?2 WHERE guid=?1 AND state IN ('failed','uncertain')",params![g,now])?;
        Ok(())
    }

    pub fn external_nzb_telegram_retry_at(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .setting(TELEGRAM_RETRY_KEY)?
            .and_then(|v| v.parse().ok()))
    }

    pub fn defer_external_nzb_send(
        &self,
        guid: &str,
        retry_at: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        let guid = canonical_guid(guid)?;
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let changed = tx.execute(
            "UPDATE external_nzb_jobs
             SET state='stored', attempts=attempts+1, last_error='Telegram rate limited the queue',
                 retry_at=?2, updated_at=?3
             WHERE guid=?1 AND state='sending' AND nzb_id IS NOT NULL",
            params![guid, retry_at, now],
        )?;
        if changed != 1 {
            return Err(StoreError::Invalid("external NZB is not sending".into()));
        }
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value
             WHERE CAST(excluded.value AS INTEGER)>CAST(settings.value AS INTEGER)",
            params![TELEGRAM_RETRY_KEY, retry_at.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn mark_external_nzb_sending(&self, g: &str, now: i64) -> Result<(), StoreError> {
        self.transition(g, "stored", "sending", now, None)
    }
    fn transition(
        &self,
        g: &str,
        from: &str,
        to: &str,
        now: i64,
        e: Option<&str>,
    ) -> Result<(), StoreError> {
        let g = canonical_guid(g)?;
        let c = self.conn.lock().unwrap();
        if c.execute("UPDATE external_nzb_jobs SET state=?3,last_error=?4,updated_at=?5 WHERE guid=?1 AND state=?2",params![g,from,to,e,now])?==0{return Err(StoreError::Invalid("external NZB state changed".into()))}
        Ok(())
    }
    pub fn mark_external_nzb_sent(
        &self,
        g: &str,
        message_id: i64,
        now: i64,
    ) -> Result<(), StoreError> {
        let g = canonical_guid(g)?;
        let c = self.conn.lock().unwrap();
        if c.execute("UPDATE external_nzb_jobs SET state='sent',telegram_message_id=?2,last_error=NULL,retry_at=NULL,updated_at=?3 WHERE guid=?1 AND state='sending'",params![g,message_id,now])? == 0 { return Err(StoreError::Invalid("external NZB is not sending".into())); }
        Ok(())
    }
    pub fn mark_external_nzb_uncertain(
        &self,
        g: &str,
        e: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let e = clean(e, MAX_ERROR, "error")?;
        self.transition(g, "sending", "uncertain", now, Some(&e))
    }
    pub fn recover_external_nzb_sends(&self, now: i64) -> Result<usize, StoreError> {
        let c = self.conn.lock().unwrap();
        Ok(c.execute("UPDATE external_nzb_jobs SET state='uncertain',last_error='send interrupted before acknowledgement',updated_at=?1 WHERE state='sending'",[now])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::QueueSettings;

    fn movie(id: i64) -> MediaMeta {
        MediaMeta {
            kind: Kind::Movie,
            tmdb_id: id,
            season: None,
            episode: None,
            quality: "1080p".into(),
            audio: "en".into(),
        }
    }

    #[test]
    fn enqueue_deduplicates_guid_and_merges_media() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let guid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let inputs = [
            ExternalNzbInput {
                guid: guid.into(),
                title: "First title".into(),
                source: Some("NZBIndex".into()),
                media: vec![movie(10)],
            },
            ExternalNzbInput {
                guid: guid.into(),
                title: "Updated title".into(),
                source: None,
                media: vec![movie(10), movie(11)],
            },
        ];
        let jobs = store.enqueue_external_nzbs(&inputs, 100).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].title, "Updated title");
        assert_eq!(jobs[0].state, "pending");
        assert_eq!(store.external_nzb_media(guid).unwrap().len(), 2);
    }

    #[test]
    fn invalid_guid_is_rejected() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let input = ExternalNzbInput {
            guid: "../../file".into(),
            title: "title".into(),
            source: None,
            media: vec![movie(10)],
        };
        assert!(store.enqueue_external_nzbs(&[input], 100).is_err());
    }

    #[test]
    fn fetches_pending_jobs_fifo_respects_retries_and_backlog() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let guids = [
            "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "bbbbbbbb-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "cccccccc-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        ];
        for (i, guid) in guids.iter().enumerate() {
            store
                .enqueue_external_nzbs(
                    &[ExternalNzbInput {
                        guid: (*guid).into(),
                        title: format!("job {i}"),
                        source: None,
                        media: vec![movie(10 + i as i64)],
                    }],
                    i as i64,
                )
                .unwrap();
        }
        {
            let c = store.conn.lock().unwrap();
            c.execute(
                "INSERT INTO nzbs(id,provenance,state,indexer,size,xml_sha256,created_at)
                 VALUES('ready-id','indexer','complete','NZBIndex',0,'',0)",
                [],
            )
            .unwrap();
            c.execute(
                "UPDATE external_nzb_jobs SET retry_at=50 WHERE guid=?1",
                [guids[0]],
            )
            .unwrap();
            c.execute(
                "UPDATE external_nzb_jobs SET state='stored',nzb_id='ready-id' WHERE guid=?1",
                [guids[2]],
            )
            .unwrap();
        }

        let batch = store.next_external_nzb_fetches(10, 10, 2).unwrap();
        assert_eq!(batch.len(), 1, "one ready stored job uses one backlog slot");
        assert_eq!(
            batch[0].guid, guids[1],
            "future retry is skipped in FIFO scan"
        );

        let batch = store.next_external_nzb_fetches(50, 10, 3).unwrap();
        assert_eq!(
            batch
                .iter()
                .map(|job| job.guid.as_str())
                .collect::<Vec<_>>(),
            vec![guids[0], guids[1]]
        );
        assert_eq!(
            store.next_external_nzb_to_send(10).unwrap().unwrap().guid,
            guids[2]
        );
        store.mark_external_nzb_sending(guids[2], 10).unwrap();
        store.defer_external_nzb_send(guids[2], 20, 10).unwrap();
        assert!(store.next_external_nzb_to_send(19).unwrap().is_none());
        assert_eq!(store.external_nzb_telegram_retry_at().unwrap(), Some(20));
        assert_eq!(store.next_external_nzb_fetches(10, 10, 1).unwrap().len(), 0);
        assert_eq!(
            store
                .next_external_nzb_fetches(10, 10, usize::MAX)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn does_not_store_a_bin_only_collection() {
        let store = Store::open_in_memory(QueueSettings::default()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let xml = r#"<nzb><file subject="[3/10] sample.BIN yEnc (1/1)">
<groups><group>alt.test</group></groups><segments><segment bytes="123" number="1">a@b</segment></segments>
</file></nzb>"#;
        let result =
            store.persist_external_nzb("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee", xml, dir.path(), 0);
        assert!(matches!(result, Err(StoreError::Invalid(reason)) if reason.contains(".bin")));
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }
}
