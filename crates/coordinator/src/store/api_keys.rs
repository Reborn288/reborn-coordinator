//! API keys for the public API (`GET /api` and the public catalog lists).
//!
//! One key per service (an add-on, a request site, a Sonarr…), created in
//! the admin panel. Only the SHA-256 of a key is stored; the key itself is
//! shown once, when it is created or rotated. Usage is counted per key and
//! UTC day (searches, list pages, NZB downloads and refused requests); the
//! counters are kept in memory by `crate::api` and written here in batches.

use super::{Store, StoreError, hash_token, new_id};
use reborn_core::ids::random_token;
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

/// Daily usage older than this many days is deleted.
pub const API_KEY_USAGE_RETENTION_DAYS: i64 = 90;
/// Largest per-key limit of requests per minute (the global per-address
/// limit of every route is `crate::api::GLOBAL_PER_MINUTE` anyway).
pub const API_KEY_MAX_PER_MINUTE: i64 = 600;
const MAX_NAME: usize = 80;
const MAX_NOTE: usize = 500;
/// Characters of a key shown in the panel to recognise it.
const PREFIX_LEN: usize = 8;

/// A key as the panel and the request check see it (never the key itself).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApiKey {
    pub id: String,
    pub name: String,
    pub key_prefix: String,
    /// Searches (`t=search|movie|tvsearch`) and the catalog lists.
    pub can_search: bool,
    /// NZB downloads (`t=get`).
    pub can_get: bool,
    /// Requests per minute; `None` = the default public limit.
    pub per_minute: Option<i64>,
    /// NZB downloads per UTC day; `None` = no limit.
    pub grabs_per_day: Option<i64>,
    pub disabled: bool,
    pub note: Option<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub last_ip: Option<String>,
    pub last_ua: Option<String>,
}

/// Settings of a key, as the panel sends them.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiKeyInput {
    pub name: String,
    #[serde(default = "yes")]
    pub can_search: bool,
    #[serde(default = "yes")]
    pub can_get: bool,
    #[serde(default)]
    pub per_minute: Option<i64>,
    #[serde(default)]
    pub grabs_per_day: Option<i64>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub note: Option<String>,
}

fn yes() -> bool {
    true
}

/// Use of a key over one UTC day.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ApiKeyUsage {
    pub day: i64,
    pub searches: i64,
    pub lists: i64,
    pub grabs: i64,
    /// Requests refused by a limit (per minute or downloads per day).
    pub limited: i64,
}

impl ApiKeyUsage {
    pub fn add(&mut self, o: &ApiKeyUsage) {
        self.searches += o.searches;
        self.lists += o.lists;
        self.grabs += o.grabs;
        self.limited += o.limited;
    }
}

/// Counters gathered in memory for one key, written by
/// [`Store::record_api_key_usage`].
#[derive(Debug, Clone, Default)]
pub struct ApiKeyUsageBatch {
    pub key_id: String,
    pub days: Vec<ApiKeyUsage>,
    pub last_used_at: Option<i64>,
    pub last_ip: Option<String>,
    pub last_ua: Option<String>,
}

const COLUMNS: &str = "id, name, key_prefix, can_search, can_get, per_minute, grabs_per_day, \
                       disabled, note, created_at, last_used_at, last_ip, last_ua";

fn row_key(r: &Row<'_>) -> rusqlite::Result<ApiKey> {
    Ok(ApiKey {
        id: r.get(0)?,
        name: r.get(1)?,
        key_prefix: r.get(2)?,
        can_search: r.get(3)?,
        can_get: r.get(4)?,
        per_minute: r.get(5)?,
        grabs_per_day: r.get(6)?,
        disabled: r.get(7)?,
        note: r.get(8)?,
        created_at: r.get(9)?,
        last_used_at: r.get(10)?,
        last_ip: r.get(11)?,
        last_ua: r.get(12)?,
    })
}

fn clean(input: &ApiKeyInput) -> Result<ApiKeyInput, StoreError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(StoreError::Invalid("the key needs a name".into()));
    }
    if name.chars().count() > MAX_NAME {
        return Err(StoreError::Invalid(format!(
            "name longer than {MAX_NAME} characters"
        )));
    }
    if let Some(n) = input.per_minute
        && !(1..=API_KEY_MAX_PER_MINUTE).contains(&n)
    {
        return Err(StoreError::Invalid(format!(
            "requests per minute must be between 1 and {API_KEY_MAX_PER_MINUTE}"
        )));
    }
    if let Some(n) = input.grabs_per_day
        && !(1..=1_000_000).contains(&n)
    {
        return Err(StoreError::Invalid(
            "downloads per day must be between 1 and 1000000".into(),
        ));
    }
    let note = input
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| n.chars().take(MAX_NOTE).collect::<String>());
    Ok(ApiKeyInput {
        name: name.to_string(),
        note,
        ..input.clone()
    })
}

fn new_key() -> String {
    format!("rbk_{}", random_token())
}

fn prefix(key: &str) -> String {
    key.chars().take(PREFIX_LEN).collect()
}

