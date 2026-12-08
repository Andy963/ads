import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { nextTick } from "vue";

import { createProjectRuntime } from "../app/projectRuntime";
import { createTranscriptCache, readCachedTranscript, transcriptCacheKey, TRANSCRIPT_OWNER_KEY } from "../app/transcriptCache";
import { mergeHistoryFromServer } from "../lib/chat_sync";

const scope = { projectId: "p-1", sessionId: "s-1", chatSessionId: "main", workspace: "/tmp/project" };
const message = { id: "answer-1", role: "assistant" as const, kind: "text" as const, content: "Cached answer" };
const caches: ReturnType<typeof createTranscriptCache>[] = [];

function createCache(owner = "user-1") {
  const cache = createTranscriptCache();
  caches.push(cache);
  cache.setOwner(owner);
  return cache;
}

function seed() {
  const cache = createCache();
  const rt = createProjectRuntime({ maxLiveActivitySteps: 5 });
  cache.attach(rt, scope);
  rt.laneGeneration = 2;
  rt.transcriptCursor = 15;
  rt.transcriptReady = true;
  rt.messages.value = [message];
  return { cache, rt, key: transcriptCacheKey("user-1", scope) };
}

beforeEach(() => { vi.useFakeTimers(); localStorage.clear(); });
afterEach(() => {
  for (const cache of caches.splice(0)) cache.dispose();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  localStorage.clear();
});

