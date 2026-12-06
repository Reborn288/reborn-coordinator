import { Ban, ChevronLeft, ChevronRight, Download, ExternalLink, ListTodo, Pencil, Plus, RotateCcw, Search, Trash, ArrowUp, X } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { IMPORT_FORMAT, KindTabs, MetaChips, MetaEditor, type KindTab } from "../components/Media";
import { QueueToggle } from "../components/QueueToggle";
import { Button, Card, Chip, EmptyState, Input, Label, LinkButton, Notice, Poster, Progress, Segmented, Select, Status, Textarea, cn, formatBytes } from "../components/ui";
import { api, importInChunks, type BulkAction, type ImportReport, type Job, type JobFilter, type Kind } from "../lib/api";
import { ago, jobStatus, jobTitle, linkHost } from "../lib/format";

const STATES = ["", "pending", "running", "retrying", "completed", "failed", "cancelled", "reused"];
const PAGE_SIZES = [50, 100, 200, 500];

function ImportPanel({ onDone, onClose }: { onDone: () => void; onClose: () => void }) {
  const { t } = useTranslation();
  const [text, setText] = useState("");
  const [kind, setKind] = useState<Kind>("movie");
  const [report, setReport] = useState<ImportReport | null>(null);
  const [file, setFile] = useState<File | null>(null);
  const [fileKey, setFileKey] = useState(0);
  const [progress, setProgress] = useState<[number, number] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const clearFile = () => {
    setFile(null);
    setFileKey((k) => k + 1);
  };
  const fmt = IMPORT_FORMAT[kind];
  return (
    <Card>
      <div className="mb-3 flex items-center gap-2">
        <h2 className="mr-auto text-base font-semibold">{t("jobs.import")}</h2>
        <Button variant="ghost" size="icon" onClick={onClose} aria-label={t("media.cancel")}>
          <X size={16} />
        </Button>
      </div>
      <Segmented
        label={t("media.kind")}
        value={kind}
        onChange={(k) => {
          setKind(k);
          setReport(null);
        }}
        options={[
          ["movie", t("media.movies")],
          ["series", t("media.series")],
        ]}
      />
      <p className="mt-3 text-sm text-muted">{t("jobs.importHelp")}</p>
      <pre className="my-2 overflow-x-auto rounded-lg bg-surface-2 p-2.5 text-xs">
        {fmt.header}
        {"\n"}
        {fmt.example}
      </pre>
      <Textarea value={text} onChange={(e) => setText(e.target.value)} placeholder={fmt.example} disabled={!!file || !!progress} />
      <div className="mt-3 flex flex-wrap items-end gap-3">
        <div>
          <Label>{t("jobs.file")}</Label>
          <input
            key={fileKey}
            type="file"
            accept=".txt,.csv,text/plain,text/csv"
            className="text-sm file:mr-2 file:rounded-md file:border file:border-line file:bg-surface file:px-2 file:py-1 file:text-sm"
            disabled={!!progress}
            onChange={(e) => {
              setReport(null);
              setFile(e.target.files?.[0] ?? null);
            }}
          />
          {file && (
            <span className="ml-2 text-sm text-muted">
              {formatBytes(file.size)}{" "}
              <button type="button" className="underline" onClick={clearFile} disabled={!!progress}>
                {t("jobs.removeFile")}
              </button>
            </span>
          )}
        </div>
        <Button
          className="ml-auto"
          disabled={(!file && !text.trim()) || !!progress}
          onClick={async () => {
            setError(null);
            try {
              const source = file ? await file.text() : text;
              const r = await importInChunks(source, kind, (d, n) => setProgress([d, n]));
              setReport(r);
              if (r.invalid === 0) {
                setText("");
                clearFile();
              }
              onDone();
            } catch (e) {
              setError(String((e as Error).message));
            } finally {
              setProgress(null);
            }
          }}
        >
          <Plus size={16} /> {t("jobs.add")}
        </Button>
      </div>
      {progress && progress[1] > 1 && <p className="mt-2 text-sm text-muted">{t("jobs.importing", { done: progress[0], total: progress[1] })}</p>}
      {error && (
        <div className="mt-3">
          <Notice tone="bad">{error}</Notice>
        </div>
      )}
      {report && (
        <div className="mt-3 space-y-1 text-sm">
          <Notice tone={report.invalid ? "info" : "good"}>{t("jobs.result", { ...report })}</Notice>
          {report.rejected && report.rejected.length > 0 && (
            <ul className="list-disc pl-5 text-bad">
              {report.rejected.map((r) => (
                <li key={r.line}>{t("jobs.rejectedLine", { line: r.line, problem: t(`jobs.problem.${r.problem}`) })}</li>
              ))}
            </ul>
          )}
        </div>
      )}
    </Card>
  );
}

