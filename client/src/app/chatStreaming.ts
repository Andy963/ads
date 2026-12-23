import { toRaw } from "vue";

import { clearLiveActivityWindow, renderLiveActivityMarkdown } from "../lib/live_activity";
import {
  findAssistantInsertIndex,
  findProcessInsertIndex,
  invalidateTurnSemanticOrder,
  stripStreamingDisconnectNotice,
} from "../lib/chat_sync";

import { isEmptyAssistantTextPlaceholder } from "./assistantItems";
import type { ChatItem, ProjectRuntime } from "./controller";

const LIVE_ACTIVITY_TTL_MS = 3000;

// Tool execution blocks, patches, and subagent cards demarcate turn phases:
// assistant text before them belongs to intermediate execution narration, and
// the streaming text block after them is the turn's subsequent phase/final answer
// (see findActiveStreamingAssistantIndex, which applies the same boundary rule).
const ANSWER_PHASE_BOUNDARY_KINDS = new Set(["execute", "command", "patch", "subagent"]);

type AnswerDetectionMessage = {
  id: string;
  role: string;
  kind?: string;
  content?: unknown;
  streaming?: boolean;
};

type FindStreamingAnswerOptions = {
  userId?: string;
  includeCompleted?: boolean;
};

/**
 * Locate the turn's final answer block: the last non-empty assistant text
 * message after the active user message. The empty assistant placeholder
 * pushed when the prompt is sent is excluded — phase 2 begins when the first
 * real delta lands, not when the placeholder appears — and transient live
 * cards (live-step/live-activity) never count as the answer.
 *
 * Completed messages are included only when the caller has already identified
 * an active turn. That covers snapshots and fast completions without treating
 * a completed answer from cold-start history as a new reading turn.
 */
export function findStreamingAnswerId(
  items: readonly AnswerDetectionMessage[],
  isLiveMessageId: (id: string) => boolean,
  options: FindStreamingAnswerOptions = {},
): string {
  let lastUserIndex = -1;
  let turnEndIndex = items.length;
  if (options.userId) {
    for (let index = items.length - 1; index >= 0; index -= 1) {
      if (items[index]?.role === "user" && items[index]?.id === options.userId) {
        lastUserIndex = index;
        break;
      }
    }
    if (lastUserIndex >= 0) {
      for (let index = lastUserIndex + 1; index < items.length; index += 1) {
        if (items[index]?.role === "user") {
          turnEndIndex = index;
          break;
        }
      }
    }
  } else {
    for (let index = items.length - 1; index >= 0; index -= 1) {
      if (items[index]?.role === "user") {
        lastUserIndex = index;
        break;
      }
    }
  }
  if (lastUserIndex < 0) return "";
  let answerPhaseStart = lastUserIndex;
  for (let index = lastUserIndex + 1; index < turnEndIndex; index += 1) {
    if (ANSWER_PHASE_BOUNDARY_KINDS.has(String(items[index]?.kind ?? ""))) {
      answerPhaseStart = index;
    }
  }
  for (let index = turnEndIndex - 1; index > answerPhaseStart; index -= 1) {
    const message = items[index]!;
    if (isLiveMessageId(message.id)) continue;
    if (
      message.role === "assistant" &&
      message.kind === "text" &&
      (message.streaming === true || options.includeCompleted === true) &&
      String(message.content ?? "").trim()
    ) {
      return message.id;
    }
  }
  return "";
}

/**
 * Whether a fresh execution block exists below the given message. When one
 * appears after the reading-locked answer, the locked text was intermediate
 * narration rather than the final answer and the viewport must return to
 * tail-following so the resumed execution stays visible.
 */
export function hasExecutionBlockAfter(
  items: readonly AnswerDetectionMessage[],
  messageId: string,
): boolean {
  const id = String(messageId ?? "");
  if (!id) return false;
  let sawExecutionBoundary = false;
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index]!;
    if (item.id === id) {
      return sawExecutionBoundary;
    }
    if (ANSWER_PHASE_BOUNDARY_KINDS.has(String(item.kind ?? ""))) {
      sawExecutionBoundary = true;
    }
  }
  return false;
}

function stripStreamingOverlap(current: string, incoming: string): string {
  if (!current || !incoming) return incoming;
  if (incoming === current) return "";
  if (incoming.startsWith(current)) return incoming.slice(current.length);
  return incoming;
}

