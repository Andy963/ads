import { afterEach, describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";
import { nextTick, ref } from "vue";

import MainChatMessageList from "../components/MainChatMessageList.vue";
import { createProjectRuntime } from "../app/projectRuntime";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import { createTranscriptCache, transcriptCacheKey } from "../app/transcriptCache";
import { mergeHistoryFromServer } from "../lib/chat_sync";
import type { ChatItem } from "../app/controllerTypes";
import { formatTurnTimingLabel } from "../lib/workDuration";

function createTestHarness() {
  const rt = createProjectRuntime({ maxLiveActivitySteps: 10 });
  rt.projectSessionId = "proj-777";
  rt.chatSessionId = "acopilot";
  rt.laneGeneration = 1;

  let seq = 0;
  const pushMessageBeforeLive = (msg: Partial<ChatItem>) => {
    const item: ChatItem = {
      id: msg.id ?? `m-${++seq}`,
      role: msg.role ?? "assistant",
      kind: msg.kind ?? "text",
      content: msg.content ?? "",
      ts: msg.ts,
      execution: msg.execution,
      turnTiming: msg.turnTiming,
      agentHandoff: msg.agentHandoff,
      streaming: msg.streaming,
    };
    rt.messages.value = [...rt.messages.value, item];
  };

  const applyResumeHistory = (serverHistory: ChatItem[], targetRt = rt, options?: { authoritative?: boolean }) => {
    if (options?.authoritative) {
      targetRt.messages.value = serverHistory;
      return;
    }
    targetRt.messages.value = mergeHistoryFromServer(targetRt.messages.value, serverHistory, "live-step");
  };

  const finalizeAssistant = (text: string) => {
    if (!text) return;
    rt.messages.value = [
      ...rt.messages.value,
      { id: `a-${++seq}`, role: "assistant", kind: "text", content: text, ts: Date.now() },
    ];
  };

  const handler = createWsMessageHandler({
    projects: { value: [] },
    pid: "proj-777",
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
    finalizeAssistant,
    finalizeCommandBlock: vi.fn(),
    flushQueuedPrompts: vi.fn(),
    enqueuePrompt: vi.fn(),
    ingestCommand: vi.fn(),
    ingestCommandActivity: vi.fn(),
    ingestExploredActivity: vi.fn(),
    pushMessageBeforeLive,
    threadReset: vi.fn(),
    upsertExecuteBlock: vi.fn(),
    upsertLiveActivity: vi.fn(),
    upsertStreamingDelta: vi.fn(),
    replaceStreamingText: vi.fn(),
  });

  return { rt, handler };
}

function mountList(messages: ChatItem[], serverClockOffsetMs = 0) {
  return mount(MainChatMessageList, {
    props: {
      messages,
      serverClockOffsetMs,
      copiedMessageId: null,
      formatMessageTs: () => "2026-11-30 07:30",
      liveStepExpanded: false,
      liveStepHasOverflow: false,
      liveStepCanToggleExpanded: false,
      liveStepOutlineItems: [],
      liveStepOutlineHiddenCount: 0,
      liveStepCollapsedTrivialOutline: false,
    },
    global: { stubs: { MarkdownContent: true, MainChatPendingImageViewer: true } },
  });
}

afterEach(() => {
  vi.useRealTimers();
  localStorage.clear();
});

describe("turn work duration tracking & UI", () => {
  it("restores live startedAt on mid-turn reconnect using welcome.serverNowMs and settles on result", async () => {
    vi.useFakeTimers();
    const clientNow = 1_700_000_020_000;
    // Server clock is 5s ahead of client clock.
    const serverNow = clientNow + 5_000;
    const executionStartedAt = serverNow - 12_000;
    vi.setSystemTime(clientNow);

    const { rt, handler } = createTestHarness();

    handler({
      type: "welcome",
      sessionId: "proj-777",
      chatSessionId: "acopilot",
      inFlight: true,
      serverNowMs: serverNow,
    });
    expect(rt.serverClockOffsetMs?.value).toBe(5_000);

    // Bootstrap history has a legacy turn (no timing) and the currently running turn.
    handler({
      type: "history",
      items: [
        {
          role: "user",
          text: "legacy question",
          ts: executionStartedAt - 60_000,
          kind: "client_message_id:legacy-turn-1;prompt_meta:agent=codex",
        },
        { role: "ai", text: "legacy reply", ts: executionStartedAt - 55_000 },
        {
          role: "user",
          text: "running task",
          ts: executionStartedAt - 30_000, // queued 30s earlier
          kind: `client_message_id:run-turn-1;prompt_meta:agent=codex,started_at=${executionStartedAt}`,
        },
      ],
    });
    handler({
      type: "prompt_queue_snapshot",
      entries: [
        {
          clientMessageId: "run-turn-1",
          status: "running",
          laneGeneration: 1,
          createdAt: executionStartedAt - 30_000,
          startedAt: executionStartedAt,
        },
      ],
    });

    const runningUser = rt.messages.value.find((m) => m.id === "run-turn-1");
    expect(runningUser?.turnTiming).toEqual({
      startedAt: executionStartedAt,
      status: "running",
    });
    const legacyUser = rt.messages.value.find((m) => m.id === "legacy-turn-1");
    expect(legacyUser?.turnTiming).toBeUndefined();

    const wrapper = mountList(rt.messages.value, rt.serverClockOffsetMs?.value ?? 0);
    // Only the running turn has a duration row; legacy turn omits it cleanly.
    const rows = wrapper.findAll('[data-testid="turn-duration-row"]');
    expect(rows).toHaveLength(1);
    expect(rows[0]!.attributes("data-turn-id")).toBe("run-turn-1");
    expect(rows[0]!.attributes("data-status")).toBe("running");
    expect(rows[0]!.text()).toBe(
      formatTurnTimingLabel({ startedAt: executionStartedAt, status: "running" }, clientNow, 5_000),
    );
    expect(rows[0]!.text()).toContain("12s");

    // Advance 3 seconds -> live ticker updates to 15s (not 45s queue wait!).
    vi.advanceTimersByTime(3_000);
    await nextTick();
    expect(wrapper.get('[data-testid="turn-duration-row"]').text()).toContain("15s");

    // Server completes turn -> settles in the same row slot.
    const completedAt = executionStartedAt + 15_400;
    handler({
      type: "result",
      ok: true,
      clientMessageId: "run-turn-1",
      output: "all done",
      startedAt: executionStartedAt,
      completedAt,
      elapsedMs: 15_400,
      outcome: "completed",
      ts: completedAt,
    });
    await wrapper.setProps({ messages: rt.messages.value });
    await nextTick();

    const settledRow = wrapper.get('[data-testid="turn-duration-row"]');
    expect(settledRow.attributes("data-status")).toBe("completed");
    expect(settledRow.text()).toBe(
      formatTurnTimingLabel({ startedAt: executionStartedAt, completedAt, elapsedMs: 15_400, status: "completed" }),
    );
    expect(settledRow.text()).toContain("15s");
    expect(settledRow.find(".turnDurationDot").exists()).toBe(false);

    wrapper.unmount();
  });

  it("settles stopped and failed turns accurately and restores settled durations from cold-start history", async () => {
    const { rt, handler } = createTestHarness();
    const start1 = 1_700_000_100_000;
    const end1 = start1 + 4_200;

    // Live send -> user bubble created optimistically without timing (must not start ticking early).
    rt.messages.value = [
      { id: "turn-stop-1", role: "user", kind: "text", content: "long job", ts: start1 - 10_000 },
    ];
    expect(rt.messages.value[0]!.turnTiming).toBeUndefined();

    // Execution actually starts -> prompt_queue running + in_flight attach startedAt.
    handler({
      type: "prompt_queue",
      entry: {
        clientMessageId: "turn-stop-1",
        status: "running",
        laneGeneration: 1,
        createdAt: start1 - 10_000,
        startedAt: start1,
      },
    });
    handler({
      type: "in_flight",
      inFlight: true,
      clientMessageId: "turn-stop-1",
      startedAt: start1,
    });
    expect(rt.messages.value[0]!.turnTiming).toEqual({ startedAt: start1, status: "running" });

    // User interrupts the turn.
    handler({
      type: "error",
      clientMessageId: "turn-stop-1",
      message: "已中断，输出可能不完整",
      aborted: true,
      outcome: "stopped",
      startedAt: start1,
      completedAt: end1,
      elapsedMs: 4_200,
      ts: end1,
      errorInfo: { code: "turn_cancelled", retryable: false, needsReset: false },
    });
    expect(rt.messages.value[0]!.turnTiming).toEqual({
      startedAt: start1,
      completedAt: end1,
      elapsedMs: 4_200,
      status: "stopped",
    });

    // Cold-start reload on a fresh runtime restores settled completed, stopped, and failed turns from history.
    const cold = createTestHarness();
    cold.handler({ type: "welcome", inFlight: false, serverNowMs: end1 + 10_000 });
    cold.handler({
      type: "history",
      authoritative: true,
      items: [
        {
          role: "user",
          text: "completed turn",
          ts: 1000,
          kind: "client_message_id:cm-done-1;prompt_meta:agent=codex,started_at=5000,completed_at=2376000,outcome=completed",
        },
        { role: "ai", text: "finished", ts: 2376000 },
        {
          role: "user",
          text: "stopped turn",
          ts: 3000000,
          kind: "client_message_id:cm-stop-2;prompt_meta:started_at=3005000,completed_at=3009200,outcome=stopped",
        },
        {
          role: "user",
          text: "failed turn",
          ts: 4000000,
          kind: "client_message_id:cm-fail-3;prompt_meta:started_at=4001000,completed_at=4001450,outcome=failed",
        },
        {
          role: "user",
          text: "legacy turn",
          ts: 5000000,
          kind: "client_message_id:cm-legacy-4;prompt_meta:agent=codex,model=gpt-5",
        },
      ],
    });

    const wrapper = mountList(cold.rt.messages.value, 0);
    const rows = wrapper.findAll('[data-testid="turn-duration-row"]');
    expect(rows).toHaveLength(3);
    expect(rows[0]!.attributes("data-turn-id")).toBe("cm-done-1");
    expect(rows[0]!.attributes("data-status")).toBe("completed");
    expect(rows[0]!.text()).toContain("39m 31s");
    expect(rows[1]!.attributes("data-turn-id")).toBe("cm-stop-2");
    expect(rows[1]!.attributes("data-status")).toBe("stopped");
    expect(rows[1]!.text()).toContain("4.2s");
    expect(rows[2]!.attributes("data-turn-id")).toBe("cm-fail-3");
    expect(rows[2]!.attributes("data-status")).toBe("failed");
    expect(rows[2]!.text()).toContain("450ms");
    wrapper.unmount();
  });

  it("merges server-settled turnTiming over local running state and drops stale running timing in transcriptCache", () => {
    const local: ChatItem[] = [
      {
        id: "cm-merge-1",
        role: "user",
        kind: "text",
        content: "hello",
        ts: 1000,
        turnTiming: { startedAt: 2000, status: "running" },
      },
    ];
    const server: ChatItem[] = [
      {
        id: "cm-merge-1",
        role: "user",
        kind: "text",
        content: "hello",
        ts: 1000,
        turnTiming: { startedAt: 2000, completedAt: 5500, elapsedMs: 3500, status: "completed" },
      },
      { id: "h-a-1", role: "assistant", kind: "text", content: "world", ts: 5500 },
    ];
    const merged = mergeHistoryFromServer(local, server, "live-step");
    expect(merged[0]?.turnTiming).toEqual({
      startedAt: 2000,
      completedAt: 5500,
      elapsedMs: 3500,
      status: "completed",
    });

    // Transcript cache keeps settled timing but drops stale running timing on cold restore.
    const cache = createTranscriptCache();
    cache.setOwner("user-777");
    const scope = {
      projectId: "p-1",
      sessionId: "s-1",
      chatSessionId: "acopilot",
      workspace: "/tmp/ws",
      lane: "acopilot" as const,
    };
    const key = transcriptCacheKey("user-777", scope);
    localStorage.setItem(
      key,
      JSON.stringify({
        version: 1,
        key,
        messages: [
          {
            id: "cm-settled-1",
            role: "user",
            kind: "text",
            content: "done",
            ts: 100,
            turnTiming: { startedAt: 100, completedAt: 2600, elapsedMs: 2500, status: "completed" },
          },
          {
            id: "cm-stale-run-2",
            role: "user",
            kind: "text",
            content: "was running",
            ts: 3000,
            turnTiming: { startedAt: 3100, status: "running" },
          },
        ],
        cursor: 10,
        generation: 1,
        complete: false,
        viewport: null,
        savedAt: Date.now(),
      }),
    );
    const restored = createProjectRuntime({ maxLiveActivitySteps: 5 });
    restored.serverClockOffsetMs = ref(0);
    cache.attach(restored, scope);
    expect(restored.messages.value[0]?.turnTiming).toEqual({
      startedAt: 100,
      completedAt: 2600,
      elapsedMs: 2500,
      status: "completed",
    });
    expect(restored.messages.value[1]?.turnTiming).toBeUndefined();
    cache.dispose();
  });

  it("classifies aborted agent_handoff turns as stopped live and preserves persisted stopped timing across agent_message_snapshot reload", () => {
    const live = createTestHarness();
    const startMs = 1_700_000_500_000;
    const stopMs = startMs + 3_400;

    // Live handoff starts running, then user stops it -> agent_message reports status="failed" with abort reason.
    live.handler({
      type: "agent_message",
      messageId: "review-verdict:job-abort-1",
      status: "running",
      transitionRevision: 2,
      text: "Verdict: REJECT on PR #783",
      createdAt: startMs - 5_000,
      updatedAt: startMs,
      startedAt: startMs,
    });
    expect(live.rt.messages.value[0]?.turnTiming).toEqual({
      startedAt: startMs,
      status: "running",
    });

    live.handler({
      type: "agent_message",
      messageId: "review-verdict:job-abort-1",
      status: "failed",
      transitionRevision: 3,
      lastError: "已中断，输出可能不完整",
      text: "Verdict: REJECT on PR #783",
      createdAt: startMs - 5_000,
      updatedAt: stopMs,
      startedAt: startMs,
    });
    expect(live.rt.messages.value[0]?.turnTiming).toEqual({
      startedAt: startMs,
      completedAt: stopMs,
      elapsedMs: 3_400,
      status: "stopped",
    });

    // Reload: history restores runner-authoritative stopped timing, then agent_message_snapshot arrives
    // with coarser DB updatedAt and status="failed"; settled timing from history must be preserved.
    const reloaded = createTestHarness();
    reloaded.handler({ type: "welcome", inFlight: false, serverNowMs: stopMs + 5_000 });
    reloaded.handler({
      type: "history",
      authoritative: true,
      items: [
        {
          role: "user",
          text: "Verdict: REJECT on PR #783",
          ts: startMs - 5_000,
          kind: `client_message_id:review-verdict:job-abort-1;prompt_meta:origin=agent,started_at=${startMs},completed_at=${stopMs},outcome=stopped`,
        },
      ],
    });
    reloaded.handler({
      type: "agent_message_snapshot",
      entries: [
        {
          messageId: "review-verdict:job-abort-1",
          status: "failed",
          transitionRevision: 3,
          lastError: "已中断，输出可能不完整",
          text: "Verdict: REJECT on PR #783",
          createdAt: startMs - 5_000,
          updatedAt: stopMs + 250,
          startedAt: startMs,
        },
      ],
    });
    expect(reloaded.rt.messages.value[0]?.turnTiming).toEqual({
      startedAt: startMs,
      completedAt: stopMs,
      elapsedMs: 3_400,
      status: "stopped",
    });

    // Retrying the handoff with a new startedAt transitions cleanly back to running.
    const retryStartMs = stopMs + 10_000;
    reloaded.handler({
      type: "agent_message",
      messageId: "review-verdict:job-abort-1",
      status: "running",
      transitionRevision: 4,
      text: "Verdict: REJECT on PR #783",
      createdAt: startMs - 5_000,
      updatedAt: retryStartMs,
      startedAt: retryStartMs,
    });
    expect(reloaded.rt.messages.value[0]?.turnTiming).toEqual({
      startedAt: retryStartMs,
      status: "running",
    });
  });

  it("clears stuck working state and running turn timing on terminal prompt_queue and empty prompt_queue_snapshot", () => {
    const startMs = 1_700_000_500_000;
    const endMs = startMs + 6_200;

    // Case 1: Reconnect landed between result persistence and prompt_queue completion:
    // welcome reported inFlight=true, history already included the AI reply,
    // prompt_queue_snapshot still showed the turn as running, and then
    // prompt_queue(completed) arrives as the sole live terminal frame.
    const fromQueue = createTestHarness();
    fromQueue.handler({ type: "welcome", inFlight: true, serverNowMs: endMs });
    fromQueue.handler({
      type: "history",
      authoritative: true,
      items: [
        {
          role: "user",
          text: "reply via agy",
          ts: startMs - 1_000,
          kind: "client_message_id:turn-race-1;prompt_meta:agent=agy",
        },
        { role: "ai", text: "finished answer", ts: endMs },
      ],
    });
    fromQueue.handler({
      type: "prompt_queue_snapshot",
      entries: [
        {
          clientMessageId: "turn-race-1",
          status: "running",
          laneGeneration: 1,
          createdAt: startMs - 1_000,
          startedAt: startMs,
        },
      ],
    });
    expect(fromQueue.rt.busy.value).toBe(true);
    expect(fromQueue.rt.turnInFlight).toBe(true);
    expect(fromQueue.rt.messages.value[0]?.turnTiming?.status).toBe("running");

    fromQueue.handler({
      type: "prompt_queue",
      seq: 51,
      entry: {
        clientMessageId: "turn-race-1",
        status: "completed",
        laneGeneration: 1,
        startedAt: startMs,
        completedAt: endMs,
      },
      entries: [],
    });

    expect(fromQueue.rt.busy.value).toBe(false);
    expect(fromQueue.rt.turnInFlight).toBe(false);
    expect(fromQueue.rt.laneStatus.value).toBeNull();
    expect(fromQueue.rt.messages.value[0]?.turnTiming).toEqual({
      startedAt: startMs,
      completedAt: endMs,
      elapsedMs: 6_200,
      status: "completed",
    });
    // Stale pre-terminal delta carrying afterSeq <= 51 must be fenced off.
    fromQueue.handler({ type: "delta", delta: "stale trailing chunk", afterSeq: 50 });
    expect(fromQueue.rt.busy.value).toBe(false);
    expect(fromQueue.rt.turnInFlight).toBe(false);

    // Case 2: welcome reported inFlight=true (or a previous running timing survived),
    // then prompt_queue_snapshot arrives with zero running entries.
    const fromSnapshot = createTestHarness();
    fromSnapshot.handler({ type: "welcome", inFlight: true, serverNowMs: endMs });
    fromSnapshot.handler({
      type: "history",
      authoritative: true,
      items: [
        {
          role: "user",
          text: "reply via agy 2",
          ts: startMs - 1_000,
          kind: "client_message_id:turn-race-2;prompt_meta:agent=agy",
        },
        { role: "ai", text: "finished answer 2", ts: endMs },
      ],
    });
    fromSnapshot.handler({
      type: "in_flight",
      inFlight: true,
      clientMessageId: "turn-race-2",
      startedAt: startMs,
    });
    expect(fromSnapshot.rt.busy.value).toBe(true);
    expect(fromSnapshot.rt.turnInFlight).toBe(true);
    expect(fromSnapshot.rt.messages.value[0]?.turnTiming?.status).toBe("running");

    fromSnapshot.handler({
      type: "prompt_queue_snapshot",
      entries: [],
    });

    expect(fromSnapshot.rt.busy.value).toBe(false);
    expect(fromSnapshot.rt.turnInFlight).toBe(false);
    expect(fromSnapshot.rt.laneStatus.value).toBeNull();
    expect(fromSnapshot.rt.messages.value[0]?.turnTiming).toBeUndefined();

    // Case 3: prompt_queue(completed) for turn A while turn B is already running in `entries`
    // must keep working state active for turn B.
    const nextRunning = createTestHarness();
    nextRunning.handler({ type: "welcome", inFlight: true, serverNowMs: endMs });
    nextRunning.handler({
      type: "history",
      authoritative: true,
      items: [
        {
          role: "user",
          text: "first",
          ts: startMs - 2_000,
          kind: "client_message_id:turn-a;prompt_meta:agent=agy",
        },
        { role: "ai", text: "first reply", ts: endMs },
        {
          role: "user",
          text: "second",
          ts: endMs + 100,
          kind: "client_message_id:turn-b;prompt_meta:agent=agy",
        },
      ],
    });
    nextRunning.handler({
      type: "prompt_queue_snapshot",
      entries: [
        {
          clientMessageId: "turn-b",
          status: "running",
          laneGeneration: 1,
          createdAt: endMs + 100,
          startedAt: endMs + 200,
        },
      ],
    });
    nextRunning.handler({
      type: "prompt_queue",
      seq: 60,
      entry: {
        clientMessageId: "turn-a",
        status: "completed",
        laneGeneration: 1,
        startedAt: startMs,
        completedAt: endMs,
      },
      entries: [
        {
          clientMessageId: "turn-b",
          status: "running",
          laneGeneration: 1,
          startedAt: endMs + 200,
        },
      ],
    });

    expect(nextRunning.rt.busy.value).toBe(true);
    expect(nextRunning.rt.turnInFlight).toBe(true);
    expect(nextRunning.rt.messages.value.find((m) => m.id === "turn-a")?.turnTiming?.status).toBe("completed");
    expect(nextRunning.rt.messages.value.find((m) => m.id === "turn-b")?.turnTiming?.status).toBe("running");

    // Case 4: prompt_queue(failed) reconciles idle state, settles failed timing, and preserves error status.
    const fromFailed = createTestHarness();
    fromFailed.handler({ type: "welcome", inFlight: true, serverNowMs: endMs });
    fromFailed.rt.laneStatus.value = { kind: "error", message: "Backend failed" };
    fromFailed.handler({
      type: "history",
      authoritative: true,
      items: [
        {
          role: "user",
          text: "failing prompt",
          ts: startMs - 1_000,
          kind: `client_message_id:turn-fail-1;prompt_meta:agent=agy,started_at=${startMs}`,
        },
      ],
    });
    fromFailed.handler({
      type: "prompt_queue",
      seq: 70,
      entry: {
        clientMessageId: "turn-fail-1",
        status: "failed",
        lastError: "Upstream crashed",
        laneGeneration: 1,
        startedAt: startMs,
        completedAt: endMs,
      },
      entries: [],
    });

    expect(fromFailed.rt.busy.value).toBe(false);
    expect(fromFailed.rt.turnInFlight).toBe(false);
    expect(fromFailed.rt.laneStatus.value).toEqual({ kind: "error", message: "Backend failed" });
    expect(fromFailed.rt.messages.value[0]?.turnTiming).toEqual({
      startedAt: startMs,
      completedAt: endMs,
      elapsedMs: 6_200,
      status: "failed",
    });

    // Case 5: Consecutive prompt P2 dispatched with pendingAckClientMessageId="P2" after P1's
    // result arrived must NOT be clobbered when P1's trailing prompt_queue(completed, entries: []) lands.
    const consecutive = createTestHarness();
    consecutive.rt.messages.value = [
      { id: "turn-p1", role: "user", kind: "text", content: "first", ts: startMs - 1_000 },
      { id: "a-p1", role: "assistant", kind: "text", content: "first reply", ts: endMs },
      { id: "turn-p2", role: "user", kind: "text", content: "second", ts: endMs + 10 },
      { id: "stream-p2", role: "assistant", kind: "text", content: "", streaming: true, ts: endMs + 10 },
    ];
    consecutive.rt.busy.value = true;
    consecutive.rt.turnInFlight = true;
    consecutive.rt.pendingAckClientMessageId = "turn-p2";
    consecutive.rt.laneStatus.value = { kind: "progress", message: "正在发送…" };

    consecutive.handler({
      type: "prompt_queue",
      seq: 80,
      entry: {
        clientMessageId: "turn-p1",
        status: "completed",
        laneGeneration: 1,
        startedAt: startMs,
        completedAt: endMs,
      },
      entries: [],
    });

    expect(consecutive.rt.busy.value).toBe(true);
    expect(consecutive.rt.turnInFlight).toBe(true);
    expect(consecutive.rt.pendingAckClientMessageId).toBe("turn-p2");
    expect(consecutive.rt.laneStatus.value).toEqual({ kind: "progress", message: "正在发送…" });
    expect(consecutive.rt.messages.value.find((m) => m.id === "turn-p1")?.turnTiming).toEqual({
      startedAt: startMs,
      completedAt: endMs,
      elapsedMs: 6_200,
      status: "completed",
    });

    // Case 6: Prompt P1 dispatched between welcome(inFlight: false) and prompt_queue_snapshot([])
    // must keep working state active while awaiting server ack.
    const preSnapshot = createTestHarness();
    preSnapshot.handler({ type: "welcome", inFlight: false, serverNowMs: endMs });
    preSnapshot.rt.messages.value = [
      { id: "turn-pending-1", role: "user", kind: "text", content: "new prompt", ts: endMs + 20 },
      { id: "stream-pending-1", role: "assistant", kind: "text", content: "", streaming: true, ts: endMs + 20 },
    ];
    preSnapshot.rt.busy.value = true;
    preSnapshot.rt.turnInFlight = true;
    preSnapshot.rt.pendingAckClientMessageId = "turn-pending-1";

    preSnapshot.handler({
      type: "prompt_queue_snapshot",
      entries: [],
    });

    expect(preSnapshot.rt.busy.value).toBe(true);
    expect(preSnapshot.rt.turnInFlight).toBe(true);
    expect(preSnapshot.rt.pendingAckClientMessageId).toBe("turn-pending-1");
  });
});
