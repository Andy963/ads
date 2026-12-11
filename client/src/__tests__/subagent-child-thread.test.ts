import { describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";
import { nextTick } from "vue";

import MainChatMessageList from "../components/MainChatMessageList.vue";
import SubagentThreadView from "../components/SubagentThreadView.vue";
import { createProjectRuntime } from "../app/projectRuntime";
import type { ChatItem, SubagentCardData } from "../app/controllerTypes";
import type { SubagentDetailResponse } from "../api/subagents";
import {
  mergeSubagentCardIntoParentMessages,
  useSubagentThread,
  type SubagentSocketLike,
} from "../composables/app/useSubagentThread";

function makeCard(overrides: Partial<SubagentCardData> = {}): SubagentCardData {
  return {
    id: "sub-review-1",
    childSessionId: "subagent-11223344556677889900",
    role: "reviewer",
    title: "Audit auth changes",
    status: "running",
    prompt: "Review diff for auth regressions.",
    startedAt: 1_700_000_000_000,
    runtimeId: "native",
    modelId: "gpt-5",
    readOnly: true,
    transcriptMode: "full_stream",
    steps: [],
    ...overrides,
  };
}

function makeDetail(overrides: Partial<SubagentDetailResponse> = {}): SubagentDetailResponse {
  return {
    session: {
      childSessionId: "subagent-11223344556677889900",
      subagentId: "sub-review-1",
      authUserId: "user-1",
      sessionId: "proj-1",
      parentNamespace: "web-acopilot",
      parentChatSessionId: "acopilot",
      parentLogicalHistoryKey: "u:user-1:s:proj-1:c:acopilot",
      parentLaneGeneration: 1,
      parentClientMessageId: "cm-1",
      childHistoryKey: "u:user-1:s:proj-1:c:subagent-11223344556677889900",
      role: "reviewer",
      title: "Audit auth changes",
      prompt: "Review diff for auth regressions.",
      runtimeId: "native",
      modelId: "gpt-5",
      readOnly: true,
      transcriptMode: "full_stream",
      status: "running",
      startedAt: 1_700_000_000_000,
      revision: 1,
      updatedAt: 1_700_000_001_000,
    },
    inFlight: true,
    latestSeq: 4,
    history: [
      { role: "user", text: "Review diff for auth regressions.", ts: 1_700_000_000_000 },
      { role: "status", kind: "thought", text: "Inspecting cookie middleware first.", ts: 1_700_000_000_500 },
      {
        role: "status",
        kind: "command",
        text: JSON.stringify({
          id: "step-0-0",
          kind: "read",
          title: "Read ws.rs",
          detail: "rust-server/crates/ads-http/src/ws.rs",
          status: "completed",
          exit_code: 0,
          output: "fn resolve_namespace() {}",
        }),
        ts: 1_700_000_000_800,
      },
    ],
    events: [],
    hasMore: false,
    truncated: false,
    ...overrides,
  };
}

describe("MainChatMessageList subagentView mode", () => {
  const sampleMessages: ChatItem[] = [
    { id: "u-1", role: "user", kind: "text", content: "Review PR #799", ts: 1_700_000_000_000 },
    { id: "t-1", role: "assistant", kind: "thought", content: "Checking migration schema.", ts: 1_700_000_001_000 },
    {
      id: "cmd-1",
      role: "system",
      kind: "command",
      content: "Read subagent_session_store.rs",
      commandMeta: {
        id: "step-0-0",
        kind: "read",
        title: "Read subagent_session_store.rs",
        detail: "rust-server/crates/ads-state/src/subagent_session_store.rs",
        status: "completed",
        exitCode: 0,
        output: "CREATE TABLE subagent_sessions",
      },
      ts: 1_700_000_002_000,
    },
    {
      id: "cmd-2",
      role: "system",
      kind: "command",
      content: "cargo test -p ads-http",
      commandMeta: {
        id: "step-0-1",
        kind: "command",
        title: "cargo test -p ads-http",
        status: "failed",
        exitCode: 1,
        output: "assertion failed: expected 200",
      },
      ts: 1_700_000_003_000,
    },
    {
      id: "patch-1",
      role: "assistant",
      kind: "patch",
      content: "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-old\n+new",
      patch: {
        files: [{ path: "src/a.ts", added: 1, removed: 1 }],
        diff: "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-old\n+new",
      },
      ts: 1_700_000_004_000,
    },
    { id: "a-1", role: "assistant", kind: "text", content: "Found one failing assertion.", ts: 1_700_000_005_000 },
  ];

  it("collapses completed thoughts by default, keeps streaming thoughts open, and expands tools and patches when subagentView=true", async () => {
    const messagesWithStreamingThought: ChatItem[] = [
      ...sampleMessages,
      {
        id: "t-live",
        role: "assistant",
        kind: "thought",
        content: "Streaming live reasoning trace...",
        streaming: true,
        ts: 1_700_000_006_000,
      },
    ];
    const wrapper = mount(MainChatMessageList, {
      global: {
        stubs: {
          MarkdownContent: {
            props: ["content"],
            template: "<div class='md-stub'>{{ content }}</div>",
          },
        },
      },
      props: {
        messages: messagesWithStreamingThought,
        subagentView: true,
        copiedMessageId: null,
        formatMessageTs: () => "15:00",
        liveStepExpanded: false,
        liveStepHasOverflow: false,
        liveStepCanToggleExpanded: false,
        liveStepOutlineItems: [],
        liveStepOutlineHiddenCount: 0,
        liveStepCollapsedTrivialOutline: false,
      },
    });

    await nextTick();
    expect(wrapper.findAll("[data-testid='subagent-thought-block']")).toHaveLength(2);
    // Completed thought defaults to collapsed with 1-line preview and expands on click
    expect(wrapper.find("[data-testid='subagent-thought-body-t-1']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-thought-toggle-t-1']").text()).toContain(
      "Checking migration schema.",
    );
    await wrapper.find("[data-testid='subagent-thought-toggle-t-1']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-thought-body-t-1']").text()).toContain(
      "Checking migration schema.",
    );
    // Streaming thought starts expanded and can be manually collapsed
    expect(wrapper.find("[data-testid='subagent-thought-body-t-live']").text()).toContain(
      "Streaming live reasoning trace...",
    );
    await wrapper.find("[data-testid='subagent-thought-toggle-t-live']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-thought-body-t-live']").exists()).toBe(false);

    // Consecutive tool steps are grouped into a single compact row; because step-0-1 failed, the group auto-expands.
    expect(wrapper.findAll("[data-testid='subagent-tool-group']")).toHaveLength(1);
    expect(wrapper.findAll("[data-testid='subagent-tool-card']")).toHaveLength(2);
    // Failed tool step auto-expands its error output
    expect(wrapper.find("[data-testid='subagent-tool-body-step-0-1']").text()).toContain("assertion failed: expected 200");
    // Completed tool step expands on click
    expect(wrapper.find("[data-testid='subagent-tool-body-step-0-0']").exists()).toBe(false);
    await wrapper.find("[data-testid='subagent-tool-toggle-step-0-0']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-tool-body-step-0-0']").text()).toContain("CREATE TABLE subagent_sessions");
    // Standalone patch card renders
    expect(wrapper.find("[data-testid='subagent-patch-card']").exists()).toBe(true);
    expect(wrapper.text()).toContain("Found one failing assertion.");
    wrapper.unmount();
  });

  it("collapses consecutive completed subagent tool steps into one expandable row and shows ring spinner while running", async () => {
    const runningSteps: ChatItem[] = [
      { id: "u-1", role: "user", kind: "text", content: "Audit routes" },
      {
        id: "cmd-1",
        role: "system",
        kind: "command",
        content: "Read mod.rs",
        commandMeta: { id: "s-1", kind: "read", title: "Read mod.rs", detail: "routes/mod.rs", status: "completed" },
      },
      {
        id: "cmd-2",
        role: "system",
        kind: "command",
        content: "cargo test -p ads-http",
        commandMeta: { id: "s-2", kind: "command", title: "cargo test -p ads-http", status: "running" },
      },
    ];
    const wrapper = mount(MainChatMessageList, {
      global: {
        stubs: {
          MarkdownContent: {
            props: ["content"],
            template: "<div class='md-stub'>{{ content }}</div>",
          },
        },
      },
      props: {
        messages: runningSteps,
        subagentView: true,
        copiedMessageId: null,
        formatMessageTs: () => "15:00",
        liveStepExpanded: false,
        liveStepHasOverflow: false,
        liveStepCanToggleExpanded: false,
        liveStepOutlineItems: [],
        liveStepOutlineHiddenCount: 0,
        liveStepCollapsedTrivialOutline: false,
      },
    });

    await nextTick();
    expect(wrapper.findAll("[data-testid='subagent-tool-group']")).toHaveLength(1);
    expect(wrapper.find("[data-testid='execute-spinner'] .execute-spinner-ring").exists()).toBe(true);
    expect(wrapper.get("[data-testid='execute-step-index']").text()).toBe("#2");
    expect(wrapper.get(".execute-cmd").text()).toContain("cargo test");
    // Collapsed by default while running cleanly
    expect(wrapper.find("[data-testid='subagent-tool-history-list']").exists()).toBe(false);

    // Once all steps complete, it collapses to a single compact summary row (`Ran 2 steps`)
    await wrapper.setProps({
      messages: [
        runningSteps[0]!,
        runningSteps[1]!,
        {
          ...runningSteps[2]!,
          commandMeta: {
            id: "s-2",
            kind: "command",
            title: "cargo test -p ads-http",
            status: "completed",
            exitCode: 0,
            output: "test result: ok",
          },
        },
      ],
    });
    await nextTick();
    expect(wrapper.find("[data-testid='execute-spinner']").exists()).toBe(false);
    expect(wrapper.get(".execute-cmd").text()).toBe("Ran 2 steps");
    expect(wrapper.find("[data-testid='subagent-tool-history-list']").exists()).toBe(false);

    // Expanding the group reveals individual steps and their outputs
    await wrapper.get("[data-testid='subagent-tool-group-toggle']").trigger("click");
    await nextTick();
    expect(wrapper.findAll("[data-testid='subagent-tool-card']")).toHaveLength(2);
    await wrapper.get("[data-testid='subagent-tool-toggle-s-2']").trigger("click");
    await nextTick();
    expect(wrapper.get("[data-testid='subagent-tool-body-s-2']").text()).toContain("test result: ok");
    wrapper.unmount();
  });

  it("keeps parent Acopilot rendering unchanged when subagentView is false", async () => {
    const wrapper = mount(MainChatMessageList, {
      global: {
        stubs: {
          MarkdownContent: {
            props: ["content"],
            template: "<div class='md-stub'>{{ content }}</div>",
          },
        },
      },
      props: {
        messages: sampleMessages,
        subagentView: false,
        copiedMessageId: null,
        formatMessageTs: () => "15:00",
        liveStepExpanded: false,
        liveStepHasOverflow: false,
        liveStepCanToggleExpanded: false,
        liveStepOutlineItems: [],
        liveStepOutlineHiddenCount: 0,
        liveStepCollapsedTrivialOutline: false,
      },
    });

    await nextTick();
    expect(wrapper.find("[data-testid='subagent-thought-block']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-tool-card']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-patch-card']").exists()).toBe(false);
    expect(wrapper.text()).toContain("Found one failing assertion.");
    wrapper.unmount();
  });
});

