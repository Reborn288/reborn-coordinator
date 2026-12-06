//! Optional backup of every generated NZB to a Telegram chat (bot API
//! `sendDocument`). Configured from the admin panel: bot token (secret,
//! write-only) and chat id. Delivery never blocks or fails a completion.

use reborn_core::Secret;
use reborn_providers::net_guard::{NetPolicy, guarded_client};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use data_encoding::HEXLOWER;
use reborn_nzb::published_file_name;

pub const KEY_TOKEN: &str = "telegram_bot_token";
pub const KEY_CHAT: &str = "telegram_chat_id";

/// Telegram's limit for documents sent by bots.
pub const MAX_DOCUMENT_BYTES: usize = 50 * 1024 * 1024;
/// Telegram's limit for a document caption.
const MAX_CAPTION_CHARS: usize = 1024;

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub bot_token: Secret,
    pub chat_id: String,
}

/// Where the bot API lives; overridable for tests.
#[derive(Debug, Clone)]
pub struct TelegramEndpoint {
    pub api_base: String,
    pub policy: NetPolicy,
    pub retry_delays: Vec<Duration>,
}

impl Default for TelegramEndpoint {
    fn default() -> Self {
        Self {
            api_base: "https://api.telegram.org".into(),
            policy: NetPolicy::STRICT,
            retry_delays: vec![
                Duration::from_secs(5),
                Duration::from_secs(30),
                Duration::from_secs(120),
            ],
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TelegramError {
    #[error("Telegram rejected the request: {0}")]
    Rejected(String),
    #[error("Telegram is rate limiting; retry in {0} s")]
    RateLimited(u64),
    #[error("network: {0}")]
    Network(String),
}

impl TelegramError {
    fn retryable(&self) -> bool {
        !matches!(self, TelegramError::Rejected(_))
    }
}

/// A chat id is a number (groups are negative) or `@channelusername`.
pub fn valid_chat_id(id: &str) -> bool {
    let id = id.trim();
    let numeric = id
        .strip_prefix('-')
        .unwrap_or(id)
        .bytes()
        .all(|b| b.is_ascii_digit())
        && !id.trim_start_matches('-').is_empty()
        && id.len() <= 20;
    let username = id.strip_prefix('@').is_some_and(|u| {
        (5..=32).contains(&u.len()) && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    });
    numeric || username
}

/// Bot tokens look like `123456789:AA…` (digits, colon, 30+ url-safe chars).
pub fn valid_bot_token(t: &str) -> bool {
    match t.trim().split_once(':') {
        Some((id, rest)) => {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && rest.len() >= 30
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }
        None => false,
    }
}

/// File in the NZB backup message.
#[derive(Debug, Clone)]
pub struct BackupFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

pub fn human_size(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.2} {}", U[i])
    }
}

/// Safe file name for the attached `.nzb`.
pub fn nzb_file_name(title: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim().trim_matches('.').trim();
    let base: String = if clean.is_empty() {
        "reborn".into()
    } else {
        clean.chars().take(120).collect()
    };
    format!("{base}.nzb")
}

/// Caption: title, totals and every file with size and SHA-256.
pub fn caption(title: &str, files: &[BackupFile], published_at: i64) -> String {
    let total: u64 = files.iter().map(|f| f.size).sum();
    let when = jiff::Timestamp::from_second(published_at)
        .map(|t| t.strftime("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default();
    let mut s = format!(
        "📦 {title}\n{} · {} · {when}\n",
        if files.len() == 1 {
            "1 archivo".to_string()
        } else {
            format!("{} archivos", files.len())
        },
        human_size(total)
    );
    match files {
        // One file: its name and size are already in the header.
        [f] if f.name == title => s.push_str(&format!("\nSHA-256 {}", f.sha256)),
        [f] => s.push_str(&format!("\n{}\nSHA-256 {}", f.name, f.sha256)),
        _ => {
            for f in files {
                s.push_str(&format!(
                    "\n• {} — {}\n  SHA-256 {}",
                    f.name,
                    human_size(f.size),
                    f.sha256
                ));
            }
        }
    }
    if s.chars().count() > MAX_CAPTION_CHARS {
        s = s.chars().take(MAX_CAPTION_CHARS - 1).collect::<String>() + "…";
    }
    s
}

/// Filename and caption for an externally sourced NZB.
pub fn external_nzb_document(
    title: &str,
    source: Option<&str>,
    media: &[crate::media::MediaMeta],
    xml: &[u8],
) -> Result<(String, String), reborn_nzb::NzbError> {
    let nzb = reborn_nzb::Nzb::parse(xml)?;
    let named_video = nzb.files.iter().filter_map(|file| {
        let name = published_file_name(&file.subject);
        let (_, ext) = name.rsplit_once('.')?;
        [
            "mkv", "mp4", "avi", "m4v", "ts", "m2ts", "mov", "wmv", "webm", "mpg", "mpeg",
        ]
        .iter()
        .any(|video| ext.eq_ignore_ascii_case(video))
        .then_some(name)
    });
    let mut videos = named_video.take(2).collect::<Vec<_>>();
    if let [file] = nzb.files.as_slice() {
        videos = vec![published_file_name(&file.subject)];
    }
    let original = match videos.as_slice() {
        [name] if !name.is_empty() => Some(*name),
        _ => None,
    };
    let base = original
        .and_then(|name| name.rsplit_once('.').map(|(stem, _)| stem))
        .or(original)
        .unwrap_or(title);
    let file_name = nzb_file_name(base);
    let heading: String = original.unwrap_or(title).chars().take(360).collect();
    let mut caption = format!("📦 {heading}\nNZB externo");
    if let Some(source) = source {
        caption.push_str(&format!(" · Origen: {source}"));
    }
    let count = nzb.files.len();
    let files = if count == 1 { "archivo" } else { "archivos" };
    let total = nzb
        .files
        .iter()
        .flat_map(|file| &file.segments)
        .fold(0u64, |sum, segment| sum.saturating_add(segment.bytes));
    caption.push_str(&format!(
        "\n{count} {files} · {} anunciados",
        human_size(total)
    ));
    if let Some(when) = nzb
        .files
        .iter()
        .filter(|file| file.date > 0)
        .map(|file| file.date)
        .min()
        .and_then(|date| jiff::Timestamp::from_second(date).ok())
    {
        caption.push_str(&format!(" · {}", when.strftime("%Y-%m-%d %H:%M UTC")));
    }
    caption.push_str(&format!(
        "\nSHA-256 del NZB {}",
        HEXLOWER.encode(&Sha256::digest(xml))
    ));
    for meta in media {
        if caption.encode_utf16().count() >= MAX_CAPTION_CHARS {
            break;
        }
        caption.push_str(&format!("\nTMDB {}", meta.tmdb_id));
        if let (Some(season), Some(episode)) = (meta.season, meta.episode) {
            caption.push_str(&format!(" · S{season:02}E{episode:02}"));
        }
        caption.push_str(&format!(" · {} · Audio: {}", meta.quality, meta.audio));
    }
    for file in &nzb.files {
        if caption.encode_utf16().count() >= MAX_CAPTION_CHARS {
            break;
        }
        let name = published_file_name(&file.subject);
        if !name.is_empty() && Some(name) != original {
            caption.push_str("\n• ");
            caption.extend(name.chars().take(MAX_CAPTION_CHARS));
        }
    }
    if caption.encode_utf16().count() > MAX_CAPTION_CHARS {
        let mut units = 0;
        if let Some((end, _)) = caption.char_indices().find(|&(_, c)| {
            units += c.len_utf16();
            units >= MAX_CAPTION_CHARS
        }) {
            caption.truncate(end);
            caption.push('…');
        }
    }
    Ok((file_name, caption))
}

pub struct TelegramClient {
    http: reqwest::Client,
    endpoint: TelegramEndpoint,
    /// One limiter per chat: Telegram limits each chat separately, so the
    /// hourly summary to its group never waits behind NZB backups to another.
    pacing: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<TelegramPacing>>>>,
}

#[derive(Default)]
struct TelegramPacing {
    last_started: Option<tokio::time::Instant>,
    last_spacing: Duration,
    cooldown_until: Option<tokio::time::Instant>,
}

impl TelegramPacing {
    fn rate_limited(&mut self, body: &serde_json::Value, header: Option<u64>) -> TelegramError {
        let seconds = body["parameters"]["retry_after"]
            .as_u64()
            .or(header)
            .unwrap_or(30)
            .clamp(1, u64::from(u32::MAX));
        self.cooldown_until = Some(tokio::time::Instant::now() + Duration::from_secs(seconds));
        TelegramError::RateLimited(seconds)
    }
}

fn retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

fn send_spacing(chat_id: &str) -> Duration {
    // Telegram allows roughly one message per second in private chats, but
    // groups are limited to 20 per minute. Usernames are ambiguous, so use
    // the conservative group spacing for them too.
    if chat_id.trim().starts_with('-') || chat_id.trim().starts_with('@') {
        Duration::from_millis(3100)
    } else {
        Duration::from_millis(1050)
    }
}

impl TelegramClient {
    pub fn new(endpoint: TelegramEndpoint) -> Result<Self, TelegramError> {
        let http = guarded_client(endpoint.policy, reborn_providers::http::USER_AGENT)
            .map_err(|e| TelegramError::Network(e.to_string()))?;
        Ok(Self {
            http,
            endpoint,
            pacing: std::sync::Mutex::new(HashMap::new()),
        })
    }

    fn url(&self, cfg: &TelegramConfig, method: &str) -> String {
        format!(
            "{}/bot{}/{method}",
            self.endpoint.api_base.trim_end_matches('/'),
            cfg.bot_token.expose()
        )
    }

    async fn begin_send(&self, chat_id: &str) -> tokio::sync::OwnedMutexGuard<TelegramPacing> {
        let limiter = Arc::clone(
            self.pacing
                .lock()
                .unwrap()
                .entry(chat_id.trim().to_string())
                .or_default(),
        );
        let mut pacing = limiter.lock_owned().await;
        let spacing = send_spacing(chat_id).max(pacing.last_spacing);
        let now = tokio::time::Instant::now();
        let spaced_start = pacing.last_started.map(|t| t + spacing);
        let next_start = match (spaced_start, pacing.cooldown_until) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, b) => b,
        };
        if let Some(next) = next_start.filter(|next| *next > now) {
            tokio::time::sleep_until(next).await;
        }
        pacing.last_started = Some(tokio::time::Instant::now());
        pacing.last_spacing = send_spacing(chat_id);
        pacing.cooldown_until = None;
        pacing
    }

    async fn call(&self, chat_id: &str, req: reqwest::RequestBuilder) -> Result<(), TelegramError> {
        let mut pacing = self.begin_send(chat_id).await;
        // `without_url`: the URL contains the bot token.
        let r = req
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| TelegramError::Network(e.without_url().to_string()))?;
        let status = r.status().as_u16();
        let retry_after = retry_after_header(r.headers());
        let body: serde_json::Value = r.json().await.unwrap_or_default();
        if status == 200 && body["ok"] == true {
            return Ok(());
        }
        if status == 429 {
            return Err(pacing.rate_limited(&body, retry_after));
        }
        let desc = body["description"]
            .as_str()
            .unwrap_or("unknown error")
            .chars()
            .take(200)
            .collect::<String>();
        let e = format!("HTTP {status}: {}", reborn_core::redact(&desc));
        if status >= 500 {
            Err(TelegramError::Network(e))
        } else {
            Err(TelegramError::Rejected(e))
        }
    }

