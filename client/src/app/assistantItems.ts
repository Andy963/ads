import type { ChatItem } from "./controllerTypes";

type AssistantItem = { id: string; text: string; beforeCommandIds?: string[] };

function turnRange(messages: ChatItem[], turnId: string): [number, number] | null {
  let start = -1;
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    const message = messages[index]!;
    if (message.role === "user" && message.id === turnId) {
      start = index;
      break;
    }
  }
  if (start < 0) return null;
  let end = messages.length;
  for (let index = start + 1; index < messages.length; index += 1) {
    if (messages[index]!.role === "user") {
      end = index;
      break;
    }
  }
  return [start + 1, end];
}

export function assistantMessageId(turnId: string, itemId: string): string {
  return `assistant-item:${JSON.stringify([turnId, itemId])}`;
}

export function isEmptyAssistantTextPlaceholder(
  message: Pick<ChatItem, "id" | "role" | "kind" | "content" | "patch" | "assistantAggregate">,
): boolean {
  return (
    message.role === "assistant" &&
    message.kind === "text" &&
    !String(message.content ?? "").trim() &&
    !message.patch &&
    message.assistantAggregate !== true &&
    !String(message.id ?? "").startsWith("live-")
  );
}

function pruneTurnEmptyPlaceholdersInRange(messages: ChatItem[], start: number, end: number): ChatItem[] {
  let hasEmpty = false;
  for (let index = start; index < end; index += 1) {
    if (isEmptyAssistantTextPlaceholder(messages[index]!)) {
      hasEmpty = true;
      break;
    }
  }
  if (!hasEmpty) return messages;
  return messages.filter((message, index) =>
    !(index >= start && index < end && isEmptyAssistantTextPlaceholder(message)));
}

/** Apply absolute provider item snapshots; equal text never identifies a message. */
export function applyAssistantItem(
  messages: ChatItem[], turnId: string, item: AssistantItem, streaming: boolean, ts?: number, completed = false,
): ChatItem[] | null {
  const range = turnRange(messages, turnId);
  if (!range) return null;
  const [start, end] = range;
  // Restored history and terminal aggregates are authoritative, even when empty.
  // Replayed provider items must not overwrite them or resurrect stripped content.
  const id = assistantMessageId(turnId, item.id);
  let existing = -1;
  for (let index = start; index < end; index += 1) {
    const message = messages[index]!;
    if (message.role === "assistant" && message.kind === "text" && message.assistantAggregate === true) {
      return messages;
    }
    if (existing < 0 && message.id === id) {
      existing = index;
    }
  }
  if (existing >= 0) {
    // A replayed delta must not reopen an already completed item.
    if (streaming && messages[existing]!.assistantCompleted === true) return messages;
    if (!item.text.trim()) {
      const removed = messages.filter((_, index) => index !== existing);
      return pruneTurnEmptyPlaceholdersInRange(removed, start, end - 1);
    }
    const next = messages.slice();
    next[existing] = {
      ...next[existing]!,
      content: item.text,
      streaming,
      assistantCompleted: completed || next[existing]!.assistantCompleted,
    };
    return pruneTurnEmptyPlaceholdersInRange(next, start, end);
  }
  if (!item.text.trim()) return messages;
  const next = messages.slice();
  for (let index = start; index < end; index++) {
    const message = next[index]!;
    if (
      message.role === "assistant" &&
      message.kind === "text" &&
      message.streaming &&
      String(message.content ?? "").trim() &&
      !message.id.startsWith("live-")
    ) {
      next[index] = { ...message, streaming: false };
    }
  }
  let insertAt = end;
  while (insertAt > start && next[insertAt - 1]!.id.startsWith("live-")) insertAt--;
  next.splice(insertAt, 0, {
    id, role: "assistant", kind: "text", content: item.text, streaming, ts,
    assistantTurnId: turnId, assistantCompleted: completed,
  });
  return pruneTurnEmptyPlaceholdersInRange(next, start, end + 1);
}

