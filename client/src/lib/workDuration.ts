import { locale, t, type Locale } from "./i18n";

export type TurnTimingStatus = "running" | "completed" | "stopped" | "failed";

export type TurnTiming = {
  startedAt?: number;
  completedAt?: number;
  elapsedMs?: number;
  status: TurnTimingStatus;
};

const VALID_SETTLED_OUTCOMES = new Set<Exclude<TurnTimingStatus, "running">>([
  "completed",
  "stopped",
  "failed",
]);

export function parseTurnOutcome(value: unknown): Exclude<TurnTimingStatus, "running"> | undefined {
  const normalized = String(value ?? "").trim().toLowerCase();
  return VALID_SETTLED_OUTCOMES.has(normalized as Exclude<TurnTimingStatus, "running">)
    ? (normalized as Exclude<TurnTimingStatus, "running">)
    : undefined;
}

export function isValidTurnTiming(value: unknown): value is TurnTiming {
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const record = value as Record<string, unknown>;
  const status = String(record.status ?? "");
  if (status !== "running" && !VALID_SETTLED_OUTCOMES.has(status as Exclude<TurnTimingStatus, "running">)) {
    return false;
  }
  for (const field of ["startedAt", "completedAt"]) {
    const raw = record[field];
    if (raw !== undefined && (!Number.isSafeInteger(raw) || Number(raw) <= 0)) return false;
  }
  if (
    record.elapsedMs !== undefined &&
    (!Number.isSafeInteger(record.elapsedMs) || Number(record.elapsedMs) < 0)
  ) {
    return false;
  }
  return true;
}

export function computeTurnElapsedMs(
  timing: TurnTiming | null | undefined,
  nowMs: number = Date.now(),
  serverClockOffsetMs = 0,
): number | null {
  if (!timing) return null;
  if (timing.status === "running") {
    const startedAt = timing.startedAt;
    if (typeof startedAt !== "number" || !Number.isFinite(startedAt) || startedAt <= 0) {
      return null;
    }
    const offset = Number.isFinite(serverClockOffsetMs) ? serverClockOffsetMs : 0;
    const serverNow = (Number.isFinite(nowMs) ? nowMs : Date.now()) + offset;
    return Math.max(0, Math.floor(serverNow - startedAt));
  }
  if (typeof timing.elapsedMs === "number" && Number.isFinite(timing.elapsedMs) && timing.elapsedMs >= 0) {
    return Math.floor(timing.elapsedMs);
  }
  if (
    typeof timing.startedAt === "number" &&
    Number.isFinite(timing.startedAt) &&
    timing.startedAt > 0 &&
    typeof timing.completedAt === "number" &&
    Number.isFinite(timing.completedAt) &&
    timing.completedAt > 0
  ) {
    return Math.max(0, Math.floor(timing.completedAt - timing.startedAt));
  }
  return null;
}

export function formatWorkDuration(
  elapsedMs: number,
  options?: { live?: boolean },
): string {
  const ms = Number.isFinite(elapsedMs) ? Math.max(0, elapsedMs) : 0;
  if (options?.live) {
    const totalSeconds = Math.floor(ms / 1000);
    return formatWholeSeconds(totalSeconds);
  }

  const roundedMs = Math.round(ms);
  if (roundedMs < 1000) {
    return `${Math.max(1, roundedMs)}ms`;
  }

  const tenths = Math.round(ms / 100);
  if (tenths < 100) {
    return `${(tenths / 10).toFixed(1)}s`;
  }

  // Round to integer seconds before checking the 60s boundary so 59.5s renders as 1m 0s, never 60s.
  const totalSeconds = Math.round(ms / 1000);
  return formatWholeSeconds(totalSeconds);
}

function formatWholeSeconds(totalSeconds: number): string {
  const safeSeconds = Math.max(0, Math.floor(totalSeconds));
  if (safeSeconds < 60) {
    return `${safeSeconds}s`;
  }
  if (safeSeconds < 3600) {
    const minutes = Math.floor(safeSeconds / 60);
    const seconds = safeSeconds % 60;
    return `${minutes}m ${seconds}s`;
  }
  const hours = Math.floor(safeSeconds / 3600);
  const minutes = Math.floor((safeSeconds % 3600) / 60);
  const seconds = safeSeconds % 60;
  return `${hours}h ${minutes}m ${seconds}s`;
}

export function formatTurnTimingLabel(
  timing: TurnTiming | null | undefined,
  nowMs: number = Date.now(),
  serverClockOffsetMs = 0,
  language: Locale = locale,
): string {
  if (!timing) return "";
  const elapsedMs = computeTurnElapsedMs(timing, nowMs, serverClockOffsetMs);
  if (elapsedMs === null) return "";
  const duration = formatWorkDuration(elapsedMs, { live: timing.status === "running" });
  const key =
    timing.status === "running"
      ? "turnDuration.working"
      : timing.status === "stopped"
        ? "turnDuration.stopped"
        : timing.status === "failed"
          ? "turnDuration.failed"
          : "turnDuration.worked";
  return t(key, language).replace("{duration}", duration);
}

function decodeHistoryKindValue(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return "";
  }
}

export function parseTurnTimingFromHistoryKind(
  kind: string,
  options?: { allowRunning?: boolean },
): TurnTiming | undefined {
  const marker = ";prompt_meta:";
  const markerIndex = kind.indexOf(marker);
  if (markerIndex < 0) return undefined;

  let startedAt: number | undefined;
  let completedAt: number | undefined;
  let outcome: Exclude<TurnTimingStatus, "running"> | undefined;

  for (const part of kind.slice(markerIndex + marker.length).split(",")) {
    const [keyRaw, valueRaw = ""] = part.split("=");
    const key = String(keyRaw ?? "").trim();
    const value = decodeHistoryKindValue(valueRaw).trim();
    if (!key || !value) continue;
    if (key === "started_at") {
      const parsed = Number(value);
      if (Number.isSafeInteger(parsed) && parsed > 0) startedAt = parsed;
    } else if (key === "completed_at") {
      const parsed = Number(value);
      if (Number.isSafeInteger(parsed) && parsed > 0) completedAt = parsed;
    } else if (key === "outcome") {
      outcome = parseTurnOutcome(value);
    }
  }

  if (startedAt !== undefined && completedAt !== undefined) {
    const clampedCompletedAt = Math.max(startedAt, completedAt);
    return {
      startedAt,
      completedAt: clampedCompletedAt,
      elapsedMs: clampedCompletedAt - startedAt,
      status: outcome ?? "completed",
    };
  }
  if (startedAt !== undefined && options?.allowRunning) {
    return {
      startedAt,
      status: "running",
    };
  }
  return undefined;
}
