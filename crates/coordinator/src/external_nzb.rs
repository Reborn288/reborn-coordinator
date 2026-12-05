//! Imports only the XML for published Usenet collections and delivers it to Telegram.

use crate::api::{Shared, now, telegram_config};
use crate::store::{ExternalNzbJob, StoreError};
use crate::telegram::{TelegramConfig, TelegramError, external_nzb_document};
use reborn_providers::net_guard::{NetPolicy, check_url, guarded_client};
use reqwest::{StatusCode, Url};
use std::time::Duration;

const FETCH_CONCURRENCY: usize = 2;
const MAX_STORED_BACKLOG: usize = 120;
const FETCH_INTERVAL: Duration = Duration::from_millis(2200);
const IDLE_INTERVAL: Duration = Duration::from_secs(2);
const SEND_IDLE_INTERVAL: Duration = Duration::from_millis(300);
const ERROR_INTERVAL: Duration = Duration::from_secs(5);
const MAX_FETCH_ATTEMPTS: i64 = 5;
#[cfg(unix)]
const RESERVED_DISK_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const INDEXER_RETRY_KEY: &str = "external_nzb_indexer_retry_at";

pub struct ExternalNzbRunner {
    http: reqwest::Client,
    base: Url,
    state: Shared,
}

struct FetchError {
    message: String,
    retry: Option<i64>,
    rate_limited: bool,
}

impl FetchError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: None,
            rate_limited: false,
        }
    }

    fn retry(message: impl Into<String>, delay: i64) -> Self {
        Self {
            message: message.into(),
            retry: Some(delay),
            rate_limited: false,
        }
    }
}

