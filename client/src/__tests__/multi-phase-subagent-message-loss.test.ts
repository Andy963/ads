import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { nextTick } from "vue";

import { applyAssistantItem, assistantMessageId, reconcileAssistantItems } from "../app/assistantItems";
import { findStreamingAnswerId, hasExecutionBlockAfter, createStreamingActions } from "../app/chatStreaming";
import { createChatActions } from "../app/chat";
import { createAppContext, type AppContext } from "../app/controller";
import type { ChatItem } from "../app/controllerTypes";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import { createWebSocketActions } from "../app/projectsWs/webSocketActions";
import type { AdsWebSocket } from "../api/ws";

const { mockSockets, MockSocket } = vi.hoisted(() => {
  const sockets: Array<{
    options: Record<string, unknown>;
    onOpen?: () => void;
    onClose?: (ev: CloseEvent) => void;
    onError?: () => void;
    onMessage?: (msg: Record<string, unknown>) => void;
    sent: Array<{ type: string; payload?: unknown; options?: unknown }>;
    closed: boolean;
    connect(): void;
    close(): void;
    send(type: string, payload?: unknown, options?: unknown): boolean;
    sendPrompt(payload: unknown, clientMessageId?: string): boolean;
    cancelPrompt(): boolean;
    interrupt(): boolean;
    switchChatSession(): boolean;
    clearHistory(): void;
  }> = [];

  class MockSocketImpl {
    onOpen?: () => void;
    onClose?: (ev: CloseEvent) => void;
    onError?: () => void;
    onMessage?: (msg: Record<string, unknown>) => void;
    sent: Array<{ type: string; payload?: unknown; options?: unknown }> = [];
    closed = false;

    constructor(public readonly options: Record<string, unknown>) {
      sockets.push(this);
    }

    connect(): void {}
    close(): void {
      this.closed = true;
    }
    send(type: string, payload?: unknown, options?: unknown): boolean {
      this.sent.push({ type, payload, options });
      return true;
    }
    sendPrompt(payload: unknown, clientMessageId?: string): boolean {
      this.sent.push({ type: "prompt", payload, options: { clientMessageId } });
      return true;
    }
    cancelPrompt(): boolean {
      return true;
    }
    interrupt(): boolean {
      return true;
    }
    switchChatSession(): boolean {
      return true;
    }
    clearHistory(): void {}
  }

  return { mockSockets: sockets, MockSocket: MockSocketImpl };
});

vi.mock("../api/ws", () => ({
  getProjectWebSocketLane: (args: Record<string, unknown>) => new MockSocket(args) as unknown as AdsWebSocket,
  createProjectLaneWebSocket: (args: Record<string, unknown>) => new MockSocket(args) as unknown as AdsWebSocket,
  AdsWebSocket: MockSocket,
}));

function makeSubagentItem(id: string, childSessionId: string, status: "running" | "completed" = "completed"): ChatItem {
  return {
    id: `subagent:${childSessionId}`,
    role: "system",
    kind: "subagent",
    content: `Subagent ${id}`,
    streaming: status === "running",
    subagent: {
      id,
      childSessionId,
      role: "reviewer",
      title: `Review ${id}`,
      status,
      readOnly: true,
      transcriptMode: "full_stream",
      steps: [],
    },
  };
}

