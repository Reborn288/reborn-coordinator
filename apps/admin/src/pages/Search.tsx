import { Chip, Button, Card, SectionTitle, Input, formatBytes } from "../components/ui";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, type SearchResult } from "../lib/api";
import { stateTone } from "../lib/format";

export default function SearchPage() {
  const { t } = useTranslation();
  const [q, setQ] = useState("");
  const [res, setRes] = useState<SearchResult | null>(null);
  const [msg, setMsg] = useState<string | null>(null);
  return (
    <div className="space-y-4">
      <Card>
        <form
          className="flex gap-2"
          onSubmit={async (e) => {
            e.preventDefault();
            setMsg(null);
            setRes(await api.search(q));
          }}
        >
          <Input value={q} onChange={(e) => setQ(e.target.value)} placeholder={t("search.placeholder")} maxLength={200} />
          <Button disabled={!q.trim()}>{t("search.go")}</Button>
        </form>
        <p className="mt-2 text-xs text-muted">{t("search.warning")}</p>
      </Card>
      {msg && <p className="text-sm text-good">{msg}</p>}
      {res && (
        <>
          <Card>
            <SectionTitle>{t("search.internal")}</SectionTitle>
            {res.internal.map((r) => (
              <div key={r.id} className="flex items-center gap-2 border-t border-line py-2 text-sm">
                <span className="truncate">{r.original_name}</span>
                <span className="text-muted">{formatBytes(r.size)}</span>
                <Chip tone={stateTone(r.confidence)} className="ml-auto">
                  {t(`states.${r.confidence}`)}
                </Chip>
              </div>
            ))}
          </Card>
          <Card>
            <SectionTitle>{t("search.external")}</SectionTitle>
            {res.indexers_configured === 0 && <p className="text-sm text-muted">{t("search.noIndexers")}</p>}
            {res.errors.map((e) => (
              <p key={e} className="text-sm text-bad">
                {e}
              </p>
            ))}
            {res.external.map((c) => (
              <div key={c.indexer + c.guid} className="flex flex-wrap items-center gap-2 border-t border-line py-2 text-sm">
                <span className="truncate">{c.title}</span>
                <span className="text-muted">
                  {formatBytes(c.size ?? undefined)} · {c.indexer}
                </span>
                <Chip tone="neutral">{t("states.unverified")}</Chip>
                <Button
                  size="sm"
                  variant="outline"
                  className="ml-auto"
                  onClick={async () => {
                    await api.importCandidate(c.indexer, c.guid);
                    setMsg(t("search.imported"));
                  }}
                >
                  {t("search.import")}
                </Button>
              </div>
            ))}
          </Card>
        </>
      )}
    </div>
  );
}
