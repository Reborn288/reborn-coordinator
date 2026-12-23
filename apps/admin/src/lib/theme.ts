// Dark unless light was chosen here; the browser remembers it.
import { useState } from "react";

export type Theme = "dark" | "light";
const KEY = "reborn.theme";

function saved(): Theme {
  try {
    return localStorage.getItem(KEY) === "light" ? "light" : "dark";
  } catch {
    return "dark";
  }
}

function apply(theme: Theme) {
  document.documentElement.dataset.theme = theme;
}

// Before the first render, so the light theme does not start dark.
apply(saved());

export function useTheme(): [Theme, () => void] {
  const [theme, setTheme] = useState<Theme>(saved);
  const toggle = () => {
    const next = theme === "dark" ? "light" : "dark";
    apply(next);
    try {
      localStorage.setItem(KEY, next);
    } catch {
      // Not remembered, but it still changes.
    }
    setTheme(next);
  };
  return [theme, toggle];
}
