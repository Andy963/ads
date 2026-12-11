import { computed, getCurrentInstance, onBeforeUnmount, ref, shallowRef, type ComputedRef, type Ref } from "vue";

import {
  fetchSubagentDetail,
  type SubagentDetailResponse,
  type SubagentHistoryEntry,
  type SubagentSessionRecord,
} from "../../api/subagents";
import { AdsWebSocket, type WsMessage } from "../../api/ws";
import type {
  ChatCommandMeta,
  ChatItem,
  ChatPatch,
  ChatPatchFile,
  SubagentCardData,
  SubagentTranscriptMode,
} from "../../app/controllerTypes";
import { splitUnifiedDiffByPath } from "../../lib/patchDiff";

export interface SubagentSocketLike {
  onOpen?: () => void;
  onClose?: (ev: CloseEvent) => void;
  onError?: () => void;
  onMessage?: (msg: WsMessage) => void;
  connect(): void;
  close(): void;
}

export type SubagentSocketFactory = (options: {
  sessionId: string;
  chatSessionId: string;
  resume?: { afterSeq: number; laneGeneration: number };
}) => SubagentSocketLike;

export interface SubagentStreamCursor {
  endOffsets: Map<string, number>;
  snapshotRevisions: Map<string, number>;
}

export function createSubagentStreamCursor(): SubagentStreamCursor {
  return {
    endOffsets: new Map<string, number>(),
    snapshotRevisions: new Map<string, number>(),
  };
}

function finiteTs(value: unknown): number | undefined {
  if (typeof value === "number" && Number.isFinite(value) && value > 0) return value;
  return undefined;
}

function finiteOffset(value: unknown): number | null {
  if (typeof value === "number" && Number.isFinite(value) && value >= 0) return Math.floor(value);
  return null;
}

function normalizeStatus(raw: unknown): SubagentCardData["status"] {
  const s = String(raw ?? "").trim().toLowerCase();
  if (s === "running" || s === "in_progress" || s === "pending") return "running";
  if (s === "completed" || s === "pass" || s === "done") return "completed";
  if (s === "cancelled" || s === "canceled") return "cancelled";
  return "failed";
}

function normalizeTranscriptMode(raw: unknown): SubagentTranscriptMode | undefined {
  const m = String(raw ?? "").trim().toLowerCase();
  if (m === "full_stream" || m === "acp_bridged" || m === "upstream_snapshot") return m;
  return undefined;
}

function normalizeCommandStatus(raw: unknown): ChatCommandMeta["status"] {
  const s = String(raw ?? "").trim().toLowerCase();
  if (s === "running" || s === "in_progress") return "running";
  if (s === "failed" || s === "error" || s === "cancelled" || s === "canceled") return "failed";
  return "completed";
}

function parsePatchPayload(raw: unknown): ChatPatch | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  const diff = typeof obj.diff === "string" ? obj.diff : "";
  const truncated = typeof obj.truncated === "boolean" ? obj.truncated : undefined;
  const diffSections = diff.trim() ? splitUnifiedDiffByPath(diff) : [];
  const statsByPath = new Map<string, { added: number; removed: number }>();
  for (const section of diffSections) {
    let added = 0;
    let removed = 0;
    for (const line of section.diff.split("\n")) {
      if (line.startsWith("+") && !line.startsWith("+++")) added += 1;
      else if (line.startsWith("-") && !line.startsWith("---")) removed += 1;
    }
    statsByPath.set(section.path, { added, removed });
  }

  const files: ChatPatchFile[] = [];
  if (Array.isArray(obj.files)) {
    for (const entry of obj.files) {
      if (!entry || typeof entry !== "object" || Array.isArray(entry)) continue;
      const f = entry as Record<string, unknown>;
      const path = String(f.path ?? "").trim();
      if (!path) continue;
      const explicitAdded = typeof f.added === "number" && Number.isFinite(f.added) ? f.added : null;
      const explicitRemoved = typeof f.removed === "number" && Number.isFinite(f.removed) ? f.removed : null;
      const derived = statsByPath.get(path);
      files.push({
        path,
        added: explicitAdded ?? derived?.added ?? null,
        removed: explicitRemoved ?? derived?.removed ?? null,
      });
    }
  } else if (diffSections.length > 0) {
    for (const section of diffSections) {
      const derived = statsByPath.get(section.path);
      files.push({
        path: section.path,
        added: derived?.added ?? null,
        removed: derived?.removed ?? null,
      });
    }
  }

  if (files.length === 0 && !diff.trim()) return null;
  return {
    files,
    diff,
    ...(truncated ? { truncated } : {}),
  };
}

function parseCommandObject(raw: unknown, fallbackId: string, ts?: number): ChatItem | null {
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (!trimmed) return null;
    try {
      const parsed = JSON.parse(trimmed);
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        return parseCommandObject(parsed, fallbackId, ts);
      }
    } catch {
      // Fall through to plain command text.
    }
    return {
      id: `sub-cmd-${fallbackId}`,
      role: "system",
      kind: "command",
      content: trimmed,
      command: trimmed,
      commandMeta: {
        id: fallbackId,
        kind: "command",
        title: trimmed,
        status: "completed",
      },
      ts,
    };
  }
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const obj = raw as Record<string, unknown>;
  const cmdId = String(obj.id ?? obj.identity ?? "").trim() || fallbackId;
  const title = String(obj.title ?? obj.command ?? "").trim() || "Tool call";
  const kind = String(obj.kind ?? "tool").trim() || "tool";
  const detail = typeof obj.detail === "string" && obj.detail.trim() ? obj.detail.trim() : undefined;
  const status = normalizeCommandStatus(obj.status);
  const exitRaw = obj.exit_code ?? obj.exitCode;
  const exitCode = typeof exitRaw === "number" && Number.isFinite(exitRaw) ? exitRaw : undefined;
  const output = typeof obj.output === "string" && obj.output.trim() ? obj.output : undefined;
  return {
    id: `sub-cmd-${cmdId}`,
    role: "system",
    kind: "command",
    content: title,
    command: title,
    streaming: status === "running",
    commandMeta: {
      id: cmdId,
      kind,
      title,
      ...(detail ? { detail } : {}),
      status,
      ...(exitCode !== undefined ? { exitCode } : {}),
      ...(output ? { output } : {}),
    },
    ts,
  };
}

