import type { Tone } from "../components/ui";
import type { CatalogRow, Job, TmdbView } from "./api";

export function ago(ts: number | null | undefined, lang: string): string {
  if (!ts) return "—";
  const s = Math.max(0, Math.floor(Date.now() / 1000 - ts));
  const rtf = new Intl.RelativeTimeFormat(lang, { numeric: "auto" });
  if (s < 60) return rtf.format(-s, "second");
  if (s < 3600) return rtf.format(-Math.floor(s / 60), "minute");
  if (s < 86400) return rtf.format(-Math.floor(s / 3600), "hour");
  return rtf.format(-Math.floor(s / 86400), "day");
}

export function stateTone(s: string): Tone {
  if (["completed", "reused", "available", "confirmed"].includes(s)) return "good";
  if (["failed", "cancelled", "provider_restricted", "disconnected"].includes(s)) return "bad";
  if (["running", "assigned", "transferring"].includes(s)) return "info";
  if (["retrying", "resting", "quota_reached", "outside_schedule", "probable", "paused"].includes(s)) return "warn";
  return "neutral";
}

/** Tone and whether the dot pulses, for a job state in plain words (`status.<state>`). */
export function jobStatus(state: string): { tone: Tone; pulse: boolean } {
  return { tone: stateTone(state), pulse: state === "running" || state === "assigned" };
}

export const pad2 = (n: number) => String(n).padStart(2, "0");

/** "T01E03" for an episode, "" otherwise. */
export function episodeCode(m: { kind: string | null; season: number | null; episode: number | null }): string {
  return m.kind === "series" && m.season != null && m.episode != null ? `T${pad2(m.season)}E${pad2(m.episode)}` : "";
}

/** Host of a link, for rows without any better name. */
export function linkHost(link: string): string {
  try {
    return new URL(link).host;
  } catch {
    return link;
  }
}

/** Best human title for a job: TMDB title, the file the worker reported, the link's host. */
export function jobTitle(j: Job): { title: string; fromTmdb: boolean } {
  if (j.tmdb?.title) return { title: j.tmdb.title, fromTmdb: true };
  if (j.display_title) return { title: j.display_title, fromTmdb: false };
  if (j.tmdb_id) return { title: `TMDB ${j.tmdb_id}`, fromTmdb: false };
  return { title: linkHost(j.link), fromTmdb: false };
}

export function catalogTitle(r: CatalogRow): string {
  return r.tmdb?.title ?? r.original_name;
}

export function tmdbUrl(kind: string | null, id: number | null): string | null {
  if (!kind || !id) return null;
  return `https://www.themoviedb.org/${kind === "series" ? "tv" : "movie"}/${id}`;
}

export const yearOf = (t: TmdbView | null | undefined) => (t?.year ? String(t.year) : "");