impl Store {
    /// Every key, newest first.
    pub fn list_api_keys(&self) -> Result<Vec<ApiKey>, StoreError> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(&format!(
            "SELECT {COLUMNS} FROM api_keys ORDER BY created_at DESC, id"
        ))?;
        Ok(st.query_map([], row_key)?.collect::<Result<_, _>>()?)
    }

    /// Every key with the hash it is looked up by (for the in-memory cache).
    pub fn api_keys_by_hash(&self) -> Result<Vec<(String, ApiKey)>, StoreError> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(&format!("SELECT key_hash, {COLUMNS} FROM api_keys"))?;
        let rows = st.query_map([], |r| {
            let hash: String = r.get(0)?;
            let key = ApiKey {
                id: r.get(1)?,
                name: r.get(2)?,
                key_prefix: r.get(3)?,
                can_search: r.get(4)?,
                can_get: r.get(5)?,
                per_minute: r.get(6)?,
                grabs_per_day: r.get(7)?,
                disabled: r.get(8)?,
                note: r.get(9)?,
                created_at: r.get(10)?,
                last_used_at: r.get(11)?,
                last_ip: r.get(12)?,
                last_ua: r.get(13)?,
            };
            Ok((hash, key))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn api_key(&self, id: &str) -> Result<ApiKey, StoreError> {
        let c = self.conn.lock().unwrap();
        c.query_row(
            &format!("SELECT {COLUMNS} FROM api_keys WHERE id = ?1"),
            [id],
            row_key,
        )
        .optional()?
        .ok_or(StoreError::NotFound)
    }

    /// Creates a key; returns it with the secret, shown only now.
    pub fn create_api_key(
        &self,
        input: &ApiKeyInput,
        now: i64,
    ) -> Result<(ApiKey, String), StoreError> {
        let i = clean(input)?;
        let id = new_id();
        let secret = new_key();
        self.conn.lock().unwrap().execute(
            "INSERT INTO api_keys (id, name, key_hash, key_prefix, can_search, can_get, per_minute,
                                   grabs_per_day, disabled, note, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                i.name,
                hash_token(&secret),
                prefix(&secret),
                i.can_search,
                i.can_get,
                i.per_minute,
                i.grabs_per_day,
                i.disabled,
                i.note,
                now
            ],
        )?;
        Ok((self.api_key(&id)?, secret))
    }

    /// Replaces the settings of a key (not the key itself).
    pub fn update_api_key(&self, id: &str, input: &ApiKeyInput) -> Result<ApiKey, StoreError> {
        let i = clean(input)?;
        let n = self.conn.lock().unwrap().execute(
            "UPDATE api_keys SET name = ?2, can_search = ?3, can_get = ?4, per_minute = ?5,
                                 grabs_per_day = ?6, disabled = ?7, note = ?8
             WHERE id = ?1",
            params![
                id,
                i.name,
                i.can_search,
                i.can_get,
                i.per_minute,
                i.grabs_per_day,
                i.disabled,
                i.note
            ],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        self.api_key(id)
    }

    /// Gives a key a new secret (the old one stops working); settings and
    /// usage stay. Returns the new secret, shown only now.
    pub fn rotate_api_key(&self, id: &str) -> Result<(ApiKey, String), StoreError> {
        let secret = new_key();
        let n = self.conn.lock().unwrap().execute(
            "UPDATE api_keys SET key_hash = ?2, key_prefix = ?3 WHERE id = ?1",
            params![id, hash_token(&secret), prefix(&secret)],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok((self.api_key(id)?, secret))
    }

    /// Deletes a key and its usage.
    pub fn delete_api_key(&self, id: &str) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let n = tx.execute("DELETE FROM api_keys WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM api_key_usage WHERE key_id = ?1", [id])?;
        tx.commit()?;
        if n == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    /// Adds counters gathered in memory and the last use of each key; drops
    /// usage older than [`API_KEY_USAGE_RETENTION_DAYS`]. Keys deleted in
    /// the meantime are skipped.
    pub fn record_api_key_usage(
        &self,
        batches: &[ApiKeyUsageBatch],
        today: i64,
    ) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        for b in batches {
            let exists: bool = tx
                .query_row("SELECT 1 FROM api_keys WHERE id = ?1", [&b.key_id], |_| {
                    Ok(true)
                })
                .optional()?
                .unwrap_or(false);
            if !exists {
                continue;
            }
            for d in &b.days {
                tx.execute(
                    "INSERT INTO api_key_usage (key_id, day, searches, lists, grabs, limited)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (key_id, day) DO UPDATE SET
                        searches = searches + excluded.searches,
                        lists = lists + excluded.lists,
                        grabs = grabs + excluded.grabs,
                        limited = limited + excluded.limited",
                    params![b.key_id, d.day, d.searches, d.lists, d.grabs, d.limited],
                )?;
            }
            if let Some(at) = b.last_used_at {
                tx.execute(
                    "UPDATE api_keys SET last_used_at = MAX(COALESCE(last_used_at, 0), ?2),
                                         last_ip = ?3, last_ua = ?4
                     WHERE id = ?1",
                    params![b.key_id, at, b.last_ip, b.last_ua],
                )?;
            }
        }
        tx.execute(
            "DELETE FROM api_key_usage WHERE day <= ?1",
            [today - API_KEY_USAGE_RETENTION_DAYS],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Daily usage of a key from `from_day` on (days without use are left out).
    pub fn api_key_usage(&self, id: &str, from_day: i64) -> Result<Vec<ApiKeyUsage>, StoreError> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT day, searches, lists, grabs, limited FROM api_key_usage
             WHERE key_id = ?1 AND day >= ?2 ORDER BY day",
        )?;
        let rows = st.query_map(params![id, from_day], |r| {
            Ok(ApiKeyUsage {
                day: r.get(0)?,
                searches: r.get(1)?,
                lists: r.get(2)?,
                grabs: r.get(3)?,
                limited: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Usage of every key from `from_day` on, per day: `(key_id, usage)`.
    pub fn api_keys_usage_since(
        &self,
        from_day: i64,
    ) -> Result<Vec<(String, ApiKeyUsage)>, StoreError> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT key_id, day, searches, lists, grabs, limited FROM api_key_usage
             WHERE day >= ?1",
        )?;
        let rows = st.query_map([from_day], |r| {
            Ok((
                r.get(0)?,
                ApiKeyUsage {
                    day: r.get(1)?,
                    searches: r.get(2)?,
                    lists: r.get(3)?,
                    grabs: r.get(4)?,
                    limited: r.get(5)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::QueueSettings;

    fn input(name: &str) -> ApiKeyInput {
        ApiKeyInput {
            name: name.into(),
            can_search: true,
            can_get: true,
            per_minute: None,
            grabs_per_day: None,
            disabled: false,
            note: None,
        }
    }

    #[test]
    fn create_rotate_update_delete() {
        let s = Store::open_in_memory(QueueSettings::default()).unwrap();
        let (k, secret) = s.create_api_key(&input("  Addon  "), 100).unwrap();
        assert_eq!(k.name, "Addon");
        assert!(secret.starts_with("rbk_"));
        assert_eq!(k.key_prefix, secret[..PREFIX_LEN]);
        let by_hash = s.api_keys_by_hash().unwrap();
        assert_eq!(by_hash, vec![(hash_token(&secret), k.clone())]);

        let (_, secret2) = s.rotate_api_key(&k.id).unwrap();
        assert_ne!(secret, secret2);
        assert_eq!(s.api_keys_by_hash().unwrap()[0].0, hash_token(&secret2));

        let mut i = input("Addon 2");
        i.can_get = false;
        i.per_minute = Some(30);
        i.disabled = true;
        let u = s.update_api_key(&k.id, &i).unwrap();
        assert!(!u.can_get && u.disabled && u.per_minute == Some(30));

        s.delete_api_key(&k.id).unwrap();
        assert!(s.list_api_keys().unwrap().is_empty());
        assert!(matches!(s.delete_api_key(&k.id), Err(StoreError::NotFound)));
    }

    #[test]
    fn rejects_bad_settings() {
        let s = Store::open_in_memory(QueueSettings::default()).unwrap();
        assert!(s.create_api_key(&input(" "), 1).is_err());
        let mut i = input("x");
        i.per_minute = Some(0);
        assert!(s.create_api_key(&i, 1).is_err());
        i.per_minute = Some(API_KEY_MAX_PER_MINUTE + 1);
        assert!(s.create_api_key(&i, 1).is_err());
        let mut i = input("x");
        i.grabs_per_day = Some(0);
        assert!(s.create_api_key(&i, 1).is_err());
    }

    #[test]
    fn usage_adds_up_and_expires() {
        let s = Store::open_in_memory(QueueSettings::default()).unwrap();
        let (k, _) = s.create_api_key(&input("a"), 1).unwrap();
        let batch = |day, searches, at| ApiKeyUsageBatch {
            key_id: k.id.clone(),
            days: vec![ApiKeyUsage {
                day,
                searches,
                grabs: 1,
                ..Default::default()
            }],
            last_used_at: Some(at),
            last_ip: Some("1.2.3.4".into()),
            last_ua: Some("Prowlarr".into()),
        };
        s.record_api_key_usage(&[batch(200, 2, 50)], 200).unwrap();
        s.record_api_key_usage(&[batch(200, 3, 60)], 200).unwrap();
        // a deleted key is skipped, not an error
        let ghost = ApiKeyUsageBatch {
            key_id: "gone".into(),
            ..batch(200, 1, 1)
        };
        s.record_api_key_usage(&[ghost], 200).unwrap();
        let u = s.api_key_usage(&k.id, 0).unwrap();
        assert_eq!(u.len(), 1);
        assert_eq!((u[0].searches, u[0].grabs), (5, 2));
        let k2 = s.api_key(&k.id).unwrap();
        assert_eq!(k2.last_used_at, Some(60));
        assert_eq!(k2.last_ua.as_deref(), Some("Prowlarr"));
        // far in the future: day 200 is dropped
        s.record_api_key_usage(&[], 200 + API_KEY_USAGE_RETENTION_DAYS)
            .unwrap();
        assert!(s.api_key_usage(&k.id, 0).unwrap().is_empty());
    }
}