function getUnrenderedSnapshotText(
  items: readonly ChatItem[],
  snapshot: string,
  isLiveMessageId: (id: string) => boolean,
): { text: string; matched: boolean } {
  const normalizedSnapshot = String(snapshot ?? "").replace(/\r\n/g, "\n");
  let lastUserIndex = -1;
  for (let index = items.length - 1; index >= 0; index -= 1) {
    if (items[index]?.role === "user") {
      lastUserIndex = index;
      break;
    }
  }
  const turnAssistantTexts: string[] = [];
  let rendered = "";
  for (let index = lastUserIndex + 1; index < items.length; index += 1) {
    const item = items[index]!;
    if (item.role !== "assistant" || item.kind !== "text" || isLiveMessageId(item.id)) continue;
    const normalized = stripStreamingDisconnectNotice(String(item.content ?? "")).replace(/\r\n/g, "\n");
    rendered += normalized;
    if (normalized.length > 0) {
      turnAssistantTexts.push(normalized);
    }
  }
  if (rendered && normalizedSnapshot.startsWith(rendered)) {
    return { text: normalizedSnapshot.slice(rendered.length), matched: true };
  }
  if (turnAssistantTexts.some((text) => text === normalizedSnapshot)) {
    return { text: "", matched: true };
  }
  return { text: normalizedSnapshot, matched: false };
}