export function historyEntriesToSubagentMessages(entries: readonly SubagentHistoryEntry[]): ChatItem[] {
  const items: ChatItem[] = [];
  const commandIndexById = new Map<string, number>();

  entries.forEach((entry, index) => {
    const role = String(entry.role ?? "").trim().toLowerCase();
    const kind = String(entry.kind ?? "").trim().toLowerCase();
    const text = String(entry.text ?? "");
    const ts = finiteTs(entry.ts);

    if (role === "user") {
      if (!text.trim()) return;
      items.push({
        id: `sub-h-user-${index}`,
        role: "user",
        kind: "text",
        content: text,
        ts,
      });
      return;
    }

    if (kind === "thought" || role === "thought" || kind === "reasoning") {
      if (!text.trim()) return;
      items.push({
        id: `sub-h-thought-${index}`,
        role: "assistant",
        kind: "thought",
        content: text,
        ts,
      });
      return;
    }

    if (kind === "command") {
      const cmdItem = parseCommandObject(text, `h-${index}`, ts);
      if (!cmdItem) return;
      const existingIdx = cmdItem.commandMeta?.id ? commandIndexById.get(cmdItem.commandMeta.id) : undefined;
      if (existingIdx !== undefined) {
        items[existingIdx] = cmdItem;
      } else {
        if (cmdItem.commandMeta?.id) commandIndexById.set(cmdItem.commandMeta.id, items.length);
        items.push(cmdItem);
      }
      return;
    }

    if (kind === "file_change" || kind === "patch") {
      let patch: ChatPatch | null = null;
      try {
        patch = parsePatchPayload(JSON.parse(text));
      } catch {
        if (text.trim()) patch = { files: [], diff: text };
      }
      if (!patch) return;
      items.push({
        id: `sub-h-patch-${index}`,
        role: "assistant",
        kind: "patch",
        content: patch.diff,
        patch,
        ts,
      });
      return;
    }

    if (kind === "error" || role === "error") {
      if (!text.trim()) return;
      items.push({
        id: `sub-h-error-${index}`,
        role: "system",
        kind: "error",
        content: text,
        ts,
      });
      return;
    }

    if (role === "ai" || role === "assistant") {
      if (!text.trim()) return;
      items.push({
        id: `sub-h-ai-${index}`,
        role: "assistant",
        kind: "text",
        content: text,
        ts,
      });
    }
  });

  return items;
}

function sealStreamingItems(items: ChatItem[], kinds: ReadonlyArray<ChatItem["kind"]>): void {
  for (let i = 0; i < items.length; i += 1) {
    const item = items[i];
    if (item && item.streaming && kinds.includes(item.kind)) {
      items[i] = { ...item, streaming: false };
    }
  }
}