impl ExternalNzbRunner {
    /// Production callers use NZBIndex over HTTPS. The base and policy can be
    /// substituted by a local mock in integration tests.
    pub fn new(state: Shared, base: Url, policy: NetPolicy) -> Result<Self, String> {
        check_url(&base, policy).map_err(|e| e.to_string())?;
        let http = guarded_client(policy, reborn_providers::http::USER_AGENT)
            .map_err(|e| e.without_url().to_string())?;
        Ok(Self { state, base, http })
    }

    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if let Err(e) = self
                .state
                .store
                .run(|s| s.recover_external_nzb_sends(now()).map(|_| ()))
                .await
            {
                tracing::error!(error = %e, "could not recover external NZB deliveries");
                return;
            }
            tokio::join!(self.fetch_loop(), self.send_loop());
        })
    }

    async fn fetch_loop(&self) {
        loop {
            let started = tokio::time::Instant::now();
            match self.fetch_batch().await {
                Ok(Some(delay)) => {
                    tokio::time::sleep_until(started + delay).await;
                }
                Ok(None) => tokio::time::sleep(IDLE_INTERVAL).await,
                Err(e) => {
                    tracing::error!(error = %e, "external NZB fetch batch failed");
                    tokio::time::sleep(ERROR_INTERVAL).await;
                }
            }
        }
    }

    async fn fetch_batch(&self) -> Result<Option<Duration>, StoreError> {
        let delay = self
            .state
            .store
            .run(|s| {
                Ok(s.setting(INDEXER_RETRY_KEY)?
                    .and_then(|v| v.parse::<i64>().ok()))
            })
            .await?;
        if let Some(wait) = delay.and_then(wait_remaining) {
            return Ok(Some(wait));
        }
        if !self.disk_has_room().await? {
            return Ok(Some(Duration::from_secs(30)));
        }
        let jobs = self
            .state
            .store
            .run(move |s| {
                let backlog = if telegram_config(s)?.is_some() {
                    MAX_STORED_BACKLOG
                } else {
                    usize::MAX
                };
                s.next_external_nzb_fetches(now(), FETCH_CONCURRENCY, backlog)
            })
            .await?;
        if jobs.is_empty() {
            return Ok(None);
        }
        let results = futures::future::join_all(jobs.into_iter().map(|job| self.obtain(job))).await;
        let mut retry_at = 0;
        let mut error = None;
        for result in results {
            match result {
                Ok(delay) => retry_at = retry_at.max(delay),
                Err(e) => error = Some(e),
            }
        }
        if retry_at > 0 {
            self.state
                .store
                .run(move |s| s.set_setting(INDEXER_RETRY_KEY, Some(&retry_at.to_string())))
                .await?;
        }
        if let Some(e) = error {
            return Err(e);
        }
        Ok(Some(FETCH_INTERVAL))
    }

    async fn disk_has_room(&self) -> Result<bool, StoreError> {
        #[cfg(unix)]
        {
            let dir = self.state.cfg.nzb_dir.clone();
            let room = self
                .state
                .store
                .run(move |_| {
                    let storage = if dir.is_dir() {
                        &dir
                    } else {
                        dir.parent().unwrap_or(&dir)
                    };
                    let stat = rustix::fs::statvfs(storage)
                        .map_err(|e| StoreError::Invalid(format!("NZB disk space check: {e}")))?;
                    let available = stat.f_bavail.saturating_mul(stat.f_frsize);
                    let batch_bytes =
                        (FETCH_CONCURRENCY as u64) * (reborn_protocol::MAX_NZB_BYTES as u64);
                    Ok(available >= RESERVED_DISK_BYTES + batch_bytes)
                })
                .await?;
            if !room {
                tracing::warn!("external NZB downloads paused to reserve disk space");
            }
            Ok(room)
        }
        #[cfg(not(unix))]
        Ok(true)
    }

    async fn send_loop(&self) {
        loop {
            let delay = match self.send_next().await {
                Ok(Some(delay)) => delay,
                Ok(None) => SEND_IDLE_INTERVAL,
                Err(e) => {
                    tracing::error!(error = %e, "external NZB delivery failed");
                    ERROR_INTERVAL
                }
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
    }

    async fn send_next(&self) -> Result<Option<Duration>, StoreError> {
        if self.state.telegram.is_none() {
            return Ok(Some(IDLE_INTERVAL));
        }
        let (config, retry_at, job) = self
            .state
            .store
            .run(|s| {
                let config = telegram_config(s)?;
                let retry_at = s.external_nzb_telegram_retry_at()?;
                let job = if config.is_some() && retry_at.and_then(wait_remaining).is_none() {
                    s.next_external_nzb_to_send(now())?
                } else {
                    None
                };
                Ok((config, retry_at, job))
            })
            .await?;
        if let Some(wait) = retry_at.and_then(wait_remaining) {
            return Ok(Some(wait));
        }
        if let (Some(config), Some(job)) = (config, job) {
            let id = job
                .nzb_id
                .clone()
                .expect("store returned an NZB ready for Telegram");
            return self.send(job, &id, &config).await.map(Some);
        }
        Ok(None)
    }

    /// Processes one eligible job without polling. Useful for testing the
    /// queue's transitions against mock services.
    pub async fn step(&self) -> Result<Option<Duration>, StoreError> {
        let config = if self.state.telegram.is_some() {
            self.state.store.run(telegram_config).await?
        } else {
            None
        };
        let allow_send = config.is_some();
        let job = self
            .state
            .store
            .run(move |s| s.next_external_nzb(now(), allow_send))
            .await?;
        let Some(job) = job else {
            return Ok(None);
        };
        if let (Some(nzb_id), Some(config)) = (job.nzb_id.clone(), config) {
            return self.send(job, &nzb_id, &config).await.map(Some);
        }
        self.obtain(job)
            .await
            .map(|delay| wait_remaining(delay).or(Some(FETCH_INTERVAL)))
    }

    async fn obtain(&self, job: ExternalNzbJob) -> Result<i64, StoreError> {
        let xml = match self.fetch(&job.guid).await {
            Ok(xml) => xml,
            Err(error) => {
                let cooldown = if error.rate_limited {
                    now().saturating_add(error.retry.unwrap_or(30))
                } else {
                    0
                };
                let retry_at = error
                    .retry
                    .filter(|_| job.attempts + 1 < MAX_FETCH_ATTEMPTS)
                    .map(|delay| now().saturating_add(delay));
                self.state
                    .store
                    .run(move |s| {
                        s.record_external_nzb_failure(&job.guid, &error.message, retry_at, now())
                    })
                    .await?;
                return Ok(cooldown);
            }
        };
        let dir = self.state.cfg.nzb_dir.clone();
        let guid = job.guid.clone();
        match self
            .state
            .store
            .run(move |s| s.persist_external_nzb(&guid, &xml, &dir, now()))
            .await
        {
            Ok(_) => Ok(0),
            Err(StoreError::Invalid(error)) => {
                self.state
                    .store
                    .run(move |s| s.record_external_nzb_failure(&job.guid, &error, None, now()))
                    .await?;
                Ok(0)
            }
            Err(error) => Err(error),
        }
    }

    async fn fetch(&self, guid: &str) -> Result<String, FetchError> {
        let url = self
            .base
            .join(&format!("download/{guid}.nzb"))
            .map_err(|_| FetchError::invalid("invalid NZBIndex URL"))?;
        let mut response = self
            .http
            .get(url)
            .timeout(Duration::from_secs(90))
            .send()
            .await
            .map_err(|e| FetchError::retry(e.without_url().to_string(), 30))?;
        let path = response.url().path();
        if response.url().origin() != self.base.origin()
            || !path.ends_with(&format!("/download/{guid}.nzb"))
        {
            return Err(FetchError::invalid("unexpected NZBIndex download URL"));
        }
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let delay = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<i64>().ok())
                .filter(|delay| *delay > 0)
                .unwrap_or(30);
            let mut error = FetchError::retry("NZBIndex rate limited the queue", delay);
            error.rate_limited = true;
            return Err(error);
        }
        if status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT {
            return Err(FetchError::retry(format!("NZBIndex returned {status}"), 30));
        }
        if !status.is_success() {
            return Err(FetchError::invalid(format!("NZBIndex returned {status}")));
        }
        if response
            .content_length()
            .is_some_and(|size| size > reborn_protocol::MAX_NZB_BYTES as u64)
        {
            return Err(FetchError::invalid("NZB exceeds the import size limit"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| FetchError::retry(e.without_url().to_string(), 30))?
        {
            if bytes.len() + chunk.len() > reborn_protocol::MAX_NZB_BYTES {
                return Err(FetchError::invalid("NZB exceeds the import size limit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        reborn_nzb::decode_indexer_xml(bytes)
            .map_err(|error| FetchError::invalid(error.to_string()))
    }

    async fn send(
        &self,
        job: ExternalNzbJob,
        nzb_id: &str,
        config: &TelegramConfig,
    ) -> Result<Duration, StoreError> {
        let client = self.state.telegram.as_ref().expect("Telegram configured");
        let dir = self.state.cfg.nzb_dir.clone();
        let id = nzb_id.to_owned();
        let guid = job.guid.clone();
        let (path, media) = self
            .state
            .store
            .run(move |s| Ok((s.nzb_path(&dir, &id)?, s.external_nzb_media(&guid)?)))
            .await?;
        let xml = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(_) => {
                self.state
                    .store
                    .run(move |s| {
                        s.record_external_nzb_failure(
                            &job.guid,
                            "could not read the stored NZB",
                            None,
                            now(),
                        )
                    })
                    .await?;
                return Ok(Duration::ZERO);
            }
        };
        let (file_name, caption) =
            match external_nzb_document(&job.title, job.source.as_deref(), &media, &xml) {
                Ok(document) => document,
                Err(error) => {
                    self.state
                        .store
                        .run(move |s| {
                            s.record_external_nzb_failure(
                                &job.guid,
                                &error.to_string(),
                                None,
                                now(),
                            )
                        })
                        .await?;
                    return Ok(Duration::ZERO);
                }
            };
        let guid = job.guid.clone();
        self.state
            .store
            .run(move |s| s.mark_external_nzb_sending(&guid, now()))
            .await?;
        let outcome = client
            .send_external_nzb(config, &file_name, xml, &caption)
            .await;
        let delay = match &outcome {
            Err(TelegramError::RateLimited(seconds)) => Duration::from_secs(*seconds),
            Err(TelegramError::Network(_)) => ERROR_INTERVAL,
            _ => Duration::ZERO,
        };
        self.state
            .store
            .run(move |s| match outcome {
                Ok(message_id) => s.mark_external_nzb_sent(&job.guid, message_id, now()),
                Err(TelegramError::RateLimited(seconds)) => {
                    let wait = i64::try_from(seconds).unwrap_or(i64::MAX).max(1);
                    s.defer_external_nzb_send(&job.guid, now().saturating_add(wait), now())
                }
                Err(TelegramError::Network(error)) => {
                    s.mark_external_nzb_uncertain(&job.guid, &error, now())
                }
                Err(error) => {
                    s.record_external_nzb_failure(&job.guid, &error.to_string(), None, now())
                }
            })
            .await?;
        Ok(delay)
    }
}

fn wait_remaining(retry_at: i64) -> Option<Duration> {
    let remaining = retry_at.saturating_sub(now());
    (remaining > 0).then(|| Duration::from_secs(remaining.min(60) as u64))
}

#[cfg(test)]
mod tests {
    use reborn_nzb::decode_indexer_xml;

    #[test]
    fn decodes_nzbindex_latin1_headers_and_recovers_double_encoded_names() {
        let header = r#"<?xml version="1.0" encoding="iso-8859-1" ?>"#;
        let utf8 = format!("{header}<nzb>España</nzb>");
        let mislabeled = format!("{header}<nzb>EspaÃ±a</nzb>");
        let nested = mislabeled.bytes().map(char::from).collect::<String>();
        let latin1 = utf8
            .chars()
            .map(|c| u8::try_from(u32::from(c)).unwrap())
            .collect();
        for bytes in [
            utf8.into_bytes(),
            mislabeled.into_bytes(),
            nested.into_bytes(),
            latin1,
        ] {
            let decoded = decode_indexer_xml(bytes).unwrap();
            assert!(decoded.contains(r#"encoding="utf-8""#));
            assert!(decoded.contains("<nzb>España</nzb>"));
        }
    }
}