export function createStreamingActions(params: {
  liveActivityId: string;
  runtimeOrActive: (rt?: ProjectRuntime) => ProjectRuntime;
  setMessages: (items: ChatItem[], rt?: ProjectRuntime) => void;
  dropEmptyAssistantPlaceholder: (rt?: ProjectRuntime) => void;
  /** Retained for compatibility with older callers; insertion uses shared anchors. */
  findLastLiveIndex?: (items: ChatItem[]) => number;
  isLiveMessageId: (id: string) => boolean;
  randomId: (prefix: string) => string;
}) {
  const { liveActivityId, runtimeOrActive, setMessages, dropEmptyAssistantPlaceholder, isLiveMessageId, randomId } =
    params;

  const pendingFrameStates = new Set<ProjectRuntime>();
  let pendingFrame: number | null = null;
  let fallbackFlushTimer: number | null = null;

  // iOS can suspend requestAnimationFrame for minutes at a time (PWA backgrounding,
  // compositor stalls, low-power mode). rAF must remain an optimization, never the
  // only publish path — flush via timer when the frame clock stops.
  const FALLBACK_FLUSH_MS = 250;

  const clearFallbackFlushTimer = (): void => {
    if (fallbackFlushTimer === null) return;
    clearTimeout(fallbackFlushTimer);
    fallbackFlushTimer = null;
  };

  const flushStreamingFrame = (): void => {
    pendingFrame = null;
    clearFallbackFlushTimer();
    const states = [...pendingFrameStates];
    pendingFrameStates.clear();
    for (const state of states) {
      setMessages(state.messages.value.slice(), state);
    }
  };

  const scheduleStreamingFrame = (state: ProjectRuntime): void => {
    pendingFrameStates.add(state);
    if (pendingFrame !== null) return;

    const requestFrame = globalThis.requestAnimationFrame;
    if (typeof requestFrame !== "function") {
      // Non-visual environments (SSR and jsdom) do not provide a frame clock.
      // Flush synchronously there so state consumers keep the same contract.
      flushStreamingFrame();
      return;
    }

    // Use a sentinel while invoking requestAnimationFrame because test clocks
    // are allowed to invoke the callback synchronously.
    pendingFrame = -1;
    const frame = requestFrame(() => flushStreamingFrame());
    if (pendingFrame === -1) pendingFrame = frame;
    if (pendingFrame === null) return; // synchronous test clock already flushed
    fallbackFlushTimer = setTimeout(() => {
      fallbackFlushTimer = null;
      if (pendingFrame === null) return;
      if (typeof globalThis.cancelAnimationFrame === "function" && pendingFrame > 0) {
        globalThis.cancelAnimationFrame(pendingFrame);
      }
      flushStreamingFrame();
    }, FALLBACK_FLUSH_MS);
  };

  const findActiveStreamingAssistantIndex = (items: ChatItem[]): number => {
    for (let i = items.length - 1; i >= 0; i--) {
      const msg = items[i]!;
      if (isLiveMessageId(msg.id)) continue;
      // Tool execution blocks, patches, and subagent cards demarcate phase boundaries.
      // Assistant text before a tool or subagent call belongs to a prior conversational
      // phase and must not be concatenated into.
      if (msg.kind === "execute" || msg.kind === "command" || msg.kind === "patch" || msg.kind === "subagent") {
        return -1;
      }
      if (msg.role === "assistant" && msg.kind === "text" && msg.streaming) {
        return i;
      }
    }
    return -1;
  };

  const clearLiveActivityTimer = (state: ProjectRuntime): void => {
    if (state.liveActivityTtlTimer === null) return;
    window.clearTimeout(state.liveActivityTtlTimer);
    state.liveActivityTtlTimer = null;
  };

  const clearLiveActivity = (rt?: ProjectRuntime): void => {
    const state = runtimeOrActive(rt);
    clearLiveActivityTimer(state);
    clearLiveActivityWindow(state.liveActivity);

    const existing = state.messages.value;
    let hasLiveActivity = false;
    for (let index = existing.length - 1; index >= 0; index -= 1) {
      if (existing[index]?.id === liveActivityId) {
        hasLiveActivity = true;
        break;
      }
    }
    if (!hasLiveActivity) return;
    setMessages(existing.filter((m) => m.id !== liveActivityId), state);
  };

  const sealStreamingAssistantMessages = (items: ChatItem[]): { next: ChatItem[]; updated: boolean } => {
    let updated = false;
    for (let index = 0; index < items.length; index += 1) {
      const m = items[index]!;
      if (m.role === "assistant" && m.streaming && !isLiveMessageId(m.id)) {
        updated = true;
        break;
      }
    }
    if (!updated) {
      return { next: items, updated: false };
    }
    const next: ChatItem[] = [];
    for (const m of items) {
      if (m.role === "assistant" && m.streaming && !isLiveMessageId(m.id)) {
        if (isEmptyAssistantTextPlaceholder(m)) {
          continue;
        }
        next.push({ ...m, streaming: false });
        continue;
      }
      next.push(m);
    }
    return { next, updated: true };
  };

  const upsertStreamingDelta = (
    delta: string,
    rt?: ProjectRuntime,
    ts?: number,
    options?: { preserveRepeatedText?: boolean },
  ): void => {
    const state = runtimeOrActive(rt);
    const chunk = String(delta ?? "");
    if (!chunk) return;
    dropEmptyAssistantPlaceholder(state);
    const existing = state.messages.value;
    const streamIndex = findActiveStreamingAssistantIndex(existing);
    if (streamIndex >= 0) {
      const current = String(existing[streamIndex]!.content ?? "");
      const nextChunk = options?.preserveRepeatedText ? chunk : stripStreamingOverlap(current, chunk);
      if (!nextChunk) return;
      const rawMessages = toRaw(state.messages.value) as ChatItem[];
      const rawMessage = toRaw(rawMessages[streamIndex]) as ChatItem | undefined;
      if (!rawMessage) return;
      rawMessage.content = current + nextChunk;
      scheduleStreamingFrame(state);
      return;
    }

    // Seal any earlier in-flight assistant bubbles from previous phases
    const { next: sealedExisting } = sealStreamingAssistantMessages(existing);

    const nextItem: ChatItem = {
      id: randomId("stream"),
      role: "assistant",
      kind: "text",
      content: chunk,
      streaming: true,
      ts: (Number.isFinite(ts) && (ts as number) > 0) ? Math.floor(ts as number) : Date.now(),
    };
    const insertAt = findAssistantInsertIndex(sealedExisting);
    const rawMessages = toRaw(state.messages.value) as ChatItem[];
    const nextMessages = [...sealedExisting.slice(0, insertAt), nextItem, ...sealedExisting.slice(insertAt)].map(
      (message) => toRaw(message) as ChatItem,
    );
    invalidateTurnSemanticOrder(rawMessages);
    rawMessages.splice(0, rawMessages.length, ...nextMessages);
    scheduleStreamingFrame(state);
  };

  const sealActiveStreamingAssistant = (rt?: ProjectRuntime): void => {
    const state = runtimeOrActive(rt);
    const { next, updated } = sealStreamingAssistantMessages(state.messages.value);
    if (updated) {
      setMessages(next, state);
    }
  };

  /**
   * Replace the in-flight assistant text with an absolute snapshot.
   *
   * `delta` frames are relative and live-only; a client that reconnects mid-turn
   * never sees the ones it missed. The server persists a coalesced `delta_snapshot`
   * carrying the full text so far, and catch-up applies it here — the streaming
   * block is rewritten rather than appended to, so replaying a snapshot is idempotent.
   */
  const replaceStreamingText = (text: string, rt?: ProjectRuntime, ts?: number): void => {
    const state = runtimeOrActive(rt);
    const nextText = String(text ?? "");
    if (!nextText) return;
    dropEmptyAssistantPlaceholder(state);
    const existing = state.messages.value;
    const recovered = getUnrenderedSnapshotText(existing, nextText, isLiveMessageId);
    const streamIndex = findActiveStreamingAssistantIndex(existing);
    if (streamIndex >= 0) {
      const current = String(existing[streamIndex]!.content ?? "");
      const nextContent = recovered.matched ? current + recovered.text : nextText;
      if (current === nextContent) return;
      const next = existing.slice();
      next[streamIndex] = {
        ...existing[streamIndex]!,
        content: nextContent,
        ...(Number.isFinite(ts) && (ts as number) > 0
          ? { ts: Math.floor(ts as number) }
          : {}),
      };
      setMessages(next, state);
      return;
    }

    if (recovered.matched && !recovered.text) return;

    const { next: sealedExisting } = sealStreamingAssistantMessages(existing);

    const nextItem: ChatItem = {
      id: randomId("stream"),
      role: "assistant",
      kind: "text",
      content: recovered.text,
      streaming: true,
      ts: (Number.isFinite(ts) && (ts as number) > 0) ? Math.floor(ts as number) : Date.now(),
    };
    const insertAt = findAssistantInsertIndex(sealedExisting);
    setMessages([...sealedExisting.slice(0, insertAt), nextItem, ...sealedExisting.slice(insertAt)], state);
  };

  // Keep reasoning in the internal message state for backwards compatibility
  // and for history reconciliation. MainChatMessageList deliberately filters
  // these items, so they never become standalone visible blocks.
  const upsertThoughtDelta = (delta: string, rt?: ProjectRuntime): void => {
    const state = runtimeOrActive(rt);
    const chunk = String(delta ?? "");
    if (!chunk) return;
    dropEmptyAssistantPlaceholder(state);
    const existing = state.messages.value;
    let thoughtIndex = -1;
    for (let index = existing.length - 1; index >= 0; index -= 1) {
      const m = existing[index]!;
      if (m.role === "assistant" && m.kind === "thought" && m.streaming) {
        thoughtIndex = index;
        break;
      }
    }

    if (thoughtIndex >= 0) {
      const current = String(existing[thoughtIndex]!.content ?? "");
      const nextChunk = stripStreamingOverlap(current, chunk);
      if (!nextChunk) return;
      const next = existing.slice();
      next[thoughtIndex] = {
        ...existing[thoughtIndex]!,
        content: current + nextChunk,
      };
      setMessages(next, state);
      return;
    }

    const nextItem: ChatItem = {
      id: randomId("thought"),
      role: "assistant",
      kind: "thought",
      content: chunk,
      streaming: true,
      ts: Date.now(),
    };
    const insertAt = findProcessInsertIndex(existing);
    setMessages([...existing.slice(0, insertAt), nextItem, ...existing.slice(insertAt)], state);
  };

  const upsertLiveActivity = (rt?: ProjectRuntime): void => {
    const state = runtimeOrActive(rt);
    dropEmptyAssistantPlaceholder(state);
    const markdown = renderLiveActivityMarkdown(state.liveActivity);

    const existing = state.messages.value;

    if (!markdown) {
      clearLiveActivityTimer(state);
      let hasLiveActivity = false;
      for (let index = existing.length - 1; index >= 0; index -= 1) {
        if (existing[index]?.id === liveActivityId) {
          hasLiveActivity = true;
          break;
        }
      }
      if (!hasLiveActivity) return;
      setMessages(existing.filter((m) => m.id !== liveActivityId), state);
      return;
    }

    let idx = -1;
    for (let index = existing.length - 1; index >= 0; index -= 1) {
      if (existing[index]?.id === liveActivityId) {
        idx = index;
        break;
      }
    }
    const nextItem: ChatItem = {
      id: liveActivityId,
      role: "assistant",
      kind: "text",
      content: markdown,
      streaming: true,
      ts: (idx >= 0 ? existing[idx]!.ts : null) ?? Date.now(),
    };
    const withoutActivity = idx >= 0 ? [...existing.slice(0, idx), ...existing.slice(idx + 1)] : existing;

    const insertAt = findProcessInsertIndex(withoutActivity);

    const next = [...withoutActivity.slice(0, insertAt), nextItem, ...withoutActivity.slice(insertAt)];
    setMessages(next, state);

    clearLiveActivityTimer(state);
    state.liveActivityTtlTimer = window.setTimeout(() => {
      clearLiveActivity(state);
    }, LIVE_ACTIVITY_TTL_MS);
  };

  const clearStepLive = (rt?: ProjectRuntime, options?: { skipMessageUpdate?: boolean }): void => {
    const state = runtimeOrActive(rt);
    clearLiveActivityTimer(state);
    clearLiveActivityWindow(state.liveActivity);
    if (options?.skipMessageUpdate) return;
    const existing = state.messages.value;
    // Keep persisted legacy live-step messages readable. Only transient
    // activity and retired reasoning cards are cleared when a turn seals.
    let needsPrune = false;
    for (let index = 0; index < existing.length; index += 1) {
      const m = existing[index]!;
      if (m.id === liveActivityId || m.kind === "thought" || m.kind === "plan") {
        needsPrune = true;
        break;
      }
    }
    if (!needsPrune) return;
    const next = existing.filter(
      (m) => m.id !== liveActivityId && m.kind !== "thought" && m.kind !== "plan",
    );
    setMessages(next, state);
  };

  return {
    upsertStreamingDelta,
    replaceStreamingText,
    upsertThoughtDelta,
    upsertLiveActivity,
    clearStepLive,
    sealActiveStreamingAssistant,
    flushStreamingFrame,
  };
}
