import { CloudUpload, Monitor, Users } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import EnrollCard from "../components/EnrollCard";
import { Button, Card, Chip, EmptyState, Notice, Poster, Progress, Status, cn, formatBytes, formatSpeed } from "../components/ui";
import { api, type Worker } from "../lib/api";
import { ago, episodeCode, stateTone } from "../lib/format";

function parseVer(v: string): [number, number, number] | null {
  const core = v.trim().replace(/^v/, "").split(/[-+]/)[0] ?? "";
  const parts = core.split(".");
  if (parts.length !== 3) return null;
  const nums = parts.map((p) => (/^\d+$/.test(p) ? Number(p) : NaN));
  return nums.every((n) => Number.isFinite(n)) ? [nums[0]!, nums[1]!, nums[2]!] : null;
}

function isBelowMin(current: string, min: string | null | undefined): boolean {
  if (!min) return false;
  const m = parseVer(min);
  if (!m) return false;
  const c = parseVer(current);
  if (!c) return true;
  if (c[0] !== m[0]) return c[0] < m[0];
  if (c[1] !== m[1]) return c[1] < m[1];
  return c[2] < m[2];
}

const AVATAR_TONES = ["bg-accent-soft text-accent", "bg-good-soft text-good", "bg-warn-soft text-warn", "bg-info-soft text-info", "bg-bad-soft text-bad"];

function avatarTone(s: string): string {
  let h = 0;
  for (const c of s) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return AVATAR_TONES[h % AVATAR_TONES.length]!;
}

function Person({ w, minVersion, reload }: { w: Worker; minVersion: string | null; reload: () => void }) {
  const { t, i18n } = useTranslation();
  const who = w.nick ?? w.name;
  const cur = w.current;
  const pct = cur && cur.bytes_total > 0 ? (100 * cur.bytes_confirmed) / cur.bytes_total : 0;
  const curTitle = cur ? (cur.tmdb?.title ?? cur.title ?? (cur.tmdb_id ? `TMDB ${cur.tmdb_id}` : "…")) : "";
  const online = !w.revoked && w.status !== "disconnected";
  const outdated = !w.revoked && isBelowMin(w.app_version, minVersion);
  return (
    <Card className={cn("flex flex-col gap-4 p-4 sm:flex-row sm:items-center", !online && "opacity-70")}>
      <div className="flex min-w-0 items-center gap-3 sm:w-52">
        <div className={cn("relative flex size-11 shrink-0 items-center justify-center rounded-full text-lg font-semibold", avatarTone(who))}>
          {who.slice(0, 1).toUpperCase()}
          <span className={cn("absolute right-0 bottom-0 size-3 rounded-full border-2 border-surface", online ? "bg-good" : "bg-muted")} />
        </div>
        <div className="min-w-0">
          <div className="truncate font-semibold">{who}</div>
          <div className="flex items-center gap-1 truncate text-xs text-muted">
            <Monitor size={12} /> {w.nick ? `${w.name} · ` : ""}
            {w.platform} · v{w.app_version}
          </div>
          <div className="mt-1 flex flex-wrap items-center gap-1.5">
            {w.revoked ? (
              <Status tone="bad">{t("workers.revoked")}</Status>
            ) : (
              <Status tone={stateTone(w.status)} pulse={w.status === "transferring"} title={w.status_detail ?? undefined}>
                {t(`states.${w.status}`, w.status)}
              </Status>
            )}
            {outdated && minVersion && <Chip tone="warn">{t("workers.outdated", { min: minVersion.replace(/^v/, "") })}</Chip>}
          </div>
        </div>
      </div>

      <div className="min-w-0 flex-1">
        {cur ? (
          <div className="flex items-center gap-3">
            <Poster src={cur.tmdb?.poster} title={curTitle} kind={cur.kind} className="w-10" />
            <div className="min-w-0 flex-1">
              <div className="flex items-center gap-1 text-xs text-muted">
                <CloudUpload size={12} /> {t("workers.uploadingNow")}
                {episodeCode(cur) && <Chip tone="accent">{episodeCode(cur)}</Chip>}
              </div>
              <div className="truncate text-sm font-medium" title={curTitle}>
                {curTitle}
              </div>
              <div className="mt-1.5 flex items-center gap-2">
                <Progress value={pct} />
                <span className="w-10 whitespace-nowrap text-right text-xs tabular-nums text-muted">{Math.round(pct)} %</span>
              </div>
            </div>
          </div>
        ) : (
          <p className="text-sm text-muted">{online ? t("workers.idle") : t("workers.seen", { when: ago(w.last_seen, i18n.language) })}</p>
        )}
      </div>

      <div className="flex items-center gap-3 sm:w-64 sm:justify-end">
        <div className="text-right">
          <div className="text-lg font-semibold tabular-nums">{formatSpeed(w.upload_bps_avg ?? cur?.upload_bps)}</div>
          {w.upload_bps_avg !== undefined && (
            <div className="whitespace-nowrap text-xs tabular-nums text-muted">{t("workers.speedAvg", { now: formatSpeed(cur?.upload_bps ?? 0) })}</div>
          )}
          {!!w.peak_upload_bps && (
            <div className="whitespace-nowrap text-xs tabular-nums text-muted">
              {t("workers.speedPeak", {
                speed: formatSpeed(w.peak_upload_bps),
                when: ago(w.peak_upload_bps_at, i18n.language),
              })}
            </div>
          )}
          <div className="text-xs text-muted">{t("workers.totals", { done: w.jobs_completed, failed: w.jobs_failed, up: formatBytes(w.bytes_uploaded) })}</div>
        </div>
        {!w.revoked && (
          <Button
            size="sm"
            variant="danger"
            onClick={async () => {
              if (confirm(t("workers.confirmRevoke"))) {
                await api.revoke(w.id);
                reload();
              }
            }}
          >
            {t("workers.revoke")}
          </Button>
        )}
      </div>
    </Card>
  );
}

