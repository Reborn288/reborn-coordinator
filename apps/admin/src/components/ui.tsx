// Panel-only primitives built on the design tokens in index.css. Kept here
// (not in packages/ui) so the panel's look can evolve on its own.
import { Clapperboard, Film, LoaderCircle, Tv, X } from "lucide-react";
import * as React from "react";
import { useEffect, useState } from "react";

export function cn(...c: (string | false | null | undefined)[]): string {
  return c.filter(Boolean).join(" ");
}

/** Decimal units (1 KB = 1000 B), like the backend. */
export function formatBytes(n: number | null | undefined): string {
  if (n == null || !Number.isFinite(n)) return "—";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  let v = n;
  while (v >= 1000 && i < u.length - 1) {
    v /= 1000;
    i++;
  }
  return i === 0 ? `${n} B` : `${v.toFixed(v >= 100 ? 0 : 1)} ${u[i]}`;
}

export function formatSpeed(bps: number | null | undefined): string {
  if (!bps) return "—";
  return `${formatBytes(bps)}/s`;
}

export type Tone = "neutral" | "good" | "warn" | "bad" | "info" | "accent";

const buttonStyles = {
  primary: "bg-accent text-accent-fg hover:brightness-110 shadow-sm",
  secondary: "bg-surface-2 text-fg hover:bg-line",
  outline: "border border-line bg-surface text-fg hover:bg-surface-2",
  ghost: "text-fg hover:bg-surface-2",
  danger: "text-bad hover:bg-bad-soft",
} as const;
const buttonSizes = { md: "h-9 px-3.5 text-sm", sm: "h-8 px-2.5 text-sm", icon: "h-8 w-8" } as const;

export interface ButtonProps extends React.ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: keyof typeof buttonStyles;
  size?: keyof typeof buttonSizes;
}

export const Button = React.forwardRef<HTMLButtonElement, ButtonProps>(
  ({ className, variant = "primary", size = "md", type = "button", ...p }, ref) => (
    <button
      ref={ref}
      type={type}
      className={cn(
        "inline-flex shrink-0 items-center justify-center gap-1.5 rounded-lg font-medium transition outline-none focus-visible:ring-2 focus-visible:ring-accent disabled:pointer-events-none disabled:opacity-50",
        buttonStyles[variant],
        buttonSizes[size],
        className,
      )}
      {...p}
    />
  ),
);
Button.displayName = "Button";

/** A link styled as a button (downloads). */
export function LinkButton({ className, variant = "secondary", size = "sm", ...p }: React.AnchorHTMLAttributes<HTMLAnchorElement> & Pick<ButtonProps, "variant" | "size">) {
  return (
    <a
      className={cn(
        "inline-flex shrink-0 items-center justify-center gap-1.5 rounded-lg font-medium transition outline-none focus-visible:ring-2 focus-visible:ring-accent",
        buttonStyles[variant],
        buttonSizes[size],
        className,
      )}
      {...p}
    />
  );
}

export const Card = ({ className, ...p }: React.HTMLAttributes<HTMLDivElement>) => (
  <div className={cn("rounded-card border border-line bg-surface p-5 shadow-[0_1px_2px_rgb(0_0_0/0.04)]", className)} {...p} />
);

export function SectionTitle({ children, action, hint }: { children: React.ReactNode; action?: React.ReactNode; hint?: React.ReactNode }) {
  return (
    <div className="mb-3 flex flex-wrap items-end gap-2">
      <div className="mr-auto">
        <h2 className="text-base font-semibold">{children}</h2>
        {hint && <p className="mt-0.5 text-sm text-muted">{hint}</p>}
      </div>
      {action}
    </div>
  );
}

export const Input = React.forwardRef<HTMLInputElement, React.InputHTMLAttributes<HTMLInputElement>>(({ className, ...p }, ref) => (
  <input
    ref={ref}
    className={cn(
      "h-9 w-full rounded-lg border border-line bg-surface px-3 text-sm text-fg placeholder:text-muted outline-none focus:border-accent focus:ring-2 focus:ring-accent/25",
      className,
    )}
    {...p}
  />
));
Input.displayName = "Input";

