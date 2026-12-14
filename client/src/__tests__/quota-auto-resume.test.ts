import { afterEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { createChatActions } from "../app/chat";
import { createAppContext, type AppContext } from "../app/controller";
import { createLaneActions } from "../app/laneActions";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import MainChatComposerPanel from "../components/MainChatComposerPanel.vue";
import MainChatModelSelectors from "../components/MainChatModelSelectors.vue";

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

    // Rescheduled quota_reset frame updates both queue card and active laneStatus notice.
    const rescheduledAtMs = resumeAtMs + 15 * 60 * 1000;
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
        notBeforeMs: rescheduledAtMs,
        resumeOrigin: "quota_reset",
        resumeMode: "continue_session",
        resumeAttempt: 1,
        maxResumeAttempts: 2,
      },
    });
    expect(rt.queuedPrompts.value[0]?.notBeforeMs).toBe(rescheduledAtMs);
    expect(rt.laneStatus.value?.message).toContain("自动恢复");

    // Passive sync model_override result preserves the active auto-resume notice.
    handleWs({
      type: "result",
      ok: true,
      kind: "model_override",
      source: "sync",
      model: "gemini-3-pro",
      model_display_name: "Gemini 3 Pro",
      model_reasoning_effort: "high",
    });
    expect(rt.laneStatus.value?.message).toContain("自动恢复");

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

    // Automatic transition to running clears the auto-resume laneStatus notice.
    rt.laneStatus.value = { kind: "info", message: "额度已耗尽，将于 12:30 自动恢复" };
    handleWs({
      type: "prompt_queue",
      entry: {
        clientMessageId: "quota-resume:abc",
        status: "running",
        position: 1,
        laneGeneration: 1,
        attempts: 1,
        resumeOrigin: "quota_reset",
      },
    });
    expect(rt.laneStatus.value).toBeNull();
    expect(rt.queuedPrompts.value).toHaveLength(0);

    // Any other prompt transitioning to running on the same generation also clears stale auto-resume status.
    rt.laneStatus.value = { kind: "info", message: "额度已耗尽，将于 12:30 自动恢复" };
    handleWs({
      type: "prompt_queue",
      entry: {
        clientMessageId: "user-followup-1",
        status: "running",
        position: 1,
        laneGeneration: 1,
        attempts: 1,
      },
    });
    expect(rt.laneStatus.value).toBeNull();

    // Clicking Retry now sends promotePrompt over WS when connected.
    rt.queuedPrompts.value = [
      {
        id: "server-quota-resume:manual",
        clientMessageId: "quota-resume:manual",
        text: "Auto-resumed after Antigravity quota reset",
        images: [],
        createdAt: Date.now(),
        deliveryStatus: "queued",
        serverQueueTracked: true,
        notBeforeMs: resumeAtMs,
        resumeOrigin: "quota_reset",
      },
    ];
    rt.laneStatus.value = { kind: "info", message: "额度已耗尽，将于 12:30 自动恢复" };
    chat.promoteQueuedPrompt("server-quota-resume:manual", rt);
    expect(promotePrompt).toHaveBeenCalledWith("quota-resume:manual");
    expect(rt.laneStatus.value).toBeNull();

    // Server cancellation removes the card cleanly.
    rt.laneStatus.value = { kind: "info", message: "额度已耗尽，将于 12:30 自动恢复" };
    handleWs({
      type: "prompt_queue_cancelled",
      clientMessageId: "quota-resume:manual",
      laneGeneration: 1,
    });
    expect(rt.queuedPrompts.value).toHaveLength(0);
    expect(rt.laneStatus.value).toBeNull();
  });

  it("tags passive selector normalization syncs with source='sync' while keeping explicit user model switches untagged", async () => {
    const ctx = createAppContext({
      api: {} as AppContext["api"],
      wsFactory: () => ({}) as ReturnType<AppContext["wsFactory"]>,
    });
    const chat = createChatActions(ctx as AppContext);
    const actions = createLaneActions(
      { ...ctx, ...chat } as AppContext & ReturnType<typeof createChatActions>,
      {
        connectWs: vi.fn(async () => {}),
        connectAcopilotWs: vi.fn(async () => {}),
      },
    );
    const rt = ctx.activeAcopilotRuntime.value;
    rt.projectSessionId = "default";
    rt.chatSessionId = "acopilot";
    rt.activeAgentId.value = "agy";
    rt.laneStatus.value = { kind: "info", message: "额度已耗尽，将于 14:30 自动恢复" };
    const send = vi.fn(() => true);
    rt.ws = { send } as unknown as typeof rt.ws;

    const agyModels = [
      {
        id: "agy:gemini-3-pro",
        modelId: "gemini-3-pro",
        displayName: "Gemini 3 Pro",
        provider: "antigravity",
        isEnabled: true,
        isDefault: true,
      },
      {
        id: "agy:claude-sonnet-4",
        modelId: "claude-sonnet-4",
        displayName: "Claude Sonnet 4",
        provider: "antigravity",
        isEnabled: true,
        isDefault: false,
      },
    ];
    ctx.models.value = agyModels;

    // Mounting MainChatModelSelectors with unset modelId ("auto") triggers passive normalization.
    const wrapper = mount(MainChatModelSelectors, {
      props: {
        agents: [{ id: "agy", name: "Antigravity", ready: true }],
        activeAgentId: "agy",
        models: agyModels,
        modelId: "auto",
        modelReasoningEffort: "high",
        connected: true,
        busy: false,
        inputLocked: false,
        onSetModel: (modelId: string) => actions.setAcopilotModelId(modelId),
        onSetReasoningEffort: (effort: string) => actions.setAcopilotModelReasoningEffort(effort),
      },
    });
    await flushPromises();

    expect(send).toHaveBeenCalledWith(
      "model_override",
      { model: "agy:gemini-3-pro", model_reasoning_effort: "high", source: "sync" },
      { clientMessageId: expect.any(String) },
    );
    expect(rt.laneStatus.value?.message).toContain("自动恢复");

    // Explicit user selection omits source="sync" so server treats it as an intervention.
    send.mockClear();
    await wrapper.setProps({ modelId: "agy:gemini-3-pro" });
    const selectEl = wrapper.get('[data-testid="chat-model-select"]');
    await selectEl.setValue("agy:claude-sonnet-4");
    await flushPromises();

    expect(send).toHaveBeenCalledWith(
      "model_override",
      { model: "agy:claude-sonnet-4", model_reasoning_effort: "high" },
      { clientMessageId: expect.any(String) },
    );
    wrapper.unmount();
  });

  it("renders local resume time, Retry now, Cancel buttons, and disables Retry now when offline", async () => {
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
    expect(retryBtn.attributes("disabled")).toBeUndefined();
    await retryBtn.trigger("click");
    expect(wrapper.emitted("promoteQueued")).toEqual([["server-quota-resume:1"]]);

    const cancelBtn = wrapper.get('[data-testid="quota-cancel-server-quota-resume:1"]');
    await cancelBtn.trigger("click");
    expect(wrapper.emitted("removeQueued")).toEqual([["server-quota-resume:1"]]);

    await wrapper.setProps({ connected: false });
    await flushPromises();
    expect(
      wrapper.get('[data-testid="quota-retry-now-server-quota-resume:1"]').attributes("disabled"),
    ).toBeDefined();

    wrapper.unmount();
  });
});
