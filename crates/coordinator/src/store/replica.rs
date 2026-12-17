//! Credentials and account administration for the coordinator fallback.

use super::{Store, StoreError};
use reborn_core::Secret;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

/// Settings key holding the JSON array of configured verification accounts.
pub const KEY_REPLICA_ACCOUNTS: &str = "replica_accounts";
pub const MAX_REPLICA_ACCOUNTS: usize = 5;
pub const DEFAULT_REPLICA_CONNECTIONS: usize = 4;
pub const MAX_REPLICA_CONNECTIONS: usize = 20;

fn default_true() -> bool {
    true
}

fn default_connections() -> usize {
    DEFAULT_REPLICA_CONNECTIONS
}

/// Configured NNTP verification account (runtime representation with `Secret`).
#[derive(Debug, Clone)]
pub struct ReplicaAccount {
    pub label: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub username: Option<String>,
    pub password: Option<Secret>,
    pub connections: usize,
}

impl ReplicaAccount {
    pub fn view(&self) -> ReplicaAccountView {
        ReplicaAccountView {
            label: self.label.clone(),
            host: self.host.clone(),
            port: self.port,
            tls: self.tls,
            username: self.username.clone(),
            password_set: self.password.is_some(),
            connections: self.connections,
        }
    }

    pub fn to_nntp_config(&self) -> reborn_nntp::NntpConfig {
        let mut cfg = reborn_nntp::NntpConfig::new(self.host.clone(), self.port, self.tls);
        if let Some(u) = &self.username {
            cfg.username = Some(u.clone());
            cfg.password = Some(
                self.password
                    .clone()
                    .unwrap_or_else(|| Secret::new(String::new())),
            );
        }
        cfg
    }
}

/// Public admin API view of a verification account. Never contains passwords.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReplicaAccountView {
    pub label: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub username: Option<String>,
    pub password_set: bool,
    pub connections: usize,
}

/// Admin API input to add or update a verification account.
#[derive(Debug, Clone, Deserialize)]
pub struct ReplicaAccountInput {
    /// When renaming/updating an existing account, its previous label.
    #[serde(default)]
    pub original_label: Option<String>,
    pub label: String,
    pub host: String,
    pub port: u16,
    #[serde(default = "default_true")]
    pub tls: bool,
    #[serde(default)]
    pub username: Option<String>,
    /// Write-only. Absent or empty preserves the stored password when updating.
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default = "default_connections")]
    pub connections: usize,
}

/// Admin API input to test a connection (either inline or reusing a saved
/// account's password when `password` is empty and `label` matches).
#[derive(Debug, Clone, Deserialize)]
pub struct ReplicaAccountTestInput {
    #[serde(default)]
    pub label: Option<String>,
    pub host: String,
    pub port: u16,
    #[serde(default = "default_true")]
    pub tls: bool,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

/// Private storage record serialized into `settings['replica_accounts']`.
#[derive(Serialize, Deserialize)]
struct StoredAccount {
    label: String,
    host: String,
    port: u16,
    tls: bool,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default = "default_connections")]
    connections: usize,
}

fn validate_label(raw: &str) -> Result<String, StoreError> {
    let s = raw.trim();
    if s.is_empty() || s.chars().count() > 64 {
        return Err(StoreError::Invalid(
            "account label must be 1..=64 characters".into(),
        ));
    }
    if s.chars().any(|c| c.is_control() || c == '/') {
        return Err(StoreError::Invalid(
            "account label contains invalid characters".into(),
        ));
    }
    Ok(s.to_string())
}

fn validate_host(raw: &str) -> Result<String, StoreError> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 255 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(StoreError::Invalid("invalid NNTP host".into()));
    }
    Ok(s.to_string())
}

fn validate_cred(name: &str, value: &str, max_len: usize) -> Result<(), StoreError> {
    if value.len() > max_len || reborn_nntp::validate_header_value(value).is_err() {
        return Err(StoreError::Invalid(format!("invalid {name}")));
    }
    Ok(())
}

