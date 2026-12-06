//! Retry rounds. A link that fails is marked (`retrying`, or `failed` once its
//! attempts are spent) and the queue moves on to the next one: retrying jobs
//! are only handed out when no pending job is left. When the whole queue is
//! done, links that failed for transient reasons get another round, up to
//! [`MAX_ROUNDS`], each with a single attempt.

use super::{Store, StoreError};
use rusqlite::{TransactionBehavior, params};

/// Extra rounds a failed link gets after the queue runs dry.
pub const MAX_ROUNDS: i64 = 3;
/// A failed link waits at least this long before its next round (a hoster
/// that is down now may be back later).
pub const ROUND_COOLDOWN_SECS: i64 = 30 * 60;

impl Store {
    /// When nothing is waiting or running, puts the links that ran out of
    /// attempts back in the queue for one more attempt. Returns how many.
    pub fn start_retry_round(&self, now: i64) -> Result<usize, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let busy: i64 = tx.query_row(
            "SELECT COUNT(*) FROM jobs WHERE state IN
                ('pending','retrying','assigned','running','resolving','searching')",
            [],
            |r| r.get(0),
        )?;
        if busy > 0 {
            return Ok(0);
        }
        // `attempts >= max_attempts`: it kept failing for transient reasons
        // (a permanent error fails the job before spending its attempts). A
        // link several accounts confirmed down is not reopened.
        let n = tx.execute(
            "UPDATE jobs SET state = 'retrying', attempts = max_attempts - 1, rounds = rounds + 1,
                updated_at = ?1
             WHERE state = 'failed' AND attempts >= max_attempts AND rounds < ?2
               AND updated_at <= ?3 AND last_error IS NOT 'removed from catalog'
               AND (last_error IS NULL OR substr(last_error, 1, length(?4)) <> ?4)",
            params![
                now,
                MAX_ROUNDS,
                now - ROUND_COOLDOWN_SECS,
                super::LINK_UNAVAILABLE_ERROR
            ],
        )?;
        if n > 0 {
            Self::event(
                &tx,
                now,
                None,
                None,
                "retry_round",
                Some(&format!("{n} jobs")),
            );
        }
        tx.commit()?;
        Ok(n)
    }

    /// Rounds already used by each of these jobs.
    pub fn job_rounds(
        &self,
        ids: &[String],
    ) -> Result<std::collections::HashMap<String, i64>, StoreError> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare_cached("SELECT rounds FROM jobs WHERE id = ?1")?;
        let mut out = std::collections::HashMap::new();
        for id in ids {
            let r: i64 = st.query_row([id], |r| r.get(0))?;
            out.insert(id.clone(), r);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use crate::store::{QueueSettings, Store};
    use reborn_protocol::FailRequest;

    const T0: i64 = 1_800_000_000;

    fn fail(s: &Store, w: &str, now: i64) -> String {
        try_fail(s, w, now).expect("a job to claim")
    }

    fn try_fail(s: &Store, w: &str, now: i64) -> Option<String> {
        let a = s.claim(w, now).unwrap()?.assignment;
        s.fail(
            w,
            &FailRequest {
                assignment_id: a.assignment_id,
                lease_token: a.lease_token,
                error: "hoster down".into(),
                retryable: true,
                retry_after_secs: None,
                source_account: None,
                release: false,
            },
            now,
        )
        .unwrap();
        Some(a.link)
    }

    #[test]
    fn failed_links_go_last_and_get_another_round_when_the_queue_is_done() {
        let s = Store::open_in_memory(QueueSettings {
            lease_secs: 100,
            heartbeat_secs: 30,
            max_attempts: 2,
        })
        .unwrap();
        // a is older and has more priority than b, c
        s.import_links("https://hoster.example/a", 5, T0).unwrap();
        s.import_links("https://hoster.example/b", 0, T0 + 1)
            .unwrap();
        s.import_links("https://hoster.example/c", 0, T0 + 2)
            .unwrap();
        let tok = s.create_enrollment_token("w", 3600, T0).unwrap();
        let (w, _) = s.register_worker(&tok, "w", "linux", "0", T0).unwrap();

        // a fails: the next claims go to b and c before a is tried again
        assert_eq!(fail(&s, &w, T0 + 10), "https://hoster.example/a");
        assert_eq!(fail(&s, &w, T0 + 11), "https://hoster.example/b");
        assert_eq!(fail(&s, &w, T0 + 12), "https://hoster.example/c");
        assert_eq!(fail(&s, &w, T0 + 13), "https://hoster.example/a");
        // a is out of attempts (failed); b and c still have one retry
        assert_eq!(
            s.start_retry_round(T0 + 14 + super::ROUND_COOLDOWN_SECS)
                .unwrap(),
            0,
            "queue not done"
        );
        assert_eq!(fail(&s, &w, T0 + 14), "https://hoster.example/b");
        assert_eq!(fail(&s, &w, T0 + 15), "https://hoster.example/c");
        assert!(s.claim(&w, T0 + 16).unwrap().is_none());

        // queue done, but the failures are too recent
        assert_eq!(s.start_retry_round(T0 + 20).unwrap(), 0);
        let later = T0 + 20 + super::ROUND_COOLDOWN_SECS;
        assert_eq!(s.start_retry_round(later).unwrap(), 3);
        let ids: Vec<String> = s
            .list_jobs(None, None, 10, 0)
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert!(s.job_rounds(&ids).unwrap().values().all(|r| *r == 1));
        // one attempt per round
        assert_eq!(fail(&s, &w, later + 1), "https://hoster.example/a");
        assert_eq!(
            s.list_jobs(None, None, 10, 0)
                .unwrap()
                .iter()
                .find(|j| j.link.ends_with("/a"))
                .unwrap()
                .state,
            "failed"
        );
        // rounds are bounded
        let mut t = later + 1;
        for _ in 0..10 {
            while try_fail(&s, &w, t).is_some() {}
            t += super::ROUND_COOLDOWN_SECS + 1;
            s.start_retry_round(t).unwrap();
        }
        assert!(s.claim(&w, t).unwrap().is_none());
        assert!(
            s.job_rounds(&ids)
                .unwrap()
                .values()
                .all(|r| *r == super::MAX_ROUNDS)
        );
    }
}
