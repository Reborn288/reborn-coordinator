//! Verification of the reported copy tasks: copy the staging file into the
//! central account, download that copy, hash it and compare with the catalog.

use crate::onefichier::OneFichier;
use crate::store::{CopyVerifyJob, Store, StoreError, canonical_staging};

/// How often reported copies are verified.
pub const EVERY_SECS: u64 = 30;
/// Wait before a reported copy that failed transiently is tried again.
pub const RETRY_SECS: i64 = 120;

/// Verifies the copies waiting in `reported`, oldest first. A transient
/// failure leaves the task reported and stops the batch; a mismatch spends
/// one attempt.
pub async fn verify_reported_copies(
    store: &Store,
    client: &OneFichier,
    limit: i64,
    now: i64,
) -> Result<usize, StoreError> {
    let tasks = store
        .run(move |s| s.reported_copy_tasks(limit, now))
        .await?;
    let mut finished = 0;
    for t in tasks {
        let id = t.id;
        if t.sha256.as_deref().unwrap_or("").is_empty() {
            let _ = store
                .run(move |s| s.reject_copy(id, "copy: catalog row has no sha256", now))
                .await;
            continue;
        }
        // 1. The central copy: reuse the stored link or copy the staging file.
        let central = match &t.central_url {
            Some(c) => c.clone(),
            None => match copy_central(store, client, &t, now).await? {
                Ok(c) => c,
                Err(e) => {
                    defer(store, client, id, &e, now, None).await?;
                    break;
                }
            },
        };
        // 2. Download the central copy and hash it.
        let link = match client.download_link(&central).await {
            Ok(link) => link,
            Err(e) => {
                defer(store, client, id, &e, now, Some(&central)).await?;
                break;
            }
        };
        let got = match client.hash_download(&link, t.size).await {
            Ok(g) => g,
            Err(e) if e.starts_with("1fichier download: larger") => {
                let _ = client.remove(&central).await;
                let _ = store.run(move |s| s.reject_copy(id, &e, now)).await;
                continue;
            }
            Err(e) => {
                defer(store, client, id, &e, now, Some(&central)).await?;
                break;
            }
        };
        // 3. Compare with the catalog row.
        let want = t.sha256.clone().unwrap_or_default();
        if got.size != t.size || got.sha256 != want {
            let reason = format!(
                "copy: mismatch: size {} vs {}, sha256 {} vs {}",
                got.size, t.size, got.sha256, want
            );
            let _ = client.remove(&central).await;
            let _ = store.run(move |s| s.reject_copy(id, &reason, now)).await;
            continue;
        }
        let (c, h, z) = (central.clone(), got.sha256.clone(), got.size);
        match store
            .run(move |s| s.finish_copy_verified(id, &c, &h, z, now))
            .await
        {
            Ok(()) => finished += 1,
            Err(StoreError::Conflict) => {
                if client.remove(&central).await.is_err() {
                    tracing::warn!(%central, "copy verifier: could not remove the central copy");
                }
                let _ = store
                    .run(move |s| {
                        s.reject_copy(id, "copy: catalog changed during verification", now)
                    })
                    .await;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(finished)
}

/// Keeps a reported task for a later try. After `MAX_DEFERRED` waits the
/// task is rejected instead of waiting forever.
async fn defer(
    store: &Store,
    client: &OneFichier,
    id: i64,
    reason: &str,
    now: i64,
    central: Option<&str>,
) -> Result<(), StoreError> {
    // The failure time, not the batch start: a long download may have taken
    // most of the backoff already.
    let when = crate::api::now().max(now);
    let r = reason.to_string();
    let give_up = store
        .run(move |s| s.defer_copy(id, &r, when + RETRY_SECS, when))
        .await?;
    if give_up {
        if let Some(c) = central
            && client.remove(c).await.is_err()
        {
            tracing::warn!(%c, "copy verifier: could not remove the central copy");
        }
        let r = reason.to_string();
        store.run(move |s| s.reject_copy(id, &r, when)).await?;
    }
    Ok(())
}

/// Copies the staging file into the central account and stores the link
/// right away, so a retry does not copy it again. `Ok(Err(reason))` is a
/// transient failure worth retrying.
async fn copy_central(
    store: &Store,
    client: &OneFichier,
    t: &CopyVerifyJob,
    now: i64,
) -> Result<Result<String, String>, StoreError> {
    let raw = match client.copy_to_account(&t.staging_url).await {
        Ok(raw) => raw,
        Err(e) => return Ok(Err(e)),
    };
    let Some(url) = canonical_staging(&raw) else {
        return Ok(Err(format!("1fichier cp: bad to_url {raw}")));
    };
    if canonical_staging(&t.staging_url).as_deref() == Some(url.as_str()) {
        return Ok(Err("1fichier cp: to_url is the staging file".into()));
    }
    let id = t.id;
    let u = url.clone();
    store.run(move |s| s.set_copy_central(id, &u, now)).await?;
    Ok(Ok(url))
}
