import { Clapperboard, Home as HomeIcon, KeyRound, Languages, ListTodo, LogOut, Moon, Search, Settings as SettingsIcon, Sun, Users } from "lucide-react";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button, Card, Input, Label, Notice, cn } from "./components/ui";
import UpdateButton from "./components/UpdateButton";
import { api } from "./lib/api";
import { toggleLanguage } from "./lib/i18n";
import { useTheme } from "./lib/theme";
import ApiKeys from "./pages/ApiKeys";
import Catalog from "./pages/Catalog";
import Dashboard from "./pages/Dashboard";
import Jobs from "./pages/Jobs";
import SearchPage from "./pages/Search";
import SettingsPage from "./pages/Settings";
import Workers from "./pages/Workers";
import logo from "./assets/logo.png";

export type Tab = "dashboard" | "jobs" | "workers" | "catalog" | "search" | "apikeys" | "settings";
const TABS: Tab[] = ["dashboard", "jobs", "workers", "catalog", "search", "apikeys", "settings"];
const ICONS: Record<Tab, typeof HomeIcon> = {
  dashboard: HomeIcon,
  jobs: ListTodo,
  workers: Users,
  catalog: Clapperboard,
  search: Search,
  apikeys: KeyRound,
  settings: SettingsIcon,
};

function Brand() {
  return (
    <div className="flex items-center gap-2">
      <img src={logo} alt="" className="size-8 rounded-lg bg-white object-cover" />
      <span className="font-semibold tracking-tight">reborn</span>
    </div>
  );
}

function Login({ onDone }: { onDone: () => void }) {
  const { t } = useTranslation();
  const [pw, setPw] = useState("");
  const [err, setErr] = useState(false);
  const [busy, setBusy] = useState(false);
  return (
    <div className="flex min-h-screen items-center justify-center p-4">
      <Card className="w-full max-w-sm p-6">
        <Brand />
        <h1 className="mt-4 mb-4 text-lg font-semibold">{t("login.heading")}</h1>
        <form
          onSubmit={async (e) => {
            e.preventDefault();
            setBusy(true);
            setErr(false);
            try {
              await api.login(pw);
              setPw("");
              onDone();
            } catch {
              setErr(true);
            } finally {
              setBusy(false);
            }
          }}
        >
          <Label htmlFor="pw">{t("login.password")}</Label>
          <Input id="pw" type="password" autoComplete="current-password" value={pw} onChange={(e) => setPw(e.target.value)} autoFocus />
          {err && (
            <div className="mt-3">
              <Notice tone="bad">{t("login.failed")}</Notice>
            </div>
          )}
          <Button type="submit" className="mt-4 w-full" disabled={busy || !pw}>
            {t("login.submit")}
          </Button>
        </form>
        <button className="mt-4 text-xs text-muted underline" onClick={toggleLanguage}>
          {t("common.lang")}
        </button>
      </Card>
    </div>
  );
}

