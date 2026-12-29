import type { AccountResetRecord, AgyUsageQuotaSnapshot } from "../api/types";
import { normalizeAgyUsageQuotaSnapshot } from "./agyUsageQuota";

export const FIVE_HOURS_MS = 5 * 60 * 60 * 1_000;
export const SEVEN_DAYS_MS = 7 * 24 * 60 * 60 * 1_000;
export const MAX_RELATIVE_DURATION_MS = 30 * 24 * 60 * 60 * 1_000;

export const ACCOUNT_RESET_PROVIDERS = [
  { id: "agy", label: "Antigravity" },
  { id: "codex", label: "Codex" },
  { id: "claude", label: "Claude" },
  { id: "other", label: "Other" },
] as const;

export type AccountResetWindowKind = "cooling" | "reset_elapsed" | "tracking" | "idle";

export interface AccountResetWindowState {
  kind: AccountResetWindowKind;
  resetAt: number | null;
  remainingMs: number | null;
  exhausted: boolean;
}

export type AccountResetOverallStatus =
  | "reset_ready"
  | "available"
  | "five_hour_cooling"
  | "weekly_cooling";

export interface EvaluatedAccountReset {
  record: AccountResetRecord;
  overall: AccountResetOverallStatus;
  sortGroup: 0 | 1 | 2;
  blockingResetAt: number | null;
  fiveHour: AccountResetWindowState;
  weekly: AccountResetWindowState;
  isActiveAgy: boolean;
  agyGroups: AgySyncedGroupSummary[];
}

export interface AgySyncedBucketSummary {
  id: string;
  window: "5h" | "weekly";
  percent: number;
  resetTimeMs: number | null;
  resetElapsed: boolean;
  tone: "healthy" | "medium" | "low" | "stale";
}

export interface AgySyncedGroupSummary {
  name: string;
  buckets: AgySyncedBucketSummary[];
}

export interface AccountResetBoardSummary {
  total: number;
  readyCount: number;
  coolingCount: number;
  nextRecoveryAt: number | null;
  nextRecoveryName: string | null;
}

const DURATION_UNIT_MS: Record<string, number> = {
  d: 24 * 60 * 60 * 1_000,
  h: 60 * 60 * 1_000,
  m: 60 * 1_000,
  s: 1_000,
};

/**
 * Parses relative duration strings such as "2h30m", "45m", "3d 4h", or "2h27m41s"
 * into milliseconds. Rejects malformed, zero, or >30d durations.
 */
export function parseRelativeDurationMs(raw: string): number | null {
  const trimmed = String(raw ?? "").trim().toLowerCase();
  if (!trimmed) return null;

  const tokenRegex = /(\d+)\s*([dhms])/g;
  let total = 0;
  let lastIndex = 0;
  let matched = false;

  for (const match of trimmed.matchAll(tokenRegex)) {
    const start = match.index ?? 0;
    const between = trimmed.slice(lastIndex, start).trim();
    if (between.length > 0) return null;

    const amount = Number(match[1]);
    const unit = match[2];
    const multiplier = unit ? DURATION_UNIT_MS[unit] : undefined;
    if (!Number.isSafeInteger(amount) || !multiplier) return null;
    total += amount * multiplier;
    if (!Number.isSafeInteger(total) || total > MAX_RELATIVE_DURATION_MS) return null;
    lastIndex = start + match[0].length;
    matched = true;
  }

  if (!matched || trimmed.slice(lastIndex).trim().length > 0) return null;
  return total > 0 ? total : null;
}

export function formatCountdown(remainingMs: number): string {
  if (!Number.isFinite(remainingMs) || remainingMs <= 0) return "now";
  if (remainingMs < 60_000) return "<1m";

  const totalMinutes = Math.ceil(remainingMs / 60_000);
  const days = Math.floor(totalMinutes / (24 * 60));
  const hours = Math.floor((totalMinutes % (24 * 60)) / 60);
  const minutes = totalMinutes % 60;

  if (days > 0) {
    return hours > 0 ? `${days}d ${hours}h` : `${days}d`;
  }
  if (hours > 0) {
    return minutes > 0 ? `${hours}h ${minutes}m` : `${hours}h`;
  }
  return `${minutes}m`;
}

