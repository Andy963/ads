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
    childSessionId: "subagent-0123456789abcdef0123",
    role: "research",
    title: "Inspect authentication middleware",
    status: "completed",
    prompt: "Check how session cookies are validated across HTTP and WS routes.",
    startedAt: 1_700_000_000_000,
    completedAt: 1_700_000_015_000,
    elapsedMs: 15_000,
    runtimeId: "native",
    modelId: "gpt-5.3-codex",
    readOnly: true,
    transcriptMode: "full_stream",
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

describe("SubagentCard click-through entry and legacy fallback", () => {
  it("renders a clickable preview card for first-class child threads and emits openSubagent", async () => {
    const subagent = sampleSubagent({
      transcriptMode: "acp_bridged",
      runtimeId: "codex",
      modelId: "gpt-5.3-codex",
      reasoningEffort: "high",
    });
    const wrapper = mount(SubagentCard, {
      props: { subagent },
    });

    // Must not render an inline-only accordion when childSessionId is present
    expect(wrapper.find("[data-testid='subagent-card-body']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-card-toggle']").exists()).toBe(false);
    expect(wrapper.find("[data-testid='subagent-open-cta']").exists()).toBe(false);
    expect(wrapper.find(".subagentStatusDot").exists()).toBe(false);

    expect(wrapper.find("[data-testid='subagent-card-open']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='subagent-open-chevron']").exists()).toBe(true);

    const statusIcon = wrapper.get("[data-testid='subagent-status']");
    expect(statusIcon.attributes("data-status")).toBe("completed");
    expect(statusIcon.attributes("aria-label")).toBe("Done");
    expect(statusIcon.attributes("title")).toBe("Done");
    expect(statusIcon.text()).toBe("");
    expect(statusIcon.find("svg").exists()).toBe(true);

    const roleIcon = wrapper.get("[data-testid='subagent-role-badge']");
    expect(roleIcon.attributes("data-role")).toBe("research");
    expect(roleIcon.attributes("aria-label")).toBe("Research");
    expect(roleIcon.attributes("title")).toBe("Research");
    expect(roleIcon.text()).toBe("");

    const brandIcon = wrapper.get("[data-testid='subagent-brand-icon']");
    expect(brandIcon.attributes("data-brand")).toBe("openai");
    expect(brandIcon.attributes("aria-label")).toBe("Codex (OpenAI)");
    expect(brandIcon.find("svg").exists()).toBe(true);
    expect(wrapper.get("[data-testid='subagent-model']").text()).toBe("gpt-5.3-codex · high");

    const readonlyIcon = wrapper.get("[data-testid='subagent-readonly-badge']");
    expect(readonlyIcon.attributes("aria-label")).toBe("只读");
    expect(readonlyIcon.attributes("title")).toBe("只读");
    expect(readonlyIcon.text()).toBe("");
    expect(readonlyIcon.find("svg").exists()).toBe(true);

    expect(wrapper.find("[data-testid='subagent-snapshot-badge']").exists()).toBe(false);
    expect(wrapper.text()).toContain("Inspect authentication middleware");
    expect(wrapper.get("[data-testid='subagent-step-count']").text()).toBe("2 步");
    expect(wrapper.get("[data-testid='subagent-duration']").text()).toBe("15s");
    expect(wrapper.find("[data-testid='subagent-preview']").text()).toContain(
      "Validated cookie auth flow and unit test coverage.",
    );

    await wrapper.find("[data-testid='subagent-card-open']").trigger("click");
    const emitted = wrapper.emitted("openSubagent");
    expect(emitted).toHaveLength(1);
    expect(emitted?.[0]?.[0]).toEqual(subagent);
    wrapper.unmount();
  });

  it("maps status, role, and brand icons across Antigravity, Anthropic, Google, DeepSeek, and generic runtimes", () => {
    const cases: Array<{
      overrides: Partial<SubagentCardData>;
      expectedStatus: string;
      expectedStatusLabel: string;
      expectedRole?: string;
      expectedBrand: string;
      expectedModel: string;
    }> = [
      {
        overrides: {
          status: "running",
          role: "review",
          runtimeId: "agy",
          modelId: "gemini-4-neon",
          readOnly: false,
        },
        expectedStatus: "running",
        expectedStatusLabel: "Running",
        expectedRole: "review",
        expectedBrand: "antigravity",
        expectedModel: "gemini-4-neon",
      },
      {
        overrides: {
          status: "cancelled",
          role: "code",
          runtimeId: "native",
          modelId: "claude-sonnet-4",
        },
        expectedStatus: "cancelled",
        expectedStatusLabel: "Cancelled",
        expectedRole: "code",
        expectedBrand: "anthropic",
        expectedModel: "claude-sonnet-4",
      },
      {
        overrides: {
          status: "completed",
          role: "plan",
          runtimeId: "native",
          modelId: "gemini-2.5-pro",
        },
        expectedStatus: "completed",
        expectedStatusLabel: "Done",
        expectedRole: "plan",
        expectedBrand: "google",
        expectedModel: "gemini-2.5-pro",
      },
      {
        overrides: {
          status: "failed",
          role: "research",
          runtimeId: "native",
          modelId: "deepseek-r1",
        },
        expectedStatus: "failed",
        expectedStatusLabel: "Failed",
        expectedRole: "research",
        expectedBrand: "deepseek",
        expectedModel: "deepseek-r1",
      },
      {
        overrides: {
          status: "completed",
          role: "research",
          runtimeId: "native",
          modelId: "custom-local-llm",
        },
        expectedStatus: "completed",
        expectedStatusLabel: "Done",
        expectedRole: "research",
        expectedBrand: "generic",
        expectedModel: "native · custom-local-llm",
      },
    ];

    for (const item of cases) {
      const wrapper = mount(SubagentCard, {
        props: { subagent: sampleSubagent(item.overrides) },
      });
      const status = wrapper.get("[data-testid='subagent-status']");
      expect(status.attributes("data-status")).toBe(item.expectedStatus);
      expect(status.attributes("aria-label")).toBe(item.expectedStatusLabel);
      if (item.expectedRole) {
        expect(wrapper.get("[data-testid='subagent-role-badge']").attributes("data-role")).toBe(
          item.expectedRole,
        );
      }
      expect(wrapper.get("[data-testid='subagent-brand-icon']").attributes("data-brand")).toBe(
        item.expectedBrand,
      );
      expect(wrapper.get("[data-testid='subagent-model']").text()).toBe(item.expectedModel);
      wrapper.unmount();
    }
  });

  it("deduplicates identical role and title labels and never echoes the user prompt in card preview", () => {
    const prompt = "Review PR #808 thoroughly for WebSocket leak regressions across lanes.";
    const wrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent({
          role: "PR #808 Code Reviewer",
          title: "PR #808 Code Reviewer",
          status: "completed",
          prompt,
          summary: prompt,
          output: undefined,
          steps: [],
        }),
      },
    });

    // Duplicate role pill must be suppressed when it matches the title
    expect(wrapper.find("[data-testid='subagent-role-badge']").exists()).toBe(false);
    expect(wrapper.text().split("PR #808 Code Reviewer").length - 1).toBe(1);
    // Card preview must not echo the prompt back to the user (even with trailing ellipsis)
    expect(wrapper.find("[data-testid='subagent-preview']").exists()).toBe(false);
    expect(wrapper.text()).not.toContain(prompt);
    wrapper.unmount();

    const ellipsisWrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent({
          status: "completed",
          prompt,
          summary: `${prompt.slice(0, 40)}…`,
          output: undefined,
          steps: [],
        }),
      },
    });
    expect(ellipsisWrapper.find("[data-testid='subagent-preview']").exists()).toBe(false);
    ellipsisWrapper.unmount();
  });

  it("shows the active running step while running and cleans markdown verdict lines when done", () => {
    const runningWrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent({
          status: "running",
          summary: undefined,
          output: undefined,
          completedAt: undefined,
          elapsedMs: undefined,
          steps: [
            {
              id: "step-run",
              kind: "command",
              title: "cargo test -p ads-http",
              status: "running",
            },
          ],
        }),
      },
    });
    expect(runningWrapper.find("[data-testid='subagent-preview']").text()).toBe(
      "cargo test -p ads-http",
    );
    runningWrapper.unmount();

    const completedWrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent({
          status: "completed",
          summary: undefined,
          output:
            "## Verdict: **PASS**\n\n- Check `authenticate_request` in [auth.rs](file:///home/andy/auth.rs)\n- Line 3 ignored",
        }),
      },
    });
    const preview = completedWrapper.find("[data-testid='subagent-preview']").text();
    expect(preview).toBe("Verdict: PASS\nCheck authenticate_request in auth.rs");
    expect(preview).not.toContain("`");
    expect(preview).not.toContain("file:///");
    expect(preview).not.toContain("Line 3 ignored");
    completedWrapper.unmount();
  });

  it("retains graceful expandable fallback for legacy cards persisted without childSessionId", async () => {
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
          childSessionId: undefined,
          status: "failed",
          summary: "Subagent tool loop timed out.",
          output: "Error: command exceeded timeout limit.",
        }),
      },
    });

    expect(wrapper.find("[data-testid='subagent-card-open']").exists()).toBe(false);
    const statusIcon = wrapper.get("[data-testid='subagent-status']");
    expect(statusIcon.attributes("data-status")).toBe("failed");
    expect(statusIcon.attributes("aria-label")).toBe("Failed");
    await wrapper.find("[data-testid='subagent-card-toggle']").trigger("click");
    expect(wrapper.find("[data-testid='subagent-output-body']").exists()).toBe(true);
    expect(wrapper.text()).toContain("Error: command exceeded timeout limit.");
    wrapper.unmount();
  });

  it("forwards openSubagent events from SubagentCard inside MainChatMessageList", async () => {
    const subagent = sampleSubagent();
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
            id: `subagent:${subagent.childSessionId}`,
            role: "system",
            kind: "subagent",
            content: "Validated cookie auth flow and unit test coverage.",
            subagent,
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
    await wrapper.find("[data-testid='subagent-card-open']").trigger("click");
    expect(wrapper.emitted("openSubagent")).toEqual([[subagent]]);
    wrapper.unmount();
  });

  it("displays true cumulative stepCount above 64 and falls back to steps.length for legacy cards", () => {
    const boundedSteps = Array.from({ length: 64 }, (_, idx) => ({
      id: `step-${idx + 16}`,
      kind: "read",
      title: `Read file ${idx + 16}`,
      status: "completed" as const,
    }));
    const wrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent({
          steps: boundedSteps,
          stepCount: 80,
        }),
      },
    });
    expect(wrapper.find("[data-testid='subagent-step-count']").text()).toBe("80 步");
    wrapper.unmount();

    // Preserves stepCount even when oversized card sanitization empties steps[].
    const trimmedWrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent({
          steps: [],
          stepCount: 95,
        }),
      },
    });
    expect(trimmedWrapper.find("[data-testid='subagent-step-count']").text()).toBe("95 步");
    trimmedWrapper.unmount();

    // Legacy card without stepCount falls back to steps.length.
    const legacyWrapper = mount(SubagentCard, {
      props: {
        subagent: sampleSubagent({
          childSessionId: undefined,
          stepCount: undefined,
        }),
      },
    });
    expect(legacyWrapper.find("[data-testid='subagent-step-count']").text()).toBe("2 步");
    legacyWrapper.unmount();
  });
});