describe("atomic transcript cache", () => {
  it("hydrates the transcript, cursor, generation and viewport synchronously", () => {
    const { cache, rt } = seed();
    rt.transcriptViewport.value = { following: false, firstLoadedId: message.id, anchorId: message.id, anchorOffset: -12, scrollTop: 200 };
    cache.flush();
    const restored = createProjectRuntime({ maxLiveActivitySteps: 5 });
    createCache().attach(restored, scope);
    expect(restored.messages.value).toEqual([message]);
    expect(restored.transcriptCursor).toBe(15);
    expect(restored.laneGeneration).toBe(2);
    expect(restored.transcriptReady).toBe(true);
    expect(restored.transcriptViewport.value).toEqual(rt.transcriptViewport.value);
  });

  it("round-trips persisted subagent cards with childSessionId and rejects corrupt subagent records", () => {
    const { cache, rt, key } = seed();
    const subagentMsg = {
      id: "subagent:subagent-0123456789abcdef0123",
      role: "system" as const,
      kind: "subagent" as const,
      content: "Review complete",
      subagent: {
        id: "sub-1",
        childSessionId: "subagent-0123456789abcdef0123",
        role: "reviewer",
        title: "Audit diff",
        status: "completed" as const,
        readOnly: true,
        transcriptMode: "full_stream" as const,
        steps: [],
      },
    };
    rt.messages.value = [message, subagentMsg];
    cache.flush();
    expect(readCachedTranscript(key)?.messages).toEqual([message, subagentMsg]);

    const stored = JSON.parse(localStorage.getItem(key)!);
    stored.messages[1].subagent.transcriptMode = "bogus_mode";
    localStorage.setItem(key, JSON.stringify(stored));
    expect(readCachedTranscript(key)).toBeNull();
  });

  it("deduplicates a cached running subagent card when non-authoritative server history returns the completed card", () => {
    const { cache, rt, key } = seed();
    const childSessionId = "subagent-0123456789abcdef0123456789abcdef";
    const cardId = `subagent:${childSessionId}`;
    const runningCard = {
      id: cardId,
      role: "system" as const,
      kind: "subagent" as const,
      content: "Running subagent task...",
      subagent: {
        id: "sub-1",
        childSessionId,
        role: "reviewer",
        title: "Audit diff",
        status: "running" as const,
        readOnly: true,
        transcriptMode: "full_stream" as const,
        revision: 1,
        steps: [],
      },
    };
    const completedCard = {
      id: cardId,
      role: "system" as const,
      kind: "subagent" as const,
      content: "Validated cookie auth flow.",
      subagent: {
        id: "sub-1",
        childSessionId,
        role: "reviewer",
        title: "Audit diff",
        status: "completed" as const,
        summary: "Validated cookie auth flow.",
        output: "Validated cookie auth flow.",
        readOnly: true,
        transcriptMode: "full_stream" as const,
        steps: [],
      },
    };

    const merged = mergeHistoryFromServer([message, runningCard], [message, completedCard], {
      liveStepId: "live-step",
    });
    expect(merged).toHaveLength(2);
    expect(merged[1]?.id).toBe(cardId);
    expect(merged[1]?.subagent?.status).toBe("completed");
    expect(merged[1]?.content).toBe("Validated cookie auth flow.");

    rt.messages.value = merged;
    cache.flush();
    expect(readCachedTranscript(key)?.messages).toHaveLength(2);
  });

  it.each([
    { streaming: "true" }, { transient: [] }, { ts: -1 }, { commandsTotal: "many" },
    { execution: [] }, { execution: { model: {} } }, { kind: "thought" },
    { patch: { files: [], diff: "", truncated: "yes" } },
  ])("rejects corrupt optional message fields %o", (fields) => {
    const { cache, key } = seed();
    cache.flush();
    const stored = JSON.parse(localStorage.getItem(key)!);
    Object.assign(stored.messages[0], fields);
    localStorage.setItem(key, JSON.stringify(stored));
    expect(readCachedTranscript(key)).toBeNull();
  });

  it("coalesces writes and saves the committed content and cursor in one record", async () => {
    const { rt, key } = seed();
    const write = vi.spyOn(Storage.prototype, "setItem");
    await nextTick();
    rt.messages.value = [message, { ...message, id: "answer-2", content: "New answer" }];
    rt.transcriptCursor = 17;
    rt.transcriptCache!.schedule();
    await nextTick();
    expect(localStorage.getItem(key)).toBeNull();
    await vi.advanceTimersByTimeAsync(250);
    expect(write.mock.calls.filter(([writtenKey]) => writtenKey === key)).toHaveLength(1);
    expect(readCachedTranscript(key)).toMatchObject({ cursor: 17, messages: rt.messages.value, complete: true });
  });

  it.each(["timer", "idle"])("suspends only the outgoing runtime and fences its pending %s write across a rebind", async (pending) => {
    const callbacks: IdleRequestCallback[] = [];
    const cancelIdle = vi.fn();
    if (pending === "idle") {
      vi.stubGlobal("requestIdleCallback", vi.fn((callback: IdleRequestCallback) => {
        callbacks.push(callback);
        return callbacks.length;
      }));
      vi.stubGlobal("cancelIdleCallback", cancelIdle);
    }
    const { cache, rt, key } = seed();
    const viewport = {
      following: false, firstLoadedId: message.id, anchorId: message.id,
      anchorOffset: -12, scrollTop: 240, scopeKey: rt.transcriptScopeKey.value,
    };
    rt.transcriptViewport.value = viewport;
    await nextTick();
    if (pending === "idle") await vi.advanceTimersByTimeAsync(250);
    const staleIdleCallback = callbacks[0];
    const oldBinding = rt.transcriptCache!;
    const writes = vi.spyOn(Storage.prototype, "setItem");
    const other = createProjectRuntime({ maxLiveActivitySteps: 5 });
    const otherScope = { ...scope, projectId: "unrelated" };
    cache.attach(other, otherScope);
    other.laneGeneration = 1;
    cache.suspendRuntime(rt);
    expect(readCachedTranscript(key)).toMatchObject({ messages: [message], cursor: 15, viewport });
    expect(readCachedTranscript(transcriptCacheKey("user-1", otherScope))).toBeNull();
    if (pending === "idle") expect(cancelIdle).toHaveBeenCalledExactlyOnceWith(1);

    const nextScope = { ...scope, chatSessionId: "next" };
    cache.attach(rt, nextScope);
    expect(rt.transcriptViewport.value).toBeNull();
    expect(rt.transcriptCursor).toBe(0);
    const savedOutgoing = localStorage.getItem(key);
    writes.mockClear();
    rt.messages.value = [{ ...message, id: "next-answer", content: "Next session answer" }];
    rt.transcriptCursor = 3;
    rt.transcriptReady = true;
    oldBinding.schedule();
    // Even an idle callback already dispatched before cancellation is fenced
    // by the disposed binding and cannot serialize the newly bound runtime.
    staleIdleCallback?.({ didTimeout: false, timeRemaining: () => 50 });
    await nextTick();
    await vi.advanceTimersByTimeAsync(250);
    for (const callback of callbacks.slice(1)) callback({ didTimeout: false, timeRemaining: () => 50 });
    expect(writes.mock.calls.filter(([writtenKey]) => writtenKey === key)).toEqual([]);
    expect(localStorage.getItem(key)).toBe(savedOutgoing);
    expect(readCachedTranscript(transcriptCacheKey("user-1", nextScope))).toMatchObject({
      messages: [{ content: "Next session answer" }], cursor: 3, viewport: null,
    });
  });

  it.each([
    { projectId: "p-2" }, { sessionId: "s-2" }, { chatSessionId: "advisor" }, { workspace: "/tmp/other" },
  ])("isolates cached data by %o", (changed) => {
    const { cache } = seed();
    cache.flush();
    const other = createProjectRuntime({ maxLiveActivitySteps: 5 });
    cache.attach(other, { ...scope, ...changed });
    expect(other.messages.value).toEqual([]);
    expect(other.transcriptReady).toBe(false);
  });

  it("keeps a suspended record intact until the same key is explicitly reattached", async () => {
    const { cache, rt, key } = seed();
    const viewport = {
      following: false, firstLoadedId: message.id, anchorId: message.id,
      anchorOffset: -12, scrollTop: 240, scopeKey: rt.transcriptScopeKey.value, userControlled: true,
    };
    rt.transcriptViewport.value = viewport;
    const oldBinding = rt.transcriptCache!;
    await nextTick();
    cache.suspendRuntime(rt);
    expect(rt.transcriptCache).toBeUndefined();
    const saved = localStorage.getItem(key);
    rt.messages.value = [];
    rt.transcriptCursor = 0;
    rt.transcriptViewport.value = null;
    oldBinding.schedule();
    oldBinding.invalidate();
    cache.suspendRuntime(rt);
    await nextTick();
    await vi.advanceTimersByTimeAsync(1000);
    cache.flush();
    expect(localStorage.getItem(key)).toBe(saved);

    cache.attach(rt, scope);
    expect(rt.transcriptCache).toBeDefined();
    expect(rt.transcriptCache).not.toBe(oldBinding);
    expect(rt.messages.value).toEqual([message]);
    expect(rt.transcriptCursor).toBe(15);
    expect(rt.transcriptViewport.value).toEqual(viewport);
    rt.transcriptCursor = 16;
    rt.transcriptCache!.schedule();
    await vi.advanceTimersByTimeAsync(250);
    expect(readCachedTranscript(key)).toMatchObject({ cursor: 16, viewport });
  });

  it("clears the previous owner's records and fences pending writes on account change", async () => {
    const { cache, rt, key } = seed();
    cache.flush();
    rt.messages.value = [{ ...message, content: "Pending write" }];
    await nextTick();
    cache.setOwner("user-2");
    await vi.runAllTimersAsync();
    expect(localStorage.getItem(key)).toBeNull();
    expect(localStorage.getItem(TRANSCRIPT_OWNER_KEY)).toBe("user-2");
    const other = createProjectRuntime({ maxLiveActivitySteps: 5 });
    cache.attach(other, scope);
    expect(other.messages.value).toEqual([]);
  });

  it("starts a new session with an empty transcript and keeps the old cache", () => {
    const { cache, rt, key } = seed();
    rt.transcriptViewport.value = { following: false, firstLoadedId: message.id, anchorId: message.id, anchorOffset: 0, scrollTop: 240 };
    cache.attach(rt, { ...scope, chatSessionId: "new-session" });
    expect(rt.messages.value).toEqual([]);
    expect(rt.transcriptViewport.value).toBeNull();
    expect(rt.transcriptCursor).toBe(0);
    expect(rt.transcriptReady).toBe(false);
    expect(readCachedTranscript(key)).toMatchObject({ messages: [message], cursor: 15 });
  });

  it("does not restore a viewport written by another lane with the same transcript key", () => {
    const cache = createCache();
    const actionsScope = { ...scope, lane: "actions" as const };
    const acopilotScope = { ...scope, lane: "acopilot" as const };
    const actions = createProjectRuntime({ maxLiveActivitySteps: 5 });
    cache.attach(actions, actionsScope);
    actions.laneGeneration = 2;
    actions.transcriptCursor = 15;
    actions.transcriptReady = true;
    actions.messages.value = [message];
    actions.transcriptViewport.value = {
      following: false,
      firstLoadedId: message.id,
      anchorId: message.id,
      anchorOffset: 0,
      scrollTop: 240,
      scopeKey: JSON.stringify(["user-1", "p-1", "s-1", "main", "/tmp/project", "actions"]),
    };
    cache.flush();

    const acopilot = createProjectRuntime({ maxLiveActivitySteps: 5 });
    cache.attach(acopilot, acopilotScope);
    expect(acopilot.messages.value).toEqual([]);
    expect(acopilot.transcriptViewport.value).toBeNull();

    const acopilotMessage = { ...message, id: "advisor-answer-1", content: "Cached advisor answer" };
    acopilot.laneGeneration = 3;
    acopilot.transcriptCursor = 21;
    acopilot.transcriptReady = true;
    acopilot.messages.value = [acopilotMessage];
    acopilot.transcriptViewport.value = {
      following: false,
      firstLoadedId: acopilotMessage.id,
      anchorId: acopilotMessage.id,
      anchorOffset: 0,
      scrollTop: 480,
      scopeKey: JSON.stringify(["user-1", "p-1", "s-1", "main", "/tmp/project", "acopilot"]),
    };
    cache.flush();

    const restoredActions = createProjectRuntime({ maxLiveActivitySteps: 5 });
    cache.attach(restoredActions, actionsScope);
    expect(restoredActions.messages.value).toEqual([message]);
    expect(restoredActions.transcriptViewport.value?.scrollTop).toBe(240);

    const restoredAcopilot = createProjectRuntime({ maxLiveActivitySteps: 5 });
    cache.attach(restoredAcopilot, acopilotScope);
    expect(restoredAcopilot.messages.value).toEqual([acopilotMessage]);
    expect(restoredAcopilot.transcriptViewport.value?.scrollTop).toBe(480);
  });

  it("detaches removed runtimes so later flushes cannot recreate their cache", async () => {
    const { cache, rt, key } = seed();
    cache.flush();
    cache.detach(rt);
    rt.messages.value = [{ ...message, content: "Late callback" }];
    await nextTick();
    cache.flush();
    await vi.runAllTimersAsync();
    expect(localStorage.getItem(key)).toBeNull();
  });

  it("retains committed sequence cursor when backgrounded mid-turn to attempt incremental resume", () => {
    const { cache, rt } = seed();
    rt.messages.value = [{ ...message, streaming: true }];
    rt.busy.value = true;
    cache.flush();
    const restored = createProjectRuntime({ maxLiveActivitySteps: 5 });
    createCache().attach(restored, scope);
    expect(restored.messages.value[0]?.content).toBe(message.content);
    expect(restored.messages.value[0]?.streaming).toBe(false);
    expect(restored.transcriptCursor).toBe(15);
    expect(restored.transcriptReady).toBe(true);
  });

  it("omits empty assistant placeholders on flush and strips leaked ones on restore", () => {
    const { cache, rt, key } = seed();
    const userPrompt = { id: "u-840", role: "user" as const, kind: "text" as const, content: "Merge to main", ts: 1_000 };
    const placeholder = { id: "m-placeholder", role: "assistant" as const, kind: "text" as const, content: "", streaming: true, ts: 1_001 };
    rt.messages.value = [message, userPrompt, placeholder];
    rt.busy.value = true;
    cache.flush();

    const written = readCachedTranscript(key);
    expect(written?.messages).toEqual([message, userPrompt]);
    expect(written?.complete).toBe(false);

    // Simulate an older persisted cache that already leaked a non-streaming empty bubble.
    const corrupted = JSON.parse(localStorage.getItem(key)!);
    corrupted.messages.push({ ...placeholder, streaming: false });
    corrupted.messages.push({ id: "a-840", role: "assistant", kind: "text", content: "Done", ts: 2_000 });
    localStorage.setItem(key, JSON.stringify(corrupted));

    const restored = createProjectRuntime({ maxLiveActivitySteps: 5 });
    createCache().attach(restored, scope);
    expect(restored.messages.value.map((m) => [m.id, m.content])).toEqual([
      ["answer-1", "Cached answer"],
      ["u-840", "Merge to main"],
      ["a-840", "Done"],
    ]);
  });

  it("never fast-resumes when cursor is 0 and complete is false", () => {
    const cache = createCache();
    const rt = createProjectRuntime({ maxLiveActivitySteps: 5 });
    cache.attach(rt, scope);
    rt.laneGeneration = 2;
    rt.transcriptCursor = 0;
    rt.transcriptReady = false;
    rt.messages.value = [{ ...message, streaming: true }];
    rt.busy.value = true;
    cache.flush();
    const restored = createProjectRuntime({ maxLiveActivitySteps: 5 });
    createCache().attach(restored, scope);
    expect(restored.transcriptCursor).toBe(0);
    expect(restored.transcriptReady).toBe(false);
  });

  it("invalidates a pending snapshot before resetting a lane", async () => {
    const { cache, rt, key } = seed();
    cache.flush();
    await nextTick();
    rt.transcriptCache!.invalidate();
    rt.messages.value = [];
    await nextTick();
    await vi.runAllTimersAsync();
    expect(readCachedTranscript(key)).toMatchObject({ cursor: 0, complete: false, messages: [] });
  });

  it.each(["{", "null", '{"version":99}', '{"version":1,"messages":[null]}'])("ignores corrupt or unsupported records: %s", (raw) => {
    const key = transcriptCacheKey("user-1", scope);
    localStorage.setItem(key, raw);
    const rt = createProjectRuntime({ maxLiveActivitySteps: 5 });
    createCache().attach(rt, scope);
    expect(rt.messages.value).toEqual([]);
    expect(rt.transcriptReady).toBe(false);
  });

  it("ignores malformed nested message data instead of crashing the renderer", () => {
    const { cache, key } = seed();
    cache.flush();
    const stored = JSON.parse(localStorage.getItem(key)!);
    stored.messages[0].patch = { files: [null], diff: "" };
    localStorage.setItem(key, JSON.stringify(stored));
    expect(readCachedTranscript(key)).toBeNull();
  });

  it("keeps the last valid record rather than persisting an oversized tail", () => {
    const { cache, rt, key } = seed();
    cache.flush();
    rt.messages.value = [{ ...message, content: "x".repeat(1_000_001) }];
    rt.transcriptCursor = 99;
    cache.flush();
    expect(readCachedTranscript(key)).toMatchObject({ cursor: 15, messages: [message] });
  });

  it("tolerates unavailable storage and quota errors without touching unrelated data", () => {
    const { cache, key } = seed();
    localStorage.setItem("ads.outbox.s-1.main", "keep");
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => { throw new DOMException("Quota", "QuotaExceededError"); });
    expect(() => cache.flush()).not.toThrow();
    expect(localStorage.getItem(key)).toBeNull();
    expect(localStorage.getItem("ads.outbox.s-1.main")).toBe("keep");
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => { throw new Error("Storage disabled"); });
    expect(() => createCache()).not.toThrow();
    expect(readCachedTranscript(key)).toBeNull();
  });
});
