import { Copy, KeyRound } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api } from "../lib/api";
import { Button, Card, Input, Label, SectionTitle } from "./ui";

/** Creates a single-use enrollment token for a new collaborator. */
export default function EnrollCard({ title, hint }: { title: string; hint?: string }) {
  const { t } = useTranslation();
  const [label, setLabel] = useState("");
  const [hours, setHours] = useState(24);
  const [token, setToken] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  return (
    <Card>
      <SectionTitle hint={hint}>{title}</SectionTitle>
      <div className="flex flex-wrap items-end gap-3">
        <div className="min-w-48 flex-1">
          <Label>{t("workers.label")}</Label>
          <Input value={label} maxLength={100} onChange={(e) => setLabel(e.target.value)} />
        </div>
        <div>
          <Label>{t("workers.hours")}</Label>
          <Input type="number" className="w-24" min={1} max={720} value={hours} onChange={(e) => setHours(Number(e.target.value))} />
        </div>
        <Button
          disabled={!label.trim()}
          onClick={async () => {
            setCopied(false);
            setToken((await api.enroll(label, hours)).enrollment_token);
          }}
        >
          <KeyRound size={16} /> {t("workers.create")}
        </Button>
      </div>
      {token && (
        <div className="mt-3 rounded-lg bg-warn-soft p-3 text-sm">
          <div className="flex items-start gap-2">
            <code className="block min-w-0 flex-1 break-all font-mono">{token}</code>
            <Button
              size="sm"
              variant="outline"
              onClick={async () => {
                try {
                  await navigator.clipboard.writeText(token);
                  setCopied(true);
                } catch {
                  /* clipboard unavailable: the token stays visible */
                }
              }}
            >
              <Copy size={14} /> {copied ? "✓" : ""}
            </Button>
          </div>
          <p className="mt-2 text-xs">{t("workers.tokenOnce", { hours })}</p>
        </div>
      )}
    </Card>
  );
}
