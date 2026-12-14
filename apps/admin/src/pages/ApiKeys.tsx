import { BarChart3, Copy, KeyRound, Pencil, Plus, RefreshCw, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button, Card, Chip, Drawer, EmptyState, Input, Label, Notice, SectionTitle, Spinner, Status, Textarea, cn } from "../components/ui";
import { api, type ApiKey, type ApiKeyInput, type ApiKeyUsage } from "../lib/api";
import { ago } from "../lib/format";

const EMPTY: ApiKeyInput = { name: "", can_search: true, can_get: true, per_minute: null, grabs_per_day: null, disabled: false, note: null };

const num = (v: string): number | null => (v.trim() === "" ? null : Number(v));

/** Shows a secret once, with a copy button. */
function Secret({ value, onClose }: { value: string; onClose: () => void }) {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);
  return (
    <div className="rounded-lg bg-warn-soft p-3 text-sm">
      <div className="flex items-start gap-2">
        <code className="block min-w-0 flex-1 break-all font-mono">{value}</code>
        <Button
          size="sm"
          variant="outline"
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(value);
              setCopied(true);
            } catch {
              /* clipboard unavailable: the key stays visible */
            }
          }}
        >
          <Copy size={14} /> {copied ? "✓" : ""}
        </Button>
      </div>
      <p className="mt-2 text-xs">{t("apiKeys.secretOnce")}</p>
      <button className="mt-1 text-xs underline" onClick={onClose}>
        {t("apiKeys.hideSecret")}
      </button>
    </div>
  );
}

function KeyForm({ initial, onSave, onCancel, busy }: { initial: ApiKeyInput; onSave: (v: ApiKeyInput) => void; onCancel: () => void; busy: boolean }) {
  const { t } = useTranslation();
  const [v, setV] = useState<ApiKeyInput>(initial);
  const [perMinute, setPerMinute] = useState(initial.per_minute?.toString() ?? "");
  const [grabs, setGrabs] = useState(initial.grabs_per_day?.toString() ?? "");
  const pm = num(perMinute);
  const gd = num(grabs);
  const valid = v.name.trim() !== "" && (pm === null || (Number.isInteger(pm) && pm >= 1 && pm <= 600)) && (gd === null || (Number.isInteger(gd) && gd >= 1));
  return (
    <form
      className="flex flex-col gap-3"
      onSubmit={(e) => {
        e.preventDefault();
        if (valid) onSave({ ...v, per_minute: pm, grabs_per_day: gd, note: v.note?.trim() || null });
      }}
    >
      <div>
        <Label htmlFor="key-name">{t("apiKeys.name")}</Label>
        <Input id="key-name" value={v.name} maxLength={80} placeholder={t("apiKeys.namePlaceholder")} onChange={(e) => setV({ ...v, name: e.target.value })} autoFocus />
      </div>
      <fieldset className="flex flex-col gap-1.5 text-sm">
        <legend className="mb-1 text-sm font-medium">{t("apiKeys.scope")}</legend>
        <label className="flex items-center gap-2">
          <input type="checkbox" checked={v.can_search} onChange={(e) => setV({ ...v, can_search: e.target.checked })} /> {t("apiKeys.canSearch")}
        </label>
        <label className="flex items-center gap-2">
          <input type="checkbox" checked={v.can_get} onChange={(e) => setV({ ...v, can_get: e.target.checked })} /> {t("apiKeys.canGet")}
        </label>
      </fieldset>
      <div className="grid gap-3 sm:grid-cols-2">
        <div>
          <Label htmlFor="key-pm">{t("apiKeys.perMinute")}</Label>
          <Input id="key-pm" type="number" min={1} max={600} placeholder="120" value={perMinute} onChange={(e) => setPerMinute(e.target.value)} />
        </div>
        <div>
          <Label htmlFor="key-gd">{t("apiKeys.grabsPerDay")}</Label>
          <Input id="key-gd" type="number" min={1} placeholder={t("apiKeys.unlimited")} value={grabs} onChange={(e) => setGrabs(e.target.value)} />
        </div>
      </div>
      <div>
        <Label htmlFor="key-note">{t("apiKeys.note")}</Label>
        <Textarea id="key-note" rows={2} maxLength={500} value={v.note ?? ""} onChange={(e) => setV({ ...v, note: e.target.value })} />
      </div>
      <label className="flex items-center gap-2 text-sm">
        <input type="checkbox" checked={v.disabled} onChange={(e) => setV({ ...v, disabled: e.target.checked })} /> {t("apiKeys.disabledLabel")}
      </label>
      <div className="flex gap-2">
        <Button type="submit" disabled={!valid || busy}>
          {t("apiKeys.save")}
        </Button>
        <Button type="button" variant="ghost" onClick={onCancel}>
          {t("apiKeys.cancel")}
        </Button>
      </div>
    </form>
  );
}

