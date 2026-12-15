/**
 * Opt-in render/patch crash recovery.
 *
 * Disabled by default in production so runtime errors never trigger unexpected
 * full-page reloads or write recovery state into localStorage. Operators can
 * explicitly opt in by setting `localStorage.ADS_ENABLE_RENDER_ERROR_RELOAD = "1"`.
 *
 * When enabled, reloads are rate-limited via bounded timestamps in localStorage
 * (failing closed if storage is unavailable or corrupted) and never invoke
 * blocking alert popups.
 */
import { ref } from "vue";

export const errorRecoveryGeneration = ref(0);

export const AUTO_RELOAD_OPT_IN_KEY = "ADS_ENABLE_RENDER_ERROR_RELOAD";
export const RELOAD_LOG_KEY = "ADS_RECOVERY_RELOADS";

const RENDER_ERROR_PATTERN =
  /call stack|not an Object|is not an object|parentNode|nextSibling|emitsOptions|null is not|undefined is not/i;

const RELOAD_LOG_WINDOW_MS = 10 * 60 * 1000;
const RELOAD_LOG_LIMIT = 3;
const RELOAD_DELAY_MS = 350;

let reloadScheduled = false;
let reloadTimerId: ReturnType<typeof window.setTimeout> | null = null;

export function isAutoReloadRecoveryEnabled(): boolean {
  try {
    if (typeof localStorage === "undefined") return false;
    return localStorage.getItem(AUTO_RELOAD_OPT_IN_KEY) === "1";
  } catch {
    return false;
  }
}

export function notifyRuntimeRenderError(
  error: unknown,
  info: unknown,
  options?: { reload?: () => void },
): boolean {
  const infoText = String(info ?? "");
  const message = error instanceof Error ? error.message : String(error ?? "");
  const looksRenderRelated =
    RENDER_ERROR_PATTERN.test(message) ||
    infoText.includes("15") ||
    /render|update|patch/i.test(infoText);
  if (!looksRenderRelated) return false;
  if (!isAutoReloadRecoveryEnabled()) return false;
  return scheduleRecoveryReload(options?.reload);
}

function readReloadLog(now: number): number[] | null {
  try {
    if (typeof localStorage === "undefined") return null;
    const raw = localStorage.getItem(RELOAD_LOG_KEY);
    if (raw === null) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return null;
    return parsed
      .map((entry) => Number(entry))
      .filter((ts) => Number.isFinite(ts) && Math.abs(now - ts) < RELOAD_LOG_WINDOW_MS);
  } catch {
    return null;
  }
}

function scheduleRecoveryReload(reload?: () => void): boolean {
  if (reloadScheduled) return false;
  // Fail closed: if storage cannot be read, parsed as an array, or written,
  // never schedule a reload so a deterministic boot-time crash cannot loop.
  const now = Date.now();
  const log = readReloadLog(now);
  if (log === null) return false;

  if (log.length >= RELOAD_LOG_LIMIT) {
    try {
      localStorage.setItem(RELOAD_LOG_KEY, JSON.stringify(log.slice(-RELOAD_LOG_LIMIT)));
    } catch {
      // Ignore storage persistence errors when already refusing reload.
    }
    try {
      console.warn("[ADS] Render-error auto-reload limit reached; skipping automatic reload", {
        reloads: log.length,
        windowMs: RELOAD_LOG_WINDOW_MS,
      });
    } catch {
      // Diagnostics must never break the app.
    }
    return false;
  }

  const nextLog = [...log, now].slice(-RELOAD_LOG_LIMIT);
  try {
    localStorage.setItem(RELOAD_LOG_KEY, JSON.stringify(nextLog));
  } catch {
    return false;
  }

  reloadScheduled = true;
  reloadTimerId = window.setTimeout(() => {
    reloadTimerId = null;
    try {
      if (reload) {
        reload();
      } else {
        window.location.reload();
      }
    } catch {
      // ignore
    }
  }, RELOAD_DELAY_MS);
  return true;
}

export function resetRuntimeRecoveryForTests(): void {
  if (reloadTimerId !== null) {
    window.clearTimeout(reloadTimerId);
    reloadTimerId = null;
  }
  errorRecoveryGeneration.value = 0;
  reloadScheduled = false;
}
