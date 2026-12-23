import { Bot, Film, KeyRound, Monitor, Pencil, Plus, ShieldCheck, Trash } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import EnrollCard from "../components/EnrollCard";
import StatsReport from "../components/StatsReport";
import { Button, Card, Chip, Input, Label, Notice, SectionTitle, Select, Status } from "../components/ui";
import { api, type ReplicaAccount, type Settings, type StatsOptions } from "../lib/api";

function Group({ icon: Icon, title, children }: { icon: typeof Bot; title: string; children: React.ReactNode }) {
  return (
    <section className="grid gap-4 lg:grid-cols-[14rem_minmax(0,1fr)]">
      <h2 className="flex items-center gap-2 self-start pt-1 text-sm font-semibold text-muted lg:sticky lg:top-4">
        <Icon size={16} /> {title}
      </h2>
      <div className="space-y-4">{children}</div>
    </section>
  );
}

interface ReplicaForm {
  original_label?: string;
  label: string;
  host: string;
  port: string;
  tls: boolean;
  username: string;
  password: string;
  password_set: boolean;
  connections: string;
}

const EMPTY_REPLICA_FORM: ReplicaForm = {
  label: "",
  host: "",
  port: "563",
  tls: true,
  username: "",
  password: "",
  password_set: false,
  connections: "4",
};