export function applySubagentChildFrame(
  current: readonly ChatItem[],
  frame: Record<string, unknown>,
  cursor?: SubagentStreamCursor,
): ChatItem[] {
  const type = String(frame.type ?? "").trim();
  if (!type) return current.slice();
  const ts = finiteTs(frame.ts) ?? Date.now();
  const next = current.slice();

  if (type === "history") {
    const rawItems = Array.isArray(frame.items) ? (frame.items as SubagentHistoryEntry[]) : [];
    return historyEntriesToSubagentMessages(rawItems);
  }

  if (type === "user") {
    const text = String(frame.text ?? "").trim();
    if (!text) return next;
    const eventId = String(frame.eventId ?? "").trim();
    const lastUser = [...next].reverse().find((item) => item.role === "user" && item.kind === "text");
    const hasAssistantReplyAfterLastUser = lastUser
      ? next
          .slice(next.indexOf(lastUser) + 1)
          .some((item) => item.role === "assistant" && item.kind === "text")
      : false;
    const alreadyPresent =
      (eventId && next.some((item) => item.id === `sub-${eventId}`)) ||
      (lastUser !== undefined && lastUser.content.trim() === text && !hasAssistantReplyAfterLastUser);
    if (!alreadyPresent) {
      next.push({
        id: eventId ? `sub-${eventId}` : `sub-user-${ts}-${next.length}`,
        role: "user",
        kind: "text",
        content: text,
        ts,
      });
    }
    return next;
  }

  if (type === "thought") {
    const delta = typeof frame.delta === "string" ? frame.delta : "";
    const fullText = typeof frame.text === "string" ? frame.text : "";
    const done = Boolean(frame.done);
    const last = next.at(-1);
    if (last && last.kind === "thought" && last.streaming) {
      const merged = fullText ? fullText : `${last.content}${delta}`;
      next[next.length - 1] = {
        ...last,
        content: merged,
        streaming: !done,
        ts,
      };
      return next;
    }
    const content = fullText || delta;
    if (!content.trim()) return next;
    if (done && next.some((item) => item.kind === "thought" && item.content.trim() === content.trim())) {
      return next;
    }
    next.push({
      id: `sub-thought-${ts}-${next.length}`,
      role: "assistant",
      kind: "thought",
      content,
      streaming: !done,
      ts,
    });
    return next;
  }

  if (type === "command") {
    sealStreamingItems(next, ["thought", "text"]);
    const cmdRaw = frame.command ?? frame;
    const fallbackId = String(frame.eventId ?? `${ts}-${next.length}`);
    const cmdItem = parseCommandObject(cmdRaw, fallbackId, ts);
    if (!cmdItem) return next;
    const cmdId = cmdItem.commandMeta?.id;
    const existingIdx = cmdId
      ? next.findIndex((item) => item.kind === "command" && item.commandMeta?.id === cmdId)
      : -1;
    if (existingIdx >= 0) {
      const prev = next[existingIdx]!;
      next[existingIdx] = {
        ...prev,
        ...cmdItem,
        commandMeta: {
          ...prev.commandMeta,
          ...cmdItem.commandMeta,
          detail: cmdItem.commandMeta?.detail ?? prev.commandMeta?.detail,
          output: cmdItem.commandMeta?.output ?? prev.commandMeta?.output,
        },
      };
    } else {
      next.push(cmdItem);
    }
    return next;
  }

  if (type === "patch") {
    const patch = parsePatchPayload(frame.patch ?? frame);
    if (!patch) return next;
    const eventId = String(frame.eventId ?? "").trim();
    const id = eventId ? `sub-patch-${eventId}` : `sub-patch-${ts}-${next.length}`;
    const existingIdx = next.findIndex((item) => item.id === id);
    const patchItem: ChatItem = {
      id,
      role: "assistant",
      kind: "patch",
      content: patch.diff,
      patch,
      ts,
    };
    if (existingIdx >= 0) {
      next[existingIdx] = patchItem;
    } else {
      next.push(patchItem);
    }
    return next;
  }

  if (type === "delta") {
    sealStreamingItems(next, ["thought"]);
    const rawDelta = typeof frame.delta === "string" ? frame.delta : "";
    if (!rawDelta) return next;
    let delta = rawDelta;
    const streamId = String(frame.streamId ?? frame.stream_id ?? "").trim();
    const startOffset = finiteOffset(frame.startOffset ?? frame.start_offset);
    const endOffset = finiteOffset(frame.endOffset ?? frame.end_offset);
    if (cursor && streamId && startOffset !== null && endOffset !== null) {
      const currentEnd = cursor.endOffsets.get(streamId) ?? 0;
      if (endOffset <= currentEnd) return next;
      if (startOffset < currentEnd) {
        delta = rawDelta.slice(Math.min(rawDelta.length, currentEnd - startOffset));
      }
      cursor.endOffsets.set(streamId, endOffset);
      if (!delta) return next;
    }
    const assistantItemId = String(frame.assistantItemId ?? "").trim();
    const targetId = assistantItemId ? `sub-ai-${assistantItemId}` : "";
    if (targetId) {
      const existingIdx = next.findIndex((item) => item.id === targetId);
      if (existingIdx >= 0) {
        const prev = next[existingIdx]!;
        next[existingIdx] = {
          ...prev,
          content: `${prev.content}${delta}`,
          streaming: true,
          ts,
        };
        return next;
      }
    } else {
      const last = next.at(-1);
      if (last && last.role === "assistant" && last.kind === "text" && last.streaming) {
        next[next.length - 1] = {
          ...last,
          content: `${last.content}${delta}`,
          ts,
        };
        return next;
      }
    }
    next.push({
      id: targetId || `sub-ai-${ts}-${next.length}`,
      role: "assistant",
      kind: "text",
      content: delta,
      streaming: true,
      ts,
    });
    return next;
  }

  if (type === "delta_snapshot") {
    const text = typeof frame.text === "string"
      ? frame.text
      : typeof frame.delta === "string"
        ? frame.delta
        : "";
    if (!text) return next;
    const streamId = String(frame.streamId ?? frame.stream_id ?? "").trim();
    const revisionRaw = Number(frame.revision);
    const revision = Number.isFinite(revisionRaw) && revisionRaw > 0 ? Math.floor(revisionRaw) : 0;
    const endOffset = finiteOffset(frame.endOffset ?? frame.end_offset);
    if (cursor && streamId) {
      const previousRevision = cursor.snapshotRevisions.get(streamId) ?? 0;
      const previousEnd = cursor.endOffsets.get(streamId) ?? 0;
      if (revision > 0 && revision < previousRevision) return next;
      if (endOffset !== null && endOffset <= previousEnd) {
        if (revision > 0) cursor.snapshotRevisions.set(streamId, Math.max(previousRevision, revision));
        return next;
      }
      if (revision > 0) cursor.snapshotRevisions.set(streamId, Math.max(previousRevision, revision));
      if (endOffset !== null) cursor.endOffsets.set(streamId, Math.max(previousEnd, endOffset));
    }
    const assistantItemId = String(frame.assistantItemId ?? "").trim();
    const targetId = assistantItemId ? `sub-ai-${assistantItemId}` : "";
    const existingIdx = targetId
      ? next.findIndex((item) => item.id === targetId)
      : next.findIndex((item) => item.role === "assistant" && item.kind === "text" && item.streaming);
    if (existingIdx >= 0) {
      next[existingIdx] = {
        ...next[existingIdx]!,
        content: text,
        streaming: true,
        ts,
      };
    } else {
      next.push({
        id: targetId || `sub-ai-snap-${ts}`,
        role: "assistant",
        kind: "text",
        content: text,
        streaming: true,
        ts,
      });
    }
    return next;
  }

  if (type === "assistant_item") {
    sealStreamingItems(next, ["thought"]);
    const text = String(frame.assistantItemText ?? frame.text ?? "");
    if (!text.trim()) return next;
    const assistantItemId = String(frame.assistantItemId ?? "").trim();
    const targetId = assistantItemId ? `sub-ai-${assistantItemId}` : "";
    const existingIdx = targetId
      ? next.findIndex((item) => item.id === targetId)
      : next.findIndex((item) => item.role === "assistant" && item.kind === "text" && item.streaming);
    if (existingIdx >= 0) {
      next[existingIdx] = {
        ...next[existingIdx]!,
        content: text,
        streaming: false,
        ts,
      };
    } else if (!next.some((item) => item.role === "assistant" && item.kind === "text" && item.content.trim() === text.trim())) {
      next.push({
        id: targetId || `sub-ai-${ts}-${next.length}`,
        role: "assistant",
        kind: "text",
        content: text,
        streaming: false,
        ts,
      });
    }
    return next;
  }

  if (type === "phase_complete") {
    sealStreamingItems(next, ["thought", "text"]);
    return next;
  }

  if (type === "result") {
    sealStreamingItems(next, ["thought", "text", "command"]);
    const output = String(frame.output ?? "").trim();
    if (!output) return next;
    const lastAssistant = [...next].reverse().find((item) => item.role === "assistant" && item.kind === "text");
    if (lastAssistant && lastAssistant.content.trim() === output) {
      return next;
    }
    if (lastAssistant && lastAssistant.id.startsWith("sub-ai-") && !lastAssistant.content.trim()) {
      const idx = next.indexOf(lastAssistant);
      next[idx] = { ...lastAssistant, content: output, streaming: false, ts };
      return next;
    }
    next.push({
      id: `sub-result-${ts}-${next.length}`,
      role: "assistant",
      kind: "text",
      content: output,
      streaming: false,
      ts,
    });
    return next;
  }

  if (type === "error") {
    sealStreamingItems(next, ["thought", "text"]);
    const message = String(frame.message ?? frame.error ?? "").trim();
    if (!message) return next;
    next.push({
      id: `sub-error-${ts}-${next.length}`,
      role: "system",
      kind: "error",
      content: message,
      ts,
    });
    return next;
  }

  return next;
}