/** Reconcile only the result's owning turn, including a restored aggregate. */
export function reconcileAssistantItems(
  messages: ChatItem[], turnId: string, value: unknown, output: string, ts?: number,
): ChatItem[] | null {
  const range = turnRange(messages, turnId);
  if (!range || !Array.isArray(value) || !value.length) return null;
  const items: AssistantItem[] = [];
  for (const entry of value) {
    if (!entry || typeof entry.id !== "string" || !entry.id || typeof entry.text !== "string") return null;
    if (entry.beforeCommandIds !== undefined
      && (!Array.isArray(entry.beforeCommandIds) || !entry.beforeCommandIds.every((id: unknown) => typeof id === "string"))) return null;
    items.push({ id: entry.id, text: entry.text, beforeCommandIds: entry.beforeCommandIds });
  }
  if (new Set(items.map(item => item.id)).size !== items.length) return null;
  let next = messages;
  for (let index = items.length - 1; index >= 0; index--) {
    const item = items[index]!;
    const id = assistantMessageId(turnId, item.id);
    const present = next.some(message => message.id === id);
    next = applyAssistantItem(next, turnId, item, false, ts, true) ?? next;
    if (!present) {
      const inserted = next.findIndex(message => message.id === id);
      const following = items[index + 1];
      const neighborId = following ? assistantMessageId(turnId, following.id) : "";
      if (inserted >= 0) {
        const [message] = next.splice(inserted, 1);
        const nextRange = turnRange(next, turnId)!;
        const neighbor = next.findIndex((message, messageIndex) =>
          messageIndex >= nextRange[0] && messageIndex < nextRange[1]
          && (message.id === neighborId || (message.providerCommandId && item.beforeCommandIds?.includes(message.providerCommandId))));
        next.splice(neighbor < 0 ? inserted : neighbor, 0, message!);
      }
    }
  }
  const [sealStart, sealEnd] = turnRange(next, turnId)!;
  next = next.flatMap((message, index) => {
    if (
      index < sealStart ||
      index >= sealEnd ||
      message.role !== "assistant" ||
      message.kind !== "text" ||
      message.id.startsWith("live-")
    ) {
      return [message];
    }
    if (isEmptyAssistantTextPlaceholder(message)) {
      return [];
    }
    return message.streaming ? [{ ...message, streaming: false }] : [message];
  });
  const [start, end] = turnRange(next, turnId)!;
  const owned = next.slice(start, end).filter(message => message.role === "assistant" && message.kind === "text");
  // Text equality selects the display shape, never the owning turn or item.
  // Multi-phase turns join non-empty phases with "\n\n" (or "\n" / "") to build
  // result.output; keep each phase bubble in its exact chronological position
  // around tool/subagent cards unless the output was genuinely transformed or
  // an aggregate bubble was already restored from legacy history.
  const trimmedOutput = output.trim();
  const joinedTight = items.map(item => item.text).join("").trim();
  const nonEmptyTexts = items.map(item => item.text.trim()).filter(Boolean);
  const joinedNewline = nonEmptyTexts.join("\n").trim();
  const joinedParagraphs = nonEmptyTexts.join("\n\n").trim();
  const matchesPhaseItems =
    trimmedOutput === joinedTight ||
    trimmedOutput === joinedNewline ||
    trimmedOutput === joinedParagraphs;
  if (!matchesPhaseItems || owned.some(message => message.assistantAggregate === true)) {
    const ids = new Set(owned.map(message => message.id));
    const first = next.findIndex((message, index) => index >= start && index < end && ids.has(message.id));
    next = next.filter((message, index) => !(index >= start && index < end && ids.has(message.id)));
    next.splice(first < 0 ? start : first, 0, {
      id: assistantMessageId(turnId, "aggregate"), role: "assistant", kind: "text",
      content: output, streaming: false, assistantAggregate: true,
      assistantTurnId: turnId, assistantCompleted: true, ts,
    });
  }
  return next;
}