export default function SettingsPage() {
  const { t } = useTranslation();
  const [s, setS] = useState<Settings | null>(null);
  const [accounts, setAccounts] = useState<ReplicaAccount[]>([]);
  const [maxAccounts, setMaxAccounts] = useState(5);
  const [form, setForm] = useState<ReplicaForm | null>(null);
  const [testingLabel, setTestingLabel] = useState<string | null>(null);
  const [token, setToken] = useState("");
  const [chat, setChat] = useState("");
  const [statsChat, setStatsChat] = useState("");
  const [statsTopic, setStatsTopic] = useState("");
  const [statsOptions, setStatsOptions] = useState<StatsOptions | null>(null);
  const [tmdbKey, setTmdbKey] = useState("");
  const [version, setVersion] = useState("");
  const [minVersion, setMinVersion] = useState("");
  const [mix, setMix] = useState("");
  const [downKind, setDownKind] = useState<"movie" | "series">("movie");
  const [msg, setMsg] = useState<{ ok: boolean; text: string } | null>(null);
  const load = () =>
    Promise.all([api.settings(), api.replicaAccounts()]).then(([v, rep]) => {
      setS(v);
      setChat(v.telegram_chat_id ?? "");
      setStatsChat(v.telegram_stats_chat_id ?? "");
      setStatsTopic(v.telegram_stats_topic_id ?? "");
      setStatsOptions(v.telegram_stats_options);
      setVersion(v.latest_worker_version ?? "");
      setMinVersion(v.min_worker_version ?? "");
      setMix(v.dispatch_mix);
      setAccounts(rep.accounts);
      setMaxAccounts(rep.max_accounts);
    });
  useEffect(() => {
    load();
  }, []);
  if (!s) return null;
  const run = async (f: () => Promise<unknown>, ok: string) => {
    setMsg(null);
    try {
      await f();
      setToken("");
      setTmdbKey("");
      await load();
      setMsg({ ok: true, text: ok });
    } catch (e) {
      setMsg({ ok: false, text: e instanceof Error ? e.message : String(e) });
    }
  };
  // «Enviar ahora» sends what is saved, not what is on screen.
  const statsUnsaved =
    statsChat !== (s.telegram_stats_chat_id ?? "") ||
    statsTopic !== (s.telegram_stats_topic_id ?? "") ||
    JSON.stringify(statsOptions) !== JSON.stringify(s.telegram_stats_options);
  const notice = msg && (
    <Notice tone={msg.ok ? "good" : "bad"} onClose={() => setMsg(null)}>
      {msg.text}
    </Notice>
  );
  return (
    <div className="space-y-10">
      {notice && <div className="sticky top-2 z-20">{notice}</div>}

      <Group icon={ShieldCheck} title={t("settings.groupReplica")}>
        <Card>
          <SectionTitle
            hint={t("settings.replicaHelp", { max: maxAccounts })}
            action={
              accounts.length < maxAccounts && !form ? (
                <Button size="sm" onClick={() => setForm({ ...EMPTY_REPLICA_FORM })}>
                  <Plus size={14} /> {t("settings.replicaAdd")}
                </Button>
              ) : (
                <Status tone={accounts.length > 0 ? "good" : "neutral"}>
                  {accounts.length}/{maxAccounts}
                </Status>
              )
            }
          >
            {t("settings.replicaTitle")}
          </SectionTitle>

          {accounts.length === 0 && !form ? (
            <p className="text-sm text-muted">{t("settings.replicaEmpty")}</p>
          ) : (
            accounts.length > 0 && (
              <ul className="divide-y divide-line rounded-lg border border-line">
                {accounts.map((a) => (
                  <li key={a.label} className="flex flex-wrap items-center gap-2 p-3 text-sm">
                    <div className="min-w-0 flex-1">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="font-medium">{a.label}</span>
                        <Chip tone={a.tls ? "good" : "warn"}>{a.tls ? "TLS" : "Plain"}</Chip>
                        <Chip>{t("settings.replicaConnsShort", { n: a.connections })}</Chip>
                      </div>
                      <div className="mt-0.5 truncate font-mono text-xs text-muted">
                        {a.host}:{a.port}
                        {a.username ? ` · ${a.username}` : ""}
                      </div>
                    </div>
                    <div className="flex flex-wrap gap-1">
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={testingLabel !== null}
                        onClick={async () => {
                          setMsg(null);
                          setTestingLabel(a.label);
                          try {
                            const r = await api.testReplicaAccount({
                              label: a.label,
                              host: a.host,
                              port: a.port,
                              tls: a.tls,
                              username: a.username ?? undefined,
                            });
                            setMsg({ ok: true, text: t("settings.replicaTestOk", { ms: r.latency_ms }) });
                          } catch (e) {
                            setMsg({ ok: false, text: e instanceof Error ? e.message : String(e) });
                          } finally {
                            setTestingLabel(null);
                          }
                        }}
                      >
                        {testingLabel === a.label ? t("settings.replicaTesting") : t("settings.replicaTest")}
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        onClick={() =>
                          setForm({
                            original_label: a.label,
                            label: a.label,
                            host: a.host,
                            port: String(a.port),
                            tls: a.tls,
                            username: a.username ?? "",
                            password: "",
                            password_set: a.password_set,
                            connections: String(a.connections),
                          })
                        }
                      >
                        <Pencil size={14} /> {t("settings.replicaEdit")}
                      </Button>
                      <Button
                        size="sm"
                        variant="danger"
                        onClick={() =>
                          confirm(t("settings.replicaDeleteConfirm", { label: a.label })) &&
                          run(() => api.deleteReplicaAccount(a.label), t("settings.replicaDeleted"))
                        }
                      >
                        <Trash size={14} /> {t("settings.replicaDelete")}
                      </Button>
                    </div>
                  </li>
                ))}
              </ul>
            )
          )}

          {form && (
            <div className="mt-4 space-y-3 rounded-lg border border-line bg-surface-2 p-4">
              <div className="grid gap-3 sm:grid-cols-2">
                <div>
                  <Label htmlFor="rep-label">{t("settings.replicaLabel")}</Label>
                  <Input
                    id="rep-label"
                    value={form.label}
                    placeholder={t("settings.replicaLabelPlaceholder")}
                    onChange={(e) => setForm({ ...form, label: e.target.value })}
                  />
                </div>
                <div>
                  <Label htmlFor="rep-host">{t("settings.replicaHost")}</Label>
                  <Input
                    id="rep-host"
                    value={form.host}
                    placeholder={t("settings.replicaHostPlaceholder")}
                    onChange={(e) => setForm({ ...form, host: e.target.value })}
                  />
                </div>
                <div>
                  <Label htmlFor="rep-port">{t("settings.replicaPort")}</Label>
                  <Input
                    id="rep-port"
                    type="number"
                    min={1}
                    max={65535}
                    value={form.port}
                    onChange={(e) => setForm({ ...form, port: e.target.value })}
                  />
                </div>
                <div>
                  <Label htmlFor="rep-conns">{t("settings.replicaConnections")}</Label>
                  <Input
                    id="rep-conns"
                    type="number"
                    min={1}
                    max={20}
                    value={form.connections}
                    onChange={(e) => setForm({ ...form, connections: e.target.value })}
                  />
                </div>
                <div>
                  <Label htmlFor="rep-user">{t("settings.replicaUser")}</Label>
                  <Input
                    id="rep-user"
                    autoComplete="off"
                    value={form.username}
                    onChange={(e) => setForm({ ...form, username: e.target.value })}
                  />
                </div>
                <div>
                  <Label htmlFor="rep-pass">{t("settings.replicaPass")}</Label>
                  <Input
                    id="rep-pass"
                    type="password"
                    autoComplete="new-password"
                    value={form.password}
                    placeholder={form.password_set ? t("settings.replicaPassKeep") : ""}
                    onChange={(e) => setForm({ ...form, password: e.target.value })}
                  />
                </div>
              </div>
              <label className="flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  className="size-4 accent-[var(--accent)]"
                  checked={form.tls}
                  onChange={(e) => {
                    const tls = e.target.checked;
                    const port =
                      tls && form.port === "119" ? "563" : !tls && form.port === "563" ? "119" : form.port;
                    setForm({ ...form, tls, port });
                  }}
                />
                {t("settings.replicaTls")}
              </label>
              <div className="flex flex-wrap gap-2">
                <Button
                  disabled={!form.label.trim() || !form.host.trim()}
                  onClick={async () => {
                    setMsg(null);
                    try {
                      await api.saveReplicaAccount({
                        original_label: form.original_label,
                        label: form.label.trim(),
                        host: form.host.trim(),
                        port: Number(form.port) || (form.tls ? 563 : 119),
                        tls: form.tls,
                        username: form.username.trim() || undefined,
                        password: form.password || undefined,
                        connections: Number(form.connections) || 4,
                      });
                      setForm(null);
                      await load();
                      setMsg({ ok: true, text: t("settings.replicaSaved") });
                    } catch (e) {
                      setMsg({ ok: false, text: e instanceof Error ? e.message : String(e) });
                    }
                  }}
                >
                  {t("settings.save")}
                </Button>
                <Button
                  variant="outline"
                  disabled={!form.host.trim() || testingLabel !== null}
                  onClick={async () => {
                    setMsg(null);
                    setTestingLabel("__form__");
                    try {
                      const r = await api.testReplicaAccount({
                        label: form.original_label ?? (form.label.trim() || undefined),
                        host: form.host.trim(),
                        port: Number(form.port) || (form.tls ? 563 : 119),
                        tls: form.tls,
                        username: form.username.trim() || undefined,
                        password: form.password || undefined,
                      });
                      setMsg({ ok: true, text: t("settings.replicaTestOk", { ms: r.latency_ms }) });
                    } catch (e) {
                      setMsg({ ok: false, text: e instanceof Error ? e.message : String(e) });
                    } finally {
                      setTestingLabel(null);
                    }
                  }}
                >
                  {testingLabel === "__form__" ? t("settings.replicaTesting") : t("settings.replicaTest")}
                </Button>
                <Button variant="ghost" onClick={() => setForm(null)}>
                  {t("settings.replicaCancel")}
                </Button>
              </div>
            </div>
          )}
        </Card>
      </Group>

      <Group icon={Film} title={t("settings.groupData")}>
        <Card>
          <SectionTitle
            hint={t("settings.tmdbHelp")}
            action={
              s.tmdb_key_set ? (
                s.tmdb_error ? (
                  <Status tone={s.tmdb_error === "invalid_key" ? "bad" : "warn"}>{t(`settings.tmdbErr_${s.tmdb_error}`)}</Status>
                ) : (
                  <Status tone="good">{t("settings.tmdbStatus", { cached: s.tmdb_cached, pending: s.tmdb_pending })}</Status>
                )
              ) : (
                <Status tone="neutral">{t("settings.tmdbOff")}</Status>
              )
            }
          >
            {t("settings.tmdb")}
          </SectionTitle>
          <Label htmlFor="tmdb-key">{t("settings.tmdbKey")}</Label>
          <Input id="tmdb-key" type="password" autoComplete="off" value={tmdbKey} placeholder={s.tmdb_key_set ? t("settings.tmdbKeySet") : ""} onChange={(e) => setTmdbKey(e.target.value)} />
          <div className="mt-3 flex flex-wrap gap-2">
            <Button disabled={!tmdbKey.trim()} onClick={() => run(() => api.saveSettings({ tmdb_api_key: tmdbKey }), t("settings.saved"))}>
              {t("settings.save")}
            </Button>
            <Button variant="outline" disabled={!s.tmdb_key_set} onClick={() => run(api.tmdbTest, t("settings.tmdbTested"))}>
              {t("settings.tmdbTest")}
            </Button>
            {s.tmdb_key_set && (
              <Button variant="danger" onClick={() => run(() => api.saveSettings({ tmdb_api_key: "" }), t("settings.saved"))}>
                {t("settings.tmdbRemove")}
              </Button>
            )}
          </div>
        </Card>
        <Card className="space-y-5">
          <div>
            <SectionTitle hint={t("settings.mixHelp")}>{t("settings.mix")}</SectionTitle>
            <Label htmlFor="dispatch-mix">{t("settings.mixLabel")}</Label>
            <div className="flex flex-wrap gap-2">
              <Input id="dispatch-mix" className="max-w-xs" value={mix} placeholder="1:5" onChange={(e) => setMix(e.target.value)} />
              <Button disabled={!mix.trim()} onClick={() => run(() => api.saveSettings({ dispatch_mix: mix }), t("settings.saved"))}>
                {t("settings.save")}
              </Button>
            </div>
          </div>
          <div className="border-t border-line pt-4">
            <SectionTitle hint={t("settings.unavailableHelp")}>{t("settings.unavailable")}</SectionTitle>
            <div className="flex flex-wrap items-center gap-2">
              <Select
                aria-label={t("settings.unavailable")}
                className="max-w-xs"
                value={downKind}
                onChange={(e) => setDownKind(e.target.value as "movie" | "series")}
              >
                <option value="movie">{t("settings.kindMovie")}</option>
                <option value="series">{t("settings.kindSeries")}</option>
              </Select>
              <Button
                variant="outline"
                onClick={async () => {
                  setMsg(null);
                  try {
                    const r = await api.resetUnavailable(downKind, false);
                    setMsg({ ok: true, text: t("settings.unavailableFound", { jobs: r.jobs }) });
                  } catch (e) {
                    setMsg({ ok: false, text: e instanceof Error ? e.message : String(e) });
                  }
                }}
              >
                {t("settings.unavailableCount")}
              </Button>
              <Button
                onClick={async () => {
                  setMsg(null);
                  try {
                    const c = await api.resetUnavailable(downKind, false);
                    if (c.jobs === 0) {
                      setMsg({ ok: true, text: t("settings.unavailableFound", { jobs: 0 }) });
                      return;
                    }
                    if (!confirm(t("settings.unavailableConfirm", { jobs: c.jobs }))) return;
                    const r = await api.resetUnavailable(downKind, true);
                    setMsg({ ok: true, text: t("settings.unavailableDone", { jobs: r.jobs }) });
                  } catch (e) {
                    setMsg({ ok: false, text: e instanceof Error ? e.message : String(e) });
                  }
                }}
              >
                {t("settings.unavailableApply")}
              </Button>
            </div>
          </div>
        </Card>
      </Group>

      <Group icon={Bot} title={t("settings.groupNotify")}>
        <Card>
          <SectionTitle
            hint={t("settings.telegramHelp")}
            action={s.telegram_token_set && s.telegram_chat_id ? <Status tone="good">OK</Status> : undefined}
          >
            {t("settings.telegram")}
          </SectionTitle>
          <div className="grid gap-3 sm:grid-cols-2">
            <div>
              <Label htmlFor="tg-token">{t("settings.token")}</Label>
              <Input id="tg-token" type="password" autoComplete="off" value={token} placeholder={s.telegram_token_set ? t("settings.tokenSet") : ""} onChange={(e) => setToken(e.target.value)} />
            </div>
            <div>
              <Label htmlFor="tg-chat">{t("settings.chat")}</Label>
              <Input id="tg-chat" value={chat} onChange={(e) => setChat(e.target.value)} />
            </div>
          </div>
          <div className="mt-3 flex flex-wrap gap-2">
            <Button onClick={() => run(() => api.saveSettings({ ...(token.trim() ? { telegram_bot_token: token } : {}), telegram_chat_id: chat }), t("settings.saved"))}>
              {t("settings.save")}
            </Button>
            <Button variant="outline" disabled={!s.telegram_token_set || !s.telegram_chat_id} onClick={() => run(api.telegramTest, t("settings.tested"))}>
              {t("settings.test")}
            </Button>
            {(s.telegram_token_set || s.telegram_chat_id) && (
              <Button variant="danger" onClick={() => run(() => api.saveSettings({ telegram_bot_token: "", telegram_chat_id: "" }), t("settings.saved"))}>
                {t("settings.remove")}
              </Button>
            )}
          </div>
        </Card>
        <Card>
          <SectionTitle
            hint={t("settings.statsHelp")}
            action={s.telegram_token_set && s.telegram_stats_chat_id ? <Status tone="good">OK</Status> : undefined}
          >
            {t("settings.stats")}
          </SectionTitle>
          <div className="grid gap-3 sm:grid-cols-2">
            <div>
              <Label htmlFor="tg-stats-chat">{t("settings.statsChat")}</Label>
              <Input id="tg-stats-chat" value={statsChat} onChange={(e) => setStatsChat(e.target.value)} />
            </div>
            <div>
              <Label htmlFor="tg-stats-topic">{t("settings.statsTopic")}</Label>
              <Input id="tg-stats-topic" inputMode="numeric" value={statsTopic} onChange={(e) => setStatsTopic(e.target.value)} />
            </div>
          </div>
          {!s.telegram_token_set && <p className="mt-2 text-sm text-muted">{t("settings.statsNeedsToken")}</p>}
          {statsOptions && <StatsReport value={statsOptions} onChange={setStatsOptions} />}
          <div className="mt-3 flex flex-wrap gap-2">
            <Button onClick={() => run(() => api.saveSettings({ telegram_stats_chat_id: statsChat, telegram_stats_topic_id: statsTopic, ...(statsOptions ? { telegram_stats_options: statsOptions } : {}) }), t("settings.saved"))}>
              {t("settings.save")}
            </Button>
            <Button variant="outline" disabled={!s.telegram_token_set || !s.telegram_stats_chat_id || statsUnsaved} title={statsUnsaved ? t("settings.statsSaveFirst") : undefined} onClick={() => run(api.telegramStatsTest, t("settings.statsSent"))}>
              {t("settings.statsSend")}
            </Button>
            {(s.telegram_stats_chat_id || s.telegram_stats_topic_id) && (
              <Button variant="danger" onClick={() => run(() => api.saveSettings({ telegram_stats_chat_id: "", telegram_stats_topic_id: "" }), t("settings.saved"))}>
                {t("settings.statsRemove")}
              </Button>
            )}
          </div>
        </Card>
      </Group>

      <Group icon={KeyRound} title={t("settings.groupAccess")}>
        <EnrollCard title={t("settings.enroll")} hint={t("settings.enrollHelp")} />
        <Card>
          <SectionTitle hint={t("settings.communityHelp")}>{t("settings.community")}</SectionTitle>
          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              className="size-4 accent-[var(--accent)]"
              checked={s.community_visible}
              onChange={async (e) => {
                // saved at once, without reloading (keeps unsaved text in the other fields)
                const v = e.target.checked;
                setMsg(null);
                try {
                  await api.saveSettings({ community_visible: v });
                  setS({ ...s, community_visible: v });
                  setMsg({ ok: true, text: t("settings.saved") });
                } catch (err) {
                  setMsg({ ok: false, text: err instanceof Error ? err.message : String(err) });
                }
              }}
            />
            {t("settings.communityOn")}
          </label>
        </Card>
      </Group>

      <Group icon={Monitor} title={t("settings.groupApp")}>
        <Card className="space-y-5">
          <div>
            <SectionTitle hint={t("settings.versionHelp")}>{t("settings.version")}</SectionTitle>
            <div className="flex flex-wrap gap-2">
              <Input className="max-w-xs" value={version} placeholder="0.1.17" onChange={(e) => setVersion(e.target.value)} />
              <Button onClick={() => run(() => api.saveSettings({ latest_worker_version: version }), t("settings.saved"))}>{t("settings.save")}</Button>
            </div>
          </div>
          <div className="border-t border-line pt-4">
            <SectionTitle hint={t("settings.minVersionHelp")}>{t("settings.minVersion")}</SectionTitle>
            <div className="flex flex-wrap gap-2">
              <Input className="max-w-xs" value={minVersion} placeholder="0.1.15" onChange={(e) => setMinVersion(e.target.value)} />
              <Button onClick={() => run(() => api.saveSettings({ min_worker_version: minVersion }), t("settings.saved"))}>{t("settings.save")}</Button>
            </div>
          </div>
        </Card>
      </Group>
    </div>
  );
}