export const Textarea = React.forwardRef<HTMLTextAreaElement, React.TextareaHTMLAttributes<HTMLTextAreaElement>>(({ className, ...p }, ref) => (
  <textarea
    ref={ref}
    className={cn(
      "min-h-32 w-full rounded-lg border border-line bg-surface p-3 font-mono text-sm text-fg placeholder:text-muted outline-none focus:border-accent focus:ring-2 focus:ring-accent/25",
      className,
    )}
    {...p}
  />
));
Textarea.displayName = "Textarea";

export const Select = ({ className, ...p }: React.SelectHTMLAttributes<HTMLSelectElement>) => (
  <select
    className={cn("h-9 rounded-lg border border-line bg-surface px-2.5 text-sm text-fg outline-none focus:border-accent focus:ring-2 focus:ring-accent/25", className)}
    {...p}
  />
);

export const Label = ({ className, ...p }: React.LabelHTMLAttributes<HTMLLabelElement>) => (
  <label className={cn("mb-1 block text-sm font-medium", className)} {...p} />
);

const chipTones: Record<Tone, string> = {
  neutral: "bg-surface-2 text-fg/80 border-line",
  good: "bg-good-soft text-good border-transparent",
  warn: "bg-warn-soft text-warn border-transparent",
  bad: "bg-bad-soft text-bad border-transparent",
  info: "bg-info-soft text-info border-transparent",
  accent: "bg-accent-soft text-accent border-transparent",
};

/** Small label: quality, audio, S01E03… */
export const Chip = ({ tone = "neutral", className, ...p }: React.HTMLAttributes<HTMLSpanElement> & { tone?: Tone }) => (
  <span className={cn("inline-flex max-w-full items-center gap-1 truncate rounded-md border px-1.5 py-0.5 text-xs font-medium", chipTones[tone], className)} {...p} />
);

const dotTones: Record<Tone, string> = {
  neutral: "bg-muted",
  good: "bg-good",
  warn: "bg-warn",
  bad: "bg-bad",
  info: "bg-info",
  accent: "bg-accent",
};

/** Status in words with a coloured dot. */
export function Status({ tone, children, pulse, title }: { tone: Tone; children: React.ReactNode; pulse?: boolean; title?: string }) {
  return (
    <span title={title} className={cn("inline-flex items-center gap-1.5 rounded-full px-2 py-0.5 text-xs font-medium", chipTones[tone])}>
      <span className="relative flex size-1.5">
        {pulse && <span className={cn("absolute inline-flex size-full animate-ping rounded-full opacity-60", dotTones[tone])} />}
        <span className={cn("relative inline-flex size-1.5 rounded-full", dotTones[tone])} />
      </span>
      {children}
    </span>
  );
}

export const Progress = ({ value, className, tone = "accent" }: { value: number; className?: string; tone?: Tone }) => (
  <div className={cn("h-1.5 w-full overflow-hidden rounded-full bg-surface-2", className)} role="progressbar" aria-valuenow={Math.round(value)} aria-valuemin={0} aria-valuemax={100}>
    <div className={cn("h-full rounded-full transition-all", dotTones[tone])} style={{ width: `${Math.max(0, Math.min(100, value))}%` }} />
  </div>
);

/** Segmented control (Películas · Series · Todo). */
export function Segmented<T extends string>({ value, onChange, options, label }: { value: T; onChange: (v: T) => void; options: [T, string][]; label: string }) {
  return (
    <div role="radiogroup" aria-label={label} className="inline-flex rounded-lg border border-line bg-surface-2 p-0.5">
      {options.map(([v, text]) => (
        <button
          key={v || "all"}
          type="button"
          role="radio"
          aria-checked={value === v}
          onClick={() => onChange(v)}
          className={cn(
            "rounded-md px-3 py-1 text-sm font-medium transition",
            value === v ? "bg-surface text-fg shadow-sm" : "text-muted hover:text-fg",
          )}
        >
          {text}
        </button>
      ))}
    </div>
  );
}

export function Spinner({ className }: { className?: string }) {
  return <LoaderCircle className={cn("size-4 animate-spin text-muted", className)} aria-hidden />;
}

