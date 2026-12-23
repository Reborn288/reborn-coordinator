// Admin API client. The session lives in an HttpOnly cookie; the CSRF token
// is kept in memory only (never in localStorage) and sent on every write.
let csrf: string | null = null;

export class ApiError extends Error {
  constructor(public status: number, message: string) {
    super(message);
  }
}

async function req<T>(method: string, path: string, body?: unknown, raw = false): Promise<T> {
  const headers: Record<string, string> = {};
  if (body !== undefined && !raw) headers["content-type"] = "application/json";
  if (method !== "GET" && csrf) headers["x-csrf-token"] = csrf;
  const r = await fetch(`/api/v1/admin${path}`, {
    method,
    headers,
    credentials: "same-origin",
    body: body === undefined ? undefined : raw ? (body as string) : JSON.stringify(body),
  });
  if (r.status === 204) return undefined as T;
  const text = await r.text();
  const data = text ? JSON.parse(text) : undefined;
  if (!r.ok) throw new ApiError(r.status, data?.error ?? r.statusText);
  return data as T;
}

export const api = {
  async restore(): Promise<boolean> {
    try {
      csrf = (await req<{ csrf: string }>("GET", "/session")).csrf;
      return true;
    } catch {
      return false;
    }
  },
  async login(password: string) {
    csrf = (await req<{ csrf: string }>("POST", "/login", { password })).csrf;
  },
  async logout() {
    await req("POST", "/logout");
    csrf = null;
  },
  stats: () => req<Stats>("GET", "/stats"),
  home: () => req<Home>("GET", "/home"),
  jobs: (f: JobFilter = {}, limit = 100, offset = 0) => {
    const q = new URLSearchParams({ limit: String(limit), offset: String(offset) });
    if (f.state) q.set("state", f.state);
    if (f.kind) q.set("kind", f.kind);
    if (f.search) q.set("search", f.search);
    return req<{ jobs: Job[]; total: number }>("GET", `/jobs?${q}`);
  },
  /** On the given ids, or on every job matching the filter. */
  bulk: (action: BulkAction, target: { ids: string[] } | { all: true; filter: JobFilter }, priority?: number) =>
    req<{ done: number; skipped: number }>(
      "POST",
      "/jobs/bulk",
      "ids" in target ? { action, ids: target.ids, priority } : { action, all: true, ...target.filter, priority },
    ),
  importLinks: (text: string, kind: Kind) => req<ImportReport>("POST", "/jobs/import", { text, kind }),
  setJobMeta: (id: string, meta: MediaMeta) => req("POST", `/jobs/${encodeURIComponent(id)}/meta`, meta),
  setCatalogMeta: (id: number, meta: MediaMeta) => req("POST", `/catalog/${id}/meta`, meta),
  cancel: (id: string) => req("POST", `/jobs/${encodeURIComponent(id)}/cancel`),
  retry: (id: string) => req("POST", `/jobs/${encodeURIComponent(id)}/retry`),
  deleteJob: (id: string) => req("DELETE", `/jobs/${encodeURIComponent(id)}`),
  priority: (id: string, priority: number) => req("POST", `/jobs/${encodeURIComponent(id)}/priority`, { priority }),
  pauseQueue: () => req("POST", "/queue/pause"),
  resumeQueue: () => req("POST", "/queue/resume"),
  workers: () => req<{ workers: Worker[]; min_worker_version?: string | null }>("GET", "/workers"),
  revoke: (id: string) => req("POST", `/workers/${encodeURIComponent(id)}/revoke`),
  enroll: (label: string, ttl_hours: number) =>
    req<{ enrollment_token: string; expires_in_secs: number }>("POST", "/enrollment-tokens", { label, ttl_hours }),
  apiKeys: () => req<ApiKey[]>("GET", "/api-keys"),
  createApiKey: (v: ApiKeyInput) => req<{ key: ApiKey; api_key: string }>("POST", "/api-keys", v),
  updateApiKey: (id: string, v: ApiKeyInput) => req<ApiKey>("PUT", `/api-keys/${encodeURIComponent(id)}`, v),
  rotateApiKey: (id: string) => req<{ key: ApiKey; api_key: string }>("POST", `/api-keys/${encodeURIComponent(id)}/rotate`),
  deleteApiKey: (id: string) => req("DELETE", `/api-keys/${encodeURIComponent(id)}`),
  apiKeyUsage: (id: string, days = 30) => req<ApiKeyUsage[]>("GET", `/api-keys/${encodeURIComponent(id)}/usage?days=${days}`),
  catalog: (search?: string, confidence?: string, kind?: Kind, limit = 1000) => {
    const q = new URLSearchParams({ limit: String(limit) });
    if (kind) q.set("kind", kind);
    if (search) q.set("search", search);
    if (confidence) q.set("confidence", confidence);
    return req<{ files: CatalogRow[] }>("GET", `/catalog?${q}`);
  },
  /** One page of titles (newest first) with all their matching files. */
  catalogTitles: (f: { search?: string; confidence?: string; kind?: Kind; replica?: string }, limit: number, offset: number) => {
    const q = new URLSearchParams({ limit: String(limit), offset: String(offset) });
    if (f.kind) q.set("kind", f.kind);
    if (f.search) q.set("search", f.search);
    if (f.confidence) q.set("confidence", f.confidence);
    if (f.replica) q.set("replica", f.replica);
    return req<{ files: CatalogRow[]; total: number }>("GET", `/catalog/titles?${q}`);
  },
  reidentifyCatalog: (id: number) => req<{ updated: boolean }>("POST", `/catalog/${id}/reidentify`),
  catalogEvents: (catalogFileId?: number, limit = 50) => {
    const q = new URLSearchParams({ limit: String(limit) });
    if (catalogFileId !== undefined) q.set("catalog_file_id", String(catalogFileId));
    return req<CatalogEvent[]>("GET", `/catalog/events?${q}`);
  },
  deleteCatalog: (id: number) => req("DELETE", `/catalog/${id}`),
  importNzb: (xml: string) => req<{ nzb_id: string }>("POST", "/nzbs/import", xml, true),
  externalNzbs: (limit = 25, offset = 0) =>
    req<{ jobs: ExternalNzbJob[]; counts: Record<string, number> }>("GET", `/external-nzbs?${new URLSearchParams({ limit: String(limit), offset: String(offset) })}`),
  queueExternalNzbs: (items: ExternalNzbInput[]) => req<{ jobs: ExternalNzbJob[] }>("POST", "/external-nzbs", { items }),
  retryExternalNzb: (guid: string) => req("POST", `/external-nzbs/${encodeURIComponent(guid)}/retry`),
  search: (q: string) => req<SearchResult>("GET", `/search?q=${encodeURIComponent(q)}`),
  importCandidate: (indexer: string, guid: string) => req<{ nzb_id: string }>("POST", "/search/import", { indexer, guid }),
  nzbUrl: (id: string) => `/api/v1/admin/nzbs/${encodeURIComponent(id)}`,
  exportUrl: () => `/api/v1/admin/export`,
  settings: () => req<Settings>("GET", "/settings"),
  saveSettings: (b: { telegram_bot_token?: string; telegram_chat_id?: string; telegram_stats_chat_id?: string; telegram_stats_topic_id?: string; telegram_stats_options?: StatsOptions; latest_worker_version?: string; min_worker_version?: string; community_visible?: boolean; tmdb_api_key?: string; dispatch_mix?: string }) =>
    req("POST", "/settings", b),
  resetUnavailable: (kind: "movie" | "series", apply: boolean) =>
    req<{ jobs: number; applied: boolean }>("POST", "/jobs/reset-unavailable", { kind, apply }),
  telegramTest: () => req("POST", "/telegram/test"),
  telegramStatsTest: () => req("POST", "/telegram/stats-test"),
  /** The summary these options would send now (nothing is sent or saved). */
  telegramStatsPreview: (o: StatsOptions) => req<{ html: string }>("POST", "/telegram/stats-preview", o),
  tmdbTest: () => req("POST", "/tmdb/test"),
  replicaAccounts: () => req<{ accounts: ReplicaAccount[]; max_accounts: number }>("GET", "/replica-accounts"),
  saveReplicaAccount: (input: ReplicaAccountInput) =>
    req<{ account: ReplicaAccount }>("POST", "/replica-accounts", input),
  deleteReplicaAccount: (label: string) =>
    req("DELETE", `/replica-accounts/${encodeURIComponent(label)}`),
  testReplicaAccount: (input: ReplicaAccountTestInput) =>
    req<ReplicaTestResult>("POST", "/replica-accounts/test", input),
  checkNzbNow: (nzbId: string) =>
    req<{ queued: number; outcome?: CheckNowOutcome }>("POST", `/nzbs/${encodeURIComponent(nzbId)}/check-now`),
  updateStatus: () => req<UpdateStatus>("GET", "/update"),
  updateCheck: () => req<UpdateStatus>("POST", "/update/check"),
  updateApply: () => req<UpdateStatus>("POST", "/update/apply"),
};

