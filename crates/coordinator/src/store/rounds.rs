//! Retry rounds. A link that fails is marked (`retrying`, or `failed` once its
//! attempts are spent) and the queue moves on to the next one: retrying jobs
//! are only handed out when no pending job is left. When the first pass over
//! new content is done (only repeated content — other qualities of what is
//! already uploaded — is left), links of new content that failed for
//! transient reasons get another round before the repeated ones are handed
//! out; once the whole queue is done, every failed link does. Up to
//! [`MAX_ROUNDS`], each with a single attempt.

use super::{REPEATED, Store, StoreError};
use rusqlite::{TransactionBehavior, params};

/// Extra rounds a failed link gets after the queue runs dry.
pub const MAX_ROUNDS: i64 = 3;
/// How long a failed link waits before its next round: none, missing
/// content is retried as soon as the round starts.
pub const ROUND_COOLDOWN_SECS: i64 = 0;

impl Store {
    /// When no new content is waiting or running, puts the links of new
    /// content that ran out of attempts back in the queue for one more
    /// attempt, ahead of the repeated content still pending (`next_job`
    /// serves new retrying jobs before repeated ones). When nothing at all is
    /// waiting or running, the failed repeated links get their round too.
    /// Returns how many.
    pub fn start_retry_round(&self, now: i64) -> Result<usize, StoreError> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // New content still in its first pass. One probe per kind so each
        // one seeks `jobs_dispatch_new` (state, kind, repeated) instead of
        // walking every repeated job.
        let mut new_busy = false;
        for kind in ["= 'movie'", "= 'series'", "IS NULL"] {
            new_busy |= tx.query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM jobs WHERE state IN ('pending','retrying')
                        AND kind {kind} AND repeated = 0 AND NOT {REPEATED})"
                ),
                [],
                |r| r.get::<_, bool>(0),
            )?;
        }
        new_busy |= tx.query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM jobs WHERE state IN
                    ('assigned','running','resolving','searching') AND NOT {REPEATED})"
            ),
            [],
            |r| r.get::<_, bool>(0),
        )?;
        if new_busy {
            return Ok(0);
        }
        let queue_done: bool = tx.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM jobs WHERE state IN
                ('pending','retrying','assigned','running','resolving','searching'))",
            [],
            |r| r.get(0),
        )?;
        // `attempts >= max_attempts`: it kept failing for transient reasons
        // (a permanent error fails the job before spending its attempts). A
        // link several accounts confirmed down is not reopened. While
        // repeated content is still waiting, only new content is reopened:
        // a repeated link would spend its round waiting behind it.
        let n = tx.execute(
            &format!(
                "UPDATE jobs SET state = 'retrying', attempts = max_attempts - 1, rounds = rounds + 1,
                    updated_at = ?1
                 WHERE state = 'failed' AND attempts >= max_attempts AND rounds < ?2
                   AND updated_at <= ?3 AND last_error IS NOT 'removed from catalog'
                   AND (last_error IS NULL OR substr(last_error, 1, length(?4)) <> ?4)
                   AND (?5 OR NOT {REPEATED})"
            ),
            params![
                now,
                MAX_ROUNDS,
                now - ROUND_COOLDOWN_SECS,
                super::LINK_UNAVAILABLE_PREFIX,
                queue_done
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
        let c = self.read();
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
    use crate::media::Kind;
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
                source_banned: false,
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

        // queue done: the round starts at once (no cooldown)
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

    #[test]
    fn failed_new_content_is_retried_before_other_qualities() {
        let s = Store::open_in_memory(QueueSettings {
            lease_secs: 100,
            heartbeat_secs: 30,
            max_attempts: 1,
        })
        .unwrap();
        // film 20 in three qualities (the 2160p first), film 10 once
        s.import_typed(
            "20,https://hoster.example/b-2160,5,2160p,spa\n\
             20,https://hoster.example/b-1080,0,1080p,spa\n\
             20,https://hoster.example/b-720,0,720p,spa\n\
             10,https://hoster.example/a,0,1080p,spa",
            Kind::Movie,
            T0,
        )
        .unwrap();
        let tok = s.create_enrollment_token("w", 3600, T0).unwrap();
        let (w, _) = s.register_worker(&tok, "w", "linux", "0", T0).unwrap();
        let tok2 = s.create_enrollment_token("w2", 3600, T0).unwrap();
        let (w2, _) = s.register_worker(&tok2, "w2", "linux", "0", T0).unwrap();
        let b = s.claim(&w2, T0 + 1).unwrap().unwrap().assignment;
        assert_eq!(b.link, "https://hoster.example/b-2160");
        assert_eq!(fail(&s, &w, T0 + 2), "https://hoster.example/a");
        let later = T0 + 10 + super::ROUND_COOLDOWN_SECS;
        // the 2160p is still uploading: the first pass is not over
        assert_eq!(s.start_retry_round(later).unwrap(), 0);

        s.conn
            .lock()
            .unwrap()
            .execute_batch("UPDATE jobs SET state = 'completed' WHERE link LIKE '%/b-2160'")
            .unwrap();
        // only other qualities are left: the failed film goes first
        assert_eq!(s.start_retry_round(later).unwrap(), 1);
        assert_eq!(fail(&s, &w, later + 1), "https://hoster.example/a");
        // a failed other quality waits for the queue to be done
        let other = fail(&s, &w, later + 2);
        assert!(other.contains("/b-"), "{other}");
        let later = later + 10 + super::ROUND_COOLDOWN_SECS;
        assert_eq!(s.start_retry_round(later).unwrap(), 1);
        assert_eq!(fail(&s, &w, later + 1), "https://hoster.example/a");
        let last = fail(&s, &w, later + 2);
        assert!(last.contains("/b-") && last != other, "{last}");
        // queue done: every failed link gets its round
        let later = later + 10 + super::ROUND_COOLDOWN_SECS;
        assert_eq!(s.start_retry_round(later).unwrap(), 3);
    }

    /// The probe for new content runs every reaper tick on the whole queue:
    /// it must seek the index that skips repeated jobs.
    #[test]
    fn new_content_probe_uses_the_repeated_index() {
        let s = Store::open_in_memory(QueueSettings::default()).unwrap();
        let c = s.conn.lock().unwrap();
        let plan: Vec<String> = c
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT EXISTS (SELECT 1 FROM jobs WHERE state IN ('pending','retrying')
                    AND kind = 'series' AND repeated = 0 AND NOT {})",
                crate::store::REPEATED
            ))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|l| l.contains("jobs_dispatch_new") && l.contains("repeated=?")),
            "{plan:?}"
        );
    }
}