function JobRow({ j, checked, onToggle, act }: { j: Job; checked: boolean; onToggle: () => void; act: (f: () => Promise<unknown>) => void }) {
  const { t, i18n } = useTranslation();
  const [editing, setEditing] = useState(false);
  const { title } = jobTitle(j);
  const st = jobStatus(j.state);
  const pct = j.bytes_total > 0 ? (100 * j.bytes_confirmed) / j.bytes_total : 0;
  const active = ["assigned", "running"].includes(j.state);
  return (
    <li className={cn("flex gap-3 px-4 py-3 transition", checked && "bg-accent-soft/40")}>
      <input type="checkbox" className="mt-1 size-4 shrink-0 accent-[var(--accent)]" aria-label={title} checked={checked} onChange={onToggle} />
      <Poster src={j.tmdb?.poster} title={title} kind={j.kind} className="w-12" />
      <div className="min-w-0 flex-1">
        <div className="flex flex-wrap items-baseline gap-x-2">
          <span className="truncate font-medium" title={title}>
            {title}
          </span>
          {j.tmdb?.year && <span className="text-sm text-muted">{j.tmdb.year}</span>}
          {j.tmdb?.episode_name && <span className="truncate text-sm text-muted">· {j.tmdb.episode_name}</span>}
        </div>
        <div className="mt-1 flex flex-wrap items-center gap-1">
          <Status tone={st.tone} pulse={st.pulse}>
            {t(`status.${j.state}`, j.state)}
          </Status>
          {!!j.rounds && j.rounds > 0 && (
            <Chip tone="warn" title={t("jobs.roundHint")}>
              {t("jobs.round", { n: j.rounds })}
            </Chip>
          )}
          {j.repeated && ["pending", "retrying"].includes(j.state) && (
            <Chip tone="warn" title={t("jobs.repeatedHint")}>
              {t("jobs.repeated")}
            </Chip>
          )}
          {j.state === "retrying" && j.not_before > Date.now() / 1000 && (
            <Chip tone="warn" title={t("jobs.delayedHint")}>
              {t("jobs.delayed", { when: ago(j.not_before, i18n.language) })}
            </Chip>
          )}
          <MetaChips m={j} />
        </div>
        {active && j.bytes_total > 0 && (
          <div className="mt-2 flex max-w-md items-center gap-2">
            <Progress value={pct} />
            <span className="whitespace-nowrap text-xs tabular-nums text-muted">{Math.round(pct)} %</span>
          </div>
        )}
        <div className="mt-1 flex flex-wrap items-center gap-x-2 text-xs text-muted">
          <a href={j.link} target="_blank" rel="noreferrer noopener" className="inline-flex min-w-0 items-center gap-1 hover:text-fg" title={j.link}>
            <ExternalLink size={11} /> <span className="truncate">{linkHost(j.link)}</span>
          </a>
          <span>· {t("jobs.added", { when: ago(j.created_at, i18n.language) })}</span>
          {j.priority !== 0 && <span>· {t("jobs.priority")} {j.priority}</span>}
          {j.attempts > 0 && (
            <span>
              · {t("jobs.attempts")} {j.attempts}/{j.max_attempts}
            </span>
          )}
        </div>
        {j.last_error && ["failed", "retrying"].includes(j.state) && <p className="mt-1 line-clamp-2 text-xs text-bad">{j.last_error}</p>}
        {editing && (
          <MetaEditor
            m={j}
            fallbackKind={j.kind ?? "movie"}
            save={(m) => api.setJobMeta(j.id, m)}
            onDone={() => {
              setEditing(false);
              act(async () => {});
            }}
          />
        )}
      </div>
      <div className="flex shrink-0 items-start gap-0.5">
        {j.nzb_id && (
          <LinkButton href={api.nzbUrl(j.nzb_id)} size="icon" variant="ghost" title={t("jobs.nzb")} aria-label={t("jobs.nzb")}>
            <Download size={16} />
          </LinkButton>
        )}
        {["failed", "cancelled"].includes(j.state) && (
          <Button size="icon" variant="ghost" title={t("jobs.retry")} aria-label={t("jobs.retry")} onClick={() => act(() => api.retry(j.id))}>
            <RotateCcw size={16} />
          </Button>
        )}
        <Button size="icon" variant="ghost" title={t("jobs.editMeta")} aria-label={t("jobs.editMeta")} onClick={() => setEditing(!editing)}>
          <Pencil size={16} />
        </Button>
        {!["completed", "cancelled", "reused", "failed"].includes(j.state) && (
          <Button size="icon" variant="ghost" title={t("jobs.cancel")} aria-label={t("jobs.cancel")} onClick={() => act(() => api.cancel(j.id))}>
            <Ban size={16} />
          </Button>
        )}
        {!active && (
          <Button size="icon" variant="danger" title={t("jobs.delete")} aria-label={t("jobs.delete")} onClick={() => confirm(t("jobs.deleteConfirm")) && act(() => api.deleteJob(j.id))}>
            <Trash size={16} />
          </Button>
        )}
      </div>
    </li>
  );
}

