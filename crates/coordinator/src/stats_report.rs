//! Community summary posted to a Telegram group, optionally to one forum
//! topic: published contents, total uploaded and the first ones of the
//! ranking, with what changed since the previous summary.
//!
//! Configured from the admin panel: chat and topic, at which hours it is sent
//! (Madrid time) and what it says ([`Options`]). It reuses the bot token of
//! the NZB backup. Without a chat id the task stays idle. Sending never
//! affects the rest of the coordinator: failures are only logged.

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

/// When the summary is sent and what it says (JSON [`Options`]).
pub const KEY_OPTIONS: &str = "telegram_stats_options";
/// Most ranking places in one message (Telegram cuts it at 4096 characters).
pub const MAX_TOP: u8 = 20;

/// Everything the administrator chooses about the summary. Missing fields
/// take their default, so options added later need no migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Local hours (in [`TIME_ZONE`]), 0 to 23. Empty = only by hand.
    pub hours: Vec<u8>,
    /// Places of the ranking shown (0 = no ranking).
    pub top: u8,
    /// «Contenidos» line.
    pub contents: bool,
    /// «Subido» line.
    pub uploaded: bool,
    /// Who is uploading at that moment, and the speed of everyone.
    pub now: bool,
    /// Contents of each person in the ranking.
    pub top_contents: bool,
    /// What changed since the previous summary: `(+…)` and ⬆️.
    pub gains: bool,
    /// Who uploaded the most since the previous summary.
    pub fastest: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            hours: vec![10, 22],
            top: 10,
            contents: true,
            uploaded: true,
            now: false,
            top_contents: true,
            gains: true,
            fastest: true,
        }
    }
}

impl Options {
    pub fn load(s: &Store) -> Result<Self, StoreError> {
        Ok(s.setting(KEY_OPTIONS)?
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default())
    }

    /// Hours in order and once each; an error for what cannot be sent.
    pub fn checked(mut self) -> Result<Self, &'static str> {
        if self.hours.iter().any(|h| *h > 23) {
            return Err("the summary's hours go from 0 to 23");
        }
        self.hours.sort_unstable();
        self.hours.dedup();
        if self.top > MAX_TOP {
            return Err("the summary shows at most 20 places of the ranking");
        }
        if self.top == 0 && !(self.contents || self.uploaded || self.now || self.fastest) {
            return Err("choose at least one line for the summary");
        }
        Ok(self)
    }
}

fn time_zone() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get(TIME_ZONE).unwrap_or(jiff::tz::TimeZone::UTC)
}

/// The slot instants (unix seconds) of the day before, the day of and the
/// day after `now`, in order.
fn slots_around(now: i64, hours: &[u8]) -> Vec<i64> {
    let tz = time_zone();
    let Ok(ts) = jiff::Timestamp::from_second(now) else {
        return Vec::new();
    };
    let today = ts.to_zoned_datetime(tz.clone()).date();
    let mut out = Vec::new();
    for day in [today.yesterday(), Ok(today), today.tomorrow()] {
        let Ok(day) = day else { continue };
        for &h in hours {
            if let Ok(z) = day.at(h as i8, 0, 0, 0).to_zoned_datetime(tz.clone()) {
                out.push(z.timestamp().as_second());
            }
        }
    }
    out
}

/// Start of the latest slot at or before `now`.
pub fn slot_start(now: i64, hours: &[u8]) -> i64 {
    slots_around(now, hours)
        .into_iter()
        .rfind(|&s| s <= now)
        .unwrap_or(now - now.rem_euclid(3600))
}

