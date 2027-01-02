import { mount } from "@vue/test-utils";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { createAppContext, type AppContext } from "../app/controller";
import { createChatActions } from "../app/chat";
import { createLaneActions } from "../app/laneActions";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import MainChatComposerPanel from "../components/MainChatComposerPanel.vue";
import SessionResumePicker from "../components/SessionResumePicker.vue";
import {
  formatContextTokens,
  formatContextUsageBadge,
  normalizeLaneContextUsage,
} from "../lib/contextUsage";

function setupWs() {
  const ctx = createAppContext();
  const chat = createChatActions(ctx as AppContext);
  const rt = ctx.getAcopilotRuntime("default");
  rt.projectSessionId = "default";
  rt.chatSessionId = "acopilot";
  const send = vi.fn();
  const handler = createWsMessageHandler({
    projects: ctx.projects,
    pid: "default",
    rt,
    preferenceLane: "acopilot",
    wsInstance: { send },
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
  return { rt, handler };
}

describe("contextUsage formatting helpers", () => {
  it("formats compact token counts across scales", () => {
    expect(formatContextTokens(850)).toBe("850");
    expect(formatContextTokens(4_200)).toBe("4.2k");
    expect(formatContextTokens(45_618)).toBe("45.6k");
    expect(formatContextTokens(374_109)).toBe("374k");
    expect(formatContextTokens(1_048_576)).toBe("1M");
    expect(formatContextTokens(1_250_000)).toBe("1.3M");
  });

  it("normalizes valid usage payloads and rejects empty, zero, or sub-unit fractional usage", () => {
    expect(normalizeLaneContextUsage(null)).toBeNull();
    expect(normalizeLaneContextUsage({ used: 0, size: 200_000 })).toBeNull();
    expect(normalizeLaneContextUsage({ used: 0.5, size: 200_000 })).toBeNull();
    expect(normalizeLaneContextUsage({ used: "0.9", size: 200_000 })).toBeNull();
    expect(normalizeLaneContextUsage({ used: null, size: 200_000 })).toBeNull();
    expect(
      normalizeLaneContextUsage({ used: 374_109, size: 1_048_576, model: " gemini-4-neon " }),
    ).toEqual({
      used: 374_109,
      size: 1_048_576,
      model: "gemini-4-neon",
    });
    expect(normalizeLaneContextUsage({ used: 120_000, size: 0.4 })).toEqual({
      used: 120_000,
      size: null,
    });
  });

  it("computes tone thresholds and fallback labels when context size is unknown", () => {
    const normal = formatContextUsageBadge({ used: 374_109, size: 1_048_576, model: "gemini-4-neon" });
    expect(normal?.percent).toBe(36);
    expect(normal?.tone).toBe("normal");
    expect(normal?.label).toBe("374k / 1M · 36%");
    expect(normal?.compactLabel).toBe("374k/1M (36%)");

    const warn = formatContextUsageBadge({ used: 150_000, size: 200_000 });
    expect(warn?.percent).toBe(75);
    expect(warn?.tone).toBe("warn");

    const danger = formatContextUsageBadge({ used: 239_200, size: 258_400 });
    expect(danger?.percent).toBe(93);
    expect(danger?.tone).toBe("danger");

    const usedOnly = formatContextUsageBadge({ used: 160_978, size: null, model: "gemini-4-neon-xhigh" });
    expect(usedOnly?.percent).toBeNull();
    expect(usedOnly?.barWidth).toBeNull();
    expect(usedOnly?.label).toBe("161k ctx");
    expect(usedOnly?.tooltip).toContain("160,978");
  });
});

describe("wsMessage contextUsage lifecycle", () => {
  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
  });

  it("hydrates from welcome, updates from matching live usage, ignores cross-runtime usage, and clears on reset/agent switch", () => {
    const { rt, handler } = setupWs();

    handler({
      type: "welcome",
      chatSessionId: "acopilot",
      threadId: "codex-1",
      contextMode: "thread_resumed",
      inFlight: false,
      activeAgentId: "codex",
      contextUsage: { used: 45_618, size: 258_400, model: "gpt-5.4" },
    });
    expect(rt.contextUsage?.value).toEqual({ used: 45_618, size: 258_400, model: "gpt-5.4" });

    // Cross-runtime usage replay must be ignored when activeAgentId differs.
    handler({
      type: "usage",
      agentId: "agy",
      used: 500_000,
      size: 1_048_576,
    });
    expect(rt.contextUsage?.value?.used).toBe(45_618);

    // Pre-upgrade unstamped sequenced usage rows must not overwrite hydrated welcome contextUsage.
    handler({
      type: "usage",
      seq: 12,
      used: 250_000,
      size: 258_400,
    });
    expect(rt.contextUsage?.value?.used).toBe(45_618);

    // Matching live usage updates the indicator and preserves model when omitted.
    handler({
      type: "usage",
      agentId: "codex",
      used: 92_000,
      size: 258_400,
    });
    expect(rt.contextUsage?.value).toEqual({ used: 92_000, size: 258_400, model: "gpt-5.4" });

    // Switching agents with authoritative contextUsage updates (or clears) usage immediately.
    handler({
      type: "agents",
      activeAgentId: "agy",
      agents: [
        { id: "codex", name: "Codex", ready: true },
        { id: "agy", name: "Antigravity", ready: true },
      ],
      contextUsage: null,
    });
    expect(rt.contextUsage?.value).toBeNull();

    // Resume flow clears stale usage on session_reset then hydrates from welcome.
    handler({
      type: "usage",
      agentId: "agy",
      used: 120_000,
      size: 1_048_576,
    });
    expect(rt.contextUsage?.value?.used).toBe(120_000);

    handler({
      type: "session_reset",
      source: "task_resume",
      sourceChatSessionId: "acopilot",
      scope: "lane",
      laneGeneration: 3,
      threadId: "agy-hist-1",
    });
    expect(rt.contextUsage?.value).toBeNull();

    handler({
      type: "welcome",
      chatSessionId: "acopilot",
      threadId: "agy-hist-1",
      contextMode: "thread_resumed",
      inFlight: false,
      activeAgentId: "agy",
      contextUsage: { used: 374_109, size: 1_048_576, model: "gemini-4-neon-xhigh" },
    });
    expect(rt.contextUsage?.value).toEqual({
      used: 374_109,
      size: 1_048_576,
      model: "gemini-4-neon-xhigh",
    });

    // session_list_result normalizes cached contextUsage on rows.
    handler({
      type: "session_list_result",
      items: [
        {
          agentId: "agy",
          sessionId: "agy-hist-1",
          updatedAt: 1_700_000_000,
          source: "agy_summary",
          contextUsage: { used: 374_109, size: 1_048_576, model: "gemini-4-neon" },
        },
        {
          agentId: "agy",
          sessionId: "agy-hist-2",
          updatedAt: 1_699_000_000,
          source: "agy_summary",
          contextUsage: { used: 0, size: 1_048_576 },
        },
      ],
    });
    expect(rt.resumableSessions.value[0]?.contextUsage).toEqual({
      used: 374_109,
      size: 1_048_576,
      model: "gemini-4-neon",
    });
    expect(rt.resumableSessions.value[1]?.contextUsage).toBeNull();
  });

  it("clears contextUsage optimistically on agent switch and threadReset, and restores on rejected switch", () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx as AppContext);
    const rt = ctx.getAcopilotRuntime("default");
    rt.projectSessionId = "default";
    rt.chatSessionId = "acopilot";
    rt.availableAgents.value = [
      { id: "codex", name: "Codex", ready: true },
      { id: "agy", name: "Antigravity", ready: true },
    ];
    rt.activeAgentId.value = "codex";
    rt.contextUsage!.value = { used: 200_000, size: 258_400, model: "gpt-5.4" };
    const send = vi.fn();
    rt.ws = { send, clearHistory: vi.fn(() => true) } as unknown as typeof rt.ws;

    const laneActions = createLaneActions(ctx as AppContext, {
      api: { post: vi.fn() } as unknown as Parameters<typeof createLaneActions>[1]["api"],
      withWorkspaceQuery: (url) => url,
      connectWs: vi.fn(async () => {}),
      connectAcopilotWs: vi.fn(async () => {}),
      enqueuePrompt: chat.enqueuePrompt,
      clearPendingPromptReplayState: chat.clearPendingPromptReplayState,
      clearConversationForResume: chat.clearConversationForResume,
      threadReset: chat.threadReset,
      retryPrompt: chat.retryPrompt,
      removeQueuedPrompt: chat.removeQueuedPrompt,
      promoteQueuedPrompt: chat.promoteQueuedPrompt,
    });

    // Optimistic agent switch clears prior runtime usage immediately.
    laneActions.switchAcopilotAgent("agy");
    expect(rt.activeAgentId.value).toBe("agy");
    expect(rt.contextUsage?.value).toBeNull();

    // Server rejecting switch returns authoritative agents frame with original runtime's contextUsage.
    const handler = createWsMessageHandler({
      projects: ctx.projects,
      pid: "default",
      rt,
      preferenceLane: "acopilot",
      wsInstance: { send },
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
    handler({
      type: "agents",
      activeAgentId: "codex",
      agents: [
        { id: "codex", name: "Codex", ready: true },
        { id: "agy", name: "Antigravity", ready: false, error: "not logged in" },
      ],
      contextUsage: { used: 200_000, size: 258_400, model: "gpt-5.4" },
    });
    expect(rt.activeAgentId.value).toBe("codex");
    expect(rt.contextUsage?.value).toEqual({ used: 200_000, size: 258_400, model: "gpt-5.4" });

    // Local threadReset (New session / Clear session) clears contextUsage immediately even offline.
    rt.ws = null;
    chat.threadReset(rt, {
      notice: "",
      warning: null,
      keepLatestTurn: false,
      clearBackendHistory: true,
      resetThreadId: true,
      source: "user_new_advisor_session",
    });
    expect(rt.contextUsage?.value).toBeNull();
  });
});

