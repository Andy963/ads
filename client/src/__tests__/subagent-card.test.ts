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
    id: "reviewer-abc123",
    role: "reviewer",
    title: "Reviewer · PR #788 / Issue #787",
    status: "pass",
    startedAt: 1_700_000_000_000,
    completedAt: 1_700_000_015_000,
    elapsedMs: 15_000,
    runtimeId: "codex",
    modelId: "gpt-5.3-codex",
    target: {
      issueId: 787,
      issueTitle: "Single-lane subagent reviewer",
      issueUrl: "https://github.com/Andy963/ads/issues/787",
      prNumber: 788,
      prUrl: "https://github.com/Andy963/ads/pull/788",
      branch: "refactor/787-single-lane-subagent-reviewer",
      baseSha: "1111111111111111",
      headSha: "2222222222222222",
    },
    summary: "All acceptance criteria and tests passed.",
    defects: [],
    steps: [
      {
        id: "step-target",
        kind: "target",
        title: "Resolve PR target & pinned commits",
        status: "completed",
        detail: "PR #788 · Issue #787 · 111111111111..222222222222",
        startedAt: 1_700_000_000_000,
        completedAt: 1_700_000_001_000,
      },
      {
        id: "step-verify",
        kind: "verification",
        title: "Verify: cargo test --workspace",
        status: "completed",
        output: "test result: ok. 42 passed; 0 failed",
        exitCode: 0,
        startedAt: 1_700_000_002_000,
        completedAt: 1_700_000_014_000,
      },
    ],
    issueCommentPublished: true,
    ...overrides,
  };
}

describe("SubagentCard 2-level collapsible UI", () => {
  it("renders collapsed by default and supports independent Level-1 and Level-2 folding", async () => {
    const wrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent(),
      },
    });

    // Level 1 collapsed by default
    expect(wrapper.find("[data-testid='subagent-card-body']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-status']").text()).toBe("PASS");
    expect(wrapper.text()).toContain("Subagent · Reviewer");
    expect(wrapper.text()).toContain("Reviewer · PR #788 / Issue #787");
    expect(wrapper.text()).toContain("2 步");

    // Expand Level 1
    await wrapper.find("[data-testid='subagent-card-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-card-body']").exists()).toBe(true);
    expect(wrapper.findAll("[data-testid='subagent-step']")).toHaveLength(2);
    expect(wrapper.text()).toContain("Issue 评论已发布");

    // Level 2 step bodies stay collapsed until toggled
    expect(wrapper.find("[data-testid='subagent-step-body-step-verify']").exists()).toBe(false);
    await wrapper.find("[data-testid='subagent-step-toggle-step-verify']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-step-body-step-verify']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='subagent-step-body-step-verify']").text()).toContain(
      "test result: ok. 42 passed; 0 failed",
    );

    // Collapse Level 2 step back
    await wrapper.find("[data-testid='subagent-step-toggle-step-verify']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-step-body-step-verify']").exists()).toBe(false);

    // Toggle Level 2 verdict section
    expect(wrapper.find("[data-testid='subagent-verdict-body']").exists()).toBe(false);
    await wrapper.find("[data-testid='subagent-verdict-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-verdict-body']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='subagent-verdict-body']").text()).toContain(
      "All acceptance criteria and tests passed.",
    );

    // Collapse Level 1 hides the whole nested body
    await wrapper.find("[data-testid='subagent-card-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-card-body']").exists()).toBe(false);
  });

  it("auto-expands the Level-2 verdict section when REJECT has defects", async () => {
    const wrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent({
          status: "reject",
          summary: "Found a regression.",
          defects: [
            {
              file: "src/main.rs",
              line: 42,
              severity: "blocker",
              description: "Unhandled timeout edge case.",
            },
          ],
        }),
      },
    });

    expect(wrapper.find("[data-testid='subagent-status']").text()).toBe("REJECT · 1");
    await wrapper.find("[data-testid='subagent-card-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-verdict-body']").exists()).toBe(true);
    expect(wrapper.text()).toContain("src/main.rs:42");
    expect(wrapper.text()).toContain("Unhandled timeout edge case.");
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
            content: "Review PR #788",
            ts: 1_700_000_000_000,
          },
          {
            id: "subagent:reviewer-abc123",
            role: "system",
            kind: "subagent",
            content: "All acceptance criteria and tests passed.",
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
    expect(wrapper.find("[data-testid='subagent-status']").text()).toBe("PASS");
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
        summary: "Running verification...",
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
      subagent: sampleSubagent({ status: "pass" }),
    });
    expect(rt.messages.value).toHaveLength(1);
    expect(rt.messages.value[0]?.streaming).toBe(false);
    expect(rt.messages.value[0]?.subagent?.status).toBe("pass");

    // 3. Stale out-of-order revision 1 is ignored
    handler({
      type: "subagent",
      revision: 1,
      ts: 1_700_000_000_000,
      subagent: sampleSubagent({ status: "running" }),
    });
    expect(rt.messages.value[0]?.subagent?.status).toBe("pass");

    // 4. Reload history hydration restores subagent card from status entry
    rt.messages.value = [];
    handler({
      type: "history",
      authoritative: true,
      items: [
        { role: "user", kind: "client_message_id:turn-1", text: "Review PR", ts: 1_700_000_000_000 },
        {
          role: "status",
          kind: "subagent:reviewer-abc123",
          text: JSON.stringify(sampleSubagent()),
          ts: 1_700_000_015_000,
        },
        { role: "ai", kind: "text", text: "Review passed.", ts: 1_700_000_016_000 },
      ],
    });
    const subagentMsg = rt.messages.value.find((m) => m.kind === "subagent");
    expect(subagentMsg).toBeDefined();
    expect(subagentMsg?.subagent?.status).toBe("pass");
    expect(subagentMsg?.subagent?.steps).toHaveLength(2);
  });
});
