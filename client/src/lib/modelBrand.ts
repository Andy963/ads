export type ModelBrand =
  | "antigravity"
  | "openai"
  | "anthropic"
  | "google"
  | "deepseek"
  | "generic";

export interface ResolveModelBrandInput {
  agentId?: string | null;
  provider?: string | null;
  modelId?: string | null;
  displayName?: string | null;
}

const OPENAI_MODEL_RE = /(?:^|[\s/_-])(?:gpt|o1|o3|o4|chatgpt|codex)(?:$|[\s/_.-])/i;

function normalize(value?: string | null): string {
  return String(value ?? "").trim().toLowerCase();
}

function matchProviderBrand(raw: string): ModelBrand | null {
  if (!raw) return null;
  if (raw === "agy" || raw.startsWith("agy:") || raw.includes("antigravity")) {
    return "antigravity";
  }
  if (raw.includes("openai") || raw.includes("codex") || raw.includes("chatgpt")) {
    return "openai";
  }
  if (raw.includes("anthropic") || raw.includes("claude")) {
    return "anthropic";
  }
  if (raw.includes("google") || raw.includes("gemini")) {
    return "google";
  }
  if (raw.includes("deepseek")) {
    return "deepseek";
  }
  return null;
}

function matchModelBrand(raw: string): ModelBrand | null {
  if (!raw) return null;
  if (raw.includes("antigravity")) return "antigravity";
  if (raw.includes("claude")) return "anthropic";
  if (raw.includes("gemini")) return "google";
  if (raw.includes("deepseek")) return "deepseek";
  if (OPENAI_MODEL_RE.test(raw)) return "openai";
  return null;
}

export function resolveModelBrand(input: ResolveModelBrandInput): ModelBrand {
  const agentId = normalize(input.agentId);
  if (agentId === "agy" || agentId.startsWith("agy:")) return "antigravity";
  if (agentId === "codex" || agentId.startsWith("codex:")) return "openai";
  if (agentId === "claude" || agentId.startsWith("claude:")) return "anthropic";
  if (agentId === "gemini" || agentId.startsWith("gemini:")) return "google";

  const fromProvider = matchProviderBrand(normalize(input.provider));
  if (fromProvider) return fromProvider;

  const fromModelId = matchModelBrand(normalize(input.modelId));
  if (fromModelId) return fromModelId;

  const fromDisplayName = matchModelBrand(normalize(input.displayName));
  if (fromDisplayName) return fromDisplayName;

  return "generic";
}
