import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { mount } from "@vue/test-utils";
import { ref } from "vue";

import MainChatMessageList from "../components/MainChatMessageList.vue";
import { createChatActions } from "../app/chat";
import { createAppContext, type ProjectRuntime } from "../app/controller";
import { createOutboxStore, outboxStorageKey } from "../app/outbox";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import { createTranscriptCache, transcriptCacheKey } from "../app/transcriptCache";
import { mergeHistoryFromServer } from "../lib/chat_sync";

function makeRuntime(ctx: ReturnType<typeof createAppContext>): ProjectRuntime {
  const rt = ctx.getAcopilotRuntime("p-1");
  rt.projectSessionId = "sess-1";
  rt.chatSessionId = "acopilot";
  rt.workspacePath.value = "/home/andy/repos/study_copilot";
  rt.connected.value = true;
  rt.awaitingBootstrapHistory = false;
  rt.syncInProgress = false;
  rt.promptReconciliationPending = false;
  rt.laneGeneration = 35;
  return rt;
}

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 12; i += 1) {
    await Promise.resolve();
  }
}

describe("issue-911: image prompt outbox recovery and bubble delivery status", () => {
  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("persists uploaded attachment prompts to outbox without base64, omits redundant WS images, and clears sending state on ack", async () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    const probe = vi.fn();
    rt.ws = { sendPrompt, probe, send: vi.fn().mockReturnValue(true) } as never;

    const attachmentUrl = "/api/attachments/att-1/raw?workspace=%2Fhome%2Fandy%2Frepos%2Fstudy_copilot";
    const fetchMock = vi.fn()
      .mockResolvedValueOnce({ ok: true, blob: async () => new Blob(["png-bytes"], { type: "image/png" }) })
      .mockResolvedValueOnce({
        ok: true,
        text: async () => JSON.stringify({
          id: "att-1",
          url: attachmentUrl,
          sha256: "a".repeat(64),
          width: 100,
          height: 100,
          contentType: "image/png",
          sizeBytes: 9,
        }),
      });
    vi.stubGlobal("fetch", fetchMock);

    chat.enqueuePrompt(
      "Two serious issues",
      [{ name: "IMG_7437.png", mime: "image/png", data: "data:image/png;base64,cG5nLWJ5dGVz" }],
      rt,
    );
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const [sentPayload, clientMessageId] = sendPrompt.mock.calls[0] as [Record<string, unknown>, string];
    expect(sentPayload.text).toBe(`Two serious issues\n\n![attachment 1](${attachmentUrl}#w=100&h=100)`);
    expect(sentPayload.images).toBeUndefined();

    // Durable outbox must record sentAwaitingAck with attachment URL text and zero raw base64.
    const key = outboxStorageKey("sess-1", "acopilot");
    const rawStored = localStorage.getItem(key) ?? "";
    expect(rawStored).not.toContain("data:image/");
    const snapshot = createOutboxStore().read(key);
    expect(snapshot.sent).toHaveLength(1);
    expect(snapshot.sent[0]).toMatchObject({
      clientMessageId,
      text: `Two serious issues\n\n![attachment 1](${attachmentUrl}#w=100&h=100)`,
      sentAwaitingAck: true,
    });

    // Optimistic user bubble starts in "sending" state until server ACK arrives.
    const userBubble = rt.messages.value.find((m) => m.role === "user" && m.id === clientMessageId);
    expect(userBubble?.deliveryState).toBe("sending");

    const handler = createWsMessageHandler({
      projects: ref([]),
      pid: "p-1",
      rt,
      wsInstance: { send: vi.fn() },
      maxTurnCommands: 20,
      randomId: ctx.randomId,
      updateProject: vi.fn(),
      applyResumeHistory: chat.applyResumeHistory,
      cancelPendingResume: chat.cancelPendingResume,
      clearPendingPrompt: chat.clearPendingPrompt,
      clearPendingAckTimer: chat.clearPendingAckTimer,
      setUserMessageDeliveryState: chat.setUserMessageDeliveryState,
      markPromptConsumed: chat.markPromptConsumed,
      markPromptCancelled: chat.markPromptCancelled,
      markPromptRetired: chat.markPromptRetired,
      applyPromptReconciliation: chat.applyPromptReconciliation,
      dismissPromptByClientMessageId: chat.dismissPromptByClientMessageId,
      removeQueuedPrompt: chat.removeQueuedPrompt,
      clearStepLive: chat.clearStepLive,
      commandKeyForWsEvent: chat.commandKeyForWsEvent,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: chat.flushQueuedPrompts,
      enqueuePrompt: chat.enqueuePrompt,
      ingestCommand: chat.ingestCommand,
      ingestCommandActivity: chat.ingestCommandActivity,
      ingestExploredActivity: chat.ingestExploredActivity,
      pushMessageBeforeLive: chat.pushMessageBeforeLive,
      threadReset: chat.threadReset,
      upsertExecuteBlock: chat.upsertExecuteBlock,
      upsertLiveActivity: chat.upsertLiveActivity,
      upsertStreamingDelta: chat.upsertStreamingDelta,
      replaceStreamingText: chat.replaceStreamingText,
    });

    handler({ type: "ack", client_message_id: clientMessageId, queue_status: "running" });
    const ackedBubble = rt.messages.value.find((m) => m.role === "user" && m.id === clientMessageId);
    expect(ackedBubble?.deliveryState).toBeUndefined();
    expect(createOutboxStore().read(key).sent).toHaveLength(0);
  });

  it("marks dropped unacked attachment prompt unconfirmed on timeout and replays it via prompt_reconcile", async () => {
    vi.useFakeTimers();
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    const send = vi.fn().mockReturnValue(true);
    const probe = vi.fn();
    rt.ws = { sendPrompt, send, probe } as never;

    const attachmentUrl = "/api/attachments/att-2/raw?workspace=%2Fhome%2Fandy%2Frepos%2Fstudy_copilot";
    const fetchMock = vi.fn()
      .mockResolvedValueOnce({ ok: true, blob: async () => new Blob(["png-2"], { type: "image/png" }) })
      .mockResolvedValueOnce({
        ok: true,
        text: async () => JSON.stringify({
          id: "att-2",
          url: attachmentUrl,
          sha256: "b".repeat(64),
          width: 100,
          height: 100,
          contentType: "image/png",
          sizeBytes: 5,
        }),
      });
    vi.stubGlobal("fetch", fetchMock);

    chat.enqueuePrompt(
      "Dropped frame prompt",
      [{ name: "IMG_7441.png", mime: "image/png", data: "data:image/png;base64,cG5nLTI=" }],
      rt,
    );
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const clientMessageId = sendPrompt.mock.calls[0]![1] as string;

    // Simulate mobile half-open socket: sendPrompt returned true, no ACK arrives within 10s.
    await vi.advanceTimersByTimeAsync(10_000);

    const unconfirmedBubble = rt.messages.value.find((m) => m.role === "user" && m.id === clientMessageId);
    expect(unconfirmedBubble?.deliveryState).toBe("unconfirmed");
    expect(rt.busy.value).toBe(false);
    expect(rt.laneStatus.value?.kind).toBe("error");
    expect(probe).toHaveBeenCalledTimes(1);

    // Reconnect reconciles the persisted attachment prompt and replays it when server reports unknown.
    chat.reconcilePromptOutbox(rt, { send });
    expect(send).toHaveBeenCalledWith("prompt_reconcile", {
      clientMessageIds: [clientMessageId],
      cancelClientMessageIds: [],
    });

    chat.applyPromptReconciliation(rt, [{ clientMessageId, disposition: "unknown" }]);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(2);
    expect(fetchMock).toHaveBeenCalledTimes(2); // Must NOT re-upload images on replay.
    const [replayedPayload, replayedId] = sendPrompt.mock.calls[1] as [Record<string, unknown>, string];
    expect(replayedId).toBe(clientMessageId);
    expect(replayedPayload.text).toBe(`Dropped frame prompt\n\n![attachment 1](${attachmentUrl}#w=100&h=100)`);
    expect(replayedPayload.replay_incomplete).toBe(true);
    expect(replayedPayload.images).toBeUndefined();
    const replayingBubble = rt.messages.value.find((m) => m.role === "user" && m.id === clientMessageId);
    expect(replayingBubble?.deliveryState).toBe("sending");
  });

  it("surfaces failed image upload without persisting base64 or silently dropping the prompt", async () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    rt.ws = { sendPrompt } as never;

    const fetchMock = vi.fn()
      .mockResolvedValueOnce({ ok: true, blob: async () => new Blob(["png"], { type: "image/png" }) })
      .mockResolvedValueOnce({ ok: false, status: 500, text: async () => JSON.stringify({ error: "Disk full" }) });
    vi.stubGlobal("fetch", fetchMock);

    chat.enqueuePrompt(
      "Upload will fail",
      [{ name: "fail.png", mime: "image/png", data: "data:image/png;base64,cG5n" }],
      rt,
    );
    await flushMicrotasks();

    expect(sendPrompt).not.toHaveBeenCalled();
    expect(rt.messages.value.some((m) => m.role === "user")).toBe(false);
    expect(rt.queuedPrompts.value).toHaveLength(1);
    expect(rt.queuedPrompts.value[0]).toMatchObject({
      text: "Upload will fail",
      deliveryStatus: "failed",
    });
    expect(rt.queuedPrompts.value[0]?.queueError).toContain("Disk full");
    expect(rt.laneStatus.value).toMatchObject({ kind: "error" });

    // Base64 blob must never be written to localStorage.
    const key = outboxStorageKey("sess-1", "acopilot");
    const rawStored = localStorage.getItem(key) ?? "";
    expect(rawStored).not.toContain("data:image/");
  });

  it("downgrades stale sending state in transcriptCache, clears on server history merge, and renders badge + retry in MainChatMessageList", async () => {
    const cache = createTranscriptCache();
    cache.setOwner("user-1");
    const ctx = createAppContext();
    const rt = makeRuntime(ctx);
    const scope = {
      projectId: "p-1",
      sessionId: "sess-1",
      chatSessionId: "acopilot",
      workspace: "/home/andy/repos/study_copilot",
      lane: "acopilot" as const,
    };
    const key = transcriptCacheKey("user-1", scope);
    localStorage.setItem(key, JSON.stringify({
      version: 1,
      key,
      messages: [
        {
          id: "u-dropped",
          role: "user",
          kind: "text",
          content: "Unacked message",
          deliveryState: "sending",
          ts: 1_700_000_000_000,
        },
      ],
      cursor: 10,
      generation: 35,
      complete: true,
      viewport: null,
      savedAt: Date.now(),
    }));

    cache.attach(rt, scope);
    expect(rt.messages.value[0]?.deliveryState).toBe("unconfirmed");

    // Non-authoritative history merge clears deliveryState once server includes the turn.
    const mergedWithServer = mergeHistoryFromServer(
      rt.messages.value,
      [{ id: "u-dropped", role: "user", kind: "text", content: "Unacked message", ts: 1_700_000_000_000 }],
      "live-step",
    );
    expect(mergedWithServer[0]?.deliveryState).toBeUndefined();

    // Non-authoritative history merge without the turn keeps unconfirmed visible.
    const mergedWithoutServer = mergeHistoryFromServer(
      rt.messages.value,
      [{ id: "u-earlier", role: "user", kind: "text", content: "Earlier", ts: 1_699_999_999_000 }],
      "live-step",
    );
    const preserved = mergedWithoutServer.find((m) => m.id === "u-dropped");
    expect(preserved?.deliveryState).toBe("unconfirmed");

    // MainChatMessageList renders delivery badge + retry action and emits retryMessage.
    const wrapper = mount(MainChatMessageList, {
      global: { stubs: { MarkdownContent: true, ChatFilePreviewModal: true } },
      props: {
        messages: [
          {
            id: "u-sending",
            role: "user",
            kind: "text",
            content: "Sending now",
            deliveryState: "sending",
            ts: 1_700_000_000_000,
          },
          {
            id: "u-unconfirmed",
            role: "user",
            kind: "text",
            content: "Not delivered",
            deliveryState: "unconfirmed",
            ts: 1_700_000_001_000,
          },
          {
            id: "u-ok",
            role: "user",
            kind: "text",
            content: "Delivered",
            ts: 1_700_000_002_000,
          },
        ],
        copiedMessageId: null,
        formatMessageTs: () => "15:33",
        liveStepExpanded: false,
        liveStepHasOverflow: false,
        liveStepCanToggleExpanded: false,
        liveStepOutlineItems: [],
        liveStepOutlineHiddenCount: 0,
        liveStepCollapsedTrivialOutline: false,
      },
    });

    const sendingRow = wrapper.get('.msg[data-id="u-sending"]');
    expect(sendingRow.get('[data-testid="msg-delivery-status"]').text()).toBe("发送中…");
    expect(sendingRow.find('[data-testid="inline-turn-retry"]').exists()).toBe(false);

    const unconfirmedRow = wrapper.get('.msg[data-id="u-unconfirmed"]');
    expect(unconfirmedRow.get('[data-testid="msg-delivery-status"]').text()).toBe("未送达");
    await unconfirmedRow.get('[data-testid="inline-turn-retry"]').trigger("click");
    const emitted = wrapper.emitted("retryMessage");
    expect(emitted).toHaveLength(1);
    expect((emitted![0]![0] as { id: string }).id).toBe("u-unconfirmed");

    const deliveredRow = wrapper.get('.msg[data-id="u-ok"]');
    expect(deliveredRow.find('[data-testid="msg-delivery-status"]').exists()).toBe(false);
    expect(deliveredRow.find('[data-testid="inline-turn-retry"]').exists()).toBe(false);

    wrapper.unmount();
  });

  it("re-sends an unconfirmed user bubble via retryPrompt and clears status upon ack", async () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    rt.ws = { sendPrompt, send: vi.fn().mockReturnValue(true) } as never;

    const attachmentUrl = "/api/attachments/att-retry/raw?workspace=%2Fhome%2Fandy%2Frepos%2Fstudy_copilot";
    const unconfirmedBubble = {
      id: "cmid-unconfirmed-1",
      role: "user" as const,
      kind: "text" as const,
      content: `Need fix\n\n![attachment 1](${attachmentUrl})`,
      deliveryState: "unconfirmed" as const,
      ts: 1_700_000_005_000,
    };
    rt.messages.value = [unconfirmedBubble];

    chat.retryPrompt(unconfirmedBubble, rt);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const [payload, clientMessageId] = sendPrompt.mock.calls[0] as [Record<string, unknown>, string];
    expect(clientMessageId).toBe("cmid-unconfirmed-1");
    expect(payload.text).toBe(`Need fix\n\n![attachment 1](${attachmentUrl})`);
    expect(payload.replay_incomplete).toBe(true);
    expect(payload.retry_original).toBeUndefined();
    expect(rt.messages.value[0]?.deliveryState).toBe("sending");

    chat.setUserMessageDeliveryState(rt, "cmid-unconfirmed-1", undefined);
    expect(rt.messages.value[0]?.deliveryState).toBeUndefined();
  });

  it("preserves locally failed image-upload prompts across empty prompt_queue_snapshot broadcasts", async () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    rt.ws = { sendPrompt, send: vi.fn().mockReturnValue(true) } as never;

    const fetchMock = vi.fn()
      .mockResolvedValueOnce({ ok: true, blob: async () => new Blob(["png"], { type: "image/png" }) })
      .mockResolvedValueOnce({ ok: false, status: 500, text: async () => JSON.stringify({ error: "Disk full" }) })
      .mockResolvedValueOnce({ ok: true, blob: async () => new Blob(["png"], { type: "image/png" }) })
      .mockResolvedValueOnce({ ok: false, status: 503, text: async () => JSON.stringify({ error: "Still unavailable" }) });
    vi.stubGlobal("fetch", fetchMock);

    chat.enqueuePrompt(
      "Keep failed upload card",
      [{ name: "fail.png", mime: "image/png", data: "data:image/png;base64,cG5n" }],
      rt,
    );
    await flushMicrotasks();

    const handler = createWsMessageHandler({
      projects: ref([]),
      pid: "p-1",
      rt,
      wsInstance: { send: vi.fn() },
      maxTurnCommands: 20,
      randomId: ctx.randomId,
      updateProject: vi.fn(),
      applyResumeHistory: chat.applyResumeHistory,
      cancelPendingResume: chat.cancelPendingResume,
      clearPendingPrompt: chat.clearPendingPrompt,
      clearPendingAckTimer: chat.clearPendingAckTimer,
      setUserMessageDeliveryState: chat.setUserMessageDeliveryState,
      markPromptConsumed: chat.markPromptConsumed,
      markPromptCancelled: chat.markPromptCancelled,
      markPromptRetired: chat.markPromptRetired,
      applyPromptReconciliation: chat.applyPromptReconciliation,
      dismissPromptByClientMessageId: chat.dismissPromptByClientMessageId,
      removeQueuedPrompt: chat.removeQueuedPrompt,
      clearStepLive: chat.clearStepLive,
      commandKeyForWsEvent: chat.commandKeyForWsEvent,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: chat.flushQueuedPrompts,
      enqueuePrompt: chat.enqueuePrompt,
      ingestCommand: chat.ingestCommand,
      ingestCommandActivity: chat.ingestCommandActivity,
      ingestExploredActivity: chat.ingestExploredActivity,
      pushMessageBeforeLive: chat.pushMessageBeforeLive,
      threadReset: chat.threadReset,
      upsertExecuteBlock: chat.upsertExecuteBlock,
      upsertLiveActivity: chat.upsertLiveActivity,
      upsertStreamingDelta: chat.upsertStreamingDelta,
      replaceStreamingText: chat.replaceStreamingText,
    });

    handler({ type: "prompt_queue_snapshot", entries: [] });
    expect(rt.queuedPrompts.value).toHaveLength(1);
    expect(rt.queuedPrompts.value[0]).toMatchObject({
      text: "Keep failed upload card",
      deliveryStatus: "failed",
    });
    expect(rt.queuedPrompts.value[0]?.queueError).toContain("Disk full");

    // Retrying a failed local upload that fails again must also stay failed across snapshots.
    chat.retryQueuedPrompt(rt.queuedPrompts.value[0]!.id, rt);
    await flushMicrotasks();
    handler({ type: "prompt_queue_snapshot", entries: [] });
    expect(rt.queuedPrompts.value).toHaveLength(1);
    expect(rt.queuedPrompts.value[0]).toMatchObject({
      text: "Keep failed upload card",
      deliveryStatus: "failed",
    });
    expect(rt.queuedPrompts.value[0]?.queueError).toContain("Still unavailable");
  });

  it("transitions sending bubble to unconfirmed on pre-ACK server error without retry_original card, and clears deliveryState on terminal events", async () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    rt.ws = { sendPrompt, send: vi.fn().mockReturnValue(true) } as never;

    const handler = createWsMessageHandler({
      projects: ref([]),
      pid: "p-1",
      rt,
      wsInstance: { send: vi.fn() },
      maxTurnCommands: 20,
      randomId: ctx.randomId,
      updateProject: vi.fn(),
      applyResumeHistory: chat.applyResumeHistory,
      cancelPendingResume: chat.cancelPendingResume,
      clearPendingPrompt: chat.clearPendingPrompt,
      clearPendingAckTimer: chat.clearPendingAckTimer,
      setUserMessageDeliveryState: chat.setUserMessageDeliveryState,
      markPromptConsumed: chat.markPromptConsumed,
      markPromptCancelled: chat.markPromptCancelled,
      markPromptRetired: chat.markPromptRetired,
      applyPromptReconciliation: chat.applyPromptReconciliation,
      dismissPromptByClientMessageId: chat.dismissPromptByClientMessageId,
      removeQueuedPrompt: chat.removeQueuedPrompt,
      clearStepLive: chat.clearStepLive,
      commandKeyForWsEvent: chat.commandKeyForWsEvent,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: chat.flushQueuedPrompts,
      enqueuePrompt: chat.enqueuePrompt,
      ingestCommand: chat.ingestCommand,
      ingestCommandActivity: chat.ingestCommandActivity,
      ingestExploredActivity: chat.ingestExploredActivity,
      pushMessageBeforeLive: chat.pushMessageBeforeLive,
      threadReset: chat.threadReset,
      upsertExecuteBlock: chat.upsertExecuteBlock,
      upsertLiveActivity: chat.upsertLiveActivity,
      upsertStreamingDelta: chat.upsertStreamingDelta,
      replaceStreamingText: chat.replaceStreamingText,
    });

    chat.enqueuePrompt("Pre-ack rejected prompt", [], rt);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const clientMessageId = sendPrompt.mock.calls[0]![1] as string;
    expect(rt.messages.value.find((m) => m.id === clientMessageId)?.deliveryState).toBe("sending");

    // Pre-ACK rejection marks rejectedBeforeAck: true so the bubble becomes unconfirmed
    // without attaching a retry_original failure card.
    handler({
      type: "error",
      clientMessageId,
      rejectedBeforeAck: true,
      message: "Selected agent is currently unavailable",
    });

    const unconfirmed = rt.messages.value.find((m) => m.id === clientMessageId);
    expect(unconfirmed?.deliveryState).toBe("unconfirmed");
    expect(rt.messages.value.some((m) => m.id?.startsWith("turn-failure:"))).toBe(false);
    expect(rt.laneStatus.value).toMatchObject({ kind: "error" });

    // Inline retry on the unconfirmed bubble re-sends without retry_original.
    chat.retryPrompt(unconfirmed!, rt);
    await flushMicrotasks();
    expect(sendPrompt).toHaveBeenCalledTimes(2);
    const [retryPayload, retryId] = sendPrompt.mock.calls[1] as [Record<string, unknown>, string];
    expect(retryId).toBe(clientMessageId);
    expect(retryPayload.retry_original).toBeUndefined();
    expect(rt.messages.value.find((m) => m.id === clientMessageId)?.deliveryState).toBe("sending");

    // Non-pre-ACK error clears sending state and attaches turn failure card (even without explicit clientMessageId).
    handler({ type: "error", message: "Upstream model failed" });
    expect(rt.messages.value.find((m) => m.id === clientMessageId)?.deliveryState).toBeUndefined();
    expect(rt.messages.value.some((m) => m.id === `turn-failure:${clientMessageId}`)).toBe(true);

    // prompt_queue_cancelled and result must also clear sending state.
    rt.messages.value = [
      { id: "cmid-cancel", role: "user", kind: "text", content: "Cancel me", deliveryState: "sending", ts: 1 },
      { id: "cmid-result", role: "user", kind: "text", content: "Finish me", deliveryState: "sending", ts: 2 },
    ];
    handler({ type: "prompt_queue_cancelled", clientMessageId: "cmid-cancel" });
    expect(rt.messages.value.find((m) => m.id === "cmid-cancel")?.deliveryState).toBeUndefined();
    handler({ type: "result", ok: true, clientMessageId: "cmid-result", output: "Done" });
    expect(rt.messages.value.find((m) => m.id === "cmid-result")?.deliveryState).toBeUndefined();
  });

  it("preserves original execution identity on unconfirmed retry and updates deliveryState when flushed even if busy", async () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    rt.ws = { sendPrompt, send: vi.fn().mockReturnValue(true) } as never;

    const key = outboxStorageKey("sess-1", "acopilot");
    createOutboxStore().write(key, {
      pending: null,
      sent: [
        {
          clientMessageId: "cmid-orig-1",
          text: "Original prompt text",
          createdAt: 1_700_000_000_000,
          agentId: "agy",
          model: "gemini-3-pro",
          modelReasoningEffort: "medium",
          sentAwaitingAck: true,
        },
      ],
      queued: [],
      dismissed: [],
    });

    const bubble = {
      id: "cmid-orig-1",
      role: "user" as const,
      kind: "text" as const,
      content: "Original prompt text",
      deliveryState: "unconfirmed" as const,
      execution: { agentId: "agy", model: "gemini-3-pro", modelReasoningEffort: "medium" },
      ts: 1_700_000_000_000,
    };
    rt.messages.value = [bubble];

    // User changes composer controls after timeout and sync is in progress.
    rt.activeAgentId.value = "codex";
    rt.modelId.value = "gpt-5.4";
    rt.modelReasoningEffort.value = "high";
    rt.syncInProgress = true;

    chat.retryPrompt(bubble, rt);
    await flushMicrotasks();

    // Must not eagerly switch bubble to "sending" while flushQueuedPrompts is gated.
    expect(sendPrompt).not.toHaveBeenCalled();
    expect(rt.messages.value[0]?.deliveryState).toBe("unconfirmed");

    // Once sync finishes, even if runtime is busy, flushing must transition bubble to "sending"
    // and preserve original outbox execution identity for payload-hash idempotency.
    rt.syncInProgress = false;
    rt.busy.value = true;
    await chat.flushQueuedPrompts(rt);

    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const [payload, sentId] = sendPrompt.mock.calls[0] as [Record<string, unknown>, string];
    expect(sentId).toBe("cmid-orig-1");
    expect(payload.agentId).toBe("agy");
    expect(payload.model).toBe("gemini-3-pro");
    expect(payload.model_reasoning_effort).toBe("medium");
    expect(rt.messages.value[0]?.deliveryState).toBe("sending");
  });

  it("clears rejected execution metadata on pre-ACK rejection so switching agent/model recovers via inline retry", async () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    rt.ws = { sendPrompt, send: vi.fn().mockReturnValue(true) } as never;

    rt.activeAgentId.value = "agy";
    rt.modelId.value = "gemini-3-pro";
    rt.modelReasoningEffort.value = "medium";

    const handler = createWsMessageHandler({
      projects: ref([]),
      pid: "p-1",
      rt,
      wsInstance: { send: vi.fn() },
      maxTurnCommands: 20,
      randomId: ctx.randomId,
      updateProject: vi.fn(),
      applyResumeHistory: chat.applyResumeHistory,
      cancelPendingResume: chat.cancelPendingResume,
      clearPendingPrompt: chat.clearPendingPrompt,
      clearPendingAckTimer: chat.clearPendingAckTimer,
      setUserMessageDeliveryState: chat.setUserMessageDeliveryState,
      markPromptConsumed: chat.markPromptConsumed,
      markPromptCancelled: chat.markPromptCancelled,
      markPromptRetired: chat.markPromptRetired,
      applyPromptReconciliation: chat.applyPromptReconciliation,
      dismissPromptByClientMessageId: chat.dismissPromptByClientMessageId,
      removeQueuedPrompt: chat.removeQueuedPrompt,
      clearStepLive: chat.clearStepLive,
      commandKeyForWsEvent: chat.commandKeyForWsEvent,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: chat.flushQueuedPrompts,
      enqueuePrompt: chat.enqueuePrompt,
      ingestCommand: chat.ingestCommand,
      ingestCommandActivity: chat.ingestCommandActivity,
      ingestExploredActivity: chat.ingestExploredActivity,
      pushMessageBeforeLive: chat.pushMessageBeforeLive,
      threadReset: chat.threadReset,
      upsertExecuteBlock: chat.upsertExecuteBlock,
      upsertLiveActivity: chat.upsertLiveActivity,
      upsertStreamingDelta: chat.upsertStreamingDelta,
      replaceStreamingText: chat.replaceStreamingText,
    });

    chat.enqueuePrompt("Try unavailable agent first", [], rt);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const [firstPayload, clientMessageId] = sendPrompt.mock.calls[0] as [Record<string, unknown>, string];
    expect(firstPayload.agentId).toBe("agy");
    expect(firstPayload.model).toBe("gemini-3-pro");

    // Server rejects before ACK because the selected agent is unavailable.
    handler({
      type: "error",
      clientMessageId,
      rejectedBeforeAck: true,
      message: "Agent agy is unavailable",
    });

    const unconfirmed = rt.messages.value.find((m) => m.id === clientMessageId);
    expect(unconfirmed?.deliveryState).toBe("unconfirmed");
    expect(unconfirmed?.execution).toBeUndefined();

    // User switches to an available agent/model and clicks inline retry.
    rt.activeAgentId.value = "codex";
    rt.modelId.value = "gpt-5.4";
    rt.modelReasoningEffort.value = "high";
    chat.retryPrompt(unconfirmed!, rt);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(2);
    const [retryPayload, retryId] = sendPrompt.mock.calls[1] as [Record<string, unknown>, string];
    expect(retryId).toBe(clientMessageId);
    expect(retryPayload.agentId).toBe("codex");
    expect(retryPayload.model).toBe("gpt-5.4");
    expect(retryPayload.model_reasoning_effort).toBe("high");
    expect(retryPayload.retry_original).toBeUndefined();
    expect(rt.messages.value.find((m) => m.id === clientMessageId)?.execution).toEqual({
      agentId: "codex",
      model: "gpt-5.4",
      modelReasoningEffort: "high",
    });
  });

  it("restores turn-failure card instead of marking unconfirmed when a retry_original retry is rejected before ACK", async () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    rt.ws = { sendPrompt, send: vi.fn().mockReturnValue(true) } as never;

    rt.activeAgentId.value = "agy";
    rt.modelId.value = "gpt-5.4";
    rt.modelReasoningEffort.value = "high";

    const handler = createWsMessageHandler({
      projects: ref([]),
      pid: "p-1",
      rt,
      wsInstance: { send: vi.fn() },
      maxTurnCommands: 20,
      randomId: ctx.randomId,
      updateProject: vi.fn(),
      applyResumeHistory: chat.applyResumeHistory,
      cancelPendingResume: chat.cancelPendingResume,
      clearPendingPrompt: chat.clearPendingPrompt,
      clearPendingAckTimer: chat.clearPendingAckTimer,
      setUserMessageDeliveryState: chat.setUserMessageDeliveryState,
      markPromptConsumed: chat.markPromptConsumed,
      markPromptCancelled: chat.markPromptCancelled,
      markPromptRetired: chat.markPromptRetired,
      applyPromptReconciliation: chat.applyPromptReconciliation,
      dismissPromptByClientMessageId: chat.dismissPromptByClientMessageId,
      removeQueuedPrompt: chat.removeQueuedPrompt,
      clearStepLive: chat.clearStepLive,
      commandKeyForWsEvent: chat.commandKeyForWsEvent,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: chat.flushQueuedPrompts,
      enqueuePrompt: chat.enqueuePrompt,
      ingestCommand: chat.ingestCommand,
      ingestCommandActivity: chat.ingestCommandActivity,
      ingestExploredActivity: chat.ingestExploredActivity,
      pushMessageBeforeLive: chat.pushMessageBeforeLive,
      threadReset: chat.threadReset,
      upsertExecuteBlock: chat.upsertExecuteBlock,
      upsertLiveActivity: chat.upsertLiveActivity,
      upsertStreamingDelta: chat.upsertStreamingDelta,
      replaceStreamingText: chat.replaceStreamingText,
    });

    const userBubble = {
      id: "cmid-failed-turn-1",
      role: "user" as const,
      kind: "text" as const,
      content: "Original failed turn",
      execution: { agentId: "agy", model: "gemini-3-pro", modelReasoningEffort: "medium" },
      ts: 1_700_000_000_000,
    };
    const failureCard = {
      id: "turn-failure:cmid-failed-turn-1",
      role: "system" as const,
      kind: "error" as const,
      content: "Original upstream failure",
      ts: 1_700_000_001_000,
    };
    rt.messages.value = [userBubble, failureCard];

    // User clicks retry on the turn-failure card -> dispatches retry_original: true with current model.
    chat.retryPrompt(failureCard, rt);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const [firstRetryPayload, firstRetryId] = sendPrompt.mock.calls[0] as [Record<string, unknown>, string];
    expect(firstRetryId).toBe("cmid-failed-turn-1");
    expect(firstRetryPayload.retry_original).toBe(true);
    expect(firstRetryPayload.model).toBe("gpt-5.4");
    expect(rt.messages.value.some((m) => m.id === "turn-failure:cmid-failed-turn-1")).toBe(false);

    // Even if a pre-ACK error arrives with rejectedBeforeAck: true, the client recognizes retryOriginal
    // from outbox and restores the turn-failure card rather than degrading to an unconfirmed bubble.
    handler({
      type: "error",
      clientMessageId: "cmid-failed-turn-1",
      rejectedBeforeAck: true,
      message: "Agent temporarily unavailable",
    });

    const restoredBubble = rt.messages.value.find((m) => m.id === "cmid-failed-turn-1");
    expect(restoredBubble?.deliveryState).toBeUndefined();
    const restoredCard = rt.messages.value.find((m) => m.id === "turn-failure:cmid-failed-turn-1");
    expect(restoredCard).toBeTruthy();
    expect(restoredCard?.content).toBe("Agent temporarily unavailable");

    // Subsequent retry from the restored card still dispatches retry_original: true with updated model controls.
    rt.modelId.value = "claude-sonnet";
    chat.retryPrompt(restoredCard!, rt);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(2);
    const [secondRetryPayload, secondRetryId] = sendPrompt.mock.calls[1] as [Record<string, unknown>, string];
    expect(secondRetryId).toBe("cmid-failed-turn-1");
    expect(secondRetryPayload.retry_original).toBe(true);
    expect(secondRetryPayload.model).toBe("claude-sonnet");
  });

  it("preserves retry_original when a failed-turn retry times out to unconfirmed and is retried inline", async () => {
    vi.useFakeTimers();
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = makeRuntime(ctx);
    const sendPrompt = vi.fn().mockReturnValue(true);
    const probe = vi.fn();
    rt.ws = { sendPrompt, probe, send: vi.fn().mockReturnValue(true) } as never;

    rt.activeAgentId.value = "agy";
    rt.modelId.value = "gpt-5.4";
    rt.modelReasoningEffort.value = "high";

    const userBubble = {
      id: "cmid-failed-timeout-1",
      role: "user" as const,
      kind: "text" as const,
      content: "Failed turn whose retry times out",
      execution: { agentId: "agy", model: "gemini-3-pro", modelReasoningEffort: "medium" },
      ts: 1_700_000_000_000,
    };
    const failureCard = {
      id: "turn-failure:cmid-failed-timeout-1",
      role: "system" as const,
      kind: "error" as const,
      content: "Upstream timeout",
      ts: 1_700_000_001_000,
    };
    rt.messages.value = [userBubble, failureCard];

    chat.retryPrompt(failureCard, rt);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const [firstPayload] = sendPrompt.mock.calls[0] as [Record<string, unknown>, string];
    expect(firstPayload.retry_original).toBe(true);
    expect(firstPayload.model).toBe("gpt-5.4");
    expect(rt.messages.value.find((m) => m.id === "cmid-failed-timeout-1")?.deliveryState).toBe("sending");

    // Simulate ACK timeout before server confirms the retry.
    await vi.advanceTimersByTimeAsync(10_000);
    const unconfirmed = rt.messages.value.find((m) => m.id === "cmid-failed-timeout-1");
    expect(unconfirmed?.deliveryState).toBe("unconfirmed");
    expect(probe).toHaveBeenCalledTimes(1);

    // Clicking inline retry on the timed-out bubble must preserve retry_original: true
    // and respect updated composer model controls per ADR 0070.
    rt.modelId.value = "claude-sonnet";
    chat.retryPrompt(unconfirmed!, rt);
    await flushMicrotasks();

    expect(sendPrompt).toHaveBeenCalledTimes(2);
    const [secondPayload, secondId] = sendPrompt.mock.calls[1] as [Record<string, unknown>, string];
    expect(secondId).toBe("cmid-failed-timeout-1");
    expect(secondPayload.retry_original).toBe(true);
    expect(secondPayload.replay_incomplete).toBe(true);
    expect(secondPayload.model).toBe("claude-sonnet");

    const key = outboxStorageKey("sess-1", "acopilot");
    const sentEntry = createOutboxStore().read(key).sent.find((e) => e.clientMessageId === "cmid-failed-timeout-1");
    expect(sentEntry?.retryOriginal).toBe(true);
  });
});
