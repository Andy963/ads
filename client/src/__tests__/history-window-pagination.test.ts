import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";
import { nextTick, ref } from "vue";

import MainChatMessageList from "../components/MainChatMessageList.vue";
import { createProjectRuntime } from "../app/projectRuntime";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import { createTranscriptCache, readCachedTranscript, transcriptCacheKey } from "../app/transcriptCache";
import type { ChatItem, ProjectRuntime } from "../app/controllerTypes";
import type { ChatMessage } from "../components/mainChat/types";

function makeHandler(rt: ProjectRuntime) {
  let seq = 0;
  const applyResumeHistory = (
    serverHistory: ChatItem[],
    targetRt = rt,
    options?: { authoritative?: boolean },
  ) => {
    targetRt.messages.value = options?.authoritative ? serverHistory : [...serverHistory];
  };
  return createWsMessageHandler({
    projects: ref([]),
    pid: "p1",
    rt,
    preferenceLane: "acopilot",
    wsInstance: { send: vi.fn() },
    maxTurnCommands: 64,
    randomId: (prefix) => `${prefix}-${++seq}`,
    updateProject: vi.fn(),
    applyResumeHistory,
    cancelPendingResume: vi.fn(),
    clearPendingPrompt: vi.fn(),
    markPromptConsumed: vi.fn(),
    markPromptCancelled: vi.fn(),
    markPromptRetired: vi.fn(),
    applyPromptReconciliation: vi.fn(),
    dismissPromptByClientMessageId: vi.fn(),
    removeQueuedPrompt: vi.fn(),
    clearStepLive: vi.fn(),
    commandKeyForWsEvent: () => null,
    finalizeAssistant: vi.fn(),
    finalizeCommandBlock: vi.fn(),
    flushQueuedPrompts: vi.fn(),
    enqueuePrompt: vi.fn(),
    ingestCommand: vi.fn(),
    ingestCommandActivity: vi.fn(),
    ingestExploredActivity: vi.fn(),
    pushMessageBeforeLive: vi.fn(),
    threadReset: vi.fn(),
    upsertExecuteBlock: vi.fn(),
    upsertLiveActivity: vi.fn(),
    upsertStreamingDelta: vi.fn(),
  });
}