describe("MainChatComposerPanel and SessionResumePicker context usage UI", () => {
  it("renders composer context usage pill only when usage is present", () => {
    const empty = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        contextUsage: null,
      },
    });
    expect(empty.find('[data-testid="composer-context-usage"]').exists()).toBe(false);
    empty.unmount();

    const populated = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        contextUsage: { used: 239_200, size: 258_400, model: "gpt-5.4" },
      },
    });
    const pill = populated.find('[data-testid="composer-context-usage"]');
    expect(pill.exists()).toBe(true);
    expect(pill.attributes("data-context-tone")).toBe("danger");
    expect(pill.text()).toContain("239k / 258k · 93%");
    expect(pill.attributes("title")).toContain("239,200");
    populated.unmount();
  });

  it("renders cached context usage metadata in SessionResumePicker when present", () => {
    const wrapper = mount(SessionResumePicker, {
      props: {
        sessions: [
          {
            agentId: "agy",
            sessionId: "agy-1",
            title: "Resumed task",
            updatedAt: Date.now() - 60_000,
            source: "agy_summary",
            contextUsage: { used: 374_109, size: 1_048_576, model: "gemini-4-neon" },
          },
          {
            agentId: "agy",
            sessionId: "agy-2",
            title: "No usage cached",
            updatedAt: Date.now() - 120_000,
            source: "agy_summary",
            contextUsage: null,
          },
        ],
        busy: false,
        error: null,
        agentId: "agy",
      },
      global: {
        stubs: {
          "el-icon": true,
        },
      },
    });

    const usage1 = wrapper.find('[data-testid="session-picker-usage-agy-1"]');
    expect(usage1.exists()).toBe(true);
    expect(usage1.text()).toContain("374k/1M (36%)");
    expect(wrapper.find('[data-testid="session-picker-usage-agy-2"]').exists()).toBe(false);
    wrapper.unmount();
  });
});
