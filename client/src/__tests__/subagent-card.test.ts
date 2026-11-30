import { describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";
import { nextTick } from "vue";

import SubagentCard from "../components/SubagentCard.vue";
import MainChatMessageList from "../components/MainChatMessageList.vue";
import type { SubagentCardData } from "../app/controllerTypes";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import { createChatActions } from "../app/chat";
import { createAppContext, type AppContext } from "../app/controller";

function sampleSubagent(overrides: Partial<SubagentCardData> = {}): SubagentCardData {
  return {
    id: "subagent-abc123",
    role: "research",
    title: "Inspect authentication middleware",
    status: "completed",
    prompt: "Check how session cookies are validated across HTTP and WS routes.",
    startedAt: 1_700_000_000_000,
    completedAt: 1_700_000_015_000,
    elapsedMs: 15_000,
    runtimeId: "native",
    modelId: "gpt-5.3-codex",
    summary: "Validated cookie auth flow and unit test coverage.",
    output: "All auth handlers call `authenticate_request` and reject expired cookies.",
    steps: [
      {
        id: "step-search",
        kind: "search",
        title: "grep authenticate_request",
        status: "completed",
        detail: "Found 4 call sites under rust-server/crates/ads-http",
        startedAt: 1_700_000_000_000,
        completedAt: 1_700_000_001_000,
      },
      {
        id: "step-cmd",
        kind: "command",
        title: "cargo test -p ads-auth",
        status: "completed",
        output: "test result: ok. 18 passed; 0 failed",
        exitCode: 0,
        startedAt: 1_700_000_002_000,
        completedAt: 1_700_000_014_000,
      },
    ],
    ...overrides,
  };
}

describe("SubagentCard 2-level collapsible UI", () => {
  it("renders collapsed by default and supports independent Level-1 and Level-2 folding", async () => {
    const wrapper = mount(SubagentCard, {
      global: {
        stubs: {
          MarkdownContent: {
            props: ["content"],
            template: "<div class='md-stub'>{{ content }}</div>",
          },
        },
      },
      props: {
        subagent: sampleSubagent(),
      },
    });

    // Level 1 collapsed by default
    expect(wrapper.find("[data-testid='subagent-card-body']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-status']").text()).toBe("Done");
    expect(wrapper.text()).toContain("Subagent · Research");
    expect(wrapper.text()).toContain("Inspect authentication middleware");
    expect(wrapper.text()).toContain("2 步");

    // Expand Level 1
    await wrapper.find("[data-testid='subagent-card-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-card-body']").exists()).toBe(true);
    expect(wrapper.findAll("[data-testid='subagent-step']")).toHaveLength(2);

    // Level 2 prompt section starts collapsed and expands independently
    expect(wrapper.find("[data-testid='subagent-prompt-body']").exists()).toBe(false);
    await wrapper.find("[data-testid='subagent-prompt-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-prompt-body']").text()).toContain(
      "Check how session cookies are validated",
    );

    // Level 2 step bodies stay collapsed until toggled
    expect(wrapper.find("[data-testid='subagent-step-body-step-cmd']").exists()).toBe(false);
    await wrapper.find("[data-testid='subagent-step-toggle-step-cmd']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-step-body-step-cmd']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='subagent-step-body-step-cmd']").text()).toContain(
      "test result: ok. 18 passed; 0 failed",
    );

    // Collapse Level 2 step back
    await wrapper.find("[data-testid='subagent-step-toggle-step-cmd']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-step-body-step-cmd']").exists()).toBe(false);

    // Toggle Level 2 output section
    expect(wrapper.find("[data-testid='subagent-output-body']").exists()).toBe(false);
    await wrapper.find("[data-testid='subagent-output-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-output-body']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='subagent-output-body']").text()).toContain(
      "All auth handlers call `authenticate_request`",
    );

    // Collapse Level 1 hides the whole nested body
    await wrapper.find("[data-testid='subagent-card-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-card-body']").exists()).toBe(false);
    wrapper.unmount();
  });

  it("auto-expands the Level-2 output section when a subagent fails", async () => {
    const wrapper = mount(SubagentCard, {
      global: {
        stubs: {
          MarkdownContent: {
            props: ["content"],
            template: "<div class='md-stub'>{{ content }}</div>",
          },
        },
      },
      props: {
        subagent: sampleSubagent({
          status: "failed",
          summary: "Subagent tool loop timed out.",
          output: "Error: command exceeded timeout limit.",
        }),
      },
    });

    expect(wrapper.find("[data-testid='subagent-status']").text()).toBe("Failed");
    await wrapper.find("[data-testid='subagent-card-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-output-body']").exists()).toBe(true);
    expect(wrapper.text()).toContain("Error: command exceeded timeout limit.");
    wrapper.unmount();
  });

  it("renders subagent messages inline inside MainChatMessageList", async () => {
    const wrapper = mount(MainChatMessageList, {
      global: {
        stubs: {
          MarkdownContent: true,
        },
      },
      props: {
        messages: [
          {
            id: "u-1",
            role: "user",
            kind: "text",
            content: "Check auth middleware",
            ts: 1_700_000_000_000,
          },
          {
            id: "subagent:subagent-abc123",
            role: "system",
            kind: "subagent",
            content: "Validated cookie auth flow and unit test coverage.",
            subagent: sampleSubagent(),
            ts: 1_700_000_015_000,
          },
        ],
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
    expect(wrapper.find("[data-testid='subagent-card']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='subagent-status']").text()).toBe("Done");
    wrapper.unmount();
  });
});

describe("wsMessage subagent streaming and history hydration", () => {
  it("upserts live subagent events by revision and hydrates terminal subagent cards from history", () => {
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

    // 1. Live running event
    handler({
      type: "subagent",
      revision: 1,
      ts: 1_700_000_000_000,
      subagent: sampleSubagent({
        status: "running",
        summary: "Inspecting workspace...",
        output: undefined,
        completedAt: undefined,
        elapsedMs: undefined,
      }),
    });
    expect(rt.messages.value).toHaveLength(1);
    expect(rt.messages.value[0]?.kind).toBe("subagent");
    expect(rt.messages.value[0]?.streaming).toBe(true);
    expect(rt.messages.value[0]?.subagent?.status).toBe("running");

    // 2. Live terminal update (revision 2)
    handler({
      type: "subagent",
      revision: 2,
      ts: 1_700_000_015_000,
      subagent: sampleSubagent({ status: "completed" }),
    });
    expect(rt.messages.value).toHaveLength(1);
    expect(rt.messages.value[0]?.streaming).toBe(false);
    expect(rt.messages.value[0]?.subagent?.status).toBe("completed");

    // 3. Stale out-of-order revision 1 is ignored
    handler({
      type: "subagent",
      revision: 1,
      ts: 1_700_000_000_000,
      subagent: sampleSubagent({ status: "running" }),
    });
    expect(rt.messages.value[0]?.subagent?.status).toBe("completed");

    // 4. Reload history hydration restores subagent card from status entry
    rt.messages.value = [];
    handler({
      type: "history",
      authoritative: true,
      items: [
        { role: "user", kind: "client_message_id:turn-1", text: "Check auth middleware", ts: 1_700_000_000_000 },
        {
          role: "status",
          kind: "subagent:subagent-abc123",
          text: JSON.stringify(sampleSubagent()),
          ts: 1_700_000_015_000,
        },
        { role: "ai", kind: "text", text: "Done checking auth.", ts: 1_700_000_016_000 },
      ],
    });
    const subagentMsg = rt.messages.value.find((m) => m.kind === "subagent");
    expect(subagentMsg).toBeDefined();
    expect(subagentMsg?.subagent?.status).toBe("completed");
    expect(subagentMsg?.subagent?.steps).toHaveLength(2);
    expect(subagentMsg?.subagent?.output).toContain("authenticate_request");
  });
});
