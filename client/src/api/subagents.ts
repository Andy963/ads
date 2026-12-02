import type { SubagentTranscriptMode } from "../app/controllerTypes";

export type SubagentSessionRecord = {
  childSessionId: string;
  subagentId: string;
  authUserId: string;
  sessionId: string;
  parentNamespace: string;
  parentChatSessionId: string;
  parentLogicalHistoryKey: string;
  parentLaneGeneration: number;
  parentClientMessageId: string;
  childHistoryKey: string;
  role: string;
  title: string;
  prompt: string;
  runtimeId?: string;
  modelId?: string;
  reasoningEffort?: string;
  readOnly: boolean;
  transcriptMode: SubagentTranscriptMode;
  status: string;
  summary?: string;
  output?: string;
  startedAt: number;
  completedAt?: number;
  elapsedMs?: number;
  revision: number;
  updatedAt: number;
};

export type SubagentHistoryEntry = {
  role: string;
  text: string;
  ts?: number;
  kind?: string;
};

export type SubagentDetailResponse = {
  session: SubagentSessionRecord;
  inFlight: boolean;
  latestSeq: number;
  history: SubagentHistoryEntry[];
  events: Array<Record<string, unknown>>;
  hasMore: boolean;
  truncated: boolean;
  deltaSnapshot?: Record<string, unknown>;
  commandSnapshot?: Record<string, unknown>;
};

export type SubagentListResponse = {
  sessions: SubagentSessionRecord[];
};

async function readJsonOrThrow<T>(response: Response, fallbackMessage: string): Promise<T> {
  const payload = await response.json().catch(() => ({})) as T & { error?: string };
  if (!response.ok) {
    const message = typeof payload?.error === "string" && payload.error.trim()
      ? payload.error.trim()
      : `${fallbackMessage} (${response.status})`;
    throw new Error(message);
  }
  return payload;
}

export async function fetchSubagentSessions(
  sessionId: string,
  options?: { parentChatSessionId?: string; limit?: number; signal?: AbortSignal },
): Promise<SubagentListResponse> {
  const params = new URLSearchParams({ sessionId });
  if (options?.parentChatSessionId?.trim()) {
    params.set("parentChatSessionId", options.parentChatSessionId.trim());
  }
  if (typeof options?.limit === "number" && Number.isFinite(options.limit) && options.limit > 0) {
    params.set("limit", String(Math.floor(options.limit)));
  }
  const response = await fetch(`/api/subagents?${params.toString()}`, {
    credentials: "include",
    signal: options?.signal,
  });
  const payload = await readJsonOrThrow<Partial<SubagentListResponse>>(
    response,
    "Failed to load subagent sessions",
  );
  return {
    sessions: Array.isArray(payload.sessions) ? payload.sessions : [],
  };
}

export async function fetchSubagentDetail(
  sessionId: string,
  childSessionId: string,
  options?: { afterSeq?: number; limit?: number; signal?: AbortSignal },
): Promise<SubagentDetailResponse> {
  const params = new URLSearchParams({ sessionId });
  if (typeof options?.afterSeq === "number" && Number.isFinite(options.afterSeq) && options.afterSeq >= 0) {
    params.set("afterSeq", String(Math.floor(options.afterSeq)));
  }
  if (typeof options?.limit === "number" && Number.isFinite(options.limit) && options.limit > 0) {
    params.set("limit", String(Math.floor(options.limit)));
  }
  const response = await fetch(
    `/api/subagents/${encodeURIComponent(childSessionId)}?${params.toString()}`,
    {
      credentials: "include",
      signal: options?.signal,
    },
  );
  const payload = await readJsonOrThrow<Partial<SubagentDetailResponse>>(
    response,
    "Failed to load subagent conversation",
  );
  if (!payload.session) {
    throw new Error("Subagent session payload missing");
  }
  return {
    session: payload.session,
    inFlight: Boolean(payload.inFlight),
    latestSeq: typeof payload.latestSeq === "number" && Number.isFinite(payload.latestSeq) ? payload.latestSeq : 0,
    history: Array.isArray(payload.history) ? payload.history : [],
    events: Array.isArray(payload.events) ? payload.events : [],
    hasMore: Boolean(payload.hasMore),
    truncated: Boolean(payload.truncated),
    ...(payload.deltaSnapshot && typeof payload.deltaSnapshot === "object"
      ? { deltaSnapshot: payload.deltaSnapshot }
      : {}),
    ...(payload.commandSnapshot && typeof payload.commandSnapshot === "object"
      ? { commandSnapshot: payload.commandSnapshot }
      : {}),
  };
}
