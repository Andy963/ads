import type {
  AgyUsageQuotaBucket,
  AgyUsageQuotaGroup,
  AgyUsageQuotaSnapshot,
} from "../api/types";

export type ComposerQuotaTone = "healthy" | "medium" | "low" | "stale";

export interface ComposerQuotaWindowState {
  percent: number;
  resetTime: string | null;
  resetTimeMs: number | null;
  stale: boolean;
  tone: ComposerQuotaTone;
}

export interface ComposerQuotaBarsState {
  groupName: string;
  queriedAt: number;
  fiveHour: ComposerQuotaWindowState | null;
  weekly: ComposerQuotaWindowState | null;
  hasActiveFutureReset: boolean;
  tooltip: string;
}

export interface QuotaAgentLike {
  id: string;
  usageQuota?: AgyUsageQuotaSnapshot | null;
}

const TONE_COLORS: Record<ComposerQuotaTone, string> = {
  healthy: "#34c759",
  medium: "#ff9f0a",
  low: "#ff3b30",
  stale: "rgba(148, 163, 184, 0.5)",
};

export function isAgyAgentId(agentId?: string | null): boolean {
  const normalized = String(agentId ?? "").trim().toLowerCase();
  return normalized === "agy" || normalized.startsWith("agy:");
}

function parseFiniteNumber(raw: unknown): number | null {
  if (typeof raw === "number") {
    return Number.isFinite(raw) ? raw : null;
  }
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (!trimmed) return null;
    const parsed = Number(trimmed);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

function clampPercent(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.min(100, Math.max(0, Math.round(value)));
}

function clampFraction(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.min(1, Math.max(0, value));
}

function normalizeResetTime(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const parsed = Date.parse(trimmed);
  // Antigravity emits 1970-01-01T00:00:00Z (0 ms) as a sentinel for unused buckets.
  if (Number.isFinite(parsed) && parsed <= 0) return null;
  return trimmed;
}

function normalizeQuotaBucket(raw: unknown): AgyUsageQuotaBucket | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const windowRaw = String(obj.window ?? "").trim().toLowerCase();
  if (windowRaw !== "5h" && windowRaw !== "weekly") return null;

  const rawFraction = parseFiniteNumber(obj.remainingFraction ?? obj.remaining_fraction);
  const rawPercent = parseFiniteNumber(obj.remainingPercent ?? obj.remaining_percent);
  const remainingFraction =
    rawFraction !== null
      ? clampFraction(rawFraction)
      : rawPercent !== null
        ? clampFraction(rawPercent / 100)
        : 0;
  const remainingPercent =
    rawPercent !== null
      ? clampPercent(rawPercent)
      : clampPercent(remainingFraction * 100);

  const resetTime = normalizeResetTime(obj.resetTime ?? obj.reset_time);
  const id = String(obj.id ?? "").trim() || windowRaw;
  const name = String(obj.name ?? "").trim() || (windowRaw === "5h" ? "Five Hour Limit Remaining" : "Weekly Limit Remaining");

  return {
    id,
    name,
    window: windowRaw,
    remainingFraction,
    remainingPercent,
    resetTime,
  };
}

export function normalizeAgyUsageQuotaSnapshot(raw: unknown): AgyUsageQuotaSnapshot | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const rawGroups = obj.groups;
  if (!Array.isArray(rawGroups)) return null;

  const groups: AgyUsageQuotaGroup[] = [];
  for (const entry of rawGroups) {
    if (!entry || typeof entry !== "object") continue;
    const g = entry as Record<string, unknown>;
    const name = String(g.name ?? "").trim();
    if (!name) continue;
    const rawBuckets = g.buckets;
    if (!Array.isArray(rawBuckets)) continue;
    const buckets = rawBuckets
      .map(normalizeQuotaBucket)
      .filter((bucket): bucket is AgyUsageQuotaBucket => bucket !== null);
    if (buckets.length === 0) continue;
    const description =
      typeof g.description === "string" && g.description.trim() ? g.description.trim() : null;
    groups.push({
      name,
      ...(description ? { description } : {}),
      buckets,
    });
  }

  if (groups.length === 0) return null;
  const queriedAtRaw = parseFiniteNumber(obj.queriedAt ?? obj.queried_at);
  const queriedAt = queriedAtRaw !== null && queriedAtRaw >= 0 ? queriedAtRaw : 0;
  return { groups, queriedAt };
}

function stripAgyPrefix(raw?: string | null): string {
  const trimmed = String(raw ?? "").trim();
  if (trimmed.toLowerCase().startsWith("agy:")) {
    return trimmed.slice(4).trim().toLowerCase();
  }
  return trimmed.toLowerCase();
}

function usageGroupMatchesModel(group: AgyUsageQuotaGroup, modelLower: string): boolean {
  if (!modelLower) return false;
  const nameLower = group.name.toLowerCase();
  const descLower = String(group.description ?? "").toLowerCase();
  const combined = `${nameLower} ${descLower}`;
  if (modelLower.includes("claude")) {
    return combined.includes("claude");
  }
  if (modelLower.includes("gemini")) {
    return combined.includes("gemini");
  }
  if (modelLower.includes("gpt") || modelLower.includes("openai") || modelLower.includes("codex")) {
    return combined.includes("gpt") || combined.includes("openai");
  }
  return (
    (Boolean(nameLower) && modelLower.includes(nameLower)) ||
    (Boolean(modelLower) && nameLower.includes(modelLower))
  );
}