export function formatResetLocalTime(timestampMs: number, nowMs: number): string {
  const date = new Date(timestampMs);
  if (Number.isNaN(date.getTime())) return "";
  const now = new Date(nowMs);
  const hh = String(date.getHours()).padStart(2, "0");
  const mm = String(date.getMinutes()).padStart(2, "0");
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  if (sameDay) return `${hh}:${mm}`;
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${month}-${day} ${hh}:${mm}`;
}

/**
 * Projects `nowMs + durationMs` upward to the next whole minute boundary so
 * minute-precision `datetime-local` inputs never truncate sub-minute durations into the past.
 */
export function projectDurationToMinuteCeil(nowMs: number, durationMs: number): number {
  const target = nowMs + durationMs;
  return Math.ceil(target / 60_000) * 60_000;
}

export function toDateTimeLocalInput(timestampMs: number | null | undefined): string {
  if (typeof timestampMs !== "number" || !Number.isFinite(timestampMs)) return "";
  const date = new Date(timestampMs);
  if (Number.isNaN(date.getTime())) return "";
  const year = String(date.getFullYear()).padStart(4, "0");
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  const hours = String(date.getHours()).padStart(2, "0");
  const minutes = String(date.getMinutes()).padStart(2, "0");
  return `${year}-${month}-${day}T${hours}:${minutes}`;
}

export function parseDateTimeLocalInput(raw: string): number | null {
  const trimmed = String(raw ?? "").trim();
  if (!trimmed) return null;
  const match = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})$/.exec(trimmed);
  if (!match) return null;
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const hour = Number(match[4]);
  const minute = Number(match[5]);
  const date = new Date(year, month - 1, day, hour, minute, 0, 0);
  if (
    Number.isNaN(date.getTime()) ||
    date.getFullYear() !== year ||
    date.getMonth() !== month - 1 ||
    date.getDate() !== day ||
    date.getHours() !== hour ||
    date.getMinutes() !== minute
  ) {
    return null;
  }
  const ts = date.getTime();
  return ts >= 0 ? ts : null;
}

export function providerDisplayLabel(provider: string): string {
  const normalized = String(provider ?? "").trim().toLowerCase();
  const preset = ACCOUNT_RESET_PROVIDERS.find((item) => item.id === normalized);
  if (preset) return preset.label;
  return normalized ? normalized : "Other";
}

export function recordMatchesActiveAgyEmail(
  record: Pick<AccountResetRecord, "provider" | "accountEmail" | "name">,
  activeAgyEmail?: string | null,
): boolean {
  const active = String(activeAgyEmail ?? "").trim().toLowerCase();
  if (!active) return false;
  if (String(record.provider ?? "").trim().toLowerCase() !== "agy") return false;
  const explicitEmail = String(record.accountEmail ?? "").trim().toLowerCase();
  if (explicitEmail) return explicitEmail === active;
  return String(record.name ?? "").trim().toLowerCase() === active;
}

export function evaluateWindowState(
  resetAt: number | null,
  exhausted: boolean,
  nowMs: number,
): AccountResetWindowState {
  const validResetAt =
    typeof resetAt === "number" && Number.isFinite(resetAt) && resetAt >= 0 ? resetAt : null;

  if (exhausted) {
    if (validResetAt === null) {
      return { kind: "cooling", resetAt: null, remainingMs: null, exhausted: true };
    }
    if (nowMs < validResetAt) {
      return {
        kind: "cooling",
        resetAt: validResetAt,
        remainingMs: validResetAt - nowMs,
        exhausted: true,
      };
    }
    return { kind: "reset_elapsed", resetAt: validResetAt, remainingMs: 0, exhausted: true };
  }

  if (validResetAt !== null) {
    if (nowMs < validResetAt) {
      return {
        kind: "tracking",
        resetAt: validResetAt,
        remainingMs: validResetAt - nowMs,
        exhausted: false,
      };
    }
    return { kind: "reset_elapsed", resetAt: validResetAt, remainingMs: 0, exhausted: false };
  }

  return { kind: "idle", resetAt: null, remainingMs: null, exhausted: false };
}

export function summarizeAgyQuotaGroups(
  snapshot: AgyUsageQuotaSnapshot | null | undefined,
  nowMs: number,
): AgySyncedGroupSummary[] {
  const normalized = normalizeAgyUsageQuotaSnapshot(snapshot);
  if (!normalized) return [];
  const groups: AgySyncedGroupSummary[] = [];
  for (const group of normalized.groups) {
    const buckets: AgySyncedBucketSummary[] = [];
    for (const bucket of group.buckets) {
      if (bucket.window !== "5h" && bucket.window !== "weekly") continue;
      const parsedMs = bucket.resetTime ? Date.parse(bucket.resetTime) : Number.NaN;
      const resetTimeMs = Number.isFinite(parsedMs) ? parsedMs : null;
      const resetElapsed = resetTimeMs !== null && nowMs >= resetTimeMs;
      const percent = Math.min(100, Math.max(0, Math.round(bucket.remainingPercent)));
      const tone: AgySyncedBucketSummary["tone"] = resetElapsed
        ? "stale"
        : percent < 20
          ? "low"
          : percent < 50
            ? "medium"
            : "healthy";
      buckets.push({
        id: bucket.id,
        window: bucket.window,
        percent,
        resetTimeMs,
        resetElapsed,
        tone,
      });
    }
    if (buckets.length > 0) {
      groups.push({ name: group.name, buckets });
    }
  }
  return groups;
}

export function evaluateAccountResetRecord(
  record: AccountResetRecord,
  nowMs: number,
  activeAgyEmail?: string | null,
): EvaluatedAccountReset {
  const fiveHour = evaluateWindowState(record.fiveHourResetAt, record.fiveHourExhausted, nowMs);
  const weekly = evaluateWindowState(record.weeklyResetAt, record.weeklyExhausted, nowMs);

  let overall: AccountResetOverallStatus;
  let sortGroup: 0 | 1 | 2;
  let blockingResetAt: number | null;

  if (weekly.kind === "cooling") {
    overall = "weekly_cooling";
    sortGroup = 2;
    blockingResetAt = weekly.resetAt;
  } else if (fiveHour.kind === "cooling") {
    overall = "five_hour_cooling";
    sortGroup = 1;
    blockingResetAt = fiveHour.resetAt;
  } else if (weekly.exhausted || fiveHour.exhausted) {
    overall = "reset_ready";
    sortGroup = 0;
    blockingResetAt = null;
  } else {
    overall = "available";
    sortGroup = 0;
    blockingResetAt = null;
  }

  return {
    record,
    overall,
    sortGroup,
    blockingResetAt,
    fiveHour,
    weekly,
    isActiveAgy: recordMatchesActiveAgyEmail(record, activeAgyEmail),
    agyGroups: summarizeAgyQuotaGroups(record.agyQuota, nowMs),
  };
}

export function sortAccountResetItems(
  records: AccountResetRecord[],
  nowMs: number,
  activeAgyEmail?: string | null,
): EvaluatedAccountReset[] {
  const evaluated = records.map((record) =>
    evaluateAccountResetRecord(record, nowMs, activeAgyEmail),
  );
  evaluated.sort((a, b) => {
    if (a.sortGroup !== b.sortGroup) return a.sortGroup - b.sortGroup;

    if (a.sortGroup === 0) {
      const aReset = a.overall === "reset_ready" ? 0 : 1;
      const bReset = b.overall === "reset_ready" ? 0 : 1;
      if (aReset !== bReset) return aReset - bReset;
      if (a.isActiveAgy !== b.isActiveAgy) return a.isActiveAgy ? -1 : 1;
      if (a.record.updatedAt !== b.record.updatedAt) {
        return b.record.updatedAt - a.record.updatedAt;
      }
      return a.record.name.localeCompare(b.record.name);
    }

    const aTs = a.blockingResetAt;
    const bTs = b.blockingResetAt;
    if (aTs !== null && bTs !== null && aTs !== bTs) return aTs - bTs;
    if (aTs !== null && bTs === null) return -1;
    if (aTs === null && bTs !== null) return 1;
    return a.record.name.localeCompare(b.record.name);
  });
  return evaluated;
}

export function summarizeAccountResetBoard(
  items: EvaluatedAccountReset[],
  nowMs: number,
): AccountResetBoardSummary {
  let readyCount = 0;
  let coolingCount = 0;
  let nextRecoveryAt: number | null = null;
  let nextRecoveryName: string | null = null;

  for (const item of items) {
    if (item.sortGroup === 0) {
      readyCount += 1;
    } else {
      coolingCount += 1;
      if (
        item.blockingResetAt !== null &&
        item.blockingResetAt > nowMs &&
        (nextRecoveryAt === null || item.blockingResetAt < nextRecoveryAt)
      ) {
        nextRecoveryAt = item.blockingResetAt;
        nextRecoveryName = item.record.name;
      }
    }
  }

  return {
    total: items.length,
    readyCount,
    coolingCount,
    nextRecoveryAt,
    nextRecoveryName,
  };
}