export default function Workers() {
  const { t } = useTranslation();
  const [workers, setWorkers] = useState<Worker[] | null>(null);
  const [minVersion, setMinVersion] = useState<string | null>(null);
  const [inviting, setInviting] = useState(false);
  const load = () =>
    api.workers().then((r) => {
      setWorkers(r.workers);
      setMinVersion(r.min_worker_version ?? null);
    });
  useEffect(() => {
    load();
    const i = setInterval(load, 10000);
    return () => clearInterval(i);
  }, []);
  // Online first, then by the name shown. Nothing that changes on every heartbeat (last
  // seen, current job) takes part, so rows keep their place across refreshes.
  const sorted = [...(workers ?? [])].sort((a, b) => {
    const on = (w: Worker) => (!w.revoked && w.status !== "disconnected" ? 1 : 0);
    const who = (w: Worker) => w.nick ?? w.name;
    return on(b) - on(a) || who(a).localeCompare(who(b), undefined, { sensitivity: "base", numeric: true }) || a.id.localeCompare(b.id);
  });
  const outdatedOnline = minVersion
    ? (workers ?? []).filter((w) => !w.revoked && w.status !== "disconnected" && isBelowMin(w.app_version, minVersion)).length
    : 0;
  return (
    <div className="space-y-4">
      <div className="flex">
        <Button className="ml-auto" variant={inviting ? "secondary" : "primary"} onClick={() => setInviting(!inviting)}>
          {t("workers.invite")}
        </Button>
      </div>
      {inviting && <EnrollCard title={t("workers.invite")} />}
      {outdatedOnline > 0 && minVersion && (
        <Notice tone="info">
          {t("workers.outdatedNotice", { count: outdatedOnline, min: minVersion.replace(/^v/, "") })}
        </Notice>
      )}
      {workers && workers.length === 0 ? (
        <Card>
          <EmptyState icon={Users} title={t("workers.empty")} />
        </Card>
      ) : (
        <div className="space-y-2">
          {sorted.map((w) => (
            <Person key={w.id} w={w} minVersion={minVersion} reload={load} />
          ))}
        </div>
      )}
    </div>
  );
}
