import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { mount } from "@vue/test-utils";
import { defineComponent } from "vue";

import { createAppController } from "../app/controller";
import {
  RECONNECT_BUSY_MESSAGE,
  RECONNECT_PENDING_RESEND_NOTICE,
} from "../app/projectsWs/reconnectNotice";
import { STREAM_DISCONNECT_NOTICE } from "../lib/chat_sync";
import { readLaneGenerationPreference } from "../lib/preferencesStore";
import { legacyPendingPromptStorageKey } from "../app/outbox";

const PENDING_PROMPT_REPLAY_NOTICE = "已恢复断线前未确认发送的请求，并重新发送。";

let lastWs: {
  onOpen?: () => void;
  onClose?: (ev: { code: number; reason?: string }) => void;
  onError?: () => void;
  onMessage?: (msg: unknown) => void;
  sendPrompt?: (payload: unknown, clientMessageId?: string) => void;
  clearHistory: () => void;
} | null = null;
let lastSentPromptPayload: unknown = null;
let sentPromptFrames: Array<{ payload: unknown; clientMessageId: string }> = [];
let createdActionSockets = 0;
let lastLaneConfigs: Record<"actions" | "acopilot", { chatSessionId: string; resume?: { afterSeq: number; laneGeneration: number } }> | null = null;

vi.mock("../api/ws", () => {
  class AdsWebSocket {
    onOpen?: () => void;
    onClose?: (ev: { code: number; reason?: string }) => void;
    onError?: () => void;
    onTaskEvent?: (payload: unknown) => void;
    onMessage?: (msg: unknown) => void;

    clearHistory = vi.fn();

    constructor(options: { sessionId: string; chatSessionId?: string }) {
      const chatSessionId = String(options.chatSessionId ?? "main").trim() || "main";
      if (chatSessionId === "acopilot") return;
      createdActionSockets += 1;
      lastWs = this as unknown as typeof lastWs;
    }

    connect(): void {
      // Let tests decide when to trigger onOpen/onMessage/onClose.
    }

    close(): void {}

    send(): void {}
    sendPrompt(payload: unknown, clientMessageId?: string): void {
      lastSentPromptPayload = payload;
      sentPromptFrames.push({ payload, clientMessageId: String(clientMessageId ?? "") });
    }
    interrupt(): void {}
  }

  return {
    AdsWebSocket,
    getProjectWebSocketLane: (options: {
      sessionId: string;
      lane: "actions" | "acopilot";
      configs: Record<"actions" | "acopilot", {
        chatSessionId: string;
        resume?: { afterSeq: number; laneGeneration: number };
      }>;
    }) => {
      const config = options.configs[options.lane];
      lastLaneConfigs = options.configs;
      return new AdsWebSocket({
        sessionId: options.sessionId,
        chatSessionId: config.chatSessionId,
        resume: config.resume,
      } as never);
    },
  };
});

async function settleUi(wrapper: { vm: { $nextTick: () => Promise<void> } }): Promise<void> {
  await wrapper.vm.$nextTick();
  await Promise.resolve();
  await wrapper.vm.$nextTick();
}

async function mountReconnectHarness() {
  let controller: ReturnType<typeof createAppController> | null = null;
  const Harness = defineComponent({
    name: "ReconnectHarness",
    setup() {
      controller = createAppController();
      return {};
    },
    template: "<div />",
  });

  const wrapper = mount(Harness);
  await settleUi(wrapper as { vm: { $nextTick: () => Promise<void> } });
  if (!controller) {
    throw new Error("controller not created");
  }

  controller.loggedIn.value = true;
  controller.currentUser.value = { id: "u-1", username: "admin" } as any;
  await controller.connectWs("default");
  await settleUi(wrapper as { vm: { $nextTick: () => Promise<void> } });
  expect(lastWs).toBeTruthy();
  return { wrapper, controller, rt: controller.getRuntime("default") };
}

/** Seed the durable outbox the way a previous tab would have left it. */
function seedOutboxPending(chatSessionId: string, pending: Record<string, unknown>): void {
  localStorage.setItem(`ads.outbox.default.${chatSessionId}`, JSON.stringify({ pending, queued: [] }));
}

const OUTBOX_FORMATS = ["pending-only", "sent-only", "queued-only", "legacy-session-storage"] as const;
const HISTORY_SNAPSHOT_ORDERS = ["history-before-snapshot", "snapshot-before-history"] as const;

function seedPromptOutboxFormat(
  format: typeof OUTBOX_FORMATS[number],
  prompt: { clientMessageId: string; text: string; createdAt: number },
): void {
  if (format === "legacy-session-storage") {
    sessionStorage.setItem(
      legacyPendingPromptStorageKey("default", "main"),
      JSON.stringify(prompt),
    );
    return;
  }

  localStorage.setItem("ads.outbox.default.main", JSON.stringify({
    pending: format === "pending-only" ? prompt : null,
    sent: format === "sent-only" ? [prompt] : [],
    queued: format === "queued-only" ? [prompt] : [],
    dismissed: [],
    consumed: [],
  }));
}

function seedPendingReplayState(rt: any, chatSessionId: string, clientMessageId: string): void {
  rt.projectSessionId = "default";
  rt.pendingAckClientMessageId = clientMessageId;
  rt.queuedPrompts.value = [
    { id: `${chatSessionId}-queued`, clientMessageId, text: `${chatSessionId} prompt`, images: [], createdAt: Date.now() },
  ];
  seedOutboxPending(chatSessionId, { clientMessageId, text: `${chatSessionId} prompt`, createdAt: Date.now() });
}