/** Use of a public API key over one UTC day (`day` = days since 1970). */
export interface ApiKeyUsage {
  day: number;
  searches: number;
  lists: number;
  grabs: number;
  limited: number;
}

/** Settings of a public API key. */
export interface ApiKeyInput {
  name: string;
  can_search: boolean;
  can_get: boolean;
  per_minute: number | null;
  grabs_per_day: number | null;
  disabled: boolean;
  note: string | null;
}

export interface ApiKey extends ApiKeyInput {
  id: string;
  key_prefix: string;
  created_at: number;
  last_used_at: number | null;
  last_ip: string | null;
  last_ua: string | null;
  today: ApiKeyUsage;
  last_7_days: ApiKeyUsage;
  last_30_days: ApiKeyUsage;
}

export interface UpdateStatus {
  current_version: string;
  latest_version: string | null;
  state: "idle" | "checking" | "up_to_date" | "available" | "downloading" | "ready_to_restart" | "restarting" | "error";
  can_self_update: boolean;
  cannot_update_reason: string | null;
  auto_update_enabled: boolean;
  release_url: string | null;
  notes: string | null;
  error: string | null;
  checked_at: number | null;
  downloaded_bytes: number;
  total_bytes: number | null;
}

/** When the Telegram summary is sent and what it says. */
export interface StatsOptions {
  /** Madrid time, 0 to 23. Empty: only by hand. */
  hours: number[];
  /** Places of the ranking (0 = none). */
  top: number;
  contents: boolean;
  uploaded: boolean;
  now: boolean;
  top_contents: boolean;
  gains: boolean;
  fastest: boolean;
}

