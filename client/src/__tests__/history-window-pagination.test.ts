import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";
import { nextTick, ref } from "vue";

import MainChat from "../components/MainChat.vue";
import MainChatMessageList from "../components/MainChatMessageList.vue";
import { createAppContext } from "../app/controller";
import { createChatActions } from "../app/chat";
import { createLaneActions } from "../app/laneActions";
import { createProjectRuntime } from "../app/projectRuntime";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import { createWebSocketActions } from "../app/projectsWs/webSocketActions";
import { createTranscriptCache, readCachedTranscript, transcriptCacheKey } from "../app/transcriptCache";
import type { ChatItem, ProjectRuntime } from "../app/controllerTypes";
import type { ChatMessage } from "../components/mainChat/types";

const TEST_MOUNT_OPTIONS = {
  global: {
    stubs: {
      MarkdownContent: true,
      ChatFilePreviewModal: true,
    },
  },
};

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

    // 3. Unsolicited, boolean-beforeId, stale requestId, or mismatched laneGeneration responses are ignored.
    const restoredHandler = makeHandler(restoredRt);

    // Unsolicited history_page_result (no active requestId) must be dropped.
    restoredHandler({
      type: "history_page_result",
      laneGeneration: 3,
      hasMore: false,
      beforeId: null,
      items: [{ id: 50, role: "user", text: "Unsolicited", ts: 500 }],
    });
    expect(restoredRt.messages.value).toHaveLength(2);
    expect(restoredRt.hasOlderHistory?.value).toBe(true);

    // Boolean beforeId must not coerce to 1.
    const boolRt = createProjectRuntime({ maxLiveActivitySteps: 5 });
    const boolHandler = makeHandler(boolRt);
    boolHandler({
      type: "history",
      authoritative: true,
      laneGeneration: 1,
      hasMore: true,
      beforeId: true,
      items: [{ id: true, role: "user", text: "Bool id", ts: 1 }],
    });
    expect(boolRt.hasOlderHistory?.value).toBe(false);
    expect(boolRt.olderHistoryBeforeId).toBeNull();
    expect(boolRt.messages.value[0]?.id).toBe("h-u-0");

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

    restoredHandler({
      type: "history_page_result",
      requestId: "hp-1",
      laneGeneration: true,
      hasMore: false,
      beforeId: null,
      items: [{ id: 50, role: "user", text: "Boolean generation", ts: 500 }],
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

    // 5. Valid history_page_result prepends non-duplicate older entries (including intra-page dedup).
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
        { id: 99, role: "user", text: "Intra-page duplicate", ts: 999 },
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
    }, TEST_MOUNT_OPTIONS);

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

  it("MainChat never scrolls back to bottom on remote prepend or subsequent warm authoritative reconnect", async () => {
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

    const initial = makeMessages(101, 20);
    const messagesRef = ref<ChatMessage[]>(initial);
    const hasOlderRef = ref(true);
    const loadingOlderRef = ref(false);
    const authoritativeRef = ref(true);
    const authoritativeSeqRef = ref(1);

    const wrapper = mount({
      components: { MainChat },
      setup() {
        const onLoadOlder = () => {
          loadingOlderRef.value = true;
        };
        return {
          messagesRef,
          hasOlderRef,
          loadingOlderRef,
          authoritativeRef,
          authoritativeSeqRef,
          onLoadOlder,
        };
      },
      template: `
        <MainChat
          :messages="messagesRef"
          :queued-prompts="[]"
          :pending-images="[]"
          :connected="true"
          :busy="false"
          :transcript-scope-key="'scope-1'"
          :transcript-authoritative="authoritativeRef"
          :transcript-authoritative-seq="authoritativeSeqRef"
          :has-older-history="hasOlderRef"
          :loading-older-history="loadingOlderRef"
          @load-older-history="onLoadOlder"
        />
      `,
    }, TEST_MOUNT_OPTIONS);

    await nextTick();
    const host = wrapper.get(".chat").element as HTMLElement;
    const writeScrollTop = vi.fn();
    Object.defineProperty(host, "scrollHeight", { configurable: true, get: () => 1200 });
    Object.defineProperty(host, "clientHeight", { configurable: true, get: () => 600 });
    Object.defineProperty(host, "scrollTop", { configurable: true, get: () => 0, set: writeScrollTop });

    // Click the fallback button at loadedStart === 0 (without prior wheel/touch scroll intent).
    const btn = wrapper.get('[data-testid="load-earlier-button"]');
    await btn.trigger("click");
    await nextTick();
    expect(loadingOlderRef.value).toBe(true);

    // Server prepends 40 older messages while keeping the same tail.
    writeScrollTop.mockClear();
    messagesRef.value = [...makeMessages(61, 40), ...initial];
    hasOlderRef.value = false;
    loadingOlderRef.value = false;
    await nextTick();
    await nextTick();

    expect(writeScrollTop).not.toHaveBeenCalled();

    // Subsequent disconnect + warm afterSeq authoritative reconnect with unchanged tail must also keep anchor.
    authoritativeRef.value = false;
    await nextTick();
    authoritativeRef.value = true;
    authoritativeSeqRef.value = 2;
    await nextTick();
    await nextTick();

    expect(writeScrollTop).not.toHaveBeenCalled();
    wrapper.unmount();
  });

  it("MainChatMessageList automatically continues past filtered-only remote pages up to cap and exposes retry button", async () => {
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      cb(0);
      return 0;
    });

    const initial: ChatMessage[] = [
      { id: "h-u-r10", role: "user", kind: "text", content: "q10", ts: 10 },
      { id: "h-a-r11", role: "assistant", kind: "text", content: "a11", ts: 11 },
    ];
    const messagesRef = ref<ChatMessage[]>(initial);
    const hasOlderRef = ref(true);
    const loadingOlderRef = ref(false);
    const loadCalls = vi.fn(() => {
      loadingOlderRef.value = true;
    });

    const wrapper = mount({
      components: { MainChatMessageList },
      setup() {
        return { messagesRef, hasOlderRef, loadingOlderRef, loadCalls };
      },
      template: `
        <MainChatMessageList
          :messages="messagesRef"
          :copied-message-id="null"
          :format-message-ts="() => ''"
          :live-step-expanded="false"
          :live-step-has-overflow="false"
          :live-step-can-toggle-expanded="false"
          :live-step-outline-items="[]"
          :live-step-outline-hidden-count="0"
          :live-step-collapsed-trivial-outline="false"
          :has-older-history="hasOlderRef"
          :loading-older-history="loadingOlderRef"
          @load-older-history="loadCalls"
        />
      `,
    }, TEST_MOUNT_OPTIONS);

    // Click top button -> first remote page returns only hidden thought/plan items (0 visible rows).
    await wrapper.get('[data-testid="load-earlier-button"]').trigger("click");
    await nextTick();
    expect(loadCalls).toHaveBeenCalledTimes(1);

    messagesRef.value = [
      { id: "h-t-r8", role: "assistant", kind: "thought", content: "hidden thought", ts: 8 },
      ...initial,
    ];
    loadingOlderRef.value = false;
    await nextTick();
    await nextTick();

    // Automatically continued because raw messages grew while renderMessages stayed unchanged.
    expect(loadCalls).toHaveBeenCalledTimes(2);
    expect(loadingOlderRef.value).toBe(true);

    // Retryable error alongside a live tail append must not trigger an extra retry.
    messagesRef.value = [
      ...messagesRef.value,
      { id: "h-a-r12", role: "assistant", kind: "text", content: "live tail", ts: 12 },
    ];
    loadingOlderRef.value = false;
    await nextTick();
    await nextTick();
    expect(loadCalls).toHaveBeenCalledTimes(2);
    expect(wrapper.find('[data-testid="load-earlier-button"]').exists()).toBe(true);

    wrapper.unmount();
  });

  it("gates loadOlderAcopilotHistory on authoritative transcript and clears loading state on explicit close/reconnect", () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const ws = createWebSocketActions({ ...ctx, ...chat }, {
      updateProject: vi.fn(),
      persistProjects: vi.fn(),
      refreshModelPreferences: vi.fn(),
    });
    const lane = createLaneActions({ ...ctx, ...chat }, {
      connectWs: vi.fn(async () => {}),
      connectAcopilotWs: vi.fn(async () => {}),
      disconnectWs: vi.fn(),
      disconnectAcopilotWs: vi.fn(),
      persistProjects: vi.fn(),
      refreshModelPreferences: vi.fn(),
    });

    const rt = ctx.getAcopilotRuntime("default");
    const send = vi.fn(() => true);
    const close = vi.fn();
    rt.ws = { send, close };
    rt.connected.value = true;
    rt.syncInProgress = false;
    rt.hasOlderHistory!.value = true;
    rt.olderHistoryBeforeId = 80;

    // Blocked while transcript is not yet authoritative or awaiting bootstrap history.
    rt.transcriptAuthoritative.value = false;
    expect(lane.loadOlderAcopilotHistory("default")).toBe(false);
    expect(send).not.toHaveBeenCalled();

    rt.transcriptAuthoritative.value = true;
    rt.awaitingBootstrapHistory = true;
    expect(lane.loadOlderAcopilotHistory("default")).toBe(false);
    expect(send).not.toHaveBeenCalled();

    // Succeeds once authoritative and bootstrap complete.
    rt.awaitingBootstrapHistory = false;
    expect(lane.loadOlderAcopilotHistory("default")).toBe(true);
    expect(send).toHaveBeenCalledTimes(1);
    expect(rt.loadingOlderHistory?.value).toBe(true);
    expect(rt.olderHistoryRequestId).toBeTruthy();

    // Explicit connection close clears in-flight state even though rt.ws is cleared before close().
    ws.closeRuntimeConnection(rt);
    expect(close).toHaveBeenCalledTimes(1);
    expect(rt.loadingOlderHistory?.value).toBe(false);
    expect(rt.olderHistoryRequestId).toBeNull();
  });

  it("does not auto-fetch on short cold-open window while following bottom, and allows explicit button load", async () => {
    let observerCallback: IntersectionObserverCallback = () => {};
    class Observer {
      constructor(cb: IntersectionObserverCallback) {
        observerCallback = cb;
      }
      observe = vi.fn();
      disconnect = vi.fn();
    }
    vi.stubGlobal("IntersectionObserver", Observer);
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
          content: `short msg ${idNum}`,
          ts: idNum,
        };
      });

    const messagesRef = ref<ChatMessage[]>(makeMessages(101, 8));
    const hasOlderRef = ref(true);
    const loadingOlderRef = ref(false);
    const loadOlder = vi.fn(() => {
      loadingOlderRef.value = true;
    });

    const wrapper = mount({
      components: { MainChat },
      setup() {
        return { messagesRef, hasOlderRef, loadingOlderRef, loadOlder };
      },
      template: `
        <MainChat
          :messages="messagesRef"
          :queued-prompts="[]"
          :pending-images="[]"
          :connected="true"
          :busy="false"
          :transcript-scope-key="'scope-short'"
          :transcript-authoritative="true"
          :transcript-authoritative-seq="1"
          :has-older-history="hasOlderRef"
          :loading-older-history="loadingOlderRef"
          @load-older-history="loadOlder"
        />
      `,
    }, TEST_MOUNT_OPTIONS);

    await nextTick();
    const host = wrapper.get(".chat").element as HTMLElement;
    const writeScrollTop = vi.fn();
    Object.defineProperty(host, "scrollHeight", { configurable: true, get: () => 400 });
    Object.defineProperty(host, "clientHeight", { configurable: true, get: () => 600 });
    Object.defineProperty(host, "scrollTop", { configurable: true, get: () => 0, set: writeScrollTop });

    // Sentinel intersects immediately on short cold open while autoScroll is true.
    observerCallback([{ isIntersecting: true } as IntersectionObserverEntry], {} as IntersectionObserver);
    host.dispatchEvent(new Event("scroll"));
    await nextTick();
    await nextTick();

    expect(loadOlder).not.toHaveBeenCalled();

    // Auto-scroll must remain intact so new incoming messages continue scrolling to bottom.
    writeScrollTop.mockClear();
    messagesRef.value = [...messagesRef.value, ...makeMessages(109, 1)];
    await nextTick();
    await nextTick();
    await nextTick();
    expect(writeScrollTop).toHaveBeenCalled();

    // Explicit click on the button still loads older history.
    const btn = wrapper.get('[data-testid="load-earlier-button"]');
    expect(btn.attributes("disabled")).toBeUndefined();
    await btn.trigger("click");
    await nextTick();
    expect(loadOlder).toHaveBeenCalledTimes(1);

    wrapper.unmount();
  });

  it("blocks remote pagination before authoritative bootstrap without poisoning viewport alignment", async () => {
    let observerCallback: IntersectionObserverCallback = () => {};
    class Observer {
      constructor(cb: IntersectionObserverCallback) {
        observerCallback = cb;
      }
      observe = vi.fn();
      disconnect = vi.fn();
    }
    vi.stubGlobal("IntersectionObserver", Observer);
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
          content: `cached msg ${idNum}`,
          ts: idNum,
        };
      });

    const cached = makeMessages(50, 10);
    const messagesRef = ref<ChatMessage[]>(cached);
    const connectedRef = ref(false);
    const authoritativeRef = ref(false);
    const authoritativeSeqRef = ref(0);
    const loadOlder = vi.fn();

    const wrapper = mount({
      components: { MainChat },
      setup() {
        return { messagesRef, connectedRef, authoritativeRef, authoritativeSeqRef, loadOlder };
      },
      template: `
        <MainChat
          :messages="messagesRef"
          :queued-prompts="[]"
          :pending-images="[]"
          :connected="connectedRef"
          :busy="false"
          :transcript-scope-key="'scope-cache'"
          :transcript-authoritative="authoritativeRef"
          :transcript-authoritative-seq="authoritativeSeqRef"
          :has-older-history="true"
          :loading-older-history="false"
          @load-older-history="loadOlder"
        />
      `,
    }, TEST_MOUNT_OPTIONS);

    await nextTick();
    const host = wrapper.get(".chat").element as HTMLElement;
    let currentScrollHeight = 400;
    let currentScrollTop = 0;
    const writeScrollTop = vi.fn((value: number) => {
      currentScrollTop = value;
    });
    Object.defineProperty(host, "scrollHeight", { configurable: true, get: () => currentScrollHeight });
    Object.defineProperty(host, "clientHeight", { configurable: true, get: () => 600 });
    Object.defineProperty(host, "scrollTop", {
      configurable: true,
      get: () => currentScrollTop,
      set: writeScrollTop,
    });

    // Trigger observer intersection, direct loadEarlierMessages(), and disabled button click before authoritative bootstrap.
    observerCallback([{ isIntersecting: true } as IntersectionObserverEntry], {} as IntersectionObserver);
    host.dispatchEvent(new Event("scroll"));
    const listWrapper = wrapper.getComponent(MainChatMessageList);
    await (listWrapper.vm as unknown as { loadEarlierMessages: () => Promise<void> }).loadEarlierMessages();
    const btn = wrapper.get('[data-testid="load-earlier-button"]');
    expect(btn.attributes("disabled")).toBeDefined();
    await btn.trigger("click");
    await nextTick();
    expect(loadOlder).not.toHaveBeenCalled();
    expect(listWrapper.emitted("beforeHistoryPrepend")).toBeUndefined();

    // Authoritative bootstrap arrives with newer messages -> MainChat must still align to bottom.
    writeScrollTop.mockClear();
    currentScrollHeight = 1200;
    messagesRef.value = [...cached, ...makeMessages(60, 4)];
    connectedRef.value = true;
    authoritativeRef.value = true;
    authoritativeSeqRef.value = 1;
    await nextTick();
    await nextTick();
    await nextTick();
    expect(writeScrollTop).toHaveBeenCalledWith(1200);
    expect(wrapper.get('[data-testid="load-earlier-button"]').attributes("disabled")).toBeUndefined();

    wrapper.unmount();
  });

  it("supports consecutive loads at scrollTop=0 across a 40-item remote page with local buffering", async () => {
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
          content: `paged msg ${idNum}`,
          ts: idNum,
        };
      });

    const initial = makeMessages(101, 20);
    const messagesRef = ref<ChatMessage[]>(initial);
    const hasOlderRef = ref(true);
    const loadingOlderRef = ref(false);
    const loadCalls = vi.fn(() => {
      loadingOlderRef.value = true;
    });

    const wrapper = mount({
      components: { MainChat },
      setup() {
        return { messagesRef, hasOlderRef, loadingOlderRef, loadCalls };
      },
      template: `
        <MainChat
          :messages="messagesRef"
          :queued-prompts="[]"
          :pending-images="[]"
          :connected="true"
          :busy="false"
          :transcript-scope-key="'scope-consecutive'"
          :transcript-authoritative="true"
          :transcript-authoritative-seq="1"
          :has-older-history="hasOlderRef"
          :loading-older-history="loadingOlderRef"
          @load-older-history="loadCalls"
        />
      `,
    }, TEST_MOUNT_OPTIONS);

    await nextTick();
    const host = wrapper.get(".chat").element as HTMLElement;
    Object.defineProperty(host, "scrollHeight", { configurable: true, get: () => 1800 });
    Object.defineProperty(host, "clientHeight", { configurable: true, get: () => 600 });
    Object.defineProperty(host, "scrollTop", { configurable: true, get: () => 0, set: () => {} });

    // Click #1: triggers remote page #1 (40 older items, with more pages still on server).
    await wrapper.get('[data-testid="load-earlier-button"]').trigger("click");
    await nextTick();
    expect(loadCalls).toHaveBeenCalledTimes(1);

    const page1 = makeMessages(61, 40);
    messagesRef.value = [...page1, ...initial];
    hasOlderRef.value = true;
    loadingOlderRef.value = false;
    await nextTick();
    await nextTick();

    // 20 older rows revealed immediately (40 total), 20 buffered locally (loadedStart === 20).
    expect(wrapper.findAll(".msg")).toHaveLength(40);
    expect(wrapper.get(".messageList").attributes("data-loaded-start")).toBe("20");
    // Button must remain visible and clickable at scrollTop=0 while local buffered rows exist.
    expect(wrapper.find('[data-testid="load-earlier-button"]').exists()).toBe(true);

    // Click #2: expands the remaining 20 locally buffered rows without an extra remote call.
    await wrapper.get('[data-testid="load-earlier-button"]').trigger("click");
    await nextTick();
    await nextTick();
    expect(loadCalls).toHaveBeenCalledTimes(1);
    expect(wrapper.findAll(".msg")).toHaveLength(60);
    expect(wrapper.get(".messageList").attributes("data-loaded-start")).toBe("0");
    expect(wrapper.find('[data-testid="load-earlier-button"]').exists()).toBe(true);

    // Click #3: triggers remote page #2 (final 10 items, hasMore=false).
    await wrapper.get('[data-testid="load-earlier-button"]').trigger("click");
    await nextTick();
    expect(loadCalls).toHaveBeenCalledTimes(2);

    const page2 = makeMessages(51, 10);
    messagesRef.value = [...page2, ...page1, ...initial];
    hasOlderRef.value = false;
    loadingOlderRef.value = false;
    await nextTick();
    await nextTick();

    expect(wrapper.findAll(".msg")).toHaveLength(70);
    expect(wrapper.get(".messageList").attributes("data-loaded-start")).toBe("0");
    expect(wrapper.find('[data-testid="load-earlier-sentinel"]').exists()).toBe(false);

    wrapper.unmount();
  });

  it("preserves pagination metadata on non-authoritative history when resumeReplacePending triggers resetConversation", () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx);
    const rt = ctx.getAcopilotRuntime("default");
    rt.resumeReplacePending = true;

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
      clearPendingPrompt: vi.fn(),
      markPromptConsumed: vi.fn(),
      markPromptCancelled: vi.fn(),
      markPromptRetired: vi.fn(),
      applyPromptReconciliation: vi.fn(),
      dismissPromptByClientMessageId: vi.fn(),
      removeQueuedPrompt: vi.fn(),
      clearStepLive: chat.clearStepLive,
      commandKeyForWsEvent: () => null,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: vi.fn(),
      enqueuePrompt: vi.fn(),
      ingestCommand: vi.fn(),
      ingestCommandActivity: vi.fn(),
      ingestExploredActivity: vi.fn(),
      pushMessageBeforeLive: chat.pushMessageBeforeLive,
      threadReset: chat.threadReset,
      upsertExecuteBlock: chat.upsertExecuteBlock,
      upsertLiveActivity: chat.upsertLiveActivity,
      upsertStreamingDelta: chat.upsertStreamingDelta,
    });

    handler({
      type: "history",
      authoritative: false,
      laneGeneration: 1,
      hasMore: true,
      beforeId: 42,
      items: [
        { id: 42, role: "user", text: "Resumed prompt", ts: 420 },
        { id: 43, role: "ai", text: "Resumed reply", ts: 430 },
      ],
    });

    expect(rt.resumeReplacePending).toBe(false);
    expect(rt.hasOlderHistory?.value).toBe(true);
    expect(rt.olderHistoryBeforeId).toBe(42);
  });

  it("does not auto-prepend or poison authoritative alignment on a restored cached viewport with loadedStart > 0", async () => {
    let observerCallback: IntersectionObserverCallback = () => {};
    class Observer {
      constructor(cb: IntersectionObserverCallback) {
        observerCallback = cb;
      }
      observe = vi.fn();
      disconnect = vi.fn();
    }
    vi.stubGlobal("IntersectionObserver", Observer);
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      cb(0);
      return 0;
    });

    const cached = Array.from({ length: 65 }, (_, index) => ({
      id: `m-${index}`,
      role: index === 0 ? ("user" as const) : ("assistant" as const),
      kind: "text" as const,
      content: `cached line ${index}`,
      ts: index + 1,
    }));
    const messagesRef = ref<ChatMessage[]>(cached);
    const authoritativeRef = ref(false);
    const authoritativeSeqRef = ref(0);
    const loadOlder = vi.fn();

    const wrapper = mount({
      components: { MainChat },
      setup() {
        return {
          messagesRef,
          authoritativeRef,
          authoritativeSeqRef,
          loadOlder,
          viewport: {
            following: false,
            firstLoadedId: "m-35",
            anchorId: "missing-anchor",
            anchorOffset: 0,
            scrollTop: 180,
            userControlled: true,
            tailMessageId: "m-64",
          },
        };
      },
      template: `
        <MainChat
          :messages="messagesRef"
          :viewport="viewport"
          :queued-prompts="[]"
          :pending-images="[]"
          :connected="true"
          :busy="false"
          :transcript-scope-key="'same-session'"
          :transcript-authoritative="authoritativeRef"
          :transcript-authoritative-seq="authoritativeSeqRef"
          :has-older-history="true"
          :loading-older-history="false"
          @load-older-history="loadOlder"
        />
      `,
    }, TEST_MOUNT_OPTIONS);

    const host = wrapper.get(".chat").element as HTMLElement;
    let currentScrollHeight = 900;
    let currentScrollTop = 180;
    Object.defineProperty(host, "scrollHeight", { configurable: true, get: () => currentScrollHeight });
    Object.defineProperty(host, "clientHeight", { configurable: true, get: () => 300 });
    Object.defineProperty(host, "scrollTop", {
      configurable: true,
      get: () => currentScrollTop,
      set: (value: number) => {
        currentScrollTop = value;
      },
    });

    await nextTick();
    await nextTick();

    // Observer intersects near top of the restored cached viewport (scrollTop=180 <= 240, loadedStart=35).
    const listWrapper = wrapper.getComponent(MainChatMessageList);
    observerCallback([{ isIntersecting: true } as IntersectionObserverEntry], {} as IntersectionObserver);
    await nextTick();
    await nextTick();

    expect(loadOlder).not.toHaveBeenCalled();
    expect(listWrapper.emitted("beforeHistoryPrepend")).toBeUndefined();
    expect(wrapper.get(".messageList").attributes("data-loaded-start")).toBe("35");

    // Authoritative catch-up delivers an updated tail -> MainChat must still align to bottom.
    authoritativeRef.value = true;
    authoritativeSeqRef.value = 1;
    await nextTick();
    await nextTick();
    expect(currentScrollTop).toBe(180);

    currentScrollHeight = 1200;
    messagesRef.value = cached.map((message, index) =>
      index === cached.length - 1 ? { ...message, content: "updated authoritative tail" } : message,
    );
    authoritativeSeqRef.value = 2;
    await nextTick();
    await nextTick();
    await nextTick();
    expect(currentScrollTop).toBe(1200);

    wrapper.unmount();
  });

  it("does not break an active streaming reading lock or auto-fetch older history until explicit user scroll", async () => {
    let observerCallback: IntersectionObserverCallback = () => {};
    class Observer {
      constructor(cb: IntersectionObserverCallback) {
        observerCallback = cb;
      }
      observe = vi.fn();
      disconnect = vi.fn();
    }
    vi.stubGlobal("IntersectionObserver", Observer);
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
      cb(0);
      return 0;
    });

    const initial: ChatMessage[] = [
      { id: "h-u-r10", role: "user", kind: "text", content: "earlier q", ts: 10 },
      { id: "h-a-r11", role: "assistant", kind: "text", content: "earlier a", ts: 11 },
    ];
    const messagesRef = ref<ChatMessage[]>(initial);
    const busyRef = ref(false);
    const loadingOlderRef = ref(false);
    const loadOlder = vi.fn(() => {
      loadingOlderRef.value = true;
    });

    const wrapper = mount({
      components: { MainChat },
      setup() {
        return { messagesRef, busyRef, loadingOlderRef, loadOlder };
      },
      template: `
        <MainChat
          :messages="messagesRef"
          :queued-prompts="[]"
          :pending-images="[]"
          :connected="true"
          :busy="busyRef"
          :transcript-scope-key="'scope-reading-lock'"
          :transcript-authoritative="true"
          :transcript-authoritative-seq="1"
          :has-older-history="true"
          :loading-older-history="loadingOlderRef"
          @load-older-history="loadOlder"
        />
      `,
    }, TEST_MOUNT_OPTIONS);

    const host = wrapper.get(".chat").element as HTMLElement;
    let currentScrollTop = 0;
    Object.defineProperty(host, "scrollHeight", { configurable: true, get: () => 500 });
    Object.defineProperty(host, "clientHeight", { configurable: true, get: () => 500 });
    Object.defineProperty(host, "scrollTop", {
      configurable: true,
      get: () => currentScrollTop,
      set: (value: number) => {
        currentScrollTop = value;
      },
    });
    await nextTick();

    // Start a streaming final answer to engage MainChat's reading lock (autoScroll=false, overflow-anchor=none).
    busyRef.value = true;
    messagesRef.value = [
      ...initial,
      { id: "u-live", role: "user", kind: "text", content: "new prompt", ts: 12 },
      { id: "a-live", role: "assistant", kind: "text", content: "streaming final answer", ts: 13, streaming: true },
    ];
    await nextTick();
    await nextTick();
    await nextTick();
    await nextTick();

    expect(host.style.getPropertyValue("overflow-anchor")).toBe("none");

    // Layout shrinks / scrollTop clamps to 0 during streaming -> observer & scroll must not release lock or fetch.
    const listWrapper = wrapper.getComponent(MainChatMessageList);
    currentScrollTop = 0;
    observerCallback([{ isIntersecting: true } as IntersectionObserverEntry], {} as IntersectionObserver);
    host.dispatchEvent(new Event("scroll"));
    await nextTick();
    await nextTick();

    expect(loadOlder).not.toHaveBeenCalled();
    expect(listWrapper.emitted("beforeHistoryPrepend")).toBeUndefined();
    expect(host.style.getPropertyValue("overflow-anchor")).toBe("none");

    // Explicit physical scroll-up releases reading lock and enables automatic top-sentinel pagination.
    host.dispatchEvent(new WheelEvent("wheel", { deltaY: -120 }));
    await nextTick();
    expect(host.style.getPropertyValue("overflow-anchor")).toBe("auto");

    observerCallback([{ isIntersecting: true } as IntersectionObserverEntry], {} as IntersectionObserver);
    await nextTick();
    await nextTick();
    expect(loadOlder).toHaveBeenCalledTimes(1);

    wrapper.unmount();
  });
});