export function hydrateSubagentMessages(
  detail: SubagentDetailResponse,
  cursor?: SubagentStreamCursor,
): ChatItem[] {
  let messages: ChatItem[] = [];

  if (detail.history.length > 0) {
    messages = historyEntriesToSubagentMessages(detail.history);
    if (detail.inFlight && detail.events.length > 0) {
      const knownCommandIds = new Set(
        messages
          .filter((item) => item.kind === "command" && item.commandMeta?.id)
          .map((item) => item.commandMeta!.id!),
      );
      let pendingThoughts: Record<string, unknown>[] = [];
      for (const event of detail.events) {
        const type = String(event.type ?? "").trim();
        if (type === "command") {
          pendingThoughts = [];
          const cmd = (event.command ?? event) as Record<string, unknown>;
          const cmdId = String(cmd.id ?? cmd.identity ?? "").trim();
          const cmdStatus = normalizeCommandStatus(cmd.status);
          if (cmdId && !knownCommandIds.has(cmdId) && cmdStatus === "running") {
            messages = applySubagentChildFrame(messages, event, cursor);
          }
        } else if (type === "thought") {
          if (event.done) {
            pendingThoughts = [];
          } else {
            pendingThoughts.push(event);
          }
        } else if (
          type === "assistant_item" ||
          type === "phase_complete" ||
          type === "result" ||
          type === "error"
        ) {
          pendingThoughts = [];
        }
      }
      if (pendingThoughts.length > 0) {
        let preview = applySubagentChildFrame([], pendingThoughts[0]!, cursor);
        for (let idx = 1; idx < pendingThoughts.length; idx += 1) {
          preview = applySubagentChildFrame(preview, pendingThoughts[idx]!, cursor);
        }
        const pendingText = preview[0]?.content.trim() ?? "";
        const lastPersistedThought = [...messages].reverse().find((item) => item.kind === "thought");
        if (pendingText && lastPersistedThought?.content.trim() !== pendingText) {
          for (const thoughtEvent of pendingThoughts) {
            messages = applySubagentChildFrame(messages, thoughtEvent, cursor);
          }
        }
      }
    }
  } else if (detail.events.length > 0) {
    for (const event of detail.events) {
      messages = applySubagentChildFrame(messages, event, cursor);
    }
  }

  if (detail.inFlight && detail.deltaSnapshot) {
    messages = applySubagentChildFrame(
      messages,
      {
        ...detail.deltaSnapshot,
        type: "delta_snapshot",
      },
      cursor,
    );
  }

  if (messages.length === 0) {
    const prompt = String(detail.session.prompt ?? "").trim();
    if (prompt) {
      messages.push({
        id: "sub-fallback-prompt",
        role: "user",
        kind: "text",
        content: prompt,
        ts: detail.session.startedAt,
      });
    }
    const output = String(detail.session.output ?? detail.session.summary ?? "").trim();
    if (output && normalizeStatus(detail.session.status) !== "running") {
      messages.push({
        id: "sub-fallback-output",
        role: "assistant",
        kind: "text",
        content: output,
        ts: detail.session.completedAt ?? detail.session.updatedAt,
      });
    }
  }

  return messages;
}

