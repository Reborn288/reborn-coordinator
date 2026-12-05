import { ArrowDownToLine, Check, Loader2, RefreshCw } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { api, type UpdateStatus } from "../lib/api";

export default function UpdateButton({ compact = false }: { compact?: boolean }) {
  const { i18n } = useTranslation();
  const es = i18n.language !== "en";
  const [st, setSt] = useState<UpdateStatus | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    let active = true;
    const load = () => {
      api.updateStatus().then((v) => { if (active) setSt(v); }).catch(() => {});
    };
    load();
    const id = setInterval(load, 15_000);
    return () => { active = false; clearInterval(id); };
  }, []);

  const state = st?.state ?? "idle";
  const hasUpdate = state === "available" || state === "ready_to_restart";

  // Poll until coordinator comes back after restart, then reload page.
  useEffect(() => {
    if (state !== "restarting") return;
    let cancelled = false;
    const id = setInterval(async () => {
      try {
        const res = await fetch("/healthz", { cache: "no-store" });
        if (!cancelled && res.ok) window.location.reload();
      } catch {
        // Coordinator restarting.
      }
    }, 1500);
    return () => { cancelled = true; clearInterval(id); };
  }, [state]);

  async function onClick() {
    if (busy || state === "checking" || state === "downloading" || state === "restarting") return;
    if (hasUpdate) {
      if (st && !st.can_self_update && st.release_url) {
        window.open(st.release_url, "_blank", "noopener");
        return;
      }
      setBusy(true);
      try {
        setSt(await api.updateApply());
      } catch {
        // Refresh status below
      } finally {
        setBusy(false);
      }
      return;
    }
    setBusy(true);
    try {
      setSt(await api.updateCheck());
    } catch {
      api.updateStatus().then(setSt).catch(() => {});
    } finally {
      setBusy(false);
    }
  }

  const ver = st?.current_version ? `v${st.current_version}` : "";
  const latest = st?.latest_version ? `v${st.latest_version.replace(/^v/, "")}` : "";
  let label = ver || (es ? "Actualizar" : "Update");
  let title = es ? "Comprobar actualizaciones" : "Check for updates";
  let icon = <RefreshCw size={compact ? 14 : 16} />;
  let accent = false;

  if (busy || state === "checking") {
    label = es ? "Buscando…" : "Checking…";
    icon = <Loader2 size={compact ? 14 : 16} className="animate-spin" />;
  } else if (state === "downloading") {
    label = es ? "Descargando…" : "Downloading…";
    icon = <Loader2 size={compact ? 14 : 16} className="animate-spin" />;
    accent = true;
  } else if (state === "restarting") {
    label = es ? "Reiniciando…" : "Restarting…";
    icon = <Loader2 size={compact ? 14 : 16} className="animate-spin" />;
    accent = true;
  } else if (hasUpdate) {
    label = latest ? `${es ? "Actualizar" : "Update"} ${latest}` : (es ? "Actualizar" : "Update");
    title = st?.can_self_update
      ? (es ? "Descargar y aplicar actualización ahora" : "Download and apply update now")
      : (st?.cannot_update_reason ?? (es ? "Abrir página de descarga" : "Open release page"));
    icon = <ArrowDownToLine size={compact ? 14 : 16} />;
    accent = true;
  } else if (state === "up_to_date") {
    title = es ? "Actualizado (clic para volver a comprobar)" : "Up to date (click to recheck)";
    icon = <Check size={compact ? 14 : 16} className="text-emerald-500" />;
  } else if (state === "error") {
    title = st?.error ?? (es ? "Error al comprobar actualizaciones" : "Update check failed");
  }

  if (compact) {
    return (
      <button
        type="button"
        onClick={onClick}
        title={title}
        disabled={busy || state === "checking" || state === "downloading" || state === "restarting"}
        className={
          "inline-flex h-8 items-center gap-1.5 rounded-full border px-2.5 text-xs font-medium transition " +
          (accent
            ? "border-accent bg-accent text-white"
            : "border-line bg-surface-2 text-muted hover:text-fg")
        }
      >
        {icon}
        <span>{label}</span>
      </button>
    );
  }

  return (
    <button
      type="button"
      onClick={onClick}
      title={title}
      disabled={busy || state === "checking" || state === "downloading" || state === "restarting"}
      className={
        "flex items-center gap-3 rounded-lg px-3 py-2 text-sm transition " +
        (accent
          ? "bg-accent text-white font-medium hover:opacity-90"
          : "text-muted hover:bg-surface-2 hover:text-fg")
      }
    >
      {icon}
      <span className="truncate">{label}</span>
    </button>
  );
}
