import { describe, expect, it, vi } from "vitest";

import { createAppContext, type AppContext } from "../app/controller";
import type { ChatItem } from "../app/controllerTypes";
import { createChatActions } from "../app/chat";
import { findFirstLiveIndex, findLastLiveIndex, LIVE_ACTIVITY_ID, LIVE_STEP_ID } from "../app/chatLive";
import { hasExecutionBlockAfter } from "../app/chatStreaming";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import * as chatSync from "../lib/chat_sync";

describe("client hot-path turn ordering and execute finalization (Issue #917)", () => {
  it("normalizes already-ordered histories in place without allocating a copy", () => {
    const ordered: ChatItem[] = [
      { id: "u-1", role: "user", kind: "text", content: "First" },
      { id: "a-1", role: "assistant", kind: "text", content: "Reply 1" },
      { id: "u-2", role: "user", kind: "text", content: "Second" },
      { id: "t-2", role: "assistant", kind: "thought", content: "Thinking" },
      { id: "e-2", role: "system", kind: "execute", content: "ok", command: "ls" },
      { id: "a-2", role: "assistant", kind: "text", content: "Reply 2" },
    ];
    expect(chatSync.normalizeTurnSemanticOrder(ordered)).toBe(ordered);

    const outOfOrder: ChatItem[] = [
      { id: "u-1", role: "user", kind: "text", content: "First" },
      { id: "a-1", role: "assistant", kind: "text", content: "Reply 1" },
      { id: "t-1", role: "assistant", kind: "thought", content: "Late thought" },
    ];
    const normalized = chatSync.normalizeTurnSemanticOrder(outOfOrder);
    expect(normalized).not.toBe(outOfOrder);
    expect(normalized.map((item) => item.id)).toEqual(["u-1", "t-1", "a-1"]);
  });

  it("finalizes command blocks in linear time without invoking Array.prototype.indexOf", () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx as AppContext);
    const rt = ctx.activeRuntime.value;

    const history: ChatItem[] = [];
    for (let i = 0; i < 40; i += 1) {
      history.push({ id: `u-${i}`, role: "user", kind: "text", content: `Prompt ${i}` });
      history.push({
        id: `exec:hist-${i}`,
        role: "system",
        kind: "execute",
        command: `echo ${i}`,
        content: `${i}`,
        streaming: i === 0,
      });
      history.push({ id: `a-${i}`, role: "assistant", kind: "text", content: `Answer ${i}` });
    }
    history.push({ id: "u-last", role: "user", kind: "text", content: "Active prompt" });
    history.push({
      id: "exec:active-1",
      role: "system",
      kind: "execute",
      command: "npm test",
      content: "running...",
      streaming: true,
    });
    history.push({
      id: "exec:post-user-untracked",
      role: "system",
      kind: "execute",
      command: "git status",
      content: "clean",
      streaming: true,
    });
    chat.setMessages(history, rt);
    rt.executeOrder = ["active-1"];

    const indexOfSpy = vi.spyOn(Array.prototype, "indexOf");
    let indexOfCalls = 0;
    try {
      chat.finalizeCommandBlock(rt, { removeActiveExecuteBlocks: true });
      indexOfCalls = indexOfSpy.mock.calls.length;
    } finally {
      indexOfSpy.mockRestore();
    }
    expect(indexOfCalls).toBe(0);

    const ids = rt.messages.value.map((m) => m.id);
    expect(ids).not.toContain("exec:active-1");
    expect(ids).not.toContain("exec:post-user-untracked");
    expect(ids).toContain("exec:hist-0");
    expect(rt.messages.value.find((m) => m.id === "exec:hist-0")?.streaming).toBe(false);
  });

  it("runs normalizeTurnSemanticOrder at most once per upsertExecuteBlock update", () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx as AppContext);
    const rt = ctx.activeRuntime.value;

    chat.pushMessageBeforeLive({ id: "u-1", role: "user", kind: "text", content: "Run tests" }, rt);
    chat.upsertExecuteBlock("cmd-1", "npm test", "line 1\n", rt, { ts: 1000 });

    const normalizeSpy = vi.spyOn(chatSync, "normalizeTurnSemanticOrder");
    try {
      chat.upsertExecuteBlock("cmd-1", "npm test", "line 2\n", rt, { ts: 1001 });
      expect(normalizeSpy).toHaveBeenCalledTimes(1);
    } finally {
      normalizeSpy.mockRestore();
    }
    expect(rt.messages.value.find((m) => m.id === "exec:cmd-1")?.content).toContain("line 2");
  });

  it("skips normalizeTurnSemanticOrder on non-mutating WS frames and text-only assistant deltas", () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx as AppContext);
    const rt = ctx.activeRuntime.value;

    const handler = createWsMessageHandler({
      projects: ctx.projects,
      pid: "default",
      rt,
      wsInstance: { sendPrompt: () => true } as any,
      randomId: (p: string) => `${p}-1`,
      maxTurnCommands: 5,
      updateProject: () => {},
      ...chat,
    });

    chat.pushMessageBeforeLive({ id: "turn-1", role: "user", kind: "text", content: "Explain" }, rt);
    handler({
      type: "delta",
      clientMessageId: "turn-1",
      assistantItemId: "item-1",
      delta: "Hello",
      ts: 1000,
    });

    const normalizeSpy = vi.spyOn(chatSync, "normalizeTurnSemanticOrder");
    try {
      handler({ type: "pong" });
      handler({ type: "plan", planId: "p-1", status: "in_progress", items: [] });
      handler({
        type: "delta",
        clientMessageId: "turn-1",
        assistantItemId: "item-1",
        delta: " world",
        ts: 1001,
      });
      expect(normalizeSpy).not.toHaveBeenCalled();
    } finally {
      normalizeSpy.mockRestore();
    }

    const assistantMsg = rt.messages.value.find((m) => m.role === "assistant" && m.kind === "text");
    expect(assistantMsg?.content).toBe("Hello world");
  });

  it("preserves hasExecutionBlockAfter and live-index lookup semantics with reverse scans", () => {
    const items: ChatItem[] = [
      { id: "u-1", role: "user", kind: "text", content: "q1" },
      { id: "a-1", role: "assistant", kind: "text", content: "narration" },
      { id: LIVE_STEP_ID, role: "assistant", kind: "text", content: "step" },
      { id: "exec-1", role: "system", kind: "execute", content: "out", command: "ls" },
      { id: LIVE_ACTIVITY_ID, role: "assistant", kind: "text", content: "activity" },
      { id: "a-2", role: "assistant", kind: "text", content: "final" },
    ];

    expect(hasExecutionBlockAfter(items, "a-1")).toBe(true);
    expect(hasExecutionBlockAfter(items, "a-2")).toBe(false);
    expect(hasExecutionBlockAfter(items, "missing")).toBe(false);
    expect(findFirstLiveIndex(items)).toBe(2);
    expect(findLastLiveIndex(items)).toBe(4);
  });
});
