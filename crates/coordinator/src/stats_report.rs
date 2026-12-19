//! Community summary posted twice a day (10:00 and 22:00, Madrid time) to a
//! Telegram group, optionally to one forum topic: published contents, total
//! uploaded and the top 3 of the ranking, with what changed since the
//! previous summary.
//!
//! Configured from the admin panel (chat id + topic id); it reuses the bot
//! token of the NZB backup. Without a chat id the task stays idle. Sending
//! never affects the rest of the coordinator: failures are only logged.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reborn_protocol::RankingEntry;
use serde::{Deserialize, Serialize};

use crate::store::{CommunitySnapshot, Store, StoreError};
use crate::telegram::{TelegramClient, TelegramConfig};

/// Group (or channel) that receives the summary.
pub const KEY_CHAT: &str = "telegram_stats_chat_id";
/// Forum topic inside that group (`message_thread_id`); absent = general.
pub const KEY_TOPIC: &str = "telegram_stats_topic_id";
/// Figures of the last scheduled summary (JSON [`Previous`]).
const KEY_LAST: &str = "telegram_stats_last";

/// Shown time zone; UTC if the system lacks time zone data.
const TIME_ZONE: &str = "Europe/Madrid";

/// Local hours (in [`TIME_ZONE`]) at which the summary is posted.
pub const SLOT_HOURS: [i8; 2] = [10, 22];

fn time_zone() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get(TIME_ZONE).unwrap_or(jiff::tz::TimeZone::UTC)
}

/// The slot instants (unix seconds) of the day before, the day of and the
/// day after `now`, in order.
fn slots_around(now: i64) -> Vec<i64> {
    let tz = time_zone();
    let Ok(ts) = jiff::Timestamp::from_second(now) else {
        return Vec::new();
    };
    let today = ts.to_zoned_datetime(tz.clone()).date();
    let mut out = Vec::new();
    for day in [today.yesterday(), Ok(today), today.tomorrow()] {
        let Ok(day) = day else { continue };
        for h in SLOT_HOURS {
            if let Ok(z) = day.at(h, 0, 0, 0).to_zoned_datetime(tz.clone()) {
                out.push(z.timestamp().as_second());
            }
        }
    }
    out
}

/// Start of the latest slot at or before `now`.
pub fn slot_start(now: i64) -> i64 {
    slots_around(now)
        .into_iter()
        .rfind(|&s| s <= now)
        .unwrap_or(now - now.rem_euclid(3600))
}

/// Seconds until the next slot (always > 0).
pub fn secs_until_next_slot(now: i64) -> u64 {
    let next = slots_around(now)
        .into_iter()
        .find(|&s| s > now)
        .unwrap_or(now + 3600 - now.rem_euclid(3600));
    (next - now) as u64
}

/// A topic id is a positive integer (`message_thread_id`).
pub fn valid_topic_id(t: &str) -> bool {
    let t = t.trim();
    (1..=12).contains(&t.len())
        && t.bytes().all(|b| b.is_ascii_digit())
        && t.parse::<i64>().is_ok_and(|n| n > 0)
}

#[derive(Debug, Clone)]
pub struct StatsConfig {
    pub telegram: TelegramConfig,
    pub topic: Option<i64>,
}

/// Bot token (shared with the NZB backup) plus the summary's chat and topic.
pub fn config(s: &Store) -> Result<Option<StatsConfig>, StoreError> {
    let (Some(token), Some(chat)) = (s.setting(crate::telegram::KEY_TOKEN)?, s.setting(KEY_CHAT)?)
    else {
        return Ok(None);
    };
    Ok(Some(StatsConfig {
        telegram: TelegramConfig {
            bot_token: reborn_core::Secret::new(token),
            chat_id: chat,
        },
        topic: s.setting(KEY_TOPIC)?.and_then(|t| t.trim().parse().ok()),
    }))
}

/// One ranking entry as remembered from the previous summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrevEntry {
    pub bytes: u64,
    pub position: u64,
}

/// Figures of the previous scheduled summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Previous {
    /// Start of the slot it was sent for (unix seconds). Named `hour`
    /// because summaries used to be hourly; the stored JSON keeps the name.
    pub hour: i64,
    pub contents: u64,
    pub total_bytes: u64,
    /// Ranking key → bytes and position.
    pub ranking: HashMap<String, PrevEntry>,
    /// Whether `ranking` holds every entry, so a key missing from it is
    /// someone who had uploaded nothing yet. Older summaries kept only the
    /// first 50: there a missing key says nothing about the previous hour.
    #[serde(default)]
    pub complete: bool,
}

