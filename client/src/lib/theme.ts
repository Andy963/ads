import { readonly, ref } from "vue";

export type ThemePreference = "system" | "light" | "dark";
export type ResolvedTheme = "light" | "dark";

export const THEME_STORAGE_KEY = "ads.theme";
export const THEME_MEDIA_QUERY = "(prefers-color-scheme: dark)";

export const THEME_COLORS: Record<ResolvedTheme, string> = {
  light: "#f2f2f7",
  dark: "#111215",
};

const themePreference = ref<ThemePreference>("system");
const resolvedTheme = ref<ResolvedTheme>("light");

let activeCleanup: (() => void) | null = null;

export function normalizeThemePreference(value: unknown): ThemePreference {
  const normalized = typeof value === "string" ? value.trim().toLowerCase() : "";
  if (normalized === "light" || normalized === "dark") return normalized;
  return "system";
}

function getStorage(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

export function readThemePreference(storage: Storage | null = getStorage()): ThemePreference {
  if (!storage) return "system";
  try {
    return normalizeThemePreference(storage.getItem(THEME_STORAGE_KEY));
  } catch {
    return "system";
  }
}

export function writeThemePreference(preference: ThemePreference, storage: Storage | null = getStorage()): void {
  if (!storage) return;
  try {
    storage.setItem(THEME_STORAGE_KEY, preference);
  } catch {
    // Theme persistence is best-effort and must not block UI updates.
  }
}

function getSystemDarkMediaQuery(): MediaQueryList | null {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") return null;
  try {
    return window.matchMedia(THEME_MEDIA_QUERY);
  } catch {
    return null;
  }
}

export function isSystemDarkMode(): boolean {
  return Boolean(getSystemDarkMediaQuery()?.matches);
}

export function resolveTheme(preference: ThemePreference, systemDark: boolean): ResolvedTheme {
  if (preference === "dark") return "dark";
  if (preference === "light") return "light";
  return systemDark ? "dark" : "light";
}

function syncThemeColorMeta(resolved: ResolvedTheme): void {
  if (typeof document === "undefined") return;
  const color = THEME_COLORS[resolved];
  let meta = document.querySelector<HTMLMetaElement>('meta[name="theme-color"]');
  if (!meta && document.head) {
    meta = document.createElement("meta");
    meta.name = "theme-color";
    document.head.appendChild(meta);
  }
  if (meta) {
    meta.setAttribute("content", color);
  }
}

export function applyThemeToDocument(preference: ThemePreference, systemDark = isSystemDarkMode()): ResolvedTheme {
  const resolved = resolveTheme(preference, systemDark);
  themePreference.value = preference;
  resolvedTheme.value = resolved;

  if (typeof document !== "undefined" && document.documentElement) {
    const root = document.documentElement;
    root.dataset.theme = resolved;
    root.dataset.themePreference = preference;
    root.style.colorScheme = resolved;
    syncThemeColorMeta(resolved);
  }
  return resolved;
}

export function setThemePreference(next: ThemePreference): ResolvedTheme {
  const normalized = normalizeThemePreference(next);
  writeThemePreference(normalized);
  return applyThemeToDocument(normalized);
}

export function installThemeSync(): () => void {
  if (activeCleanup) return activeCleanup;

  const initialPreference = readThemePreference();
  const mediaQuery = getSystemDarkMediaQuery();
  applyThemeToDocument(initialPreference, Boolean(mediaQuery?.matches));

  const onMediaChange = (event?: MediaQueryListEvent): void => {
    if (themePreference.value !== "system") return;
    const matches = typeof event?.matches === "boolean" ? event.matches : Boolean(mediaQuery?.matches);
    applyThemeToDocument("system", matches);
  };

  const onStorage = (event: StorageEvent): void => {
    if (event.key !== null && event.key !== THEME_STORAGE_KEY) return;
    const next = normalizeThemePreference(event.newValue ?? readThemePreference());
    applyThemeToDocument(next, Boolean(mediaQuery?.matches));
  };

  if (mediaQuery) {
    if (typeof mediaQuery.addEventListener === "function") {
      mediaQuery.addEventListener("change", onMediaChange);
    } else if (typeof mediaQuery.addListener === "function") {
      mediaQuery.addListener(onMediaChange);
    }
  }

  if (typeof window !== "undefined") {
    window.addEventListener("storage", onStorage);
  }

  const cleanup = (): void => {
    if (mediaQuery) {
      if (typeof mediaQuery.removeEventListener === "function") {
        mediaQuery.removeEventListener("change", onMediaChange);
      } else if (typeof mediaQuery.removeListener === "function") {
        mediaQuery.removeListener(onMediaChange);
      }
    }
    if (typeof window !== "undefined") {
      window.removeEventListener("storage", onStorage);
    }
    if (activeCleanup === cleanup) {
      activeCleanup = null;
    }
  };

  activeCleanup = cleanup;
  return cleanup;
}

export function resetThemeSyncForTests(): void {
  activeCleanup?.();
  activeCleanup = null;
  themePreference.value = "system";
  resolvedTheme.value = "light";
}

export function useTheme() {
  return {
    preference: readonly(themePreference),
    resolved: readonly(resolvedTheme),
    setPreference: setThemePreference,
  };
}