describe("windowed history bootstrap and on-demand pagination", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    localStorage.clear();
  });

  it("uses stable rowId fallback keys, prepends older pages without duplicates, guards stale responses, and persists pagination cursor in transcriptCache", () => {
    const cache = createTranscriptCache();
    cache.setOwner("user-1");
    const scope = {
      projectId: "p1",
      sessionId: "sess-1",
      chatSessionId: "acopilot",
      workspace: "/repo",
      lane: "acopilot" as const,
    };

    const rt = createProjectRuntime({ maxLiveActivitySteps: 5 });
    rt.laneGeneration = 3;
    rt.transcriptCursor = 42;
    rt.transcriptReady = true;
    cache.attach(rt, scope);
    rt.laneGeneration = 3;
    rt.transcriptCursor = 42;
    rt.transcriptReady = true;

    const handleMessage = makeHandler(rt);

    // 1. Initial windowed history frame carries row IDs and pagination cursor.
    handleMessage({
      type: "history",
      authoritative: true,
      laneGeneration: 3,
      hasMore: true,
      beforeId: 101,
      items: [
        { id: 101, role: "user", text: "Recent question", ts: 1001 },
        { id: 102, role: "ai", text: "Recent answer", ts: 1002 },
      ],
    });

    expect(rt.messages.value.map((m) => m.id)).toEqual(["h-u-r101", "h-a-r102"]);
    expect(rt.hasOlderHistory?.value).toBe(true);
    expect(rt.olderHistoryBeforeId).toBe(101);

    // 2. Persist to transcriptCache and restore into a fresh runtime (simulating warm afterSeq reload).
    cache.flush();
    const key = transcriptCacheKey("user-1", scope);
    const saved = readCachedTranscript(key);
    expect(saved?.hasOlderHistory).toBe(true);
    expect(saved?.olderHistoryBeforeId).toBe(101);

    const restoredRt = createProjectRuntime({ maxLiveActivitySteps: 5 });
    cache.attach(restoredRt, scope);
    expect(restoredRt.hasOlderHistory?.value).toBe(true);
    expect(restoredRt.olderHistoryBeforeId).toBe(101);
    expect(restoredRt.messages.value.map((m) => m.id)).toEqual(["h-u-r101", "h-a-r102"]);

    // 3. Stale requestId or mismatched laneGeneration responses are ignored.
    const restoredHandler = makeHandler(restoredRt);
    restoredRt.olderHistoryRequestId = "hp-1";
    restoredRt.loadingOlderHistory!.value = true;

    restoredHandler({
      type: "history_page_result",
      requestId: "hp-stale",
      laneGeneration: 3,
      hasMore: false,
      beforeId: null,
      items: [{ id: 50, role: "user", text: "Wrong request", ts: 500 }],
    });
    expect(restoredRt.loadingOlderHistory?.value).toBe(true);
    expect(restoredRt.messages.value).toHaveLength(2);

    restoredHandler({
      type: "history_page_result",
      requestId: "hp-1",
      laneGeneration: 2,
      hasMore: false,
      beforeId: null,
      items: [{ id: 50, role: "user", text: "Old generation", ts: 500 }],
    });
    expect(restoredRt.loadingOlderHistory?.value).toBe(true);
    expect(restoredRt.messages.value).toHaveLength(2);

    // 4. Error response stops loading while keeping cursor for retry.
    restoredHandler({
      type: "history_page_result",
      requestId: "hp-1",
      laneGeneration: 3,
      hasMore: false,
      beforeId: null,
      items: [],
      error: "temporary db busy",
    });
    expect(restoredRt.loadingOlderHistory?.value).toBe(false);
    expect(restoredRt.olderHistoryRequestId).toBeNull();
    expect(restoredRt.hasOlderHistory?.value).toBe(true);
    expect(restoredRt.olderHistoryBeforeId).toBe(101);

    // 5. Valid history_page_result prepends non-duplicate older entries with unique r<id> keys.
    restoredRt.olderHistoryRequestId = "hp-2";
    restoredRt.loadingOlderHistory!.value = true;
    restoredHandler({
      type: "history_page_result",
      requestId: "hp-2",
      laneGeneration: 3,
      hasMore: false,
      beforeId: null,
      items: [
        { id: 99, role: "user", text: "Older question", ts: 999 },
        { id: 100, role: "ai", text: "Older answer", ts: 1000 },
        { id: 101, role: "user", text: "Duplicate overlap", ts: 1001 },
      ],
    });
    expect(restoredRt.loadingOlderHistory?.value).toBe(false);
    expect(restoredRt.hasOlderHistory?.value).toBe(false);
    expect(restoredRt.olderHistoryBeforeId).toBeNull();
    expect(restoredRt.messages.value.map((m) => m.id)).toEqual([
      "h-u-r99",
      "h-a-r100",
      "h-u-r101",
      "h-a-r102",
    ]);

    cache.dispose();
  });

  it("MainChatMessageList emits loadOlderHistory at loadedStart=0 and reveals prepended remote rows cleanly", async () => {
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      cb(0);
      return 0;
    });

    const makeMessages = (start: number, count: number): ChatMessage[] =>
      Array.from({ length: count }, (_, idx) => {
        const idNum = start + idx;
        return {
          id: `h-a-r${idNum}`,
          role: idx % 2 === 0 ? "user" : "assistant",
          kind: "text",
          content: `msg ${idNum}`,
          ts: idNum,
        };
      });

    const initial = makeMessages(101, 30);
    const messagesRef = ref<ChatMessage[]>(initial);
    const hasOlderHistoryRef = ref(true);
    const loadingOlderHistoryRef = ref(false);
    const wrapper = mount({
      components: { MainChatMessageList },
      setup() {
        const listRef = ref<{ loadEarlierMessages: () => Promise<void> } | null>(null);
        const onLoadOlderHistory = () => {
          loadingOlderHistoryRef.value = true;
        };
        return {
          listRef,
          messagesRef,
          hasOlderHistoryRef,
          loadingOlderHistoryRef,
          onLoadOlderHistory,
        };
      },
      template: `
        <MainChatMessageList
          ref="listRef"
          :messages="messagesRef"
          :copied-message-id="null"
          :format-message-ts="() => ''"
          :live-step-expanded="false"
          :live-step-has-overflow="false"
          :live-step-can-toggle-expanded="false"
          :live-step-outline-items="[]"
          :live-step-outline-hidden-count="0"
          :live-step-collapsed-trivial-outline="false"
          :has-older-history="hasOlderHistoryRef"
          :loading-older-history="loadingOlderHistoryRef"
          @load-older-history="onLoadOlderHistory"
        />
      `,
    });

    const listWrapper = wrapper.getComponent(MainChatMessageList);
    expect(wrapper.findAll(".msg")).toHaveLength(30);
    expect(wrapper.find('[data-testid="load-earlier-sentinel"]').exists()).toBe(true);
    const anchorEl = wrapper.get('.msg[data-id="h-a-r101"]').element;

    await (listWrapper.vm as unknown as { loadEarlierMessages: () => Promise<void> }).loadEarlierMessages();
    expect(listWrapper.emitted("beforeHistoryPrepend")).toHaveLength(1);
    expect(listWrapper.emitted("loadOlderHistory")).toHaveLength(1);
    expect(wrapper.find('[data-testid="load-earlier-loading"]').exists()).toBe(true);

    // Server replies with 40 older messages; MainChatMessageList reveals 20 immediately while
    // buffering the remaining 20 locally and preserving the anchor DOM element.
    const older = makeMessages(61, 40);
    messagesRef.value = [...older, ...initial];
    hasOlderHistoryRef.value = false;
    loadingOlderHistoryRef.value = false;
    await nextTick();

    expect(wrapper.findAll(".msg")).toHaveLength(50);
    expect(wrapper.findAll(".msg")[0]?.attributes("data-id")).toBe("h-a-r81");
    expect(wrapper.get('.msg[data-id="h-a-r101"]').element).toBe(anchorEl);
    expect(wrapper.find('[data-testid="load-earlier-loading"]').exists()).toBe(false);
    // 20 buffered older items remain locally, so sentinel stays mounted for next scroll-up.
    expect(wrapper.find('[data-testid="load-earlier-sentinel"]').exists()).toBe(true);

    wrapper.unmount();
  });
});
