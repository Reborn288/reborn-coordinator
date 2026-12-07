import type { TFunction } from "i18next";
import { ChevronLeft, ChevronRight, Download, ExternalLink, FilePlus, History, Pencil, RefreshCw, Search, ShieldCheck, Trash, Check, X } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import ExternalNzbQueue from "../components/ExternalNzbQueue";
import { KindTabs, MetaChips, MetaEditor, type KindTab } from "../components/Media";
import { Button, Card, Chip, Drawer, EmptyState, Input, LinkButton, Notice, Poster, Select, Spinner, Status, cn, formatBytes, type Tone } from "../components/ui";
import { api, type CatalogEvent, type CheckNowOutcome, type CatalogRow, type Kind, type NzbReplicaSummary, type ReplicaSummaryStatus, type TmdbView } from "../lib/api";
import { ago, pad2, stateTone, tmdbUrl } from "../lib/format";

/** One card: every file of a film, or every episode file of a series. */
interface Group {
  key: string;
  kind: Kind | null;
  tmdbId: number | null;
  title: string;
  tmdb: TmdbView | null;
  rows: CatalogRow[];
  size: number;
  latest: number;
  /** Worst confidence among its files. */
  confidence: string;
  /** Worst replica verification status among its files. */
  replicaStatus: ReplicaSummaryStatus;
}

const CONF_ORDER = ["unverified", "probable", "confirmed"];
const REPLICA_ORDER: ReplicaSummaryStatus[] = ["unavailable", "incomplete", "pending", "unchecked", "verified"];

function replicaTone(status: string): Tone {
  switch (status) {
    case "verified":
      return "good";
    case "pending":
      return "info";
    case "incomplete":
      return "warn";
    case "unavailable":
      return "bad";
    default:
      return "neutral";
  }
}

function replicaSummaryLabel(t: TFunction, rep?: NzbReplicaSummary | null): string {
  const st = rep?.status ?? "unchecked";
  if (st === "incomplete") return t("catalog.replica.incompleteShort");
  return t(`catalog.replica.${st}`, st);
}

function groupRows(rows: CatalogRow[]): Group[] {
  const map = new Map<string, Group>();
  for (const r of rows) {
    const key = r.kind && r.tmdb_id ? `${r.kind}:${r.tmdb_id}` : `file:${r.id}`;
    let g = map.get(key);
    const rs: ReplicaSummaryStatus = r.replica?.status ?? "unchecked";
    if (!g) {
      g = { key, kind: r.kind, tmdbId: r.tmdb_id, title: "", tmdb: null, rows: [], size: 0, latest: 0, confidence: "confirmed", replicaStatus: rs };
      map.set(key, g);
    }
    g.rows.push(r);
    g.size += r.size;
    g.latest = Math.max(g.latest, r.published_at);
    if (!g.tmdb?.title && r.tmdb) g.tmdb = r.tmdb;
    if (CONF_ORDER.indexOf(r.confidence) < CONF_ORDER.indexOf(g.confidence)) g.confidence = r.confidence;
    if (REPLICA_ORDER.indexOf(rs) < REPLICA_ORDER.indexOf(g.replicaStatus)) g.replicaStatus = rs;
  }
  for (const g of map.values()) {
    g.title = g.tmdb?.title ?? prettyName(g.rows[0]!.original_name);
  }
  return [...map.values()].sort((a, b) => b.latest - a.latest);
}

/** "Some.Film.2001.1080p.mkv" → "Some Film 2001 1080p". */
function prettyName(file: string): string {
  return file.replace(/\.[a-z0-9]{2,4}$/i, "").replace(/[._]+/g, " ").trim() || file;
}

const uniq = (xs: (string | null)[]) => [...new Set(xs.filter((x): x is string => !!x))];

function seasonsOf(g: Group): Map<number, Map<number, CatalogRow[]>> {
  const seasons = new Map<number, Map<number, CatalogRow[]>>();
  for (const r of g.rows) {
    const s = r.season ?? 0;
    const e = r.episode ?? 0;
    if (!seasons.has(s)) seasons.set(s, new Map());
    const eps = seasons.get(s)!;
    eps.set(e, [...(eps.get(e) ?? []), r]);
  }
  return new Map([...seasons.entries()].sort((a, b) => a[0] - b[0]).map(([s, eps]) => [s, new Map([...eps.entries()].sort((a, b) => a[0] - b[0]))]));
}