export interface Settings {
  telegram_chat_id: string | null;
  telegram_token_set: boolean;
  /** Group and forum topic of the Telegram summary. */
  telegram_stats_chat_id: string | null;
  telegram_stats_topic_id: string | null;
  telegram_stats_options: StatsOptions;
  latest_worker_version: string | null;
  min_worker_version: string | null;
  /** Collaborators see each other (nicks, uploads, ranking) on the app's Home. */
  community_visible: boolean;
  /** A TMDB key is stored (never returned). */
  tmdb_key_set: boolean;
  tmdb_cached: number;
  tmdb_pending: number;
  /** Last problem with TMDB: "invalid_key" or "network". */
  tmdb_error: string | null;
  /** Films and episodes handed out per turn ("1:5"), or "off". */
  dispatch_mix: string;
}

/** Cached TMDB data of a row (absent when the row has no TMDB id). */
export interface TmdbView {
  title: string | null;
  year: number | null;
  overview: string | null;
  /** Full image.tmdb.org URL (w342). */
  poster: string | null;
  episode_name: string | null;
  status: "ok" | "not_found" | "pending" | "error";
}

export interface ReplicaAccount {
  label: string;
  host: string;
  port: number;
  tls: boolean;
  username: string | null;
  password_set: boolean;
  connections: number;
}

export interface ReplicaAccountInput {
  original_label?: string;
  label: string;
  host: string;
  port: number;
  tls: boolean;
  username?: string;
  password?: string;
  connections: number;
}

export interface ReplicaAccountTestInput {
  label?: string;
  host: string;
  port: number;
  tls: boolean;
  username?: string;
  password?: string;
}

export interface ReplicaTestResult {
  connected: boolean;
  authenticated: boolean;
  stat_ok: boolean;
  latency_ms: number;
}