function UsageChart({ days }: { days: ApiKeyUsage[] }) {
  const { t, i18n } = useTranslation();
  const total = (d: ApiKeyUsage) => d.searches + d.lists + d.grabs;
  const max = Math.max(1, ...days.map((d) => total(d) + d.limited));
  const fmt = new Intl.DateTimeFormat(i18n.language, { day: "numeric", month: "short", timeZone: "UTC" });
  return (
    <div>
      <div className="flex h-40 items-end gap-0.5" role="img" aria-label={t("apiKeys.chartLabel")}>
        {days.map((d) => {
          const h = (n: number) => `${(100 * n) / max}%`;
          return (
            <div
              key={d.day}
              className="flex h-full min-w-0 flex-1 flex-col justify-end"
              title={`${fmt.format(new Date(d.day * 86_400_000))}: ${t("apiKeys.usageLine", { searches: d.searches, lists: d.lists, grabs: d.grabs, limited: d.limited })}`}
            >
              <div className="bg-bad/70" style={{ height: h(d.limited) }} />
              <div className="bg-good" style={{ height: h(d.grabs) }} />
              <div className="bg-info" style={{ height: h(d.lists) }} />
              <div className="rounded-t-sm bg-accent" style={{ height: h(d.searches) }} />
            </div>
          );
        })}
      </div>
      <div className="mt-1 flex justify-between text-xs text-muted">
        <span>{days[0] ? fmt.format(new Date(days[0].day * 86_400_000)) : ""}</span>
        <span>{days.length ? fmt.format(new Date(days[days.length - 1]!.day * 86_400_000)) : ""}</span>
      </div>
      <div className="mt-3 flex flex-wrap gap-3 text-xs">
        {(
          [
            ["bg-accent", "apiKeys.searches"],
            ["bg-info", "apiKeys.lists"],
            ["bg-good", "apiKeys.grabs"],
            ["bg-bad/70", "apiKeys.limited"],
          ] as const
        ).map(([c, k]) => (
          <span key={k} className="flex items-center gap-1.5">
            <span className={cn("size-2.5 rounded-sm", c)} /> {t(k)}
          </span>
        ))}
      </div>
    </div>
  );
}

function Counts({ u }: { u: ApiKeyUsage }) {
  const { t } = useTranslation();
  return (
    <span className="tabular-nums">
      {t("apiKeys.usageShort", { searches: u.searches, lists: u.lists, grabs: u.grabs })}
      {u.limited > 0 && <span className="text-bad"> · {t("apiKeys.limitedShort", { n: u.limited })}</span>}
    </span>
  );
}