function confTone(c: string): Tone {
  return stateTone(c);
}

function GroupCard({ g, onOpen }: { g: Group; onOpen: () => void }) {
  const { t } = useTranslation();
  const series = g.kind === "series";
  const seasons = series ? seasonsOf(g) : null;
  const episodes = seasons ? [...seasons.values()].reduce((n, eps) => n + eps.size, 0) : 0;
  return (
    <button type="button" onClick={onOpen} className="group flex min-w-0 flex-col self-start text-left outline-none">
      <div className="relative">
        <Poster src={g.tmdb?.poster} title={g.title} kind={g.kind} className="w-full shadow-sm ring-1 ring-line transition group-hover:-translate-y-0.5 group-hover:shadow-lg group-focus-visible:ring-2 group-focus-visible:ring-accent" />
        {g.confidence !== "confirmed" && (
          <span className="absolute top-2 left-2">
            <Status tone={confTone(g.confidence)}>{t(`states.${g.confidence}`)}</Status>
          </span>
        )}
        {g.replicaStatus !== "unchecked" && (
          <span className="absolute right-2 bottom-2">
            <Status tone={replicaTone(g.replicaStatus)}>
              {g.replicaStatus === "incomplete"
                ? t("catalog.replica.incompleteShort")
                : t(`catalog.replica.${g.replicaStatus}`, g.replicaStatus)}
            </Status>
          </span>
        )}
      </div>
      <h3 className="mt-2 line-clamp-2 font-medium leading-snug" title={g.title}>
        {g.title}
      </h3>
      <div className="text-sm text-muted">
        {g.tmdb?.year ?? (g.tmdbId ? `TMDB ${g.tmdbId}` : t("catalog.unidentified"))}
      </div>
      <div className="mt-1 flex flex-wrap gap-1">
        {series ? (
          <>
            <Chip tone="accent">{t("catalog.seasons", { count: seasons!.size })}</Chip>
            <Chip tone="accent">{t("catalog.episodes", { count: episodes })}</Chip>
          </>
        ) : (
          uniq(g.rows.map((r) => r.quality)).map((q) => <Chip key={q}>{q}</Chip>)
        )}
        {uniq(g.rows.map((r) => r.audio))
          .slice(0, 2)
          .map((a) => (
            <Chip key={a} className="max-w-32" title={a}>
              {a}
            </Chip>
          ))}
      </div>
      <div className="mt-1 text-xs text-muted">
        {t("catalog.files", { count: g.rows.length })} · {formatBytes(g.size)}
      </div>
    </button>
  );
}