export interface ReplicaCheckerSummary {
  worker_id: string;
  coordinator: boolean;
  worker: string;
  checked_at: number;
  tasks: number;
  segments_total: number;
  segments_present: number;
}

/** What «check now» did: a full round, the waiting retry moved to now, or nothing (already running). */
export type CheckNowOutcome = "started" | "advanced" | "running";

export type ReplicaSummaryStatus = "verified" | "pending" | "incomplete" | "unavailable" | "unchecked";

export interface NzbReplicaSummary {
  nzb_state: string;
  status: ReplicaSummaryStatus;
  segments_present: number;
  segments_total: number;
  checked_at: number | null;
  checks: ReplicaCheckerSummary[];
}

export interface ReplicaStats {
  verified: number;
  pending: number;
  incomplete: number;
  unavailable: number;
  /** Of `unavailable`, those whose job already has a new good upload. */
  unavailable_replaced?: number;
  queued_tasks: number;
  leased_tasks: number;
  gating: boolean;
}

export interface ReplicaSpool {
  id: string;
  omicron: boolean;
  online_workers: number;
}

export interface Home {
  stats: Stats;
  replica?: ReplicaStats;
  spools?: ReplicaSpool[];
  published_today: number;
  /** Sum of every active upload, bytes per second. */
  upload_bps: number;
  /** Sum of every worker's average over the last 5 minutes, across jobs. */
  upload_bps_avg?: number;
  recent: CatalogRow[];
  active: Job[];
}

export interface WorkerActivity {
  job_id: string;
  title: string | null;
  kind: Kind | null;
  tmdb_id: number | null;
  season: number | null;
  episode: number | null;
  upload_bps: number;
  bytes_total: number;
  bytes_confirmed: number;
  tmdb: TmdbView | null;
}