function mergeSessionIntoCard(
  current: SubagentCardData,
  record: SubagentSessionRecord,
): SubagentCardData {
  return {
    ...current,
    id: record.subagentId || current.id,
    childSessionId: record.childSessionId || current.childSessionId,
    role: record.role || current.role,
    title: record.title || current.title,
    prompt: record.prompt || current.prompt,
    status: normalizeStatus(record.status),
    runtimeId: record.runtimeId ?? current.runtimeId,
    modelId: record.modelId ?? current.modelId,
    reasoningEffort: record.reasoningEffort ?? current.reasoningEffort,
    readOnly: record.readOnly,
    transcriptMode: normalizeTranscriptMode(record.transcriptMode) ?? current.transcriptMode,
    summary: record.summary ?? current.summary,
    output: record.output ?? current.output,
    startedAt: record.startedAt || current.startedAt,
    completedAt: record.completedAt ?? current.completedAt,
    elapsedMs: record.elapsedMs ?? current.elapsedMs,
    revision: Math.max(current.revision ?? 0, record.revision ?? 0),
  };
}

export interface SubagentThreadController {
  activeSubagent: Ref<SubagentCardData | null>;
  isOpen: ComputedRef<boolean>;
  messages: Ref<ChatItem[]>;
  loading: Ref<boolean>;
  loadError: Ref<string | null>;
  connected: Ref<boolean>;
  busy: Ref<boolean>;
  latestSeq: Ref<number>;
  serverClockOffsetMs: Ref<number>;
  openSubagent: (sessionId: string, card: SubagentCardData) => Promise<void>;
  reloadSubagent: () => Promise<void>;
  closeSubagent: () => void;
  syncFromParentMessages: (parentMessages: readonly ChatItem[]) => void;
}

export function mergeSubagentCardIntoParentMessages(
  parentMessages: readonly ChatItem[],
  updated: SubagentCardData,
): ChatItem[] | null {
  const childSessionId = String(updated.childSessionId ?? "").trim();
  if (!childSessionId) return null;
  const idx = parentMessages.findIndex(
    (item) => item.kind === "subagent" && item.subagent?.childSessionId === childSessionId,
  );
  if (idx < 0) return null;
  const existingItem = parentMessages[idx]!;
  const current = existingItem.subagent;
  if (!current) return null;

  const currentRevision = current.revision ?? 0;
  const hasUpdatedRevision =
    typeof updated.revision === "number" && Number.isFinite(updated.revision) && updated.revision > 0;
  const nextRevision = hasUpdatedRevision ? updated.revision! : 0;
  const currentTerminal = current.status !== "running";
  const updatedTerminal = updated.status !== "running";

  if (hasUpdatedRevision && currentRevision > 0 && nextRevision < currentRevision) return null;
  if (!hasUpdatedRevision && currentRevision > 0 && currentTerminal) return null;
  if (currentTerminal && !updatedTerminal && (!hasUpdatedRevision || nextRevision <= currentRevision)) {
    return null;
  }

  const reopenedToRunning = currentTerminal && !updatedTerminal;
  const mergedSteps = updated.steps.length > 0 ? updated.steps : current.steps;
  const hasExplicitStepCount =
    updated.stepCount !== undefined || current.stepCount !== undefined;
  const mergedStepCount = hasExplicitStepCount
    ? Math.max(updated.stepCount ?? 0, current.stepCount ?? 0, mergedSteps.length)
    : undefined;
  const mergedSub: SubagentCardData = {
    ...current,
    ...updated,
    prompt: updated.prompt ?? current.prompt,
    runtimeId: updated.runtimeId ?? current.runtimeId,
    modelId: updated.modelId ?? current.modelId,
    reasoningEffort: updated.reasoningEffort ?? current.reasoningEffort,
    transcriptMode: updated.transcriptMode ?? current.transcriptMode,
    readOnly: updated.readOnly ?? current.readOnly,
    startedAt: updated.startedAt ?? current.startedAt,
    completedAt: reopenedToRunning ? undefined : (updated.completedAt ?? current.completedAt),
    elapsedMs: reopenedToRunning ? undefined : (updated.elapsedMs ?? current.elapsedMs),
    summary: reopenedToRunning ? updated.summary : (updated.summary ?? current.summary),
    output: reopenedToRunning ? updated.output : (updated.output ?? current.output),
    steps: mergedSteps,
    ...(mergedStepCount !== undefined ? { stepCount: mergedStepCount } : {}),
    revision: Math.max(currentRevision, nextRevision) || undefined,
  };

  const nextStreaming = mergedSub.status === "running";
  const changed =
    Boolean(existingItem.streaming) !== nextStreaming ||
    mergedSub.status !== current.status ||
    mergedSub.title !== current.title ||
    mergedSub.role !== current.role ||
    mergedSub.runtimeId !== current.runtimeId ||
    mergedSub.modelId !== current.modelId ||
    mergedSub.reasoningEffort !== current.reasoningEffort ||
    mergedSub.summary !== current.summary ||
    mergedSub.output !== current.output ||
    mergedSub.transcriptMode !== current.transcriptMode ||
    mergedSub.readOnly !== current.readOnly ||
    mergedSub.completedAt !== current.completedAt ||
    mergedSub.elapsedMs !== current.elapsedMs ||
    mergedSub.revision !== current.revision ||
    mergedSub.stepCount !== current.stepCount ||
    (mergedSub.steps?.length ?? 0) !== (current.steps?.length ?? 0);
  if (!changed) return null;

  const next = parentMessages.slice();
  next[idx] = {
    ...existingItem,
    content: mergedSub.summary ?? mergedSub.title,
    streaming: nextStreaming,
    subagent: mergedSub,
  };
  return next;
}

