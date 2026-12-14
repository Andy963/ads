import { afterEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { createChatActions } from "../app/chat";
import { createAppContext, type AppContext } from "../app/controller";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import MainChatComposerPanel from "../components/MainChatComposerPanel.vue";

describe("Antigravity quota auto-resume UI and WebSocket state", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("tracks delayed quota-resume queue metadata, lane pause status, promotion, and cancellation", () => {
    const ctx = createAppContext({
      api: {} as AppContext["api"],
      wsFactory: () => ({}) as ReturnType<AppContext["wsFactory"]>,
    });
    const chat = createChatActions(ctx as AppContext);
    const rt = ctx.getAcopilotRuntime("default");
    rt.projectSessionId = "default";
    rt.chatSessionId = "acopilot";
    rt.connected.value = true;
    rt.turnInFlight = true;
    rt.busy.value = true;
    rt.laneGeneration = 1;
    const promotePrompt = vi.fn();
    const cancelPrompt = vi.fn();
    rt.ws = {
      send: vi.fn(),
      promotePrompt,
      cancelPrompt,
    } as unknown as typeof rt.ws;
    rt.messages.value = [
      { id: "cm-1", role: "user", kind: "text", content: "implement feature", ts: 1000 },
    ];

    const handleWs = createWsMessageHandler({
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
      commandKeyForWsEvent: chat.commandKeyForWsEvent,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: chat.flushQueuedPrompts,
      enqueuePrompt: chat.enqueuePrompt,
      markPromptCancelled: chat.markPromptCancelled,
      markPromptConsumed: chat.markPromptConsumed,
      markPromptRetired: chat.markPromptRetired,
      removeQueuedPrompt: chat.removeQueuedPrompt,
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

    const resumeAtMs = Date.now() + 2 * 60 * 60 * 1000;

    handleWs({
      type: "result",
      ok: true,
      clientMessageId: "cm-1",
      output: "Partial output saved.",
      quotaPaused: true,
      quotaResetAtMs: resumeAtMs - 30_000,
      resumeAtMs,
      resumeMode: "continue_session",
      resumeAttempt: 1,
      maxResumeAttempts: 2,
      ts: Date.now(),
    });

    expect(rt.busy.value).toBe(false);
    expect(rt.laneStatus.value?.kind).toBe("info");
    expect(rt.laneStatus.value?.message).toContain("自动恢复");

    handleWs({
      type: "prompt_queue",
      entry: {
        clientMessageId: "quota-resume:abc",
        text: "Auto-resumed after Antigravity quota reset",
        status: "queued",
        position: 1,
        laneGeneration: 1,
        attempts: 0,
        createdAt: Date.now(),
        updatedAt: Date.now(),
        notBeforeMs: resumeAtMs,
        resumeOrigin: "quota_reset",
        resumeMode: "continue_session",
        resumeAttempt: 1,
        maxResumeAttempts: 2,
        quotaResetNotice: "⚠ Individual quota reached. Resets in 2h.",
      },
    });

    expect(rt.queuedPrompts.value).toHaveLength(1);
    const card = rt.queuedPrompts.value[0]!;
    expect(card.notBeforeMs).toBe(resumeAtMs);
    expect(card.resumeOrigin).toBe("quota_reset");
    expect(card.resumeMode).toBe("continue_session");
    expect(card.resumeAttempt).toBe(1);
    expect(card.maxResumeAttempts).toBe(2);

    // Server promotion frame clears notBeforeMs on the existing entry.
    handleWs({
      type: "prompt_queue",
      entry: {
        clientMessageId: "quota-resume:abc",
        text: "Auto-resumed after Antigravity quota reset",
        status: "queued",
        position: 1,
        laneGeneration: 1,
        attempts: 0,
        createdAt: card.createdAt,
        updatedAt: Date.now(),
        resumeOrigin: "quota_reset",
        resumeMode: "continue_session",
        resumeAttempt: 1,
        maxResumeAttempts: 2,
      },
    });
    expect(rt.queuedPrompts.value[0]?.notBeforeMs).toBeUndefined();

    // Clicking Retry now sends promotePrompt over WS.
    chat.promoteQueuedPrompt(card.id, rt);
    expect(promotePrompt).toHaveBeenCalledWith("quota-resume:abc");
    expect(rt.laneStatus.value).toBeNull();

    // Server cancellation removes the card cleanly.
    rt.laneStatus.value = { kind: "info", message: "额度已耗尽，将于 12:30 自动恢复" };
    handleWs({
      type: "prompt_queue_cancelled",
      clientMessageId: "quota-resume:abc",
      laneGeneration: 1,
    });
    expect(rt.queuedPrompts.value).toHaveLength(0);
    expect(rt.laneStatus.value).toBeNull();
  });

  it("renders local resume time, Retry now, and Cancel buttons in MainChatComposerPanel", async () => {
    const resumeAtMs = Date.now() + 90 * 60 * 1000;
    const expectedDate = new Date(resumeAtMs);
    const expectedTime = `${String(expectedDate.getHours()).padStart(2, "0")}:${String(
      expectedDate.getMinutes(),
    ).padStart(2, "0")}`;

    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [
          {
            id: "server-quota-resume:1",
            text: "Auto-resumed after Antigravity quota reset",
            imagesCount: 0,
            deliveryStatus: "queued",
            notBeforeMs: resumeAtMs,
            resumeOrigin: "quota_reset",
            resumeMode: "continue_session",
            resumeAttempt: 1,
            maxResumeAttempts: 2,
          },
        ],
        pendingImages: [],
        connected: true,
        busy: false,
      },
    });
    await flushPromises();

    const item = wrapper.get('[data-testid="quota-resume-item"]');
    expect(item.text()).toContain("自动恢复");
    expect(item.text()).toContain("1/2");
    expect(item.text()).toContain(expectedTime);

    const retryBtn = wrapper.get('[data-testid="quota-retry-now-server-quota-resume:1"]');
    await retryBtn.trigger("click");
    expect(wrapper.emitted("promoteQueued")).toEqual([["server-quota-resume:1"]]);

    const cancelBtn = wrapper.get('[data-testid="quota-cancel-server-quota-resume:1"]');
    await cancelBtn.trigger("click");
    expect(wrapper.emitted("removeQueued")).toEqual([["server-quota-resume:1"]]);

    wrapper.unmount();
  });
});
