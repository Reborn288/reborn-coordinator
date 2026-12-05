import { Chip, Button, Card } from "./ui";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { api, type ExternalNzbInput, type ExternalNzbJob } from "../lib/api";

const PAGE_SIZE = 25;
const STATES = ["pending", "stored", "sending", "sent", "failed", "uncertain"] as const;

function parseItems(text: string): ExternalNzbInput[] {
  const value: unknown = JSON.parse(text);
  const items = Array.isArray(value) ? value : (value as { items?: unknown } | null)?.items;
  if (!Array.isArray(items) || items.length === 0) throw new Error("Expected a non-empty JSON array or { items: [...] }.");
  for (const item of items) {
    if (!item || typeof item.guid !== "string" || !item.guid.trim() || typeof item.title !== "string" || !item.title.trim() || !Array.isArray(item.media) || item.media.length === 0) {
      throw new Error("Each item needs guid, title and a non-empty media array.");
    }
  }
  return items as ExternalNzbInput[];
}

export default function ExternalNzbQueue() {
  const { t, i18n } = useTranslation();
  const [jobs, setJobs] = useState<ExternalNzbJob[]>([]);
  const [counts, setCounts] = useState<Record<string, number>>({});
  const [offset, setOffset] = useState(0);
  const [opened, setOpened] = useState(false);
  const [json, setJson] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const load = async (at = offset) => {
    setBusy(true);
    try {
      const response = await api.externalNzbs(PAGE_SIZE, at);
      setJobs(response.jobs);
      setCounts(response.counts ?? {});
      setOffset(at);
      setError(null);
    }
    catch (e) { setError(String((e as Error).message)); }
    finally { setBusy(false); }
  };
  useEffect(() => { if (opened) void load(0); }, [opened]);

  return <section className="mt-4">
    <Button variant="outline" aria-expanded={opened} onClick={() => setOpened(!opened)}>{t("externalQueue.open")}</Button>
    {opened && <Card className="mt-3 space-y-4">
      <div>
        <h2 className="font-semibold">{t("externalQueue.title")}</h2>
        <p className="mt-1 text-sm text-muted">{t("externalQueue.help")}</p>
      </div>
      <dl className="flex flex-wrap gap-x-5 gap-y-2" aria-live="polite">
        {(["total", ...STATES] as const).map((state) => {
          const value = state === "total" ? Object.values(counts).reduce((sum, count) => sum + count, 0) : counts[state] ?? 0;
          return <div key={state}>
            <dt className="text-xs text-muted">{t(`externalQueue.counts.${state}`)}</dt>
            <dd className="text-lg font-semibold tabular-nums">{value.toLocaleString(i18n.language)}</dd>
          </div>;
        })}
      </dl>
      <label className="block text-sm font-medium" htmlFor="external-nzb-json">{t("externalQueue.json")}</label>
      <textarea id="external-nzb-json" className="min-h-36 w-full rounded-md border border-line bg-transparent p-2 font-mono text-xs" value={json} onChange={(e) => setJson(e.target.value)} placeholder='[{"guid":"…","title":"…","source":"…","media":[{"kind":"movie","tmdb_id":1,"season":null,"episode":null,"quality":"1080p","audio":"spa"}] }' />
      <div className="flex flex-wrap gap-2">
        <label className="cursor-pointer rounded-md border px-3 py-2 text-sm">{t("externalQueue.chooseFile")}<input type="file" accept=".json,application/json" className="sr-only" onChange={async (e) => { const f = e.target.files?.[0]; if (f) setJson(await f.text()); e.target.value = ""; }} /></label>
        <Button disabled={busy || !json.trim()} onClick={async () => {
          try { const items = parseItems(json); if (!confirm(t("externalQueue.enqueueConfirm", { count: items.length }))) return; setBusy(true); await api.queueExternalNzbs(items); setNotice(t("externalQueue.queued", { count: items.length })); setJson(""); await load(0); }
          catch (e) { setError(String((e as Error).message)); }
          finally { setBusy(false); }
        }}>{t("externalQueue.enqueue")}</Button>
        <Button variant="ghost" disabled={busy} onClick={() => void load()}>{t("common.refresh")}</Button>
      </div>
      {notice && <p role="status" className="text-sm text-good">{notice}</p>}
      {error && <p role="alert" className="text-sm text-bad">{error}</p>}
      <div className="overflow-x-auto"><table className="w-full text-left text-sm">
        <thead className="text-xs uppercase text-muted"><tr><th className="p-2">{t("externalQueue.name")}</th><th className="p-2">{t("externalQueue.state")}</th><th className="p-2">{t("externalQueue.attempts")}</th><th className="p-2">{t("externalQueue.telegram")}</th><th className="p-2">{t("externalQueue.error")}</th><th className="p-2">{t("jobs.actions")}</th></tr></thead>
        <tbody>{jobs.map((job) => {
          const uncertain = job.state === "uncertain";
          const retryable = job.state.toLowerCase() === "failed" || uncertain;
          return <tr key={job.guid} className="border-t border-line align-top">
            <td className="max-w-xs p-2"><div className="truncate" title={job.title}>{job.title}</div><div className="truncate font-mono text-xs text-muted" title={job.guid}>{job.source ? `${job.source} · ` : ""}{job.guid}</div></td>
            <td className="p-2"><Chip>{job.state}</Chip>{job.nzb_id && <div className="mt-1 font-mono text-xs">{job.nzb_id}</div>}</td>
            <td className="p-2">{job.attempts}</td><td className="p-2">{job.telegram_message_id || "—"}</td>
            <td className="max-w-xs whitespace-pre-wrap break-words p-2 text-bad">{job.last_error || "—"}</td>
            <td className="p-2">{retryable && <Button size="sm" variant="outline" disabled={busy} onClick={async () => {
              if (!confirm(t(uncertain ? "externalQueue.retryUncertainConfirm" : "externalQueue.retryConfirm", { title: job.title }))) return;
              setBusy(true); setError(null); try { await api.retryExternalNzb(job.guid); await load(); } catch (e) { setError(String((e as Error).message)); } finally { setBusy(false); }
            }}>{t("externalQueue.retry")}</Button>}</td>
          </tr>;
        })}</tbody>
      </table>{jobs.length === 0 && <p className="p-3 text-sm text-muted">{t("externalQueue.empty")}</p>}</div>
      <div className="flex items-center justify-between text-sm"><Button variant="ghost" disabled={busy || offset === 0} onClick={() => void load(Math.max(0, offset - PAGE_SIZE))}>{t("externalQueue.previous")}</Button><span>{t("externalQueue.page", { page: Math.floor(offset / PAGE_SIZE) + 1 })}</span><Button variant="ghost" disabled={busy || jobs.length < PAGE_SIZE} onClick={() => void load(offset + PAGE_SIZE)}>{t("externalQueue.next")}</Button></div>
    </Card>}
  </section>;
}