export function useSubagentThread(options?: {
  createSocket?: SubagentSocketFactory;
  fetchDetail?: typeof fetchSubagentDetail;
  onSubagentSync?: (card: SubagentCardData, sessionId: string) => void;
}): SubagentThreadController {
  const createSocket: SubagentSocketFactory = options?.createSocket
    ?? ((wsOptions) => new AdsWebSocket(wsOptions));
  const loadDetail = options?.fetchDetail ?? fetchSubagentDetail;
  const onSubagentSync = options?.onSubagentSync;

  function emitParentSync(card: SubagentCardData | null, sessionId: string): void {
    if (!card || !sessionId || !onSubagentSync) return;
    onSubagentSync(card, sessionId);
  }

  const activeSubagent = ref<SubagentCardData | null>(null);
  const activeSessionId = ref<string>("");
  const messages = shallowRef<ChatItem[]>([]);
  const loading = ref(false);
  const loadError = ref<string | null>(null);
  const connected = ref(false);
  const busy = ref(false);
  const latestSeq = ref(0);
  const serverClockOffsetMs = ref(0);

  let activeSocket: SubagentSocketLike | null = null;
  let fetchAbort: AbortController | null = null;
  let openGeneration = 0;
  let streamCursor = createSubagentStreamCursor();
  let reconcileTimer: ReturnType<typeof setTimeout> | null = null;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let reconnectAttempts = 0;
  let sawTerminalChildFrame = false;

  function clearTimers(): void {
    if (reconcileTimer !== null) {
      clearTimeout(reconcileTimer);
      reconcileTimer = null;
    }
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
  }

  function teardownSocket(): void {
    clearTimers();
    if (activeSocket) {
      try {
        activeSocket.onOpen = undefined;
        activeSocket.onClose = undefined;
        activeSocket.onError = undefined;
        activeSocket.onMessage = undefined;
        activeSocket.close();
      } catch {
        // ignore close errors
      }
      activeSocket = null;
    }
    connected.value = false;
  }

  function closeSubagent(): void {
    openGeneration += 1;
    if (fetchAbort) {
      fetchAbort.abort();
      fetchAbort = null;
    }
    teardownSocket();
    streamCursor = createSubagentStreamCursor();
    reconnectAttempts = 0;
    activeSubagent.value = null;
    activeSessionId.value = "";
    messages.value = [];
    loading.value = false;
    loadError.value = null;
    busy.value = false;
    latestSeq.value = 0;
  }

  function scheduleIdleReconciliation(sessionId: string, childSessionId: string, generation: number): void {
    if (reconcileTimer !== null) {
      clearTimeout(reconcileTimer);
    }
    reconcileTimer = setTimeout(() => {
      reconcileTimer = null;
      if (generation !== openGeneration) return;
      const current = activeSubagent.value;
      if (!current || current.status !== "running") return;
      const controller = new AbortController();
      fetchAbort = controller;
      void loadDetail(sessionId, childSessionId, { signal: controller.signal })
        .then((detail) => {
          if (generation !== openGeneration) return;
          const nextCard = mergeSessionIntoCard(activeSubagent.value ?? current, detail.session);
          latestSeq.value = Math.max(latestSeq.value, detail.latestSeq);
          const serverRunning = detail.inFlight || normalizeStatus(detail.session.status) === "running";
          if (!detail.inFlight && normalizeStatus(detail.session.status) === "running") {
            // Stale running row with no live backend worker: settle cleanly, sync back to
            // the parent card so outside/inside never diverge, and avoid fabricating a short
            // spawn-ack duration from `updatedAt - startedAt`.
            const completedAt =
              typeof detail.session.completedAt === "number" && detail.session.completedAt > 0
                ? detail.session.completedAt
                : undefined;
            const elapsedMs =
              typeof detail.session.elapsedMs === "number" && detail.session.elapsedMs >= 0
                ? detail.session.elapsedMs
                : undefined;
            const settled: SubagentCardData = {
              ...nextCard,
              status: "failed",
              completedAt,
              elapsedMs,
            };
            activeSubagent.value = settled;
            emitParentSync(settled, sessionId);
            busy.value = false;
            teardownSocket();
            return;
          }
          activeSubagent.value = nextCard;
          emitParentSync(nextCard, sessionId);
          if (!serverRunning) {
            streamCursor = createSubagentStreamCursor();
            messages.value = hydrateSubagentMessages(detail, streamCursor);
            busy.value = false;
            teardownSocket();
          }
        })
        .catch(() => {
          // Keep current state if reconciliation fetch is aborted or fails transiently.
        });
    }, 50);
  }

  function connectChildSocket(sessionId: string, childSessionId: string, resumeAfterSeq: number, generation: number): void {
    teardownSocket();
    const socket = createSocket({
      sessionId,
      chatSessionId: childSessionId,
      ...(resumeAfterSeq > 0 ? { resume: { afterSeq: resumeAfterSeq, laneGeneration: 1 } } : {}),
    });
    activeSocket = socket;

    socket.onOpen = () => {
      if (generation !== openGeneration) return;
      reconnectAttempts = 0;
      connected.value = true;
    };
    socket.onClose = (ev?: CloseEvent) => {
      if (generation !== openGeneration) return;
      connected.value = false;
      activeSocket = null;
      const code = Number(ev?.code ?? 0);
      if (code === 4404 || code === 4410) {
        busy.value = false;
        clearTimers();
        return;
      }
      const stillRunning = busy.value || activeSubagent.value?.status === "running";
      if (stillRunning && reconnectAttempts < 5) {
        const delayMs = Math.min(8000, 1000 * 2 ** reconnectAttempts);
        reconnectAttempts += 1;
        reconnectTimer = setTimeout(() => {
          reconnectTimer = null;
          if (generation !== openGeneration) return;
          if (!(busy.value || activeSubagent.value?.status === "running")) return;
          connectChildSocket(sessionId, childSessionId, latestSeq.value, generation);
        }, delayMs);
      }
    };
    socket.onError = () => {
      if (generation !== openGeneration) return;
      connected.value = false;
    };
    socket.onMessage = (rawMsg: WsMessage) => {
      if (generation !== openGeneration) return;
      const msg = rawMsg as Record<string, unknown>;
      const type = String(msg.type ?? "").trim();
      const seqRaw = Number(msg.seq);
      if (Number.isSafeInteger(seqRaw) && seqRaw > latestSeq.value) {
        latestSeq.value = seqRaw;
      }

      if (type === "welcome") {
        const serverNowMs = finiteTs(msg.serverNowMs);
        if (serverNowMs !== undefined) {
          serverClockOffsetMs.value = serverNowMs - Date.now();
        }
        const welcomeSeq = Number(msg.latestSeq);
        if (Number.isSafeInteger(welcomeSeq) && welcomeSeq > latestSeq.value) {
          latestSeq.value = welcomeSeq;
        }
        const welcomeInFlight = Boolean(msg.inFlight);
        busy.value = welcomeInFlight;
        if (!welcomeInFlight && activeSubagent.value?.status === "running") {
          scheduleIdleReconciliation(sessionId, childSessionId, generation);
        }
        return;
      }

      if (type === "in_flight") {
        busy.value = Boolean(msg.inFlight);
        if (busy.value && activeSubagent.value && activeSubagent.value.status !== "running") {
          activeSubagent.value = { ...activeSubagent.value, status: "running" };
        }
        return;
      }

      messages.value = applySubagentChildFrame(messages.value, msg, streamCursor);

      if (type === "result") {
        sawTerminalChildFrame = true;
        busy.value = false;
        if (activeSubagent.value && activeSubagent.value.status === "running") {
          const completedAt = finiteTs(msg.ts) ?? Date.now();
          const startedAt = activeSubagent.value.startedAt;
          const settled: SubagentCardData = {
            ...activeSubagent.value,
            status: "completed",
            completedAt,
            ...(startedAt && completedAt >= startedAt ? { elapsedMs: completedAt - startedAt } : {}),
          };
          activeSubagent.value = settled;
          emitParentSync(settled, sessionId);
        }
        teardownSocket();
        return;
      }

      if (type === "error") {
        const errorInfo = msg.errorInfo as Record<string, unknown> | undefined;
        const retryable = Boolean(errorInfo?.retryable);
        const aborted = Boolean(msg.aborted);
        const outcome = String(msg.outcome ?? "").trim().toLowerCase();
        const isTerminal = !retryable || aborted || outcome === "failed" || outcome === "stopped";
        if (isTerminal) {
          sawTerminalChildFrame = true;
          busy.value = false;
          if (activeSubagent.value && activeSubagent.value.status === "running") {
            const completedAt = finiteTs(msg.ts) ?? Date.now();
            const startedAt = activeSubagent.value.startedAt;
            const settled: SubagentCardData = {
              ...activeSubagent.value,
              status: aborted || outcome === "stopped" ? "cancelled" : "failed",
              completedAt,
              ...(startedAt && completedAt >= startedAt ? { elapsedMs: completedAt - startedAt } : {}),
            };
            activeSubagent.value = settled;
            emitParentSync(settled, sessionId);
          }
          teardownSocket();
        }
      }
    };

    socket.connect();
  }

  async function reconcileFinalDetail(sessionId: string, childSessionId: string, generation: number): Promise<void> {
    try {
      const detail = await loadDetail(sessionId, childSessionId);
      if (generation !== openGeneration) return;
      if (activeSubagent.value) {
        const merged = mergeSessionIntoCard(activeSubagent.value, detail.session);
        activeSubagent.value = merged;
        emitParentSync(merged, sessionId);
      }
      latestSeq.value = Math.max(latestSeq.value, detail.latestSeq);
      streamCursor = createSubagentStreamCursor();
      messages.value = hydrateSubagentMessages(detail, streamCursor);
      const stillRunning = detail.inFlight || normalizeStatus(detail.session.status) === "running";
      busy.value = stillRunning;
      if (stillRunning) {
        connectChildSocket(sessionId, childSessionId, detail.latestSeq, generation);
      }
    } catch {
      // Preserve already-rendered messages if background reconciliation fails transiently.
    }
  }

  async function openSubagent(sessionId: string, card: SubagentCardData): Promise<void> {
    const trimmedSessionId = String(sessionId ?? "").trim();
    const childSessionId = String(card.childSessionId ?? "").trim();
    if (!trimmedSessionId || !childSessionId) return;

    openGeneration += 1;
    const generation = openGeneration;
    if (fetchAbort) {
      fetchAbort.abort();
      fetchAbort = null;
    }
    teardownSocket();
    streamCursor = createSubagentStreamCursor();
    reconnectAttempts = 0;
    sawTerminalChildFrame = false;

    activeSessionId.value = trimmedSessionId;
    activeSubagent.value = { ...card };
    messages.value = [];
    loadError.value = null;
    loading.value = true;
    busy.value = card.status === "running";
    latestSeq.value = 0;

    const controller = new AbortController();
    fetchAbort = controller;

    try {
      const detail = await loadDetail(trimmedSessionId, childSessionId, {
        signal: controller.signal,
      });
      if (generation !== openGeneration) return;

      const merged = mergeSessionIntoCard(activeSubagent.value ?? card, detail.session);
      activeSubagent.value = merged;
      emitParentSync(merged, trimmedSessionId);
      latestSeq.value = detail.latestSeq;
      const isRunning = detail.inFlight || normalizeStatus(detail.session.status) === "running";
      busy.value = isRunning;
      messages.value = hydrateSubagentMessages(detail, streamCursor);
      loading.value = false;

      if (isRunning) {
        connectChildSocket(trimmedSessionId, childSessionId, detail.latestSeq, generation);
      }
    } catch (error) {
      if (generation !== openGeneration) return;
      if (error instanceof DOMException && error.name === "AbortError") return;
      loading.value = false;
      busy.value = false;
      loadError.value = error instanceof Error ? error.message : "无法加载子会话内容";
    }
  }

  async function reloadSubagent(): Promise<void> {
    if (!activeSubagent.value || !activeSessionId.value) return;
    await openSubagent(activeSessionId.value, activeSubagent.value);
  }

  function syncFromParentMessages(parentMessages: readonly ChatItem[]): void {
    const current = activeSubagent.value;
    const childSessionId = String(current?.childSessionId ?? "").trim();
    if (!current || !childSessionId) return;
    const match = parentMessages.find(
      (item) => item.kind === "subagent" && item.subagent?.childSessionId === childSessionId,
    )?.subagent;
    if (!match) return;

    const currentRevision = current.revision ?? 0;
    const hasMatchRevision = typeof match.revision === "number" && Number.isFinite(match.revision);
    const nextRevision = hasMatchRevision ? match.revision! : 0;
    const wasRunning = current.status === "running";
    const matchTerminal = match.status !== "running";

    // History-bootstrapped parent cards omit `revision`; allow terminal history cards to supersede
    // a running state, but ignore stale numbered revisions or terminal -> running regressions.
    if (hasMatchRevision && nextRevision < currentRevision) return;
    if (!hasMatchRevision && (!wasRunning || !matchTerminal)) return;
    if (!wasRunning && !matchTerminal && nextRevision <= currentRevision) return;

    const reopenedToRunning = !wasRunning && !matchTerminal;
    const mergedSteps = match.steps.length > 0 ? match.steps : current.steps;
    const hasExplicitStepCount =
      match.stepCount !== undefined || current.stepCount !== undefined;
    const mergedStepCount = hasExplicitStepCount
      ? Math.max(match.stepCount ?? 0, current.stepCount ?? 0, mergedSteps.length)
      : undefined;
    const merged: SubagentCardData = {
      ...current,
      ...match,
      prompt: match.prompt ?? current.prompt,
      runtimeId: match.runtimeId ?? current.runtimeId,
      modelId: match.modelId ?? current.modelId,
      reasoningEffort: match.reasoningEffort ?? current.reasoningEffort,
      transcriptMode: match.transcriptMode ?? current.transcriptMode,
      readOnly: match.readOnly ?? current.readOnly,
      startedAt: match.startedAt ?? current.startedAt,
      completedAt: reopenedToRunning ? undefined : (match.completedAt ?? current.completedAt),
      elapsedMs: reopenedToRunning ? undefined : (match.elapsedMs ?? current.elapsedMs),
      summary: reopenedToRunning ? match.summary : (match.summary ?? current.summary),
      output: reopenedToRunning ? match.output : (match.output ?? current.output),
      steps: mergedSteps,
      ...(mergedStepCount !== undefined ? { stepCount: mergedStepCount } : {}),
      revision: Math.max(currentRevision, nextRevision) || undefined,
    };

    const changed =
      merged.status !== current.status ||
      merged.title !== current.title ||
      merged.role !== current.role ||
      merged.runtimeId !== current.runtimeId ||
      merged.modelId !== current.modelId ||
      merged.reasoningEffort !== current.reasoningEffort ||
      merged.summary !== current.summary ||
      merged.output !== current.output ||
      merged.transcriptMode !== current.transcriptMode ||
      merged.readOnly !== current.readOnly ||
      merged.completedAt !== current.completedAt ||
      merged.elapsedMs !== current.elapsedMs ||
      merged.revision !== current.revision ||
      merged.stepCount !== current.stepCount ||
      (merged.steps?.length ?? 0) !== (current.steps?.length ?? 0);
    if (!changed) return;

    activeSubagent.value = merged;
    if (wasRunning && matchTerminal) {
      busy.value = false;
      // Seal any in-flight streaming bubbles immediately so spinners stop cleanly.
      if (messages.value.some((m) => m.streaming)) {
        const sealed = messages.value.slice();
        sealStreamingItems(sealed, ["text", "thought"]);
        messages.value = sealed;
      }
      teardownSocket();
      // If parent terminal beat the child WS `result`/`error` frame (or child WS wasn't
      // connected), silently reconcile final persisted history so the final reply is never lost.
      if (!sawTerminalChildFrame && activeSessionId.value) {
        void reconcileFinalDetail(activeSessionId.value, childSessionId, openGeneration);
      }
    } else if (reopenedToRunning && activeSessionId.value) {
      // Multi-turn follow-up reopened a previously completed child: reconnect live child WS.
      sawTerminalChildFrame = false;
      busy.value = true;
      if (!activeSocket) {
        connectChildSocket(activeSessionId.value, childSessionId, latestSeq.value, openGeneration);
      }
    }
  }

  if (getCurrentInstance()) {
    onBeforeUnmount(() => {
      closeSubagent();
    });
  }

  return {
    activeSubagent,
    isOpen: computed(() => activeSubagent.value !== null),
    messages,
    loading,
    loadError,
    connected,
    busy,
    latestSeq,
    serverClockOffsetMs,
    openSubagent,
    reloadSubagent,
    closeSubagent,
    syncFromParentMessages,
  };
}