/// Seconds until the next slot (always > 0), `None` without hours.
pub fn secs_until_next_slot(now: i64, hours: &[u8]) -> Option<u64> {
    let next = slots_around(now, hours).into_iter().find(|&s| s > now)?;
    Some((next - now) as u64)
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
    /// Contents from the queue.
    pub contents: u64,
    /// Contents uploaded manually. `None` in summaries from before they were
    /// counted: the first one that does shows no jump for the old ones.
    #[serde(default)]
    pub manual_contents: Option<u64>,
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
            manual_contents: Some(snap.manual_contents),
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

/// Separates two blocks, whichever ones are shown.
fn blank_line(s: &mut String) {
    while !s.ends_with("\n\n") {
        s.push('\n');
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
pub fn render(
    snap: &CommunitySnapshot,
    prev: Option<&Previous>,
    now: i64,
    options: &Options,
) -> String {
    // Without hours the summaries are sent by hand: the last day counts.
    let (previous_slot, slot) = if options.hours.is_empty() {
        (now - 86_400, now)
    } else {
        let slot = slot_start(now, &options.hours);
        (slot_start(slot - 1, &options.hours), slot)
    };
    let prev = prev.filter(|p| p.hour >= previous_slot && p.hour <= slot);
    let gains = prev.filter(|_| options.gains);
    let mut s = format!("📊 <b>Reborn · {}</b>\n\n", local_time(now));

    if options.contents {
        let contents = snap.catalog.done + snap.manual_contents;
        s.push_str(&format!("🎬 Contenidos: <b>{}</b>", thousands(contents)));
        if let Some(p) = gains {
            let before = p.contents + p.manual_contents.unwrap_or(snap.manual_contents);
            if contents > before {
                s.push_str(&format!(" (+{})", thousands(contents - before)));
            }
        }
        s.push('\n');
    }
    if options.uploaded {
        s.push_str(&format!(
            "💾 Subido: <b>{}</b>",
            terabytes(snap.total_bytes_uploaded)
        ));
        if let Some(p) = gains
            && snap.total_bytes_uploaded > p.total_bytes
        {
            s.push_str(&format!(
                " (+{})",
                size(snap.total_bytes_uploaded - p.total_bytes)
            ));
        }
        s.push('\n');
    }
    if options.now {
        s.push_str(&format!(
            "🚀 Ahora: <b>{}</b> subiendo a {}/s\n",
            thousands(snap.uploading_now() as u64),
            size(snap.upload_bytes_per_sec)
        ));
    }

    let top: Vec<_> = snap
        .ranking_with_keys()
        .iter()
        .take(options.top.into())
        .collect();
    if options.top > 0 {
        blank_line(&mut s);
        s.push_str(&format!("🏆 <b>Top {}</b>\n", options.top));
        if top.is_empty() {
            s.push_str("Aún no ha subido nadie. ¿Quién abre el marcador?");
        }
    }
    for (key, e) in &top {
        let place = match e.position {
            1 => "🥇".to_string(),
            2 => "🥈".to_string(),
            3 => "🥉".to_string(),
            n => format!("{n}."),
        };
        s.push_str(&format!(
            "{place} <b>{}</b> — {}",
            name(e),
            terabytes(e.bytes_uploaded)
        ));
        if options.top_contents {
            s.push_str(&format!(" · {} contenidos", thousands(e.jobs_completed)));
        }
        let before = gains.and_then(|p| p.ranking.get(key));
        if let Some(b) = before
            && e.bytes_uploaded > b.bytes
        {
            s.push_str(&format!(" (+{})", size(e.bytes_uploaded - b.bytes)));
        }
        // climbed since the previous summary (or entered the remembered list)
        if gains.is_some() && before.is_none_or(|b| e.position < b.position) {
            s.push_str(" ⬆️");
        }
        s.push('\n');
    }

    // Who gained the most since the previous summary. Nobody can gain more than the whole
    // community did, and without a baseline for an entry its gain is unknown.
    if let Some(p) = prev.filter(|_| options.fastest) {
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
            blank_line(&mut s);
            s.push_str(&format!(
                "🔥 Más rápido desde las {}: <b>{}</b> (+{})",
                local_time(p.hour),
                name(e),
                size(gained)
            ));
        }
    }
    s.trim_end().to_string()
}

fn previous(s: &Store) -> Result<Option<Previous>, StoreError> {
    Ok(s.setting(KEY_LAST)?
        .and_then(|v| serde_json::from_str(&v).ok()))
}

/// The message these options would send now, without sending it.
pub fn preview(
    s: &Store,
    options: &Options,
    offline_after: i64,
    now: i64,
) -> Result<String, StoreError> {
    let snap = s.community_report(now, offline_after)?;
    Ok(render(&snap, previous(s)?.as_ref(), now, options))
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
    let loaded = store
        .run(move |s| {
            let Some(cfg) = config(s)? else {
                return Ok(None);
            };
            Ok(Some((
                cfg,
                previous(s)?,
                Options::load(s)?,
                s.community_report(now, offline_after)?,
            )))
        })
        .await
        .map_err(|e| e.to_string())?;
    let Some((cfg, prev, options, snap)) = loaded else {
        return Ok(false);
    };
    let hour = slot_start(now, &options.hours);
    if scheduled && prev.as_ref().is_some_and(|p| p.hour >= hour) {
        return Ok(false);
    }
    let text = render(&snap, prev.as_ref(), now, &options);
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

/// Sends the summary at every slot ([`Options::hours`]) while it is
/// configured. `changed` wakes it up when the hours may have changed.
pub fn spawn(
    store: Store,
    client: Arc<TelegramClient>,
    offline_after: i64,
    changed: Arc<tokio::sync::Notify>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let options = store.run(Options::load).await.unwrap_or_else(|e| {
                tracing::warn!(error = %e, "could not read the summary's options");
                Options::default()
            });
            let slot = async {
                match secs_until_next_slot(crate::api::now(), &options.hours) {
                    // a second late, so the clock is surely past the slot
                    Some(wait) => tokio::time::sleep(Duration::from_secs(wait + 1)).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = slot => {}
                _ = changed.notified() => continue,
            }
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
        let hours = &Options::default().hours;
        let slot_start = |now| slot_start(now, hours);
        let secs_until_next_slot = |now| secs_until_next_slot(now, hours).unwrap();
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
    #[test]
    fn the_hours_are_configurable() {
        let morning = 1_800_003_600; // 10:00 CET
        let hourly: Vec<u8> = (0..24).collect();
        assert_eq!(slot_start(morning + 1_801, &hourly), morning);
        assert_eq!(secs_until_next_slot(morning + 1_800, &hourly), Some(1_800));
        // midnight belongs to the next day
        assert_eq!(secs_until_next_slot(morning, &[0]), Some(14 * 3_600));
        assert_eq!(secs_until_next_slot(morning, &[]), None);
        // The clocks go forward on 2027-03-28: there is no 02:00 that day.
        let midnight = 1_806_188_400;
        assert_eq!(secs_until_next_slot(midnight + 3_600, &hourly), Some(3_600));
    }

    #[test]
    fn options_are_checked_and_old_ones_still_load() {
        let o: Options = serde_json::from_str(r#"{"hours":[22,8,22],"top":20}"#).unwrap();
        let o = o.checked().unwrap();
        assert_eq!((o.hours.as_slice(), o.top), (&[8, 22][..], 20));
        assert!(o.contents && o.fastest, "the rest keeps its default");
        let bad = |f: fn(&mut Options)| {
            let mut o = Options::default();
            f(&mut o);
            o.checked().is_err()
        };
        assert!(bad(|o| o.hours = vec![24]));
        assert!(bad(|o| o.top = 21));
        assert!(bad(|o| {
            (o.top, o.contents, o.uploaded, o.fastest) = (0, false, false, false);
        }));
        assert!(!bad(|o| o.hours.clear()), "only by hand");
    }
}