describe("WS reconnect preserves UI unless thread_reset", () => {
  beforeEach(() => {
    lastWs = null;
    lastSentPromptPayload = null;
    sentPromptFrames = [];
    createdActionSockets = 0;
    lastLaneConfigs = null;
    localStorage.clear();
    sessionStorage.clear();
  });

  afterEach(() => {
    lastWs = null;
    lastSentPromptPayload = null;
    sentPromptFrames = [];
    createdActionSockets = 0;
    lastLaneConfigs = null;
    vi.clearAllMocks();
    localStorage.clear();
    sessionStorage.clear();
  });

  it("reconnects when the websocket opens without sending welcome", async () => {
    vi.useFakeTimers();
    try {
      const { wrapper, rt } = await mountReconnectHarness();

      lastWs!.onOpen?.();
      expect(rt.connected.value).toBe(true);
      expect(rt.transcriptAuthoritative.value).toBe(false);

      await vi.advanceTimersByTimeAsync(5000);

      expect(rt.connected.value).toBe(false);
      expect(rt.connectionWatchdogTimer).toBeNull();
      expect(rt.reconnectTimer).not.toBeNull();
      wrapper.unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it("replaces a thinking placeholder when synchronized history completes its turn (Issue #235)", async () => {
    const { wrapper, rt } = await mountReconnectHarness();
    rt.messages.value = [
      { id: "user-235", role: "user", kind: "text", content: "Finish in background" },
      { id: "waiting-235", role: "assistant", kind: "text", content: "", streaming: true },
    ];
    const history = {
      type: "history", seq: 1,
      items: [
        { role: "user", text: "Finish in background", kind: "client_message_id:user-235", ts: 1 },
        { role: "ai", text: "Finished", ts: 2 },
      ],
    };
    lastWs!.onMessage?.(history);
    await settleUi(wrapper);
    expect(rt.messages.value).toHaveLength(2);
    expect(rt.messages.value[1]).toMatchObject({ id: "waiting-235", content: "Finished", streaming: false });
    expect(rt.messages.value.some((item) => item.streaming && !item.content.trim())).toBe(false);
    lastWs!.onMessage?.(history);
    await settleUi(wrapper);
    expect(rt.messages.value).toHaveLength(2);
    wrapper.unmount();
  });

  it("does not clear messages on ws close", async () => {
    const info = vi.spyOn(console, "info").mockImplementation(() => {});
    const { wrapper, rt } = await mountReconnectHarness();

    rt.messages.value = [
      { id: "u1", role: "user", kind: "text", content: "Hello" },
      { id: "a1", role: "assistant", kind: "text", content: "World" },
    ];
    rt.activeThreadId.value = "thread-1";
    rt.awaitingBootstrapHistory = true;
    await settleUi(wrapper);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    expect(rt.messages.value.map((m: any) => m.content)).toEqual(["Hello", "World"]);
    expect(rt.activeThreadId.value).toBe("thread-1");
    expect(info).not.toHaveBeenCalled();
    wrapper.unmount();
  });

  it("preserves visible history when reconnecting to the same lane generation", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 1,
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
    });
    await settleUi(wrapper);

    rt.messages.value = [{ id: "answer", role: "assistant", kind: "text", content: "keep me" }];
    rt.activeThreadId.value = "thread-1";
    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    await controller.connectWs("default");
    await settleUi(wrapper);
    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 1,
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
    });
    await settleUi(wrapper);

    expect(rt.messages.value.map((message) => message.content)).toEqual(["keep me"]);
    expect(rt.activeThreadId.value).toBe("thread-1");
    expect(rt.threadWarning.value).toBeNull();
    wrapper.unmount();
  });

  it("keeps a single handshake when connect is requested twice for the same lane", async () => {
    const { wrapper, controller } = await mountReconnectHarness();
    createdActionSockets = 0;

    const results = await Promise.allSettled([controller.connectWs("default"), controller.connectWs("default")]);
    await settleUi(wrapper);

    expect(results.map((result) => result.status)).toEqual(["fulfilled", "fulfilled"]);
    expect(createdActionSockets).toBe(1);
    wrapper.unmount();
  });

  it("reconnects with the committed cursor while a bootstrap is still pending", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 4,
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
    });
    await settleUi(wrapper);
    expect(rt.laneGeneration).toBe(4);

    // A snapshot bootstrap clears transcriptReady while its history is applied.
    // The in-memory transcript still covers the committed cursor, so the next
    // handshake must resume instead of replaying the whole history.
    rt.transcriptCursor = 42;
    rt.transcriptReady = false;
    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    await controller.connectWs("default");
    await settleUi(wrapper);

    expect(lastLaneConfigs?.actions.resume).toEqual({ afterSeq: 42, laneGeneration: 4 });
    wrapper.unmount();
  });

  it("clears stale UI, outbox, and cursor when a reconnect observes a newer lane generation", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 1,
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
    });
    await settleUi(wrapper);

    rt.messages.value = [{ id: "stale", role: "assistant", kind: "text", content: "stale" }];
    rt.activeThreadId.value = "thread-1";
    rt.pendingAckClientMessageId = "pending-1";
    rt.queuedPrompts.value = [
      { id: "queued-1", clientMessageId: "pending-1", text: "stale prompt", images: [], createdAt: 1 },
    ];
    seedOutboxPending("main", { clientMessageId: "pending-1", text: "stale prompt", createdAt: 1 });
    sessionStorage.setItem("ads.syncCursor.default.main", JSON.stringify({ lastSeq: 7 }));

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    // A sibling tab may update the shared marker before this tab reconnects.
    localStorage.setItem("ads.laneGeneration.default.main", "2");
    await controller.connectWs("default");
    await settleUi(wrapper);
    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 2,
      inFlight: false,
      contextMode: "fresh",
    });
    await settleUi(wrapper);

    expect(rt.messages.value).toEqual([]);
    expect(rt.activeThreadId.value).toBeNull();
    expect(rt.pendingAckClientMessageId).toBeNull();
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(sessionStorage.getItem("ads.syncCursor.default.main")).toBeNull();
    expect(localStorage.getItem("ads.outbox.default.main")).toBeNull();
    wrapper.unmount();
  });

  it("does not reset existing UI when the first welcome only establishes an unknown generation", async () => {
    const { wrapper, rt } = await mountReconnectHarness();
    rt.messages.value = [{ id: "existing", role: "assistant", kind: "text", content: "keep me" }];
    rt.activeThreadId.value = "thread-1";

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 9,
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
    });
    await settleUi(wrapper);

   expect(rt.messages.value.map((message) => message.content)).toEqual(["keep me"]);
   expect(rt.activeThreadId.value).toBe("thread-1");
   expect(rt.laneGeneration).toBe(9);
   wrapper.unmount();
 });

  it("closes a stale connection whose welcome reports an older lane generation", async () => {
    const { wrapper, rt } = await mountReconnectHarness();
    rt.messages.value = [{ id: "keep", role: "assistant", kind: "text", content: "keep me" }];
    localStorage.setItem("ads.laneGeneration.default.main", "3");
    rt.laneGeneration = 3;
    rt.laneGenerationScope = "default::main";

    const closeSpy = vi.spyOn(lastWs as any, "close");
    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 2,
      inFlight: false,
      contextMode: "fresh",
    });
    await settleUi(wrapper);

    expect(closeSpy).toHaveBeenCalled();
    expect(rt.messages.value.map((m) => m.content)).toEqual(["keep me"]);
    expect(readLaneGenerationPreference("default", "main")).toBe(3);
    expect(rt.laneGeneration).toBe(3);
    wrapper.unmount();
  });

  it("ignores duplicate session_reset with the same generation", async () => {
    const { wrapper, rt } = await mountReconnectHarness();
    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 1,
      inFlight: false,
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "session_reset",
      source: "clear_history",
      sourceChatSessionId: "main",
      scope: "lane",
      laneGeneration: 2,
    });
    await settleUi(wrapper);
    expect(rt.laneGeneration).toBe(2);

    rt.messages.value = [{ id: "new-msg", role: "assistant", kind: "text", content: "generation 2 message" }];

    lastWs!.onMessage?.({
      type: "session_reset",
      source: "clear_history",
      sourceChatSessionId: "main",
      scope: "lane",
      laneGeneration: 2,
    });
    await settleUi(wrapper);

    expect(rt.messages.value.map((m) => m.content)).toEqual(["generation 2 message"]);
    wrapper.unmount();
  });

  it("isolates advisor lane from shared worker session_reset", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();
    const acopilotRt = controller.getAcopilotRuntime("default");

    rt.messages.value = [{ id: "w1", role: "user", kind: "text", content: "worker msg" }];
    acopilotRt.messages.value = [{ id: "p1", role: "user", kind: "text", content: "advisor msg" }];

    lastWs!.onMessage?.({
      type: "session_reset",
      source: "clear_history",
      sourceChatSessionId: "main",
      scope: "shared",
      laneGenerations: { main: 2 },
    });
    await settleUi(wrapper);

    expect(rt.messages.value).toEqual([]);
    expect(acopilotRt.messages.value.map((m) => m.content)).toEqual(["advisor msg"]);
    wrapper.unmount();
  });

  it("drops stale in-flight HTTP sync responses that arrive after a generation reset", async () => {
    let resolveFetch: ((response: Response) => void) | null = null;
    const fetchMock = vi.fn().mockReturnValue(
      new Promise<Response>((resolve) => {
        resolveFetch = resolve;
      }),
    );
    const originalFetch = globalThis.fetch;
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    try {
      const { wrapper, rt } = await mountReconnectHarness();
      lastWs!.onOpen?.();
      lastWs!.onMessage?.({
        type: "welcome",
        latestSeq: 10,
        laneGeneration: 1,
        inFlight: false,
      });
      await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

      lastWs!.onMessage?.({
        type: "session_reset",
        source: "clear_history",
        sourceChatSessionId: "main",
        scope: "lane",
        laneGeneration: 2,
      });
      await settleUi(wrapper);

      rt.messages.value = [{ id: "gen2", role: "assistant", kind: "text", content: "gen2 message" }];

      resolveFetch?.({
        ok: true,
        text: async () =>
          JSON.stringify({
            events: [
              { seq: 1, type: "result", revision: 1, ts: 1, payload: { type: "result", ok: true, output: "stale gen1" } },
            ],
            latestSeq: 10,
            minAvailableSeq: 1,
            hasMore: false,
            truncated: false,
          }),
      } as Response);
      await settleUi(wrapper);

      expect(rt.messages.value.map((m) => m.content)).toEqual(["gen2 message"]);
      expect(sessionStorage.getItem("ads.syncCursor.default.main")).toBeNull();
      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  it("catches up missed sync history events after reconnect", async () => {
    const originalFetch = globalThis.fetch;
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      text: async () =>
        JSON.stringify({
          events: [
            {
              seq: 1,
              type: "history",
              revision: 1,
              ts: Date.now(),
              payload: {
                type: "history",
                items: [
                  { role: "user", text: "offline question", ts: 1 },
                  { role: "ai", text: "offline answer", ts: 2 },
                ],
              },
            },
          ],
          latestSeq: 1,
          minAvailableSeq: 1,
          hasMore: false,
          truncated: false,
        }),
    });
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    try {
      const { wrapper, rt } = await mountReconnectHarness();
      rt.needsChatSync = true;

      lastWs!.onOpen?.();
      lastWs!.onMessage?.({ type: "welcome", latestSeq: 1, inFlight: false });

      await vi.waitFor(() => {
        expect(rt.messages.value.map((message) => message.content)).toContain("offline answer");
      });
      expect(sessionStorage.getItem("ads.syncCursor.default.main")).toContain("\"lastSeq\":1");
      expect(localStorage.getItem("ads.syncCursor.default.main")).toBeNull();

      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  it("preserves interleaved user prompts and timestamps across reconnect sync (Issue #143)", async () => {
    const originalFetch = globalThis.fetch;
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      text: async () =>
        JSON.stringify({
          events: [
            {
              seq: 1,
              type: "user",
              revision: 1,
              ts: 1000000,
              payload: { type: "user", clientMessageId: "user-prompt-1", text: "first user query", ts: 1000000 },
            },
            {
              seq: 2,
              type: "result",
              revision: 1,
              ts: 1000500,
              payload: { type: "result", output: "first assistant response", ts: 1000500, ok: true },
            },
            {
              seq: 3,
              type: "user",
              revision: 1,
              ts: 2000000,
              payload: { type: "user", clientMessageId: "user-prompt-2", text: "second user query", ts: 2000000 },
            },
            {
              seq: 4,
              type: "result",
              revision: 1,
              ts: 2000800,
              payload: { type: "result", output: "second assistant response", ts: 2000800, ok: true },
            },
          ],
          latestSeq: 4,
          minAvailableSeq: 1,
          hasMore: false,
          truncated: false,
        }),
    });
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    try {
      const { wrapper, rt } = await mountReconnectHarness();
      rt.needsChatSync = true;

      // Connect and trigger reconnect catch-up
      lastWs!.onOpen?.();
      lastWs!.onMessage?.({ type: "welcome", latestSeq: 4, inFlight: false });
      await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

      await vi.waitFor(() => {
        expect(rt.messages.value.map((m) => [m.role, m.content])).toEqual([
          ["user", "first user query"],
          ["assistant", "first assistant response"],
          ["user", "second user query"],
          ["assistant", "second assistant response"],
        ]);
      });

      expect(rt.messages.value[0]?.ts).toBe(1000000);
      expect(rt.messages.value[1]?.ts).toBe(1000500);
      expect(rt.messages.value[2]?.ts).toBe(2000000);
      expect(rt.messages.value[3]?.ts).toBe(2000800);
      expect(rt.messages.value.filter((m) => m.role === "user")).toHaveLength(2);

      // Receiving duplicate user sync event does not duplicate the rendered user prompt
      lastWs!.onMessage?.({ type: "user", clientMessageId: "user-prompt-1", text: "first user query", ts: 1000000, seq: 1 });
      await settleUi(wrapper);
      expect(rt.messages.value.filter((m) => m.role === "user")).toHaveLength(2);

      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });
  it("orders HTTP catch-up and overlapping live events through one sequencer", async () => {
    const originalFetch = globalThis.fetch;
    let resolveFetch: ((response: Response) => void) | null = null;
    const fetchMock = vi.fn().mockReturnValue(
      new Promise<Response>((resolve) => {
        resolveFetch = resolve;
      }),
    );
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    try {
      const { wrapper, rt } = await mountReconnectHarness();
      rt.needsChatSync = true;

      lastWs!.onOpen?.();
      lastWs!.onMessage?.({ type: "welcome", latestSeq: 2, inFlight: false });
      await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

      lastWs!.onMessage?.({ type: "delta", delta: "B", seq: 2 });
      await settleUi(wrapper);
      expect(rt.messages.value).toEqual([]);

      resolveFetch?.({
        ok: true,
        text: async () =>
          JSON.stringify({
            events: [
              { seq: 1, type: "delta", revision: 1, ts: 1, payload: { type: "delta", delta: "A" } },
              { seq: 2, type: "delta", revision: 1, ts: 2, payload: { type: "delta", delta: "B" } },
            ],
            latestSeq: 2,
            minAvailableSeq: 1,
            hasMore: false,
            truncated: false,
          }),
      } as Response);

      await vi.waitFor(() => {
        expect(rt.messages.value.map((message) => message.content)).toEqual(["AB"]);
      });
      expect(sessionStorage.getItem("ads.syncCursor.default.main")).toContain("\"lastSeq\":2");

      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  it("resumes an in-flight stream from delta_snapshot instead of losing the missed text", async () => {
    const originalFetch = globalThis.fetch;
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      text: async () =>
        JSON.stringify({
          events: [
            // Two snapshots: the client's cursor may land between flushes, and each
            // one carries absolute text, so applying both must not concatenate.
            {
              seq: 4,
              type: "delta_snapshot",
              revision: 1,
              ts: 4,
              payload: { type: "delta_snapshot", text: "Partial ans", revision: 1 },
            },
            {
              seq: 5,
              type: "delta_snapshot",
              revision: 2,
              ts: 5,
              payload: { type: "delta_snapshot", text: "Partial answer so far", revision: 2 },
            },
          ],
          latestSeq: 5,
          minAvailableSeq: 4,
          hasMore: false,
          truncated: false,
        }),
    } as Response);
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    sessionStorage.setItem("ads.syncCursor.default.main", JSON.stringify({ lastSeq: 3 }));
    try {
      const { wrapper, rt } = await mountReconnectHarness();

      lastWs!.onOpen?.();
      lastWs!.onMessage?.({ type: "welcome", latestSeq: 5, inFlight: true });

      await vi.waitFor(() => {
        expect(
          rt.messages.value.filter((message) => message.role === "assistant").map((message) => message.content),
        ).toEqual(["Partial answer so far"]);
      });
      // The turn is still running, so the block stays live and the composer stays busy.
      expect(rt.messages.value.some((message) => message.streaming === true)).toBe(true);
      expect(rt.busy.value).toBe(true);

      // A live delta arriving after catch-up appends to the resumed text.
      lastWs!.onMessage?.({ type: "delta", delta: " and more", seq: 6 });
      await settleUi(wrapper);
      expect(
        rt.messages.value.filter((message) => message.role === "assistant").map((message) => message.content),
      ).toEqual(["Partial answer so far and more"]);

      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  it("defers unsequenced bootstrap history until catch-up finishes", async () => {
    const originalFetch = globalThis.fetch;
    let resolveFetch: ((response: Response) => void) | null = null;
    const fetchMock = vi.fn().mockReturnValue(
      new Promise<Response>((resolve) => {
        resolveFetch = resolve;
      }),
    );
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    sessionStorage.setItem("ads.syncCursor.default.main", JSON.stringify({ lastSeq: 1 }));
    try {
      const { wrapper, rt } = await mountReconnectHarness();

      lastWs!.onOpen?.();
      lastWs!.onMessage?.({
        type: "welcome",
        latestSeq: 3,
        inFlight: false,
        contextMode: "thread_resumed",
        threadId: "thread-1",
        bootstrapHistory: true,
      });
      await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

      resolveFetch?.({
        ok: true,
        text: async () =>
          JSON.stringify({
            events: [
              { seq: 2, type: "delta", revision: 1, ts: 2, payload: { type: "delta", delta: "answer" } },
              { seq: 3, type: "result", revision: 1, ts: 3, payload: { type: "result", ok: true, output: "answer" } },
            ],
            latestSeq: 3,
            minAvailableSeq: 2,
            hasMore: false,
            truncated: false,
          }),
      } as Response);
      await settleUi(wrapper);
      expect(rt.messages.value).toEqual([]);

      lastWs!.onMessage?.({
        type: "history",
        items: [
          { role: "user", text: "question", ts: 1 },
          { role: "ai", text: "answer", ts: 2 },
        ],
      });

      await vi.waitFor(() => {
        expect(rt.messages.value.filter((message) => message.role === "assistant").map((message) => message.content)).toEqual([
          "answer",
        ]);
      });
      expect(rt.messages.value.filter((message) => message.role === "user").map((message) => message.content)).toEqual([
        "question",
      ]);

      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  it("keeps an idle terminal bootstrap authoritative over covered turn and task events", async () => {
    const originalFetch = globalThis.fetch;
    let resolveFetch: ((response: Response) => void) | null = null;
    const fetchMock = vi.fn().mockReturnValue(
      new Promise<Response>((resolve) => {
        resolveFetch = resolve;
      }),
    );
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    try {
      const { wrapper, rt } = await mountReconnectHarness();

      lastWs!.onOpen?.();
      lastWs!.onMessage?.({
        type: "welcome",
        latestSeq: 10,
        inFlight: false,
        contextMode: "thread_resumed",
        threadId: "thread-1",
        bootstrapHistory: true,
      });
      await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

      resolveFetch?.({
        ok: true,
        text: async () =>
          JSON.stringify({
            events: [
              { seq: 1, type: "in_flight", revision: 1, ts: 1, payload: { type: "in_flight", inFlight: true } },
              {
                seq: 2,
                type: "patch",
                revision: 1,
                ts: 2,
                payload: {
                  type: "patch",
                  patch: {
                    files: [{ path: "old.ts", added: 1, removed: 0 }],
                    diff: "diff --git a/old.ts b/old.ts\n--- a/old.ts\n+++ b/old.ts\n@@ -1 +1 @@\n-old\n+older",
                  },
                },
              },
              { seq: 3, type: "result", revision: 1, ts: 3, payload: { type: "result", ok: true, output: "old answer" } },
              { seq: 4, type: "in_flight", revision: 1, ts: 4, payload: { type: "in_flight", inFlight: true } },
              {
                seq: 5,
                type: "command",
                revision: 1,
                ts: 5,
                payload: { type: "command", command: { id: "cmd-1", command: "npm test", outputDelta: "running\n" } },
              },
              {
                seq: 6,
                type: "patch",
                revision: 1,
                ts: 6,
                payload: {
                  type: "patch",
                  patch: {
                    files: [{ path: "server.ts", added: 1, removed: 0 }],
                    diff: "diff --git a/server.ts b/server.ts\n--- a/server.ts\n+++ b/server.ts\n@@ -1 +1 @@\n-old\n+new",
                  },
                },
              },
              {
                seq: 7,
                type: "patch",
                revision: 1,
                ts: 7,
                payload: {
                  type: "patch",
                  patch: {
                    files: [{ path: "client.ts", added: 2, removed: 1 }],
                    diff: "diff --git a/client.ts b/client.ts\n--- a/client.ts\n+++ b/client.ts\n@@ -1 +1 @@\n-before\n+after",
                  },
                },
              },
              {
                seq: 8,
                type: "task:event",
                revision: 1,
                ts: 8,
                payload: {
                  type: "task:event",
                  event: "message:delta",
                  data: { taskId: "task-1", role: "assistant", delta: "stale task delta" },
                },
              },
              { seq: 9, type: "result", revision: 1, ts: 9, payload: { type: "result", ok: true, output: "final answer" } },
              { seq: 10, type: "result", revision: 1, ts: 10, payload: { type: "result", ok: false, output: "错误: bad path" } },
            ],
            latestSeq: 10,
            minAvailableSeq: 1,
            hasMore: false,
            truncated: false,
          }),
      } as Response);
      await settleUi(wrapper);

      lastWs!.onMessage?.({
        type: "history",
        items: [
          { role: "user", text: "old question", ts: 1 },
          { role: "ai", text: "old answer", ts: 3 },
          { role: "user", text: "question", ts: 4 },
          { role: "ai", text: "final answer", ts: 9 },
          { role: "status", text: "错误: bad path", ts: 10, kind: "error" },
        ],
      });

      await vi.waitFor(() => {
        expect(rt.messages.value.filter((message) => message.role === "assistant").map((message) => message.content)).toEqual([
          "old answer",
          "final answer",
        ]);
      });
      expect(rt.messages.value.map((message) => String(message.content ?? ""))).not.toContain("stale task delta");
      expect(rt.messages.value.some((message) => message.kind === "execute")).toBe(false);
      const patchMessages = rt.messages.value.filter((message) => message.kind === "patch");
      expect(patchMessages).toHaveLength(1);
      expect(patchMessages[0]?.content).not.toContain("diff --git a/old.ts b/old.ts");
      expect(patchMessages[0]?.content).toContain("diff --git a/server.ts b/server.ts");
      expect(patchMessages[0]?.content).toContain("diff --git a/client.ts b/client.ts");
      const patchIndex = rt.messages.value.findIndex((message) => message.kind === "patch");
      let assistantIndex = -1;
      for (let index = rt.messages.value.length - 1; index >= 0; index -= 1) {
        if (rt.messages.value[index]?.role === "assistant") {
          assistantIndex = index;
          break;
        }
      }
      expect(patchIndex).toBeGreaterThanOrEqual(0);
      expect(patchIndex).toBeLessThan(assistantIndex);
      expect(rt.busy.value).toBe(false);
      expect(rt.turnInFlight).toBe(false);
      expect(rt.inputLocked.value).toBe(false);
      expect(rt.laneStatus.value).toEqual({ kind: "error", message: "错误: bad path" });
      expect(sessionStorage.getItem("ads.syncCursor.default.main")).toContain('"lastSeq":10');

      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  it("does not advance the cursor with live events when catch-up fails", async () => {
    const originalFetch = globalThis.fetch;
    let rejectFetch: ((error: Error) => void) | null = null;
    const fetchMock = vi.fn().mockReturnValue(
      new Promise<Response>((_resolve, reject) => {
        rejectFetch = reject;
      }),
    );
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    try {
      const { wrapper, rt } = await mountReconnectHarness();
      rt.needsChatSync = true;

      lastWs!.onOpen?.();
      lastWs!.onMessage?.({ type: "welcome", latestSeq: 5, inFlight: false });
      await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
      lastWs!.onMessage?.({ type: "delta", delta: "must wait", seq: 5 });
      rejectFetch?.(new Error("temporary fetch failure"));
      await settleUi(wrapper);

      expect(rt.messages.value).toEqual([]);
      expect(sessionStorage.getItem("ads.syncCursor.default.main")).toBeNull();
      expect(rt.needsChatSync).toBe(true);

      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  it("rebuilds the lane from a snapshot when the retained event window is truncated", async () => {
    const originalFetch = globalThis.fetch;
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      text: async () =>
        JSON.stringify({
          events: [],
          latestSeq: 9,
          minAvailableSeq: 7,
          hasMore: false,
          truncated: true,
          snapshot: {
            type: "history",
            items: [
              { role: "user", text: "snapshot question", ts: 1 },
              { role: "ai", text: "snapshot answer", ts: 2 },
            ],
          },
        }),
    });
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    try {
      const { wrapper, rt } = await mountReconnectHarness();
      rt.messages.value = [{ id: "stale", role: "assistant", kind: "text", content: "stale" }];
      sessionStorage.setItem("ads.syncCursor.default.main", JSON.stringify({ lastSeq: 1 }));
      rt.needsChatSync = true;

      lastWs!.onOpen?.();
      lastWs!.onMessage?.({ type: "welcome", latestSeq: 9, inFlight: false });

      await vi.waitFor(() => {
        expect(rt.messages.value.map((message) => message.content)).toEqual(["snapshot question", "snapshot answer"]);
      });
      expect(sessionStorage.getItem("ads.syncCursor.default.main")).toContain("\"lastSeq\":9");
      expect(rt.apiNotice.value).toBe("同步记录窗口已过期，已从后端快照恢复。");

      wrapper.unmount();
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  it("keeps busy true on ws close until welcome resync clears it", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    await settleUi(wrapper);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(true);

    await controller.connectWs("default");
    await settleUi(wrapper);
    expect(lastWs).toBeTruthy();

    lastWs!.onOpen?.();
    await settleUi(wrapper);

    lastWs!.onMessage?.({ type: "welcome", inFlight: false });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(false);
    expect(rt.inputLocked.value).toBe(false);
    expect(rt.laneStatus.value).toBeNull();
    wrapper.unmount();
  });

  it("preserves active execute previews while reconnecting", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.messages.value = [
      { id: "u1", role: "user", kind: "text", content: "Run tests" },
      {
        id: "exec:npm-test",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: "line 1",
        streaming: true,
      },
    ] as any;
    await settleUi(wrapper);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    expect(rt.messages.value.some((m: any) => m.kind === "execute")).toBe(true);
    expect(rt.laneStatus.value).toEqual({ kind: "progress", message: RECONNECT_BUSY_MESSAGE });
    wrapper.unmount();
  });

  it("queues a stored pending prompt during busy reconnect and replays it after welcome idle", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.pendingAckClientMessageId = "pending-1";
    seedOutboxPending("main", { clientMessageId: "pending-1", text: "resume me", createdAt: Date.now(), agentId: "claude" });
    lastSentPromptPayload = null;
    await settleUi(wrapper);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    await controller.connectWs("default");
    await settleUi(wrapper);
    lastWs!.onOpen?.();
    await settleUi(wrapper);

    expect(rt.queuedPrompts.value).toHaveLength(1);
    expect(lastSentPromptPayload).toBeNull();

    lastWs!.onMessage?.({ type: "welcome", inFlight: false, effectiveModel: "gpt-4.1", effectiveModelReasoningEffort: "high" });
    await settleUi(wrapper);

    expect(lastSentPromptPayload).toMatchObject({
      text: "resume me",
      agentId: "claude",
      model: "gpt-4.1",
      model_reasoning_effort: "high",
    });
    expect(rt.queuedPrompts.value).toEqual([]);

    wrapper.unmount();
  });

  it("keeps a prompt queued when websocket send is not accepted", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    await settleUi(wrapper);

    lastWs!.sendPrompt = vi.fn(() => false);
    controller.enqueuePrompt("send later", [], rt);
    await settleUi(wrapper);

    expect(lastWs!.sendPrompt).toHaveBeenCalledTimes(1);
    expect(rt.connected.value).toBe(false);
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.pendingAckClientMessageId).toBeNull();
    expect(rt.queuedPrompts.value.map((q: any) => q.text)).toEqual(["send later"]);
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).toContain("send later");
    expect(localStorage.getItem("ads.outbox.default.main")).not.toBeNull();
    wrapper.unmount();
  });

  it("retains multiple busy-lane prompts across reload until each acknowledgement arrives", async () => {
    const firstMount = await mountReconnectHarness();
    lastWs!.onOpen?.();
    lastWs!.onMessage?.({ type: "welcome", inFlight: false, laneGeneration: 1 });
    await settleUi(firstMount.wrapper);
    firstMount.rt.busy.value = true;
    firstMount.rt.turnInFlight = true;

    firstMount.controller.enqueuePrompt("first busy prompt", [], firstMount.rt);
    await settleUi(firstMount.wrapper);
    firstMount.controller.enqueuePrompt("second busy prompt", [], firstMount.rt);
    await settleUi(firstMount.wrapper);

    expect(sentPromptFrames.map((frame) => frame.payload)).toEqual([
      expect.objectContaining({ text: "first busy prompt" }),
      expect.objectContaining({ text: "second busy prompt" }),
    ]);
    const beforeReload = JSON.parse(String(localStorage.getItem("ads.outbox.default.main"))) as {
      sent: Array<{ text: string; sentAwaitingAck?: boolean }>;
    };
    expect(beforeReload.sent.map((entry) => entry.text)).toEqual(["first busy prompt", "second busy prompt"]);
    expect(beforeReload.sent.every((entry) => entry.sentAwaitingAck)).toBe(true);
    firstMount.wrapper.unmount();

    const reloaded = await mountReconnectHarness();
    lastWs!.onOpen?.();
    await settleUi(reloaded.wrapper);
    expect(sentPromptFrames).toHaveLength(2);
    expect(reloaded.rt.queuedPrompts.value).toHaveLength(2);

    lastWs!.onMessage?.({ type: "welcome", inFlight: false, laneGeneration: 1 });
    await settleUi(reloaded.wrapper);
    expect(sentPromptFrames).toHaveLength(4);
    expect(sentPromptFrames.slice(2).map((frame) => frame.payload)).toEqual([
      expect.objectContaining({ text: "first busy prompt", replay_incomplete: true }),
      expect.objectContaining({ text: "second busy prompt", replay_incomplete: true }),
    ]);

    const originalIds = sentPromptFrames.slice(0, 2).map((frame) => frame.clientMessageId);
    lastWs!.onMessage?.({ type: "ack", client_message_id: originalIds[0], queue_status: "queued" });
    await settleUi(reloaded.wrapper);
    const persisted = JSON.parse(String(localStorage.getItem("ads.outbox.default.main"))) as {
      sent: Array<{ text: string }>;
    };
    expect(persisted.sent.map((entry) => entry.text)).toEqual(["second busy prompt"]);

    lastWs!.onMessage?.({ type: "ack", client_message_id: originalIds[1], queue_status: "queued" });
    await settleUi(reloaded.wrapper);
    expect(localStorage.getItem("ads.outbox.default.main")).toBeNull();
    expect(reloaded.rt.queuedPrompts.value.map((prompt) => prompt.text)).toEqual([
      "first busy prompt",
      "second busy prompt",
    ]);
    reloaded.wrapper.unmount();
  });

  it("does not replay a pending prompt before bootstrap history can confirm completion", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.pendingAckClientMessageId = "pending-1";
    seedOutboxPending("main", { clientMessageId: "pending-1", text: "resume me", createdAt: Date.now(), agentId: "claude" });
    lastSentPromptPayload = null;
    await settleUi(wrapper);

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    expect(rt.queuedPrompts.value).toHaveLength(1);

    lastWs!.onMessage?.({ type: "welcome", inFlight: false, contextMode: "thread_resumed", threadId: "thread-1" });
    await settleUi(wrapper);

    expect(lastSentPromptPayload).toBeNull();
    expect(rt.queuedPrompts.value).toHaveLength(1);

    lastWs!.onMessage?.({ type: "in_flight", inFlight: false });
    await settleUi(wrapper);

    expect(lastSentPromptPayload).toBeNull();
    expect(rt.queuedPrompts.value).toHaveLength(1);

    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "resume me", ts: 1, kind: "client_message_id:pending-1" },
        { role: "ai", text: "done", ts: 2 },
      ],
    });
    await settleUi(wrapper);

    expect(lastSentPromptPayload).toBeNull();
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(rt.pendingAckClientMessageId).toBeNull();
    expect(JSON.parse(localStorage.getItem("ads.outbox.default.main") ?? "{}").consumed).toContain("pending-1");
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).toEqual(["resume me", "done"]);
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).not.toContain(PENDING_PROMPT_REPLAY_NOTICE);
    wrapper.unmount();
  });

  it("recognizes assistant-role history when confirming a pending prompt", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.pendingAckClientMessageId = "pending-assistant-role";
    seedOutboxPending("main", {
      clientMessageId: "pending-assistant-role",
      text: "pending prompt",
      createdAt: Date.now(),
      agentId: "claude",
    });
    lastSentPromptPayload = null;

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "history",
      items: [
        {
          role: "user",
          text: "persisted prompt",
          ts: 1,
          kind: "client_message_id:pending-assistant-role",
        },
        { role: "assistant", text: "Completed response", ts: 2 },
      ],
    });
    await settleUi(wrapper);

    expect(lastSentPromptPayload).toBeNull();
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(rt.pendingAckClientMessageId).toBeNull();
    wrapper.unmount();
  });

  it("restores queued prompts that were never sent, not just the pending one", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    // What a tab that was closed with a full outbox would have left behind.
    localStorage.setItem(
      "ads.outbox.default.main",
      JSON.stringify({
        pending: { clientMessageId: "pending-1", text: "already sent", createdAt: 1, agentId: "claude" },
        queued: [
          { clientMessageId: "queued-1", text: "next up", createdAt: 2 },
          { clientMessageId: "queued-2", text: "and then this", createdAt: 3 },
        ],
      }),
    );

    lastWs!.onOpen?.();
    await settleUi(wrapper);

    expect(rt.queuedPrompts.value.map((q: any) => q.text)).toEqual([
      "already sent",
      "next up",
      "and then this",
    ]);
    // Only the prompt that actually reached the server replays as a resend.
    expect(rt.queuedPrompts.value.map((q: any) => q.restoredFromStorage === true)).toEqual([true, false, false]);
    wrapper.unmount();
  });

  it("adopts a pending prompt left by the previous sessionStorage layout", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    sessionStorage.setItem(
      "ads.pendingPrompt.default.main",
      JSON.stringify({ clientMessageId: "legacy-1", text: "written before the upgrade", createdAt: 1 }),
    );

    lastWs!.onOpen?.();
    await settleUi(wrapper);

    expect(rt.queuedPrompts.value.map((q: any) => q.text)).toEqual(["written before the upgrade"]);
    expect(sessionStorage.getItem("ads.pendingPrompt.default.main")).toBeNull();
    wrapper.unmount();
  });

  it("persists newly queued prompts so a reload does not drop them", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    rt.connected.value = false;
    rt.projectSessionId = "default";
    controller.enqueuePrompt("queued while offline", [], rt);
    await settleUi(wrapper);

    const stored = JSON.parse(String(localStorage.getItem("ads.outbox.default.main"))) as {
      queued: Array<{ text: string }>;
    };
    expect(stored.queued.map((entry) => entry.text)).toEqual(["queued while offline"]);
    wrapper.unmount();
  });

  it("reconstructs server-owned queue state from a bootstrap snapshot", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    lastWs!.onMessage?.({
      type: "prompt_queue_snapshot",
      entries: [{
        clientMessageId: "server-queued-1",
        text: "server-owned prompt",
        status: "queued",
        position: 1,
        attempts: 0,
        createdAt: Date.now(),
        updatedAt: Date.now(),
      }],
    });
    await settleUi(wrapper);

    expect(rt.queuedPrompts.value).toHaveLength(1);
    expect(rt.queuedPrompts.value[0]).toMatchObject({
      clientMessageId: "server-queued-1",
      deliveryStatus: "queued",
      queuePosition: 1,
      serverQueueTracked: true,
    });
    wrapper.unmount();
  });

  it("drops a restored card when resume history completes after the queue snapshot", async () => {
    const { wrapper, rt } = await mountReconnectHarness();
    const clientMessageId = "resume-completed-after-snapshot";
    rt.queuedPrompts.value = [{
      id: "restored-card",
      clientMessageId,
      text: "already completed",
      images: [],
      createdAt: 1,
      restoredFromStorage: true,
    }];
    seedOutboxPending("main", { clientMessageId, text: "already completed", createdAt: 1 });

    lastWs!.onMessage?.({
      type: "prompt_queue_snapshot",
      entries: [{
        clientMessageId,
        text: "already completed",
        status: "queued",
        position: 1,
        attempts: 0,
        createdAt: 1,
        updatedAt: 2,
      }],
    });
    await settleUi(wrapper);
    expect(rt.queuedPrompts.value).toHaveLength(1);

    rt.resumeReplacePending = true;
    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "already completed", kind: `client_message_id:${clientMessageId}`, ts: 1 },
        { role: "ai", text: "done", ts: 2 },
      ],
    });
    await settleUi(wrapper);

    expect(rt.queuedPrompts.value).toEqual([]);
    expect(JSON.parse(localStorage.getItem("ads.outbox.default.main") ?? "{}").consumed).toContain(clientMessageId);
    wrapper.unmount();
  });

  it("persists consumption before removing a queued-only restored card", async () => {
    const { wrapper, rt } = await mountReconnectHarness();
    lastWs!.onOpen?.();
    await settleUi(wrapper);
    const clientMessageId = "queued-only-consumed";
    rt.queuedPrompts.value = [{
      id: "restored-only",
      clientMessageId,
      text: "completed fixture",
      images: [],
      createdAt: 1,
      restoredFromStorage: true,
    }];
    await settleUi(wrapper);
    const before = JSON.parse(localStorage.getItem("ads.outbox.default.main") ?? "{}");
    expect(before.pending).toBeNull();
    expect(before.sent).toEqual([]);
    expect(before.queued.map((entry: { clientMessageId: string }) => entry.clientMessageId)).toContain(clientMessageId);

    rt.resumeReplacePending = true;
    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "completed fixture", kind: `client_message_id:${clientMessageId}`, ts: 1 },
        { role: "ai", text: "done", ts: 2 },
      ],
    });
    await settleUi(wrapper);
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(JSON.parse(localStorage.getItem("ads.outbox.default.main") ?? "{}").consumed).toContain(clientMessageId);
    wrapper.unmount();
  });

  const historySnapshotScenarios = OUTBOX_FORMATS.flatMap((format) =>
    HISTORY_SNAPSHOT_ORDERS.map((order) => [format, order] as const),
  );

  it.each(historySnapshotScenarios)(
    "keeps a completed prompt consumed for %s outbox with %s ordering",
    async (format, order) => {
      const clientMessageId = `history-snapshot-${format}-${order}`;
      const prompt = { clientMessageId, text: "completed fixture", createdAt: 1 };
      seedPromptOutboxFormat(format, prompt);

      const { wrapper, rt } = await mountReconnectHarness();
      lastWs!.onOpen?.();
      await settleUi(wrapper);
      expect(rt.queuedPrompts.value.map((entry) => entry.clientMessageId)).toContain(clientMessageId);

      rt.resumeReplacePending = true;
      const history = {
        type: "history",
        items: [
          { role: "user", text: prompt.text, kind: `client_message_id:${clientMessageId}`, ts: 1 },
          { role: "ai", text: "done", ts: 2 },
        ],
      };
      const snapshot = {
        type: "prompt_queue_snapshot",
        entries: [{
          clientMessageId,
          text: prompt.text,
          status: "queued",
          position: 1,
          attempts: 0,
          createdAt: 1,
          updatedAt: 2,
        }],
      };
      const messages = order === "history-before-snapshot" ? [history, snapshot] : [snapshot, history];
      for (const message of messages) {
        lastWs!.onMessage?.(message);
        await settleUi(wrapper);
      }

      expect(rt.queuedPrompts.value.map((entry) => entry.clientMessageId)).not.toContain(clientMessageId);
      const outbox = JSON.parse(localStorage.getItem("ads.outbox.default.main") ?? "{}");
      expect(outbox.consumed).toContain(clientMessageId);
      expect(outbox.pending).toBeNull();
      expect(outbox.sent).toEqual([]);
      expect(outbox.queued).toEqual([]);
      if (format === "legacy-session-storage") {
        expect(sessionStorage.getItem(legacyPendingPromptStorageKey("default", "main"))).toBeNull();
      }
      wrapper.unmount();
    },
  );

  it("reconciles an unacked prompt before preserving a fresh in-flight run", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.pendingAckClientMessageId = "pending-fresh";
    seedOutboxPending("main", { clientMessageId: "pending-fresh", text: "keep running", createdAt: Date.now(), agentId: "claude" });
    lastSentPromptPayload = null;

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    expect(rt.queuedPrompts.value).toHaveLength(1);

    lastWs!.onMessage?.({ type: "welcome", inFlight: true, contextMode: "fresh" });
    await settleUi(wrapper);

    expect(rt.awaitingBootstrapHistory).toBe(true);
    expect(lastSentPromptPayload).toBeNull();

    lastWs!.onMessage?.({
      type: "history",
      items: [
        {
          role: "user",
          text: "keep running",
          ts: 1,
          kind: "client_message_id:pending-fresh;prompt_meta:agent=claude,model=claude-opus-4-8,effort=max",
        },
      ],
    });
    await settleUi(wrapper);

    expect(rt.awaitingBootstrapHistory).toBe(false);
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(rt.pendingAckClientMessageId).toBeNull();
    expect(JSON.parse(localStorage.getItem("ads.outbox.default.main") ?? "{}").consumed).toContain("pending-fresh");
    expect(lastSentPromptPayload).toBeNull();
    expect(rt.busy.value).toBe(true);
    expect(rt.inputLocked.value).toBe(true);
    wrapper.unmount();
  });

  it("replays an unacked prompt when bootstrap history only has a user entry and backend is idle", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.pendingAckClientMessageId = "pending-user-only";
    seedOutboxPending("main", { clientMessageId: "pending-user-only", text: "continue this work", createdAt: Date.now(), agentId: "claude" });
    lastSentPromptPayload = null;

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    expect(rt.queuedPrompts.value).toHaveLength(1);

    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "fresh",
      bootstrapHistory: true,
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "history",
      items: [
        {
          role: "user",
          text: "continue this work",
          ts: 1,
          kind: "client_message_id:pending-user-only;prompt_meta:agent=claude",
        },
      ],
    });
    await settleUi(wrapper);

    expect(lastSentPromptPayload).toMatchObject({
      text: "continue this work",
      agentId: "claude",
      replay_incomplete: true,
    });
    expect(rt.pendingAckClientMessageId).toBe("pending-user-only");
    expect(rt.queuedPrompts.value).toEqual([]);
    wrapper.unmount();
  });

  it("reconciles completed fresh prompts from welcome metadata before resending", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.pendingAckClientMessageId = "pending-completed";
    seedOutboxPending("main", { clientMessageId: "pending-completed", text: "run tests", createdAt: Date.now(), agentId: "claude" });
    lastSentPromptPayload = null;

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    expect(rt.queuedPrompts.value).toHaveLength(1);

    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "fresh",
      bootstrapHistory: false,
      completedClientMessageIds: ["pending-completed"],
    });
    await settleUi(wrapper);

    expect(rt.awaitingBootstrapHistory).toBe(false);
    expect(rt.inputLocked.value).toBe(false);
    expect(lastSentPromptPayload).toBeNull();
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(rt.pendingAckClientMessageId).toBeNull();
    expect(JSON.parse(localStorage.getItem("ads.outbox.default.main") ?? "{}").consumed).toContain("pending-completed");
    expect(lastSentPromptPayload).toBeNull();
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.inputLocked.value).toBe(false);
    expect(rt.messages.value).toEqual([]);
    wrapper.unmount();
  });

  it("reconciles ignored bootstrap history before clearing the pending wait", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.ignoreNextHistory = true;
    rt.ignoreNextHistoryGeneration = 1;
    rt.laneGeneration = 2;
    rt.pendingAckClientMessageId = "pending-ignored";
    seedOutboxPending("main", { clientMessageId: "pending-ignored", text: "run ignored", createdAt: Date.now(), agentId: "claude" });
    lastSentPromptPayload = null;

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    lastWs!.onMessage?.({
      type: "welcome",
      laneGeneration: 2,
      inFlight: false,
      contextMode: "fresh",
      bootstrapHistory: true,
    });
    await settleUi(wrapper);

    expect(rt.awaitingBootstrapHistory).toBe(true);
    expect(rt.inputLocked.value).toBe(true);

    lastWs!.onMessage?.({
      type: "history",
      laneGeneration: 1,
      items: [
        {
          role: "user",
          text: "run ignored",
          ts: 1,
          kind: "client_message_id:pending-ignored;prompt_meta:agent=claude",
        },
        { role: "status", text: "request failed", ts: 2, kind: "error" },
      ],
    });
    await settleUi(wrapper);

    expect(rt.ignoreNextHistory).toBe(false);
    expect(rt.awaitingBootstrapHistory).toBe(false);
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(rt.pendingAckClientMessageId).toBeNull();
    expect(JSON.parse(localStorage.getItem("ads.outbox.default.main") ?? "{}").consumed).toContain("pending-ignored");
    expect(lastSentPromptPayload).toBeNull();
    expect(rt.inputLocked.value).toBe(false);
    wrapper.unmount();
  });

  it("preserves non-empty history from the current generation after a reset fence", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.laneGeneration = 2;
    rt.ignoreNextHistory = true;
    rt.ignoreNextHistoryGeneration = 1;

    lastWs!.onMessage?.({
      type: "history",
      laneGeneration: 2,
      items: [
        { role: "user", text: "recover this turn", ts: 1 },
        { role: "ai", text: "Recovered answer", ts: 2 },
      ],
    });
    await settleUi(wrapper);

    expect(rt.ignoreNextHistory).toBe(false);
    expect(rt.ignoreNextHistoryGeneration).toBeUndefined();
    expect(rt.messages.value.map((message: any) => message.content)).toEqual([
      "recover this turn",
      "Recovered answer",
    ]);
    wrapper.unmount();
  });

  it("preserves a pending replay when same-text history has a different client id", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.pendingAckClientMessageId = "pending-new";
    seedOutboxPending("main", { clientMessageId: "pending-new", text: "repeat", createdAt: Date.now(), agentId: "claude" });
    lastSentPromptPayload = null;
    await settleUi(wrapper);

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    expect(rt.queuedPrompts.value).toHaveLength(1);

    lastWs!.onMessage?.({ type: "welcome", inFlight: false, contextMode: "thread_resumed", threadId: "thread-1" });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "repeat", ts: 1, kind: "client_message_id:older" },
        { role: "ai", text: "old answer", ts: 2 },
      ],
    });
    await settleUi(wrapper);

    // "older" is not this prompt's id, so bootstrap history must not retire it.
    // The lane is idle, so the surviving prompt replays right away and is marked
    // as an incomplete-turn recovery rather than a fresh submission.
    expect(lastSentPromptPayload).toMatchObject({
      text: "repeat",
      agentId: "claude",
      replay_incomplete: true,
    });
    expect(sentPromptFrames.at(-1)?.clientMessageId).toBe("pending-new");
    expect(rt.pendingAckClientMessageId).toBe("pending-new");
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).not.toContain(PENDING_PROMPT_REPLAY_NOTICE);
    expect(rt.inputLocked.value).toBe(true);
    wrapper.unmount();
  });

  it("replays pending prompts after a reset welcome without waiting for history", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.pendingAckClientMessageId = "pending-reset";
    seedOutboxPending("main", { clientMessageId: "pending-reset", text: "run after reset", createdAt: Date.now(), agentId: "claude" });
    lastSentPromptPayload = null;
    await settleUi(wrapper);

    lastWs!.onOpen?.();
    await settleUi(wrapper);

    lastWs!.onMessage?.({ type: "welcome", reset: true, inFlight: false, contextMode: "thread_resumed", threadId: "thread-1" });
    await settleUi(wrapper);

    expect(lastSentPromptPayload).toMatchObject({
      text: "run after reset",
      agentId: "claude",
    });
    expect(rt.awaitingBootstrapHistory).toBe(false);
    expect(rt.queuedPrompts.value).toEqual([]);
    wrapper.unmount();
  });

  it("shows reconnect state outside history and clears it when bootstrap history arrives", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.messages.value = [{ id: "u1", role: "user", kind: "text", content: "Hello" }];
    await settleUi(wrapper);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).not.toContain(RECONNECT_BUSY_MESSAGE);
    expect(rt.laneStatus.value).toEqual({ kind: "progress", message: RECONNECT_BUSY_MESSAGE });
    expect(rt.inputLocked.value).toBe(true);

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({ type: "welcome", inFlight: false, contextMode: "thread_resumed", threadId: "thread-1" });
    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "Hello", ts: 1 },
        { role: "ai", text: "World", ts: 2 },
      ],
    });
    await settleUi(wrapper);

    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).toEqual(["Hello", "World"]);
    expect(rt.laneStatus.value).toBeNull();
    expect(rt.inputLocked.value).toBe(false);
    wrapper.unmount();
  });

  it("uses the pending-resend reconnect notice when an ack is still outstanding", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.pendingAckClientMessageId = "pending-x";
    rt.messages.value = [{ id: "u1", role: "user", kind: "text", content: "Hello" }];
    await settleUi(wrapper);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    const notices = rt.messages.value.map((m: any) => String(m.content ?? ""));
    expect(notices).not.toContain(RECONNECT_PENDING_RESEND_NOTICE);
    expect(notices).not.toContain(RECONNECT_BUSY_MESSAGE);
    expect(rt.laneStatus.value).toEqual({ kind: "progress", message: RECONNECT_PENDING_RESEND_NOTICE });
    expect(rt.inputLocked.value).toBe(true);
    wrapper.unmount();
  });

  it("drops the pending-resend reconnect notice when bootstrap history arrives", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.pendingAckClientMessageId = "pending-y";
    rt.messages.value = [{ id: "u1", role: "user", kind: "text", content: "Hello" }];
    await settleUi(wrapper);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).not.toContain(RECONNECT_PENDING_RESEND_NOTICE);
    expect(rt.laneStatus.value).toEqual({ kind: "progress", message: RECONNECT_PENDING_RESEND_NOTICE });

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({ type: "welcome", inFlight: false, contextMode: "fresh" });
    lastWs!.onMessage?.({
      type: "history",
      items: [{ role: "user", text: "Hello", ts: 1 }],
    });
    await settleUi(wrapper);

    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).toEqual(["Hello"]);
    expect(rt.laneStatus.value).toBeNull();
    expect(rt.inputLocked.value).toBe(false);
    wrapper.unmount();
  });

  it("applies reconnect bootstrap history while backend work is still in flight", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.messages.value = [
      { id: "u1", role: "user", kind: "text", content: "Run tests" },
      { id: "a1", role: "assistant", kind: "text", content: "partial", streaming: true },
    ];
    await settleUi(wrapper);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).not.toContain(RECONNECT_BUSY_MESSAGE);
    expect(rt.inputLocked.value).toBe(true);

    lastWs!.onMessage?.({ type: "welcome", inFlight: true, contextMode: "fresh" });
    lastWs!.onMessage?.({
      type: "history",
      items: [{ role: "user", text: "Run tests", ts: 1, kind: "client_message_id:prompt-1" }],
    });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(true);
    expect(rt.turnInFlight).toBe(true);
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).toEqual(["Run tests"]);
    expect(rt.inputLocked.value).toBe(false);
    expect(rt.laneStatus.value?.message).toBe("上一轮仍在执行，正在等待后端结果…");

    lastWs!.onMessage?.({
      type: "command",
      command: {
        id: "cmd-1",
        command: "npm test",
        outputDelta: "Tests are running\n",
      },
    });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(true);
    expect(rt.turnInFlight).toBe(true);
    expect(rt.inputLocked.value).toBe(false);
    expect(rt.laneStatus.value).toBeNull();

    lastWs!.onMessage?.({ type: "result", ok: true, output: "All tests passed", threadId: "thread-1" });
    await settleUi(wrapper);

    expect(rt.inputLocked.value).toBe(false);
    expect(rt.laneStatus.value).toBeNull();
    wrapper.unmount();
  });

  it("keeps server-reported in-flight state when history already contains an assistant result", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.inputLocked.value = true;
    rt.laneStatus.value = { kind: "progress", message: RECONNECT_BUSY_MESSAGE };

    lastWs!.onMessage?.({ type: "welcome", inFlight: true, contextMode: "fresh" });
    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "Run tests", ts: 1 },
        { role: "ai", text: "All tests passed", ts: 2 },
      ],
    });
    lastWs!.onMessage?.({ type: "status", kind: "status", message: "上一轮仍在执行，正在等待后端结果。" });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(true);
    expect(rt.turnInFlight).toBe(true);
    expect(rt.inputLocked.value).toBe(false);
    expect(rt.laneStatus.value).toEqual({ kind: "progress", message: "上一轮仍在执行，正在等待后端结果。" });
    expect(rt.messages.value.map((item: any) => item.content)).toEqual(["Run tests", "All tests passed"]);
    wrapper.unmount();
  });

  it("unlocks when a pending resume request is lost before an idle fresh reconnect", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    await controller.resumeTaskThread();
    await settleUi(wrapper);

    expect(rt.resumeReplacePending).toBe(true);
    expect(rt.inputLocked.value).toBe(true);

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);
    lastWs!.onOpen?.();
    lastWs!.onMessage?.({ type: "welcome", inFlight: false, contextMode: "fresh" });
    await settleUi(wrapper);

    expect(rt.resumeReplacePending).toBe(false);
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.inputLocked.value).toBe(false);
    expect(rt.laneStatus.value).toEqual({ kind: "error", message: "恢复请求未确认，请重试。" });
    wrapper.unmount();
  });

  it("queues composer input while restoring context and sends it after history arrives", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    await settleUi(wrapper);
    await controller.resumeTaskThread();
    await settleUi(wrapper);

    expect(rt.inputLocked.value).toBe(true);
    expect(rt.laneStatus.value).toEqual({ kind: "progress", message: "正在恢复上下文…" });

    controller.sendMainPrompt("queue during restore");
    expect(rt.queuedPrompts.value.map((prompt: any) => prompt.text)).toEqual(["queue during restore"]);

    lastWs!.onMessage?.({
      type: "history",
      contextMode: "thread_resumed",
      threadId: "thread-restored",
      items: [
        { role: "user", text: "previous question", ts: 1 },
        { role: "ai", text: "previous answer", ts: 2 },
      ],
    });
    await settleUi(wrapper);

    await vi.waitFor(() => {
      expect(lastSentPromptPayload).toMatchObject({ text: "queue during restore" });
    });
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(rt.messages.value.map((item: any) => item.content)).toContain("previous question");
    expect(rt.messages.value.map((item: any) => item.content)).toContain("previous answer");
    wrapper.unmount();
  });

  it("reconnects when the bootstrap history frame never arrives", async () => {
    vi.useFakeTimers();
    try {
      const { wrapper, rt } = await mountReconnectHarness();
      rt.queuedPrompts.value = [
        { id: "queued-1", clientMessageId: "queued-1", text: "send after timeout", images: [], createdAt: 1 },
      ];

      lastWs!.onOpen?.();
      lastWs!.onMessage?.({ type: "welcome", inFlight: false, contextMode: "thread_resumed", threadId: "thread-1" });
      await settleUi(wrapper);

      expect(rt.awaitingBootstrapHistory).toBe(true);
      expect(rt.inputLocked.value).toBe(true);

      await vi.advanceTimersByTimeAsync(5000);
      await settleUi(wrapper);

      expect(rt.awaitingBootstrapHistory).toBe(true);
      expect(rt.inputLocked.value).toBe(true);
      expect(rt.connected.value).toBe(false);
      expect(rt.transcriptAuthoritative.value).toBe(false);
      expect(lastSentPromptPayload).toBeNull();
      wrapper.unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([
    [4401, "", "Unauthorized"],
    [4403, "forbidden", "Forbidden: forbidden"],
    [4409, "", "Max clients reached (increase ADS_WEB_MAX_CLIENTS)"],
  ] as const)("clears busy and reconnect notice for terminal close code %s", async (code, reason, expectedError) => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.messages.value = [{ id: "u1", role: "user", kind: "text", content: "Hello" }];
    await settleUi(wrapper);

    lastWs!.onClose?.({ code, reason });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.wsError.value).toBe(expectedError);
    expect(rt.connectionError.value).toBe(expectedError);
    expect(rt.reconnectAttempts).toBe(0);
    expect(rt.reconnectTimer).toBeNull();
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).not.toContain(RECONNECT_BUSY_MESSAGE);
    expect(rt.inputLocked.value).toBe(false);
    expect(rt.laneStatus.value).toBeNull();
    wrapper.unmount();
  });

  it("removes a reconnect notice and timer when a terminal close follows ws error", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.busy.value = true;
    rt.turnInFlight = true;
    rt.messages.value = [{ id: "u1", role: "user", kind: "text", content: "Hello" }];
    await settleUi(wrapper);

    lastWs!.onError?.();
    await settleUi(wrapper);

    expect(rt.reconnectTimer).not.toBeNull();
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).not.toContain(RECONNECT_BUSY_MESSAGE);
    expect(rt.laneStatus.value).toEqual({ kind: "progress", message: RECONNECT_BUSY_MESSAGE });

    lastWs!.onClose?.({ code: 4401, reason: "unauthorized" });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.reconnectTimer).toBeNull();
    expect(rt.wsError.value).toBe("Unauthorized");
    expect(rt.messages.value.map((m: any) => String(m.content ?? ""))).not.toContain(RECONNECT_BUSY_MESSAGE);
    expect(rt.inputLocked.value).toBe(false);
    expect(rt.laneStatus.value).toBeNull();
    wrapper.unmount();
  });

  it("preserves stale local chat continuity when welcome reports a fresh context with no thread", async () => {
    vi.spyOn(console, "info").mockImplementation(() => {});
    const { wrapper, rt } = await mountReconnectHarness();

    rt.messages.value = [
      { id: "u1", role: "user", kind: "text", content: "Old question" },
      { id: "a1", role: "assistant", kind: "text", content: "Old answer" },
    ];
    rt.activeThreadId.value = "thread-stale";
    await settleUi(wrapper);

    lastWs!.onMessage?.({ type: "welcome", inFlight: false, threadId: null, contextMode: "fresh" });
    await settleUi(wrapper);

    expect(rt.activeThreadId.value).toBeNull();
    const contents = rt.messages.value.map((m: any) => String(m.content ?? ""));
    expect(contents).toEqual(["Old question", "Old answer"]);
    wrapper.unmount();
  });

  it("preserves local history when fresh welcome includes an unexpected thread id", async () => {
    vi.spyOn(console, "info").mockImplementation(() => {});
    const { wrapper, rt } = await mountReconnectHarness();

    rt.messages.value = [
      { id: "u1", role: "user", kind: "text", content: "Old question" },
      { id: "a1", role: "assistant", kind: "text", content: "Old answer" },
    ];
    rt.activeThreadId.value = "thread-stale";
    await settleUi(wrapper);

    lastWs!.onMessage?.({ type: "welcome", inFlight: false, threadId: "thread-unexpected", contextMode: "fresh" });
    await settleUi(wrapper);

    expect(rt.activeThreadId.value).toBeNull();
    const contents = rt.messages.value.map((m: any) => String(m.content ?? ""));
    expect(contents).toEqual(["Old question", "Old answer"]);
    wrapper.unmount();
  });

  it("clears messages and records a thread_reset reason when receiving thread_reset", async () => {
    const info = vi.spyOn(console, "info").mockImplementation(() => {});
    const { wrapper, rt } = await mountReconnectHarness();

    rt.messages.value = [
      { id: "u1", role: "user", kind: "text", content: "Hello" },
      { id: "a1", role: "assistant", kind: "text", content: "World" },
    ];
    rt.activeThreadId.value = "thread-1";
    await settleUi(wrapper);

    lastWs!.onMessage?.({ type: "thread_reset" });
    await settleUi(wrapper);

    const contents = rt.messages.value.map((m: any) => m.content);
    expect(contents.join("\n")).not.toContain("Hello");
    expect(contents.join("\n")).not.toContain("World");
    expect(rt.awaitingBootstrapHistory).toBe(false);
    expect(info).toHaveBeenCalled();
    const args = info.mock.calls.map((c) => c[1]).filter(Boolean);
    expect(args.some((payload: any) => payload?.reason === "thread_reset")).toBe(true);
    wrapper.unmount();
  });

  it("suppresses the clear_history result bubble after user reset", async () => {
    const info = vi.spyOn(console, "info").mockImplementation(() => {});
    const { wrapper, controller, rt } = await mountReconnectHarness();

    rt.messages.value = [
      { id: "u1", role: "user", kind: "text", content: "Hello" },
      { id: "a1", role: "assistant", kind: "text", content: "World" },
    ];
    await settleUi(wrapper);

    controller.clearActiveChat();
    await settleUi(wrapper);

    lastWs!.onMessage?.({ type: "result", ok: true, output: "ignored", kind: "clear_history" });
    await settleUi(wrapper);

    expect(rt.messages.value).toHaveLength(0);
    expect(info).toHaveBeenCalled();
    wrapper.unmount();
  });

  it("clears pending replay state when the user resets the active chat", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    seedPendingReplayState(rt, "main", "main-ack");
    rt.laneStatus.value = { kind: "error", message: "stale error" };
    await settleUi(wrapper);

    controller.clearActiveChat();
    await settleUi(wrapper);

    expect(rt.pendingAckClientMessageId).toBeNull();
    expect(rt.queuedPrompts.value).toEqual([]);
    expect(rt.laneStatus.value).toBeNull();
    expect(localStorage.getItem("ads.outbox.default.main")).toBeNull();
    expect(lastWs).toBeTruthy();
    expect(lastWs!.clearHistory).toHaveBeenCalledTimes(1);
    expect(lastWs!.clearHistory).toHaveBeenCalledWith({ scope: "lane", sourceChatSessionId: "main" });
    wrapper.unmount();
  });

  it("clears pending replay state for acopilot reset flows", async () => {
    const { wrapper, controller } = await mountReconnectHarness();
    const acopilotRt = controller.getAcopilotRuntime("default");

    seedPendingReplayState(acopilotRt, "acopilot", "acopilot-ack");
    acopilotRt.ignoreNextHistory = true;
    acopilotRt.ignoreNextHistoryGeneration = 1;
    controller.clearAcopilotChat();
    await settleUi(wrapper);

    expect(acopilotRt.pendingAckClientMessageId).toBeNull();
    expect(acopilotRt.queuedPrompts.value).toEqual([]);
    expect(acopilotRt.ignoreNextHistory).toBe(false);
    expect(acopilotRt.ignoreNextHistoryGeneration).toBeUndefined();

    acopilotRt.ignoreNextHistory = true;
    acopilotRt.ignoreNextHistoryGeneration = 2;
    controller.startNewAcopilotSession();
    await settleUi(wrapper);

    expect(acopilotRt.ignoreNextHistory).toBe(false);
    expect(acopilotRt.ignoreNextHistoryGeneration).toBeUndefined();
    expect(localStorage.getItem("ads.outbox.default.acopilot")).toBeNull();
    wrapper.unmount();
  });

  it("clears a stale history fence when a new prompt is queued", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();

    rt.ignoreNextHistory = true;
    rt.ignoreNextHistoryGeneration = 1;
    controller.enqueuePrompt("new prompt", [], rt);
    await settleUi(wrapper);

    expect(rt.ignoreNextHistory).toBe(false);
    expect(rt.ignoreNextHistoryGeneration).toBeUndefined();
    wrapper.unmount();
  });

  it("preserves server terminal assistant answer and user message during history reconciliation without exact LCS alignment", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.messages.value = [
      { id: "u-1", role: "user", kind: "text", content: "Analyze deadlock issue", ts: 1000 },
      {
        id: "a-stream-1",
        role: "assistant",
        kind: "text",
        content: `Checking lock tree in memory...\n\n${STREAM_DISCONNECT_NOTICE}`,
        streaming: false,
        ts: 1050,
      },
    ];
    rt.busy.value = true;
    rt.turnInFlight = true;

    lastWs!.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper);

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "Analyze deadlock issue", ts: 1000, kind: "client_message_id:u-1" },
        { role: "ai", text: "The deadlock was resolved by fixing lock order.", ts: 2000 },
      ],
    });
    await settleUi(wrapper);

    const contents = rt.messages.value.map((m) => m.content);
    expect(contents).toContain("Analyze deadlock issue");
    expect(contents).toContain("The deadlock was resolved by fixing lock order.");
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.inputLocked.value).toBe(false);
    wrapper.unmount();
  });

  it("preserves server terminal assistant answer and optimistic user message when history has zero LCS overlap", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.messages.value = [
      { id: "u-local-pending", role: "user", kind: "text", content: "Offline prompt not on server", ts: 3000 },
      {
        id: "a-local-stream",
        role: "assistant",
        kind: "text",
        content: `Starting offline task...\n\n${STREAM_DISCONNECT_NOTICE}`,
        streaming: false,
        ts: 3050,
      },
    ];

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "Prior server query", ts: 1000 },
        { role: "ai", text: "Server terminal assistant reply for prior query", ts: 2000 },
      ],
    });
    await settleUi(wrapper);

    const contents = rt.messages.value.map((m) => m.content);
    expect(contents).toContain("Server terminal assistant reply for prior query");
    expect(contents).toContain("Offline prompt not on server");
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    wrapper.unmount();
  });

  it("does not make runtime busy or hide final assistant answer when older delta_snapshot replays after terminal result", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    rt.messages.value = [
      { id: "u-1", role: "user", kind: "text", content: "Generate report", ts: 1000 },
    ];
    rt.busy.value = true;
    rt.turnInFlight = true;

    lastWs!.onMessage?.({
      type: "result",
      ok: true,
      output: "Final completed report answer.",
      threadId: "thread-1",
    });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.messages.value.some((m) => m.role === "assistant" && m.content === "Final completed report answer.")).toBe(true);

    lastWs!.onMessage?.({
      type: "delta_snapshot",
      text: "Generating partial report...",
      revision: 1,
    });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.inputLocked.value).toBe(false);

    const assistantMessages = rt.messages.value.filter((m) => m.role === "assistant");
    expect(assistantMessages.some((m) => m.content === "Final completed report answer.")).toBe(true);
    expect(assistantMessages.some((m) => m.streaming === true)).toBe(false);
    wrapper.unmount();
  });

  it("ignores a late in-flight replay after a terminal result but accepts a newer turn", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    lastWs!.onMessage?.({
      type: "result",
      ok: true,
      output: "Final answer",
      seq: 10,
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({ type: "in_flight", inFlight: true, seq: 9 });
    await settleUi(wrapper);
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);

    lastWs!.onMessage?.({ type: "in_flight", inFlight: true, seq: 11 });
    await settleUi(wrapper);
    expect(rt.busy.value).toBe(true);
    expect(rt.turnInFlight).toBe(true);
    wrapper.unmount();
  });

  it("does not make runtime busy or hide final assistant answer when older bootstrap delta_snapshot replays after terminal history", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
      bootstrapHistory: true,
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "Check disk usage", ts: 1000 },
        { role: "ai", text: "Disk usage is currently at 42%.", ts: 2000 },
      ],
    });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.messages.value.some((m) => m.role === "assistant" && m.content === "Disk usage is currently at 42%.")).toBe(true);

    lastWs!.onMessage?.({
      type: "delta_snapshot",
      text: "Checking filesystem...",
      revision: 1,
      bootstrap: true,
    });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.inputLocked.value).toBe(false);

    const assistantMessages = rt.messages.value.filter((m) => m.role === "assistant");
    expect(assistantMessages.some((m) => m.content === "Disk usage is currently at 42%.")).toBe(true);
    expect(assistantMessages.some((m) => m.streaming === true)).toBe(false);
    wrapper.unmount();
  });

  it("recognizes assistant-role history and ignores a late thought frame after the terminal answer", async () => {
    const { wrapper, rt } = await mountReconnectHarness();

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-1",
      bootstrapHistory: true,
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "Check the service", ts: 1000, kind: "client_message_id:msg123" },
        { role: "assistant", text: "The service is healthy.", ts: 2000 },
      ],
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({ type: "thought", seq: 1, text: "old provider reasoning" });
    await settleUi(wrapper);

    expect(rt.messages.value.map((message) => message.content)).toContain("The service is healthy.");
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.inputLocked.value).toBe(false);
    wrapper.unmount();
  });

  it("preserves worker and advisor lane isolation during reconnect and catch-up replay", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();
    const acopilotRt = controller.getAcopilotRuntime("default");

    rt.messages.value = [
      { id: "w-u", role: "user", kind: "text", content: "Worker prompt" },
      {
        id: "w-a-stream",
        role: "assistant",
        kind: "text",
        content: `Worker partial stream...\n\n${STREAM_DISCONNECT_NOTICE}`,
        streaming: false,
      },
    ];
    rt.busy.value = true;
    rt.turnInFlight = true;

    acopilotRt.messages.value = [
      { id: "p-u", role: "user", kind: "text", content: "Advisor goal" },
      { id: "p-a", role: "assistant", kind: "text", content: "Advisor plan step 1", streaming: true },
    ];
    acopilotRt.busy.value = true;
    acopilotRt.turnInFlight = true;

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-worker",
    });
    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "Worker prompt", ts: 1000 },
        { role: "ai", text: "Worker final answer", ts: 2000 },
      ],
    });
    await settleUi(wrapper);

    expect(rt.messages.value.map((m) => m.content)).toContain("Worker final answer");
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);

    expect(acopilotRt.messages.value.map((m) => m.content)).toEqual(["Advisor goal", "Advisor plan step 1"]);
    expect(acopilotRt.busy.value).toBe(true);
    expect(acopilotRt.turnInFlight).toBe(true);

    wrapper.unmount();
  });

  it("preserves worker and advisor lane isolation during reconnect and catch-up delta_snapshot replay", async () => {
    const { wrapper, controller, rt } = await mountReconnectHarness();
    const acopilotRt = controller.getAcopilotRuntime("default");

    rt.messages.value = [
      { id: "w-u", role: "user", kind: "text", content: "Worker prompt" },
      {
        id: "w-a-stream",
        role: "assistant",
        kind: "text",
        content: `Worker partial stream...\n\n${STREAM_DISCONNECT_NOTICE}`,
        streaming: false,
      },
    ];
    rt.busy.value = true;
    rt.turnInFlight = true;

    acopilotRt.messages.value = [
      { id: "p-u", role: "user", kind: "text", content: "Advisor goal" },
      { id: "p-a", role: "assistant", kind: "text", content: "Advisor plan step 1", streaming: true },
    ];
    acopilotRt.busy.value = true;
    acopilotRt.turnInFlight = true;

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      contextMode: "thread_resumed",
      threadId: "thread-worker",
    });
    lastWs!.onMessage?.({
      type: "history",
      items: [
        { role: "user", text: "Worker prompt", ts: 1000 },
        { role: "ai", text: "Worker final answer", ts: 2000 },
      ],
    });
    await settleUi(wrapper);

    lastWs!.onMessage?.({
      type: "delta_snapshot",
      text: "Old worker snapshot",
      revision: 1,
    });
    await settleUi(wrapper);

    expect(rt.messages.value.map((m) => m.content)).toContain("Worker final answer");
    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);

    expect(acopilotRt.messages.value.map((m) => m.content)).toEqual(["Advisor goal", "Advisor plan step 1"]);
    expect(acopilotRt.busy.value).toBe(true);
    expect(acopilotRt.turnInFlight).toBe(true);

    wrapper.unmount();
  });

  it("reconciles stuck working state and drops stale deferred delta_snapshot and waiting status when prompt_queue completes after snapshot welcome", async () => {
    const { wrapper, rt } = await mountReconnectHarness();
    const startMs = 1_700_000_900_000;
    const endMs = startMs + 4_500;

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: true,
      historyMode: "snapshot",
      bootstrapHistory: true,
      latestSeq: 50,
      laneGeneration: 1,
      serverNowMs: endMs,
    });
    lastWs!.onMessage?.({
      type: "history",
      laneGeneration: 1,
      items: [
        {
          role: "user",
          text: "agy task",
          ts: startMs - 500,
          kind: "client_message_id:turn-snap-race;prompt_meta:agent=agy",
        },
        { role: "ai", text: "Final agy reply", ts: endMs },
      ],
    });
    lastWs!.onMessage?.({
      type: "delta_snapshot",
      bootstrap: true,
      afterSeq: 49,
      snapshotSeq: 49,
      text: "Partial agy stream...",
      revision: 1,
      active: true,
    });
    lastWs!.onMessage?.({
      type: "status",
      kind: "status",
      message: "上一轮仍在执行，正在等待后端结果。",
      bootstrap: true,
      afterSeq: 50,
    });
    lastWs!.onMessage?.({
      type: "prompt_queue_snapshot",
      entries: [
        {
          clientMessageId: "turn-snap-race",
          status: "running",
          laneGeneration: 1,
          startedAt: startMs,
        },
      ],
    });
    lastWs!.onMessage?.({
      type: "prompt_queue",
      seq: 51,
      entry: {
        clientMessageId: "turn-snap-race",
        status: "completed",
        laneGeneration: 1,
        startedAt: startMs,
        completedAt: endMs,
      },
      entries: [],
    });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(false);
    expect(rt.turnInFlight).toBe(false);
    expect(rt.laneStatus.value).toBeNull();
    expect(rt.messages.value.map((m) => m.content)).toContain("Final agy reply");
    expect(rt.messages.value.map((m) => m.content)).not.toContain("Partial agy stream...");
    expect(rt.messages.value.find((m) => m.id === "turn-snap-race")?.turnTiming).toEqual({
      startedAt: startMs,
      completedAt: endMs,
      elapsedMs: 4_500,
      status: "completed",
    });

    // Even an untagged waiting status frame arriving after completion must not resurrect the banner.
    lastWs!.onMessage?.({
      type: "status",
      kind: "status",
      message: "上一轮仍在执行，正在等待后端结果。",
    });
    await settleUi(wrapper);
    expect(rt.laneStatus.value).toBeNull();

    wrapper.unmount();
  });

  it("applies bootstrap prompt_queue_snapshot before post-bootstrap sequenced frames so an idle-to-busy burst is not clobbered", async () => {
    const { wrapper, rt } = await mountReconnectHarness();
    const startMs = 1_700_000_950_000;

    lastWs!.onOpen?.();
    lastWs!.onMessage?.({
      type: "welcome",
      inFlight: false,
      historyMode: "snapshot",
      bootstrapHistory: true,
      latestSeq: 50,
      laneGeneration: 1,
      serverNowMs: startMs,
    });
    lastWs!.onMessage?.({
      type: "history",
      laneGeneration: 1,
      items: [
        { role: "user", text: "previous prompt", ts: startMs - 5_000 },
        { role: "ai", text: "previous reply", ts: startMs - 4_000 },
      ],
    });
    lastWs!.onMessage?.({
      type: "prompt_queue_snapshot",
      entries: [],
    });
    // Another client starts a new turn right as bootstrap flushes, so sequenced live frames
    // arrive in the same burst before the snapshot catch-up microtask executes.
    lastWs!.onMessage?.({
      type: "prompt_queue",
      seq: 51,
      entry: {
        clientMessageId: "turn-new-51",
        status: "running",
        laneGeneration: 1,
        startedAt: startMs,
      },
      entries: [
        {
          clientMessageId: "turn-new-51",
          status: "running",
          laneGeneration: 1,
          startedAt: startMs,
        },
      ],
    });
    lastWs!.onMessage?.({
      type: "user",
      seq: 52,
      clientMessageId: "turn-new-51",
      text: "fresh prompt from another tab",
      ts: startMs,
    });
    lastWs!.onMessage?.({
      type: "in_flight",
      seq: 53,
      inFlight: true,
      clientMessageId: "turn-new-51",
      startedAt: startMs,
    });
    await settleUi(wrapper);

    expect(rt.busy.value).toBe(true);
    expect(rt.turnInFlight).toBe(true);
    expect(rt.laneStatus.value?.kind).toBe("progress");
    expect(rt.messages.value.find((m) => m.id === "turn-new-51")?.turnTiming).toEqual({
      startedAt: startMs,
      status: "running",
    });

    wrapper.unmount();
  });
});
