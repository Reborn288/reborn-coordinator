import { Pause, Play } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api } from "../lib/api";
import { Button, type ButtonProps } from "./ui";

/** One button that pauses or resumes handing out jobs, showing the current state. */
export function QueueToggle({ paused, onChange, size }: { paused: boolean; onChange: (paused: boolean) => void; size?: ButtonProps["size"] }) {
  const { t } = useTranslation();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const toggle = async () => {
    setBusy(true);
    setError(null);
    try {
      await (paused ? api.resumeQueue() : api.pauseQueue());
      onChange(!paused);
    } catch (e) {
      setError(String((e as Error).message));
    } finally {
      setBusy(false);
    }
  };
  return (
    <>
      <Button variant={paused ? "primary" : "outline"} size={size} disabled={busy} onClick={toggle} aria-pressed={paused}>
        {paused ? <Play size={16} /> : <Pause size={16} />} {paused ? t("queue.resume") : t("queue.pause")}
      </Button>
      {error && (
        <span role="alert" className="text-sm text-bad">
          {error}
        </span>
      )}
    </>
  );
}