impl Previous {
    pub fn of(snap: &CommunitySnapshot, hour: i64) -> Self {
        Self {
            hour,
            contents: snap.catalog.done,
            total_bytes: snap.total_bytes_uploaded,
            ranking: snap
                .ranking_with_keys()
                .iter()
                .map(|(k, e)| {
                    (
                        k.clone(),
                        PrevEntry {
                            bytes: e.bytes_uploaded,
                            position: e.position,
                        },
                    )
                })
                .collect(),
            complete: true,
        }
    }
}

/// `12345` → `12.345`.
fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('.');
        }
        out.push(c);
    }
    out
}

/// Decimal sizes with a comma (`1,23 TB`), as written in Spanish.
fn size(b: u64) -> String {
    const U: [(&str, f64); 4] = [("TB", 1e12), ("GB", 1e9), ("MB", 1e6), ("KB", 1e3)];
    for (unit, scale) in U {
        if b as f64 >= scale {
            return format!("{:.2} {unit}", b as f64 / scale).replace('.', ",");
        }
    }
    format!("{b} B")
}

/// Always in terabytes, since that is what the group compares.
fn terabytes(b: u64) -> String {
    format!("{:.2} TB", b as f64 / 1e12).replace('.', ",")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn local_time(now: i64) -> String {
    let Ok(ts) = jiff::Timestamp::from_second(now) else {
        return String::new();
    };
    match jiff::tz::TimeZone::get(TIME_ZONE) {
        Ok(tz) => ts.to_zoned_datetime(tz).strftime("%H:%M").to_string(),
        Err(_) => ts.strftime("%H:%M UTC").to_string(),
    }
}

fn name(e: &RankingEntry) -> String {
    match &e.nick {
        Some(n) => escape(n),
        None => "Anónimos".into(),
    }
}

/// The message. `prev` gives the gains when it is from the previous slot or
/// later (a summary saved by an hourly coordinator also counts).
pub fn render(snap: &CommunitySnapshot, prev: Option<&Previous>, now: i64) -> String {
    let slot = slot_start(now);
    let previous_slot = slot_start(slot - 1);
    let prev = prev.filter(|p| p.hour >= previous_slot && p.hour <= slot);
    let mut s = format!("📊 <b>Reborn · {}</b>\n\n", local_time(now));

    s.push_str(&format!(
        "🎬 Contenidos: <b>{}</b>",
        thousands(snap.catalog.done)
    ));
    if let Some(p) = prev
        && snap.catalog.done > p.contents
    {
        s.push_str(&format!(
            " (+{})",
            thousands(snap.catalog.done - p.contents)
        ));
    }
    s.push_str(&format!(
        "\n💾 Subido: <b>{}</b>",
        terabytes(snap.total_bytes_uploaded)
    ));
    if let Some(p) = prev
        && snap.total_bytes_uploaded > p.total_bytes
    {
        s.push_str(&format!(
            " (+{})",
            size(snap.total_bytes_uploaded - p.total_bytes)
        ));
    }

    s.push_str("\n\n🏆 <b>Top 3</b>\n");
    let top: Vec<_> = snap.ranking_with_keys().iter().take(3).collect();
    if top.is_empty() {
        s.push_str("Aún no ha subido nadie. ¿Quién abre el marcador?");
    }
    for (key, e) in &top {
        let medal = match e.position {
            1 => "🥇",
            2 => "🥈",
            _ => "🥉",
        };
        s.push_str(&format!(
            "{medal} <b>{}</b> — {} · {} contenidos",
            name(e),
            terabytes(e.bytes_uploaded),
            thousands(e.jobs_completed)
        ));
        let before = prev.and_then(|p| p.ranking.get(key));
        if let Some(b) = before
            && e.bytes_uploaded > b.bytes
        {
            s.push_str(&format!(" (+{})", size(e.bytes_uploaded - b.bytes)));
        }
        // climbed since the previous summary (or entered the remembered list)
        if prev.is_some() && before.is_none_or(|b| e.position < b.position) {
            s.push_str(" ⬆️");
        }
        s.push('\n');
    }

    // Who gained the most since the previous summary. Nobody can gain more than the whole
    // community did, and without a baseline for an entry its gain is unknown.
    if let Some(p) = prev {
        let community = snap.total_bytes_uploaded.saturating_sub(p.total_bytes);
        let best = snap
            .ranking_with_keys()
            .iter()
            .filter_map(|(k, e)| {
                let before = match p.ranking.get(k) {
                    Some(b) => b.bytes,
                    None if p.complete => 0,
                    None => return None,
                };
                let gained = e.bytes_uploaded.saturating_sub(before).min(community);
                (gained > 0).then_some((gained, e))
            })
            .max_by_key(|(g, e)| (*g, std::cmp::Reverse(e.position)));
        if let Some((gained, e)) = best {
            s.push_str(&format!(
                "\n🔥 Más rápido desde las {}: <b>{}</b> (+{})",
                local_time(p.hour),
                name(e),
                size(gained)
            ));
        }
    }
    s.trim_end().to_string()
}

/// Builds and sends the summary. `scheduled` summaries are sent at most
/// once per slot (a restart does not repeat one) and become the baseline
/// for the next slot's gains; manual ones (the admin's "send now") do not.
/// Returns whether a message was sent.
pub async fn send(
    store: &Store,
    client: &TelegramClient,
    offline_after: i64,
    now: i64,
    scheduled: bool,
) -> Result<bool, String> {
    let hour = slot_start(now);
    let loaded = store
        .run(move |s| {
            let Some(cfg) = config(s)? else {
                return Ok(None);
            };
            let prev: Option<Previous> = s
                .setting(KEY_LAST)?
                .and_then(|v| serde_json::from_str(&v).ok());
            Ok(Some((cfg, prev, s.community_report(now, offline_after)?)))
        })
        .await
        .map_err(|e| e.to_string())?;
    let Some((cfg, prev, snap)) = loaded else {
        return Ok(false);
    };
    if scheduled && prev.as_ref().is_some_and(|p| p.hour >= hour) {
        return Ok(false);
    }
    let text = render(&snap, prev.as_ref(), now);
    client
        .send_html(&cfg.telegram, cfg.topic, &text)
        .await
        .map_err(|e| e.to_string())?;
    if scheduled {
        let last = serde_json::to_string(&Previous::of(&snap, hour)).map_err(|e| e.to_string())?;
        store
            .run(move |s| s.set_setting(KEY_LAST, Some(&last)))
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(true)
}

/// Sends the summary at every slot ([`SLOT_HOURS`]) while it is configured.
pub fn spawn(
    store: Store,
    client: Arc<TelegramClient>,
    offline_after: i64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            // a second late, so the clock is surely past the slot
            let wait = secs_until_next_slot(crate::api::now()) + 1;
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let now = crate::api::now();
            match send(&store, &client, offline_after, now, true).await {
                Ok(true) => tracing::info!("Telegram summary sent"),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "Telegram summary failed");
                    let detail = e.clone();
                    let _ = store
                        .run(move |s| {
                            s.log_event(None, "telegram_stats_failed", Some(&detail), now);
                            Ok(())
                        })
                        .await;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_234_567), "1.234.567");
        assert_eq!(size(1_500_000_000), "1,50 GB");
        assert_eq!(size(512), "512 B");
        assert_eq!(terabytes(123_450_000_000_000), "123,45 TB");
        assert_eq!(escape("<a&b>"), "&lt;a&amp;b&gt;");
        assert!(valid_topic_id("42"));
        assert!(!valid_topic_id("0"));
        assert!(!valid_topic_id("-5"));
        assert!(!valid_topic_id("abc"));
    }

    #[test]
    fn slots_at_ten_and_twenty_two_madrid_time() {
        // 2027-01-15 10:00 and 22:00 CET (UTC+1)
        let morning = 1_800_003_600;
        let evening = 1_800_046_800;
        assert_eq!(slot_start(morning), morning);
        assert_eq!(slot_start(morning + 5), morning);
        assert_eq!(slot_start(morning - 1), evening - 86_400);
        assert_eq!(slot_start(evening + 3_600), evening);
        assert_eq!(secs_until_next_slot(morning), 12 * 3_600);
        assert_eq!(secs_until_next_slot(morning - 1), 1);
        assert_eq!(secs_until_next_slot(evening + 1), 12 * 3_600 - 1);
        // 2027-07-01 10:00 CEST (UTC+2)
        assert_eq!(slot_start(1_814_428_800 + 60), 1_814_428_800);
        // The clocks go forward on 2027-03-28: 22:00 CET → 10:00 CEST is 11 h.
        assert_eq!(secs_until_next_slot(1_806_181_200), 11 * 3_600);
        assert_eq!(slot_start(1_806_220_800 - 1), 1_806_181_200);
    }
}
