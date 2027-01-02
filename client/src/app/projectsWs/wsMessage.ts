import { toRaw } from "vue";

import { stripStreamingDisconnectNotice } from "../../lib/chat_sync";
import { assistantMessageId, applyAssistantItem, reconcileAssistantItems } from "../assistantItems";
import type { ChatActions } from "../chat";
import { isUnsentTurnRetry } from "../outbox";
import type {
  ChatItem,
  ChatPatch,
  ChatPatchFile,
  LaneStatus,
  ProjectRuntime,
  ProjectTab,
  ResumableSession,
  SubagentCardData,
  SubagentStep,
  SubagentTranscriptMode,
  WorkspaceState,
} from "../controllerTypes";
import {
  normalizeModelId,
  normalizeReasoningEffort,
} from "../../lib/chatPreferences";
import {
  readModelIdPreference,
  readReasoningEffortPreference,
  writeModelPreference,
  writeReasoningEffortPreference,
} from "../../lib/preferencesStore";
import { splitUnifiedDiffByPath } from "../../lib/patchDiff";
import {
  isTurnSemanticOrderNormalized,
  markTurnSemanticOrderNormalized,
  normalizeTurnSemanticOrder,
} from "../../lib/chat_sync";
import {
  isValidAgyVerificationUrl,
  normalizeAgyVerificationChallenge,
} from "../../lib/agyVerification";
import { normalizeAgyUsageQuotaSnapshot } from "../../lib/agyUsageQuota";
import { normalizeLaneContextUsage, type LaneContextUsage } from "../../lib/contextUsage";
import type { AgyUsageQuotaSnapshot } from "../../api/types";
import { isNoActiveTurnNotice, isUserAbortFailure, upsertTurnFailureCard } from "../../lib/turnFailure";
import type { ExecuteBlockUpdate } from "../chatExecute";
import { normalizeLaneId } from "../../lib/laneIds";

import { isReconnectNotice } from "./reconnectNotice";
import { WIRE_ACOPILOT_SESSION_ID } from "../../lib/laneWire";
import {
  parseTurnOutcome,
  parseTurnTimingFromHistoryKind,
  type TurnTiming,
  type TurnTimingStatus,
} from "../../lib/workDuration";

type Ref<T> = { value: T };

const HISTORY_EXECUTE_PREVIEW_LINES = 3;
const THREAD_RESUMED_NOTICE = "已恢复后端上下文线程。";
const HISTORY_INJECTION_NOTICE = "没有可复用的原生会话，下一轮发送时会注入最近聊天历史来延续上下文。";
const HISTORY_INJECTION_RESET_MARKER = "下一轮将注入聊天历史继续上下文";
const CONTEXT_INJECTION_STATUS_TTL_MS = 6000;

function isHistoryInjectionWarning(value: string | null | undefined): boolean {
  const text = String(value ?? "").trim();
  if (!text) return false;
  return text === HISTORY_INJECTION_NOTICE || text.includes(HISTORY_INJECTION_RESET_MARKER);
}

function formatQuotaLocalTime(timestampMs: number): string {
  const date = new Date(timestampMs);
  if (Number.isNaN(date.getTime())) return "";
  const now = new Date();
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

// The Actions lane runs every Reviewer job on a fresh message list, so these
// interactive-chat restoration notices describe state that lane never uses.
const CONTEXT_RESTORE_STATUS_MESSAGES = new Set([
  THREAD_RESUMED_NOTICE,
  "后端线程未直接恢复；下一轮发送时会注入最近聊天历史来延续上下文。",
]);
const TRANSIENT_RETRY_NOTICE_ID = "transient-retry-notice";
const BACKEND_WAITING_STATUS_MESSAGES = new Set([
  "上一轮仍在执行，正在等待后端结果。",
  "上一轮仍在执行，正在等待后端结果…",
]);
const SELECTION_NOTICE_PATTERNS = [
  /^已切换到代理:\s*.+$/,
  /^模型已从.+切换到.+，已启动新会话线程。?$/,
  /^模型已切换到.+，已启动新会话线程。?$/,
];

function isExecuteHistoryKind(kind: string): boolean {
  return kind === "execute" || kind === "action_execute";
}

function normalizeWirePrimitive(value: unknown): string {
  if (typeof value === "string") return value;
  if (typeof value === "number" && Number.isFinite(value)) return String(value);
  return "";
}

function normalizeWireText(value: unknown): string {
  const primitive = normalizeWirePrimitive(value);
  if (primitive) return primitive;
  if (!value || typeof value !== "object" || Array.isArray(value)) return "";

  const record = value as Record<string, unknown>;
  for (const key of ["text", "content", "output"]) {
    const nested = normalizeWirePrimitive(record[key]);
    if (nested) return nested;
  }
  return "";
}

function firstWireText(...values: unknown[]): string {
  for (const value of values) {
    const text = normalizeWireText(value);
    if (text) return text;
  }
  return "";
}

function normalizeWireCommand(value: unknown): string {
  const primitive = normalizeWirePrimitive(value);
  if (primitive) return primitive;
  if (!value || typeof value !== "object" || Array.isArray(value)) return "";

  const record = value as Record<string, unknown>;
  return normalizeWirePrimitive(record.command ?? record.commandLine ?? record.text);
}

function stripSelectionChangeNotices(content: string): string {
  return normalizeWireText(content)
    .split("\n")
    .filter((line) => !SELECTION_NOTICE_PATTERNS.some((pattern) => pattern.test(line.trim())))
    .join("\n")
    .trim();
}

function decodeHistoryKindValue(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return "";
  }
}

function parseExecutionFromHistoryKind(kind: string): ChatItem["execution"] | undefined {
  const marker = ";prompt_meta:";
  const markerIndex = kind.indexOf(marker);
  if (markerIndex < 0) return undefined;
  const raw = kind.slice(markerIndex + marker.length);
  const execution: NonNullable<ChatItem["execution"]> = {};
  for (const part of raw.split(",")) {
    const [keyRaw, valueRaw = ""] = part.split("=");
    const key = String(keyRaw ?? "").trim();
    const value = decodeHistoryKindValue(valueRaw).trim();
    if (!key || !value) continue;
    if (key === "agent") execution.agentId = value;
    else if (key === "model") execution.model = value;
    else if (key === "effort") execution.modelReasoningEffort = value;
    else if (key === "eff_agent") execution.effectiveAgentId = value;
    else if (key === "eff_model") execution.effectiveModel = value;
    else if (key === "eff_effort") execution.effectiveModelReasoningEffort = value;
  }
  return Object.keys(execution).length > 0 ? execution : undefined;
}

function parseClientMessageIdFromHistoryKind(kind: string): string {
  const prefix = "client_message_id:";
  if (!kind.startsWith(prefix)) return "";
  const tail = kind.slice(prefix.length);
  const separator = tail.indexOf(";");
  return (separator >= 0 ? tail.slice(0, separator) : tail).trim();
}

function isSystemOriginHistoryKind(kind: string): boolean {
  return promptOriginFromHistoryKind(kind) === "system";
}

function promptOriginFromHistoryKind(kind: string): "system" | "agent" | "" {
  const marker = ";prompt_meta:";
  const markerIndex = kind.indexOf(marker);
  if (markerIndex < 0) return "";
  for (const part of kind.slice(markerIndex + marker.length).split(",")) {
    const [keyRaw, valueRaw = ""] = part.split("=");
    if (String(keyRaw ?? "").trim() !== "origin") continue;
    const origin = decodeHistoryKindValue(valueRaw).trim();
    return origin === "system" || origin === "agent" ? origin : "";
  }
  return "";
}

function normalizeSubagentStatus(raw: unknown): SubagentCardData["status"] {
  const value = String(raw ?? "").trim().toLowerCase();
  if (value === "running" || value === "in_progress" || value === "pending") {
    return "running";
  }
  if (value === "completed" || value === "done" || value === "ok" || value === "pass" || value === "succeeded") {
    return "completed";
  }
  if (value === "cancelled" || value === "canceled") {
    return "cancelled";
  }
  return "failed";
}

function normalizeSubagentTranscriptMode(raw: unknown): SubagentTranscriptMode | undefined {
  const mode = String(raw ?? "").trim().toLowerCase();
  if (mode === "full_stream" || mode === "acp_bridged" || mode === "upstream_snapshot") {
    return mode;
  }
  return undefined;
}

function subagentCardItemId(subagent: SubagentCardData): string {
  const childSessionId = String(subagent.childSessionId ?? "").trim();
  return childSessionId ? `subagent:${childSessionId}` : `subagent:${subagent.id}`;
}

function parseSubagentCardData(raw: unknown, revision?: number): SubagentCardData | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  const id = String(obj.id ?? "").trim();
  if (!id) return null;
  const childSessionId = typeof obj.childSessionId === "string" && obj.childSessionId.trim()
    ? obj.childSessionId.trim()
    : undefined;
  const role = String(obj.role ?? "subagent").trim() || "subagent";
  const title = String(obj.title ?? "Subagent").trim() || "Subagent";
  const status = normalizeSubagentStatus(obj.status);
  const prompt = typeof obj.prompt === "string" && obj.prompt.trim() ? obj.prompt.trim() : undefined;
  const startedAt = typeof obj.startedAt === "number" && Number.isFinite(obj.startedAt) ? obj.startedAt : undefined;
  const completedAt = typeof obj.completedAt === "number" && Number.isFinite(obj.completedAt) ? obj.completedAt : undefined;
  const elapsedMs = typeof obj.elapsedMs === "number" && Number.isFinite(obj.elapsedMs) ? obj.elapsedMs : undefined;
  const runtimeId = typeof obj.runtimeId === "string" && obj.runtimeId.trim() ? obj.runtimeId.trim() : undefined;
  const modelId = typeof obj.modelId === "string" && obj.modelId.trim() ? obj.modelId.trim() : undefined;
  const reasoningEffort = typeof obj.reasoningEffort === "string" && obj.reasoningEffort.trim()
    ? obj.reasoningEffort.trim()
    : undefined;
  const readOnly = typeof obj.readOnly === "boolean" ? obj.readOnly : undefined;
  const transcriptMode = normalizeSubagentTranscriptMode(obj.transcriptMode);
  const summary = typeof obj.summary === "string" && obj.summary.trim() ? obj.summary.trim() : undefined;
  const output = typeof obj.output === "string" && obj.output.trim() ? obj.output.trim() : undefined;

  const steps: SubagentStep[] = Array.isArray(obj.steps)
    ? obj.steps
        .filter((s): s is Record<string, unknown> => Boolean(s) && typeof s === "object" && !Array.isArray(s))
        .map((s) => {
          const stepStatus = String(s.status ?? "completed").trim().toLowerCase();
          return {
            id: String(s.id ?? "").trim() || `step-${Math.random().toString(16).slice(2)}`,
            kind: String(s.kind ?? "tool").trim() || "tool",
            title: String(s.title ?? "Step").trim() || "Step",
            status: (stepStatus === "running" || stepStatus === "failed" ? stepStatus : "completed") as SubagentStep["status"],
            ...(typeof s.detail === "string" && s.detail.trim() ? { detail: s.detail.trim() } : {}),
            ...(typeof s.output === "string" && s.output.trim() ? { output: s.output } : {}),
            ...(typeof s.exitCode === "number" && Number.isFinite(s.exitCode) ? { exitCode: s.exitCode } : {}),
            ...(typeof s.startedAt === "number" && Number.isFinite(s.startedAt) ? { startedAt: s.startedAt } : {}),
            ...(typeof s.completedAt === "number" && Number.isFinite(s.completedAt) ? { completedAt: s.completedAt } : {}),
          };
        })
    : [];

  const rawStepCount =
    typeof obj.stepCount === "number" && Number.isFinite(obj.stepCount) && obj.stepCount >= 0
      ? Math.floor(obj.stepCount)
      : undefined;
  const stepCount = rawStepCount !== undefined ? Math.max(rawStepCount, steps.length) : undefined;

  return {
    id,
    ...(childSessionId ? { childSessionId } : {}),
    role,
    title,
    status,
    ...(prompt !== undefined ? { prompt } : {}),
    ...(startedAt !== undefined ? { startedAt } : {}),
    ...(completedAt !== undefined ? { completedAt } : {}),
    ...(elapsedMs !== undefined ? { elapsedMs } : {}),
    ...(runtimeId !== undefined ? { runtimeId } : {}),
    ...(modelId !== undefined ? { modelId } : {}),
    ...(reasoningEffort ? { reasoningEffort } : {}),
    ...(readOnly !== undefined ? { readOnly } : {}),
    ...(transcriptMode ? { transcriptMode } : {}),
    ...(summary !== undefined ? { summary } : {}),
    ...(output !== undefined ? { output } : {}),
    steps,
    ...(stepCount !== undefined ? { stepCount } : {}),
    ...(typeof revision === "number" && Number.isFinite(revision) ? { revision } : {}),
  };
}

function subagentCardFromHistory(kind: string, text: string, ts?: number): ChatItem | null {
  if (!kind.startsWith("subagent:")) return null;
  try {
    const parsed = JSON.parse(text);
    const subagent = parseSubagentCardData(parsed);
    if (!subagent) return null;
    return {
      id: subagentCardItemId(subagent),
      role: "system",
      kind: "subagent",
      content: subagent.summary ?? subagent.title,
      streaming: subagent.status === "running",
      subagent,
      ts: ts ?? subagent.completedAt ?? subagent.startedAt,
    };
  } catch {
    return null;
  }
}

function agentHandoffFromHistory(kind: string, text: string, messageId: string): ChatItem | null {
  if (promptOriginFromHistoryKind(kind) !== "agent") return null;
  return {
    id: messageId.includes("-") ? messageId : `h-agent-${messageId}`,
    role: "system",
    kind: "agent_handoff",
    content: text,
    agentHandoff: {
      messageId,
      status: "unknown",
      fromLane: "actions",
      fromRole: "reviewer",
      toLane: "acopilot",
      toRole: "acopilot",
    },
  };
}

function parseFileChangeHistory(text: string): ChatPatchFile[] {
  return String(text ?? "")
    .replace(/\r\n/g, "\n")
    .split("\n")
    .slice(1)
    .map((line) => {
      const separator = line.indexOf("] ");
      if (!line.startsWith("[") || separator < 0) return null;
      const path = line.slice(separator + 2).trim();
      if (!path) return null;
      const kind = line.slice(1, separator).trim() || "modify";
      return { path, added: null, removed: null, kind };
    })
    .filter((file): file is ChatPatchFile & { kind: string } => file !== null);
}

function contextModeNotice(contextMode: string): string {
  if (contextMode === "thread_resumed") return THREAD_RESUMED_NOTICE;
  if (contextMode === "history_injection") return HISTORY_INJECTION_NOTICE;
  return "";
}

function replayedLaneStatus(kind: string, content: string): LaneStatus | null {
  if (kind === "error") {
    if (content.includes("codex app-server closed unexpectedly")) {
      return null;
    }
    return { kind: "error", message: content };
  }
  if (kind !== "status") {
    return null;
  }
  if (content.startsWith("当前工作目录:") || content.startsWith("已切换到:")) {
    return { kind: "info", message: content };
  }
  return null;
}

function isLegacyReviewInspectionStep(role: string, kind: string, text: string): boolean {
  return role === "status"
    && (kind === "action_step" || kind.startsWith("action_step:"))
    && text.startsWith("Reviewer step:");
}

function isIntermediateAssistantHistoryKind(kind: string): boolean {
  return kind.trim().startsWith("assistant_phase:");
}

function parseAssistantHistoryIdentity(kind: string): { turnId: string; itemId: string } | null {
  const trimmed = kind.trim();
  const prefix = trimmed.startsWith("assistant_phase:")
    ? "assistant_phase:"
    : trimmed.startsWith("assistant_item:")
      ? "assistant_item:"
      : "";
  if (!prefix) return null;
  const raw = trimmed.slice(prefix.length).trim();
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw);
    if (
      Array.isArray(parsed) &&
      parsed.length === 2 &&
      typeof parsed[0] === "string" &&
      typeof parsed[1] === "string"
    ) {
      const turnId = parsed[0].trim();
      const itemId = parsed[1].trim();
      if (turnId && itemId) return { turnId, itemId };
    }
  } catch {
    // ignore malformed assistant history kind
  }
  return null;
}

function hasTerminalHistoryTail(items: unknown[]): boolean {
  for (let idx = items.length - 1; idx >= 0; idx--) {
    const entry = items[idx];
    if (!entry || typeof entry !== "object" || Array.isArray(entry)) continue;
    const rec = entry as Record<string, unknown>;
    const role = String(rec.role ?? "");
    const kind = String(rec.kind ?? "");
    const text = normalizeWireText(rec.text).trim();
    if (!text) continue;
    if (role === "status" && kind === "status" && !replayedLaneStatus(kind, text)) {
      continue;
    }
    if ((role === "ai" || role === "assistant") && isIntermediateAssistantHistoryKind(kind)) {
      return false;
    }
    return role === "ai" || role === "assistant" || (role === "status" && (isExecuteHistoryKind(kind) || kind === "error" || kind === "pr_delivery" || kind.startsWith("pr_delivery:") || Boolean(replayedLaneStatus(kind, text))));
  }
  return false;
}

function collectCompletedClientMessageIdsFromHistoryItems(items: unknown[]): Set<string> {
  const completed = new Set<string>();
  let currentClientMessageId = "";
  for (const item of items) {
    if (!item || typeof item !== "object" || Array.isArray(item)) continue;
    const entry = item as { role?: unknown; kind?: unknown };
    const role = String(entry.role ?? "");
    const kind = String(entry.kind ?? "").trim();
    if (role === "user") {
      currentClientMessageId = parseClientMessageIdFromHistoryKind(kind);
      continue;
    }
    if (!currentClientMessageId) continue;
    const isTerminalAssistant =
      (role === "ai" || role === "assistant") && !isIntermediateAssistantHistoryKind(kind);
    if (isTerminalAssistant || (role === "status" && (kind === "error" || isExecuteHistoryKind(kind)))) {
      completed.add(currentClientMessageId);
      currentClientMessageId = "";
    }
  }
  return completed;
}

function hasCommittedUserBubble(rt: ProjectRuntime, clientMessageId: string): boolean {
  if (!clientMessageId) return false;
  return rt.messages.value.some((message) => message.id === clientMessageId && message.role === "user");
}

// A freshly sent prompt already renders as a user bubble, so rebuilding a queue
// card for the same client id would show the same text twice. Two cases must
// still get a card: failed prompts, because the card is the only surface
// carrying retry; and replayed prompts, because the bubble does not convey that
// the backend has not confirmed the replay yet.
//
// A user abort is the exception. The server records an interrupted turn as a
// failed durable row, but the user asked for it to stop, so no card may be
// rebuilt from it: there is nothing left to retry and nothing left to wait for.
function shouldSuppressQueueCard(
  rt: ProjectRuntime,
  clientMessageId: string,
  acknowledged: { replayIncomplete?: boolean } | null | undefined,
  status: string,
  failureReason?: string,
): boolean {
  if (status === "running" || status === "completed") return true;
  if (status === "failed") return isUserAbortFailure(String(failureReason ?? ""));
  if (acknowledged?.replayIncomplete) return false;
  return hasCommittedUserBubble(rt, clientMessageId);
}

// Interrupting a turn cancels it. The running card has to disappear at once
// instead of turning into a failed card that nothing will ever run again, and
// the dismissal has to be recorded because the durable row outlives the card.
function discardAbortedPromptCard(
  rt: ProjectRuntime,
  removeQueuedPrompt: (id: string, rt?: ProjectRuntime) => void,
): void {
  const aborted = rt.queuedPrompts.value.find((prompt) => prompt.deliveryStatus === "running");
  if (!aborted) return;
  removeQueuedPrompt(aborted.id, rt);
}

export type WsMessageHandlerArgs = {
  projects: Ref<ProjectTab[]>;
  pid: string;
  rt: ProjectRuntime;
  preferenceLane?: "actions" | "acopilot";
  wsInstance: { send: (type: string, payload: unknown) => void };
  maxTurnCommands: number;
  randomId: (prefix: string) => string;

  updateProject: (id: string, updates: Partial<ProjectTab>) => void;
  refreshModelPreferences?: (rt: ProjectRuntime) => Promise<{ modelId: string; label: string } | null>;

  applyResumeHistory: ChatActions["applyResumeHistory"];
  cancelPendingResume: ChatActions["cancelPendingResume"];
  clearPendingPrompt: ChatActions["clearPendingPrompt"];
  clearPendingAckTimer?: ChatActions["clearPendingAckTimer"];
  setUserMessageDeliveryState?: ChatActions["setUserMessageDeliveryState"];
  markPromptConsumed: ChatActions["markPromptConsumed"];
  markPromptCancelled: ChatActions["markPromptCancelled"];
  markPromptRetired: ChatActions["markPromptRetired"];
  applyPromptReconciliation: ChatActions["applyPromptReconciliation"];
  dismissPromptByClientMessageId: ChatActions["dismissPromptByClientMessageId"];
  removeQueuedPrompt: ChatActions["removeQueuedPrompt"];
  consumeSessionReset?: (payload: Record<string, unknown>) => boolean;
  clearStepLive: ChatActions["clearStepLive"];
  sealActiveStreamingAssistant?: ChatActions["sealActiveStreamingAssistant"];
  commandKeyForWsEvent: ChatActions["commandKeyForWsEvent"];
  finalizeAssistant: ChatActions["finalizeAssistant"];
  finalizeCommandBlock: ChatActions["finalizeCommandBlock"];
  flushQueuedPrompts: ChatActions["flushQueuedPrompts"];
  enqueuePrompt: ChatActions["enqueuePrompt"];
  ingestCommand: ChatActions["ingestCommand"];
  ingestCommandActivity: ChatActions["ingestCommandActivity"];
  ingestExploredActivity: ChatActions["ingestExploredActivity"];
  pushMessageBeforeLive: ChatActions["pushMessageBeforeLive"];
  threadReset: ChatActions["threadReset"];
  upsertExecuteBlock: ChatActions["upsertExecuteBlock"];
  upsertLiveActivity: ChatActions["upsertLiveActivity"];
  upsertStreamingDelta: ChatActions["upsertStreamingDelta"];
  replaceStreamingText: ChatActions["replaceStreamingText"];
};