export default function ApiKeys() {
  const { t, i18n } = useTranslation();
  const [keys, setKeys] = useState<ApiKey[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<ApiKey | "new" | null>(null);
  const [busy, setBusy] = useState(false);
  const [secret, setSecret] = useState<{ id: string; value: string } | null>(null);
  const [usageOf, setUsageOf] = useState<ApiKey | null>(null);
  const [usage, setUsage] = useState<ApiKeyUsage[] | null>(null);

  const load = useCallback(async () => {
    try {
      setKeys(await api.apiKeys());
    } catch (e) {
      setError((e as Error).message);
    }
  }, []);
  useEffect(() => {
    load();
    const id = setInterval(load, 30_000);
    return () => clearInterval(id);
  }, [load]);

  const run = async (f: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
      await load();
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  };

  const openUsage = async (k: ApiKey) => {
    setUsageOf(k);
    setUsage(null);
    try {
      setUsage(await api.apiKeyUsage(k.id, 30));
    } catch (e) {
      setError((e as Error).message);
    }
  };

  const input = (k: ApiKey): ApiKeyInput => ({
    name: k.name,
    can_search: k.can_search,
    can_get: k.can_get,
    per_minute: k.per_minute,
    grabs_per_day: k.grabs_per_day,
    disabled: k.disabled,
    note: k.note,
  });

  return (
    <div className="flex flex-col gap-4">
      <Card>
        <SectionTitle
          hint={t("apiKeys.help")}
          action={
            editing === null && (
              <Button size="sm" onClick={() => setEditing("new")}>
                <Plus size={16} /> {t("apiKeys.new")}
              </Button>
            )
          }
        >
          {t("apiKeys.title")}
        </SectionTitle>
        {error && (
          <div className="mb-3">
            <Notice tone="bad" onClose={() => setError(null)}>
              {error}
            </Notice>
          </div>
        )}
        {secret && (
          <div className="mb-3">
            <p className="mb-1 text-sm font-medium">{t("apiKeys.secretFor", { name: keys?.find((k) => k.id === secret.id)?.name ?? "" })}</p>
            <Secret value={secret.value} onClose={() => setSecret(null)} />
          </div>
        )}
        {editing === "new" && (
          <div className="mb-4 rounded-lg border border-line p-4">
            <KeyForm
              initial={EMPTY}
              busy={busy}
              onCancel={() => setEditing(null)}
              onSave={(v) =>
                run(async () => {
                  const r = await api.createApiKey(v);
                  setSecret({ id: r.key.id, value: r.api_key });
                  setEditing(null);
                })
              }
            />
          </div>
        )}
        {keys === null ? (
          <Spinner />
        ) : keys.length === 0 ? (
          <EmptyState icon={KeyRound} title={t("apiKeys.empty")} hint={t("apiKeys.emptyHint")} />
        ) : (
          <ul className="flex flex-col divide-y divide-line">
            {keys.map((k) => (
              <li key={k.id} className="py-3">
                {editing !== null && editing !== "new" && editing.id === k.id ? (
                  <KeyForm
                    initial={input(k)}
                    busy={busy}
                    onCancel={() => setEditing(null)}
                    onSave={(v) =>
                      run(async () => {
                        await api.updateApiKey(k.id, v);
                        setEditing(null);
                      })
                    }
                  />
                ) : (
                  <div className="flex flex-col gap-2 lg:flex-row lg:items-center">
                    <div className={cn("min-w-0 flex-1", k.disabled && "opacity-60")}>
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-semibold">{k.name}</span>
                        <code className="text-xs text-muted">{k.key_prefix}…</code>
                        {k.disabled ? <Status tone="bad">{t("apiKeys.disabled")}</Status> : <Status tone="good">{t("apiKeys.active")}</Status>}
                        {k.can_search && <Chip tone="info">{t("apiKeys.chipSearch")}</Chip>}
                        {k.can_get && <Chip tone="good">{t("apiKeys.chipGet")}</Chip>}
                        <Chip>{t("apiKeys.limitChip", { n: k.per_minute ?? 120 })}</Chip>
                        {k.grabs_per_day != null && <Chip>{t("apiKeys.grabsChip", { n: k.grabs_per_day })}</Chip>}
                      </div>
                      {k.note && <p className="mt-0.5 text-xs text-muted">{k.note}</p>}
                      <div className="mt-1 grid gap-x-4 gap-y-0.5 text-xs text-muted sm:grid-cols-2">
                        <span>
                          {t("apiKeys.today")}: <Counts u={k.today} />
                        </span>
                        <span>
                          {t("apiKeys.last30")}: <Counts u={k.last_30_days} />
                        </span>
                        <span className="truncate sm:col-span-2" title={k.last_ua ?? undefined}>
                          {k.last_used_at
                            ? t("apiKeys.lastUse", { when: ago(k.last_used_at, i18n.language), ip: k.last_ip ?? "—", ua: k.last_ua ?? "—" })
                            : t("apiKeys.neverUsed")}
                        </span>
                      </div>
                    </div>
                    <div className="flex flex-wrap gap-1">
                      <Button size="sm" variant="ghost" onClick={() => openUsage(k)}>
                        <BarChart3 size={14} /> {t("apiKeys.usage")}
                      </Button>
                      <Button size="sm" variant="ghost" disabled={editing !== null} onClick={() => setEditing(k)}>
                        <Pencil size={14} /> {t("apiKeys.edit")}
                      </Button>
                      <Button size="sm" variant="ghost" disabled={busy} onClick={() => run(() => api.updateApiKey(k.id, { ...input(k), disabled: !k.disabled }))}>
                        {k.disabled ? t("apiKeys.enable") : t("apiKeys.disable")}
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        onClick={() =>
                          confirm(t("apiKeys.rotateConfirm", { name: k.name })) &&
                          run(async () => {
                            const r = await api.rotateApiKey(k.id);
                            setSecret({ id: k.id, value: r.api_key });
                          })
                        }
                      >
                        <RefreshCw size={14} /> {t("apiKeys.rotate")}
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={busy}
                        onClick={() => confirm(t("apiKeys.deleteConfirm", { name: k.name })) && run(() => api.deleteApiKey(k.id))}
                      >
                        <Trash2 size={14} /> {t("apiKeys.delete")}
                      </Button>
                    </div>
                  </div>
                )}
              </li>
            ))}
          </ul>
        )}
      </Card>
      <Card>
        <SectionTitle>{t("apiKeys.howTitle")}</SectionTitle>
        <ul className="list-disc space-y-1 pl-5 text-sm text-muted">
          <li>{t("apiKeys.howNewznab")}</li>
          <li>{t("apiKeys.howLists")}</li>
          <li>{t("apiKeys.howLimits")}</li>
        </ul>
      </Card>
      <Drawer open={usageOf !== null} onClose={() => setUsageOf(null)} title={t("apiKeys.usageTitle", { name: usageOf?.name ?? "" })}>
        {usage === null ? <Spinner /> : <UsageChart days={usage} />}
      </Drawer>
    </div>
  );
}
