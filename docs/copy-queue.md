# Copy queue

Goal: a Reborn coordinator that hands out "copy this Usenet file to 1Fichier" tasks to workers, with a lease, and only serves the NZB to the worker that holds the live lease.

## What a task is

One row in `copy_tasks`, pointing at one `nzbs.id`. The NZB is already stored by the coordinator (`{id}.nzb.zst` in `nzb_dir`).

Enqueue: `POST /api/v1/admin/copy` with `{ "nzb_id": "..." }` (admin only).
- 404 if the NZB does not exist.
- 409 if a live task already exists for that NZB.
- Reject an NZB with no `catalog_files` row carrying a `sha256` (imported NZBs).

## State machine

```
pending ──claim──▶ assigned ──report──▶ done
                      │
                      ├─fail(permanent)──▶ failed
                      ├─fail(transient)──▶ pending (attempts + 1)
                      └─lease expires────▶ pending
```

- `attempts` capped by an admin setting (default 3): after that, `failed`.
- Lease: random token, only its SHA-256 stored, `lease_expires_at` (same reaper cadence as `assignments`).
- A worker holds at most one copy lease at a time.

## Endpoints

Worker (existing worker token via `Extension<WorkerId>`):

| Method | Path | Body / headers | Answer |
| --- | --- | --- | --- |
| POST | `/api/v1/worker/copy/claim` | `{}` | `{ assignment: { task_id, nzb_id, lease_token, lease_expires_at } \| null, retry_after_secs }` |
| GET | `/api/v1/worker/copy/{task_id}/nzb` | `X-Lease-Token` | NZB XML; 404 if no task; 403 if lease not live or not this worker |
| POST | `/api/v1/worker/copy/{task_id}/report` | `{ lease_token, staging_url, remove_code, size, whirlpool }` | 204 |
| POST | `/api/v1/worker/copy/{task_id}/fail` | `{ lease_token, error, permanent }` | 204 |

Admin:

| Method | Path | Body | Answer |
| --- | --- | --- | --- |
| POST | `/api/v1/admin/copy` | `{ nzb_id }` | `{ id }` |
| GET | `/api/v1/admin/copy` | – | task list |

## Validation on report

- The caller must hold the live lease of that task (hash match, worker match, not expired).
- `staging_url` must be `https://1fichier.com/?<id>` and is rebuilt from the id; anything else is rejected.
- `size` must equal the expected size recorded for the NZB.
- The report is idempotent: the same body twice answers 204, a different body for an already reported task answers 409.

## Out of scope here (later issues)

- Copying the staging file to the central 1Fichier account and verifying the SHA-256 (PR 4).
- The worker side (PR 3).
- Automatic enqueue from the catalog sync (later).
- The admin panel screen (later).