pub(crate) fn load_accounts_conn(c: &Connection) -> Result<Vec<ReplicaAccount>, StoreError> {
    let raw: Option<String> = c
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [KEY_REPLICA_ACCOUNTS],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let stored: Vec<StoredAccount> = serde_json::from_str(&raw)
        .map_err(|e| StoreError::Invalid(format!("corrupt replica_accounts setting: {e}")))?;
    Ok(stored
        .into_iter()
        .map(|a| ReplicaAccount {
            label: a.label,
            host: a.host,
            port: a.port,
            tls: a.tls,
            username: a.username.filter(|u| !u.is_empty()),
            password: a.password.filter(|p| !p.is_empty()).map(Secret::new),
            connections: a.connections.clamp(1, MAX_REPLICA_CONNECTIONS),
        })
        .collect())
}

fn save_accounts_conn(c: &Connection, accounts: &[ReplicaAccount]) -> Result<(), StoreError> {
    if accounts.is_empty() {
        c.execute(
            "DELETE FROM settings WHERE key = ?1",
            [KEY_REPLICA_ACCOUNTS],
        )?;
        return Ok(());
    }
    let stored: Vec<StoredAccount> = accounts
        .iter()
        .map(|a| StoredAccount {
            label: a.label.clone(),
            host: a.host.clone(),
            port: a.port,
            tls: a.tls,
            username: a.username.clone(),
            password: a.password.as_ref().map(|s| s.expose().to_string()),
            connections: a.connections,
        })
        .collect();
    let json = serde_json::to_string(&stored)
        .map_err(|e| StoreError::Invalid(format!("serialize replica_accounts: {e}")))?;
    c.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![KEY_REPLICA_ACCOUNTS, json],
    )?;
    Ok(())
}

pub(super) fn record_catalog_replica_events_tx(
    tx: &Transaction<'_>,
    nzb_id: &str,
    event_type: &str,
    detail: Option<&str>,
    now: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO catalog_events (catalog_file_id, nzb_id, event_type, original_name, normalized_name, match_source, detail, created_at)
         SELECT id, nzb_id, ?2, original_name, normalized_name, match_source, ?3, ?4
         FROM catalog_files WHERE nzb_id = ?1",
        params![nzb_id, event_type, detail, now],
    )?;
    Ok(())
}