export interface Stats {
  workers_registered: number;
  workers_connected: number;
  workers_available: number;
  workers_resting: number;
  jobs_pending: number;
  jobs_active: number;
  jobs_completed: number;
  jobs_failed: number;
  jobs_reused: number;
  files_processed: number;
  bytes_downloaded: number;
  bytes_uploaded: number;
  nzbs_generated: number;
  nzbs_imported: number;
  matches_pending_verification: number;
  estimated_bytes_saved: number;
  queue_paused: boolean;
}
export interface Job {
  id: string;
  link: string;
  normalized_link: string;
  source_id: string | null;
  priority: number;
  state: string;
  attempts: number;
  max_attempts: number;
  last_error: string | null;
  worker_id: string | null;
  nzb_id: string | null;
  bytes_total: number;
  bytes_confirmed: number;
  created_at: number;
  updated_at: number;
  completed_at: number | null;
  kind: Kind | null;
  tmdb_id: number | null;
  season: number | null;
  episode: number | null;
  quality: string | null;
  audio: string | null;
  /** Content already uploaded or being uploaded: waits until new content is done. */
  repeated: boolean;
  /** Unix seconds before which a delayed retry is not handed out (0 = none). */
  not_before: number;
  tmdb: TmdbView | null;
  /** Main file name reported by the worker. */
  display_title?: string;
  /** Extra retry rounds used after the queue ran dry (max 3). */
  rounds?: number;
}
export interface Worker {
  id: string;
  name: string;
  platform: string;
  app_version: string;
  status: string;
  status_detail: string | null;
  revoked: boolean;
  last_seen: number;
  bytes_downloaded: number;
  bytes_uploaded: number;
  jobs_completed: number;
  jobs_failed: number;
  /** Nick the worker shows to other collaborators. */
  nick: string | null;
  created_at: number;
  /** What it is uploading right now. */
  current: WorkerActivity | null;
  /** Average upload speed over the last 5 minutes, across jobs. */
  upload_bps_avg?: number;
  /** Highest upload speed measured (over one heartbeat) and when. */
  peak_upload_bps?: number;
  peak_upload_bps_at?: number | null;
}
export interface CatalogMediaInfo {
  width?: number;
  height?: number;
  video_codec?: string;
  hdr_format?: string;
  duration_secs?: number | null;
  container_title?: string;
  audio?: { codec: string; channels: number; language: string }[];
  subtitles?: { language: string; forced: boolean }[];
}
export interface CatalogEvent {
  id: number;
  catalog_file_id: number | null;
  nzb_id: string | null;
  event_type: string;
  original_name: string | null;
  normalized_name: string | null;
  match_source: string | null;
  detail: string | null;
  created_at: number;
}
export interface CatalogRow {
  id: number;
  job_id: string | null;
  nzb_id: string;
  original_name: string;
  publish_name: string;
  size: number;
  sha256: string | null;
  provenance: string;
  confidence: string;
  worker_id: string | null;
  published_at: number;
  kind: Kind | null;
  tmdb_id: number | null;
  season: number | null;
  episode: number | null;
  quality: string | null;
  audio: string | null;
  tmdb: TmdbView | null;
  normalized_name?: string | null;
  media_info?: CatalogMediaInfo | null;
  duration_secs?: number | null;
  match_source?: string | null;
  match_status?: string | null;
  warnings?: string[];
  replica?: NzbReplicaSummary | null;
  /** Worker that published the file. */
  uploader?: { id: string; name: string; nick?: string | null; invite?: string | null; revoked: boolean } | null;
}
export interface ExternalNzbJob {
  guid: string;
  title: string;
  source?: string;
  state: string;
  nzb_id?: string | null;
  attempts: number;
  last_error?: string | null;
  telegram_message_id?: string | null;
}
export interface ExternalNzbInput {
  guid: string;
  title: string;
  source?: string;
  media: MediaMeta[];
}
export type Kind = "movie" | "series";
export type BulkAction = "delete" | "cancel" | "retry" | "priority";
export interface JobFilter {
  state?: string;
  search?: string;
  kind?: Kind;
}
/** What a link is. Every field is required (season/episode only for series). */
export interface MediaMeta {
  kind: Kind;
  tmdb_id: number;
  season: number | null;
  episode: number | null;
  quality: string;
  audio: string;
}
/** Fields as stored on a row (empty for links imported before metadata existed). */
export type RowMeta = { [K in keyof MediaMeta]: MediaMeta[K] | null };
export interface ImportReport {
  added: number;
  duplicates: number;
  invalid: number;
  existing: number;
  rejected?: { line: number; problem: string }[];
}
export interface SearchResult {
  internal: CatalogRow[];
  external: { indexer: string; guid: string; title: string; size: number | null; category: string | null; pub_date: string | null }[];
  errors: string[];
  indexers_configured: number;
}

/** Characters per import request (the server accepts up to 16 MB per request). */
const IMPORT_CHUNK_CHARS = 2_000_000;
const MAX_REJECTED_SHOWN = 200;

/**
 * Imports a text of any size in consecutive requests of whole lines. The
 * report adds up every part, and rejected line numbers refer to the whole
 * text.
 */
export async function importInChunks(
  text: string,
  kind: Kind,
  onProgress: (done: number, total: number) => void,
): Promise<ImportReport> {
  const lines = text.split(/\r?\n/);
  const chunks: { start: number; text: string }[] = [];
  let start = 0;
  let buf: string[] = [];
  let size = 0;
  lines.forEach((l, i) => {
    if (size + l.length + 1 > IMPORT_CHUNK_CHARS && buf.length > 0) {
      chunks.push({ start, text: buf.join("\n") });
      start = i;
      buf = [];
      size = 0;
    }
    buf.push(l);
    size += l.length + 1;
  });
  if (buf.length > 0) chunks.push({ start, text: buf.join("\n") });
  const total: ImportReport = { added: 0, duplicates: 0, invalid: 0, existing: 0, rejected: [] };
  for (const [n, c] of chunks.entries()) {
    onProgress(n + 1, chunks.length);
    const r = await api.importLinks(c.text, kind);
    total.added += r.added;
    total.duplicates += r.duplicates;
    total.invalid += r.invalid;
    total.existing += r.existing;
    for (const x of r.rejected ?? []) {
      if (total.rejected!.length < MAX_REJECTED_SHOWN) total.rejected!.push({ line: c.start + x.line, problem: x.problem });
    }
  }
  return total;
}