export function createWsMessageHandler(args: WsMessageHandlerArgs) {
  const {
    projects,
    pid,
    rt,
    wsInstance,
    randomId,
    updateProject,
    refreshModelPreferences,
    applyResumeHistory,
    cancelPendingResume,
    clearPendingPrompt,
    clearPendingAckTimer,
    setUserMessageDeliveryState,
    markPromptConsumed,
    markPromptCancelled,
    markPromptRetired,
    applyPromptReconciliation,
    removeQueuedPrompt,
    consumeSessionReset,
    clearStepLive,
    sealActiveStreamingAssistant,
    commandKeyForWsEvent,
    finalizeAssistant,
    finalizeCommandBlock,
    flushQueuedPrompts,
    ingestCommand,
    ingestCommandActivity,
    ingestExploredActivity,
    pushMessageBeforeLive,
    threadReset,
    upsertExecuteBlock,
    upsertLiveActivity,
    upsertStreamingDelta,
    replaceStreamingText,
  } = args;
  const preferenceLane = args.preferenceLane ?? (normalizeLaneId(rt.chatSessionId) === "acopilot" ? "acopilot" : "actions");
  const showsContextRestoreNotices = preferenceLane === "acopilot";
  rt.inputLocked ??= { value: false };
  rt.laneStatus ??= { value: null };
  rt.retiredExecuteKeys ??= new Set<string>();
  const refreshUnavailableModel = (
    message: string,
    options?: { retryPromptHint?: boolean; silent?: boolean; rejectedModelId?: string },
  ): void => {
    if (!refreshModelPreferences) return;
    const retrySuffix = options?.retryPromptHint === false ? "" : "请重新发送。";
    const rejectedModelId = String(options?.rejectedModelId ?? "").trim();
    void refreshModelPreferences(rt)
      .then((next) => {
        if (rt.turnInFlight) return;
        if (options?.silent) {
          if (rt.laneStatus.value?.kind === "progress") {
            rt.laneStatus.value = null;
          }
          return;
        }
        if (!next) return;
        if (rejectedModelId && next.modelId === rejectedModelId) return;
        rt.laneStatus.value = {
          kind: "error",
          message: `${message}\n\n已切换到可用模型：${next.label}。${retrySuffix}`,
        };
      })
      .catch(() => undefined);
  };
  let recoveredBackendActivitySeen = false;
  let terminalFenceActive = false;
  let terminalFenceSeq = 0;
  const legacyCommandTracks = new Map<string, {
    identity: string;
    terminal: boolean;
    sawOutput: boolean;
    endOffset: number;
    lastOutput: string;
  }>();
  const explicitCommandIdentities = new Map<string, string>();
  const seenCommandFrameIds = new Set<string>();
  const pendingTurnTimingByMessageId = new Map<string, TurnTiming>();
  let legacyCommandCounter = 0;

  const finiteOffset = (value: unknown): number | null => {
    const offset = Number(value);
    return Number.isFinite(offset) && offset >= 0 ? Math.floor(offset) : null;
  };

  const finiteTimestamp = (value: unknown): number | undefined => {
    const timestamp = Number(value);
    return Number.isFinite(timestamp) && timestamp > 0 ? Math.floor(timestamp) : undefined;
  };

  const finiteNonNegativeInt = (value: unknown): number | undefined => {
    const n = Number(value);
    return Number.isFinite(n) && n >= 0 ? Math.floor(n) : undefined;
  };

  const currentServerNowMs = (): number => {
    const offset = Number(rt.serverClockOffsetMs?.value ?? 0);
    return Date.now() + (Number.isFinite(offset) ? offset : 0);
  };

  const findTurnAnchorIndex = (
    messages: readonly ChatItem[],
    clientMessageId: string,
    allowFallbackRunning: boolean,
  ): number => {
    const id = clientMessageId.trim();
    if (id) {
      for (let index = messages.length - 1; index >= 0; index -= 1) {
        const message = messages[index];
        if (!message) continue;
        if (message.role === "user" && message.id === id) return index;
        if (
          message.kind === "agent_handoff" &&
          (message.id === id || message.agentHandoff?.messageId === id)
        ) {
          return index;
        }
      }
      return -1;
    }
    if (!allowFallbackRunning) return -1;
    for (let index = messages.length - 1; index >= 0; index -= 1) {
      const message = messages[index];
      if (!message) continue;
      if (
        (message.role === "user" || message.kind === "agent_handoff") &&
        message.turnTiming?.status === "running"
      ) {
        return index;
      }
    }
    return -1;
  };

  const applyTurnTimingToMessage = (
    clientMessageId: string,
    nextTiming: TurnTiming,
    options?: { allowFallbackRunning?: boolean; onlyIfUnsettled?: boolean },
  ): boolean => {
    const id = clientMessageId.trim();
    const messages = rt.messages.value;
    const index = findTurnAnchorIndex(messages, id, Boolean(options?.allowFallbackRunning));
    if (index < 0) {
      if (id) {
        const existingPending = pendingTurnTimingByMessageId.get(id);
        if (
          !(
            options?.onlyIfUnsettled &&
            existingPending &&
            existingPending.status !== "running"
          ) &&
          !(
            nextTiming.status === "running" &&
            existingPending &&
            existingPending.status !== "running" &&
            existingPending.startedAt !== undefined &&
            existingPending.startedAt === nextTiming.startedAt
          )
        ) {
          pendingTurnTimingByMessageId.set(id, nextTiming);
        }
      }
      return false;
    }

    const existing = messages[index]!;
    if (options?.onlyIfUnsettled && existing.turnTiming && existing.turnTiming.status !== "running") {
      return false;
    }

    if (nextTiming.status === "running") {
      if (nextTiming.startedAt === undefined) return false;
      if (
        existing.turnTiming &&
        existing.turnTiming.status !== "running" &&
        existing.turnTiming.startedAt === nextTiming.startedAt
      ) {
        return false;
      }
      if (
        existing.turnTiming?.status === "running" &&
        existing.turnTiming.startedAt === nextTiming.startedAt
      ) {
        if (id) pendingTurnTimingByMessageId.delete(id);
        return true;
      }
      const normalized: TurnTiming = { startedAt: nextTiming.startedAt, status: "running" };
      rt.messages.value = messages.map((message, idx) =>
        idx === index ? { ...message, turnTiming: normalized } : message,
      );
      if (id) pendingTurnTimingByMessageId.delete(id);
      return true;
    }

    const startedAt = nextTiming.startedAt ?? existing.turnTiming?.startedAt;
    const rawCompletedAt = nextTiming.completedAt;
    const completedAt =
      rawCompletedAt !== undefined && startedAt !== undefined
        ? Math.max(startedAt, rawCompletedAt)
        : rawCompletedAt;
    const elapsedMs =
      nextTiming.elapsedMs ??
      (startedAt !== undefined && completedAt !== undefined
        ? Math.max(0, completedAt - startedAt)
        : undefined);
    if (elapsedMs === undefined) return false;

    const settled: TurnTiming = {
      ...(startedAt !== undefined ? { startedAt } : {}),
      ...(completedAt !== undefined ? { completedAt } : {}),
      elapsedMs,
      status: nextTiming.status,
    };
    rt.messages.value = messages.map((message, idx) =>
      idx === index ? { ...message, turnTiming: settled } : message,
    );
    if (id) pendingTurnTimingByMessageId.delete(id);
    return true;
  };

  const settleTurnTimingFromTerminalFrame = (
    payload: Record<string, unknown>,
    options: {
      clientMessageId?: string;
      status: Exclude<TurnTimingStatus, "running">;
      allowFallbackRunning: boolean;
    },
  ): void => {
    const id = String(options.clientMessageId ?? "").trim();
    const index = findTurnAnchorIndex(rt.messages.value, id, options.allowFallbackRunning);
    const target = index >= 0 ? rt.messages.value[index] : undefined;
    const startedAt =
      finiteTimestamp(payload.startedAt ?? payload.started_at) ?? target?.turnTiming?.startedAt;
    const explicitElapsed = finiteNonNegativeInt(payload.elapsedMs ?? payload.elapsed_ms);
    const rawCompletedAt = finiteTimestamp(payload.completedAt ?? payload.completed_at ?? payload.ts);
    const completedAt =
      rawCompletedAt ??
      (startedAt !== undefined ? Math.max(startedAt, Math.floor(currentServerNowMs())) : undefined);
    const elapsedMs =
      explicitElapsed ??
      (startedAt !== undefined && completedAt !== undefined
        ? Math.max(0, completedAt - startedAt)
        : undefined);
    if (elapsedMs === undefined) return;
    const settled: TurnTiming = {
      ...(startedAt !== undefined ? { startedAt } : {}),
      ...(completedAt !== undefined
        ? { completedAt: startedAt !== undefined ? Math.max(startedAt, completedAt) : completedAt }
        : {}),
      elapsedMs,
      status: options.status,
    };
    if (index >= 0) {
      rt.messages.value = rt.messages.value.map((message, idx) =>
        idx === index ? { ...message, turnTiming: settled } : message,
      );
      if (id) pendingTurnTimingByMessageId.delete(id);
    } else if (id) {
      pendingTurnTimingByMessageId.set(id, settled);
    }
  };

  const clearStaleRunningTurnTimings = (options?: {
    keepIds?: Set<string>;
    onlyRole?: "user" | "agent_handoff";
  }): void => {
    const keepIds = options?.keepIds;
    const onlyRole = options?.onlyRole;
    let changed = false;
    const next = rt.messages.value.map((message) => {
      if (message.turnTiming?.status !== "running") return message;
      if (onlyRole === "user" && message.role !== "user") return message;
      if (onlyRole === "agent_handoff" && message.kind !== "agent_handoff") return message;
      const anchorId = message.kind === "agent_handoff"
        ? (message.agentHandoff?.messageId ?? message.id)
        : message.id;
      if (keepIds?.has(message.id) || (anchorId && keepIds?.has(anchorId))) return message;
      changed = true;
      const copy = { ...message };
      delete copy.turnTiming;
      return copy;
    });
    if (changed) {
      rt.messages.value = next;
    }
  };

  const finiteSequence = (value: unknown): number | null => {
    const sequence = Number(value);
    return Number.isFinite(sequence) && sequence > 0 ? Math.floor(sequence) : null;
  };

  const markTurnActive = (payload: Record<string, unknown>): void => {
    const sequence = finiteSequence(payload.seq);
    if (terminalFenceActive && terminalFenceSeq > 0 && sequence !== null && sequence <= terminalFenceSeq) return;
    terminalFenceActive = false;
  };

  const markTurnTerminal = (payload: Record<string, unknown>): void => {
    terminalFenceActive = true;
    const sequence = finiteSequence(payload.seq);
    if (sequence !== null) terminalFenceSeq = Math.max(terminalFenceSeq, sequence);
  };

  const isStaleRuntimePayload = (payload: Record<string, unknown>): boolean => {
    if (!terminalFenceActive) return false;
    const barrier = finiteSequence(payload.afterSeq ?? payload.snapshotSeq ?? payload.seq);
    if (terminalFenceSeq > 0 && barrier !== null) return barrier <= terminalFenceSeq;
    return !rt.busy.value && !rt.turnInFlight;
  };

  const clearStreamTracking = (): void => {
    rt.streamEndOffsets?.clear();
    rt.streamSnapshotRevisions?.clear();
    rt.streamLiveSuffixes?.clear();
    legacyCommandTracks.clear();
    explicitCommandIdentities.clear();
    seenCommandFrameIds.clear();
    rt.latestExecuteKey = undefined;
    rt.latestExecuteSequence = undefined;
    rt.latestExecuteTimestamp = undefined;
    rt.retiredExecuteKeys.clear();
  };

  const resolveCommandIdentity = (payload: Record<string, unknown>, command: string, outputDelta: string): string => {
    const explicit = String(payload.identity ?? "").trim();
    if (explicit) return explicit;
    const id = String(payload.id ?? "").trim();
    if (id) {
      const key = `${id}\u0000${command}`;
      const known = explicitCommandIdentities.get(key);
      if (known) return known;
      const hasSameId = [...explicitCommandIdentities.keys()].some((entry) => entry.startsWith(`${id}\u0000`));
      const identity = hasSameId
        ? `${id}:${Array.from(command).reduce((hash, char) => ((hash * 33) ^ char.charCodeAt(0)) >>> 0, 5381).toString(16)}`
        : id;
      explicitCommandIdentities.set(key, identity);
      return identity;
    }

    const key = command;
    const previous = legacyCommandTracks.get(key);
    const status = String(payload.status ?? "").trim().toLowerCase();
    const terminal = status === "completed" || status === "failed" || status === "declined" || status === "cancelled";
    const header = outputDelta.replace(/^\s+/, "").startsWith(`$ ${command}\n`) || outputDelta.replace(/^\s+/, "").startsWith(`$ ${command}\r\n`);
    const startOffset = Number(payload.outputStartOffset ?? payload.output_start_offset);
    const endOffset = Number(payload.outputEndOffset ?? payload.output_end_offset);
    const offsetRollback = Number.isFinite(startOffset) && startOffset >= 0 && previous && startOffset < previous.endOffset;
    const duplicateTerminal = Boolean(
      previous?.terminal && terminal &&
      (!outputDelta || outputDelta === previous.lastOutput || (Number.isFinite(endOffset) && endOffset <= previous.endOffset)),
    );
    const startsNew = Boolean(
      !previous ||
      (!duplicateTerminal && previous.terminal) ||
      (!duplicateTerminal && offsetRollback) ||
      (!duplicateTerminal && header && (previous.sawOutput || previous.terminal)),
    );
    const identity = startsNew ? `legacy-command-${++legacyCommandCounter}` : previous.identity;
    legacyCommandTracks.set(key, {
      identity,
      terminal: previous?.terminal === true || terminal,
      sawOutput: previous?.sawOutput === true || Boolean(outputDelta),
      endOffset: Number.isFinite(endOffset) && endOffset >= 0
        ? Math.floor(endOffset)
        : (previous?.endOffset ?? 0) + outputDelta.length,
      lastOutput: outputDelta || previous?.lastOutput || "",
    });
    return identity;
  };

  const consumeAssistantDelta = (payload: Record<string, unknown>): void => {
    const delta = normalizeWireText(payload.delta);
    if (!delta) return;
    const streamId = String(payload.streamId ?? payload.stream_id ?? "").trim();
    const startOffset = finiteOffset(payload.startOffset ?? payload.start_offset);
    const endOffset = finiteOffset(payload.endOffset ?? payload.end_offset);
    let chunk = delta;
    if (streamId && startOffset !== null && endOffset !== null) {
      rt.streamEndOffsets ??= new Map<string, number>();
      rt.streamLiveSuffixes ??= new Map<string, { startOffset: number; text: string }>();
      const hadStream = rt.streamEndOffsets.has(streamId);
      const currentEnd = rt.streamEndOffsets.get(streamId) ?? 0;
      if (endOffset <= currentEnd) return;
      if (startOffset < currentEnd) {
        const chars = Array.from(delta);
        chunk = chars.slice(Math.min(chars.length, currentEnd - startOffset)).join("");
      }
      if (!hadStream && startOffset > 0) {
        rt.streamLiveSuffixes.set(streamId, { startOffset, text: chunk });
      } else if (hadStream) {
        const pendingSuffix = rt.streamLiveSuffixes.get(streamId);
        if (pendingSuffix) {
          pendingSuffix.text += chunk;
        }
      }
      rt.streamEndOffsets.set(streamId, endOffset);
      if (!chunk) return;
    }
    const eventTs = finiteTimestamp(payload.ts);
    const turnId = String(payload.clientMessageId ?? "").trim();
    const itemId = typeof payload.assistantItemId === "string" ? payload.assistantItemId : "";
    if (turnId && itemId) {
      const targetId = assistantMessageId(turnId, itemId);
      const existingMessages = rt.messages.value;
      let current: ChatItem | undefined;
      for (let index = existingMessages.length - 1; index >= 0; index -= 1) {
        if (existingMessages[index]?.id === targetId) {
          current = existingMessages[index];
          break;
        }
      }
      const hadExisting = current !== undefined;
      const beforeNormalized = isTurnSemanticOrderNormalized(existingMessages);
      const next = applyAssistantItem(existingMessages, turnId,
        { id: itemId, text: stripStreamingDisconnectNotice(current?.content ?? "") + chunk }, true, eventTs);
      if (next) {
        if (hadExisting && beforeNormalized && next.length === existingMessages.length) {
          markTurnSemanticOrderNormalized(next);
        }
        rt.messages.value = next;
        return;
      }
    }
    upsertStreamingDelta(
      chunk,
      rt,
      eventTs,
      streamId ? { preserveRepeatedText: true } : undefined,
    );
  };

  const consumeAssistantSnapshot = (payload: Record<string, unknown>): void => {
    const text = normalizeWireText(payload.text);
    if (!text || (payload.active === false && !payload.assistantItemId)) return;
    if (isStaleRuntimePayload(payload)) return;
    const streamId = String(payload.streamId ?? payload.stream_id ?? "").trim();
    const revisionRaw = Number(payload.revision);
    const revision = Number.isFinite(revisionRaw) && revisionRaw > 0 ? Math.floor(revisionRaw) : 0;
    const startOffset = finiteOffset(payload.startOffset ?? payload.start_offset);
    const endOffset = finiteOffset(payload.endOffset ?? payload.end_offset);
    const turnId = String(payload.clientMessageId ?? "").trim();
    const itemId = typeof payload.assistantItemId === "string" ? payload.assistantItemId : "";

    let existingTarget: ChatItem | undefined;
    const snapshotMessages = rt.messages.value;
    if (turnId && itemId) {
      const targetId = assistantMessageId(turnId, itemId);
      for (let index = snapshotMessages.length - 1; index >= 0; index -= 1) {
        if (snapshotMessages[index]?.id === targetId) {
          existingTarget = snapshotMessages[index];
          break;
        }
      }
    } else {
      for (let index = snapshotMessages.length - 1; index >= 0; index -= 1) {
        const message = snapshotMessages[index]!;
        if (message.role === "assistant" && message.kind === "text" && message.streaming) {
          existingTarget = message;
          break;
        }
      }
    }
    let resolvedText = text;
    const snapStart = startOffset ?? 0;

    if (streamId) {
      rt.streamSnapshotRevisions ??= new Map<string, number>();
      rt.streamEndOffsets ??= new Map<string, number>();
      rt.streamLiveSuffixes ??= new Map<string, { startOffset: number; text: string }>();
      const previousRevision = rt.streamSnapshotRevisions.get(streamId) ?? 0;
      const previousEnd = rt.streamEndOffsets.get(streamId) ?? 0;
      const pendingSuffix = rt.streamLiveSuffixes.get(streamId);
      const missingPrefix =
        !existingTarget ||
        Boolean(pendingSuffix && pendingSuffix.startOffset > snapStart);
      if (revision > 0 && revision < previousRevision && !missingPrefix) return;
      if (endOffset !== null && endOffset <= previousEnd) {
        if (revision > 0) rt.streamSnapshotRevisions.set(streamId, Math.max(previousRevision, revision));
        if (!missingPrefix) return;
        if (pendingSuffix && pendingSuffix.startOffset > snapStart) {
          // Exact live suffix deltas starting at `pendingSuffix.startOffset`
          // landed before this bootstrap delta_snapshot covering `[snapStart, endOffset)`.
          // Combine only the non-overlapping prefix from `text` with `pendingSuffix.text`
          // so pre-disconnect text is never duplicated and repeated prefixes are never lost.
          const chars = Array.from(text);
          const needed = Math.max(0, pendingSuffix.startOffset - snapStart);
          const prefix = chars.slice(0, Math.min(chars.length, needed)).join("");
          resolvedText = `${prefix}${pendingSuffix.text}`;
          if (snapStart === 0) {
            rt.streamLiveSuffixes.delete(streamId);
          } else {
            rt.streamLiveSuffixes.set(streamId, { startOffset: snapStart, text: resolvedText });
          }
        }
      } else {
        if (snapStart === 0) {
          rt.streamLiveSuffixes.delete(streamId);
        } else {
          rt.streamLiveSuffixes.set(streamId, { startOffset: snapStart, text: resolvedText });
        }
      }
      if (revision > 0) rt.streamSnapshotRevisions.set(streamId, Math.max(previousRevision, revision));
      if (endOffset !== null) rt.streamEndOffsets.set(streamId, Math.max(previousEnd, endOffset));
    }

    if (payload.active !== false) {
      rt.busy.value = true;
      rt.turnInFlight = true;
    }
    clearRecoveredBackendStatus();
    const eventTs = finiteTimestamp(payload.ts);
    const identified = turnId && itemId
      ? applyAssistantItem(rt.messages.value, turnId, { id: itemId, text: resolvedText }, payload.active !== false, eventTs, payload.active === false)
      : null;
    if (identified) rt.messages.value = identified;
    else replaceStreamingText(resolvedText, rt, eventTs);
    // `startOffset` is consumed by the ordering/dedup checks above. Keeping
    // the read here makes malformed snapshots explicit without changing the
    // backwards-compatible wire shape.
    void startOffset;
  };

  const isGitDiffCommand = (raw: string): boolean => {
    const cmd = String(raw ?? "").trim().toLowerCase();
    if (!cmd) return false;
    // Handle common compositions like `cd x && git diff ...`.
    return /(^|[;&|]|\|\||&&)\s*git(?:\s+--[^\s]+|\s+-[^\s]+|\s+-c\s+[^\s=]+=[^\s]+)*\s+diff\b/.test(cmd);
  };

  const looksLikeUnifiedDiff = (raw: string): boolean => {
    const text = String(raw ?? "");
    if (!text.trim()) return false;
    if (text.includes("*** Begin Patch")) return true;
    if (text.includes("diff --git ")) return true;
    if (text.includes("\n+++ ") || text.startsWith("+++ ")) return true;
    if (text.includes("\n--- ") || text.startsWith("--- ")) return true;
    if (text.includes("\n@@ ") || text.startsWith("@@ ")) return true;
    return false;
  };

  const clearTransientRetryNotice = (): void => {
    const existing = rt.messages.value.slice();
    const next = existing.filter((m) => !(m.transient === true && String(m.id ?? "") === TRANSIENT_RETRY_NOTICE_ID));
    if (next.length !== existing.length) {
      rt.messages.value = next;
    }
    if (rt.laneStatus.value?.kind === "progress" && rt.laneStatus.value.message.includes("retry")) {
      rt.laneStatus.value = null;
    }
  };

  const clearRecoveredBackendStatus = (): void => {
    recoveredBackendActivitySeen = true;
    if (
      rt.laneStatus.value?.kind === "progress" ||
      (rt.laneStatus.value?.kind === "info" && BACKEND_WAITING_STATUS_MESSAGES.has(rt.laneStatus.value.message))
    ) {
      rt.laneStatus.value = null;
    }
  };

  const clearUserBubbleDeliveryState = (
    clientMessageId: string,
    options?: { execution?: ChatItem["execution"]; replaceExecution?: boolean },
  ): void => {
    const id = String(clientMessageId ?? "").trim();
    if (!id) return;
    clearPendingAckTimer?.(rt, id);
    if (setUserMessageDeliveryState) {
      setUserMessageDeliveryState(rt, id, undefined, options);
      return;
    }
    const existing = rt.messages.value;
    const index = existing.findIndex((item) => item.role === "user" && item.id === id);
    if (index < 0) return;
    const current = existing[index]!;
    const shouldReplaceExecution =
      options?.replaceExecution === true &&
      options?.execution !== undefined &&
      JSON.stringify(current.execution ?? null) !== JSON.stringify(options.execution);
    if (current.deliveryState === undefined && !shouldReplaceExecution) return;
    const next = existing.slice();
    const updated = { ...current };
    delete updated.deliveryState;
    if (shouldReplaceExecution) {
      updated.execution = { ...options!.execution! };
    }
    next[index] = updated;
    rt.messages.value = next;
  };

  const markUserBubbleUnconfirmed = (
    clientMessageId: string,
    options?: { clearExecution?: boolean },
  ): void => {
    const id = String(clientMessageId ?? "").trim();
    if (!id) return;
    clearPendingAckTimer?.(rt, id);
    if (setUserMessageDeliveryState) {
      setUserMessageDeliveryState(rt, id, "unconfirmed", options);
      return;
    }
    const existing = rt.messages.value;
    const index = existing.findIndex((item) => item.role === "user" && item.id === id);
    if (index < 0) return;
    const current = existing[index]!;
    const shouldClearExecution = options?.clearExecution === true && current.execution !== undefined;
    if (current.deliveryState === "unconfirmed" && !shouldClearExecution) return;
    const next = existing.slice();
    const updated = { ...current, deliveryState: "unconfirmed" as const };
    if (shouldClearExecution) {
      delete updated.execution;
    }
    next[index] = updated;
    rt.messages.value = next;
  };

  const reconcilePendingPromptsByClientMessageIds = (clientMessageIds: Set<string>, fromHistory = false): boolean => {
    if (fromHistory) {
      clientMessageIds = new Set([...clientMessageIds].filter((id) =>
        !rt.queuedPrompts.value.some((prompt) => prompt.clientMessageId === id && isUnsentTurnRetry(prompt)),
      ));
    }
    if (clientMessageIds.size === 0) return false;
    for (const clientMessageId of clientMessageIds) {
      clearUserBubbleDeliveryState(clientMessageId);
    }
    const before = rt.queuedPrompts.value;
    const after = before.filter(
      (prompt) => !clientMessageIds.has(String(prompt.clientMessageId ?? "").trim()),
    );
    const pendingAckClientMessageId = String(rt.pendingAckClientMessageId ?? "").trim();
    const matchedPendingAck = Boolean(pendingAckClientMessageId && clientMessageIds.has(pendingAckClientMessageId));
    if (after.length === before.length && !matchedPendingAck) return false;
    // Record consumption while queued-only entries are still tracked; removal
    // synchronously persists the outbox and would otherwise erase that evidence.
    for (const clientMessageId of clientMessageIds) {
      markPromptConsumed(rt, clientMessageId, { onlyIfTracked: true });
      clearPendingPrompt(rt, clientMessageId);
    }
    if (!pendingAckClientMessageId || matchedPendingAck) {
      rt.pendingAckClientMessageId = null;
    }
    return true;
  };

  const reconcilePendingPromptsFromBootstrapHistory = (items: unknown[]): void => {
    if (!rt.awaitingBootstrapHistory) return;
    const serverUserClientMessageIds = new Set<string>();
    for (const item of [...items].reverse()) {
      const entry = item as { role?: unknown; text?: unknown; kind?: unknown };
      if (String(entry.role ?? "") !== "user") {
        continue;
      }
      const kind = String(entry.kind ?? "").trim();
      const clientMessageId = parseClientMessageIdFromHistoryKind(kind);
      if (clientMessageId) serverUserClientMessageIds.add(clientMessageId);
    }
    const completedClientMessageIds = collectCompletedClientMessageIdsFromHistoryItems(items);
    const backendStillRunning = rt.busy.value || rt.turnInFlight;
    if (completedClientMessageIds.size > 0) {
      reconcilePendingPromptsByClientMessageIds(completedClientMessageIds, true);
    } else if (backendStillRunning && serverUserClientMessageIds.size > 0) {
      const before = rt.queuedPrompts.value;
      const after = before.filter((prompt) => {
        const id = String(prompt.clientMessageId ?? "").trim();
        return !(
          id &&
          serverUserClientMessageIds.has(id) &&
          !isUnsentTurnRetry(prompt) &&
          !prompt.serverQueueTracked &&
          (prompt.restoredFromStorage || prompt.replayIncomplete)
        );
      });
      if (after.length !== before.length) {
        const removedIds = new Set(
          before
            .filter((prompt) => !after.includes(prompt))
            .map((prompt) => String(prompt.clientMessageId ?? "").trim()),
        );
        rt.queuedPrompts.value = after;
        for (const clientMessageId of removedIds) {
          markPromptConsumed(rt, clientMessageId);
          clearPendingPrompt(rt, clientMessageId);
          clearUserBubbleDeliveryState(clientMessageId);
        }
        const pendingAckClientMessageId = String(rt.pendingAckClientMessageId ?? "").trim();
        if (!pendingAckClientMessageId || removedIds.has(pendingAckClientMessageId)) {
          rt.pendingAckClientMessageId = null;
        }
      }
    }
    rt.awaitingBootstrapHistory = false;
  };

  const upsertTransientRetryNotice = (message: string, retryCount?: unknown): void => {
    const content = normalizeWireText(message).trim() || "Upstream model request failed temporarily; retrying.";
    const explicitCount = Number(retryCount);
    const nextCount = Number.isFinite(explicitCount) && explicitCount > 0
      ? Math.floor(explicitCount)
      : 1;
    rt.laneStatus.value = {
      kind: "progress",
      message: nextCount > 1 ? `${content}（第 ${nextCount} 次重试）` : content,
    };
  };

  const dropExecuteBlockForKey = (key: string): void => {
    const normalizedKey = String(key ?? "").trim();
    if (!normalizedKey) return;
    const itemId = `exec:${normalizedKey}`;
    const existing = Array.isArray(rt.messages.value) ? rt.messages.value : [];
    const next = existing.filter((m) => String(m?.id ?? "") !== itemId);
    if (next.length !== existing.length) {
      rt.messages.value = next;
    }
    rt.executePreviewByKey.delete(normalizedKey);
    rt.executeOrder = rt.executeOrder.filter((k) => k !== normalizedKey);
    if (rt.latestExecuteKey === normalizedKey) {
      rt.latestExecuteKey = undefined;
      rt.latestExecuteSequence = undefined;
      rt.latestExecuteTimestamp = undefined;
    }
  };

  const dropRedundantDiffExecuteBlocks = (): void => {
    const existing = Array.isArray(rt.messages.value) ? rt.messages.value : [];
    if (existing.length === 0) return;
    for (const msg of existing) {
      if (!msg || msg.kind !== "execute") continue;
      const cmd = normalizeWireCommand(msg.command).trim();
      const preview = normalizeWireText(msg.content);
      if (!cmd) continue;
      if (!isGitDiffCommand(cmd)) continue;
      if (!looksLikeUnifiedDiff(preview)) continue;
      const id = String(msg.id ?? "");
      if (!id.startsWith("exec:")) continue;
      dropExecuteBlockForKey(id.slice("exec:".length));
    }
  };

  const buildExecuteMessage = (args: {
    id: string;
    command: string;
    output: string;
    ts?: number;
    streaming?: boolean;
  }): ChatItem => {
    const normalizedCommand = String(args.command ?? "").trim();
    const outputLines = String(args.output ?? "")
      .replace(/\r\n/g, "\n")
      .split("\n")
      .map((line) => String(line ?? "").replace(/\s+$/, ""))
      .filter((line) => line.trim());
    const previewLines = outputLines.slice(0, HISTORY_EXECUTE_PREVIEW_LINES);
    const hiddenLineCount = Math.max(0, outputLines.length - previewLines.length);
    const fullContent = outputLines.join("\n");
    return {
      id: args.id,
      role: "system",
      kind: "execute",
      content: previewLines.join("\n"),
      fullContent: hiddenLineCount > 0 ? fullContent : undefined,
      command: normalizedCommand,
      hiddenLineCount: hiddenLineCount || undefined,
      streaming: args.streaming,
      ts: args.ts,
    };
  };

  const dropReconnectBusyMessage = (): void => {
    const existing = Array.isArray(rt.messages.value) ? rt.messages.value : [];
    const next = existing.filter(
      (item) => !(item.role === "system" && item.kind === "text" && isReconnectNotice(String(item.content ?? ""))),
    );
    if (next.length !== existing.length) {
      rt.messages.value = next;
    }
  };

  type PatchFileStat = { added: number | null; removed: number | null };

  let turnPatchMessageId: string | null = null;
  let turnPatchSummaryTruncated = false;
  const turnPatchFilesByPath = new Map<string, PatchFileStat>();
  const turnPatchDiffByPath = new Map<string, string>();
  const turnPatchOrder: string[] = [];

  const resetTurnPatchSummary = (): void => {
    turnPatchMessageId = null;
    turnPatchSummaryTruncated = false;
    turnPatchFilesByPath.clear();
    turnPatchDiffByPath.clear();
    turnPatchOrder.length = 0;
  };

  const hydrateTurnPatchSummaryFromCurrentTurn = (): void => {
    const existing = Array.isArray(rt.messages.value) ? rt.messages.value : [];
    let lastUserIndex = -1;
    for (let index = existing.length - 1; index >= 0; index -= 1) {
      if (existing[index]?.role === "user") {
        lastUserIndex = index;
        break;
      }
    }
    const patchMessage = existing.find(
      (item, index) => index > lastUserIndex && item.role === "system" && item.kind === "patch" && item.patch,
    );
    if (!patchMessage?.patch) return;
    turnPatchMessageId = String(patchMessage.id ?? "").trim() || null;
    turnPatchSummaryTruncated = Boolean(patchMessage.patch.truncated);
    for (const file of patchMessage.patch.files ?? []) {
      const filePath = normalizeWireText(file.path).trim();
      if (!filePath) continue;
      if (!turnPatchFilesByPath.has(filePath)) {
        turnPatchOrder.push(filePath);
      }
      turnPatchFilesByPath.set(filePath, {
        added: typeof file.added === "number" && Number.isFinite(file.added) ? file.added : null,
        removed: typeof file.removed === "number" && Number.isFinite(file.removed) ? file.removed : null,
      });
    }
    for (const [filePath, section] of splitUnifiedDiffByPath(normalizeWireText(patchMessage.patch.diff)).entries()) {
      if (!filePath || !section.trim()) continue;
      if (!turnPatchDiffByPath.has(filePath) && !turnPatchOrder.includes(filePath)) {
        turnPatchOrder.push(filePath);
      }
      turnPatchDiffByPath.set(filePath, section);
    }
  };

  const buildTurnPatchFiles = (): ChatPatchFile[] =>
    turnPatchOrder
      .map((path) => {
        const stat = turnPatchFilesByPath.get(path);
        return {
          path,
          added: stat?.added ?? null,
          removed: stat?.removed ?? null,
        } satisfies ChatPatchFile;
      })
      .filter((file) => Boolean(file.path));

  const buildTurnPatchDiff = (): string =>
    turnPatchOrder
      .map((path) => {
        const section = turnPatchDiffByPath.get(path);
        if (!section) return "";
        return section;
      })
      .filter(Boolean)
      .join("\n\n");

  const buildTurnPatchPayload = (): ChatPatch => ({
    files: buildTurnPatchFiles(),
    diff: buildTurnPatchDiff(),
    truncated: turnPatchSummaryTruncated || undefined,
  });

  const upsertTurnPatchMessage = (
    patch: ChatPatch,
    options?: { beforeTerminalAssistant?: boolean; ts?: number },
  ): void => {
    const id = String(turnPatchMessageId ?? "").trim();
    const existing = Array.isArray(rt.messages.value) ? rt.messages.value.slice() : [];
    let lastUserIndex = -1;
    for (let index = existing.length - 1; index >= 0; index -= 1) {
      if (existing[index]?.role === "user") {
        lastUserIndex = index;
        break;
      }
    }
    const matchingIndex = existing.findIndex(
      (item, index) => index > lastUserIndex && item.role === "system" && item.kind === "patch",
    );
    if (!id && matchingIndex >= 0) {
      const matching = existing[matchingIndex]!;
      existing[matchingIndex] = { ...matching, content: patch.diff, patch };
      rt.messages.value = existing;
      turnPatchMessageId = String(matching.id ?? "") || null;
      return;
    }
    if (id) {
      const idx = existing.findIndex((m) => String(m?.id ?? "") === id);
      if (idx >= 0) {
        const prev = existing[idx];
        if (prev && prev.role === "system" && prev.kind === "patch") {
          existing[idx] = { ...prev, content: patch.diff, patch };
          rt.messages.value = existing;
          return;
        }
      }
    }

    if (options?.beforeTerminalAssistant) {
      const patchId = randomId("patch");
      pushMessageBeforeLive({
        id: patchId,
        role: "system",
        kind: "patch",
        content: patch.diff,
        patch,
        ts: options.ts,
      }, rt);
      const reordered = Array.isArray(rt.messages.value) ? rt.messages.value.slice() : [];
      const insertedIndex = reordered.findIndex((item) => String(item.id ?? "") === patchId);
      if (insertedIndex >= 0) {
        const [patchMessage] = reordered.splice(insertedIndex, 1);
        let insertAt = reordered.length;
        for (let index = reordered.length - 1; index >= 0; index -= 1) {
          const item = reordered[index]!;
          if (item.role === "assistant" && item.kind === "text") {
            insertAt = index;
            break;
          }
        }
        if (patchMessage) {
          reordered.splice(insertAt, 0, patchMessage);
          rt.messages.value = reordered;
        }
      }
      turnPatchMessageId = patchId;
      return;
    }

    const beforeIds = new Set(existing.map((m) => String(m?.id ?? "")));
    pushMessageBeforeLive({ role: "system", kind: "patch", content: patch.diff, patch, ts: options?.ts ?? Date.now() }, rt);
    const inserted =
      (Array.isArray(rt.messages.value) ? rt.messages.value : []).find(
        (m) => !beforeIds.has(String(m?.id ?? "")) && m?.role === "system" && m?.kind === "patch" && String(m?.content ?? "") === patch.diff,
      ) ??
      (Array.isArray(rt.messages.value) ? rt.messages.value : []).find((m) => !beforeIds.has(String(m?.id ?? ""))) ??
      null;
    turnPatchMessageId = inserted ? String(inserted.id ?? "") : null;
  };

  const isRecord = (value: unknown): value is Record<string, unknown> => Boolean(value) && typeof value === "object";

  const buildWorkspaceProjectUpdates = (
    current: ProjectTab,
    nextPath: string,
    wsState: WorkspaceState | null,
  ): Partial<ProjectTab> => {
    const updates: Partial<ProjectTab> = { initialized: true };
    if (nextPath && current.id !== "default" && !current.path.trim()) {
      updates.path = nextPath;
    }
    if (wsState && Object.prototype.hasOwnProperty.call(wsState, "branch")) {
      updates.branch = String(wsState.branch ?? "");
    }
    return updates;
  };

  const syncProjectFromWorkspaceState = (
    current: ProjectTab | null,
    nextPath: string,
    wsState: WorkspaceState | null,
  ): void => {
    if (!current) {
      return;
    }
    updateProject(current.id, buildWorkspaceProjectUpdates(current, nextPath, wsState));
  };

  const persistEffectivePreferences = (): void => {
    const sessionId = String(rt.projectSessionId ?? "").trim();
    const chatSessionId = String(rt.chatSessionId ?? "").trim() || "main";
    if (!sessionId) return;
    const agentId = String(rt.activeAgentId.value ?? "").trim();
    writeModelPreference(sessionId, chatSessionId, agentId, {
      modelId: normalizeModelId(rt.modelId.value),
    });
    writeReasoningEffortPreference(
      sessionId,
      preferenceLane,
      agentId,
      normalizeReasoningEffort(rt.modelReasoningEffort.value),
    );
  };

  const applyEffectiveState = (payload: Record<string, unknown>): void => {
    const activeAgentId = String(payload.activeAgentId ?? "").trim();
    if (activeAgentId) {
      rt.activeAgentId.value = activeAgentId;
    }
    // The payload's effective model/effort is the server's configured default
    // for this lane+agent. A selection already stored locally is the user's
    // explicit choice: handshake (welcome) and turn echo (result) frames must
    // not overwrite it unless the server marks the update as authoritative
    // (such as the unified Actions / Reviewer role profile sync).
    const authoritative = payload.authoritative === true;
    const sessionId = String(rt.projectSessionId ?? "").trim();
    const chatSessionId = String(rt.chatSessionId ?? "").trim() || "main";
    const preferenceAgentId = String(rt.activeAgentId.value ?? "").trim();
    const storedModelId = !authoritative && sessionId
      ? readModelIdPreference(sessionId, chatSessionId, preferenceAgentId)
      : null;
    const storedReasoningEffort = !authoritative && sessionId
      ? readReasoningEffortPreference(sessionId, preferenceLane, preferenceAgentId, chatSessionId)
      : null;
    const effectiveModel = String(payload.effectiveModel ?? "").trim();
    if (effectiveModel) {
      rt.modelId.value = normalizeModelId(storedModelId ?? effectiveModel);
    }
    const effectiveReasoningEffort = String(payload.effectiveModelReasoningEffort ?? "").trim();
    if (effectiveReasoningEffort) {
      rt.modelReasoningEffort.value = normalizeReasoningEffort(storedReasoningEffort ?? effectiveReasoningEffort);
    }
    const notice = String(payload.notice ?? "").trim();
    if (notice) {
      rt.apiNotice.value = notice;
      const chatNotice = stripSelectionChangeNotices(notice);
      if (chatNotice) {
        rt.laneStatus.value = { kind: "info", message: chatNotice };
      }
      if (rt.noticeTimer !== null) {
        try {
          clearTimeout(rt.noticeTimer);
        } catch {
          // ignore
        }
      }
      rt.noticeTimer = window.setTimeout(() => {
        rt.noticeTimer = null;
        rt.apiNotice.value = null;
      }, 3000);
    }
    if (effectiveModel || effectiveReasoningEffort) {
      persistEffectivePreferences();
    }
  };

  const clearThreadWarningIfCurrent = (threadId: string): void => {
    if (!threadId) return;
    const activeThreadId = String(rt.activeThreadId.value ?? "").trim();
    if (!activeThreadId || activeThreadId === threadId) {
      rt.threadWarning.value = null;
    }
  };

  let transientLaneStatusTimer: number | null = null;
  const showTransientLaneStatus = (status: LaneStatus, ttlMs: number): void => {
    if (transientLaneStatusTimer !== null) {
      try {
        clearTimeout(transientLaneStatusTimer);
      } catch {
        // ignore
      }
      transientLaneStatusTimer = null;
    }
    rt.laneStatus.value = status;
    transientLaneStatusTimer = window.setTimeout(() => {
      transientLaneStatusTimer = null;
      if (toRaw(rt.laneStatus.value) === toRaw(status)) rt.laneStatus.value = null;
    }, ttlMs);
  };

  const annotatePendingUserMessageExecution = (payload: Record<string, unknown>): void => {
    const pendingId = String(rt.pendingAckClientMessageId ?? "").trim();
    if (!pendingId) return;
    const target = rt.messages.value.find((m) => m.id === pendingId && m.role === "user");
    if (!target) return;

    const effectiveAgentId = String(payload.activeAgentId ?? "").trim();
    const effectiveModel = String(payload.effectiveModel ?? "").trim();
    const effectiveModelReasoningEffort = String(payload.effectiveModelReasoningEffort ?? "").trim();
    target.execution = {
      ...(target.execution ?? {}),
      ...(effectiveAgentId ? { effectiveAgentId } : {}),
      ...(effectiveModel ? { effectiveModel } : {}),
      ...(effectiveModelReasoningEffort ? { effectiveModelReasoningEffort } : {}),
    };
  };

  let welcomeHydratedContextUsage = false;
  const setContextUsage = (next: LaneContextUsage | null): void => {
    if (rt.contextUsage) {
      rt.contextUsage.value = next;
    }
  };

  const handleSharedSessionReset = (payload: Record<string, unknown>): void => {
    const effectiveChatSessionId = String(rt.chatSessionId ?? "").trim() || "main";
    const resetScope = String(payload.scope ?? "").trim().toLowerCase() || "lane";
    const sourceChatSessionId = String(payload.sourceChatSessionId ?? "").trim();
    if (resetScope === "shared" && effectiveChatSessionId === WIRE_ACOPILOT_SESSION_ID) {
      return;
    }
    if (resetScope !== "shared" && sourceChatSessionId !== effectiveChatSessionId) {
      return;
    }
    const hasVisibleLocalContinuity =
      rt.messages.value.length > 0 ||
      Boolean(String(rt.activeThreadId.value ?? "").trim()) ||
      Boolean(String(rt.pendingAckClientMessageId ?? "").trim()) ||
      rt.queuedPrompts.value.length > 0 ||
      (rt.pendingAgentHandoffs?.value.length ?? 0) > 0 ||
      rt.turnInFlight ||
      rt.busy.value;

    const resetSource = String(payload.source ?? "").trim();
    if (resetSource === "task_resume") {
      // A session switch via `task_resume` immediately follows with an
      // authoritative `welcome` + `history` bootstrap carrying the resumed
      // session's transcript. Clear old streaming state without flashing the
      // unrelated cross-pane reset notice or dropping the incoming history.
      rt.busy.value = false;
      rt.turnInFlight = false;
      rt.turnHasPatch = false;
      rt.awaitingBootstrapHistory = false;
      rt.pendingAckClientMessageId = null;
      rt.queuedPrompts.value = [];
      if (rt.pendingAgentHandoffs) {
        rt.pendingAgentHandoffs.value = [];
      }
      clearStreamTracking();
      pendingTurnTimingByMessageId.clear();
      resetTurnPatchSummary();
      clearPendingPrompt(rt);
      clearStepLive(rt);
      finalizeCommandBlock(rt);
      rt.activeThreadId.value = null;
      rt.threadWarning.value = null;
      setContextUsage(null);
      rt.ignoreNextHistory = false;
      rt.ignoreNextHistoryGeneration = undefined;
      rt.resumeReplacePending = true;
      return;
    }

    cancelPendingResume(rt);
    rt.busy.value = false;
    rt.turnInFlight = false;
    rt.turnHasPatch = false;
    rt.awaitingBootstrapHistory = false;
    rt.pendingAckClientMessageId = null;
    rt.queuedPrompts.value = [];
    if (rt.pendingAgentHandoffs) {
      rt.pendingAgentHandoffs.value = [];
    }
    clearStreamTracking();
    pendingTurnTimingByMessageId.clear();
    resetTurnPatchSummary();
    clearPendingPrompt(rt);
    clearStepLive(rt);
    finalizeCommandBlock(rt);
    setContextUsage(null);

    if (!hasVisibleLocalContinuity) {
      rt.activeThreadId.value = null;
      return;
    }

    threadReset(rt, {
      notice: "共享上下文已在其他窗格中重置。为避免误导，当前聊天历史已清空。",
      warning: null,
      keepLatestTurn: false,
      clearBackendHistory: false,
      resetThreadId: true,
      source: "shared_session_reset",
    });
  };

  const applyMessage = (msg: unknown): void => {
    if (!isRecord(msg)) return;
    const typeValue = msg.type;
    if (typeof typeValue !== "string") return;
    const type = typeValue;

    if (type === "review_verdict_ready") return;

    if (type === "agent_message" || type === "agent_message_snapshot") {
      if (preferenceLane !== "acopilot") return;
      const entries = type === "agent_message_snapshot"
        ? (Array.isArray((msg as Record<string, unknown>).entries) ? (msg as Record<string, unknown>).entries as unknown[] : [])
        : [msg];
      const snapshotPendingIds = new Set<string>();
      const removePendingHandoff = (id: string): void => {
        const pendingRef = rt.pendingAgentHandoffs;
        if (!pendingRef) return;
        if (pendingRef.value.some((item) => item.messageId === id)) {
          pendingRef.value = pendingRef.value.filter((item) => item.messageId !== id);
        }
      };
      const insertHandoffChronologically = (card: ChatItem): void => {
        const cardTs = Number(card.ts ?? 0);
        if (!Number.isFinite(cardTs) || cardTs <= 0) {
          pushMessageBeforeLive(card, rt);
          return;
        }
        const existing = rt.messages.value;
        const insertIndex = existing.findIndex((message) => {
          const messageTs = Number(message.ts ?? 0);
          return Number.isFinite(messageTs) && messageTs > cardTs;
        });
        if (insertIndex < 0) {
          pushMessageBeforeLive(card, rt);
          return;
        }
        rt.messages.value = [
          ...existing.slice(0, insertIndex),
          card,
          ...existing.slice(insertIndex),
        ];
      };
      for (const entry of entries) {
        if (!isRecord(entry)) continue;
        const messageId = String(entry.messageId ?? "").trim();
        if (!messageId) continue;
        const statusRaw = String(entry.status ?? "unknown").trim().toLowerCase();
        const status = ["pending", "running", "delivered", "failed", "superseded"].includes(statusRaw)
          ? statusRaw as "pending" | "running" | "delivered" | "failed" | "superseded"
          : "unknown";
        const issueId = Number(entry.issueId);
        const prNumber = Number(entry.prNumber);
        const attemptsRaw = Number(entry.attempts);
        const content = String(entry.text ?? "").trim() || `Reviewer → Acopilot handoff ${messageId}`;
        const transitionRevision = Number(entry.transitionRevision);
        const createdAt = Number(entry.createdAt);
        const updatedAt = Number(entry.updatedAt);
        const cardTs = (Number.isFinite(createdAt) && createdAt > 0 ? createdAt : (Number.isFinite(updatedAt) && updatedAt > 0 ? updatedAt : Date.now()));
        const handoffStartedAt = finiteTimestamp(entry.startedAt ?? entry.started_at);
        const handoffCompletedAt = finiteTimestamp(entry.completedAt ?? entry.completed_at);
        const handoffLastError = String(entry.lastError ?? "");
        let handoffTiming: TurnTiming | undefined;
        if (status === "running" && handoffStartedAt !== undefined) {
          handoffTiming = { startedAt: handoffStartedAt, status: "running" };
        } else if ((status === "delivered" || status === "failed") && handoffStartedAt !== undefined) {
          const endTs =
            handoffCompletedAt ??
            (Number.isFinite(updatedAt) && updatedAt > 0 ? Math.floor(updatedAt) : undefined);
          if (endTs !== undefined) {
            const clampedEnd = Math.max(handoffStartedAt, endTs);
            handoffTiming = {
              startedAt: handoffStartedAt,
              completedAt: clampedEnd,
              elapsedMs: clampedEnd - handoffStartedAt,
              status: status === "delivered"
                ? "completed"
                : isUserAbortFailure(handoffLastError)
                  ? "stopped"
                  : "failed",
            };
          }
        }
        const agentHandoff: NonNullable<ChatItem["agentHandoff"]> = {
          messageId,
          status,
          ...(Number.isSafeInteger(transitionRevision) && transitionRevision > 0 ? { transitionRevision } : {}),
          ...(Number.isSafeInteger(attemptsRaw) && attemptsRaw >= 0 ? { attempts: attemptsRaw } : {}),
          fromLane: String(entry.fromLane ?? "actions"),
          fromRole: String(entry.fromRole ?? "reviewer"),
          toLane: String(entry.toLane ?? "acopilot"),
          toRole: String(entry.toRole ?? "acopilot"),
          ...(Number.isSafeInteger(issueId) && issueId > 0 ? { issueId } : {}),
          ...(String(entry.issueTitle ?? "").trim() ? { issueTitle: String(entry.issueTitle).trim() } : {}),
          ...(String(entry.issueUrl ?? "").trim() ? { issueUrl: String(entry.issueUrl).trim() } : {}),
          ...(Number.isSafeInteger(prNumber) && prNumber > 0 ? { prNumber } : {}),
          ...(String(entry.baseSha ?? "").trim() ? { baseSha: String(entry.baseSha).trim() } : {}),
          ...(String(entry.headSha ?? "").trim() ? { headSha: String(entry.headSha).trim() } : {}),
          ...(String(entry.correlationId ?? "").trim() ? { correlationId: String(entry.correlationId).trim() } : {}),
          ...(String(entry.lastError ?? "").trim() ? { lastError: String(entry.lastError).trim() } : {}),
        };
        const card: ChatItem = {
          id: messageId,
          role: "system",
          kind: "agent_handoff",
          content,
          ts: cardTs,
          agentHandoff,
          ...(handoffTiming ? { turnTiming: handoffTiming } : {}),
        };
        const existingIndex = rt.messages.value.findIndex((message) => message.id === messageId);
        if (existingIndex >= 0) {
          removePendingHandoff(messageId);
          const currentRevision = Number(rt.messages.value[existingIndex]?.agentHandoff?.transitionRevision ?? 0);
          const incomingRevision = Number(card.agentHandoff?.transitionRevision ?? 0);
          if (incomingRevision >= currentRevision) {
            const existingCard = rt.messages.value[existingIndex];
            const preservedTs = existingCard?.ts;
            const existingSettled =
              existingCard?.turnTiming && existingCard.turnTiming.status !== "running"
                ? existingCard.turnTiming
                : undefined;
            const sameAttemptSettled =
              Boolean(existingSettled) &&
              (handoffTiming === undefined ||
                (existingSettled!.startedAt !== undefined &&
                  handoffTiming.startedAt !== undefined &&
                  existingSettled!.startedAt === handoffTiming.startedAt));
            const resolvedTiming = sameAttemptSettled ? existingSettled : handoffTiming;
            const nextCard: ChatItem = {
              ...card,
              ...(preservedTs ? { ts: preservedTs } : {}),
              ...(resolvedTiming ? { turnTiming: resolvedTiming } : {}),
            };
            rt.messages.value = rt.messages.value.map((message, index) => index === existingIndex ? nextCard : message);
          }
        } else if (status === "pending") {
          snapshotPendingIds.add(messageId);
          const pendingRef = rt.pendingAgentHandoffs;
          if (pendingRef) {
            const pendingItem = { ...agentHandoff, content, ts: cardTs };
            const pendingIndex = pendingRef.value.findIndex((item) => item.messageId === messageId);
            if (pendingIndex >= 0) {
              const currentRevision = Number(pendingRef.value[pendingIndex]?.transitionRevision ?? 0);
              const incomingRevision = Number(agentHandoff.transitionRevision ?? 0);
              if (incomingRevision >= currentRevision) {
                pendingRef.value = pendingRef.value.map((item, index) =>
                  index === pendingIndex ? pendingItem : item,
                );
              }
            } else {
              pendingRef.value = [...pendingRef.value, pendingItem];
            }
          }
        } else if (status === "superseded") {
          removePendingHandoff(messageId);
        } else {
          removePendingHandoff(messageId);
          if (type === "agent_message_snapshot" && status !== "running") {
            insertHandoffChronologically(card);
          } else {
            pushMessageBeforeLive(card, rt);
          }
        }
      }
      if (type === "agent_message_snapshot") {
        const pendingRef = rt.pendingAgentHandoffs;
        if (pendingRef) {
          const nextPending = pendingRef.value.filter((item) =>
            snapshotPendingIds.has(item.messageId),
          );
          if (nextPending.length !== pendingRef.value.length) {
            pendingRef.value = nextPending;
          }
        }
      }
      return;
    }

    if (type === "agents") {
      const rec = msg as Record<string, unknown>;
      const sequence = Number(rec.seq);
      if (Number.isFinite(sequence) && sequence > 0) {
        // Agent availability is current-state data supplied by the unsequenced
        // bootstrap/live snapshot. Older ADS versions persisted these snapshots,
        // so replaying one can remove newly added agents and strand the selector.
        return;
      }
      const activeAgentId = String((msg as { activeAgentId?: unknown }).activeAgentId ?? rec["active_agent_id"] ?? "").trim();
      const agentsRaw = (msg as { agents?: unknown }).agents ?? rec["agents"];
      const agents = (Array.isArray(agentsRaw) ? agentsRaw : [])
        .map((entry) => {
          const obj = entry && typeof entry === "object" ? (entry as Record<string, unknown>) : null;
          if (!obj) return null;
          const id = String(obj.id ?? obj.agentId ?? obj.agent_id ?? "").trim();
          if (!id) return null;
          const name = String(obj.name ?? obj.agentName ?? obj.agent_name ?? id).trim() || id;
          const ready = Boolean(obj.ready);
          const error = typeof obj.error === "string" && obj.error.trim() ? obj.error.trim() : undefined;
          const rawEmail = obj.accountEmail ?? obj.account_email;
          const accountEmail = typeof rawEmail === "string" && rawEmail.trim() ? rawEmail.trim() : undefined;
          const rawTier = obj.tier;
          const tier = typeof rawTier === "string" && rawTier.trim() ? rawTier.trim() : undefined;
          const verification = normalizeAgyVerificationChallenge(obj.verification);
          const usageQuota = normalizeAgyUsageQuotaSnapshot(obj.usageQuota ?? obj.usage_quota);
          return {
            id,
            name,
            ready,
            error,
            ...(accountEmail ? { accountEmail } : {}),
            ...(tier ? { tier } : {}),
            ...(verification ? { verification } : {}),
            ...(usageQuota ? { usageQuota } : {}),
          };
        })
        .filter(Boolean) as Array<{
          id: string;
          name: string;
          ready: boolean;
          error?: string;
          accountEmail?: string;
          tier?: string;
          verification?: ReturnType<typeof normalizeAgyVerificationChallenge>;
          usageQuota?: AgyUsageQuotaSnapshot | null;
        }>;

      const previousActiveAgentId = String(rt.activeAgentId.value ?? "").trim();
      rt.availableAgents.value = agents;
      if (activeAgentId) {
        rt.activeAgentId.value = activeAgentId;
      } else if (!previousActiveAgentId) {
        const readyFallback = agents.find((agent) => agent.ready)?.id ?? "";
        if (readyFallback) {
          rt.activeAgentId.value = readyFallback;
        }
      }

      if (Object.prototype.hasOwnProperty.call(rec, "threadId")) {
        const threadId = String((msg as { threadId?: unknown }).threadId ?? "").trim();
        clearThreadWarningIfCurrent(threadId);
        rt.activeThreadId.value = threadId || null;
      }
      const nextActiveAgentId = String(rt.activeAgentId.value ?? "").trim();
      if (Object.prototype.hasOwnProperty.call(rec, "contextUsage")) {
        setContextUsage(normalizeLaneContextUsage(rec.contextUsage));
      } else if (previousActiveAgentId && nextActiveAgentId && nextActiveAgentId !== previousActiveAgentId) {
        setContextUsage(null);
      }
      if (
        String(rec.effectiveModel ?? "").trim() ||
        String(rec.effectiveModelReasoningEffort ?? "").trim()
      ) {
        applyEffectiveState(rec);
      } else if (previousActiveAgentId && nextActiveAgentId && nextActiveAgentId !== previousActiveAgentId) {
        const sessionId = String(rt.projectSessionId ?? "").trim();
        const chatSessionId = String(rt.chatSessionId ?? "").trim() || "main";
        if (sessionId && rt.modelId) {
          const storedModelId = readModelIdPreference(sessionId, chatSessionId, nextActiveAgentId);
          rt.modelId.value = storedModelId !== null ? normalizeModelId(storedModelId) : "auto";
        }
        if (sessionId && rt.modelReasoningEffort) {
          const storedEffort = readReasoningEffortPreference(sessionId, preferenceLane, nextActiveAgentId, chatSessionId);
          if (storedEffort !== null) {
            rt.modelReasoningEffort.value = normalizeReasoningEffort(storedEffort);
          }
        }
      }
      return;
    }

    if (type === "ack") {
      const id = String(msg.client_message_id ?? "").trim();
      const rawStatus = String(msg.queue_status ?? "queued");
      const rawError = String(msg.error ?? "");
      // Read the acknowledged prompt before any terminal mark: consumption
      // rewrites the outbox and would erase the replay evidence below.
      const acknowledged = id ? clearPendingPrompt(rt, id) : null;
      if (id) {
        if (acknowledged?.retryOriginal && msg.duplicate !== true) {
          const refreshedExecution = {
            ...(acknowledged.agentId ? { agentId: acknowledged.agentId } : {}),
            ...(acknowledged.model ? { model: acknowledged.model } : {}),
            ...(acknowledged.modelReasoningEffort
              ? { modelReasoningEffort: acknowledged.modelReasoningEffort }
              : {}),
          };
          clearUserBubbleDeliveryState(id, {
            replaceExecution: true,
            execution: refreshedExecution,
          });
        } else {
          clearUserBubbleDeliveryState(id);
        }
      }
      // A replay the server refused arrives as a duplicate ack: explain the
      // rejection instead of letting the retried turn vanish silently.
      if (id && msg.duplicate === true && acknowledged?.replayIncomplete) {
        const reason = String(msg.reason ?? "").trim();
        rt.laneStatus.value = {
          kind: "info",
          message: reason === "turn_already_completed"
            ? "该轮已完成，无需重试。"
            : "该轮正在执行或排队中，无需重复重试。",
        };
      }
      if (id && (rawStatus === "running" || rawStatus === "completed" || rawStatus === "consumed" || Number(msg.queue_attempts) > 0)) {
        markPromptConsumed(rt, id);
      } else if (id && rawStatus === "cancelled") {
        markPromptCancelled(rt, id);
      }
      const existing = id
        ? rt.queuedPrompts.value.find((prompt) => prompt.clientMessageId === id)
        : undefined;
      const queued = existing ?? (id && acknowledged
        ? {
            id: `server-${id}`,
            clientMessageId: id,
            text: acknowledged.text,
            images: [],
            createdAt: acknowledged.createdAt,
            agentId: acknowledged.agentId,
            model: acknowledged.model,
            modelReasoningEffort: acknowledged.modelReasoningEffort,
          }
        : undefined);
      if (queued) {
        if (rawStatus === "completed") {
          rt.queuedPrompts.value = rt.queuedPrompts.value.filter((prompt) => prompt.clientMessageId !== id);
        } else if (rawStatus === "failed" && isUserAbortFailure(rawError)) {
          if (existing) removeQueuedPrompt(existing.id, rt);
        } else if (rawStatus === "running") {
          rt.queuedPrompts.value = rt.queuedPrompts.value.filter((prompt) => prompt.clientMessageId !== id);
        } else if (existing) {
          rt.queuedPrompts.value = rt.queuedPrompts.value.map((prompt) =>
              prompt.clientMessageId === id
                ? {
                    ...prompt,
                    deliveryStatus: rawStatus === "running" || rawStatus === "failed" ? rawStatus : "queued",
                    queueError: rawStatus === "failed" ? rawError || prompt.queueError : prompt.queueError,
                    serverQueueTracked: true,
                    restoredFromStorage: false,
                    replayIncomplete: false,
                    // The ack frame carries no generation: the row was just
                    // accepted into the lane this socket is on. The authoritative
                    // value arrives with the prompt_queue event.
                    queueLaneGeneration: Number(rt.laneGeneration ?? prompt.queueLaneGeneration) || undefined,
                  }
                : prompt,
            );
        } else if (
          !(rt.dismissedPromptIds?.has(id) ?? false)
          && !(rt.consumedPromptIds?.has(id) ?? false)
          && !(rt.cancelledPromptIds?.has(id) ?? false)
          && !(rt.retiredPromptIds?.has(id) ?? false)
          && !shouldSuppressQueueCard(rt, id, acknowledged, rawStatus, rawError)
        ) {
          rt.queuedPrompts.value = [
            ...rt.queuedPrompts.value,
            {
              ...queued,
              deliveryStatus: rawStatus === "running" || rawStatus === "failed" ? rawStatus : "queued",
              queueError: rawStatus === "failed" ? String(msg.error ?? "") || undefined : undefined,
              serverQueueTracked: true,
              queueLaneGeneration: Number(rt.laneGeneration) || undefined,
            },
          ];
        }
      }
      if (id && rt.pendingAckClientMessageId === id) {
        rt.pendingAckClientMessageId = null;
      }
      return;
    }

    if (type === "prompt_reconcile_result") {
      const identities = Array.isArray(msg.identities)
        ? msg.identities.filter((entry): entry is { clientMessageId: string; disposition: string; retryable?: boolean } => {
            if (!entry || typeof entry !== "object" || Array.isArray(entry)) return false;
            const record = entry as Record<string, unknown>;
            return Boolean(String(record.clientMessageId ?? "").trim() && String(record.disposition ?? "").trim());
          }).map((entry) => ({
            clientMessageId: String(entry.clientMessageId).trim(),
            disposition: String(entry.disposition),
            ...(entry.retryable === true ? { retryable: true } : {}),
          }))
        : [];
      applyPromptReconciliation(rt, identities);
      return;
    }

    if (type === "prompt_reconcile_error") {
      rt.wsError.value = String(msg.message ?? "Prompt reconciliation failed");
      return;
    }

    if (type === "subagent") {
      if (isStaleRuntimePayload(msg as Record<string, unknown>)) return;
      const revisionRaw = Number((msg as { revision?: unknown }).revision);
      const revision = Number.isFinite(revisionRaw) ? Math.floor(revisionRaw) : undefined;
      const metadataOnly = (msg as { metadataOnly?: unknown }).metadataOnly === true;
      const subagent = parseSubagentCardData((msg as { subagent?: unknown }).subagent, revision);
      if (!subagent) return;
      const itemId = subagentCardItemId(subagent);
      const ts = finiteTimestamp((msg as { ts?: unknown }).ts) ?? subagent.completedAt ?? subagent.startedAt ?? Date.now();
      const streaming = subagent.status === "running";
      const existing = rt.messages.value;
      const existingIndex = existing.findIndex((m) => m.id === itemId);
      const card: ChatItem = {
        id: itemId,
        role: "system",
        kind: "subagent",
        content: subagent.summary ?? subagent.title,
        streaming,
        subagent,
        ts,
      };
      if (existingIndex >= 0) {
        const currentRevision = Number(existing[existingIndex]?.subagent?.revision ?? 0);
        if (revision !== undefined && currentRevision > 0 && revision < currentRevision) {
          return;
        }
        if (!metadataOnly) {
          sealActiveStreamingAssistant?.(rt);
        }
        const refreshed = rt.messages.value;
        const refreshedIndex = refreshed.findIndex((m) => m.id === itemId);
        if (refreshedIndex >= 0) {
          const prevSub = refreshed[refreshedIndex]?.subagent;
          const reopenedToRunning =
            prevSub !== undefined && prevSub.status !== "running" && subagent.status === "running";
          const mergedSteps = prevSub
            ? (subagent.steps.length > 0 ? subagent.steps : prevSub.steps)
            : subagent.steps;
          const hasExplicitStepCount =
            subagent.stepCount !== undefined || prevSub?.stepCount !== undefined;
          const mergedStepCount = hasExplicitStepCount
            ? Math.max(subagent.stepCount ?? 0, prevSub?.stepCount ?? 0, mergedSteps.length)
            : undefined;
          const mergedSub: SubagentCardData = prevSub
            ? {
                ...prevSub,
                ...subagent,
                prompt: subagent.prompt ?? prevSub.prompt,
                runtimeId: subagent.runtimeId ?? prevSub.runtimeId,
                modelId: subagent.modelId ?? prevSub.modelId,
                reasoningEffort: subagent.reasoningEffort ?? prevSub.reasoningEffort,
                transcriptMode: subagent.transcriptMode ?? prevSub.transcriptMode,
                readOnly: subagent.readOnly ?? prevSub.readOnly,
                startedAt: subagent.startedAt ?? prevSub.startedAt,
                completedAt: reopenedToRunning ? undefined : (subagent.completedAt ?? prevSub.completedAt),
                elapsedMs: reopenedToRunning ? undefined : (subagent.elapsedMs ?? prevSub.elapsedMs),
                summary: reopenedToRunning ? subagent.summary : (subagent.summary ?? prevSub.summary),
                output: reopenedToRunning ? subagent.output : (subagent.output ?? prevSub.output),
                steps: mergedSteps,
                ...(mergedStepCount !== undefined ? { stepCount: mergedStepCount } : {}),
              }
            : subagent;
          const next = refreshed.slice();
          next[refreshedIndex] = {
            ...refreshed[refreshedIndex]!,
            ...card,
            content: mergedSub.summary ?? mergedSub.title,
            subagent: mergedSub,
          };
          rt.messages.value = next;
        }
      } else {
        if (!metadataOnly) {
          sealActiveStreamingAssistant?.(rt);
        }
        pushMessageBeforeLive(card, rt);
      }
      return;
    }

    if (type === "agent_message_retry_error") {
      rt.wsError.value = String(msg.message ?? "Agent handoff retry failed");
      return;
    }

    if (type === "agent_message_retry_ack") return;

    if (type === "prompt_queue_cancelled") {
      const clientMessageId = String(msg.clientMessageId ?? msg.client_message_id ?? "").trim();
      if (!clientMessageId) return;
      const wasQuotaResume = rt.queuedPrompts.value.some(
        (prompt) => prompt.clientMessageId === clientMessageId && prompt.resumeOrigin === "quota_reset",
      );
      markPromptCancelled(rt, clientMessageId);
      clearPendingPrompt(rt, clientMessageId);
      clearUserBubbleDeliveryState(clientMessageId);
      if (rt.pendingAckClientMessageId === clientMessageId) {
        rt.pendingAckClientMessageId = null;
      }
      if (
        wasQuotaResume &&
        rt.laneStatus.value?.kind === "info" &&
        rt.laneStatus.value.message.includes("自动恢复")
      ) {
        rt.laneStatus.value = null;
      }
      return;
    }

    if (type === "prompt_queue_snapshot" || type === "prompt_queue") {
      const entries = type === "prompt_queue_snapshot"
        ? (Array.isArray(msg.entries) ? msg.entries : [])
        : (msg.entry && typeof msg.entry === "object" ? [msg.entry] : []);
      const activeIds = new Set<string>();
      const runningClientMessageIds = new Set<string>();
      let terminalCurrentGenEntry: { clientMessageId: string; status: "completed" | "failed" } | null = null;
      for (const raw of entries) {
        if (!raw || typeof raw !== "object") continue;
        const record = raw as Record<string, unknown>;
        const clientMessageId = String(record.clientMessageId ?? "").trim();
        if (!clientMessageId) continue;
        clearUserBubbleDeliveryState(clientMessageId);
        const status = String(record.status ?? "queued") as "queued" | "running" | "failed" | "completed";
        const lastError = String(record.lastError ?? "");
        const entryGeneration = Number(record.laneGeneration);
        const matchesCurrentGeneration =
          !(entryGeneration > 0 && Number(rt.laneGeneration) > 0 && entryGeneration !== Number(rt.laneGeneration));
        if (matchesCurrentGeneration) {
          const startedAt = finiteTimestamp(record.startedAt ?? record.started_at);
          const completedAt = finiteTimestamp(record.completedAt ?? record.completed_at);
          if (status === "running") {
            runningClientMessageIds.add(clientMessageId);
            if (startedAt !== undefined) {
              applyTurnTimingToMessage(clientMessageId, { startedAt, status: "running" });
            }
          } else if (status === "completed") {
            terminalCurrentGenEntry = { clientMessageId, status };
            if (startedAt !== undefined && completedAt !== undefined) {
              const clampedCompletedAt = Math.max(startedAt, completedAt);
              applyTurnTimingToMessage(
                clientMessageId,
                {
                  startedAt,
                  completedAt: clampedCompletedAt,
                  elapsedMs: clampedCompletedAt - startedAt,
                  status: "completed",
                },
                { onlyIfUnsettled: true },
              );
            }
          } else if (status === "failed") {
            terminalCurrentGenEntry = { clientMessageId, status };
            if (startedAt !== undefined && completedAt !== undefined) {
              const clampedCompletedAt = Math.max(startedAt, completedAt);
              applyTurnTimingToMessage(
                clientMessageId,
                {
                  startedAt,
                  completedAt: clampedCompletedAt,
                  elapsedMs: clampedCompletedAt - startedAt,
                  status: isUserAbortFailure(lastError) ? "stopped" : "failed",
                },
                { onlyIfUnsettled: true },
              );
            }
          }
        }
        // A reconnect snapshot describes the old failed attempt, not the
        // explicit retry still waiting in this client's offline outbox.
        if (status === "failed" && Number(record.laneGeneration) === Number(rt.laneGeneration)
          && rt.queuedPrompts.value.some((prompt) => prompt.clientMessageId === clientMessageId && isUnsentTurnRetry(prompt))) {
          activeIds.add(clientMessageId);
          continue;
        }
        if (
          matchesCurrentGeneration &&
          status === "running" &&
          rt.laneStatus.value?.kind === "info" &&
          rt.laneStatus.value.message.includes("自动恢复")
        ) {
          rt.laneStatus.value = null;
        }
        if (status === "running" || status === "completed" || Number(record.attempts) > 0) {
          markPromptConsumed(rt, clientMessageId);
        }
        const acknowledged = clearPendingPrompt(rt, clientMessageId);
        const aborted = status === "failed" && isUserAbortFailure(lastError);
        // A card the user explicitly removed stays removed even though the
        // durable row is still on the server.
        if (rt.dismissedPromptIds?.has(clientMessageId)) continue;
        if (rt.consumedPromptIds?.has(clientMessageId)) continue;
        if (rt.cancelledPromptIds?.has(clientMessageId) || rt.retiredPromptIds?.has(clientMessageId)) continue;
        if (!matchesCurrentGeneration) {
          markPromptRetired(rt, clientMessageId);
          continue;
        }
        // An interrupted turn is a cancellation, not a pending failure. Drop the
        // card instead of parking a failed row above the composer that no lane
        // will ever pick up again.
        if (aborted) {
          const card = rt.queuedPrompts.value.find((prompt) => prompt.clientMessageId === clientMessageId);
          if (card) removeQueuedPrompt(card.id, rt);
          continue;
        }
        if (status === "running") {
          rt.queuedPrompts.value = rt.queuedPrompts.value.filter(
            (prompt) => prompt.clientMessageId !== clientMessageId,
          );
          continue;
        }
        activeIds.add(clientMessageId);
        const existing = rt.queuedPrompts.value.find((prompt) => prompt.clientMessageId === clientMessageId);
        if (status === "completed") {
          rt.queuedPrompts.value = rt.queuedPrompts.value.filter((prompt) => prompt.clientMessageId !== clientMessageId);
          continue;
        }
        const notBeforeMs = finiteTimestamp(record.notBeforeMs ?? record.not_before_ms);
        const resumeOrigin = String(record.resumeOrigin ?? "").trim() || undefined;
        const resumeMode = String(record.resumeMode ?? "").trim() || undefined;
        const resumeAttemptRaw = Number(record.resumeAttempt);
        const resumeAttempt =
          Number.isFinite(resumeAttemptRaw) && resumeAttemptRaw > 0
            ? Math.floor(resumeAttemptRaw)
            : undefined;
        const maxResumeAttemptsRaw = Number(record.maxResumeAttempts);
        const maxResumeAttempts =
          Number.isFinite(maxResumeAttemptsRaw) && maxResumeAttemptsRaw > 0
            ? Math.floor(maxResumeAttemptsRaw)
            : undefined;
        const quotaResetNotice = String(record.quotaResetNotice ?? "").trim() || undefined;

        if (
          status === "queued" &&
          resumeOrigin === "quota_reset" &&
          notBeforeMs !== undefined &&
          rt.laneStatus.value?.kind === "info" &&
          rt.laneStatus.value.message.includes("自动恢复")
        ) {
          const formattedTime = formatQuotaLocalTime(notBeforeMs);
          if (formattedTime) {
            rt.laneStatus.value = {
              kind: "info",
              message: `额度已耗尽，将于 ${formattedTime} 自动恢复`,
            };
          }
        }
        if (existing) {
          rt.queuedPrompts.value = rt.queuedPrompts.value.map((prompt) => prompt.clientMessageId === clientMessageId
            ? {
                ...prompt,
                deliveryStatus: status,
                queuePosition: Number(record.position) || prompt.queuePosition,
                queueAttempts: Number(record.attempts) || prompt.queueAttempts,
                queueError: String(record.lastError ?? ""),
                serverQueueTracked: true,
                restoredFromStorage: false,
                replayIncomplete: false,
                queueLaneGeneration: Number(record.laneGeneration) || prompt.queueLaneGeneration,
                notBeforeMs,
                resumeOrigin: resumeOrigin ?? prompt.resumeOrigin,
                resumeMode: resumeMode ?? prompt.resumeMode,
                resumeAttempt: resumeAttempt ?? prompt.resumeAttempt,
                maxResumeAttempts: maxResumeAttempts ?? prompt.maxResumeAttempts,
                quotaResetNotice: quotaResetNotice ?? prompt.quotaResetNotice,
              }
            : prompt);
          continue;
        }
        if (record.origin !== "system" && !shouldSuppressQueueCard(rt, clientMessageId, acknowledged, status, lastError)) {
          const text = firstWireText(
            rt.messages.value.find((message) => message.id === clientMessageId)?.content,
            record.text,
            resumeOrigin === "quota_reset" ? "Auto-resumed after Antigravity quota reset" : "",
          ).trim();
          if (!text) continue;
          rt.queuedPrompts.value = [...rt.queuedPrompts.value, {
            id: `server-${clientMessageId}`,
            clientMessageId,
            text,
            images: [],
            createdAt: Number(record.createdAt) || Date.now(),
            deliveryStatus: status,
            queuePosition: Number(record.position) || undefined,
            queueAttempts: Number(record.attempts) || undefined,
            queueError: String(record.lastError ?? "") || undefined,
            serverQueueTracked: true,
            queueLaneGeneration: Number(record.laneGeneration) || undefined,
            notBeforeMs,
            resumeOrigin,
            resumeMode,
            resumeAttempt,
            maxResumeAttempts,
            quotaResetNotice,
          }];
        }
      }

      const reconcileIdleFromPromptQueue = (options: {
        keepRunningIds: Set<string>;
        terminalClientMessageId?: string;
        preserveErrorStatus?: boolean;
      }): void => {
        const wasWorking = rt.busy.value || rt.turnInFlight;
        const terminalId = options.terminalClientMessageId?.trim() ?? "";
        const pendingAckId = String(rt.pendingAckClientMessageId ?? "").trim();
        const hasOtherPendingAck = Boolean(pendingAckId && pendingAckId !== terminalId);
        const keepIds = hasOtherPendingAck
          ? new Set([...options.keepRunningIds, pendingAckId])
          : options.keepRunningIds;
        clearStaleRunningTurnTimings({ keepIds, onlyRole: "user" });
        const hasRunningAgentHandoff = rt.messages.value.some(
          (message) => message.kind === "agent_handoff" && message.turnTiming?.status === "running",
        );
        if (keepIds.size > 0 || hasRunningAgentHandoff || !wasWorking) {
          return;
        }
        if (finiteSequence((msg as Record<string, unknown>).seq) !== null) {
          markTurnTerminal(msg as Record<string, unknown>);
        }
        recoveredBackendActivitySeen = false;
        clearTransientRetryNotice();
        cancelPendingResume(rt);
        rt.busy.value = false;
        rt.turnInFlight = false;
        rt.turnHasPatch = false;
        clearStreamTracking();
        resetTurnPatchSummary();
        if (!rt.resumeReplacePending && !rt.awaitingBootstrapHistory) {
          rt.inputLocked.value = false;
        }
        if (rt.laneStatus.value?.kind === "progress") {
          rt.laneStatus.value = null;
        }
        if (terminalId && rt.pendingAckClientMessageId === terminalId) {
          rt.pendingAckClientMessageId = null;
        }
        clearStepLive(rt);
        finalizeCommandBlock(rt);
        finalizeAssistant("", rt);
        if (!rt.awaitingBootstrapHistory) {
          void flushQueuedPrompts(rt, {
            preserveErrorStatus: options.preserveErrorStatus,
          });
        }
      };

      if (type === "prompt_queue_snapshot") {
        rt.queuedPrompts.value = rt.queuedPrompts.value.map((prompt) =>
          !activeIds.has(prompt.clientMessageId) &&
          !prompt.serverQueueTracked &&
          prompt.deliveryStatus !== "failed" &&
          (prompt.deliveryStatus === undefined ||
            prompt.deliveryStatus === "awaiting_ack" ||
            prompt.deliveryStatus === "queued" ||
            prompt.restoredFromStorage ||
            prompt.replayIncomplete)
            ? { ...prompt, deliveryStatus: "offline", serverQueueTracked: false }
            : prompt,
        );
        const dismissed = rt.dismissedPromptIds ?? new Set<string>();
        const filtered = rt.queuedPrompts.value.filter(
          (prompt) => !dismissed.has(prompt.clientMessageId)
            && (
              prompt.deliveryStatus === "offline" ||
              (!prompt.serverQueueTracked && prompt.deliveryStatus === "failed") ||
              activeIds.has(prompt.clientMessageId)
            ),
        );
        const serverOrder = new Map<string, number>();
        let orderIdx = 0;
        for (const raw of entries) {
          if (!raw || typeof raw !== "object") continue;
          const id = String((raw as Record<string, unknown>).clientMessageId ?? "").trim();
          if (id && !serverOrder.has(id)) {
            serverOrder.set(id, orderIdx++);
          }
        }
        rt.queuedPrompts.value = filtered
          .map((prompt, idx) => ({
            prompt,
            rank: serverOrder.get(prompt.clientMessageId) ?? Number.MAX_SAFE_INTEGER,
            idx,
          }))
          .sort((a, b) => (a.rank !== b.rank ? a.rank - b.rank : a.idx - b.idx))
          .map((entry) => entry.prompt);
        reconcileIdleFromPromptQueue({ keepRunningIds: runningClientMessageIds });
      } else {
        if (Array.isArray(msg.entries) && msg.entries.length > 0) {
          const serverOrder = new Map<string, number>();
          let orderIdx = 0;
          for (const raw of msg.entries as unknown[]) {
            if (!raw || typeof raw !== "object") continue;
            const id = String((raw as Record<string, unknown>).clientMessageId ?? "").trim();
            if (id && !serverOrder.has(id)) {
              serverOrder.set(id, orderIdx++);
            }
          }
          if (serverOrder.size > 0) {
            rt.queuedPrompts.value = rt.queuedPrompts.value
              .map((prompt, idx) => ({
                prompt,
                rank: serverOrder.get(prompt.clientMessageId) ?? Number.MAX_SAFE_INTEGER,
                idx,
              }))
              .sort((a, b) => (a.rank !== b.rank ? a.rank - b.rank : a.idx - b.idx))
              .map((entry) => entry.prompt);
          }
        }
        if (terminalCurrentGenEntry) {
          const hasAuthoritativeEntriesList = Array.isArray(msg.entries);
          if (hasAuthoritativeEntriesList) {
            for (const raw of msg.entries as unknown[]) {
              if (!raw || typeof raw !== "object") continue;
              const record = raw as Record<string, unknown>;
              const id = String(record.clientMessageId ?? "").trim();
              if (!id || id === terminalCurrentGenEntry.clientMessageId) continue;
              const entryStatus = String(record.status ?? "").trim();
              const entryGen = Number(record.laneGeneration);
              const sameGen = !(entryGen > 0 && Number(rt.laneGeneration) > 0 && entryGen !== Number(rt.laneGeneration));
              if (sameGen && entryStatus === "running") {
                runningClientMessageIds.add(id);
              }
            }
          }
          const otherRunningUserIds = !hasAuthoritativeEntriesList
            ? rt.messages.value
                .filter(
                  (message) =>
                    message.role === "user" &&
                    message.turnTiming?.status === "running" &&
                    message.id !== terminalCurrentGenEntry!.clientMessageId,
                )
                .map((message) => message.id)
            : [];
          for (const id of otherRunningUserIds) {
            runningClientMessageIds.add(id);
          }
          reconcileIdleFromPromptQueue({
            keepRunningIds: runningClientMessageIds,
            terminalClientMessageId: terminalCurrentGenEntry.clientMessageId,
            preserveErrorStatus: terminalCurrentGenEntry.status === "failed",
          });
        }
      }
      return;
    }

    if (type === "welcome") {
      const serverNow = finiteTimestamp((msg as { serverNowMs?: unknown }).serverNowMs);
      if (serverNow !== undefined) {
        const offset = serverNow - Date.now();
        if (rt.serverClockOffsetMs) {
          rt.serverClockOffsetMs.value = offset;
        } else {
          rt.serverClockOffsetMs = { value: offset } as ProjectRuntime["serverClockOffsetMs"];
        }
      }
      let nextPath = "";
      let wsState: WorkspaceState | null = null;
      const maybeWorkspace = msg.workspace;
      if (maybeWorkspace && typeof maybeWorkspace === "object") {
        wsState = maybeWorkspace as WorkspaceState;
        nextPath = String(wsState.path ?? "").trim();
        if (nextPath) rt.workspacePath.value = nextPath;
      }

      const inFlight = (msg as { inFlight?: unknown }).inFlight;
      if (typeof inFlight === "boolean") {
        rt.busy.value = inFlight;
        rt.turnInFlight = inFlight;
        if (inFlight) {
          if (!rt.resumeReplacePending && !rt.awaitingBootstrapHistory) {
            rt.inputLocked.value = false;
          }
          rt.laneStatus.value = { kind: "progress", message: "上一轮仍在执行，正在等待后端结果…" };
        } else {
          clearStaleRunningTurnTimings();
          if (!rt.resumeReplacePending) {
            rt.inputLocked.value = false;
            if (rt.laneStatus.value?.kind === "progress") {
              rt.laneStatus.value = null;
            }
          }
          rt.turnHasPatch = false;
        }
      }

      const rawServerThreadId = String(msg.threadId ?? "").trim();
      const serverChatSessionId = String(msg.chatSessionId ?? "").trim();
      if (serverChatSessionId) {
        rt.chatSessionId = serverChatSessionId;
      }
      applyEffectiveState(msg as Record<string, unknown>);
      const handshakeReset = Boolean(msg.reset);
      if (handshakeReset) {
        terminalFenceActive = false;
        terminalFenceSeq = 0;
        welcomeHydratedContextUsage = true;
        setContextUsage(null);
      } else if (Object.prototype.hasOwnProperty.call(msg, "contextUsage")) {
        welcomeHydratedContextUsage = true;
        setContextUsage(normalizeLaneContextUsage((msg as { contextUsage?: unknown }).contextUsage));
      }
      const contextMode = String(msg.contextMode ?? "").trim();
      const bootstrapHistory = (msg as { bootstrapHistory?: unknown }).bootstrapHistory === true;
      const completedClientMessageIds = new Set(
        (Array.isArray((msg as { completedClientMessageIds?: unknown }).completedClientMessageIds)
          ? (msg as { completedClientMessageIds: unknown[] }).completedClientMessageIds
          : [])
          .map((value) => String(value ?? "").trim())
          .filter(Boolean),
      );
      reconcilePendingPromptsByClientMessageIds(completedClientMessageIds, true);
      const resumeRequestWasLost =
        rt.resumeReplacePending &&
        inFlight === false &&
        contextMode === "fresh" &&
        !rawServerThreadId;
      if (resumeRequestWasLost) {
        cancelPendingResume(rt);
        rt.laneStatus.value = { kind: "error", message: "恢复请求未确认，请重试。" };
      }
      rt.awaitingBootstrapHistory =
        !handshakeReset &&
        msg.historyMode !== "resume" &&
        (contextMode === "thread_resumed" ||
          contextMode === "history_injection" ||
          Boolean(rawServerThreadId) ||
          inFlight === true ||
          bootstrapHistory) &&
        rt.queuedPrompts.value.length > 0;
      if (rt.awaitingBootstrapHistory) {
        rt.inputLocked.value = true;
      }
      const serverThreadId = contextMode === "fresh" ? "" : rawServerThreadId;
      const prevThreadId = String(rt.activeThreadId.value ?? "").trim();
      const hasStaleLocalContinuity = Boolean(prevThreadId) || rt.messages.value.length > 0;
      if (handshakeReset) {
        pendingTurnTimingByMessageId.clear();
        resetTurnPatchSummary();
        threadReset(rt, {
          notice: "上下文线程已重置。为避免误导，聊天历史已清空。",
          warning: null,
          keepLatestTurn: false,
          clearBackendHistory: false,
          resetThreadId: true,
          source: "welcome_reset",
        });
      } else if (contextMode === "history_injection" && hasStaleLocalContinuity) {
        if (showsContextRestoreNotices) rt.threadWarning.value = HISTORY_INJECTION_NOTICE;
      } else if (prevThreadId && serverThreadId && prevThreadId !== serverThreadId) {
        rt.threadWarning.value =
          `后端线程已变化但没有显式重置标记（原=${prevThreadId}，现=${serverThreadId}）。` +
          "当前界面已保留，但模型上下文可能与聊天历史不一致。";
      } else {
        clearThreadWarningIfCurrent(serverThreadId);
      }
      rt.activeThreadId.value = serverThreadId || null;

      const current = projects.value.find((p) => p.id === pid) ?? null;
      if (current) {
        const desiredRoot = current.id !== "default" ? current.path.trim() : "";
        const shouldForceCd =
          Boolean(desiredRoot) &&
          rt.pendingCdRequestedPath == null &&
          (!current.initialized || (nextPath && nextPath !== desiredRoot));
        if (shouldForceCd) {
          rt.pendingCdRequestedPath = desiredRoot;
          wsInstance.send("command", { command: `/cd ${desiredRoot}`, silent: true });
          return;
        }
      }
      syncProjectFromWorkspaceState(current, nextPath, wsState);

      if (
        !rt.awaitingBootstrapHistory &&
        ((typeof inFlight === "boolean" && !inFlight) || (typeof inFlight !== "boolean" && !rt.turnInFlight))
      ) {
        void flushQueuedPrompts(rt);
      }
      return;
    }

    if (type === "workspace") {
      const data = msg.data;
      if (data && typeof data === "object") {
        const wsState = data as WorkspaceState;
        const nextPath = String(wsState.path ?? "").trim();
        if (nextPath) rt.workspacePath.value = nextPath;

        if (rt.pendingCdRequestedPath) {
          const current = projects.value.find((p) => p.id === pid) ?? null;
          syncProjectFromWorkspaceState(current, nextPath, wsState);
          rt.pendingCdRequestedPath = null;
          return;
        }
        const current = projects.value.find((p) => p.id === pid) ?? null;
        syncProjectFromWorkspaceState(current, nextPath, wsState);
      }
      return;
    }

    if (type === "thread_reset") {
      terminalFenceActive = false;
      terminalFenceSeq = 0;
      pendingTurnTimingByMessageId.clear();
      resetTurnPatchSummary();
      rt.awaitingBootstrapHistory = false;
      setContextUsage(null);
      threadReset(rt, {
        notice: "上下文线程已重置。为避免误导，聊天历史已清空。",
        warning: null,
        keepLatestTurn: false,
        clearBackendHistory: false,
        resetThreadId: true,
        source: "thread_reset_signal",
      });
      return;
    }

    if (type === "session_list_result") {
      const rec = msg as Record<string, unknown>;
      rt.resumableSessionsBusy.value = false;
      const error = typeof rec.error === "string" ? rec.error : null;
      rt.resumableSessionsError.value = error;
      const items = (Array.isArray(rec.items) ? (rec.items as ResumableSession[]) : []).map((entry) => {
        if (!entry || typeof entry !== "object") return entry;
        const normalizedUsage = normalizeLaneContextUsage(entry.contextUsage);
        return normalizedUsage ? { ...entry, contextUsage: normalizedUsage } : { ...entry, contextUsage: null };
      });
      // A cursor page extends the list; anything else replaces it. Dedupe by id
      // so a session that shifted between pages cannot appear twice.
      if (rec.appended === true) {
        const seen = new Set(rt.resumableSessions.value.map((entry) => entry.sessionId));
        rt.resumableSessions.value = [
          ...rt.resumableSessions.value,
          ...items.filter((entry) => !seen.has(entry.sessionId)),
        ];
      } else {
        rt.resumableSessions.value = items;
      }
      rt.resumableSessionsNextCursor.value =
        typeof rec.nextCursor === "string" && rec.nextCursor ? rec.nextCursor : null;
      const hidden = rec.hidden as
        | { singleTurn?: unknown; duplicates?: unknown; forks?: unknown }
        | undefined;
      rt.resumableSessionsHidden.value =
        hidden && typeof hidden === "object"
          ? {
              singleTurn: typeof hidden.singleTurn === "number" ? hidden.singleTurn : 0,
              duplicates: typeof hidden.duplicates === "number" ? hidden.duplicates : 0,
              forks: typeof hidden.forks === "number" ? hidden.forks : 0,
            }
          : null;
      if (!error && Array.isArray(rec.degraded) && rec.degraded.length > 0) {
        // A degraded source still returns rows; say so rather than implying the list is complete.
        rt.resumableSessionsError.value = "部分来源不可用，列表可能不完整";
      }
      return;
    }

    if (type === "session_reset") {
      if (consumeSessionReset && !consumeSessionReset(msg as Record<string, unknown>)) {
        return;
      }
      terminalFenceActive = false;
      terminalFenceSeq = 0;
      handleSharedSessionReset(msg as Record<string, unknown>);
      return;
    }

    if (type === "session_fallback") {
      // The provider lost the session mid-turn: this turn already ran without
      // the old context, so say so in the composer status surface.
      const rec = msg as Record<string, unknown>;
      const message = firstWireText(rec.message, rec.output, rec.text).trim();
      rt.laneStatus.value = {
        kind: "info",
        message: message || "原生会话已不存在，已改用新会话继续；下一轮会带上最近聊天历史。",
      };
      rt.threadWarning.value = null;
      return;
    }

    if (type === "usage") {
      const rec = msg as Record<string, unknown>;
      const eventAgentId = String(rec.agentId ?? rec.agent_id ?? "").trim().toLowerCase();
      const activeAgentId = String(rt.activeAgentId.value ?? "").trim().toLowerCase();
      if (eventAgentId && activeAgentId && eventAgentId !== activeAgentId) {
        return;
      }
      const seq = Number(rec.seq);
      if (Number.isFinite(seq) && seq > 0 && !eventAgentId && welcomeHydratedContextUsage) {
        // Pre-upgrade persisted `usage` events in `sync_events` omit `agentId`; once `welcome`
        // has hydrated authoritative `contextUsage`, ignore unstamped replayed rows.
        return;
      }
      const parsed = normalizeLaneContextUsage(rec);
      if (parsed) {
        const prevModel = rt.contextUsage?.value?.model ?? null;
        setContextUsage({
          used: parsed.used,
          size: parsed.size,
          ...(parsed.model ? { model: parsed.model } : prevModel ? { model: prevModel } : {}),
        });
      }
      return;
    }

    if (type === "context_injection") {
      if (!showsContextRestoreNotices) return;
      const rec = msg as Record<string, unknown>;
      const entryCount = Number(rec.entryCount);
      if (!Number.isFinite(entryCount) || entryCount <= 0) return;
      if (isHistoryInjectionWarning(rt.threadWarning.value)) {
        rt.threadWarning.value = null;
      }
      const earliestRaw = Number(rec.earliestTs);
      const earliestTs = Number.isFinite(earliestRaw) && earliestRaw > 0 ? earliestRaw : null;
      const sinceLabel = earliestTs ? ` (起自 ${new Date(earliestTs).toLocaleString()})` : "";
      const content = `已注入最近 ${Math.floor(entryCount)} 条聊天历史作为本轮上下文${sinceLabel}。`;
      showTransientLaneStatus({ kind: "info", message: content }, CONTEXT_INJECTION_STATUS_TTL_MS);
      return;
    }

    if (type === "status") {
      const content = firstWireText(msg.message, msg.output, msg.text).trim();
      if (!content) return;
      if (!showsContextRestoreNotices && CONTEXT_RESTORE_STATUS_MESSAGES.has(content)) return;
      if (
        BACKEND_WAITING_STATUS_MESSAGES.has(content) &&
        (recoveredBackendActivitySeen || terminalFenceActive || (!rt.busy.value && !rt.turnInFlight))
      ) {
        return;
      }
      const kind = String(msg.kind ?? "").trim() === "error"
        ? "error"
        : BACKEND_WAITING_STATUS_MESSAGES.has(content)
          ? "progress"
          : "info";
      const chatContent = kind === "info" ? stripSelectionChangeNotices(content) : content;
      if (!chatContent) return;
      rt.laneStatus.value = { kind, message: chatContent };
      return;
    }

    const parsePositiveHistoryId = (value: unknown): number | null =>
      typeof value === "number" && Number.isSafeInteger(value) && value > 0 ? value : null;

    const convertHistoryItemsToChatItems = (
      items: unknown[],
      options: { activeTailUserIndex: number },
    ): {
      messages: ChatItem[];
      restoredHistoryStatus: LaneStatus | null;
      replayedExecuteActivity: boolean;
    } => {
      let restoredHistoryStatus: LaneStatus | null = null;
      let replayedExecuteActivity = false;
      const next: ChatItem[] = [];
      for (let idx = 0; idx < items.length; idx++) {
        const entry = items[idx] as { id?: unknown; role?: unknown; text?: unknown; kind?: unknown; ts?: unknown };
        const rowId = parsePositiveHistoryId(entry?.id);
        const idSuffix = rowId !== null ? `r${rowId}` : String(idx);
        const role = String(entry?.role ?? "");
        const text = normalizeWireText(entry?.text);
        const kind = String(entry?.kind ?? "");
        const rawTs = entry?.ts;
        const ts = typeof rawTs === "number" && Number.isFinite(rawTs) && rawTs > 0 ? Math.floor(rawTs) : null;
        const trimmed = text.trim();
        if (!trimmed) continue;
        const historyText = role === "status" && kind !== "error" ? stripSelectionChangeNotices(trimmed) : trimmed;
        if (!historyText) continue;
        if (isLegacyReviewInspectionStep(role, kind, historyText)) continue;
        if (kind === "file_change") {
          const files = parseFileChangeHistory(historyText);
          if (files.length > 0) {
            next.push({
              id: `h-p-${idSuffix}`,
              role: "system",
              kind: "patch",
              content: "",
              patch: { files, diff: "" },
              ts: ts ?? undefined,
            });
          }
          continue;
        }
        if ((kind === "action_step" || kind.startsWith("action_step:")) && role === "status") {
          const stepIdentity = kind.startsWith("action_step:") ? kind.slice("action_step:".length).trim() : "";
          const stepId = stepIdentity ? `action-step:${stepIdentity}` : `h-action-step-${idSuffix}`;
          if (stepIdentity && next.some((m) => m.id === stepId)) {
            continue;
          }
          if (!stepIdentity) {
            const last = next[next.length - 1];
            if (last && last.role === "system" && last.kind === "text" && last.content === historyText) {
              continue;
            }
          }
          next.push({
            id: stepId,
            role: "system",
            kind: "text",
            content: historyText,
            ts: ts ?? undefined,
          });
          continue;
        }
        if ((kind === "pr_delivery" || kind.startsWith("pr_delivery:")) && role === "status") {
          const deliveryJobId = kind.startsWith("pr_delivery:") ? kind.slice("pr_delivery:".length).trim() : "";
          const cardId = deliveryJobId ? `${deliveryJobId}:delivery` : `h-delivery-${idSuffix}`;
          if (deliveryJobId && next.some((m) => m.id === cardId || (m.role === "system" && m.id === `${deliveryJobId}:delivery`))) {
            continue;
          }
          if (!deliveryJobId) {
            const last = next[next.length - 1];
            if (last && last.role === "system" && last.kind === "text" && (last.content === historyText || last.id.endsWith(":delivery"))) {
              continue;
            }
          }
          next.push({
            id: cardId,
            role: "system",
            kind: "text",
            content: historyText,
            ts: ts ?? undefined,
          });
          continue;
        }
        if (isExecuteHistoryKind(kind)) {
          restoredHistoryStatus = null;
          replayedExecuteActivity = true;
          const lines = historyText.split("\n");
          const commandLine = String(lines[0] ?? "").trim();
          const command = commandLine.startsWith("$ ") ? commandLine.slice(2).trim() : commandLine;
          next.push(
            buildExecuteMessage({
              id: `h-x-${idSuffix}`,
              command,
              output: lines.slice(1).join("\n"),
              ts: ts ?? undefined,
            }),
          );
          continue;
        }
        // Intermediate reasoning and planning are intentionally not part of
        // the visible chat history. Older databases may still contain them;
        // skip them at the replay boundary instead of relying on the renderer.
        if (kind.startsWith("plan:") || kind === "plan" || kind === "thought" || role === "thought") {
          continue;
        }
        if (kind === "session_divider" || (role === "status" && kind === "session_divider") || (role === "system" && kind === "divider")) {
          restoredHistoryStatus = {
            kind: "info",
            message: "New session active: clean context (previous history is not included).",
          };
          next.push({
            id: `h-div-${idSuffix}`,
            role: "system",
            kind: "divider",
            content: historyText || "Previous messages above are retained for review only and are NOT injected into model prompt context.",
            ts: ts ?? undefined,
          });
          continue;
        }
        if (role === "status" && kind.startsWith("subagent:")) {
          const card = subagentCardFromHistory(kind, historyText, ts ?? undefined);
          if (card) {
            next.push(card);
          }
          continue;
        }
        if (role === "status" && kind.startsWith("agent_message_error:")) {
          continue;
        }
        if (role === "status") {
          restoredHistoryStatus = replayedLaneStatus(kind, historyText);
          if (kind === "error" && !isUserAbortFailure(historyText) && !isNoActiveTurnNotice(historyText)) {
            // Anchor persisted turn failures to their user prompt so the
            // failed turn keeps a retry target after reconnects and reloads
            // instead of vanishing with the transient lane banner.
            next.splice(0, next.length, ...upsertTurnFailureCard(next, historyText, ts ?? undefined));
          }
          continue;
        }
        if (role === "user") {
          if (isSystemOriginHistoryKind(kind)) continue;
          const clientMessageId = parseClientMessageIdFromHistoryKind(kind);
          const allowRunning = idx === options.activeTailUserIndex;
          const parsedTiming = parseTurnTimingFromHistoryKind(kind, { allowRunning });
          const pendingTiming = clientMessageId ? pendingTurnTimingByMessageId.get(clientMessageId) : undefined;
          const turnTiming =
            parsedTiming && parsedTiming.status !== "running"
              ? parsedTiming
              : pendingTiming ?? parsedTiming;
          if (clientMessageId && pendingTiming) {
            pendingTurnTimingByMessageId.delete(clientMessageId);
          }
          const handoff = agentHandoffFromHistory(kind, historyText, clientMessageId);
          if (handoff) {
            next.push({
              ...handoff,
              ts: ts ?? undefined,
              ...(turnTiming ? { turnTiming } : {}),
            });
            continue;
          }
          restoredHistoryStatus = null;
          const execution = parseExecutionFromHistoryKind(kind);
          next.push({
            id: clientMessageId.includes("-") ? clientMessageId : `h-u-${idSuffix}`,
            role: "user",
            kind: "text",
            content: historyText,
            ts: ts ?? undefined,
            ...(execution ? { execution } : {}),
            ...(turnTiming ? { turnTiming } : {}),
          });
        } else if (role === "ai" || role === "assistant") {
          restoredHistoryStatus = null;
          const identity = parseAssistantHistoryIdentity(kind);
          if (identity) {
            next.push({
              id: assistantMessageId(identity.turnId, identity.itemId),
              role: "assistant",
              kind: "text",
              content: historyText,
              ts: ts ?? undefined,
              assistantTurnId: identity.turnId,
              assistantCompleted: true,
            });
          } else {
            next.push({ id: `h-a-${idSuffix}`, role: "assistant", kind: "text", assistantAggregate: true, content: historyText, ts: ts ?? undefined });
          }
        }
      }
      return { messages: next, restoredHistoryStatus, replayedExecuteActivity };
    };

    if (type === "history_page_result") {
      const rec = msg as Record<string, unknown>;
      const hasMsgGeneration = rec.laneGeneration !== undefined && rec.laneGeneration !== null;
      const msgGeneration =
        typeof rec.laneGeneration === "number" && Number.isSafeInteger(rec.laneGeneration) && rec.laneGeneration >= 1
          ? rec.laneGeneration
          : null;
      if (
        typeof rt.laneGeneration === "number" &&
        ((hasMsgGeneration && msgGeneration === null) || (msgGeneration !== null && msgGeneration !== rt.laneGeneration))
      ) {
        return;
      }
      const msgRequestId = typeof rec.requestId === "string" && rec.requestId.trim() ? rec.requestId.trim() : null;
      const expectedRequestId = rt.olderHistoryRequestId ?? null;
      if (expectedRequestId === null || msgRequestId !== expectedRequestId) {
        return;
      }
      rt.olderHistoryRequestId = null;

      if (typeof rec.error === "string" && rec.error.trim()) {
        if (rt.loadingOlderHistory) rt.loadingOlderHistory.value = false;
        return;
      }

      const items = Array.isArray(rec.items) ? (rec.items as unknown[]) : [];
      const { messages: olderMessages } = convertHistoryItemsToChatItems(items, { activeTailUserIndex: -1 });
      const existing = rt.messages.value;
      const existingIds = new Set(existing.map((message) => message.id));
      const olderUnique: ChatItem[] = [];
      for (const message of olderMessages) {
        if (existingIds.has(message.id)) continue;
        existingIds.add(message.id);
        olderUnique.push(message);
      }
      if (olderUnique.length > 0) {
        rt.messages.value = [...olderUnique, ...existing];
      }
      const nextBeforeId = parsePositiveHistoryId(rec.beforeId);
      const hasMore = rec.hasMore === true && nextBeforeId !== null;
      if (rt.hasOlderHistory) rt.hasOlderHistory.value = hasMore;
      rt.olderHistoryBeforeId = hasMore ? nextBeforeId : null;
      if (rt.loadingOlderHistory) rt.loadingOlderHistory.value = false;
      rt.transcriptCache?.schedule();
      return;
    }

    if (type === "history") {
      const rec = msg as Record<string, unknown>;
      const resumeReplacePending = rt.resumeReplacePending;
      const items = Array.isArray(msg.items) ? (msg.items as unknown[]) : [];
      const terminalHistoryTail = hasTerminalHistoryTail(items);
      const completedClientMessageIds = collectCompletedClientMessageIdsFromHistoryItems(items);
      reconcilePendingPromptsByClientMessageIds(completedClientMessageIds, true);
      reconcilePendingPromptsFromBootstrapHistory(items);
      if (!resumeReplacePending && rt.ignoreNextHistory) {
        const historyGenerationRaw = Number(rec.laneGeneration);
        const historyGeneration = Number.isFinite(historyGenerationRaw) && historyGenerationRaw >= 1
          ? Math.floor(historyGenerationRaw)
          : null;
        const ignoredGenerationRaw = Number(rt.ignoreNextHistoryGeneration);
        const ignoredGeneration = Number.isFinite(ignoredGenerationRaw) && ignoredGenerationRaw >= 1
          ? Math.floor(ignoredGenerationRaw)
          : null;
        const isObsoleteGeneration =
          historyGeneration !== null && ignoredGeneration !== null && historyGeneration <= ignoredGeneration;
        const shouldDropHistory = items.length === 0 || isObsoleteGeneration;
        rt.ignoreNextHistory = false;
        rt.ignoreNextHistoryGeneration = undefined;
        if (shouldDropHistory) {
          dropReconnectBusyMessage();
          if (!rt.busy.value && !rt.turnInFlight) {
            rt.inputLocked.value = false;
            if (rt.laneStatus.value?.kind === "progress") {
              rt.laneStatus.value = null;
            }
            void flushQueuedPrompts(rt);
          }
          return;
        }
      }
      const historyThreadId = String((msg as { threadId?: unknown }).threadId ?? "").trim();
      const historyContextMode = String((msg as { contextMode?: unknown }).contextMode ?? "").trim();
      const isAuthoritativeHistory = Boolean(rec.authoritative);
      const restoreNotice = showsContextRestoreNotices ? contextModeNotice(historyContextMode) : "";
      const restoredContextStatus: LaneStatus | null =
        restoreNotice && (!resumeReplacePending || (isAuthoritativeHistory && historyContextMode === "thread_resumed"))
          ? {
              kind: "info",
              message:
                items.length === 0 && isAuthoritativeHistory && historyContextMode === "thread_resumed"
                  ? "已切换至目标会话（本地暂无可回填的聊天记录）。"
                  : restoreNotice,
            }
          : null;
      if (historyThreadId) {
        rt.activeThreadId.value = historyThreadId;
        if (historyContextMode === "thread_resumed" || historyContextMode === "history_injection") {
          rt.threadWarning.value = null;
        } else {
          clearThreadWarningIfCurrent(historyThreadId);
        }
      }
      rt.recentCommands.value = [];
      rt.seenCommandIds.clear();
      let activeTailUserIndex = -1;
      if (rt.busy.value || rt.turnInFlight) {
        for (let idx = items.length - 1; idx >= 0; idx -= 1) {
          const entry = items[idx] as { role?: unknown; kind?: unknown; text?: unknown };
          const role = String(entry?.role ?? "");
          const kind = String(entry?.kind ?? "");
          const text = normalizeWireText(entry?.text).trim();
          if (!text) continue;
          if (
            ((role === "ai" || role === "assistant") && !isIntermediateAssistantHistoryKind(kind)) ||
            (role === "status" && kind === "error")
          ) {
            break;
          }
          if (role === "user" && !isSystemOriginHistoryKind(kind)) {
            activeTailUserIndex = idx;
            break;
          }
        }
      }
      const { messages: next, restoredHistoryStatus, replayedExecuteActivity } =
        convertHistoryItemsToChatItems(items, { activeTailUserIndex });
      const isAuthoritative = Boolean(rec.authoritative);
      if (!isAuthoritative) {
        dropReconnectBusyMessage();
        applyResumeHistory(next, rt);
      } else {
        applyResumeHistory(next, rt, { authoritative: true });
      }
      const historyBeforeId = parsePositiveHistoryId(rec.beforeId);
      const historyHasMore = rec.hasMore === true && historyBeforeId !== null;
      if (rt.hasOlderHistory) rt.hasOlderHistory.value = historyHasMore;
      if (rt.loadingOlderHistory) rt.loadingOlderHistory.value = false;
      rt.olderHistoryBeforeId = historyHasMore ? historyBeforeId : null;
      rt.olderHistoryRequestId = null;
      const canTreatHistoryAsTerminal = terminalHistoryTail && !rt.busy.value && !rt.turnInFlight;
      if (canTreatHistoryAsTerminal) {
        terminalFenceActive = true;
        const historySequence = finiteSequence(msg.seq);
        if (historySequence !== null) terminalFenceSeq = Math.max(terminalFenceSeq, historySequence);
        clearRecoveredBackendStatus();
        rt.busy.value = false;
        rt.turnInFlight = false;
        rt.inputLocked.value = false;
      } else if (replayedExecuteActivity) {
        clearRecoveredBackendStatus();
      }
      const restoredLaneStatus = restoredHistoryStatus ?? restoredContextStatus;
      if (!rt.busy.value && !rt.turnInFlight && restoredLaneStatus) {
        rt.laneStatus.value = restoredLaneStatus;
      }
      if (!rt.busy.value && !rt.turnInFlight) {
        clearStaleRunningTurnTimings();
        rt.inputLocked.value = false;
        if (rt.laneStatus.value?.kind === "progress") {
          rt.laneStatus.value = null;
        }
      }
      if (!rt.busy.value && !rt.turnInFlight) {
        void flushQueuedPrompts(rt);
      }
      return;
    }

    if (type === "phase_complete") {
      sealActiveStreamingAssistant?.(rt);
      return;
    }

    if (type === "message") {
      const rec = msg as Record<string, unknown>;
      const role = String(rec.role ?? "").trim();
      const text = firstWireText(rec.text, rec.content).trim();
      const jobId = firstWireText(rec.jobId).trim();
      const kind = firstWireText(rec.kind).trim();
      const eventTsRaw = Number(rec.ts);
      const eventTs = Number.isFinite(eventTsRaw) && eventTsRaw > 0 ? Math.floor(eventTsRaw) : Date.now();
      const existing = rt.messages.value;
      if (role === "user") {
        markTurnActive(rec);
        const clientMessageId = String(rec.clientMessageId ?? rec.client_message_id ?? rec.jobId ?? "").trim();
        if (clientMessageId) clearUserBubbleDeliveryState(clientMessageId);
        const lastUser = [...existing].reverse().find((m) => m.role === "user");
        const alreadyHas = clientMessageId
          ? existing.some((m) => m.id === clientMessageId)
          : Boolean(lastUser && lastUser.content === text && lastUser.ts === eventTs);
        if (!alreadyHas && text && !isSystemOriginHistoryKind(kind)) {
          pushMessageBeforeLive({
            id: clientMessageId || randomId("u"),
            role: "user",
            kind: "text",
            content: text,
            ts: eventTs,
          }, rt);
        }
      } else if (role === "assistant" || role === "ai") {
        if (text) {
          sealActiveStreamingAssistant?.(rt);
          const alreadyHas = existing.some((m) => m.role === "assistant" && m.content === text);
          if (!alreadyHas) {
            pushMessageBeforeLive({
              id: String(rec.id ?? randomId("a")),
              role: "assistant",
              kind: "text",
              content: text,
              ts: eventTs,
            }, rt);
          }
        }
      } else if (role === "status") {
        if (text) {
          if (isLegacyReviewInspectionStep(role, kind, text)) return;
          if (kind.startsWith("action_step:")) {
            const stepIdentity = kind.slice("action_step:".length).trim();
            const stepId = stepIdentity ? `action-step:${stepIdentity}` : String(rec.id ?? randomId("action-step"));
            if (!existing.some((message) => message.id === stepId)) {
              pushMessageBeforeLive({
                id: stepId,
                role: "system",
                kind: "text",
                content: text,
                ts: eventTs,
              }, rt);
            }
            return;
          }
          const isDelivery = kind === "pr_delivery" || kind.startsWith("pr_delivery:") || (Boolean(jobId) && (
            text.includes("Review approved") ||
            text.includes("PR #") ||
            text.includes("automatic merge") ||
            text.includes("automatic local merge")
          ));
          if (isDelivery) {
            const deliveryJobId = jobId || (kind.startsWith("pr_delivery:") ? kind.slice("pr_delivery:".length).trim() : "");
            const cardId = String(rec.id ?? (deliveryJobId ? `${deliveryJobId}:delivery` : randomId("delivery")));
            const alreadyHas = existing.some((m) =>
              m.id === cardId ||
              (Boolean(deliveryJobId) && m.role === "system" && m.id === `${deliveryJobId}:delivery`) ||
              (!deliveryJobId && m.role === "system" && m.content === text)
            );
            if (!alreadyHas) {
              pushMessageBeforeLive({
                id: cardId,
                role: "system",
                kind: "text",
                content: text,
                ts: eventTs ?? Date.now(),
              }, rt);
            }
          } else {
            rt.laneStatus.value = { kind: "info", message: text };
          }
        }
      }
      return;
    }

    if (type === "user") {
      markTurnActive(msg as Record<string, unknown>);
      const clientMessageId = String(msg.clientMessageId ?? msg.client_message_id ?? "").trim();
      if (clientMessageId) {
        clearUserBubbleDeliveryState(clientMessageId);
        rt.queuedPrompts.value = rt.queuedPrompts.value.filter(
          (prompt) => !prompt.serverQueueTracked || prompt.clientMessageId !== clientMessageId,
        );
      }
      const text = firstWireText(msg.text, msg.content).trim();
      const eventTsRaw = Number((msg as { ts?: unknown }).ts);
      const eventTs = Number.isFinite(eventTsRaw) && eventTsRaw > 0 ? Math.floor(eventTsRaw) : Date.now();
      const existing = rt.messages.value;
      const lastUser = [...existing].reverse().find((m) => m.role === "user");
      const alreadyHas = clientMessageId
        ? existing.some((m) => m.id === clientMessageId)
        : Boolean(lastUser && lastUser.content === text && lastUser.ts === eventTs);
      const historyKind = String(msg.kind ?? "");
      const parsedTiming = parseTurnTimingFromHistoryKind(historyKind, { allowRunning: true });
      const pendingTiming = clientMessageId ? pendingTurnTimingByMessageId.get(clientMessageId) : undefined;
      const resolvedTiming =
        parsedTiming && parsedTiming.status !== "running"
          ? parsedTiming
          : pendingTiming ?? parsedTiming;
      if (promptOriginFromHistoryKind(historyKind) === "agent") {
        const handoff = agentHandoffFromHistory(historyKind, text, clientMessageId);
        if (handoff && !alreadyHas) {
          pushMessageBeforeLive(
            {
              ...handoff,
              ts: eventTs,
              ...(resolvedTiming ? { turnTiming: resolvedTiming } : {}),
            },
            rt,
          );
          if (clientMessageId && pendingTiming) pendingTurnTimingByMessageId.delete(clientMessageId);
        } else if (alreadyHas && clientMessageId && resolvedTiming) {
          applyTurnTimingToMessage(clientMessageId, resolvedTiming);
        }
        return;
      }
      if (!alreadyHas && text && !isSystemOriginHistoryKind(historyKind)) {
        const execution = parseExecutionFromHistoryKind(historyKind);
        pushMessageBeforeLive({
          id: clientMessageId || randomId("u"),
          role: "user",
          kind: "text",
          content: text,
          ts: eventTs,
          ...(execution ? { execution } : {}),
          ...(resolvedTiming ? { turnTiming: resolvedTiming } : {}),
        }, rt);
        if (clientMessageId && pendingTiming) pendingTurnTimingByMessageId.delete(clientMessageId);
      } else if (alreadyHas && clientMessageId && resolvedTiming) {
        applyTurnTimingToMessage(clientMessageId, resolvedTiming);
      }
      return;
    }

    if (type === "in_flight") {
      const inFlight = (msg as { inFlight?: unknown }).inFlight;
      if (typeof inFlight !== "boolean") return;
      if (isStaleRuntimePayload(msg as Record<string, unknown>)) return;
      if (inFlight) markTurnActive(msg as Record<string, unknown>);
      rt.busy.value = inFlight;
      rt.turnInFlight = inFlight;
      if (inFlight) {
        const startedAt = finiteTimestamp((msg as { startedAt?: unknown; started_at?: unknown }).startedAt ?? (msg as { started_at?: unknown }).started_at);
        const turnClientMessageId = String(
          (msg as { clientMessageId?: unknown; client_message_id?: unknown }).clientMessageId ??
          (msg as { client_message_id?: unknown }).client_message_id ??
          rt.pendingAckClientMessageId ??
          "",
        ).trim();
        if (startedAt !== undefined && turnClientMessageId) {
          applyTurnTimingToMessage(turnClientMessageId, { startedAt, status: "running" });
        }
        if (!rt.resumeReplacePending && !rt.awaitingBootstrapHistory) {
          rt.inputLocked.value = false;
        }
        rt.laneStatus.value = { kind: "progress", message: "上一轮仍在执行，正在等待后端结果…" };
      } else if (!rt.resumeReplacePending) {
        rt.inputLocked.value = false;
        if (rt.laneStatus.value?.kind === "progress") {
          rt.laneStatus.value = null;
        }
      }
      if (!inFlight && !rt.awaitingBootstrapHistory) {
        void flushQueuedPrompts(rt);
      }
      return;
    }

    if (type === "assistant_item") {
      if (isStaleRuntimePayload(msg as Record<string, unknown>)) return;
      const turnId = String(msg.clientMessageId ?? "").trim();
      if (turnId && typeof msg.assistantItemId === "string" && typeof msg.assistantItemText === "string") {
        const next = applyAssistantItem(rt.messages.value, turnId,
          { id: msg.assistantItemId, text: msg.assistantItemText }, false, Number(msg.ts) || undefined, true);
        if (next) {
          rt.messages.value = next;
          return;
        }
      }
      return;
    }

    if (type === "delta") {
      if (isStaleRuntimePayload(msg as Record<string, unknown>)) return;
      markTurnActive(msg as Record<string, unknown>);
      rt.busy.value = true;
      rt.turnInFlight = true;
      clearRecoveredBackendStatus();
      const source = String(msg.source ?? "").trim();
      if (source === "thought" || source === "reasoning" || source === "step") {
        return;
      } else {
        consumeAssistantDelta(msg as Record<string, unknown>);
      }
      return;
    }

    if (type === "thought") {
      if (isStaleRuntimePayload(msg as Record<string, unknown>)) return;
      markTurnActive(msg as Record<string, unknown>);
      rt.busy.value = true;
      rt.turnInFlight = true;
      clearRecoveredBackendStatus();
      return;
    }

    if (type === "delta_snapshot") {
      // Catch-up only: the server never broadcasts this live. It carries the whole
      // assistant text accumulated so far, so a client that reconnected mid-turn
      // resumes the stream instead of losing everything emitted while it was gone.
      // Replaying it is idempotent — the streaming block is rewritten, not appended to.
      consumeAssistantSnapshot(msg as Record<string, unknown>);
      return;
    }

    if (type === "explored") {
      if (isStaleRuntimePayload(msg as Record<string, unknown>)) return;
      rt.busy.value = true;
      rt.turnInFlight = true;
      clearRecoveredBackendStatus();
      const entry = msg.entry;
      if (entry && typeof entry === "object") {
        const typed = entry as { category?: unknown; summary?: unknown };
        const category = normalizeWireText(typed.category).trim();
        const summary = normalizeWireText(typed.summary).trim();
        if (category === "Execute") {
          return;
        }
        // Vector auto-context is an internal optimization. If it didn't inject any context,
        // the log line is pure noise for end users.
        if (category === "Search" && summary.startsWith("VectorSearch(auto)")) {
          const injected = summary.includes("injected=1") || summary.includes("injected chars=");
          if (!injected) {
            return;
          }
        }
        if (summary) {
          ingestExploredActivity(rt.liveActivity, category, summary);
          upsertLiveActivity(rt);
        }
      }
      return;
    }

    if (type === "plan") {
      return;
    }

    if (type === "patch") {
      const rec = msg as Record<string, unknown>;
      const terminalArtifactReplay = rec.syncReplayMode === "terminal-artifact";
      const terminalArtifactFinal = rec.syncReplayFinal === true;
      if (!terminalArtifactReplay && isStaleRuntimePayload(rec)) return;
      if (!terminalArtifactReplay) {
        rt.busy.value = true;
        rt.turnInFlight = true;
        clearRecoveredBackendStatus();
      }
      const patch = msg.patch;
      if (!patch || typeof patch !== "object") return;

      const typed = patch as { files?: unknown; diff?: unknown; truncated?: unknown };
      const diff = normalizeWireText(typed.diff).trimEnd();
      if (!diff.trim()) return;
      if (terminalArtifactReplay && turnPatchOrder.length === 0) {
        hydrateTurnPatchSummaryFromCurrentTurn();
      }

      if (!terminalArtifactReplay) {
        rt.turnHasPatch = true;
      }
      // If the agent also ran `git diff`, it can show up as an execute preview line.
      // Prefer the structured patch diff message to avoid showing two diffs at once.
      if (!terminalArtifactReplay) {
        dropRedundantDiffExecuteBlocks();
      }

      const files = Array.isArray(typed.files) ? (typed.files as Array<{ path?: unknown; added?: unknown; removed?: unknown }>) : [];

      for (const f of files) {
        const filePath = normalizeWireText(f.path).trim();
        if (!filePath) continue;
        const added = typeof f.added === "number" && Number.isFinite(f.added) ? Math.max(0, Math.floor(f.added)) : null;
        const removed = typeof f.removed === "number" && Number.isFinite(f.removed) ? Math.max(0, Math.floor(f.removed)) : null;
        if (!turnPatchFilesByPath.has(filePath)) {
          turnPatchOrder.push(filePath);
        }
        turnPatchFilesByPath.set(filePath, { added, removed });
      }

      const perFileDiff = splitUnifiedDiffByPath(diff);
      for (const [path, section] of perFileDiff.entries()) {
        if (!path || !section.trim()) continue;
        if (!turnPatchDiffByPath.has(path) && !turnPatchOrder.includes(path)) {
          turnPatchOrder.push(path);
        }
        turnPatchDiffByPath.set(path, section);
      }

      const truncated = Boolean(typed.truncated);
      if (truncated) {
        turnPatchSummaryTruncated = true;
      }

      const nextPatch = buildTurnPatchPayload();
      const tsRaw = Number(rec.ts);
      upsertTurnPatchMessage(nextPatch, {
        beforeTerminalAssistant: terminalArtifactReplay,
        ts: Number.isFinite(tsRaw) && tsRaw > 0 ? tsRaw : undefined,
      });
      if (terminalArtifactReplay && terminalArtifactFinal) {
        rt.turnHasPatch = false;
        resetTurnPatchSummary();
      }
      return;
    }

    if (type === "command_snapshot") {
      if (isStaleRuntimePayload(msg as Record<string, unknown>)) return;
      const snapshot = msg.command && typeof msg.command === "object" && !Array.isArray(msg.command)
        ? (msg.command as Record<string, unknown>)
        : null;
      const cmd = normalizeWireCommand(snapshot?.command).trim();
      if (!cmd) return;
      const identity = firstWireText(snapshot?.identity, snapshot?.id, cmd).trim();
      const key = commandKeyForWsEvent(cmd, identity || null);
      if (!key) return;
      const status = String(snapshot?.status ?? "").trim().toLowerCase();
      const terminal = status === "completed" || status === "failed" || status === "declined" || status === "cancelled";
      const eventTs = finiteTimestamp((msg as Record<string, unknown>).ts ?? snapshot?.ts);
      const revision = Number(snapshot?.revision);
      const snapshotSequence = Number((msg as Record<string, unknown>).seq ?? snapshot?.snapshotSeq ?? snapshot?.afterSeq);
      const isBootstrapSnapshot = (msg as Record<string, unknown>).bootstrap === true;
      if (!isBootstrapSnapshot && !terminal) {
        rt.busy.value = true;
        rt.turnInFlight = true;
      }
      clearRecoveredBackendStatus();
      ingestCommand(cmd, rt, identity || null);
      upsertExecuteBlock(key, cmd, normalizeWireText(snapshot?.output), rt, {
        snapshot: true,
        terminal,
        eventId: String(msg.eventId ?? msg.seq ?? `snapshot:${identity}:${revision || 0}`).trim(),
        revision: Number.isFinite(revision) && revision > 0 ? Math.floor(revision) : undefined,
        sequence: Number.isFinite(snapshotSequence) && snapshotSequence >= 0 ? Math.floor(snapshotSequence) : undefined,
        providerCommandId: typeof snapshot?.id === "string" ? snapshot.id : undefined,
        startOffset: finiteOffset(snapshot?.startOffset),
        endOffset: finiteOffset(snapshot?.endOffset),
        ts: eventTs,
      } satisfies ExecuteBlockUpdate);
      return;
    }

    if (type === "result") {
      const resultKind = String(msg.kind ?? "").trim();
      if (resultKind === "model_override") {
        const output = normalizeWireText(msg.output).trim();
        if (msg.ok === true) {
          const effectivePayload = {
            ...(msg as Record<string, unknown>),
            effectiveModel: msg.effectiveModel ?? msg.model,
            effectiveModelReasoningEffort:
              msg.effectiveModelReasoningEffort ?? msg.model_reasoning_effort,
          };
          applyEffectiveState(effectivePayload);
          const isPassiveSync = String((msg as { source?: unknown }).source ?? "").trim().toLowerCase() === "sync";
          if (
            isPassiveSync &&
            rt.laneStatus.value?.kind === "info" &&
            rt.laneStatus.value.message.includes("自动恢复")
          ) {
            return;
          }
          const modelLabel = normalizeWireText(msg.model_display_name).trim();
          const effort = normalizeReasoningEffort(effectivePayload.effectiveModelReasoningEffort);
          rt.laneStatus.value = {
            kind: "info",
            message: modelLabel
              ? `Model switched to: ${modelLabel}${effort ? ` (${effort})` : ""}`
              : output || "Model switched.",
          };
        } else {
          const serverActiveAgentId = String((msg as { activeAgentId?: unknown }).activeAgentId ?? "").trim();
          if (serverActiveAgentId && serverActiveAgentId !== String(rt.activeAgentId.value ?? "").trim()) {
            rt.activeAgentId.value = serverActiveAgentId;
          }
          const isPassiveSync = String((msg as { source?: unknown }).source ?? "").trim().toLowerCase() === "sync";
          const failureInfo = msg.errorInfo && typeof msg.errorInfo === "object"
            ? (msg.errorInfo as { code?: string; requestedModel?: string })
            : undefined;
          if (isPassiveSync && failureInfo?.code === "conversation_model_unavailable") {
            if (rt.laneStatus.value?.kind === "progress") {
              rt.laneStatus.value = null;
            }
            refreshUnavailableModel(output || "Model switch failed.", {
              retryPromptHint: false,
              silent: true,
              rejectedModelId: failureInfo.requestedModel,
            });
            return;
          }
          rt.laneStatus.value = { kind: "error", message: output || "Model switch failed." };
          if (failureInfo?.code === "conversation_model_unavailable") {
            refreshUnavailableModel(output || "Model switch failed.", {
              retryPromptHint: false,
              rejectedModelId: failureInfo.requestedModel,
            });
          }
        }
        return;
      }
      const turnWasInFlight = rt.turnInFlight;
      const resultClientMessageId = String(
        msg.clientMessageId ?? msg.client_message_id ?? rt.pendingAckClientMessageId ?? "",
      ).trim();
      markTurnTerminal(msg as Record<string, unknown>);
      if (msg.ok === true) {
        const completedId = String(msg.clientMessageId ?? msg.client_message_id ?? "").trim();
        if (completedId) reconcilePendingPromptsByClientMessageIds(new Set([completedId]));
      }
      annotatePendingUserMessageExecution(msg as Record<string, unknown>);
      recoveredBackendActivitySeen = false;
      clearTransientRetryNotice();
      cancelPendingResume(rt);
      rt.inputLocked.value = false;
      rt.laneStatus.value = null;
      rt.busy.value = false;
      rt.turnInFlight = false;
      rt.turnHasPatch = false;
      clearStreamTracking();
      resetTurnPatchSummary();
      const terminalPromptId = String(rt.pendingAckClientMessageId ?? "").trim();
      rt.pendingAckClientMessageId = null;
      if (terminalPromptId) {
        clearPendingPrompt(rt, terminalPromptId);
        clearUserBubbleDeliveryState(terminalPromptId);
      }
      if (resultClientMessageId && resultClientMessageId !== terminalPromptId) {
        clearUserBubbleDeliveryState(resultClientMessageId);
      }
      const output = normalizeWireText(msg.output);
      if (msg.ok === true && resultKind === "clear_history") {
        rt.ignoreNextHistory = false;
        rt.ignoreNextHistoryGeneration = undefined;
      }
      if (rt.suppressNextClearHistoryResult) {
        rt.suppressNextClearHistoryResult = false;
        const kind = String(msg.kind ?? "").trim();
        if (msg.ok === true && kind === "clear_history") {
          clearStepLive(rt);
          finalizeCommandBlock(rt);
          void flushQueuedPrompts(rt);
          return;
        }
      }
      const shouldSettleResultTiming =
        resultKind !== "clear_history" &&
        resultKind !== "status" &&
        (resultKind !== "execute" ||
          finiteTimestamp((msg as { startedAt?: unknown; started_at?: unknown }).startedAt ?? (msg as { started_at?: unknown }).started_at) !== undefined);
      if (shouldSettleResultTiming) {
        const resultOutcome =
          msg.ok === false ? "failed" : (parseTurnOutcome((msg as { outcome?: unknown }).outcome) ?? "completed");
        settleTurnTimingFromTerminalFrame(msg as Record<string, unknown>, {
          clientMessageId: resultClientMessageId,
          status: resultOutcome,
          allowFallbackRunning: turnWasInFlight,
        });
      }
      const threadId = String(msg.threadId ?? "").trim();
      const expectedThreadId = String(msg.expectedThreadId ?? "").trim();
      const didThreadReset = Boolean(msg.threadReset);
      const resultContextMode = String(msg.contextMode ?? "").trim();
      if (threadId) {
        const prevThreadId = String(rt.activeThreadId.value ?? "").trim();
        if (!didThreadReset && prevThreadId && prevThreadId !== threadId) {
          rt.threadWarning.value =
            `后端线程已变化但没有显式重置标记（原=${prevThreadId}，现=${threadId}）。` +
            "当前界面已保留，但模型上下文可能与聊天历史不一致。";
        } else {
          clearThreadWarningIfCurrent(threadId);
        }
        rt.activeThreadId.value = threadId;
      }
      if (didThreadReset) {
        const detail = expectedThreadId && threadId ? `（预期=${expectedThreadId}，实际=${threadId}）` : "";
        if (resultContextMode === "history_injection") {
          rt.threadWarning.value = `上下文线程已重置${detail}。下一轮将注入聊天历史继续上下文。`;
        } else {
          rt.awaitingBootstrapHistory = false;
          threadReset(rt, {
            notice: "上下文线程已重置。聊天历史已清空，并从新的对话继续。",
            warning: detail ? `上下文线程已重置${detail}。` : null,
            keepLatestTurn: true,
            clearBackendHistory: false,
            resetThreadId: true,
            source: "result_thread_reset",
          });
        }
      }
      applyEffectiveState(msg as Record<string, unknown>);
      clearStepLive(rt);
      finalizeCommandBlock(rt, { removeActiveExecuteBlocks: resultKind === "execute" });
      const resultCommand = normalizeWireCommand(msg.command).trim();
      if (resultKind === "execute" && resultCommand) {
        finalizeAssistant("", rt);
        const resultTsRaw = Number((msg as { ts?: unknown }).ts);
        const resultTs = Number.isFinite(resultTsRaw) && resultTsRaw > 0 ? Math.floor(resultTsRaw) : Date.now();
        pushMessageBeforeLive(
          buildExecuteMessage({ id: `exec:${randomId("result")}`, command: resultCommand, output, streaming: false, ts: resultTs }),
          rt,
        );
        void flushQueuedPrompts(rt);
        return;
      }
      if (rt.pendingCdRequestedPath && msg.ok === false) {
        if (output.includes("/cd") || output.includes("目录")) {
          rt.pendingCdRequestedPath = null;
        }
      }
      if (msg.ok === false) {
        finalizeAssistant("", rt);
        const content = output.trim();
        if (content) {
          rt.laneStatus.value = { kind: "error", message: content };
        }
        void flushQueuedPrompts(rt, { preserveErrorStatus: true });
        return;
      }
      if (resultKind === "status") {
        finalizeAssistant("", rt);
        const content = output.trim();
        if (content) {
          rt.laneStatus.value = { kind: "info", message: content };
        }
        void flushQueuedPrompts(rt);
        return;
      }
      const resultTsRaw = Number((msg as { ts?: unknown }).ts);
      const resultTs = Number.isFinite(resultTsRaw) && resultTsRaw > 0 ? Math.floor(resultTsRaw) : undefined;
      const reconciled = reconcileAssistantItems(rt.messages.value,
        String(msg.clientMessageId ?? "").trim(), msg.assistantItems, output, resultTs);
      if (reconciled) rt.messages.value = reconciled;
      else finalizeAssistant(output, rt, resultTs);
      if (msg.quotaPaused === true) {
        const resumeAtMs = finiteTimestamp(msg.resumeAtMs ?? msg.quotaResetAtMs);
        const formattedTime = resumeAtMs !== undefined ? formatQuotaLocalTime(resumeAtMs) : "";
        rt.laneStatus.value = {
          kind: "info",
          message: formattedTime
            ? `额度已耗尽，将于 ${formattedTime} 自动恢复`
            : "额度已耗尽，已安排在重置后自动恢复",
        };
      }
      void flushQueuedPrompts(rt);
      return;
    }

    if (type === "error") {
      const isTransientRetry = Boolean(msg.transient) && Boolean(msg.retryable);
      if (isTransientRetry) {
        upsertTransientRetryNotice(normalizeWireText(msg.message), msg.retryCount);
        return;
      }

      const rawErrorCode =
        msg.errorInfo && typeof msg.errorInfo === "object"
          ? String((msg.errorInfo as { code?: unknown }).code ?? "").trim()
          : "";
      if (rawErrorCode === "resume_busy") {
        cancelPendingResume(rt);
        rt.laneStatus.value = {
          kind: "error",
          message: normalizeWireText(msg.message) || "当前对话正在生成，结束后才能恢复其它会话",
        };
        return;
      }

      const turnWasInFlight = rt.turnInFlight;
      markTurnTerminal(msg as Record<string, unknown>);
      clearTransientRetryNotice();
      recoveredBackendActivitySeen = false;
      cancelPendingResume(rt);
      rt.suppressNextClearHistoryResult = false;
      rt.ignoreNextHistory = false;
      rt.ignoreNextHistoryGeneration = undefined;
      rt.inputLocked.value = false;
      rt.busy.value = false;
      rt.turnInFlight = false;
      rt.turnHasPatch = false;
      clearStreamTracking();
      resetTurnPatchSummary();
      const explicitErrorClientMessageId = firstWireText(
        (msg as { clientMessageId?: unknown }).clientMessageId,
        (msg as { client_message_id?: unknown }).client_message_id,
      ).trim();
      const terminalPromptId = String(rt.pendingAckClientMessageId ?? "").trim();
      const preAckTargetId = explicitErrorClientMessageId || terminalPromptId;
      rt.pendingAckClientMessageId = null;
      const clearedTerminalPrompt = terminalPromptId ? clearPendingPrompt(rt, terminalPromptId) : null;
      const clearedExplicitPrompt = explicitErrorClientMessageId && explicitErrorClientMessageId !== terminalPromptId
        ? clearPendingPrompt(rt, explicitErrorClientMessageId)
        : null;
      const acknowledged = explicitErrorClientMessageId
        ? (explicitErrorClientMessageId === terminalPromptId ? clearedTerminalPrompt : clearedExplicitPrompt)
        : clearedTerminalPrompt;
      const isPreAckRejection = (
        (msg as { rejectedBeforeAck?: unknown; rejected_before_ack?: unknown }).rejectedBeforeAck === true
        || (msg as { rejected_before_ack?: unknown }).rejected_before_ack === true
      ) && acknowledged?.retryOriginal !== true;
      clearStepLive(rt);
      finalizeCommandBlock(rt);
      // Ensure the assistant placeholder created when the prompt was sent does not
      // linger across turns (which can make the next user prompt appear below an
      // unrelated assistant block).
      finalizeAssistant("", rt);

      const errorInfo = msg.errorInfo && typeof msg.errorInfo === "object"
        ? (msg.errorInfo as {
          code?: string;
          retryable?: boolean;
          needsReset?: boolean;
          requestedModel?: string;
          verificationUrl?: string;
          verificationLinkText?: string;
          learnMoreUrl?: string;
        })
        : undefined;

      const userMessage = normalizeWireText(msg.message) || "error";
      const isUserAbort = isUserAbortFailure(userMessage, (msg as { aborted?: unknown }).aborted);
      const isNoActiveTurn = errorInfo?.code === "no_active_turn" || isNoActiveTurnNotice(userMessage);
      const verificationUrl =
        errorInfo?.code === "agy_verification_required" && isValidAgyVerificationUrl(errorInfo.verificationUrl)
          ? errorInfo.verificationUrl.trim()
          : "";
      const verificationAction = verificationUrl
        ? {
          kind: "agy_verification" as const,
          url: verificationUrl,
          linkText:
            typeof errorInfo?.verificationLinkText === "string" && errorInfo.verificationLinkText.trim()
              ? errorInfo.verificationLinkText.trim()
              : undefined,
          learnMoreUrl: isValidAgyVerificationUrl(errorInfo?.learnMoreUrl)
            ? errorInfo.learnMoreUrl.trim()
            : undefined,
        }
        : undefined;
      const errorContent = verificationAction
        ? `⚠️ ${userMessage}\n请在浏览器中完成 Google 账号验证后点击重试。`
        : errorInfo
          ? `⚠️ ${userMessage}\n\n` +
            `错误类型: ${errorInfo.code ?? "unknown"}\n` +
            (errorInfo.retryable ? "💡 可以重试\n" : "") +
            (errorInfo.needsReset ? "⚠️ 建议使用 /reset 重置会话\n" : "")
          : userMessage;

      rt.laneStatus.value = isNoActiveTurn
        ? null
        : {
          kind: "error",
          message: errorContent,
          ...(verificationAction ? { action: verificationAction } : {}),
        };
      const runningPromptId = firstWireText(
        rt.queuedPrompts.value.find((prompt) => prompt.deliveryStatus === "running")?.clientMessageId,
      ).trim();
      const failedTurnId = firstWireText(
        explicitErrorClientMessageId,
        terminalPromptId,
        runningPromptId,
      ).trim();
      if (isPreAckRejection && preAckTargetId && !isUserAbort && !isNoActiveTurn) {
        markUserBubbleUnconfirmed(preAckTargetId, { clearExecution: true });
      } else {
        if (explicitErrorClientMessageId) {
          clearUserBubbleDeliveryState(explicitErrorClientMessageId);
        }
        if (terminalPromptId && terminalPromptId !== explicitErrorClientMessageId) {
          clearUserBubbleDeliveryState(terminalPromptId);
        }
        if (failedTurnId && failedTurnId !== explicitErrorClientMessageId && failedTurnId !== terminalPromptId) {
          clearUserBubbleDeliveryState(failedTurnId);
        }
      }
      if (!isNoActiveTurn) {
        const errorOutcome =
          isUserAbort || parseTurnOutcome((msg as { outcome?: unknown }).outcome) === "stopped"
            ? "stopped"
            : "failed";
        settleTurnTimingFromTerminalFrame(msg as Record<string, unknown>, {
          clientMessageId: failedTurnId,
          status: errorOutcome,
          allowFallbackRunning: turnWasInFlight,
        });
      }
      // Persist genuine failures on the user turn so the error survives lane
      // status cleanup and page reloads, and so the turn can be retried in
      // place. Intentional user aborts remain lane status only. Pre-ACK
      // rejections have no durable server queue row, so they transition the
      // user bubble to "unconfirmed" instead of attaching a retry_original
      // failure card. The record content mirrors the history entry persisted
      // by the server (`[code] hint`) so replay and live events converge on
      // one retry target.
      if (!isUserAbort && !isNoActiveTurn && !isPreAckRejection) {
        const failureCardContent = errorInfo?.code ? `[${errorInfo.code}] ${userMessage}` : userMessage;
        // Without an explicit identity only an in-flight turn can own the
        // failure. Attaching to the newest user message otherwise put retry
        // buttons on prompts that had never run.
        if (failedTurnId || turnWasInFlight) {
          rt.messages.value = upsertTurnFailureCard(
            rt.messages.value,
            failureCardContent,
            finiteTimestamp((msg as { ts?: unknown }).ts),
            failedTurnId || undefined,
          );
        }
      }
      if (isUserAbort) discardAbortedPromptCard(rt, removeQueuedPrompt);
      if (errorInfo?.code === "conversation_model_unavailable") {
        const serverActiveAgentId = String((msg as { activeAgentId?: unknown }).activeAgentId ?? "").trim();
        if (serverActiveAgentId && serverActiveAgentId !== String(rt.activeAgentId.value ?? "").trim()) {
          rt.activeAgentId.value = serverActiveAgentId;
        }
        refreshUnavailableModel(userMessage, { rejectedModelId: errorInfo.requestedModel });
      }
      void flushQueuedPrompts(rt, { preserveErrorStatus: true });
      return;
    }

    if (type === "command") {
      if (isStaleRuntimePayload(msg as Record<string, unknown>)) return;
      markTurnActive(msg as Record<string, unknown>);
      const payload = msg.command && typeof msg.command === "object" ? (msg.command as Record<string, unknown>) : null;
      const cmd = normalizeWireCommand(payload?.command).trim();
      const rawOutputDelta = normalizeWireText(payload?.outputDelta);
      const identity = resolveCommandIdentity(payload ?? {}, cmd, rawOutputDelta);
      const key = commandKeyForWsEvent(cmd, identity || null);
      if (!key) return;
      let outputDelta = rawOutputDelta;
      const rawExitCode = payload?.exit_code ?? payload?.exitCode;
      const exitCode = typeof rawExitCode === "number" && Number.isFinite(rawExitCode) ? rawExitCode : null;
      if (exitCode !== null && exitCode !== 0) {
        const exitLine = `[exit code ${exitCode}]`;
        const existingExecute = rt.messages.value.find((m) => String(m?.id ?? "") === `exec:${key}`);
        const existingOutput = String(existingExecute?.content ?? "");
        if (!outputDelta.includes(exitLine) && !existingOutput.includes(exitLine)) {
          outputDelta = outputDelta.trimEnd() ? `${outputDelta.trimEnd()}\n${exitLine}\n` : `${exitLine}\n`;
        }
      }
      rt.busy.value = true;
      rt.turnInFlight = true;
      clearRecoveredBackendStatus();
      ingestCommand(cmd, rt, identity || null);
      const eventTsRaw = Number((msg as { ts?: unknown }).ts ?? payload?.ts);
      const eventTs = Number.isFinite(eventTsRaw) && eventTsRaw > 0 ? Math.floor(eventTsRaw) : undefined;
      const status = String(payload?.status ?? "").trim().toLowerCase();
      const terminal = status === "completed" || status === "failed" || status === "declined" || status === "cancelled";
      const seq = Number((msg as { seq?: unknown }).seq);
      const eventId = String((msg as { eventId?: unknown }).eventId ?? (Number.isFinite(seq) && seq > 0 ? `seq:${Math.floor(seq)}` : "")).trim();
      const startOffset = finiteOffset(payload?.outputStartOffset ?? payload?.output_start_offset);
      const endOffset = finiteOffset(payload?.outputEndOffset ?? payload?.output_end_offset);
      if (rt.turnHasPatch && isGitDiffCommand(cmd) && looksLikeUnifiedDiff(outputDelta)) {
        dropExecuteBlockForKey(key);
      } else {
        upsertExecuteBlock(key, cmd, outputDelta, rt, {
          ts: eventTs,
          providerCommandId: typeof payload?.id === "string" ? payload.id : undefined,
          eventId: eventId || undefined,
          sequence: Number.isFinite(seq) && seq >= 0 ? Math.floor(seq) : undefined,
          terminal,
          startOffset,
          endOffset,
        });
      }
      if (cmd) {
        ingestCommandActivity(rt.liveActivity, cmd);
        upsertLiveActivity(rt);
      }
      return;
    }
  };

  return (msg: unknown): void => {
    const beforeRaw = Array.isArray(rt.messages.value) ? toRaw(rt.messages.value) : null;
    const beforeLen = beforeRaw?.length ?? 0;
    const beforeNormalized = beforeRaw !== null && isTurnSemanticOrderNormalized(beforeRaw);
    applyMessage(msg);
    const current = Array.isArray(rt.messages.value) ? rt.messages.value : [];
    const currentRaw = toRaw(current);
    if (currentRaw === beforeRaw && currentRaw.length === beforeLen) {
      if (!beforeNormalized || isTurnSemanticOrderNormalized(currentRaw)) {
        return;
      }
    }
    if (isTurnSemanticOrderNormalized(currentRaw)) {
      return;
    }
    const normalized = normalizeTurnSemanticOrder(current);
    if (normalized !== current) {
      rt.messages.value = normalized;
    }
  };
}