/// Marks `nzb_id` as `unavailable`, logs audit events, stops further scheduled
/// checks for this NZB, and requeues its originating job using the existing
/// retry mechanism. Idempotent if `nzb_id` is already `unavailable`.
pub(super) fn mark_unavailable_and_requeue_tx(
    tx: &Transaction<'_>,
    nzb_id: &str,
    reason: &str,
    now: i64,
) -> Result<bool, StoreError> {
    let row: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT n.state, (SELECT o.job_id FROM job_nzbs o JOIN jobs j ON j.id = o.job_id WHERE o.nzb_id = n.id) FROM nzbs n WHERE n.id = ?1",
            [nzb_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((state, job_id)) = row else {
        return Ok(false);
    };
    if state == "unavailable" {
        return Ok(false);
    }
    tx.execute(
        "UPDATE nzbs SET state = 'unavailable' WHERE id = ?1",
        [nzb_id],
    )?;
    let safe_reason: String = reborn_core::redact(reason).chars().take(400).collect();
    let detail = format!("{nzb_id}: {safe_reason}");
    Store::event(
        tx,
        now,
        job_id.as_deref(),
        None,
        "replica_unavailable",
        Some(&detail),
    );
    record_catalog_replica_events_tx(tx, nzb_id, "replica_unavailable", Some(&safe_reason), now)?;

    let mut requeued = false;
    if let Some(jid) = job_id {
        // Move the completed/reused job back through failed -> retry_tx so it
        // reuses the exact queue retry semantics with a fresh attempt budget.
        let detached = tx.execute(
            "UPDATE jobs
             SET state = 'failed', nzb_id = NULL, worker_id = NULL,
                 completed_at = NULL, bytes_confirmed = 0, replica_generation = replica_generation + 1, last_error = ?2, updated_at = ?3
             WHERE id = ?1 AND nzb_id = ?4 AND state IN ('completed','reused')",
            params![jid, safe_reason, now, nzb_id],
        )?;
        if detached > 0 {
            Store::retry_tx(tx, &jid, now)?;
            Store::event(tx, now, Some(&jid), None, "replica_requeued", Some(nzb_id));
            requeued = true;
        }
    }
    Ok(requeued)
}

impl Store {
    /// Lists all configured replica verification accounts (runtime representation).
    pub fn replica_accounts(&self) -> Result<Vec<ReplicaAccount>, StoreError> {
        let c = self.read();
        load_accounts_conn(&c)
    }

    /// Lists all configured replica verification accounts without passwords.
    pub fn replica_account_views(&self) -> Result<Vec<ReplicaAccountView>, StoreError> {
        Ok(self
            .replica_accounts()?
            .into_iter()
            .map(|a| a.view())
            .collect())
    }

    /// Builds a runtime [`ReplicaAccount`] for a connection test, reusing the
    /// stored password when `input.password` is empty/absent and `input.label`
    /// matches a saved account.
    pub fn resolve_replica_account_for_test(
        &self,
        input: &ReplicaAccountTestInput,
    ) -> Result<ReplicaAccount, StoreError> {
        let host = validate_host(&input.host)?;
        if input.port == 0 {
            return Err(StoreError::Invalid("port must be 1..=65535".into()));
        }
        let username = input
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let Some(u) = &username {
            validate_cred("username", u, 255)?;
        }
        let saved_pw = if let Some(lbl) = input.label.as_deref().map(str::trim)
            && !lbl.is_empty()
        {
            self.replica_accounts()?
                .into_iter()
                .find(|a| a.label == lbl)
                .and_then(|a| a.password)
        } else {
            None
        };
        let password = match input.password.as_deref().filter(|p| !p.is_empty()) {
            Some(p) => {
                validate_cred("password", p, 512)?;
                Some(Secret::new(p.to_string()))
            }
            None => saved_pw,
        };
        Ok(ReplicaAccount {
            label: input.label.clone().unwrap_or_else(|| "test".into()),
            host,
            port: input.port,
            tls: input.tls,
            username,
            password,
            connections: 1,
        })
    }

    pub fn save_replica_account(
        &self,
        input: ReplicaAccountInput,
    ) -> Result<ReplicaAccountView, StoreError> {
        let label = validate_label(&input.label)?;
        let host = validate_host(&input.host)?;
        if input.port == 0 {
            return Err(StoreError::Invalid("port must be 1..=65535".into()));
        }
        if input.connections == 0 || input.connections > MAX_REPLICA_CONNECTIONS {
            return Err(StoreError::Invalid(format!(
                "connections must be 1..={MAX_REPLICA_CONNECTIONS}"
            )));
        }
        let username = input
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let Some(u) = &username {
            validate_cred("username", u, 255)?;
        }
        let incoming_pw = input.password.filter(|p| !p.is_empty());
        if let Some(p) = &incoming_pw {
            validate_cred("password", p, 512)?;
        }

        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut accounts = load_accounts_conn(&tx)?;
        let lookup_label = input
            .original_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&label);

        let existing_idx = accounts.iter().position(|a| a.label == lookup_label);
        if let Some(idx) = existing_idx {
            // Check rename collision
            if lookup_label != label && accounts.iter().any(|a| a.label == label) {
                return Err(StoreError::Invalid("account label already exists".into()));
            }
            let password = match incoming_pw {
                Some(p) => Some(Secret::new(p)),
                None => accounts[idx].password.clone(),
            };
            accounts[idx] = ReplicaAccount {
                label: label.clone(),
                host,
                port: input.port,
                tls: input.tls,
                username,
                password,
                connections: input.connections,
            };
        } else {
            if accounts.len() >= MAX_REPLICA_ACCOUNTS {
                return Err(StoreError::Invalid(format!(
                    "maximum {MAX_REPLICA_ACCOUNTS} replica accounts allowed"
                )));
            }
            accounts.push(ReplicaAccount {
                label: label.clone(),
                host,
                port: input.port,
                tls: input.tls,
                username,
                password: incoming_pw.map(Secret::new),
                connections: input.connections,
            });
        }

        save_accounts_conn(&tx, &accounts)?;
        Self::remove_replica_peer(&tx, super::FALLBACK, reborn_core::now_unix())?;
        let view = accounts
            .iter()
            .find(|a| a.label == label)
            .expect("just saved")
            .view();
        tx.commit()?;
        Ok(view)
    }

    pub fn delete_replica_account(&self, label: &str) -> Result<(), StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut accounts = load_accounts_conn(&tx)?;
        let count = accounts.len();
        accounts.retain(|a| a.label != label);
        if accounts.len() == count {
            return Err(StoreError::NotFound);
        }
        save_accounts_conn(&tx, &accounts)?;
        Self::remove_replica_peer(&tx, super::FALLBACK, reborn_core::now_unix())?;
        tx.commit()?;
        Ok(())
    }
}
