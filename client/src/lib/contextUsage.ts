export interface LaneContextUsage {
  used: number;
  size: number | null;
  model?: string | null;
}

export type ContextUsageTone = "normal" | "warn" | "danger";

export interface FormattedContextUsageBadge {
  used: number;
  size: number | null;
  model: string | null;
  percent: number | null;
  barWidth: number | null;
  tone: ContextUsageTone;
  label: string;
  compactLabel: string;
  tooltip: string;
}

function parsePositiveNumber(raw: unknown): number | null {
  if (typeof raw === "number") {
    if (!Number.isFinite(raw)) return null;
    const floored = Math.floor(raw);
    return floored > 0 ? floored : null;
  }
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (!trimmed) return null;
    const parsed = Number(trimmed);
    if (!Number.isFinite(parsed)) return null;
    const floored = Math.floor(parsed);
    return floored > 0 ? floored : null;
  }
  return null;
}

export function normalizeLaneContextUsage(raw: unknown): LaneContextUsage | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const used = parsePositiveNumber(obj.used ?? obj.contextUsed ?? obj.context_used);
  if (used === null) return null;
  const size = parsePositiveNumber(obj.size ?? obj.contextSize ?? obj.context_size);
  const rawModel = obj.model ?? obj.lastModel ?? obj.last_model;
  const model = typeof rawModel === "string" && rawModel.trim() ? rawModel.trim() : null;
  return {
    used,
    size,
    ...(model ? { model } : {}),
  };
}

export function formatContextTokens(tokens: number): string {
  if (!Number.isFinite(tokens) || tokens <= 0) return "0";
  if (tokens < 1_000) return String(Math.round(tokens));
  if (tokens < 100_000) {
    return `${(tokens / 1_000).toFixed(1).replace(/\.0$/, "")}k`;
  }
  if (tokens < 1_000_000) {
    return `${Math.round(tokens / 1_000)}k`;
  }
  return `${(tokens / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
}

export function formatContextUsageBadge(
  raw: LaneContextUsage | null | undefined,
): FormattedContextUsageBadge | null {
  const usage = normalizeLaneContextUsage(raw);
  if (!usage) return null;

  const model = usage.model?.trim() || null;
  const usedText = formatContextTokens(usage.used);
  if (usage.size !== null && usage.size > 0) {
    const rawPercent = Math.round((usage.used / usage.size) * 100);
    const percent = Math.max(0, rawPercent);
    const barWidth = Math.min(100, percent);
    const tone: ContextUsageTone =
      percent >= 85 ? "danger" : percent >= 70 ? "warn" : "normal";
    const sizeText = formatContextTokens(usage.size);
    const modelSuffix = model ? ` · ${model}` : "";
    return {
      used: usage.used,
      size: usage.size,
      model,
      percent,
      barWidth,
      tone,
      label: `${usedText} / ${sizeText} · ${percent}%`,
      compactLabel: `${usedText}/${sizeText} (${percent}%)`,
      tooltip: `Context: ${usage.used.toLocaleString()} / ${usage.size.toLocaleString()} tokens (${percent}%)${modelSuffix}`,
    };
  }

  const modelSuffix = model ? ` · ${model}` : "";
  return {
    used: usage.used,
    size: null,
    model,
    percent: null,
    barWidth: null,
    tone: "normal",
    label: `${usedText} ctx`,
    compactLabel: `${usedText} ctx`,
    tooltip: `Context used: ${usage.used.toLocaleString()} tokens${modelSuffix}`,
  };
}
