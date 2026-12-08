import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  THEME_COLORS,
  THEME_MEDIA_QUERY,
  THEME_STORAGE_KEY,
  installThemeSync,
  normalizeThemePreference,
  resetThemeSyncForTests,
  setThemePreference,
  useTheme,
} from "./theme";

type MediaChangeListener = (event: MediaQueryListEvent) => void;

function installMatchMediaMock(initialDark: boolean) {
  let matches = initialDark;
  const listeners = new Set<MediaChangeListener>();

  const mediaQuery = {
    media: THEME_MEDIA_QUERY,
    get matches() {
      return matches;
    },
    onchange: null,
    addEventListener: vi.fn((type: string, listener: MediaChangeListener) => {
      if (type === "change") listeners.add(listener);
    }),
    removeEventListener: vi.fn((type: string, listener: MediaChangeListener) => {
      if (type === "change") listeners.delete(listener);
    }),
    addListener: vi.fn(),
    removeListener: vi.fn(),
    dispatchEvent: vi.fn(),
  } as unknown as MediaQueryList;

  vi.stubGlobal("matchMedia", vi.fn(() => mediaQuery));

  return {
    mediaQuery,
    setSystemDark(nextDark: boolean) {
      matches = nextDark;
      const event = { matches: nextDark, media: THEME_MEDIA_QUERY } as MediaQueryListEvent;
      for (const listener of [...listeners]) {
        listener(event);
      }
    },
    listenerCount() {
      return listeners.size;
    },
  };
}

describe("theme engine and auto-switching", () => {
  beforeEach(() => {
    resetThemeSyncForTests();
    localStorage.clear();
    document.documentElement.removeAttribute("data-theme");
    document.documentElement.removeAttribute("data-theme-preference");
    document.documentElement.style.colorScheme = "";
    document.head.querySelectorAll('meta[name="theme-color"]').forEach((node) => node.remove());
  });

  afterEach(() => {
    resetThemeSyncForTests();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("normalizes valid and invalid theme preferences safely", () => {
    expect(normalizeThemePreference("dark")).toBe("dark");
    expect(normalizeThemePreference(" LIGHT ")).toBe("light");
    expect(normalizeThemePreference("system")).toBe("system");
    expect(normalizeThemePreference("sepia")).toBe("system");
    expect(normalizeThemePreference(null)).toBe("system");
    expect(normalizeThemePreference(undefined)).toBe("system");
  });

  it("defaults to system preference and tracks OS color-scheme changes in real time", () => {
    const mm = installMatchMediaMock(false);
    const cleanup = installThemeSync();
    const { preference, resolved } = useTheme();

    expect(preference.value).toBe("system");
    expect(resolved.value).toBe("light");
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.themePreference).toBe("system");
    expect(document.documentElement.style.colorScheme).toBe("light");
    expect(document.querySelector('meta[name="theme-color"]')?.getAttribute("content")).toBe(THEME_COLORS.light);

    mm.setSystemDark(true);
    expect(resolved.value).toBe("dark");
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(document.documentElement.style.colorScheme).toBe("dark");
    expect(document.querySelector('meta[name="theme-color"]')?.getAttribute("content")).toBe(THEME_COLORS.dark);

    mm.setSystemDark(false);
    expect(resolved.value).toBe("light");
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.querySelector('meta[name="theme-color"]')?.getAttribute("content")).toBe(THEME_COLORS.light);

    cleanup();
    expect(mm.listenerCount()).toBe(0);
  });

  it("persists manual overrides and ignores OS changes until returned to system", () => {
    const mm = installMatchMediaMock(false);
    installThemeSync();
    const { preference, resolved } = useTheme();

    setThemePreference("dark");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("dark");
    expect(preference.value).toBe("dark");
    expect(resolved.value).toBe("dark");
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(document.querySelector('meta[name="theme-color"]')?.getAttribute("content")).toBe(THEME_COLORS.dark);

    mm.setSystemDark(true);
    mm.setSystemDark(false);
    expect(resolved.value).toBe("dark");
    expect(document.documentElement.dataset.theme).toBe("dark");

    setThemePreference("light");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");
    expect(resolved.value).toBe("light");
    expect(document.documentElement.dataset.theme).toBe("light");

    mm.setSystemDark(true);
    expect(resolved.value).toBe("light");

    setThemePreference("system");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("system");
    expect(preference.value).toBe("system");
    expect(resolved.value).toBe("dark");
    expect(document.documentElement.dataset.theme).toBe("dark");
  });

  it("restores saved preference on startup and falls back on corrupted storage", () => {
    installMatchMediaMock(true);
    localStorage.setItem(THEME_STORAGE_KEY, "light");
    installThemeSync();
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.themePreference).toBe("light");

    resetThemeSyncForTests();
    localStorage.setItem(THEME_STORAGE_KEY, "invalid-value");
    installThemeSync();
    expect(document.documentElement.dataset.themePreference).toBe("system");
    expect(document.documentElement.dataset.theme).toBe("dark");
  });

  it("syncs theme changes across browser tabs via storage events", () => {
    installMatchMediaMock(false);
    installThemeSync();
    const { preference, resolved } = useTheme();

    window.dispatchEvent(
      new StorageEvent("storage", {
        key: THEME_STORAGE_KEY,
        newValue: "dark",
      }),
    );

    expect(preference.value).toBe("dark");
    expect(resolved.value).toBe("dark");
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(document.querySelector('meta[name="theme-color"]')?.getAttribute("content")).toBe(THEME_COLORS.dark);

    window.dispatchEvent(
      new StorageEvent("storage", {
        key: THEME_STORAGE_KEY,
        newValue: "system",
      }),
    );

    expect(preference.value).toBe("system");
    expect(resolved.value).toBe("light");
    expect(document.documentElement.dataset.theme).toBe("light");
  });
});
