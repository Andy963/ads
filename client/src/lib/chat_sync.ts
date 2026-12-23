import { toRaw } from "vue";
import type { ChatItem } from "../app/controllerTypes";
import { isLiveMessageId } from "../app/chatLive";

type ComparableChat = {
  role: ChatItem["role"];
  kind: ChatItem["kind"];
  content: string;
  command: string;
  identity: string;
};

const LEGACY_STREAM_DISCONNECT_NOTICE = "[connection lost before this response finished; waiting for reconnect sync]";
export const STREAM_DISCONNECT_NOTICE = "[连接中断：这段回复尚未完成，正在等待重连同步]";
export const EXECUTE_DISCONNECT_NOTICE = "[连接中断：命令输出可能不完整，正在等待重连同步]";

function normalizeContentForMerge(text: string): string {
  return stripStreamingDisconnectNotice(String(text ?? "").replace(/\r\n/g, "\n"))
    .replace(new RegExp(`(?:^|\\n)${escapeRegExp(EXECUTE_DISCONNECT_NOTICE)}$`), "")
    .trim();
}

function escapeRegExp(text: string): string {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

export function stripStreamingDisconnectNotice(text: string): string {
  return String(text ?? "")
    .replace(new RegExp(`\\n\\n${escapeRegExp(STREAM_DISCONNECT_NOTICE)}$`), "")
    .replace(new RegExp(`\\n\\n${escapeRegExp(LEGACY_STREAM_DISCONNECT_NOTICE)}$`), "");
}

function isTransientExecutePreview(item: ChatItem): boolean {
  return item.kind === "execute" && item.streaming === true;
}

function withoutLiveAndTransientExecute(items: ChatItem[], liveStepId: string): ChatItem[] {
  const filtered = items.filter((m) => m.id !== liveStepId && !isTransientExecutePreview(m));
  const lastPlanIndex = new Map<string, number>();
  for (let i = 0; i < filtered.length; i += 1) {
    const planId = String(filtered[i]?.plan?.planId ?? "").trim();
    if (planId) lastPlanIndex.set(planId, i);
  }
  return filtered.filter((item, index) => {
    const planId = String(item.plan?.planId ?? "").trim();
    return !planId || lastPlanIndex.get(planId) === index;
  });
}

function preferServerPlanSnapshots(local: ChatItem[], server: ChatItem[]): ChatItem[] {
  const serverPlanIds = new Set(
    server.map((item) => String(item.plan?.planId ?? "").trim()).filter(Boolean),
  );
  if (serverPlanIds.size === 0) return local;
  return local.filter((item) => {
    const planId = String(item.plan?.planId ?? "").trim();
    return !planId || !serverPlanIds.has(planId);
  });
}

function toComparable(items: ChatItem[]): ComparableChat[] {
  return items.map((m) => ({
    role: m.role,
    kind: m.kind,
    content: normalizeContentForMerge(m.content),
    command: m.kind === "execute" ? String(m.command ?? "").trim() : "",
    identity: stableTranscriptIdentity(m),
  }));
}

function stableTranscriptIdentity(item: ChatItem): string {
  if (item.kind === "subagent") {
    const childId = String(item.subagent?.childSessionId ?? "").trim();
    const subagentId = String(item.subagent?.id ?? "").trim();
    const rawId = String(item.id ?? "").trim();
    const key = childId || subagentId || rawId;
    if (key) return `subagent:${key}`;
  }
  if (item.role === "system" && item.kind === "text") {
    const id = String(item.id ?? "").trim();
    const actionStepMarker = ":action-step:";
    const liveActionStepIndex = id.indexOf(actionStepMarker);
    if (id.startsWith("action-step:")) {
      return `action-step:${id.slice("action-step:".length)}`;
    }
    if (liveActionStepIndex >= 0) {
      return `action-step:${id.slice(liveActionStepIndex + actionStepMarker.length)}`;
    }
    if (id.startsWith("h-action-step-")) {
      const identity = id.slice("h-action-step-".length);
      if (identity && !/^\d+$/.test(identity)) return `action-step:${identity}`;
    }
    if (id.endsWith(":delivery")) {
      const jobId = id.slice(0, -":delivery".length);
      if (jobId) return `pr-delivery:${jobId}`;
    }
  }
  if (item.role === "assistant" && item.kind === "text") {
    const id = String(item.id ?? "").trim();
    if (id.startsWith("assistant-item:")) return id;
    return "";
  }
  if (item.role !== "user") return "";
  const id = String(item.id ?? "").trim();
  if (!id || /^h-u-\d+$/.test(id) || !id.includes("-")) return "";
  return id;
}

function comparableKey(chat: ComparableChat): string {
  return `${chat.role}\u0000${chat.kind}\u0000${chat.command}\u0000${chat.content}`;
}

function comparableMatches(left: ComparableChat, right: ComparableChat): boolean {
  if (left.role !== right.role || left.kind !== right.kind) return false;
  const isStrictIdentity = (identity: string): boolean =>
    identity.startsWith("action-step:") ||
    identity.startsWith("pr-delivery:") ||
    identity.startsWith("subagent:");
  if (isStrictIdentity(left.identity) || isStrictIdentity(right.identity)) {
    return Boolean(left.identity && right.identity && left.identity === right.identity);
  }
  if (left.identity && right.identity) return left.identity === right.identity;
  return comparableKey(left) === comparableKey(right);
}

function canReplaceLocalTailWithServer(local: ChatItem, server: ChatItem): boolean {
  if (local.role !== server.role || local.kind !== server.kind) return false;
  if (local.role === "assistant" && (local.kind === "text" || local.kind === "thought")) return true;
  if (local.kind !== "execute") return false;

  const localCommand = String(local.command ?? "").trim();
  const serverCommand = String(server.command ?? "").trim();
  return Boolean(localCommand) && localCommand === serverCommand;
}

function shouldHydrateExecuteMetadata(local: ChatItem, server: ChatItem): boolean {
  if (local.kind !== "execute" || server.kind !== "execute") return false;
  const localCommand = String(local.command ?? "").trim();
  const serverCommand = String(server.command ?? "").trim();
  if (!localCommand || localCommand !== serverCommand) return false;
  return (
    Boolean(server.fullContent && server.fullContent !== local.fullContent) ||
    server.hiddenLineCount !== local.hiddenLineCount ||
    String(local.content ?? "").includes(EXECUTE_DISCONNECT_NOTICE)
  );
}

function isDisconnectMarkedTail(item: ChatItem): boolean {
  const content = String(item.content ?? "");
  if (item.role === "assistant" && item.kind === "text") {
    return content.includes(STREAM_DISCONNECT_NOTICE) || content.includes(LEGACY_STREAM_DISCONNECT_NOTICE);
  }
  if (item.kind === "execute") {
    return content.includes(EXECUTE_DISCONNECT_NOTICE);
  }
  return false;
}

function mergeTurnTimingFromServer(
  localTiming: ChatItem["turnTiming"],
  serverTiming: ChatItem["turnTiming"],
): ChatItem["turnTiming"] {
  if (!serverTiming) return localTiming;
  if (serverTiming.status !== "running") return serverTiming;
  if (
    localTiming &&
    localTiming.status !== "running" &&
    localTiming.startedAt !== undefined &&
    serverTiming.startedAt !== undefined &&
    localTiming.startedAt === serverTiming.startedAt
  ) {
    return localTiming;
  }
  return serverTiming;
}

function hydrateOverlappingMessageMetadata(local: ChatItem[], localIdx: number, serverItem: ChatItem): ChatItem[] {
  const localItem = local[localIdx];
  if (!localItem) return local;
  if (localItem.kind === "subagent" && serverItem.kind === "subagent" && serverItem.subagent) {
    const localSub = localItem.subagent;
    const serverSub = serverItem.subagent;
    const localRunning = !localSub || localSub.status === "running";
    const serverTerminal = serverSub.status !== "running";
    const serverRev = serverSub.revision ?? 0;
    const localRev = localSub?.revision ?? 0;
    const shouldTakeServer =
      (localRunning && serverTerminal) ||
      (serverTerminal && serverRev >= localRev) ||
      (!localRunning && !serverTerminal ? false : serverRev > localRev);
    if (shouldTakeServer) {
      const next = local.slice();
      next[localIdx] = {
        ...localItem,
        content: serverItem.content || localItem.content,
        streaming: false,
        ts: serverItem.ts ?? localItem.ts,
        subagent: {
          ...(localSub ?? serverSub),
          ...serverSub,
          childSessionId: serverSub.childSessionId ?? localSub?.childSessionId,
          transcriptMode: serverSub.transcriptMode ?? localSub?.transcriptMode,
          readOnly: serverSub.readOnly ?? localSub?.readOnly,
          revision: Math.max(localRev, serverRev) || undefined,
        },
      };
      return next;
    }
    return local;
  }
  if (localItem.role === "assistant" && localItem.kind === "text" && serverItem.role === "assistant" && serverItem.kind === "text") {
    const localRaw = String(localItem.content ?? "");
    const serverRaw = String(serverItem.content ?? "");
    const hasDisconnectNotice =
      localRaw.includes(STREAM_DISCONNECT_NOTICE) || localRaw.includes(LEGACY_STREAM_DISCONNECT_NOTICE);
    const shouldHydrateContent =
      Boolean(serverRaw.trim()) &&
      (hasDisconnectNotice || (serverItem.assistantCompleted === true && serverRaw !== localRaw));
    if (shouldHydrateContent) {
      const next = local.slice();
      next[localIdx] = {
        ...localItem,
        content: serverRaw,
        streaming: false,
        ts: serverItem.ts ?? localItem.ts,
        assistantCompleted: serverItem.assistantCompleted ?? localItem.assistantCompleted,
      };
      return next;
    }
  }
  if (shouldHydrateExecuteMetadata(localItem, serverItem)) {
    const next = local.slice();
    next[localIdx] = {
      ...localItem,
      content: String(localItem.content ?? "").includes(EXECUTE_DISCONNECT_NOTICE)
        ? serverItem.content
        : localItem.content,
      fullContent: serverItem.fullContent ?? localItem.fullContent,
      hiddenLineCount: serverItem.hiddenLineCount ?? localItem.hiddenLineCount,
    };
    return next;
  }
  const clearDeliveryState =
    localItem.role === "user" && serverItem.role === "user" && localItem.deliveryState !== undefined;
  const mergedTiming = mergeTurnTimingFromServer(localItem.turnTiming, serverItem.turnTiming);
  const timingChanged =
    mergedTiming !== localItem.turnTiming &&
    JSON.stringify(mergedTiming) !== JSON.stringify(localItem.turnTiming);
  const mergedExecution =
    serverItem.execution
      ? { ...(localItem.execution ?? {}), ...serverItem.execution }
      : localItem.execution;
  const executionChanged =
    mergedExecution !== localItem.execution &&
    JSON.stringify(mergedExecution) !== JSON.stringify(localItem.execution);
  if (!timingChanged && !executionChanged && !clearDeliveryState) return local;
  const next = local.slice();
  const updated: ChatItem = {
    ...localItem,
    ...(mergedExecution ? { execution: mergedExecution } : {}),
    ...(mergedTiming ? { turnTiming: mergedTiming } : {}),
  };
  if (clearDeliveryState) delete updated.deliveryState;
  next[localIdx] = updated;
  return next;
}

export function finalizeStreamingOnDisconnect(items: ChatItem[], liveStepId: string): ChatItem[] {
  let next = items.slice();
  for (let i = next.length - 1; i >= 0; i--) {
    const m = next[i]!;
    if (m.id === liveStepId) continue;
    if (m.kind === "execute" && m.streaming) {
      const content = String(m.content ?? "");
      const markedContent = content.includes(EXECUTE_DISCONNECT_NOTICE)
        ? content
        : content.trim()
          ? `${content.trimEnd()}\n${EXECUTE_DISCONNECT_NOTICE}`
          : EXECUTE_DISCONNECT_NOTICE;
      next[i] = { ...m, streaming: false, content: markedContent };
      continue;
    }
    if (m.role !== "assistant" || !m.streaming) continue;
    const content = String(m.content ?? "");
    if (!content.trim()) {
      next = [...next.slice(0, i), ...next.slice(i + 1)];
      continue;
    }
    const markedContent = content.includes(STREAM_DISCONNECT_NOTICE) || content.includes(LEGACY_STREAM_DISCONNECT_NOTICE)
      ? content
      : `${content.trimEnd()}\n\n${STREAM_DISCONNECT_NOTICE}`;
    next[i] = { ...m, streaming: false, content: markedContent };
  }
  return next;
}

function findLcsAlignment(
  localCmp: ComparableChat[],
  serverCmp: ComparableChat[],
): Array<{ localIdx: number; serverIdx: number }> {
  const n = localCmp.length;
  const m = serverCmp.length;
  if (n === m && localCmp.every((item, i) => comparableMatches(item, serverCmp[i]!))) {
    return localCmp.map((_, i) => ({ localIdx: i, serverIdx: i }));
  }

  const dp: number[][] = Array.from({ length: n + 1 }, () => new Array(m + 1).fill(0));
  for (let i = 0; i < n; i++) {
    for (let j = 0; j < m; j++) {
      if (comparableMatches(localCmp[i]!, serverCmp[j]!)) {
        dp[i + 1]![j + 1] = dp[i]![j]! + 1;
      } else {
        dp[i + 1]![j + 1] = Math.max(dp[i + 1]![j]!, dp[i]![j + 1]!);
      }
    }
  }

  const alignment: Array<{ localIdx: number; serverIdx: number }> = [];
  let i = n;
  let j = m;
  while (i > 0 && j > 0) {
    if (comparableMatches(localCmp[i - 1]!, serverCmp[j - 1]!)) {
      alignment.unshift({ localIdx: i - 1, serverIdx: j - 1 });
      i--;
      j--;
    } else if (dp[i]![j - 1]! >= dp[i - 1]![j]!) {
      j--;
    } else {
      i--;
    }
  }

  return alignment;
}

function isEmptyAssistantPlaceholder(item: ChatItem): boolean {
  return item.role === "assistant" && (item.kind === "text" || item.kind === "thought") &&
    !normalizeContentForMerge(item.content);
}

function reconcileEmptyAssistantGap(local: ChatItem[], server: ChatItem[], nextAnchor?: ChatItem): [ChatItem[], ChatItem[]] {
  // Only reconcile within a shared turn. A later optimistic user turn still
  // needs its own waiting indicator until the server acknowledges it.
  if (server.some((item) => item.role === "user")) return [local, server];
  const pendingUserIndex = local.findIndex((item) => item.role === "user");
  if (pendingUserIndex >= 0) {
    const prefix = local.slice(0, pendingUserIndex);
    if (prefix.length === 0 || !prefix.every(isEmptyAssistantPlaceholder)) return [local, server];
    const [pending, completed] = reconcileEmptyAssistantGap(prefix, server, nextAnchor);
    return [[...pending, ...completed, ...local.slice(pendingUserIndex)], []];
  }
  const placeholders = local.filter(isEmptyAssistantPlaceholder);
  if (placeholders.length === 0) return [local, server];
  const isReply = (item: ChatItem): boolean => item.role === "assistant" &&
    (item.kind === "text" || item.kind === "thought") && item.streaming !== true &&
    Boolean(normalizeContentForMerge(item.content));
  const reply = server.find(isReply);
  const terminal = reply || server.some((item) => item.kind === "error") ||
    (nextAnchor && (isReply(nextAnchor) || nextAnchor.kind === "error"));
  if (!terminal) return [local, server];
  const placeholder = reply && placeholders.find((item) => item.kind === reply.kind);
  return [
    local.filter((item) => !isEmptyAssistantPlaceholder(item)),
    placeholder ? server.map((item) => item === reply ? { ...item, id: placeholder.id, streaming: false } : item) : server,
  ];
}

function alignAndBackfillHistory(
  local: ChatItem[],
  server: ChatItem[],
  alignment: Array<{ localIdx: number; serverIdx: number }>,
): ChatItem[] {
  const result: ChatItem[] = [];
  let prevLocalIdx = -1;
  let prevServerIdx = -1;

  for (let k = 0; k <= alignment.length; k++) {
    const pair = alignment[k];
    const curLocalIdx = pair ? pair.localIdx : local.length;
    const curServerIdx = pair ? pair.serverIdx : server.length;

    const [localSlice, serverSlice] = reconcileEmptyAssistantGap(
      local.slice(prevLocalIdx + 1, curLocalIdx),
      server.slice(prevServerIdx + 1, curServerIdx),
      pair ? server[curServerIdx] : undefined,
    );

    if (k === alignment.length) {
      let hydratedTail = localSlice;
      if (serverSlice.length === 0) {
        if (hydratedTail.length > 0 && hydratedTail.every(isDisconnectMarkedTail)) {
          hydratedTail = [];
        }
        result.push(...hydratedTail);
      } else {
        const firstNew = serverSlice[0]!;
        const reconciledTail = hydratedTail.filter(
          (item) => !isDisconnectMarkedTail(item) || canReplaceLocalTailWithServer(item, firstNew),
        );
        const lastLocal = reconciledTail[reconciledTail.length - 1];
        if (lastLocal && canReplaceLocalTailWithServer(lastLocal, firstNew)) {
          const localText = normalizeContentForMerge(lastLocal.content);
          const serverText = normalizeContentForMerge(firstNew.content);
          const replacesTruncatedTail =
            localText && serverText.startsWith(localText) && serverText.length > localText.length;
          const replacesEmptyExecuteNotice = lastLocal.kind === "execute" && !localText && Boolean(serverText);
          if (serverText && (replacesTruncatedTail || replacesEmptyExecuteNotice)) {
            const replaced = { ...firstNew, id: lastLocal.id };
            result.push(...reconciledTail.slice(0, -1), replaced, ...serverSlice.slice(1));
          } else {
            result.push(...reconciledTail, ...serverSlice);
          }
        } else {
          result.push(...reconciledTail, ...serverSlice);
        }
      }
    } else {
      const localSliceComparable = toComparable(localSlice);
      const missingFromServer = serverSlice.filter(
        (item) => !localSliceComparable.some((localItem) => comparableMatches(localItem, toComparable([item])[0]!)),
      );
      result.push(...missingFromServer, ...localSlice);

      const anchorLocal = local[curLocalIdx]!;
      const anchorServer = server[curServerIdx]!;
      result.push(hydrateOverlappingMessageMetadata([anchorLocal], 0, anchorServer)[0]!);
    }

    prevLocalIdx = curLocalIdx;
    prevServerIdx = curServerIdx;
  }

  return result;
}

function hasTerminalAssistant(server: ChatItem[]): boolean {
  return server.some(
    (item) => item.role === "assistant" && item.kind === "text" && Boolean(normalizeContentForMerge(item.content)),
  );
}

function insertLocalPendingTurn(result: ChatItem[], turn: ChatItem[]): void {
  if (turn.length === 0) return;
  const userTs = Number(turn[0]?.ts);
  const insertAt = Number.isFinite(userTs) && userTs > 0
    ? result.findIndex((item) => {
        const itemTs = Number(item.ts);
        return Number.isFinite(itemTs) && itemTs > userTs;
      })
    : -1;
  if (insertAt < 0) {
    result.push(...turn);
  } else {
    result.splice(insertAt, 0, ...turn);
  }
}

/**
 * Keep optimistic turns that the server has not acknowledged while treating
 * persisted terminal assistant messages as authoritative.
 *
 * This is the fallback for a snapshot with no exact LCS overlap. It must not
 * choose one side wholesale: doing so either loses a terminal server reply or
 * drops the user's still-pending prompt.
 */
function mergeWithoutAlignment(local: ChatItem[], server: ChatItem[]): ChatItem[] {
  if (!hasTerminalAssistant(server)) {
    return preserveServerUserTurnsWithoutAssistant(local, server);
  }

  const serverComparable = toComparable(server);
  const localComparable = toComparable(local);
  const isServerMatch = (item: ComparableChat): boolean =>
    serverComparable.some((serverItem) => comparableMatches(item, serverItem));
  const result = server.slice();

  let pendingTurn: ChatItem[] = [];
  const flushPendingTurn = (): void => {
    if (pendingTurn.length === 0) return;
    insertLocalPendingTurn(result, pendingTurn);
    pendingTurn = [];
  };

  for (let index = 0; index < local.length; index += 1) {
    const item = local[index]!;
    if (item.role === "user") {
      flushPendingTurn();
      if (!isServerMatch(localComparable[index]!)) pendingTurn = [item];
      continue;
    }
    if (pendingTurn.length > 0 && !isServerMatch(localComparable[index]!)) {
      pendingTurn.push(item);
    }
  }
  flushPendingTurn();
  return result;
}

/**
 * No-overlap fallback when the server snapshot has no terminal assistant
 * entry (for example a turn that failed before any assistant output). The
 * server snapshot is still authoritative for the user prompts and failure
 * cards it persisted, so keep those even though the bulk of the local
 * transcript wins.
 */
function preserveServerUserTurnsWithoutAssistant(local: ChatItem[], server: ChatItem[]): ChatItem[] {
  const preservable = server.filter((item) => item.role === "user" || item.kind === "error");
  if (preservable.length === 0) return local;
  const localComparable = toComparable(local);
  const missing = preservable.filter((item) => {
    const comparable = toComparable([item])[0]!;
    return !localComparable.some((localItem) => comparableMatches(localItem, comparable));
  });
  if (missing.length === 0) return local;
  const result = local.slice();
  for (const item of missing) {
    insertLocalPendingTurn(result, [item]);
  }
  return result;
}

export function mergeHistoryFromServer(
  localMessages: ChatItem[],
  serverHistory: ChatItem[],
  liveStepId: string,
): ChatItem[] {
  const server = withoutLiveAndTransientExecute(serverHistory, liveStepId);
  const local = preferServerPlanSnapshots(withoutLiveAndTransientExecute(localMessages, liveStepId), server);
  if (local.length === 0) return server;
  if (server.length === 0) return local;

  const localCmp = toComparable(local);
  const serverCmp = toComparable(server);
  const alignment = findLcsAlignment(localCmp, serverCmp);
  if (alignment.length === 0) {
    return mergeWithoutAlignment(local, server);
  }

  return alignAndBackfillHistory(local, server, alignment);
}

export function getSemanticCardRank(item: ChatItem): number {
  if (item.role === "user") return 0;
  if (item.kind === "plan") return 1;
  if (item.kind === "thought" || isLiveMessageId(item.id)) return 2;
  return 3;
}

type TurnBounds = { start: number; end: number };

function getCurrentTurnBounds(messages: ChatItem[]): TurnBounds {
  let start = -1;
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    if (messages[index]?.role === "user") {
      start = index;
      break;
    }
  }
  if (start < 0) return { start: 0, end: messages.length };

  let end = messages.length;
  for (let index = start + 1; index < messages.length; index += 1) {
    if (messages[index]?.role === "user") {
      end = index;
      break;
    }
  }
  return { start, end };
}

