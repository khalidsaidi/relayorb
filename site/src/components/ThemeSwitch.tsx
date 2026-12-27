"use client";

import { Contrast } from "lucide-react";

export function ThemeSwitch() {
  const change = () => {
    const root = document.documentElement;
    const now = root.dataset.theme ?? (matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light");
    const next = now === "dark" ? "light" : "dark";
    root.dataset.theme = next;
    try {
      localStorage.setItem("theme", next);
    } catch {
      // It then lasts until the page is closed.
    }
  };
  return (
    <button type="button" onClick={change} aria-label="Switch between light and dark" className="-m-2 p-2 text-ink hover:text-brand">
      <Contrast className="size-4" />
    </button>
  );
}
