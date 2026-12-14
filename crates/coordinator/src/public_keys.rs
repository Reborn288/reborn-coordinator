//! In-memory side of the public API keys (see [`crate::store::ApiKey`]):
//! the keys by hash, the per-key limits and the usage counters. Nothing here
//! touches the database on a request; the usage is written in batches by
//! [`PublicKeys::take_usage`] (every minute, and before the panel reads it).

use crate::store::{ApiKey, ApiKeyUsage, ApiKeyUsageBatch, hash_token, public_day};
use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

/// Requests that may arrive at once, for a limit of `per_minute`: a sixth
/// of the minute's allowance (20 for 120/min), at least 5.
pub fn burst_for(per_minute: u32) -> f64 {
    f64::from((per_minute / 6).max(5).min(per_minute.max(1)))
}

/// Token-bucket limiter per key: up to [`burst_for`] requests at once, then
/// `per_minute / 60` per second. Unlike a counter per fixed minute, it never
/// lets a whole minute's allowance (or two, across the edge of the window)
/// through in a single second.
pub struct Buckets<K> {
    map: Mutex<HashMap<K, (f64, Instant)>>,
}

impl<K: Hash + Eq + Clone> Default for Buckets<K> {
    fn default() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Hash + Eq + Clone> Buckets<K> {
    /// Takes one token for `key`; `Some(seconds to wait)` when there is none.
    pub fn hit(&self, key: &K, per_minute: u32) -> Option<u64> {
        self.hit_at(key, per_minute, Instant::now())
    }

    pub fn hit_at(&self, key: &K, per_minute: u32, now: Instant) -> Option<u64> {
        let rate = f64::from(per_minute.max(1)) / 60.0;
        let burst = burst_for(per_minute);
        let mut m = self.map.lock().unwrap();
        if m.len() > 100_000 {
            // full buckets carry no state worth keeping
            m.retain(|_, (tokens, at)| {
                *tokens + now.saturating_duration_since(*at).as_secs_f64() * rate < burst
            });
        }
        let e = m.entry(key.clone()).or_insert((burst, now));
        let elapsed = now.saturating_duration_since(e.1).as_secs_f64();
        e.0 = (e.0 + elapsed * rate).min(burst);
        e.1 = now;
        if e.0 >= 1.0 {
            e.0 -= 1.0;
            None
        } else {
            Some(((1.0 - e.0) / rate).ceil().max(1.0) as u64)
        }
    }
}

/// Address used to limit requests without a key: an IPv6 client usually
/// owns a whole /64, so it counts as one.
pub fn limit_addr(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

/// What a request counts as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    Search,
    List,
    Grab,
    /// `t=caps`: allowed to any valid key, not counted.
    Caps,
}

/// Why a key cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Missing,
    Unknown,
    Disabled,
    /// The key may not do this (`can_search` / `can_get`).
    NotAllowed,
    /// Requests per minute used up; seconds until the next one is allowed.
    RateLimited(u64),
    /// Downloads of the day used up; seconds until the next UTC day.
    GrabLimit(u64),
}

#[derive(Default)]
struct Pending {
    days: HashMap<i64, ApiKeyUsage>,
    last_used_at: Option<i64>,
    last_ip: Option<String>,
    last_ua: Option<String>,
}

pub struct PublicKeys {
    default_per_minute: u32,
    keys: RwLock<HashMap<String, Arc<ApiKey>>>,
    minute: Buckets<String>,
    /// NZB downloads of the current UTC day per key (persisted + pending).
    grabs_today: Mutex<(i64, HashMap<String, i64>)>,
    pending: Mutex<HashMap<String, Pending>>,
}