    async fn call_document(
        &self,
        chat_id: &str,
        req: reqwest::RequestBuilder,
    ) -> Result<i64, TelegramError> {
        let mut pacing = self.begin_send(chat_id).await;
        // The request URL contains the bot token, so never include it in errors.
        let response = req
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| TelegramError::Network(e.without_url().to_string()))?;
        let status = response.status().as_u16();
        let retry_after = retry_after_header(response.headers());
        let body = response.json::<serde_json::Value>().await;
        if status == 429 {
            return Err(pacing.rate_limited(&body.unwrap_or_default(), retry_after));
        }
        let body =
            body.map_err(|_| TelegramError::Network("could not parse Telegram response".into()))?;
        if status == 200 && body["ok"] == true {
            return body["result"]["message_id"]
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| {
                    TelegramError::Network("Telegram response lacks message_id".into())
                });
        }
        let desc = body["description"]
            .as_str()
            .unwrap_or("unknown error")
            .chars()
            .take(200)
            .collect::<String>();
        let error = format!("HTTP {status}: {}", reborn_core::redact(&desc));
        if status >= 500 {
            Err(TelegramError::Network(error))
        } else {
            Err(TelegramError::Rejected(error))
        }
    }

    pub async fn send_message(
        &self,
        cfg: &TelegramConfig,
        text: &str,
    ) -> Result<(), TelegramError> {
        let req = self
            .http
            .post(self.url(cfg, "sendMessage"))
            .json(&serde_json::json!({
                "chat_id": cfg.chat_id,
                "text": text,
                "disable_web_page_preview": true,
            }));
        self.call(&cfg.chat_id, req).await
    }

    /// Sends an HTML-formatted message, optionally to a forum topic
    /// (`message_thread_id`) of a group with topics enabled.
    pub async fn send_html(
        &self,
        cfg: &TelegramConfig,
        topic: Option<i64>,
        html: &str,
    ) -> Result<(), TelegramError> {
        let mut body = serde_json::json!({
            "chat_id": cfg.chat_id,
            "text": html,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
        });
        if let Some(topic) = topic {
            body["message_thread_id"] = topic.into();
        }
        let req = self.http.post(self.url(cfg, "sendMessage")).json(&body);
        self.call(&cfg.chat_id, req).await
    }

    pub async fn send_document(
        &self,
        cfg: &TelegramConfig,
        file_name: &str,
        bytes: Vec<u8>,
        caption: &str,
    ) -> Result<(), TelegramError> {
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(file_name.to_string())
            .mime_str("application/x-nzb")
            .map_err(|e| TelegramError::Network(e.to_string()))?;
        let form = reqwest::multipart::Form::new()
            .text("chat_id", cfg.chat_id.clone())
            .text("caption", caption.to_string())
            .part("document", part);
        self.call(
            &cfg.chat_id,
            self.http
                .post(self.url(cfg, "sendDocument"))
                .multipart(form),
        )
        .await
    }

    /// Sends an externally queued NZB once and returns Telegram's message id.
    /// No text fallback is used because successful delivery requires the file.
    pub async fn send_external_nzb(
        &self,
        cfg: &TelegramConfig,
        file_name: &str,
        xml: Vec<u8>,
        caption: &str,
    ) -> Result<i64, TelegramError> {
        if xml.len() > MAX_DOCUMENT_BYTES {
            return Err(TelegramError::Rejected(format!(
                "document exceeds Telegram limit ({} bytes)",
                xml.len()
            )));
        }
        let part = reqwest::multipart::Part::bytes(xml)
            .file_name(file_name.to_owned())
            .mime_str("application/x-nzb")
            .map_err(|_| TelegramError::Network("could not prepare NZB document".into()))?;
        let form = reqwest::multipart::Form::new()
            .text("chat_id", cfg.chat_id.clone())
            .text("caption", caption.to_string())
            .part("document", part);
        self.call_document(
            &cfg.chat_id,
            self.http
                .post(self.url(cfg, "sendDocument"))
                .multipart(form),
        )
        .await
    }

    /// Sends the NZB with retries. NZBs over Telegram's limit are announced
    /// with a text message instead (the NZB stays in the coordinator).
    pub async fn backup_nzb(
        &self,
        cfg: &TelegramConfig,
        title: &str,
        xml: Vec<u8>,
        caption: &str,
    ) -> Result<(), TelegramError> {
        let mut delays = self.endpoint.retry_delays.iter();
        loop {
            let r = if xml.len() > MAX_DOCUMENT_BYTES {
                self.send_message(
                    cfg,
                    &format!("{caption}\n\n(NZB de {} — demasiado grande para Telegram; descárgalo del coordinador)", human_size(xml.len() as u64)),
                )
                .await
            } else {
                self.send_document(cfg, &nzb_file_name(title), xml.clone(), caption)
                    .await
            };
            match r {
                Ok(()) => return Ok(()),
                Err(e) if e.retryable() => match delays.next() {
                    Some(d) => {
                        let wait = match &e {
                            TelegramError::RateLimited(s) => Duration::from_secs(*s).max(*d),
                            _ => *d,
                        };
                        tracing::warn!(error = %e, "Telegram backup failed; retrying");
                        tokio::time::sleep(wait).await;
                    }
                    None => return Err(e),
                },
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ids_and_tokens() {
        assert!(valid_chat_id("-1001234567890"));
        assert!(valid_chat_id("@mi_canal"));
        assert!(!valid_chat_id("-"));
        assert!(!valid_chat_id("hola mundo"));
        assert!(valid_bot_token(
            "123456:ABCdefGhIJKlmnoPQRstuVWXyz0123456789"
        ));
        assert!(!valid_bot_token("123456"));
        assert!(!valid_bot_token("abc:ABCdefGhIJKlmnoPQRstuVWXyz0123456789"));
    }

    #[test]
    fn caption_and_file_name() {
        let files = vec![BackupFile {
            name: "Atmósfera cero (1981).mkv".into(),
            size: 5_210_277_942,
            sha256: "ab".repeat(32),
        }];
        let c = caption("Atmósfera cero (1981).mkv", &files, 1_796_000_000);
        assert!(c.contains("1 archivo · 5.21 GB"), "{c}");
        assert!(c.contains(&"ab".repeat(32)));
        // A single file named like the title is not listed again.
        assert_eq!(c.matches("Atmósfera cero").count(), 1, "{c}");
        assert_eq!(nzb_file_name("a/b:c"), "a_b_c.nzb");
        assert_eq!(nzb_file_name("  "), "reborn.nzb");
        let many: Vec<_> = (0..100)
            .map(|i| BackupFile {
                name: format!("f{i}"),
                size: 1,
                sha256: "0".repeat(64),
            })
            .collect();
        assert!(caption("t", &many, 0).chars().count() <= MAX_CAPTION_CHARS);
    }

    #[test]
    fn external_caption_includes_names_and_distinguishes_the_nzb_hash() {
        let media = crate::media::MediaMeta {
            kind: crate::media::Kind::Movie,
            tmdb_id: 42,
            season: None,
            episode: None,
            quality: "1080p".into(),
            audio: "Español".into(),
        };
        let xml = br#"<nzb><file subject="&quot;Pelicula [1080p].mkv&quot;" date="1796000000">
<groups><group>alt.test</group></groups><segments><segment bytes="123" number="1">a@b</segment></segments>
</file></nzb>"#;
        let (name, text) =
            external_nzb_document("Película", Some("indexador"), &[media], xml).unwrap();
        assert_eq!(name, "Pelicula [1080p].nzb");
        assert!(text.contains("Pelicula [1080p].mkv"));
        assert!(text.contains("NZB externo"));
        assert!(text.contains("Origen: indexador"));
        assert!(text.contains("1 archivo · 123 B anunciados"));
        assert!(text.contains("UTC"));
        assert!(text.contains("TMDB 42"));
        assert!(text.contains("1080p"));
        assert!(text.contains("Español"));
        assert!(text.contains(&format!(
            "SHA-256 del NZB {}",
            HEXLOWER.encode(&Sha256::digest(xml))
        )));
    }
}
