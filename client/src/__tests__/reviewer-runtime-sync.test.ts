import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { ref } from "vue";

import RoleSettings from "../components/RoleSettings.vue";
import { createAppContext, type AppContext } from "../app/controller";
import { createChatActions } from "../app/chat";
import { createLaneActions } from "../app/laneActions";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import {
  readModelIdPreference,
  readReasoningEffortPreference,
  writeModelPreference,
} from "../lib/preferencesStore";
import type { ModelConfig, RoleProfile, RuntimesSnapshot } from "../api/types";

function makeModels(): ModelConfig[] {
  return [
    {
      id: "model-native-cpa",
      modelId: "gpt-5.6-luna",
      displayName: "GPT-5.6 Luna",
      provider: "cpa",
      providerId: "prov-cpa",
      isEnabled: true,
      isDefault: true,
      configJson: { reasoningEfforts: ["medium", "high"] },
    },
    {
      id: "gpt-5.3-codex",
      modelId: "gpt-5.3-codex",
      displayName: "GPT-5.3 Codex",
      provider: "codex",
      providerId: null,
      isEnabled: true,
      isDefault: false,
      configJson: { runtime: "codex", allowedAgents: ["codex"], reasoningEfforts: ["low", "medium", "high", "xhigh"] },
    },
    {
      id: "agy:gemini-2.5-pro",
      modelId: "gemini-2.5-pro",
      displayName: "Gemini 2.5 Pro",
      provider: "antigravity",
      providerId: null,
      isEnabled: true,
      isDefault: false,
      configJson: { runtime: "agy", allowedAgents: ["agy", "agy:519"], reasoningEfforts: ["low", "medium", "high"] },
    },
    {
      id: "gemini-3.1-pro-519",
      modelId: "gemini-3.1-pro-519",
      displayName: "Gemini 3.1 Pro (519)",
      provider: "antigravity",
      providerId: null,
      isEnabled: true,
      isDefault: false,
      configJson: { runtime: "agy", allowedAgents: ["agy:519"], reasoningEfforts: ["low", "medium", "high"] },
    },
  ];
}

function makeRuntimes(): RuntimesSnapshot {
  return {
    activeAgentId: "native",
    agents: [
      { id: "native", name: "Native", kind: "native", ready: true },
      { id: "codex", name: "Codex", kind: "codex", ready: true, accountEmail: "codex@example.com" },
      { id: "agy", name: "Antigravity", kind: "agy", ready: true, accountEmail: "host@example.com", tier: "Pro" },
      { id: "agy:519", name: "Account 519", kind: "agy", ready: true, accountEmail: "acct519@example.com", tier: "Ultra" },
    ],
  };
}