export function EmptyState({ icon: Icon = Clapperboard, title, hint, action }: { icon?: typeof Film; title: string; hint?: string; action?: React.ReactNode }) {
  return (
    <div className="flex flex-col items-center justify-center gap-2 px-4 py-12 text-center">
      <div className="flex size-12 items-center justify-center rounded-full bg-surface-2 text-muted">
        <Icon size={22} />
      </div>
      <p className="font-medium">{title}</p>
      {hint && <p className="max-w-sm text-sm text-muted">{hint}</p>}
      {action}
    </div>
  );
}

/** Notice line (error, success). */
export function Notice({ tone, children, onClose }: { tone: "good" | "bad" | "info"; children: React.ReactNode; onClose?: () => void }) {
  return (
    <div role={tone === "bad" ? "alert" : "status"} className={cn("flex items-start gap-2 rounded-lg px-3 py-2 text-sm", chipTones[tone])}>
      <div className="min-w-0 flex-1 break-words">{children}</div>
      {onClose && (
        <button type="button" onClick={onClose} aria-label="×" className="opacity-70 hover:opacity-100">
          <X size={14} />
        </button>
      )}
    </div>
  );
}

function initials(title: string): string {
  return title
    .split(/\s+/)
    .filter((w) => /\p{L}|\d/u.test(w[0] ?? ""))
    .slice(0, 2)
    .map((w) => w[0]!.toUpperCase())
    .join("");
}

/**
 * Cover from TMDB (2:3), or a neutral placeholder with the kind's icon and
 * the title's initials when there is none or it fails to load.
 */
export function Poster({ src, title, kind, className }: { src?: string | null; title?: string | null; kind?: "movie" | "series" | null; className?: string }) {
  const [failed, setFailed] = useState(false);
  useEffect(() => setFailed(false), [src]);
  const Icon = kind === "series" ? Tv : Film;
  return (
    <div className={cn("relative aspect-[2/3] shrink-0 overflow-hidden rounded-lg bg-poster", className)}>
      {src && !failed ? (
        <img src={src} alt="" loading="lazy" decoding="async" referrerPolicy="no-referrer" onError={() => setFailed(true)} className="size-full object-cover" />
      ) : (
        <div className="flex size-full flex-col items-center justify-center gap-1 bg-gradient-to-br from-surface-2 to-poster text-muted">
          <Icon className="size-[28%] max-h-10 min-h-3 opacity-70" strokeWidth={1.5} />
          {title && <span className="text-[min(1.1rem,22cqw)] font-semibold tracking-wide opacity-60 [container-type:inline-size]">{initials(title)}</span>}
        </div>
      )}
    </div>
  );
}

/** Side panel over the page (details). Closes with Escape or the backdrop. */
export function Drawer({ open, onClose, title, children }: { open: boolean; onClose: () => void; title: string; children: React.ReactNode }) {
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("keydown", onKey);
    const overflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    return () => {
      window.removeEventListener("keydown", onKey);
      document.body.style.overflow = overflow;
    };
  }, [open, onClose]);
  if (!open) return null;
  return (
    <div className="fixed inset-0 z-40 flex justify-end">
      <div className="absolute inset-0 bg-black/40 backdrop-blur-[2px]" onClick={onClose} />
      <aside role="dialog" aria-modal="true" aria-label={title} className="relative flex h-full w-full max-w-xl flex-col overflow-hidden border-l border-line bg-surface shadow-2xl">
        <div className="flex items-center gap-2 border-b border-line px-5 py-3">
          <h2 className="mr-auto truncate font-semibold">{title}</h2>
          <Button variant="ghost" size="icon" onClick={onClose} aria-label="Cerrar">
            <X size={18} />
          </Button>
        </div>
        <div className="flex-1 overflow-y-auto">{children}</div>
      </aside>
    </div>
  );
}

/** Big figure for the home page. */
export function Kpi({ icon: Icon, label, value, hint, tone = "accent" }: { icon: typeof Film; label: string; value: React.ReactNode; hint?: React.ReactNode; tone?: Tone }) {
  return (
    <Card className="flex items-start gap-3 p-4">
      <div className={cn("flex size-10 shrink-0 items-center justify-center rounded-xl", chipTones[tone])}>
        <Icon size={20} />
      </div>
      <div className="min-w-0">
        <div className="text-sm text-muted">{label}</div>
        <div className="text-2xl font-semibold tabular-nums tracking-tight">{value}</div>
        {hint && <div className="truncate text-xs text-muted">{hint}</div>}
      </div>
    </Card>
  );
}
