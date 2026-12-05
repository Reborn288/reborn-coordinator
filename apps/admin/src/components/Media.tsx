import { Pencil } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import type { Kind, MediaMeta, RowMeta } from "../lib/api";
import { episodeCode } from "../lib/format";
import { Button, Chip, Input, Segmented, Select, cn } from "./ui";

/** "" = all. */
export type KindTab = Kind | "";

/** Películas · Series · Todo. */
export function KindTabs({ value, onChange }: { value: KindTab; onChange: (v: KindTab) => void }) {
  const { t } = useTranslation();
  return (
    <Segmented
      label={t("media.kind")}
      value={value}
      onChange={onChange}
      options={[
        ["movie", t("media.movies")],
        ["series", t("media.series")],
        ["", t("media.all")],
      ]}
    />
  );
}

/** Episode, quality and audio as chips. */
export function MetaChips({ m, className }: { m: RowMeta; className?: string }) {
  const { t } = useTranslation();
  if (!m.kind) return <Chip tone="warn">{t("media.missing")}</Chip>;
  const ep = episodeCode(m);
  return (
    <span className={cn("inline-flex flex-wrap items-center gap-1", className)}>
      {ep && <Chip tone="accent">{ep}</Chip>}
      {m.quality && <Chip>{m.quality}</Chip>}
      {m.audio && (
        <Chip title={m.audio} className="max-w-48">
          {m.audio}
        </Chip>
      )}
    </span>
  );
}

type Draft = { kind: Kind; tmdb_id: string; season: string; episode: string; quality: string; audio: string };

const toDraft = (m: RowMeta, fallback: Kind): Draft => ({
  kind: m.kind ?? fallback,
  tmdb_id: m.tmdb_id ? String(m.tmdb_id) : "",
  season: m.season != null ? String(m.season) : "",
  episode: m.episode != null ? String(m.episode) : "",
  quality: m.quality ?? "",
  audio: m.audio ?? "",
});

/** Complete metadata, or null while something required is missing. */
function fromDraft(d: Draft): MediaMeta | null {
  const num = (v: string) => (/^\d+$/.test(v) ? Number(v) : null);
  const tmdb = num(d.tmdb_id);
  const season = num(d.season);
  const episode = num(d.episode);
  if (!tmdb || !d.quality.trim() || !d.audio.trim()) return null;
  if (d.kind === "series" && (season == null || episode == null)) return null;
  return {
    kind: d.kind,
    tmdb_id: tmdb,
    season: d.kind === "series" ? season : null,
    episode: d.kind === "series" ? episode : null,
    quality: d.quality.trim(),
    audio: d.audio.trim(),
  };
}

/** Editor where every field is required; shown after "Editar datos". */
export function MetaEditor({ m, fallbackKind, save, onDone }: { m: RowMeta; fallbackKind: Kind; save: (m: MediaMeta) => Promise<unknown>; onDone: () => void }) {
  const { t } = useTranslation();
  const [edit, setEdit] = useState<Draft>(() => toDraft(m, fallbackKind));
  const [error, setError] = useState<string | null>(null);
  const valid = fromDraft(edit);
  const field = (k: Exclude<keyof Draft, "kind">, cls: string, numeric = false) => (
    <Input
      className={cn("h-8", cls)}
      placeholder={t(`media.${k}`)}
      aria-label={t(`media.${k}`)}
      inputMode={numeric ? "numeric" : undefined}
      maxLength={numeric ? 8 : 64}
      value={edit[k]}
      onChange={(e) => setEdit({ ...edit, [k]: numeric ? e.target.value.replace(/\D/g, "") : e.target.value })}
    />
  );
  return (
    <div className="mt-2 flex flex-wrap items-center gap-1.5 rounded-lg bg-surface-2 p-2">
      <Select className="h-8" aria-label={t("media.kind")} value={edit.kind} onChange={(e) => setEdit({ ...edit, kind: e.target.value as Kind })}>
        <option value="movie">{t("media.movie")}</option>
        <option value="series">{t("media.serie")}</option>
      </Select>
      {field("tmdb_id", "w-24", true)}
      {edit.kind === "series" && field("season", "w-20", true)}
      {edit.kind === "series" && field("episode", "w-20", true)}
      {field("quality", "w-28")}
      {field("audio", "w-40")}
      <Button
        size="sm"
        disabled={!valid}
        onClick={async () => {
          if (!valid) return;
          try {
            setError(null);
            await save(valid);
            onDone();
          } catch (e) {
            setError(String((e as Error).message));
          }
        }}
      >
        {t("media.save")}
      </Button>
      <Button size="sm" variant="ghost" onClick={onDone}>
        {t("media.cancel")}
      </Button>
      {error && <span className="text-xs text-bad">{error}</span>}
    </div>
  );
}

/** Chips plus an "edit" toggle that opens [`MetaEditor`]. */
export function MetaCell({ m, fallbackKind, save }: { m: RowMeta; fallbackKind: Kind; save: (m: MediaMeta) => Promise<unknown> }) {
  const { t } = useTranslation();
  const [editing, setEditing] = useState(false);
  return (
    <div>
      <div className="flex flex-wrap items-center gap-1">
        <MetaChips m={m} />
        {!editing && (
          <button type="button" className="inline-flex items-center gap-1 rounded px-1 text-xs text-muted hover:text-fg" onClick={() => setEditing(true)}>
            <Pencil size={12} /> {t("media.edit")}
          </button>
        )}
      </div>
      {editing && <MetaEditor m={m} fallbackKind={fallbackKind} save={save} onDone={() => setEditing(false)} />}
    </div>
  );
}

/** Column format of the import text for each kind. */
export const IMPORT_FORMAT: Record<Kind, { header: string; example: string }> = {
  movie: {
    header: "tmdb,enlace,prioridad,calidad,audio",
    example: '78,https://…,0,1080p,"spa, eng AC3 5.1"',
  },
  series: {
    header: "tmdb,temporada,episodio,enlace,prioridad,calidad,audio",
    example: '1399,1,3,https://…,0,1080p,"spa, eng AC3 5.1"',
  },
};