function tabFromHash(): Tab {
  const h = window.location.hash.replace(/^#\/?/, "") as Tab;
  return TABS.includes(h) ? h : "dashboard";
}

export default function App() {
  const { t } = useTranslation();
  const [theme, toggleTheme] = useTheme();
  const ThemeIcon = theme === "dark" ? Sun : Moon;
  const themeLabel = t(theme === "dark" ? "common.lightMode" : "common.darkMode");
  const [authed, setAuthed] = useState<boolean | null>(null);
  const [tab, setTabState] = useState<Tab>(tabFromHash);
  const setTab = (v: Tab) => {
    window.location.hash = `/${v}`;
    setTabState(v);
    window.scrollTo({ top: 0 });
  };
  useEffect(() => {
    api.restore().then(setAuthed);
    const onHash = () => setTabState(tabFromHash());
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);
  if (authed === null) return null;
  if (!authed) return <Login onDone={() => setAuthed(true)} />;
  const logout = async () => {
    await api.logout();
    setAuthed(false);
  };
  return (
    <div className="min-h-screen lg:flex">
      {/* Sidebar (desktop) */}
      <aside className="sticky top-0 hidden h-screen w-60 shrink-0 flex-col border-r border-line bg-surface px-3 py-4 lg:flex">
        <div className="px-2">
          <Brand />
          <p className="mt-1 text-xs text-muted">{t("title")}</p>
        </div>
        <nav className="mt-6 flex flex-col gap-0.5">
          {TABS.map((id) => {
            const Icon = ICONS[id];
            return (
              <button
                key={id}
                onClick={() => setTab(id)}
                aria-current={tab === id ? "page" : undefined}
                className={cn(
                  "flex items-center gap-3 rounded-lg px-3 py-2 text-sm font-medium transition",
                  tab === id ? "bg-accent-soft text-accent" : "text-muted hover:bg-surface-2 hover:text-fg",
                )}
              >
                <Icon size={18} /> {t(`nav.${id}`)}
              </button>
            );
          })}
        </nav>
        <div className="mt-auto flex flex-col gap-0.5">
          <UpdateButton />
          <button onClick={toggleTheme} className="flex items-center gap-3 rounded-lg px-3 py-2 text-sm text-muted hover:bg-surface-2 hover:text-fg">
            <ThemeIcon size={18} /> {themeLabel}
          </button>
          <button onClick={toggleLanguage} className="flex items-center gap-3 rounded-lg px-3 py-2 text-sm text-muted hover:bg-surface-2 hover:text-fg">
            <Languages size={18} /> {t("common.lang")}
          </button>
          <button onClick={logout} className="flex items-center gap-3 rounded-lg px-3 py-2 text-sm text-muted hover:bg-surface-2 hover:text-fg">
            <LogOut size={18} /> {t("nav.logout")}
          </button>
        </div>
      </aside>
      {/* Top bar (mobile) */}
      <header className="sticky top-0 z-30 border-b border-line bg-surface/90 backdrop-blur lg:hidden">
        <div className="flex items-center gap-2 px-4 py-2.5">
          <Brand />
          <span className="mr-auto" />
          <UpdateButton compact />
          <Button variant="ghost" size="icon" onClick={toggleTheme} aria-label={themeLabel} title={themeLabel}>
            <ThemeIcon size={18} />
          </Button>
          <Button variant="ghost" size="icon" onClick={toggleLanguage} aria-label={t("common.lang")}>
            <Languages size={18} />
          </Button>
          <Button variant="ghost" size="icon" onClick={logout} aria-label={t("nav.logout")}>
            <LogOut size={18} />
          </Button>
        </div>
        <nav className="flex gap-1 overflow-x-auto px-3 pb-2">
          {TABS.map((id) => {
            const Icon = ICONS[id];
            return (
              <button
                key={id}
                onClick={() => setTab(id)}
                className={cn(
                  "flex shrink-0 items-center gap-1.5 rounded-lg px-3 py-1.5 text-sm font-medium",
                  tab === id ? "bg-accent-soft text-accent" : "text-muted",
                )}
              >
                <Icon size={16} /> {t(`nav.${id}`)}
              </button>
            );
          })}
        </nav>
      </header>
      <main className="min-w-0 flex-1 px-4 py-5 sm:px-6 lg:px-8 lg:py-8">
        <div className="mx-auto max-w-7xl">
          <h1 className="mb-5 text-2xl font-semibold tracking-tight">{t(`nav.${tab}`)}</h1>
          {tab === "dashboard" && <Dashboard go={setTab} />}
          {tab === "jobs" && <Jobs />}
          {tab === "workers" && <Workers />}
          {tab === "catalog" && <Catalog />}
          {tab === "search" && <SearchPage />}
          {tab === "apikeys" && <ApiKeys />}
          {tab === "settings" && <SettingsPage />}
        </div>
      </main>
    </div>
  );
}