describe("useSubagentThread and SubagentThreadView", () => {
  it("hydrates persisted child transcript, streams live child WS frames, and leaves parent runtime untouched", async () => {
    const parentRuntime = createProjectRuntime({ maxLiveActivitySteps: 5 });
    parentRuntime.busy.value = true;
    parentRuntime.turnInFlight = true;
    parentRuntime.transcriptCursor = 42;
    parentRuntime.syncGeneration = 7;
    parentRuntime.messages.value = [
      { id: "parent-u1", role: "user", kind: "text", content: "Run independent review" },
    ];

    let capturedSocket: SubagentSocketLike | null = null;
    const socketConnect = vi.fn();
    const socketClose = vi.fn();
    const createSocket = vi.fn((options) => {
      expect(options.sessionId).toBe("proj-1");
      expect(options.chatSessionId).toBe("subagent-11223344556677889900");
      expect(options.resume).toEqual({ afterSeq: 4, laneGeneration: 1 });
      const socket: SubagentSocketLike = {
        connect: socketConnect,
        close: socketClose,
      };
      capturedSocket = socket;
      return socket;
    });
    const fetchDetail = vi.fn(async () => makeDetail());

    const controller = useSubagentThread({ createSocket, fetchDetail });
    await controller.openSubagent("proj-1", makeCard());

    expect(fetchDetail).toHaveBeenCalledTimes(1);
    expect(socketConnect).toHaveBeenCalledTimes(1);
    expect(controller.busy.value).toBe(true);
    expect(controller.messages.value.map((m) => m.kind)).toEqual(["text", "thought", "command"]);

    // Live child WS events arrive while viewing
    capturedSocket!.onOpen?.();
    expect(controller.connected.value).toBe(true);
    capturedSocket!.onMessage?.({
      type: "thought",
      seq: 5,
      delta: "Now verifying patch diff.",
      ts: 1_700_000_002_000,
    });
    capturedSocket!.onMessage?.({
      type: "delta",
      seq: 6,
      assistantItemId: "item-1",
      delta: "No regressions ",
      ts: 1_700_000_002_100,
    });
    capturedSocket!.onMessage?.({
      type: "delta",
      seq: 7,
      assistantItemId: "item-1",
      delta: "found.",
      ts: 1_700_000_002_200,
    });
    capturedSocket!.onMessage?.({
      type: "result",
      seq: 8,
      output: "No regressions found.",
      ok: true,
      ts: 1_700_000_002_500,
    });

    expect(controller.busy.value).toBe(false);
    expect(controller.activeSubagent.value?.status).toBe("completed");
    expect(socketClose).toHaveBeenCalledTimes(1);
    const finalAssistant = controller.messages.value.find(
      (m) => m.role === "assistant" && m.kind === "text",
    );
    expect(finalAssistant?.content).toBe("No regressions found.");
    expect(finalAssistant?.streaming).toBe(false);

    // Closing child view resets child state and leaves parent runtime invariants intact
    controller.closeSubagent();
    expect(controller.isOpen.value).toBe(false);
    expect(parentRuntime.busy.value).toBe(true);
    expect(parentRuntime.turnInFlight).toBe(true);
    expect(parentRuntime.transcriptCursor).toBe(42);
    expect(parentRuntime.syncGeneration).toBe(7);
    expect(parentRuntime.messages.value).toHaveLength(1);
  });

  it("renders deduplicated breadcrumb navigation without upstream_snapshot banner and emits back", async () => {
    const wrapper = mount(SubagentThreadView, {
      global: {
        stubs: {
          MarkdownContent: {
            props: ["content"],
            template: "<div class='md-stub'>{{ content }}</div>",
          },
        },
      },
      props: {
        subagent: makeCard({
          role: "PR #808 Code Reviewer",
          title: "PR #808 Code Reviewer",
          runtimeId: "codex",
          modelId: "gpt-5.3-codex",
          reasoningEffort: "high",
          status: "completed",
          transcriptMode: "upstream_snapshot",
          elapsedMs: 4200,
        }),
        messages: [
          { id: "u-1", role: "user", kind: "text", content: "Inspect upstream ACP conversation" },
          { id: "a-1", role: "assistant", kind: "text", content: "Captured full report from child agent." },
        ],
        busy: false,
        connected: false,
      },
    });

    await nextTick();
    const header = wrapper.find("[data-testid='subagent-thread-header']");
    expect(header.exists()).toBe(true);
    // Duplicate role badge must be hidden when role matches title, and legacy "/" separator is removed
    expect(wrapper.find("[data-testid='subagent-thread-role']").exists()).toBe(false);
    expect(header.text()).not.toContain("返回 Acopilot");
    expect(header.text().split("PR #808 Code Reviewer").length - 1).toBe(1);
    expect(header.text()).toContain("codex · gpt-5.3-codex · high");
    expect(wrapper.find("[data-testid='subagent-thread-readonly']").text()).toBe("只读");
    // Excuse banner and snapshot pill must be gone
    expect(wrapper.find("[data-testid='subagent-thread-mode']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-upstream-snapshot-notice']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-readonly-footer']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='subagent-footer-back-button']").exists()).toBe(true);
    // Read-only MainChat must not render the composer panel
    expect(wrapper.find("textarea").exists()).toBe(false);

    await wrapper.find("[data-testid='subagent-back-button']").trigger("click");
    expect(wrapper.emitted("back")).toHaveLength(1);

    // Thumb-zone footer back button also emits back
    await wrapper.find("[data-testid='subagent-footer-back-button']").trigger("click");
    expect(wrapper.emitted("back")).toHaveLength(2);
    wrapper.unmount();
  });

  it("supports mobile right-swipe back gesture while ignoring code blocks and vertical scroll", async () => {
    const wrapper = mount(SubagentThreadView, {
      global: {
        stubs: {
          MarkdownContent: {
            props: ["content"],
            template: "<div class='md-stub'><pre><code>{{ content }}</code></pre></div>",
          },
        },
      },
      props: {
        subagent: makeCard({ role: "research", title: "PR Clean-Room Reviewer", status: "completed", elapsedMs: 12000 }),
        messages: [
          { id: "a-1", role: "assistant", kind: "text", content: "const x = 1;" },
        ],
        busy: false,
        connected: false,
      },
    });

    await nextTick();
    // Distinct role renders inline in compact header metadata
    expect(wrapper.find("[data-testid='subagent-thread-role']").text()).toBe("Research");

    const root = wrapper.get("[data-testid='subagent-thread-view']");
    const dispatchTouches = async (
      target: Element,
      type: string,
      points: Array<{ x: number; y: number }>,
      timeStamp: number,
    ) => {
      const ev = new Event(type, { bubbles: true, cancelable: true });
      Object.defineProperty(ev, "touches", {
        value: points.map(({ x, y }) => ({ clientX: x, clientY: y })),
      });
      Object.defineProperty(ev, "timeStamp", { value: timeStamp });
      target.dispatchEvent(ev);
      await nextTick();
    };

    // 1. Vertical scroll must not emit back
    await dispatchTouches(root.element, "touchstart", [{ x: 30, y: 100 }], 10);
    await dispatchTouches(root.element, "touchmove", [{ x: 40, y: 220 }], 40);
    await dispatchTouches(root.element, "touchend", [], 50);
    expect(wrapper.emitted("back")).toBeUndefined();

    // 2. Right swipe starting inside a <pre><code> block must not emit back
    const codeEl = wrapper.get("code").element;
    await dispatchTouches(codeEl, "touchstart", [{ x: 20, y: 100 }], 100);
    await dispatchTouches(codeEl, "touchmove", [{ x: 180, y: 105 }], 140);
    await dispatchTouches(codeEl, "touchend", [], 150);
    expect(wrapper.emitted("back")).toBeUndefined();

    // 3. Multi-touch landing mid-swipe cancels drag and springs back without emitting back
    vi.useFakeTimers();
    try {
      await dispatchTouches(root.element, "touchstart", [{ x: 20, y: 100 }], 200);
      await dispatchTouches(root.element, "touchmove", [{ x: 150, y: 104 }], 230);
      expect(root.classes()).toContain("subagentThread--swiping");
      await dispatchTouches(root.element, "touchstart", [{ x: 150, y: 104 }, { x: 220, y: 180 }], 240);
      expect(root.classes()).not.toContain("subagentThread--swiping");
      expect(root.attributes("style") ?? "").toContain("translate3d(0px, 0, 0)");
      // Lifting one finger while another remains must never emit back
      await dispatchTouches(root.element, "touchend", [{ x: 220, y: 180 }], 250);
      await dispatchTouches(root.element, "touchend", [], 260);
      expect(wrapper.emitted("back")).toBeUndefined();
      vi.advanceTimersByTime(300);
      await nextTick();

      // 4. touchcancel springs back without emitting back
      await dispatchTouches(root.element, "touchstart", [{ x: 20, y: 100 }], 300);
      await dispatchTouches(root.element, "touchmove", [{ x: 150, y: 104 }], 330);
      await dispatchTouches(root.element, "touchcancel", [], 340);
      expect(wrapper.emitted("back")).toBeUndefined();
      vi.advanceTimersByTime(300);
      await nextTick();
    } finally {
      vi.useRealTimers();
    }

    // 5. Active text selection suppresses swipe-back
    const selectionSpy = vi.spyOn(window, "getSelection").mockReturnValue({
      rangeCount: 1,
      isCollapsed: false,
    } as Selection);
    try {
      await dispatchTouches(root.element, "touchstart", [{ x: 20, y: 100 }], 400);
      await dispatchTouches(root.element, "touchmove", [{ x: 180, y: 104 }], 440);
      await dispatchTouches(root.element, "touchend", [], 450);
      expect(wrapper.emitted("back")).toBeUndefined();
    } finally {
      selectionSpy.mockRestore();
    }

    // 6. Fast flick below distance threshold (>= 36px) emits back
    await dispatchTouches(root.element, "touchstart", [{ x: 20, y: 100 }], 500);
    await dispatchTouches(root.element, "touchmove", [{ x: 75, y: 102 }], 540);
    await dispatchTouches(root.element, "touchend", [], 550);
    expect(wrapper.emitted("back")).toHaveLength(1);

    // 7. Right swipe on subagent body past distance threshold emits back
    await dispatchTouches(root.element, "touchstart", [{ x: 20, y: 100 }], 600);
    await dispatchTouches(root.element, "touchmove", [{ x: 160, y: 106 }], 900);
    await dispatchTouches(root.element, "touchend", [], 910);
    expect(wrapper.emitted("back")).toHaveLength(2);
    wrapper.unmount();
  });

  it("preserves multi-turn follow-up user frames while deduplicating consecutive repeats", async () => {
    let capturedSocket: SubagentSocketLike | null = null;
    const controller = useSubagentThread({
      fetchDetail: vi.fn(async () => makeDetail()),
      createSocket: () => {
        capturedSocket = { connect: vi.fn(), close: vi.fn() };
        return capturedSocket;
      },
    });

    await controller.openSubagent("proj-1", makeCard());
    // Consecutive duplicate of opening prompt is ignored
    capturedSocket!.onMessage?.({
      type: "user",
      seq: 5,
      text: "Review diff for auth regressions.",
      ts: 1_700_000_001_000,
    });
    // Genuine second-turn follow-up message from parent is appended
    capturedSocket!.onMessage?.({
      type: "user",
      seq: 6,
      text: "Also verify WebSocket reconnect ordering.",
      ts: 1_700_000_002_000,
    });

    const userTexts = controller.messages.value
      .filter((m) => m.role === "user" && m.kind === "text")
      .map((m) => m.content);
    expect(userTexts).toEqual([
      "Review diff for auth regressions.",
      "Also verify WebSocket reconnect ordering.",
    ]);
  });

  it("hydrates in-flight thoughts and deduplicates overlapping delta_snapshot + WS delta offsets", async () => {
    let capturedSocket: SubagentSocketLike | null = null;
    const detail: SubagentDetailResponse = {
      session: {
        childSessionId: "subagent-11223344556677889900",
        subagentId: "sub-review-1",
        authUserId: "user-1",
        sessionId: "proj-1",
        parentNamespace: "web-acopilot",
        parentChatSessionId: "acopilot",
        parentLogicalHistoryKey: "user-1::proj-1::acopilot",
        parentLaneGeneration: 1,
        parentClientMessageId: "cm-1",
        childHistoryKey: "user-1::proj-1::subagent-11223344556677889900",
        role: "reviewer",
        title: "Audit auth changes",
        prompt: "Review diff for auth regressions.",
        runtimeId: "native",
        modelId: "gpt-5",
        readOnly: true,
        transcriptMode: "full_stream",
        status: "running",
        startedAt: 1_700_000_000_000,
        revision: 2,
        updatedAt: 1_700_000_001_000,
      },
      inFlight: true,
      latestSeq: 6,
      history: [
        { role: "user", text: "Review diff for auth regressions.", ts: 1_700_000_000_000 },
      ],
      events: [
        { type: "thought", delta: "Checking ", ts: 1_700_000_000_400 },
        { type: "thought", delta: "routes.", ts: 1_700_000_000_500 },
      ],
      hasMore: false,
      truncated: false,
      deltaSnapshot: {
        streamId: "stream-1",
        assistantItemId: "item-1",
        text: "Hello world",
        startOffset: 0,
        endOffset: 11,
        revision: 1,
        ts: 1_700_000_000_900,
      },
    };
    const controller = useSubagentThread({
      fetchDetail: vi.fn(async () => detail),
      createSocket: () => {
        capturedSocket = { connect: vi.fn(), close: vi.fn() };
        return capturedSocket;
      },
    });

    await controller.openSubagent("proj-1", makeCard());

    const thought = controller.messages.value.find((m) => m.kind === "thought");
    expect(thought?.content).toBe("Checking routes.");
    const assistant = controller.messages.value.find((m) => m.role === "assistant" && m.kind === "text");
    expect(assistant?.content).toBe("Hello world");

    // Overlapping delta (offset 6..15 -> "world! OK") must only append "! OK" without duplicating "world".
    capturedSocket!.onMessage?.({
      type: "delta",
      seq: 7,
      streamId: "stream-1",
      assistantItemId: "item-1",
      delta: "world! OK",
      startOffset: 6,
      endOffset: 15,
      ts: 1_700_000_001_200,
    });
    const afterOverlap = controller.messages.value.find((m) => m.role === "assistant" && m.kind === "text");
    expect(afterOverlap?.content).toBe("Hello world! OK");
  });

  it("handles terminal transient errors, cancelled errors, welcome(inFlight=false) reconciliation, and parent sync guards", async () => {
    vi.useFakeTimers();
    try {
      const socketClose = vi.fn();
      let capturedSocket: SubagentSocketLike | null = null;
      const fetchDetail = vi.fn(async (): Promise<SubagentDetailResponse> => ({
        session: {
          childSessionId: "subagent-11223344556677889900",
          subagentId: "sub-review-1",
          authUserId: "user-1",
          sessionId: "proj-1",
          parentNamespace: "web-acopilot",
          parentChatSessionId: "acopilot",
          parentLogicalHistoryKey: "user-1::proj-1::acopilot",
          parentLaneGeneration: 1,
          parentClientMessageId: "cm-1",
          childHistoryKey: "user-1::proj-1::subagent-11223344556677889900",
          role: "reviewer",
          title: "Audit auth changes",
          prompt: "Review diff",
          readOnly: true,
          transcriptMode: "full_stream",
          status: "running",
          startedAt: 1_700_000_000_000,
          revision: 2,
          updatedAt: 1_700_000_001_000,
        },
        inFlight: true,
        latestSeq: 2,
        history: [{ role: "user", text: "Review diff", ts: 1_700_000_000_000 }],
        events: [],
        hasMore: false,
        truncated: false,
      }));
      const controller = useSubagentThread({
        fetchDetail,
        createSocket: () => {
          capturedSocket = { connect: vi.fn(), close: socketClose };
          return capturedSocket;
        },
      });

      await controller.openSubagent("proj-1", makeCard({ revision: 2 }));

      // Terminal error with outcome="failed" even if retryable=true must settle status and close WS.
      capturedSocket!.onMessage?.({
        type: "error",
        seq: 3,
        message: "Upstream 503 exhausted",
        outcome: "failed",
        errorInfo: { retryable: true },
        ts: 1_700_000_002_000,
      });
      expect(controller.busy.value).toBe(false);
      expect(controller.activeSubagent.value?.status).toBe("failed");
      expect(socketClose).toHaveBeenCalledTimes(1);

      // Equal-revision running parent card MUST NOT regress terminal status back to running.
      controller.syncFromParentMessages([
        {
          id: "subagent:subagent-11223344556677889900",
          role: "system",
          kind: "subagent",
          content: "Running...",
          subagent: makeCard({ status: "running", revision: 2 }),
        },
      ]);
      expect(controller.activeSubagent.value?.status).toBe("failed");

      // Cancelled error sets status="cancelled".
      await controller.openSubagent("proj-1", makeCard({ revision: 2 }));
      capturedSocket!.onMessage?.({
        type: "error",
        seq: 4,
        message: "Cancelled",
        aborted: true,
        outcome: "stopped",
        errorInfo: { retryable: false },
        ts: 1_700_000_003_000,
      });
      expect(controller.activeSubagent.value?.status).toBe("cancelled");

      // Stale running row + welcome({ inFlight: false }) settles cleanly instead of leaking WS.
      const baseDetail = await fetchDetail("proj-1", "subagent-11223344556677889900");
      fetchDetail.mockResolvedValueOnce({
        ...baseDetail,
        inFlight: false,
      });
      fetchDetail.mockResolvedValueOnce({
        ...baseDetail,
        inFlight: false,
      });
      await controller.openSubagent("proj-1", makeCard({ status: "running", revision: 2 }));
      capturedSocket!.onMessage?.({
        type: "welcome",
        inFlight: false,
        latestSeq: 2,
      });
      await vi.advanceTimersByTimeAsync(60);
      expect(controller.busy.value).toBe(false);
      expect(controller.activeSubagent.value?.status).toBe("failed");

      // Revisionless terminal history card from parent sync supersedes a running state.
      await controller.openSubagent("proj-1", makeCard({ status: "running", revision: 3 }));
      controller.syncFromParentMessages([
        {
          id: "subagent:subagent-11223344556677889900",
          role: "system",
          kind: "subagent",
          content: "Done",
          subagent: makeCard({ status: "completed", revision: undefined }),
        },
      ]);
      expect(controller.activeSubagent.value?.status).toBe("completed");
      expect(controller.busy.value).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it("reconciles final reply when parent terminal beats child WS and reconnects on multi-turn reopen", async () => {
    let connectCount = 0;
    const sockets: SubagentSocketLike[] = [];
    const fetchDetail = vi
      .fn()
      .mockResolvedValueOnce(makeDetail())
      .mockResolvedValueOnce(
        makeDetail({
          inFlight: false,
          latestSeq: 9,
          session: {
            ...makeDetail().session,
            status: "completed",
            reasoningEffort: "high",
            revision: 3,
            completedAt: 1_700_000_010_000,
            elapsedMs: 10_000,
          },
          history: [
            { role: "user", text: "Review diff for auth regressions.", ts: 1_700_000_000_000 },
            { role: "ai", text: "Final report hydrated after parent race.", ts: 1_700_000_010_000 },
          ],
        }),
      );

    const controller = useSubagentThread({
      fetchDetail,
      createSocket: () => {
        const sock: SubagentSocketLike = {
          connect: vi.fn(() => {
            connectCount += 1;
          }),
          close: vi.fn(),
        };
        sockets.push(sock);
        return sock;
      },
    });

    await controller.openSubagent("proj-1", makeCard({ revision: 1 }));
    sockets[0]!.onOpen?.();
    // Simulate in-flight streaming thought before parent terminal races ahead of child WS result.
    sockets[0]!.onMessage?.({
      type: "thought",
      seq: 5,
      delta: "Still reasoning...",
      ts: 1_700_000_002_000,
    });
    expect(controller.messages.value.some((m) => m.streaming)).toBe(true);

    // Parent WS delivers terminal card BEFORE child WS delivers `result`.
    controller.syncFromParentMessages([
      {
        id: "subagent:subagent-11223344556677889900",
        role: "system",
        kind: "subagent",
        content: "Done",
        subagent: makeCard({ status: "completed", revision: 3 }),
      },
    ]);
    // Flush async reconcileFinalDetail microtasks.
    await Promise.resolve();
    await Promise.resolve();

    expect(fetchDetail).toHaveBeenCalledTimes(2);
    expect(controller.busy.value).toBe(false);
    expect(controller.activeSubagent.value?.reasoningEffort).toBe("high");
    expect(
      controller.messages.value.some(
        (m) => m.role === "assistant" && m.content === "Final report hydrated after parent race.",
      ),
    ).toBe(true);

    // Higher-revision parent card reopens child for a follow-up turn: must reconnect child WS!
    controller.syncFromParentMessages([
      {
        id: "subagent:subagent-11223344556677889900",
        role: "system",
        kind: "subagent",
        content: "Running follow-up",
        subagent: makeCard({ status: "running", revision: 4 }),
      },
    ]);
    expect(controller.busy.value).toBe(true);
    expect(controller.activeSubagent.value?.status).toBe("running");
    expect(connectCount).toBe(2);

    // Syncing parent card with stepCount > 64 updates activeSubagent monotonically even when steps[] stays at 64.
    const cappedSteps = Array.from({ length: 64 }, (_, idx) => ({
      id: `step-${idx}`,
      kind: "read",
      title: `Read ${idx}`,
      status: "completed" as const,
    }));
    controller.syncFromParentMessages([
      {
        id: "subagent:subagent-11223344556677889900",
        role: "system",
        kind: "subagent",
        content: "Running follow-up",
        subagent: makeCard({ status: "running", revision: 5, steps: cappedSteps, stepCount: 72 }),
      },
    ]);
    expect(controller.activeSubagent.value?.stepCount).toBe(72);

    controller.syncFromParentMessages([
      {
        id: "subagent:subagent-11223344556677889900",
        role: "system",
        kind: "subagent",
        content: "Running follow-up",
        subagent: makeCard({ status: "running", revision: 6, steps: cappedSteps, stepCount: 80 }),
      },
    ]);
    expect(controller.activeSubagent.value?.stepCount).toBe(80);
  });

  it("propagates authoritative child detail and stale-running settlement back to parent cards without bogus 1.4s elapsedMs", async () => {
    vi.useFakeTimers();
    try {
      let capturedSocket: SubagentSocketLike | null = null;
      let parentMessages: ChatItem[] = [
        {
          id: "subagent:subagent-11223344556677889900",
          role: "system",
          kind: "subagent",
          content: "PR Clean-Room Reviewer",
          streaming: true,
          subagent: makeCard({
            status: "running",
            revision: 2,
            startedAt: 1_700_000_000_000,
          }),
        },
      ];
      const baseDetail = makeDetail({
        inFlight: false,
        session: {
          ...makeDetail().session,
          status: "running",
          revision: 2,
          startedAt: 1_700_000_000_000,
          updatedAt: 1_700_000_001_400,
          completedAt: null,
          elapsedMs: null,
        },
      });
      const fetchDetail = vi
        .fn()
        .mockResolvedValueOnce(baseDetail)
        .mockResolvedValueOnce(baseDetail);

      const controller = useSubagentThread({
        fetchDetail,
        createSocket: () => {
          capturedSocket = { connect: vi.fn(), close: vi.fn() };
          return capturedSocket;
        },
        onSubagentSync: (card) => {
          const next = mergeSubagentCardIntoParentMessages(parentMessages, card);
          if (next) parentMessages = next;
        },
      });

      await controller.openSubagent("proj-1", parentMessages[0]!.subagent!);
      capturedSocket!.onMessage?.({ type: "welcome", inFlight: false, latestSeq: 2 });
      await vi.advanceTimersByTimeAsync(60);

      // Both child header and parent card settle together to "failed" with streaming=false and no fabricated 1.4s duration.
      expect(controller.activeSubagent.value?.status).toBe("failed");
      expect(controller.activeSubagent.value?.elapsedMs).toBeUndefined();
      expect(parentMessages[0]?.streaming).toBe(false);
      expect(parentMessages[0]?.subagent?.status).toBe("failed");
      expect(parentMessages[0]?.subagent?.elapsedMs).toBeUndefined();

      // Re-opening after server backfills the real completed transcript upgrades parent card too.
      fetchDetail.mockResolvedValueOnce(
        makeDetail({
          inFlight: false,
          session: {
            ...makeDetail().session,
            status: "completed",
            transcriptMode: "acp_bridged",
            revision: 12,
            startedAt: 1_700_000_000_000,
            completedAt: 1_700_000_480_000,
            elapsedMs: 480_000,
            summary: "Verdict: REJECT",
          },
        }),
      );
      await controller.openSubagent("proj-1", parentMessages[0]!.subagent!);
      expect(controller.activeSubagent.value?.status).toBe("completed");
      expect(parentMessages[0]?.streaming).toBe(false);
      expect(parentMessages[0]?.subagent?.status).toBe("completed");
      expect(parentMessages[0]?.subagent?.elapsedMs).toBe(480_000);
      expect(parentMessages[0]?.subagent?.transcriptMode).toBe("acp_bridged");

      // Stale lower revision, equal-revision running regression, or revisionless terminal update
      // must never overwrite a numbered terminal parent card.
      expect(
        mergeSubagentCardIntoParentMessages(
          parentMessages,
          makeCard({ status: "running", revision: 12 }),
        ),
      ).toBeNull();
      expect(
        mergeSubagentCardIntoParentMessages(
          parentMessages,
          makeCard({ status: "failed", revision: 5 }),
        ),
      ).toBeNull();
      expect(
        mergeSubagentCardIntoParentMessages(
          parentMessages,
          makeCard({ status: "failed", revision: undefined }),
        ),
      ).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });
});
