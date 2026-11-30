import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AppearanceSetting } from "@/components/appearance-setting";
import {
  APPEARANCE_KEY,
  parseAppearance,
  readAppearance,
  resetAppearanceForTests,
  resolveAppearance,
  setAppearance,
  watchAppearance,
} from "./appearance";

let systemDark = false;
const changeListeners = new Set<() => void>();
function mockSystem() {
  vi.stubGlobal(
    "matchMedia",
    vi.fn((query: string) => ({
      media: query,
      get matches() {
        return systemDark;
      },
      addEventListener: (_: string, listener: () => void) =>
        changeListeners.add(listener),
      removeEventListener: (_: string, listener: () => void) =>
        changeListeners.delete(listener),
    })),
  );
}
function systemChange(dark: boolean) {
  systemDark = dark;
  for (const listener of changeListeners) listener();
}
// Node's own experimental localStorage can shadow jsdom's, so each test gets a plain one.
class MemoryStorage implements Storage {
  private values = new Map<string, string>();
  get length() {
    return this.values.size;
  }
  clear() {
    this.values.clear();
  }
  getItem(key: string) {
    return this.values.get(key) ?? null;
  }
  key(index: number) {
    return [...this.values.keys()][index] ?? null;
  }
  removeItem(key: string) {
    this.values.delete(key);
  }
  setItem(key: string, value: string) {
    this.values.set(key, String(value));
  }
}
let localStorage: Storage;
const dark = () => document.documentElement.classList.contains("dark");

beforeEach(() => {
  systemDark = false;
  changeListeners.clear();
  localStorage = new MemoryStorage();
  Object.defineProperty(window, "localStorage", {
    configurable: true,
    get: () => localStorage,
  });
  document.documentElement.className = "";
  resetAppearanceForTests();
  mockSystem();
});
afterEach(() => vi.unstubAllGlobals());

describe("appearance preference", () => {
  it("accepts only the three choices and treats anything else as System", () => {
    expect(parseAppearance("dark")).toBe("dark");
    expect(parseAppearance("light")).toBe("light");
    for (const value of [null, undefined, "", "DARK", "auto", 1])
      expect(parseAppearance(value)).toBe("system");
  });

  it("resolves System from the device and keeps an explicit choice", () => {
    expect(resolveAppearance("system", true)).toBe("dark");
    expect(resolveAppearance("system", false)).toBe("light");
    expect(resolveAppearance("light", true)).toBe("light");
    expect(resolveAppearance("dark", false)).toBe("dark");
  });

  it("follows a live device change while the choice is System", () => {
    watchAppearance();
    expect(dark()).toBe(false);
    systemChange(true);
    expect(dark()).toBe(true);
    systemChange(false);
    expect(dark()).toBe(false);
  });

  it("stores an explicit choice, which then outranks the device", () => {
    watchAppearance();
    setAppearance("dark");
    expect(localStorage.getItem(APPEARANCE_KEY)).toBe("dark");
    expect(dark()).toBe(true);
    systemChange(false);
    expect(dark()).toBe(true);
    setAppearance("system");
    expect(localStorage.getItem(APPEARANCE_KEY)).toBeNull();
    expect(dark()).toBe(false);
  });

  it("applies a choice made in another tab", () => {
    watchAppearance();
    localStorage.setItem(APPEARANCE_KEY, "dark");
    window.dispatchEvent(
      new StorageEvent("storage", { key: APPEARANCE_KEY, newValue: "dark" }),
    );
    expect(dark()).toBe(true);
  });

  it("still applies a choice when storage refuses it", () => {
    vi.spyOn(localStorage, "setItem").mockImplementation(() => {
      throw new DOMException("Quota exceeded", "QuotaExceededError");
    });
    watchAppearance();
    setAppearance("dark");
    expect(dark()).toBe(true);
    expect(readAppearance()).toBe("system");
  });

  it("settles in one frame without animating every control", () => {
    const frames: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) =>
      frames.push(callback),
    );
    watchAppearance();
    setAppearance("dark");
    const root = document.documentElement;
    expect(root.hasAttribute("data-appearance-switching")).toBe(true);
    frames.forEach((callback) => callback(0));
    expect(root.hasAttribute("data-appearance-switching")).toBe(false);
  });
});

describe("pre-paint script", () => {
  const source = readFileSync(
    resolve(process.cwd(), "public/appearance.js"),
    "utf8",
  );
  const run = () => new Function(source)();

  it("uses the same storage key as the application", () => {
    expect(source).toContain(`"${APPEARANCE_KEY}"`);
  });

  it.each([
    [null, false, false],
    [null, true, true],
    ["dark", false, true],
    ["light", true, false],
    ["unexpected", true, true],
  ])(
    "stored %s on a dark device %s paints dark %s, as the application resolves it",
    (stored, device, expected) => {
      if (stored) localStorage.setItem(APPEARANCE_KEY, stored);
      systemDark = device;
      run();
      expect(dark()).toBe(expected);
      expect(
        resolveAppearance(parseAppearance(stored), device) === "dark",
      ).toBe(expected);
    },
  );
});

describe("appearance setting", () => {
  it("offers System, Light and Dark and applies a choice at once", async () => {
    watchAppearance();
    render(<AppearanceSetting />);
    const group = screen.getByRole("radiogroup", { name: "Appearance" });
    const description = document.getElementById(
      group.getAttribute("aria-describedby") ?? "",
    );
    expect(description?.textContent).toMatch(/follows your device/);
    expect(
      screen
        .getByRole("radio", { name: "System" })
        .getAttribute("aria-checked"),
    ).toBe("true");
    await userEvent.click(screen.getByRole("radio", { name: "Dark" }));
    expect(dark()).toBe(true);
    expect(
      screen.getByRole("radio", { name: "Dark" }).getAttribute("aria-checked"),
    ).toBe("true");
    act(() => setAppearance("light"));
    expect(
      screen.getByRole("radio", { name: "Light" }).getAttribute("aria-checked"),
    ).toBe("true");
  });
});