/**
 * Return the insertion point for the current process/live card.
 *
 * A process card is a mutable status snapshot. It belongs after plan/thought
 * cards and every other live card, but before execute, patch, or assistant
 * output. Keeping this anchor explicit means live updates remain ordered even
 * when the caller's setter does not perform semantic normalization.
 */
export function findProcessInsertIndex(messages: ChatItem[]): number {
  const { start, end } = getCurrentTurnBounds(messages);
  let insertAt = Math.min(end, start + 1);
  for (let index = start + 1; index < end; index += 1) {
    const item = messages[index]!;
    if (isLiveMessageId(item.id)) {
      insertAt = index + 1;
      continue;
    }
    return index;
  }
  return insertAt;
}

/**
 * Return the insertion point for a command execution card in the current turn.
 * In an interleaved turn, execution blocks follow the explanation that triggered them,
 * remaining strictly ahead of live-progress indicators.
 */
export function findExecuteInsertIndex(messages: ChatItem[]): number {
  // Keep the execution card below the current turn's existing narrative.
  // Empty typing placeholders are intentionally included in this boundary so
  // an execution event cannot visually jump ahead of the assistant stream.
  return getCurrentTurnBounds(messages).end;
}

/** Return the end of the current turn for a newly-created assistant stream. */
export function findAssistantInsertIndex(messages: ChatItem[]): number {
  return getCurrentTurnBounds(messages).end;
}

