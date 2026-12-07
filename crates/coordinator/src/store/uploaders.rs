//! Who published each catalog file: the worker behind `catalog_files.worker_id`
//! (name, nick, the label of the enrollment token it joined with, revoked),
//! so the admin can tell who uploaded a title and act on it.

use super::{Store, StoreError};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkerIdentity {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nick: Option<String>,
    /// Label of the enrollment token the worker joined with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invite: Option<String>,
    pub revoked: bool,
}

impl Store {
    /// Identities of the given workers, batched (unknown ids are left out).
    pub fn worker_identities(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, WorkerIdentity>, StoreError> {
        let mut unique: Vec<&String> = ids.iter().collect();
        unique.sort();
        unique.dedup();
        let c = self.conn.lock().unwrap();
        let mut out = HashMap::new();
        for batch in unique.chunks(400) {
            let marks = vec!["?"; batch.len()].join(",");
            let mut st = c.prepare(&format!(
                "SELECT w.id, w.name, w.nick, w.revoked,
                        (SELECT e.label FROM enrollment_tokens e WHERE e.worker_id = w.id
                         ORDER BY e.used_at DESC LIMIT 1)
                 FROM workers w WHERE w.id IN ({marks})"
            ))?;
            for row in st.query_map(rusqlite::params_from_iter(batch), |r| {
                Ok(WorkerIdentity {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    nick: r
                        .get::<_, Option<String>>(2)?
                        .filter(|n| !n.trim().is_empty()),
                    revoked: r.get::<_, i64>(3)? != 0,
                    invite: r
                        .get::<_, Option<String>>(4)?
                        .filter(|l| !l.trim().is_empty()),
                })
            })? {
                let w = row?;
                out.insert(w.id.clone(), w);
            }
        }
        Ok(out)
    }
}