impl PublicKeys {
    pub fn new(default_per_minute: u32) -> Self {
        Self {
            default_per_minute,
            keys: RwLock::new(HashMap::new()),
            minute: Buckets::default(),
            grabs_today: Mutex::new((i64::MIN, HashMap::new())),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Replaces the cached keys (after a change in the panel).
    pub fn set_keys(&self, keys: Vec<(String, ApiKey)>) {
        let map = keys.into_iter().map(|(h, k)| (h, Arc::new(k))).collect();
        *self.keys.write().unwrap() = map;
    }

    /// Seeds today's download counts from the database (at start-up).
    pub fn seed_grabs(&self, day: i64, counts: impl IntoIterator<Item = (String, i64)>) {
        let mut g = self.grabs_today.lock().unwrap();
        *g = (day, counts.into_iter().collect());
    }

    pub fn len(&self) -> usize {
        self.keys.read().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The key behind `secret`, if it exists (whatever its state).
    pub fn lookup(&self, secret: &str) -> Option<Arc<ApiKey>> {
        if secret.is_empty() || secret.len() > 200 {
            return None;
        }
        self.keys.read().unwrap().get(&hash_token(secret)).cloned()
    }

    /// Checks `secret` for `what` and counts the request against the key's
    /// limit per minute. A download is counted by [`Self::count`] only once
    /// it is served; here only the day's allowance is checked.
    pub fn check(
        &self,
        secret: Option<&str>,
        what: Use,
        now: i64,
        ip: &str,
        ua: Option<&str>,
    ) -> Result<Arc<ApiKey>, Refusal> {
        let secret = secret.map(str::trim).filter(|s| !s.is_empty());
        let Some(secret) = secret else {
            return Err(Refusal::Missing);
        };
        let key = self.lookup(secret).ok_or(Refusal::Unknown)?;
        if key.disabled {
            return Err(Refusal::Disabled);
        }
        let allowed = match what {
            Use::Caps => true,
            Use::Search | Use::List => key.can_search,
            Use::Grab => key.can_get,
        };
        if !allowed {
            return Err(Refusal::NotAllowed);
        }
        self.touch(&key.id, now, ip, ua);
        let max = key
            .per_minute
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(self.default_per_minute);
        if let Some(wait) = self.minute.hit(&key.id, max) {
            self.bump(&key.id, now, |u| u.limited += 1);
            return Err(Refusal::RateLimited(wait));
        }
        if what == Use::Grab
            && let Some(limit) = key.grabs_per_day
            && self.grabs_today(&key.id, now) >= limit
        {
            self.bump(&key.id, now, |u| u.limited += 1);
            return Err(Refusal::GrabLimit(secs_to_next_day(now)));
        }
        Ok(key)
    }

    /// Counts a served request.
    pub fn count(&self, key_id: &str, what: Use, now: i64) {
        match what {
            Use::Search => self.bump(key_id, now, |u| u.searches += 1),
            Use::List => self.bump(key_id, now, |u| u.lists += 1),
            Use::Grab => {
                self.bump(key_id, now, |u| u.grabs += 1);
                let day = public_day(now);
                let mut g = self.grabs_today.lock().unwrap();
                if g.0 != day {
                    *g = (day, HashMap::new());
                }
                *g.1.entry(key_id.to_string()).or_default() += 1;
            }
            Use::Caps => {}
        }
    }

    /// Takes the counters gathered since the last call, to be written.
    pub fn take_usage(&self) -> Vec<ApiKeyUsageBatch> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        pending
            .into_iter()
            .map(|(key_id, p)| ApiKeyUsageBatch {
                key_id,
                days: p.days.into_values().collect(),
                last_used_at: p.last_used_at,
                last_ip: p.last_ip,
                last_ua: p.last_ua,
            })
            .collect()
    }

    /// Puts back counters that could not be written.
    pub fn restore_usage(&self, batches: Vec<ApiKeyUsageBatch>) {
        let mut pending = self.pending.lock().unwrap();
        for b in batches {
            let p = pending.entry(b.key_id).or_default();
            for d in b.days {
                p.days
                    .entry(d.day)
                    .or_insert_with(|| ApiKeyUsage {
                        day: d.day,
                        ..Default::default()
                    })
                    .add(&d);
            }
            if p.last_used_at.is_none() {
                p.last_used_at = b.last_used_at;
                p.last_ip = b.last_ip;
                p.last_ua = b.last_ua;
            }
        }
    }

    fn grabs_today(&self, key_id: &str, now: i64) -> i64 {
        let day = public_day(now);
        let g = self.grabs_today.lock().unwrap();
        if g.0 != day {
            return 0;
        }
        g.1.get(key_id).copied().unwrap_or(0)
    }

    fn touch(&self, key_id: &str, now: i64, ip: &str, ua: Option<&str>) {
        let mut pending = self.pending.lock().unwrap();
        let p = pending.entry(key_id.to_string()).or_default();
        p.last_used_at = Some(now);
        p.last_ip = Some(ip.to_string());
        p.last_ua = ua.map(|u| u.chars().take(200).collect());
    }

    fn bump(&self, key_id: &str, now: i64, f: impl FnOnce(&mut ApiKeyUsage)) {
        let day = public_day(now);
        let mut pending = self.pending.lock().unwrap();
        let p = pending.entry(key_id.to_string()).or_default();
        f(p.days.entry(day).or_insert_with(|| ApiKeyUsage {
            day,
            ..Default::default()
        }));
    }
}

fn secs_to_next_day(now: i64) -> u64 {
    (86_400 - now.rem_euclid(86_400)).max(1) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str) -> ApiKey {
        ApiKey {
            id: id.into(),
            name: id.into(),
            key_prefix: "rbk_".into(),
            can_search: true,
            can_get: true,
            per_minute: None,
            grabs_per_day: None,
            disabled: false,
            note: None,
            created_at: 0,
            last_used_at: None,
            last_ip: None,
            last_ua: None,
        }
    }

    fn keys(list: Vec<(&str, ApiKey)>) -> PublicKeys {
        let k = PublicKeys::new(3);
        k.set_keys(
            list.into_iter()
                .map(|(s, key)| (hash_token(s), key))
                .collect(),
        );
        k
    }

    #[test]
    fn buckets_allow_a_short_burst_then_a_steady_rate() {
        use std::time::Duration;
        let b = Buckets::<u8>::default();
        let t0 = Instant::now();
        // 120/min: 20 at once, then 2 per second
        let passed = (0..100).filter(|_| b.hit_at(&1, 120, t0).is_none()).count();
        assert_eq!(passed, 20);
        assert_eq!(b.hit_at(&1, 120, t0), Some(1));
        let t1 = t0 + Duration::from_secs(1);
        let passed = (0..100).filter(|_| b.hit_at(&1, 120, t1).is_none()).count();
        assert_eq!(passed, 2);
        // a whole minute later the bucket is full again, never more
        let t2 = t1 + Duration::from_secs(600);
        let passed = (0..1000)
            .filter(|_| b.hit_at(&1, 120, t2).is_none())
            .count();
        assert_eq!(passed, 20);
        // over a minute of hammering, at most burst + 120 get through
        let mut passed = 0;
        for ms in (0..60_000).step_by(10) {
            if b.hit_at(&2, 120, t0 + Duration::from_millis(ms)).is_none() {
                passed += 1;
            }
        }
        assert!(passed <= 20 + 120, "{passed}");
        // other keys are independent; small limits still allow a few
        assert_eq!(b.hit_at(&3, 2, t0), None);
        assert_eq!(b.hit_at(&3, 2, t0), None);
        assert!(b.hit_at(&3, 2, t0).is_some());
    }

    #[test]
    fn ipv6_counts_per_64() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(limit_addr(a), limit_addr(b));
        assert_ne!(limit_addr(a), limit_addr(c));
        let mapped: IpAddr = "::ffff:1.2.3.4".parse().unwrap();
        assert_eq!(limit_addr(mapped), "1.2.3.4".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn refusals() {
        let mut off = key("off");
        off.disabled = true;
        let mut search_only = key("so");
        search_only.can_get = false;
        let k = keys(vec![("a", key("a")), ("off", off), ("so", search_only)]);
        let c = |s: Option<&str>, w| k.check(s, w, 1000, "1.1.1.1", None).map(|k| k.id.clone());
        assert_eq!(c(None, Use::Search), Err(Refusal::Missing));
        assert_eq!(c(Some(" "), Use::Search), Err(Refusal::Missing));
        assert_eq!(c(Some("nope"), Use::Search), Err(Refusal::Unknown));
        assert_eq!(c(Some("off"), Use::Caps), Err(Refusal::Disabled));
        assert_eq!(c(Some("so"), Use::Grab), Err(Refusal::NotAllowed));
        assert_eq!(c(Some("so"), Use::Search), Ok("so".into()));
        assert_eq!(c(Some("a"), Use::Grab), Ok("a".into()));
    }

    #[test]
    fn per_minute_and_per_day_limits() {
        let mut g = key("g");
        g.grabs_per_day = Some(1);
        let k = keys(vec![("a", key("a")), ("g", g)]);
        for _ in 0..3 {
            assert!(k.check(Some("a"), Use::Search, 10, "ip", None).is_ok());
        }
        assert!(matches!(
            k.check(Some("a"), Use::Search, 10, "ip", None),
            Err(Refusal::RateLimited(_))
        ));
        let now = 86_400 * 5 + 100;
        assert!(k.check(Some("g"), Use::Grab, now, "ip", None).is_ok());
        k.count("g", Use::Grab, now);
        assert_eq!(
            k.check(Some("g"), Use::Grab, now, "ip", None),
            Err(Refusal::GrabLimit(86_300))
        );
        // next day: allowed again
        assert!(
            k.check(Some("g"), Use::Grab, now + 86_400, "ip", None)
                .is_ok()
        );
        let usage = k.take_usage();
        let a = usage.iter().find(|b| b.key_id == "a").unwrap();
        assert_eq!(a.days[0].limited, 1);
        let g = usage.iter().find(|b| b.key_id == "g").unwrap();
        let total: i64 = g.days.iter().map(|d| d.grabs).sum();
        let limited: i64 = g.days.iter().map(|d| d.limited).sum();
        assert_eq!((total, limited), (1, 1));
        assert_eq!(g.last_ip.as_deref(), Some("ip"));
        assert!(k.take_usage().is_empty());
    }
}