describe("Issue #803: multi-phase assistant message preservation around subagents and reconnects", () => {
  beforeEach(() => {
    mockSockets.length = 0;
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("RC1: reconcileAssistantItems preserves multi-phase bubbles around subagent cards when result.output joins with \\n\\n", () => {
    const turnId = "cm-803-1";
    const p1Id = `${turnId}-assistant-1`;
    const p2Id = `${turnId}-assistant-2`;
    const messages: ChatItem[] = [
      { id: turnId, role: "user", kind: "text", content: "Run two reviews" },
      {
        id: assistantMessageId(turnId, p1Id),
        role: "assistant",
        kind: "text",
        content: "Starting two independent reviews.",
        streaming: false,
        assistantTurnId: turnId,
        assistantCompleted: true,
      },
      makeSubagentItem("sub-a", "subagent-aaaaaaaaaaaaaaaaaaaa"),
      makeSubagentItem("sub-b", "subagent-bbbbbbbbbbbbbbbbbbbb"),
      {
        id: assistantMessageId(turnId, p2Id),
        role: "assistant",
        kind: "text",
        content: "Both reviews passed with zero blockers.",
        streaming: true,
        assistantTurnId: turnId,
      },
    ];

    const reconciled = reconcileAssistantItems(
      messages,
      turnId,
      [
        { id: p1Id, text: "Starting two independent reviews." },
        { id: p2Id, text: "Both reviews passed with zero blockers." },
      ],
      "Starting two independent reviews.\n\nBoth reviews passed with zero blockers.",
      1_700_000_010_000,
    );

    expect(reconciled).not.toBeNull();
    expect(reconciled!.map((m) => [m.kind, m.content])).toEqual([
      ["text", "Run two reviews"],
      ["text", "Starting two independent reviews."],
      ["subagent", "Subagent sub-a"],
      ["subagent", "Subagent sub-b"],
      ["text", "Both reviews passed with zero blockers."],
    ]);
    expect(reconciled!.some((m) => m.assistantAggregate === true)).toBe(false);
    expect(reconciled![4]?.streaming).toBe(false);

    // Genuinely transformed output still collapses into an aggregate bubble.
    const transformed = reconcileAssistantItems(
      messages,
      turnId,
      [
        { id: p1Id, text: "Starting two independent reviews." },
        { id: p2Id, text: "Both reviews passed with zero blockers." },
      ],
      "Completely rewritten directive output",
      1_700_000_010_000,
    );
    expect(transformed!.filter((m) => m.role === "assistant" && m.kind === "text")).toHaveLength(1);
    expect(transformed!.find((m) => m.assistantAggregate === true)?.content).toBe(
      "Completely rewritten directive output",
    );
  });

  it("RC2 & RC5: hydrates chronological assistant_phase/assistant_item history and ignores metadataOnly subagent sealing", () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx as AppContext);
    const rt = ctx.getAcopilotRuntime("default");
    rt.projectSessionId = "default";
    rt.chatSessionId = "acopilot";

    const handler = createWsMessageHandler({
      projects: ctx.projects,
      pid: "default",
      rt,
      preferenceLane: "acopilot",
      wsInstance: { send: vi.fn() },
      maxTurnCommands: 64,
      randomId: ctx.randomId,
      updateProject: vi.fn(),
      applyResumeHistory: chat.applyResumeHistory,
      cancelPendingResume: chat.cancelPendingResume,
      clearPendingPrompt: chat.clearPendingPrompt,
      clearStepLive: chat.clearStepLive,
      sealActiveStreamingAssistant: chat.sealActiveStreamingAssistant,
      commandKeyForWsEvent: chat.commandKeyForWsEvent,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: chat.flushQueuedPrompts,
      enqueuePrompt: vi.fn(),
      ingestCommand: chat.ingestCommand,
      ingestCommandActivity: chat.ingestCommandActivity,
      ingestExploredActivity: chat.ingestExploredActivity,
      pushMessageBeforeLive: chat.pushMessageBeforeLive,
      setMessages: chat.setMessages,
      threadReset: chat.threadReset,
      upsertExecuteBlock: chat.upsertExecuteBlock,
      upsertLiveActivity: chat.upsertLiveActivity,
      upsertStreamingDelta: chat.upsertStreamingDelta,
      replaceStreamingText: chat.replaceStreamingText,
    });

    // 1. Hydrate mid-turn history containing intermediate assistant_phase BEFORE subagent card:
    // must NOT treat turn as terminal and must keep non-aggregate item identity.
    rt.busy.value = true;
    rt.turnInFlight = true;
    handler({
      type: "history",
      authoritative: true,
      items: [
        { role: "user", kind: "client_message_id:cm-803-2", text: "Audit code", ts: 1_000 },
        {
          role: "ai",
          kind: 'assistant_phase:["cm-803-2","cm-803-2-assistant-1"]',
          text: "Dispatching reviewer...",
          ts: 1_100,
        },
        {
          role: "status",
          kind: "subagent:subagent-11111111111111111111",
          text: JSON.stringify({
            id: "sub-1",
            childSessionId: "subagent-11111111111111111111",
            role: "reviewer",
            title: "Review diff",
            status: "running",
            transcriptMode: "upstream_snapshot",
            steps: [],
          }),
          ts: 1_200,
        },
      ],
    });
    expect(rt.busy.value).toBe(true);
    expect(rt.messages.value.map((m) => m.kind)).toEqual(["text", "text", "subagent"]);
    expect(rt.messages.value[1]?.id).toBe(assistantMessageId("cm-803-2", "cm-803-2-assistant-1"));
    expect(rt.messages.value[1]?.assistantAggregate).toBeUndefined();

    // 2. Phase 2 streams live; concurrent metadataOnly acp_bridged promotion must NOT seal Phase 2.
    handler({
      type: "delta",
      clientMessageId: "cm-803-2",
      assistantItemId: "cm-803-2-assistant-2",
      streamId: "stream-2",
      startOffset: 0,
      endOffset: 6,
      delta: "Hello ",
      ts: 1_300,
    });
    handler({
      type: "subagent",
      revision: 2,
      metadataOnly: true,
      ts: 1_350,
      subagent: {
        id: "sub-1",
        childSessionId: "subagent-11111111111111111111",
        role: "reviewer",
        title: "Review diff",
        status: "running",
        transcriptMode: "acp_bridged",
        steps: [],
      },
    });
    const phase2Mid = rt.messages.value.find(
      (m) => m.id === assistantMessageId("cm-803-2", "cm-803-2-assistant-2"),
    );
    expect(phase2Mid?.streaming).toBe(true);

    handler({
      type: "delta",
      clientMessageId: "cm-803-2",
      assistantItemId: "cm-803-2-assistant-2",
      streamId: "stream-2",
      startOffset: 6,
      endOffset: 12,
      delta: "world!",
      ts: 1_400,
    });
    expect(
      rt.messages.value.find((m) => m.id === assistantMessageId("cm-803-2", "cm-803-2-assistant-2"))?.content,
    ).toBe("Hello world!");

    // 3. Terminal result preserves both Phase 1 (above subagent) and Phase 2 (below subagent).
    handler({
      type: "result",
      ok: true,
      clientMessageId: "cm-803-2",
      output: "Dispatching reviewer...\n\nHello world!",
      assistantItems: [
        { id: "cm-803-2-assistant-1", text: "Dispatching reviewer..." },
        { id: "cm-803-2-assistant-2", text: "Hello world!" },
      ],
      ts: 1_500,
    });
    expect(rt.messages.value.map((m) => [m.kind, m.content])).toEqual([
      ["text", "Audit code"],
      ["text", "Dispatching reviewer..."],
      ["subagent", "Review diff"],
      ["text", "Hello world!"],
    ]);
  });

  it("RC3: disconnect clears stale streamEndOffsets and catch-up reconciles delta_snapshot(0..N) with buffered live delta(N..M) including overlaps", async () => {
    const ctx = createAppContext();
    ctx.loggedIn.value = true;
    ctx.projects.value = [
      {
        id: "default",
        name: "Default",
        path: "/tmp/default",
        sessionId: "default",
        chatSessionId: "acopilot",
        initialized: true,
        createdAt: 1,
        updatedAt: 1,
      },
    ];
    ctx.activeProjectId.value = "default";
    const chat = createChatActions(ctx as AppContext);
    const project = ctx.projects.value[0]!;
    const rt = ctx.getAcopilotRuntime(project.id);
    rt.projectSessionId = project.sessionId;
    rt.chatSessionId = "acopilot";

    const apiGet = vi.spyOn(ctx.api, "get").mockResolvedValue({
      latestSeq: 12,
      laneGeneration: 1,
      truncated: false,
      hasMore: false,
      events: [
        { seq: 11, type: "in_flight", payload: { type: "in_flight", inFlight: true, clientMessageId: "cm-803-3" }, ts: 1_150 },
        { seq: 12, type: "in_flight", payload: { type: "in_flight", inFlight: true, clientMessageId: "cm-803-3" }, ts: 1_160 },
      ],
    });

    const wsActions = createWebSocketActions(Object.assign(ctx, chat) as AppContext & typeof chat, {
      updateProject: vi.fn(),
      persistProjects: vi.fn(),
    });
    await wsActions.connectAcopilotWs(project.id);
    const sock1 = mockSockets[0]!;
    sock1.onOpen?.();
    sock1.onMessage?.({
      type: "welcome",
      sessionId: project.sessionId,
      chatSessionId: "acopilot",
      laneGeneration: 1,
      latestSeq: 10,
      historyMode: "snapshot",
      bootstrapHistory: true,
      inFlight: true,
    });
    sock1.onMessage?.({
      type: "history",
      laneGeneration: 1,
      items: [{ role: "user", kind: "client_message_id:cm-803-3", text: "Explain fix", ts: 1_000 }],
    });
    await nextTick();

    // Stream chars 0..10 before disconnect
    sock1.onMessage?.({
      type: "delta",
      clientMessageId: "cm-803-3",
      assistantItemId: "cm-803-3-assistant-1",
      streamId: "s-803",
      startOffset: 0,
      endOffset: 10,
      delta: "0123456789",
      ts: 1_100,
    });
    expect(rt.streamEndOffsets.get("s-803")).toBe(10);

    // Disconnect marks tail with disconnect notice and clears stale stream tracking
    sock1.onClose?.(new CloseEvent("close", { code: 1006 }));
    expect(rt.streamEndOffsets.size).toBe(0);
    expect(rt.streamSnapshotRevisions.size).toBe(0);
    expect(rt.streamLiveSuffixes?.size ?? 0).toBe(0);

    // Reconnect: welcome triggers HTTP catch-up (`syncChatEvents`); server emitted
    // chars 10..12 ("AB") while offline, so bootstrap delta_snapshot covers 0..12
    // ("0123456789AB") while a live buffered delta(12..16, "CDEF") arrives first
    // during HTTP catch-up! Exact live-suffix tracking must restore "0123456789ABCDEF"
    // WITHOUT duplicating pre-disconnect chars "0123456789".
    await wsActions.connectAcopilotWs(project.id);
    const sock2 = mockSockets[1]!;
    sock2.onOpen?.();
    sock2.onMessage?.({
      type: "welcome",
      sessionId: project.sessionId,
      chatSessionId: "acopilot",
      laneGeneration: 1,
      latestSeq: 12,
      bootstrapHistory: false,
      inFlight: true,
    });
    sock2.onMessage?.({
      type: "delta_snapshot",
      bootstrap: true,
      afterSeq: 12,
      clientMessageId: "cm-803-3",
      assistantItemId: "cm-803-3-assistant-1",
      streamId: "s-803",
      startOffset: 0,
      endOffset: 12,
      revision: 1,
      text: "0123456789AB",
      ts: 1_200,
    });
    // Live delta(12..16) with a 2-char gap after pre-disconnect 0..10 arrives while buffering
    sock2.onMessage?.({
      type: "delta",
      afterSeq: 12,
      clientMessageId: "cm-803-3",
      assistantItemId: "cm-803-3-assistant-1",
      streamId: "s-803",
      startOffset: 12,
      endOffset: 16,
      delta: "CDEF",
      ts: 1_300,
    });

    await vi.waitFor(() => {
      expect(apiGet).toHaveBeenCalled();
    });
    await nextTick();
    await Promise.resolve();
    await nextTick();

    const restored = rt.messages.value.find(
      (m) => m.id === assistantMessageId("cm-803-3", "cm-803-3-assistant-1"),
    );
    expect(restored?.content).toBe("0123456789ABCDEF");
    expect(rt.streamLiveSuffixes?.size ?? 0).toBe(0);

    // Also verify snapshot-mode reconnect where:
    // (a) alignAndBackfillHistory removes the disconnect-marked tail, buffered live
    //     delta(12..18, "CDEFGH") runs before deferred bootstrap delta_snapshot(0..16),
    //     reconciling overlap cleanly to "0123456789ABCDEFGH"; and
    // (b) a repeated prefix ("---" in delta_snapshot 0..3 + live delta 3..6 "---")
    //     is NOT falsely skipped by naive startsWith checks.
    sock2.onClose?.(new CloseEvent("close", { code: 1006 }));
    await wsActions.connectAcopilotWs(project.id);
    const sock3 = mockSockets[2]!;
    sock3.onOpen?.();
    sock3.onMessage?.({
      type: "welcome",
      sessionId: project.sessionId,
      chatSessionId: "acopilot",
      laneGeneration: 1,
      latestSeq: 15,
      historyMode: "snapshot",
      bootstrapHistory: true,
      inFlight: true,
    });
    sock3.onMessage?.({
      type: "history",
      laneGeneration: 1,
      items: [
        { role: "user", kind: "client_message_id:cm-803-3;prompt_meta:started_at=1000", text: "Explain fix", ts: 1_000 },
        { role: "ai", kind: "assistant_phase:[\"cm-803-3\",\"cm-803-3-assistant-0\"]", text: "Checking context...", ts: 1_050 },
      ],
    });
    sock3.onMessage?.({
      type: "delta_snapshot",
      bootstrap: true,
      afterSeq: 15,
      clientMessageId: "cm-803-3",
      assistantItemId: "cm-803-3-assistant-1",
      streamId: "s-803",
      startOffset: 0,
      endOffset: 16,
      revision: 2,
      text: "0123456789ABCDEF",
      ts: 1_400,
    });
    sock3.onMessage?.({
      type: "delta",
      afterSeq: 15,
      clientMessageId: "cm-803-3",
      assistantItemId: "cm-803-3-assistant-1",
      streamId: "s-803",
      startOffset: 12,
      endOffset: 18,
      delta: "CDEFGH",
      ts: 1_450,
    });
    sock3.onMessage?.({
      type: "delta_snapshot",
      bootstrap: true,
      afterSeq: 15,
      clientMessageId: "cm-803-3",
      assistantItemId: "cm-803-3-assistant-2",
      streamId: "s-803-rep",
      startOffset: 0,
      endOffset: 3,
      revision: 1,
      text: "---",
      ts: 1_460,
    });
    sock3.onMessage?.({
      type: "delta",
      afterSeq: 15,
      clientMessageId: "cm-803-3",
      assistantItemId: "cm-803-3-assistant-2",
      streamId: "s-803-rep",
      startOffset: 3,
      endOffset: 6,
      delta: "---",
      ts: 1_470,
    });
    await nextTick();
    await Promise.resolve();
    await nextTick();

    const afterSnapshotReconnect = rt.messages.value.find(
      (m) => m.id === assistantMessageId("cm-803-3", "cm-803-3-assistant-1"),
    );
    expect(afterSnapshotReconnect?.content).toBe("0123456789ABCDEFGH");

    const repeatedPrefixMsg = rt.messages.value.find(
      (m) => m.id === assistantMessageId("cm-803-3", "cm-803-3-assistant-2"),
    );
    expect(repeatedPrefixMsg?.content).toBe("------");

    // Intermediate assistant_phase row must NOT break activeTailUserIndex running timer hydration
    const userMsg = rt.messages.value.find((m) => m.role === "user" && m.id === "cm-803-3");
    expect(userMsg?.turnTiming?.status).toBe("running");
  });

  it("RC6: chatStreaming treats subagent cards as phase boundaries for reading lock and fallback streaming", () => {
    const messages: ChatItem[] = [
      { id: "u-1", role: "user", kind: "text", content: "Review PR" },
      { id: "a-1", role: "assistant", kind: "text", content: "Launching subagent...", streaming: true },
      makeSubagentItem("sub-1", "subagent-cccccccccccccccccccc", "running"),
    ];

    expect(hasExecutionBlockAfter(messages, "a-1")).toBe(true);
    expect(findStreamingAnswerId(messages, () => false, { userId: "u-1" })).toBe("");

    // Streaming delta without assistantItemId after a subagent card creates a new bubble below the card
    const ctx = createAppContext();
    const rt = ctx.getAcopilotRuntime("default");
    rt.messages.value = messages;
    const streaming = createStreamingActions({
      liveActivityId: "live-activity",
      runtimeOrActive: () => rt,
      setMessages: (items, state) => {
        (state ?? rt).messages.value = items;
      },
      dropEmptyAssistantPlaceholder: () => {},
      isLiveMessageId: (id) => id.startsWith("live-"),
      randomId: (prefix) => `${prefix}-new`,
    });
    streaming.upsertStreamingDelta("Post-subagent answer", rt, 1_500);

    expect(rt.messages.value).toHaveLength(4);
    expect(rt.messages.value[1]?.content).toBe("Launching subagent...");
    expect(rt.messages.value[3]?.content).toBe("Post-subagent answer");
    expect(findStreamingAnswerId(rt.messages.value, () => false, { userId: "u-1" })).toBe(rt.messages.value[3]!.id);
  });

  it("Issue #840: drops empty assistant placeholders on phase sealing, item application, and reconciliation", () => {
    const turnId = "cm-840";
    const p1Id = `${turnId}-assistant-1`;
    const p2Id = `${turnId}-assistant-2`;

    // 1. sealActiveStreamingAssistant drops empty streaming placeholders instead of flipping streaming to false.
    const ctx = createAppContext();
    const rt = ctx.getAcopilotRuntime("default");
    rt.messages.value = [
      { id: turnId, role: "user", kind: "text", content: "Analyze perf", ts: 1_000 },
      { id: "m-empty-1", role: "assistant", kind: "text", content: "", streaming: true, ts: 1_001 },
    ];
    const streaming = createStreamingActions({
      liveActivityId: "live-activity",
      runtimeOrActive: () => rt,
      setMessages: (items, state) => {
        (state ?? rt).messages.value = items;
      },
      dropEmptyAssistantPlaceholder: () => {},
      isLiveMessageId: (id) => id.startsWith("live-"),
      randomId: (prefix) => `${prefix}-new`,
    });
    streaming.sealActiveStreamingAssistant(rt);
    expect(rt.messages.value).toHaveLength(1);
    expect(rt.messages.value[0]?.id).toBe(turnId);

    // 2. applyAssistantItem strips both stale non-streaming and streaming empty placeholders on insert and update.
    const withStaleEmpty: ChatItem[] = [
      { id: turnId, role: "user", kind: "text", content: "Analyze perf", ts: 1_000 },
      { id: "m-stale-empty", role: "assistant", kind: "text", content: "", streaming: false, ts: 1_001 },
      { id: "live-activity", role: "assistant", kind: "text", content: "Reading", streaming: true },
    ];
    const afterInsert = applyAssistantItem(
      withStaleEmpty,
      turnId,
      { id: p1Id, text: "Updated version." },
      false,
      2_000,
      true,
    );
    expect(afterInsert!.map((m) => [m.id, m.content])).toEqual([
      [turnId, "Analyze perf"],
      [assistantMessageId(turnId, p1Id), "Updated version."],
      ["live-activity", "Reading"],
    ]);

    // 3. reconcileAssistantItems drops empty placeholders even when all assistantItems already exist
    //    and preserves the following turn intact.
    const beforeReconcile: ChatItem[] = [
      { id: turnId, role: "user", kind: "text", content: "Analyze perf", ts: 1_000 },
      { id: "m-stale-empty", role: "assistant", kind: "text", content: "", streaming: false, ts: 1_001 },
      {
        id: assistantMessageId(turnId, p1Id),
        role: "assistant",
        kind: "text",
        content: "Updated version.",
        streaming: false,
        assistantTurnId: turnId,
        assistantCompleted: true,
        ts: 2_000,
      },
      {
        id: assistantMessageId(turnId, p2Id),
        role: "assistant",
        kind: "text",
        content: "Audit complete.",
        streaming: true,
        assistantTurnId: turnId,
        ts: 3_000,
      },
      { id: "cm-840-next", role: "user", kind: "text", content: "Next prompt", ts: 4_000 },
    ];
    const reconciled = reconcileAssistantItems(
      beforeReconcile,
      turnId,
      [
        { id: p1Id, text: "Updated version." },
        { id: p2Id, text: "Audit complete." },
      ],
      "Updated version.\n\nAudit complete.",
      3_000,
    );
    expect(reconciled!.map((m) => [m.id, m.content, Boolean(m.streaming)])).toEqual([
      [turnId, "Analyze perf", false],
      [assistantMessageId(turnId, p1Id), "Updated version.", false],
      [assistantMessageId(turnId, p2Id), "Audit complete.", false],
      ["cm-840-next", "Next prompt", false],
    ]);
  });
});