export default function Jobs() {
  const { t } = useTranslation();
  const [jobs, setJobs] = useState<Job[]>([]);
  const [state, setState] = useState("");
  const [search, setSearch] = useState("");
  const [tab, setTab] = useState<KindTab>("");
  const [importing, setImporting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(0);
  const [pageSize, setPageSize] = useState(100);
  // Selected ids on this page, or every job matching the filter.
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [allMatching, setAllMatching] = useState(false);
  const [bulkMsg, setBulkMsg] = useState<string | null>(null);
  const [paused, setPaused] = useState<boolean | null>(null);
  const filter: JobFilter = { state: state || undefined, search: search || undefined, kind: tab || undefined };
  const pages = Math.max(1, Math.ceil(total / pageSize));
  const load = () => {
    api.stats().then((st) => setPaused(st.queue_paused), () => {});
    return api.jobs(filter, pageSize, page * pageSize).then((r) => {
      setJobs(r.jobs);
      setTotal(r.total);
    });
  };
  // A new filter starts at the first page with nothing selected.
  useEffect(() => {
    setPage(0);
    setSelected(new Set());
    setAllMatching(false);
  }, [state, search, tab, pageSize]);
  useEffect(() => {
    load();
    const i = setInterval(load, 10000);
    return () => clearInterval(i);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [state, search, tab, page, pageSize]);
  const pageIds = jobs.map((j) => j.id);
  const pageAllSelected = pageIds.length > 0 && pageIds.every((id) => selected.has(id));
  const count = allMatching ? total : selected.size;
  const clearSelection = () => {
    setSelected(new Set());
    setAllMatching(false);
  };
  const toggle = (id: string) => {
    setAllMatching(false);
    const n = new Set(selected);
    if (n.has(id)) n.delete(id);
    else n.add(id);
    setSelected(n);
  };
  const act = async (f: () => Promise<unknown>) => {
    try {
      setError(null);
      await f();
      await load();
    } catch (e) {
      setError(String((e as Error).message));
    }
  };
  const runBulk = async (action: BulkAction) => {
    let priority: number | undefined;
    if (action === "priority") {
      const v = prompt(t("jobs.bulk.priorityPrompt"));
      if (v === null || !/^-?\d+$/.test(v.trim())) return;
      priority = Number(v.trim());
    }
    if (action === "delete" && !confirm(t("jobs.bulk.deleteConfirm", { count }))) return;
    await act(async () => {
      const r = await api.bulk(action, allMatching ? { all: true, filter } : { ids: [...selected] }, priority);
      setBulkMsg(t("jobs.bulk.result", r));
      clearSelection();
    });
  };
  return (
    <div className="space-y-4 pb-24">
      <div className="flex flex-wrap items-center gap-2">
        <div className="relative w-full max-w-xs">
          <Search size={16} className="pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-muted" />
          <Input className="pl-9" placeholder={t("jobs.searchPlaceholder")} value={search} onChange={(e) => setSearch(e.target.value)} />
        </div>
        <KindTabs value={tab} onChange={setTab} />
        <Select value={state} onChange={(e) => setState(e.target.value)} aria-label={t("jobs.state")}>
          {STATES.map((s) => (
            <option key={s} value={s}>
              {s ? t(`status.${s}`) : t("jobs.all")}
            </option>
          ))}
        </Select>
        <div className="ml-auto flex flex-wrap items-center gap-2">
          {paused !== null && <QueueToggle paused={paused} onChange={setPaused} />}
          <Button onClick={() => setImporting(!importing)}>
            <Plus size={16} /> {t("jobs.addLinks")}
          </Button>
        </div>
      </div>
      {paused && <Notice tone="info">{t("queue.pausedNotice")}</Notice>}
      {importing && <ImportPanel onDone={load} onClose={() => setImporting(false)} />}
      {error && (
        <Notice tone="bad" onClose={() => setError(null)}>
          {error}
        </Notice>
      )}
      {bulkMsg && (
        <Notice tone="info" onClose={() => setBulkMsg(null)}>
          {bulkMsg}
        </Notice>
      )}
      <Card className="p-0">
        <div className="flex items-center gap-3 border-b border-line px-4 py-2.5 text-sm text-muted">
          <input
            type="checkbox"
            className="size-4 accent-[var(--accent)]"
            aria-label={t("jobs.bulk.selectPage")}
            checked={pageAllSelected}
            onChange={() => {
              setAllMatching(false);
              const n = new Set(selected);
              pageIds.forEach((id) => (pageAllSelected ? n.delete(id) : n.add(id)));
              setSelected(n);
            }}
          />
          <span>{t("jobs.page.range", { from: total === 0 ? 0 : page * pageSize + 1, to: Math.min(total, (page + 1) * pageSize), total })}</span>
        </div>
        {jobs.length === 0 ? (
          <EmptyState icon={ListTodo} title={t("jobs.empty")} />
        ) : (
          <ul className="divide-y divide-line">
            {jobs.map((j) => (
              <JobRow key={j.id} j={j} checked={allMatching || selected.has(j.id)} onToggle={() => toggle(j.id)} act={act} />
            ))}
          </ul>
        )}
        <div className="flex flex-wrap items-center gap-2 border-t border-line px-4 py-2.5 text-sm">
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
      </Card>

      {/* Bulk actions: a bar that appears while something is selected. */}
      {count > 0 && (
        <div className="fixed inset-x-0 bottom-4 z-30 flex justify-center px-4">
          <div role="toolbar" aria-label={t("jobs.bulk.selected", { count })} className="flex max-w-full flex-wrap items-center gap-1 rounded-xl border border-line bg-surface px-3 py-2 shadow-2xl">
            <span className="px-1 text-sm font-semibold">{t("jobs.bulk.selected", { count })}</span>
            {pageAllSelected && !allMatching && total > pageIds.length && (
              <Button size="sm" variant="ghost" className="text-accent" onClick={() => setAllMatching(true)}>
                {t("jobs.bulk.selectAll", { count: total })}
              </Button>
            )}
            <span className="mx-1 h-5 w-px bg-line" />
            <Button size="sm" variant="ghost" onClick={() => runBulk("retry")}>
              <RotateCcw size={14} /> {t("jobs.retry")}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => runBulk("cancel")}>
              <Ban size={14} /> {t("jobs.cancel")}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => runBulk("priority")}>
              <ArrowUp size={14} /> {t("jobs.priority")}
            </Button>
            <Button size="sm" variant="danger" onClick={() => runBulk("delete")}>
              <Trash size={14} /> {t("jobs.delete")}
            </Button>
            <Button size="icon" variant="ghost" onClick={clearSelection} aria-label={t("jobs.bulk.clear")} title={t("jobs.bulk.clear")}>
              <X size={16} />
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