const normalizedTurnOrderArrays = new WeakSet<readonly ChatItem[]>();

export function isTurnSemanticOrderNormalized(messages: readonly ChatItem[]): boolean {
  return normalizedTurnOrderArrays.has(toRaw(messages));
}

export function markTurnSemanticOrderNormalized(messages: readonly ChatItem[]): void {
  normalizedTurnOrderArrays.add(toRaw(messages));
}

export function invalidateTurnSemanticOrder(messages: readonly ChatItem[]): void {
  normalizedTurnOrderArrays.delete(toRaw(messages));
}

export function normalizeTurnSemanticOrder(messages: ChatItem[]): ChatItem[] {
  if (!Array.isArray(messages)) {
    return [];
  }
  if (messages.length <= 1) {
    markTurnSemanticOrderNormalized(messages);
    return messages;
  }

  // A reconnect or a legacy producer can replay the same fixed live id more
  // than once. Keep the newest snapshot so the renderer never receives
  // duplicate Vue keys or two visible process cards.
  let latestLiveIndex: Map<string, number> | null = null;
  let hasDuplicateLive = false;
  for (let index = 0; index < messages.length; index += 1) {
    const id = messages[index]!.id;
    if (!isLiveMessageId(id)) continue;
    if (!latestLiveIndex) {
      latestLiveIndex = new Map<string, number>();
    } else if (latestLiveIndex.has(id)) {
      hasDuplicateLive = true;
    }
    latestLiveIndex.set(id, index);
  }
  const deduplicated = !hasDuplicateLive
    ? messages
    : messages.filter((item, index) => !isLiveMessageId(item.id) || latestLiveIndex!.get(item.id) === index);

  let result: ChatItem[] | null = hasDuplicateLive ? [] : null;
  const appendRange = (start: number, end: number, sortTurn: boolean): void => {
    if (start >= end) return;
    const needsSort = sortTurn && !isTurnRangeOrdered(deduplicated, start, end);
    if (!needsSort) {
      if (result) {
        for (let idx = start; idx < end; idx += 1) {
          result.push(deduplicated[idx]!);
        }
      }
      return;
    }
    if (!result) {
      result = deduplicated.slice(0, start);
    }
    const sorted = sortSingleTurn(deduplicated.slice(start, end));
    for (let idx = 0; idx < sorted.length; idx += 1) {
      result.push(sorted[idx]!);
    }
  };

  let turnStart = -1;
  for (let i = 0; i < deduplicated.length; i += 1) {
    if (deduplicated[i]!.role === "user") {
      if (turnStart >= 0) {
        appendRange(turnStart, i, true);
      } else if (i > 0) {
        appendRange(0, i, false);
      }
      turnStart = i;
    }
  }

  if (turnStart >= 0) {
    appendRange(turnStart, deduplicated.length, true);
  } else {
    appendRange(0, deduplicated.length, true);
  }

  const output = result ?? deduplicated;
  markTurnSemanticOrderNormalized(output);
  return output;
}

function isTurnRangeOrdered(items: readonly ChatItem[], start: number, end: number): boolean {
  if (end - start <= 1) return true;
  let prevRank = getSemanticCardRank(items[start]!);
  for (let index = start + 1; index < end; index += 1) {
    const rank = getSemanticCardRank(items[index]!);
    if (rank < prevRank) return false;
    prevRank = rank;
  }
  return true;
}

function sortSingleTurn(turnItems: ChatItem[]): ChatItem[] {
  if (turnItems.length <= 1) return turnItems;

  const indexed = turnItems.map((item, originalIndex) => ({
    item,
    originalIndex,
    rank: getSemanticCardRank(item),
  }));

  indexed.sort((a, b) => {
    if (a.rank !== b.rank) {
      return a.rank - b.rank;
    }
    return a.originalIndex - b.originalIndex;
  });

  return indexed.map((x) => x.item);
}