describe("Reviewer runtime and Actions lane unification", () => {
  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
  });

  afterEach(() => {
    localStorage.clear();
    sessionStorage.clear();
    vi.clearAllMocks();
  });

  it("lets Settings -> Roles -> Reviewer switch across native, codex, and specific agy:<account_id> runtimes with filtered models", async () => {
    const models = makeModels();
    const runtimes = makeRuntimes();
    const profiles: RoleProfile[] = [
      {
        id: "profile-default-acopilot",
        role: "acopilot",
        model_id: "model-native-cpa",
        reasoning_effort: "high",
        system_prompt: "acopilot prompt",
      },
      {
        id: "profile-default-reviewer",
        role: "reviewer",
        model_id: "model-native-cpa",
        agent_id: "native",
        reasoning_effort: "high",
        system_prompt: "reviewer prompt",
      },
    ];

    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/role-profiles") return structuredClone(profiles);
        if (url === "/api/models") return structuredClone(models);
        if (url === "/api/runtimes") return structuredClone(runtimes);
        return [];
      }),
      put: vi.fn(async (url: string, body: Record<string, unknown>) => {
        const profile = profiles.find((item) => url === `/api/role-profiles/${item.id}`);
        if (!profile) throw new Error(`unexpected put ${url}`);
        Object.assign(profile, body);
        if (body.agent_id === "agy:519" && body.model_id === undefined) {
          profile.model_id = "agy:gemini-2.5-pro";
        } else if (body.agent_id === "codex" && body.model_id === undefined) {
          profile.model_id = "gpt-5.3-codex";
        } else if (body.agent_id === "native" && body.model_id === undefined) {
          profile.model_id = "model-native-cpa";
        }
        return structuredClone(profile);
      }),
    };

    const wrapper = mount(RoleSettings, {
      props: { api: api as any },
      global: { stubs: { teleport: true } },
    });
    await flushPromises();

    // Acopilot tab exposes Runtime-first selection (`native`, `codex`, `agy`, `agy:<account_id>`).
    expect(wrapper.get('[data-testid="role-runtime-select"]').text()).toContain("Native");

    // Pick specific Antigravity account `agy:519` for Acopilot.
    await wrapper.get('[data-testid="role-runtime-select"]').trigger("click");
    expect(wrapper.get('[data-testid="role-selection-sheet"]').text()).toContain("Acopilot runtime");
    expect(wrapper.get('[data-testid="role-runtime-agy"]').find('[data-testid="host-default-icon"]').exists()).toBe(true);
    await wrapper.get('[data-testid="role-runtime-agy:519"]').trigger("click");
    await flushPromises();
    expect(api.put).toHaveBeenLastCalledWith("/api/role-profiles/profile-default-acopilot", { agent_id: "agy:519" });
    expect(wrapper.get('[data-testid="role-runtime-select"]').text()).toContain("acct519@example.com");
    expect(wrapper.get('[data-testid="role-model-select"]').text()).toContain("Gemini 2.5 Pro");

    // Acopilot model picker is filtered strictly to models compatible with `agy:519`.
    await wrapper.get('[data-testid="role-model-select"]').trigger("click");
    expect(wrapper.find('[data-testid="role-model-model-native-cpa"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="role-model-gpt-5.3-codex"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="role-model-agy:gemini-2.5-pro"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="role-model-gemini-3.1-pro-519"]').exists()).toBe(true);
    await wrapper.get('[data-testid="role-model-gemini-3.1-pro-519"]').trigger("click");
    await flushPromises();
    expect(api.put).toHaveBeenLastCalledWith("/api/role-profiles/profile-default-acopilot", {
      model_id: "gemini-3.1-pro-519",
      agent_id: "agy:519",
    });

    // Switch Acopilot to Codex and verify Codex effort tiers.
    await wrapper.get('[data-testid="role-runtime-select"]').trigger("click");
    await wrapper.get('[data-testid="role-runtime-codex"]').trigger("click");
    await flushPromises();
    expect(api.put).toHaveBeenLastCalledWith("/api/role-profiles/profile-default-acopilot", { agent_id: "codex" });
    expect(wrapper.get('[data-testid="role-model-select"]').text()).toContain("GPT-5.3 Codex");

    // Switch to Reviewer tab: Runtime row shows active Native runtime.
    await wrapper.get('[data-testid="lane-prompt-lane-reviewer"]').trigger("click");
    expect(wrapper.get('[data-testid="role-runtime-select"]').text()).toContain("Native");

    // Pick specific Antigravity account `agy:519`.
    await wrapper.get('[data-testid="role-runtime-select"]').trigger("click");
    expect(wrapper.get('[data-testid="role-selection-sheet"]').text()).toContain("Reviewer runtime");
    expect(wrapper.get('[data-testid="role-runtime-agy"]').find('[data-testid="host-default-icon"]').exists()).toBe(true);
    expect(wrapper.get('[data-testid="role-runtime-agy:519"]').text()).toContain("acct519@example.com");
    await wrapper.get('[data-testid="role-runtime-agy:519"]').trigger("click");
    await flushPromises();

    expect(api.put).toHaveBeenLastCalledWith("/api/role-profiles/profile-default-reviewer", { agent_id: "agy:519" });
    expect(wrapper.get('[data-testid="role-runtime-select"]').text()).toContain("acct519@example.com");
    expect(wrapper.get('[data-testid="role-model-select"]').text()).toContain("Gemini 2.5 Pro");

    // Reviewer model picker is filtered to models compatible with `agy:519`.
    await wrapper.get('[data-testid="role-model-select"]').trigger("click");
    expect(wrapper.find('[data-testid="role-model-model-native-cpa"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="role-model-gpt-5.3-codex"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="role-model-agy:gemini-2.5-pro"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="role-model-gemini-3.1-pro-519"]').exists()).toBe(true);

    // Selecting a model while on `agy:519` preserves `agent_id: "agy:519"`.
    await wrapper.get('[data-testid="role-model-gemini-3.1-pro-519"]').trigger("click");
    await flushPromises();
    expect(api.put).toHaveBeenLastCalledWith("/api/role-profiles/profile-default-reviewer", {
      model_id: "gemini-3.1-pro-519",
      agent_id: "agy:519",
    });

    // Switch Reviewer to Codex.
    await wrapper.get('[data-testid="role-runtime-select"]').trigger("click");
    await wrapper.get('[data-testid="role-runtime-codex"]').trigger("click");
    await flushPromises();
    expect(api.put).toHaveBeenLastCalledWith("/api/role-profiles/profile-default-reviewer", { agent_id: "codex" });
    expect(wrapper.get('[data-testid="role-model-select"]').text()).toContain("GPT-5.3 Codex");

    // Reasoning effort picker exposes Codex's model-declared efforts including `xhigh`.
    await wrapper.get('[data-testid="role-effort-select"]').trigger("click");
    expect(wrapper.find('[data-testid="role-effort-xhigh"]').exists()).toBe(true);
    await wrapper.get('[data-testid="role-effort-xhigh"]').trigger("click");
    await flushPromises();
    expect(api.put).toHaveBeenLastCalledWith("/api/role-profiles/profile-default-reviewer", { reasoning_effort: "xhigh" });

    wrapper.unmount();
  });

  it("sends aligned model and effort with set_agent in the Actions lane and syncs authoritative Reviewer updates", async () => {
    const ctx = createAppContext();
    ctx.models.value = makeModels();
    const chat = createChatActions(ctx as AppContext);
    const send = vi.fn(() => true);
    const rt = ctx.activeRuntime.value;
    rt.projectSessionId = "proj-1";
    rt.chatSessionId = "main";
    rt.activeAgentId.value = "native";
    rt.modelId.value = "model-native-cpa";
    rt.modelReasoningEffort.value = "high";
    rt.availableAgents.value = makeRuntimes().agents.map((agent) => ({
      id: agent.id,
      name: agent.name,
      ready: agent.ready,
      accountEmail: agent.accountEmail ?? undefined,
      tier: agent.tier ?? undefined,
    }));
    rt.ws = { send };

    const reviewerProfile: RoleProfile = {
      id: "profile-default-reviewer",
      role: "reviewer",
      model_id: "gpt-5.3-codex",
      agent_id: "codex",
      reasoning_effort: "medium",
      system_prompt: "reviewer prompt",
    };
    ctx.api.get = vi.fn(async (url: string) => {
      if (url === "/api/role-profiles") return [reviewerProfile];
      if (url === "/api/models") return makeModels();
      return [];
    }) as any;

    const actions = createLaneActions(
      { ...ctx, ...chat } as AppContext & ReturnType<typeof createChatActions>,
      { connectWs: vi.fn(async () => {}), connectAcopilotWs: vi.fn(async () => {}) },
    );

    // Switching Actions lane to `agy:519` sends `set_agent` with aligned model + effort.
    actions.switchMainAgent("agy:519");
    expect(rt.activeAgentId.value).toBe("agy:519");
    expect(rt.modelId.value).toBe("agy:gemini-2.5-pro");
    expect(send).toHaveBeenLastCalledWith("set_agent", {
      agentId: "agy:519",
      model: "agy:gemini-2.5-pro",
      model_reasoning_effort: "high",
    });

    // Switching back to `native` aligns back to the Native model.
    actions.switchMainAgent("native");
    expect(rt.activeAgentId.value).toBe("native");
    expect(rt.modelId.value).toBe("model-native-cpa");
    expect(send).toHaveBeenLastCalledWith("set_agent", {
      agentId: "native",
      model: "model-native-cpa",
      model_reasoning_effort: "high",
    });

    // Syncing from Settings -> Roles -> Reviewer updates Actions runtime + localStorage immediately.
    await actions.syncActionsReviewerProfile();
    expect(rt.activeAgentId.value).toBe("codex");
    expect(rt.modelId.value).toBe("gpt-5.3-codex");
    expect(rt.modelReasoningEffort.value).toBe("medium");
    expect(readModelIdPreference("proj-1", "main", "codex")).toBe("gpt-5.3-codex");
    expect(readReasoningEffortPreference("proj-1", "actions", "codex", "main")).toBe("medium");
  });

  it("applies authoritative agents and welcome frames on the Actions lane over stale localStorage", () => {
    const rt = {
      projectSessionId: "proj-1",
      chatSessionId: "main",
      activeAgentId: ref("native"),
      availableAgents: ref<Array<{ id: string; name: string; ready: boolean }>>([]),
      modelId: ref("model-native-cpa"),
      modelReasoningEffort: ref("high"),
      activeThreadId: ref<string | null>(null),
      threadWarning: ref<string | null>(null),
      messages: ref([]),
      pendingAckClientMessageId: null,
      laneStatus: ref(null),
      apiNotice: ref<string | null>(null),
      noticeTimer: null,
      workspacePath: ref(""),
      busy: ref(false),
      turnInFlight: false,
      turnHasPatch: false,
      inputLocked: ref(false),
      resumeReplacePending: false,
      awaitingBootstrapHistory: false,
      ignoreNextHistory: false,
      ws: null,
    } as any;

    writeModelPreference("proj-1", "main", "agy:519", {
      modelId: "stale-old-model",
      effort: "low",
    });

    const handler = createWsMessageHandler({
      rt,
      activeProjectId: ref("proj-1"),
      projects: ref([]),
      updateProject: vi.fn(),
      apiError: ref(null),
      pendingPromptText: vi.fn(() => ""),
      clearPendingPrompt: vi.fn(() => null),
      clearPendingPromptReplayState: vi.fn(),
      markPromptConsumed: vi.fn(),
      markPromptCancelled: vi.fn(),
      markPromptRetired: vi.fn(),
      reconcilePendingPromptsByClientMessageIds: vi.fn(),
      applyPromptReconciliation: vi.fn(),
      dismissPromptByClientMessageId: vi.fn(),
      removeQueuedPrompt: vi.fn(),
      cancelPendingResume: vi.fn(),
      finalizeAssistant: vi.fn(),
      commandKeyForWsEvent: vi.fn(() => ""),
      ingestCommand: vi.fn(),
      upsertExecuteBlock: vi.fn(),
      ingestCommandActivity: vi.fn(),
      ingestExploredActivity: vi.fn(),
      upsertLiveActivity: vi.fn(),
      refreshModelPreferences: vi.fn(async () => null),
      clearStreamTracking: vi.fn(),
      resetTurnPatchSummary: vi.fn(),
      pushMessageBeforeLive: vi.fn(),
      setMessages: vi.fn(),
      markTurnTerminal: vi.fn(),
      onHistoryReset: vi.fn(),
      onSeq: vi.fn(),
    } as any);

    // Authoritative `agents` sync frame pushed when Settings -> Roles -> Reviewer changes.
    handler({
      type: "agents",
      activeAgentId: "agy:519",
      agents: makeRuntimes().agents,
      effectiveModel: "gemini-3.1-pro-519",
      effectiveModelReasoningEffort: "high",
      authoritative: true,
    });

    expect(rt.activeAgentId.value).toBe("agy:519");
    expect(rt.modelId.value).toBe("gemini-3.1-pro-519");
    expect(rt.modelReasoningEffort.value).toBe("high");
    expect(readModelIdPreference("proj-1", "main", "agy:519")).toBe("gemini-3.1-pro-519");
    expect(readReasoningEffortPreference("proj-1", "actions", "agy:519", "main")).toBe("high");
  });

  it("omits raw internal Antigravity account IDs when a saved Reviewer account is unavailable", async () => {
    const models = makeModels();
    const runtimes: RuntimesSnapshot = {
      activeAgentId: "native",
      agents: [{ id: "native", name: "Native", kind: "native", ready: true }],
    };
    const profiles: RoleProfile[] = [
      {
        id: "profile-default-acopilot",
        role: "acopilot",
        model_id: "model-native-cpa",
        reasoning_effort: "high",
        system_prompt: "acopilot prompt",
      },
      {
        id: "profile-default-reviewer",
        role: "reviewer",
        model_id: "gemini-3.1-pro-519",
        agent_id: "agy:519",
        reasoning_effort: "high",
        system_prompt: "reviewer prompt",
      },
    ];
    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/role-profiles") return structuredClone(profiles);
        if (url === "/api/models") return structuredClone(models);
        if (url === "/api/runtimes") return structuredClone(runtimes);
        return [];
      }),
      put: vi.fn(),
    };

    const wrapper = mount(RoleSettings, {
      props: { api: api as any },
      global: { stubs: { teleport: true } },
    });
    await flushPromises();
    await wrapper.get('[data-testid="lane-prompt-lane-reviewer"]').trigger("click");

    const summary = wrapper.get('[data-testid="role-runtime-select"]').text();
    expect(summary).toContain("Antigravity account");
    expect(summary).toContain("Unavailable");
    expect(summary).not.toContain("agy:519");

    wrapper.unmount();
  });
});
