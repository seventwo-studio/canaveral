import { useSyncExternalStore } from "react";

/** The appearance a person chose for this browser. "system" follows the device setting. */
export type Appearance = "system" | "light" | "dark";

export const appearances: readonly Appearance[] = ["system", "light", "dark"];

/** Shared with public/appearance.js, which applies the stored choice before first paint. */
export const APPEARANCE_KEY = "canaveral.appearance";
const SYSTEM_DARK = "(prefers-color-scheme: dark)";

export function parseAppearance(value: unknown): Appearance {
  return value === "light" || value === "dark" ? value : "system";
}

export function resolveAppearance(
  choice: Appearance,
  systemDark: boolean,
): "light" | "dark" {
  return choice === "system" ? (systemDark ? "dark" : "light") : choice;
}

function storage(): Storage | undefined {
  try {
    return window.localStorage;
  } catch {
    return undefined;
  }
}

export function readAppearance(): Appearance {
  try {
    return parseAppearance(storage()?.getItem(APPEARANCE_KEY));
  } catch {
    return "system";
  }
}

function systemQuery(): MediaQueryList | undefined {
  return typeof window.matchMedia === "function"
    ? window.matchMedia(SYSTEM_DARK)
    : undefined;
}

/** Puts the resolved appearance on the document root. A change settles in one frame. */
export function applyAppearance(
  choice: Appearance = readAppearance(),
  root: HTMLElement = document.documentElement,
) {
  const dark =
    resolveAppearance(choice, systemQuery()?.matches ?? false) === "dark";
  if (root.classList.contains("dark") === dark) return;
  root.setAttribute("data-appearance-switching", "");
  root.classList.toggle("dark", dark);
  // Reading a computed style commits the new colours before transitions return.
  void getComputedStyle(root).color;
  requestAnimationFrame(() =>
    root.removeAttribute("data-appearance-switching"),
  );
}

const listeners = new Set<() => void>();
let current: Appearance | undefined;

function update(choice: Appearance) {
  current = choice;
  applyAppearance(choice);
  for (const listener of listeners) listener();
}

/** Stores a choice for this browser and applies it at once. */
export function setAppearance(choice: Appearance) {
  try {
    if (choice === "system") storage()?.removeItem(APPEARANCE_KEY);
    else storage()?.setItem(APPEARANCE_KEY, choice);
  } catch {
    // Without storage the choice still applies to this page.
  }
  update(choice);
}

let watching = false;
/** Follows live device changes and choices made in other tabs. Call once at startup. */
export function watchAppearance() {
  if (watching) return;
  watching = true;
  current = readAppearance();
  applyAppearance(current);
  systemQuery()?.addEventListener("change", () => applyAppearance(current));
  window.addEventListener("storage", (event) => {
    if (event.key === null || event.key === APPEARANCE_KEY)
      update(readAppearance());
  });
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useAppearance(): Appearance {
  return useSyncExternalStore(
    subscribe,
    () => current ?? readAppearance(),
    () => "system",
  );
}

/** The console role, for the terminal and remote display that need a literal colour. It is the
 * same in both appearances; the fallback only serves environments without the stylesheet. */
export function consoleColor() {
  const value = getComputedStyle(document.documentElement)
    .getPropertyValue("--console")
    .trim();
  return value || "#090909";
}

/** Test seam: forget module state between unit tests. */
export function resetAppearanceForTests() {
  listeners.clear();
  current = undefined;
  watching = false;
}