function isBucketExhausted(bucket: AgyUsageQuotaBucket): boolean {
  return bucket.remainingPercent === 0 || bucket.remainingFraction <= 0.001;
}

export function matchAgyUsageQuotaGroup(
  snapshot: AgyUsageQuotaSnapshot | null | undefined,
  modelId?: string | null,
  modelDisplayName?: string | null,
): AgyUsageQuotaGroup | null {
  if (!snapshot || !Array.isArray(snapshot.groups)) return null;
  const validGroups = snapshot.groups.filter(
    (group) =>
      Array.isArray(group.buckets) &&
      group.buckets.some((bucket) => bucket.window === "5h" || bucket.window === "weekly"),
  );
  if (validGroups.length === 0) return null;

  for (const candidate of [stripAgyPrefix(modelId), stripAgyPrefix(modelDisplayName)]) {
    if (!candidate) continue;
    const matched = validGroups.find((group) => usageGroupMatchesModel(group, candidate));
    if (matched) return matched;
  }

  const exhausted = validGroups.find((group) => group.buckets.some(isBucketExhausted));
  return exhausted ?? validGroups[0] ?? null;
}

function parseTimestampMs(raw: string | null | undefined): number | null {
  if (!raw) return null;
  const parsed = Date.parse(raw);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
}

function formatResetTooltipTime(
  resetTime: string | null,
  resetTimeMs: number | null,
  nowMs: number,
): string {
  if (resetTimeMs !== null) {
    const date = new Date(resetTimeMs);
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
  return resetTime ?? "";
}

function buildWindowState(
  bucket: AgyUsageQuotaBucket | undefined,
  nowMs: number,
): ComposerQuotaWindowState | null {
  if (!bucket) return null;
  const percent = clampPercent(bucket.remainingPercent);
  const resetTime = normalizeResetTime(bucket.resetTime);
  const resetTimeMs = parseTimestampMs(resetTime);
  const stale = resetTimeMs !== null && nowMs >= resetTimeMs;
  const tone: ComposerQuotaTone = stale
    ? "stale"
    : percent < 20
      ? "low"
      : percent < 50
        ? "medium"
        : "healthy";
  return {
    percent,
    resetTime,
    resetTimeMs,
    stale,
    tone,
  };
}

function formatWindowTooltip(
  label: string,
  state: ComposerQuotaWindowState,
  nowMs: number,
): string {
  if (state.stale) {
    return `${label} ${state.percent}% (reset elapsed, awaiting refresh)`;
  }
  const resetLabel = formatResetTooltipTime(state.resetTime, state.resetTimeMs, nowMs);
  return resetLabel ? `${label} ${state.percent}% (resets ${resetLabel})` : `${label} ${state.percent}%`;
}

export function resolveComposerQuotaBars(params: {
  activeAgentId?: string | null;
  agents?: QuotaAgentLike[] | null;
  modelId?: string | null;
  modelDisplayName?: string | null;
  nowMs?: number;
}): ComposerQuotaBarsState | null {
  const activeAgentId = String(params.activeAgentId ?? "").trim();
  if (!isAgyAgentId(activeAgentId)) return null;

  const agents = Array.isArray(params.agents) ? params.agents : [];
  const activeLower = activeAgentId.toLowerCase();
  const agyAgent =
    agents.find((agent) => String(agent?.id ?? "").trim().toLowerCase() === activeLower) ??
    agents.find((agent) => isAgyAgentId(agent?.id));
  const snapshot = normalizeAgyUsageQuotaSnapshot(agyAgent?.usageQuota);
  if (!snapshot) return null;

  const group = matchAgyUsageQuotaGroup(snapshot, params.modelId, params.modelDisplayName);
  if (!group) return null;

  const nowMs = typeof params.nowMs === "number" && Number.isFinite(params.nowMs) ? params.nowMs : Date.now();
  const fiveHourBucket = group.buckets.find((bucket) => bucket.window === "5h");
  const weeklyBucket = group.buckets.find((bucket) => bucket.window === "weekly");
  const fiveHour = buildWindowState(fiveHourBucket, nowMs);
  const weekly = buildWindowState(weeklyBucket, nowMs);
  if (!fiveHour && !weekly) return null;

  const hasActiveFutureReset = Boolean(
    (fiveHour && fiveHour.resetTimeMs !== null && !fiveHour.stale) ||
      (weekly && weekly.resetTimeMs !== null && !weekly.stale),
  );
  const parts = [group.name];
  if (fiveHour) parts.push(formatWindowTooltip("5h", fiveHour, nowMs));
  if (weekly) parts.push(formatWindowTooltip("Weekly", weekly, nowMs));

  return {
    groupName: group.name,
    queriedAt: snapshot.queriedAt,
    fiveHour,
    weekly,
    hasActiveFutureReset,
    tooltip: parts.join(" · "),
  };
}

export function buildComposerQuotaBorderStyle(
  state: ComposerQuotaBarsState | null,
): Record<string, string> | undefined {
  if (!state) return undefined;
  return {
    "--quota-5h-pct": state.fiveHour ? `${state.fiveHour.percent}%` : "0%",
    "--quota-5h-color": state.fiveHour ? TONE_COLORS[state.fiveHour.tone] : "transparent",
    "--quota-weekly-pct": state.weekly ? `${state.weekly.percent}%` : "0%",
    "--quota-weekly-color": state.weekly ? TONE_COLORS[state.weekly.tone] : "transparent",
  };
}