describe("wsMessage subagent streaming and history hydration", () => {
  it("upserts live subagent events with childSessionId/metadata and avoids cross-turn id collisions", () => {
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
    expect(rt.messages.value[0]?.subagent?.childSessionId).toBe("subagent-0123456789abcdef0123");
    expect(rt.messages.value[0]?.subagent?.readOnly).toBe(true);
    expect(rt.messages.value[0]?.subagent?.transcriptMode).toBe("full_stream");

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

    // 2b. Partial metadata-only update (revision 3) omits summary/output/completedAt/elapsedMs
    //     and must preserve previously received terminal metadata without overwriting with undefined.
    handler({
      type: "subagent",
      revision: 3,
      metadataOnly: true,
      ts: 1_700_000_016_000,
      subagent: {
        id: "subagent-abc123",
        childSessionId: "subagent-0123456789abcdef0123",
        role: "research",
        title: "Inspect authentication middleware",
        status: "completed",
        modelId: "gpt-5.4",
        reasoningEffort: "xhigh",
        steps: [],
      },
    });
    expect(rt.messages.value[0]?.subagent?.modelId).toBe("gpt-5.4");
    expect(rt.messages.value[0]?.subagent?.reasoningEffort).toBe("xhigh");
    expect(rt.messages.value[0]?.subagent?.summary).toBe(
      "Validated cookie auth flow and unit test coverage.",
    );
    expect(rt.messages.value[0]?.subagent?.elapsedMs).toBe(15_000);

    // 3. Stale out-of-order revision 1 is ignored
    handler({
      type: "subagent",
      revision: 1,
      ts: 1_700_000_001_000,
      subagent: sampleSubagent({ status: "running" }),
    });
    expect(rt.messages.value[0]?.subagent?.status).toBe("completed");

    // 4. Second turn reusing the same upstream subagent.id gets a distinct card via childSessionId
    handler({
      type: "subagent",
      revision: 1,
      ts: 1_700_000_020_000,
      subagent: sampleSubagent({
        childSessionId: "subagent-fedcba9876543210fedc",
        title: "Second turn review",
        status: "completed",
      }),
    });
    expect(rt.messages.value).toHaveLength(2);

    // 5. History hydration restores childSessionId, readOnly, transcriptMode, and stepCount on a fresh reload
    rt.messages.value = [];
    const persisted = sampleSubagent({
      id: "subagent-hist-1",
      childSessionId: "subagent-aaaaaaaaaaaaaaaaaaaa",
      transcriptMode: "acp_bridged",
      readOnly: false,
      title: "Persisted ACP audit",
      stepCount: 80,
    });
    handler({
      type: "history",
      items: [
        { role: "user", text: "Audit security", ts: 1_700_000_000_000 },
        {
          role: "status",
          kind: `subagent:${persisted.childSessionId}`,
          text: JSON.stringify(persisted),
          ts: 1_700_000_015_000,
        },
        { role: "ai", text: "Completed audit.", ts: 1_700_000_016_000 },
      ],
    });
    const card = rt.messages.value.find((m) => m.kind === "subagent");
    expect(card?.subagent?.childSessionId).toBe("subagent-aaaaaaaaaaaaaaaaaaaa");
    expect(card?.subagent?.transcriptMode).toBe("acp_bridged");
    expect(card?.subagent?.readOnly).toBe(false);
    expect(card?.subagent?.stepCount).toBe(80);

    // 6. Live partial metadata update without stepCount preserves previously recorded stepCount
    handler({
      type: "subagent",
      revision: 4,
      metadataOnly: true,
      ts: 1_700_000_017_000,
      subagent: {
        id: "subagent-hist-1",
        childSessionId: "subagent-aaaaaaaaaaaaaaaaaaaa",
        role: "research",
        title: "Persisted ACP audit",
        status: "completed",
        steps: [],
      },
    });
    const updatedCard = rt.messages.value.find((m) => m.kind === "subagent");
    expect(updatedCard?.subagent?.stepCount).toBe(80);
  });
});