function FileRow({ r, reload, onError }: { r: CatalogRow; reload: () => Promise<unknown>; onError: (m: string) => void }) {
  const { t, i18n } = useTranslation();
  const [editing, setEditing] = useState(false);
  const [showEvents, setShowEvents] = useState(false);
  const [events, setEvents] = useState<CatalogEvent[] | null>(null);
  const run = async (f: () => Promise<unknown>) => {
    try {
      await f();
      await reload();
    } catch (e) {
      onError(String((e as Error).message));
    }
  };
  // «Check now» runs in the background: say what it did and refresh until a
  // result newer than the click arrives (or two minutes pass).
  const [check, setCheck] = useState<{ outcome: CheckNowOutcome; since: number; done: boolean } | null>(null);
  const checkNow = async () => {
    const since = Math.floor(Date.now() / 1000);
    try {
      const res = await api.checkNzbNow(r.nzb_id);
      setCheck({ outcome: res.outcome ?? "started", since, done: false });
      await reload();
    } catch (e) {
      onError(String((e as Error).message));
    }
  };
  const checkedAt = r.replica?.checked_at ?? 0;
  const checkDone = !!check && checkedAt >= check.since;
  useEffect(() => {
    if (!check || check.done) return;
    if (checkDone) {
      setCheck({ ...check, done: true });
      return;
    }
    if (Date.now() / 1000 - check.since > 120) {
      setCheck(null);
      return;
    }
    const timer = setTimeout(() => void reload(), 3000);
    return () => clearTimeout(timer);
  }, [check, checkDone, r, reload]);
  const toggleEvents = async () => {
    const next = !showEvents;
    setShowEvents(next);
    if (next) {
      try {
        setEvents(await api.catalogEvents(r.id, 30));
      } catch (e) {
        onError(String((e as Error).message));
      }
    }
  };
  const mins = r.duration_secs ? Math.round(r.duration_secs / 60) : null;
  const warnings = r.warnings ?? [];
  return (
    <li className="rounded-lg border border-line p-3">
      <div className="flex flex-wrap items-start gap-2">
        <div className="min-w-0 flex-1">
          <div className="truncate text-sm font-medium" title={r.normalized_name ?? r.original_name}>
            {r.normalized_name ?? r.original_name}
          </div>
          {r.normalized_name && r.normalized_name !== r.original_name && (
            <div className="truncate text-xs text-muted" title={r.original_name}>
              {t("catalog.originalLabel")}: {r.original_name}
            </div>
          )}
          <div className="mt-1 flex flex-wrap items-center gap-1">
            <MetaChips m={{ ...r, season: null, episode: null }} />
            <Chip>{formatBytes(r.size)}</Chip>
            {mins ? <Chip>{mins} min</Chip> : null}
            {r.media_info?.video_codec && <Chip>{r.media_info.video_codec}</Chip>}
            {r.media_info?.hdr_format && <Chip>{r.media_info.hdr_format}</Chip>}
            {r.match_source && <Chip>{t(`catalog.source.${r.match_source}`, r.match_source)}</Chip>}
            {r.match_status && r.match_status !== "confirmed" && (
              <Status tone={r.match_status === "needs_review" ? "warn" : "neutral"}>
                {t(`catalog.matchStatus.${r.match_status}`, r.match_status)}
              </Status>
            )}
            <Status tone={confTone(r.confidence)}>{t(`states.${r.confidence}`)}</Status>
            {warnings.map((w) => (
              <Status key={w} tone={w === "latino_audio" ? "info" : "warn"}>
                {t(`catalog.warn.${w}`, w)}
              </Status>
            ))}
          </div>
          <div className="mt-1 text-xs text-muted">
            {t("catalog.published", { when: ago(r.published_at, i18n.language) })} ·{" "}
            {r.uploader ? (
              <span title={r.uploader.id}>
                {t("catalog.uploadedBy", { who: r.uploader.nick ?? r.uploader.name })}
                {r.uploader.invite && r.uploader.invite !== (r.uploader.nick ?? r.uploader.name) && ` (${t("catalog.invite", { label: r.uploader.invite })})`}
                {r.uploader.revoked && (
                  <>
                    {" "}
                    <Status tone="bad">{t("workers.revoked")}</Status>
                  </>
                )}
              </span>
            ) : (
              t(`states.${r.provenance}`, r.provenance)
            )}
          </div>
          {r.sha256 && <div className="mt-0.5 truncate font-mono text-[11px] text-muted">SHA-256 {r.sha256}</div>}
          <div className="mt-2 rounded-md border border-line bg-surface-2/60 p-2 text-xs">
            <div className="flex flex-wrap items-center gap-2">
              <span className="font-semibold text-muted">{t("catalog.replicaColumn")}:</span>
              <Status tone={replicaTone(r.replica?.status ?? "unchecked")}>{replicaSummaryLabel(t, r.replica)}</Status>
              {r.replica && r.replica.segments_total > 0 && (
                <span className="text-muted">
                  {t("catalog.replicaSegments", { present: r.replica.segments_present, total: r.replica.segments_total })}
                </span>
              )}
              <Button
                size="sm"
                variant="outline"
                className="ml-auto h-7 px-2 text-xs"
                disabled={!!check && !check.done}
                onClick={() => void checkNow()}
              >
                {check && !check.done ? <Spinner className="size-3" /> : <ShieldCheck size={13} />} {t("catalog.replicaCheckNow")}
              </Button>
            </div>
            {check && (
              <div className={cn("mt-1 text-[11px]", check.done ? "text-good" : "text-muted")} role="status">
                {check.done
                  ? t("catalog.replicaDone")
                  : `${t(check.outcome === "started" ? "catalog.replicaQueued" : check.outcome === "advanced" ? "catalog.replicaAdvanced" : "catalog.replicaRunning")} · ${t("catalog.replicaChecking")}`}
              </div>
            )}
            {r.replica && r.replica.checks.length > 0 && (
              <ul className="mt-2 divide-y divide-line/50 text-[11px]">
                {r.replica.checks.map((check) => (
                  <li key={check.worker_id} className="flex flex-wrap items-center justify-between gap-x-3 py-1">
                    <span className="font-medium">{check.coordinator ? t("catalog.replicaCoordinator") : check.worker}</span>
                    <span className="text-muted">{t("catalog.replicaReports", { count: check.tasks })}</span>
                    <span className="text-muted" title={new Date(check.checked_at * 1000).toLocaleString(i18n.language)}>
                      {ago(check.checked_at, i18n.language)}
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </div>
        </div>
      </div>
      <div className="mt-2 flex flex-wrap gap-1">
        <LinkButton href={api.nzbUrl(r.nzb_id)} variant="primary">
          <Download size={14} /> {t("catalog.download")}
        </LinkButton>
        {r.confidence !== "confirmed" && (
          <Button
            size="sm"
            variant="outline"
            onClick={() => {
              const sha = prompt(t("catalog.shaPrompt"))?.trim();
              if (sha) run(() => api.review(r.id, true, sha));
            }}
          >
            <Check size={14} /> {t("catalog.confirm")}
          </Button>
        )}
        {r.confidence === "probable" && (
          <Button size="sm" variant="ghost" onClick={() => run(() => api.review(r.id, false))}>
            <X size={14} /> {t("catalog.reject")}
          </Button>
        )}
        <Button size="sm" variant="ghost" onClick={() => setEditing(!editing)}>
          <Pencil size={14} /> {t("catalog.editMeta")}
        </Button>
        <Button size="sm" variant="ghost" onClick={() => run(() => api.reidentifyCatalog(r.id))}>
          <RefreshCw size={14} /> {t("catalog.reidentify")}
        </Button>
        <Button size="sm" variant="ghost" onClick={toggleEvents}>
          <History size={14} /> {t("catalog.history")}
        </Button>
        <Button
          size="sm"
          variant="danger"
          className="ml-auto"
          onClick={() => confirm(t("catalog.deleteConfirm", { name: r.original_name })) && run(() => api.deleteCatalog(r.id))}
        >
          <Trash size={14} /> {t("catalog.delete")}
        </Button>
      </div>
      {editing && <MetaEditor m={r} fallbackKind={r.kind ?? "movie"} save={(m) => api.setCatalogMeta(r.id, m).then(reload)} onDone={() => setEditing(false)} />}
      {showEvents && (
        <div className="mt-2 rounded border border-line bg-surface-2 p-2 text-xs">
          {events === null ? (
            <Spinner />
          ) : events.length === 0 ? (
            <div className="text-muted">{t("catalog.historyEmpty")}</div>
          ) : (
            <ul className="space-y-1">
              {events.map((ev) => (
                <li key={ev.id} className="flex flex-wrap items-baseline gap-2">
                  <span className="font-mono text-[11px] font-medium">{ev.event_type}</span>
                  {ev.match_source && (
                    <span className="text-muted">({t(`catalog.source.${ev.match_source}`, ev.match_source)})</span>
                  )}
                  <span className="ml-auto text-[11px] text-muted">{ago(ev.created_at, i18n.language)}</span>
                  {ev.normalized_name && (
                    <span className="w-full truncate text-[11px] font-medium">{ev.normalized_name}</span>
                  )}
                  {ev.detail && <code className="w-full truncate text-[11px] text-muted">{ev.detail}</code>}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
    </li>
  );
}

function Detail({ g, reload, onError }: { g: Group; reload: () => Promise<unknown>; onError: (m: string) => void }) {
  const { t } = useTranslation();
  const link = tmdbUrl(g.kind, g.tmdbId);
  const seasons = g.kind === "series" ? seasonsOf(g) : null;
  return (
    <div>
      <div className="flex gap-4 border-b border-line bg-surface-2 p-5">
        <Poster src={g.tmdb?.poster} title={g.title} kind={g.kind} className="w-28 shadow-md" />
        <div className="min-w-0">
          <h3 className="text-xl font-semibold leading-tight">{g.title}</h3>
          <div className="mt-1 flex flex-wrap items-center gap-1.5 text-sm text-muted">
            {g.tmdb?.year && <span>{g.tmdb.year}</span>}
            <Chip>{t(g.kind === "series" ? "media.serie" : g.kind === "movie" ? "media.movie" : "catalog.unidentified")}</Chip>
            <span>
              {t("catalog.files", { count: g.rows.length })} · {formatBytes(g.size)}
            </span>
          </div>
          <p className="mt-2 text-sm leading-relaxed">{g.tmdb?.overview ?? <span className="text-muted">{t("catalog.noOverview")}</span>}</p>
          {link && (
            <a href={link} target="_blank" rel="noreferrer noopener" className="mt-2 inline-flex items-center gap-1 text-sm text-accent hover:underline">
              {t("catalog.onTmdb")} <ExternalLink size={13} />
            </a>
          )}
        </div>
      </div>
      <div className="space-y-3 p-5">
        {seasons ? (
          [...seasons.entries()].map(([s, eps], i) => (
            <details key={s} open={i === 0} className="group/season rounded-lg border border-line">
              <summary className="flex cursor-pointer list-none items-center gap-2 px-3 py-2.5 font-medium">
                <ChevronRight size={16} className="transition group-open/season:rotate-90" />
                {t("catalog.season", { n: s })}
                <span className="ml-auto text-sm font-normal text-muted">{t("catalog.episodes", { count: eps.size })}</span>
              </summary>
              <div className="space-y-3 border-t border-line p-3">
                {[...eps.entries()].map(([e, files]) => (
                  <div key={e}>
                    <div className="mb-1.5 flex items-baseline gap-2 text-sm">
                      <Chip tone="accent">
                        T{pad2(s)}E{pad2(e)}
                      </Chip>
                      <span className="truncate font-medium">{files.find((f) => f.tmdb?.episode_name)?.tmdb?.episode_name ?? ""}</span>
                    </div>
                    <ul className="space-y-2">
                      {files.map((r) => (
                        <FileRow key={r.id} r={r} reload={reload} onError={onError} />
                      ))}
                    </ul>
                  </div>
                ))}
              </div>
            </details>
          ))
        ) : (
          <>
            <h4 className="text-sm font-semibold text-muted">{t("catalog.filesTitle")}</h4>
            <ul className="space-y-2">
              {g.rows.map((r) => (
                <FileRow key={r.id} r={r} reload={reload} onError={onError} />
              ))}
            </ul>
          </>
        )}
      </div>
    </div>
  );
}

/** Titles per page; the server caps it at 200. */
const PAGE_SIZES = [25, 50, 100, 200];

export default function Catalog() {
  const { t } = useTranslation();
  const [rows, setRows] = useState<CatalogRow[] | null>(null);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(0);
  const [pageSize, setPageSize] = useState(100);
  const [search, setSearch] = useState("");
  const [query, setQuery] = useState("");
  const [conf, setConf] = useState("");
  const [replicaFilter, setReplicaFilter] = useState("");
  const [tab, setTab] = useState<KindTab>("");
  const [msg, setMsg] = useState<string | null>(null);
  const [open, setOpen] = useState<string | null>(null);
  const pages = Math.max(1, Math.ceil(total / pageSize));
  // Search waits for a pause in typing; it runs on the server over the whole catalog.
  useEffect(() => {
    const id = setTimeout(() => setQuery(search.trim()), 300);
    return () => clearTimeout(id);
  }, [search]);
  // Paged by title on the server: a page of a few files would split series, and
  // filtering a capped page here hid every film behind a burst of new episodes.
  const latest = useRef(0);
  const load = () => {
    const seq = ++latest.current;
    return api
      .catalogTitles(
        { search: query || undefined, confidence: conf || undefined, kind: tab || undefined, replica: replicaFilter || undefined },
        pageSize,
        page * pageSize,
      )
      .then((r) => {
        if (seq !== latest.current) return; // a newer filter or page answered first
        setRows(r.files);
        setTotal(r.total);
      })
      .catch((e) => seq === latest.current && setMsg(String((e as Error).message)));
  };
  // A new filter starts at the first page.
  useEffect(() => setPage(0), [query, conf, tab, replicaFilter, pageSize]);
  useEffect(() => {
    setRows(null);
    load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [query, conf, tab, replicaFilter, page, pageSize]);
  const groups = useMemo(() => groupRows(rows ?? []), [rows]);
  const current = groups.find((g) => g.key === open) ?? null;
  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center gap-2">
        <div className="relative w-full max-w-sm">
          <Search size={16} className="pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-muted" />
          <Input className="pl-9" placeholder={t("catalog.searchTitle")} value={search} onChange={(e) => setSearch(e.target.value)} />
        </div>
        <KindTabs value={tab} onChange={setTab} />
        <Select value={conf} onChange={(e) => setConf(e.target.value)} aria-label={t("catalog.confidence")}>
          <option value="">{t("catalog.anyConfidence")}</option>
          {["confirmed", "probable", "unverified"].map((c) => (
            <option key={c} value={c}>
              {t(`states.${c}`)}
            </option>
          ))}
        </Select>
        <Select value={replicaFilter} onChange={(e) => setReplicaFilter(e.target.value)} aria-label={t("catalog.replicaColumn")}>
          <option value="">{t("catalog.anyReplica")}</option>
          {(["verified", "pending", "incomplete", "corrupt", "unavailable", "unchecked"] as const).map((st) => (
            <option key={st} value={st}>
              {st === "incomplete" ? t("catalog.replica.incompleteShort") : t(`catalog.replica.${st}`, st)}
            </option>
          ))}
        </Select>
        <label className={cn("ml-auto inline-flex h-9 cursor-pointer items-center gap-1.5 rounded-lg border border-line bg-surface px-3 text-sm font-medium hover:bg-surface-2")}>
          <FilePlus size={16} /> {t("catalog.importNzb")}
          <input
            type="file"
            accept=".nzb,application/x-nzb"
            className="sr-only"
            onChange={async (e) => {
              const f = e.target.files?.[0];
              e.target.value = "";
              if (!f) return;
              try {
                await api.importNzb(await f.text());
                load();
              } catch (err) {
                setMsg(String((err as Error).message));
              }
            }}
          />
        </label>
      </div>
      {msg && (
        <Notice tone="bad" onClose={() => setMsg(null)}>
          {msg}
        </Notice>
      )}
      {rows === null ? (
        <Spinner />
      ) : groups.length === 0 ? (
        <Card>
          <EmptyState title={t("catalog.empty")} />
        </Card>
      ) : (
        <>
          <p className="text-sm text-muted">
            {t("catalog.count", { count: total })} · {t("jobs.page.range", { from: page * pageSize + 1, to: Math.min(total, page * pageSize + groups.length), total })}
          </p>
          <div className="grid grid-cols-2 gap-x-4 gap-y-6 sm:grid-cols-3 md:grid-cols-4 lg:grid-cols-5 2xl:grid-cols-6">
            {groups.map((g) => (
              <GroupCard key={g.key} g={g} onOpen={() => setOpen(g.key)} />
            ))}
          </div>
        </>
      )}
      {total > 0 && (
        <div className="flex flex-wrap items-center gap-2 text-sm">
          <Select className="h-8" aria-label={t("jobs.page.size")} value={pageSize} onChange={(e) => setPageSize(Number(e.target.value))}>
            {PAGE_SIZES.map((n) => (
              <option key={n} value={n}>
                {t("jobs.page.perPage", { n })}
              </option>
            ))}
          </Select>
          <span className="ml-auto text-muted">{t("jobs.page.of", { page: page + 1, pages })}</span>
          <Button size="icon" variant="outline" disabled={page === 0} onClick={() => setPage(page - 1)} aria-label="‹">
            <ChevronLeft size={16} />
          </Button>
          <Button size="icon" variant="outline" disabled={page + 1 >= pages} onClick={() => setPage(page + 1)} aria-label="›">
            <ChevronRight size={16} />
          </Button>
        </div>
      )}
      <Drawer open={!!current} onClose={() => setOpen(null)} title={current?.title ?? ""}>
        {current && <Detail g={current} reload={load} onError={setMsg} />}
      </Drawer>
      <ExternalNzbQueue />
    </div>
  );
}
