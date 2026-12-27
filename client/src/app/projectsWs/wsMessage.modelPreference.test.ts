import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createAppContext, type AppContext } from "../controller";
import { createChatActions } from "../chat";
import {
  readModelIdPreference,
  readReasoningEffortPreference,
  writeModelPreference,
  writeReasoningEffortPreference,
} from "../../lib/preferencesStore";
import type { ProjectRuntime } from "../controllerTypes";

import { createWsMessageHandler } from "./wsMessage";

const SERVER_DEFAULT_MODEL = "gemini-3.8-flash-high";

function setup(options: {
  chatSessionId?: string;
  preferenceLane?: "actions" | "acopilot";
  refreshModelPreferences?: (rt: ProjectRuntime) => Promise<{ modelId: string; label: string } | null>;
} = {}): { rt: ProjectRuntime; handler: (msg: unknown) => void; send: ReturnType<typeof vi.fn> } {
  const ctx = createAppContext();
  const chat = createChatActions(ctx as AppContext);
  const rt = options.preferenceLane === "actions" ? ctx.getRuntime("default") : ctx.getAcopilotRuntime("default");
  rt.projectSessionId = "default";
  rt.chatSessionId = options.chatSessionId ?? (options.preferenceLane === "actions" ? "main" : "advisor");
  const send = vi.fn();
  const handler = createWsMessageHandler({
    projects: ctx.projects,
    pid: "default",
    rt,
    preferenceLane: options.preferenceLane,
    wsInstance: { send },
    maxTurnCommands: 64,
    randomId: ctx.randomId,
    updateProject: vi.fn(),
    refreshModelPreferences: options.refreshModelPreferences,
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
  return { rt, handler, send };
}

function welcomeFrame(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    type: "welcome",
    chatSessionId: "advisor",
    threadId: null,
    contextMode: "fresh",
    inFlight: false,
    activeAgentId: "codex",
    effectiveModel: SERVER_DEFAULT_MODEL,
    effectiveModelReasoningEffort: "high",
    ...overrides,
  };
}

function resultFrame(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    type: "result",
    ok: true,
    output: "done",
    activeAgentId: "codex",
    effectiveModel: SERVER_DEFAULT_MODEL,
    effectiveModelReasoningEffort: "high",
    ...overrides,
  };
}

describe("wsMessage applyEffectiveState model preference guard", () => {
  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
  });

  afterEach(() => {
    localStorage.clear();
    sessionStorage.clear();
    vi.clearAllMocks();
  });

  it("welcome does not overwrite a stored lane+agent selection or persist the server default", () => {
    const { rt, handler } = setup();
    rt.activeAgentId.value = "codex";
    rt.modelId.value = "gpt-4o";
    rt.modelReasoningEffort.value = "low";
    writeModelPreference("default", "advisor", "codex", { modelId: "gpt-4o", effort: "low" });

    handler(welcomeFrame());

    expect(rt.modelId.value).toBe("gpt-4o");
    expect(rt.modelReasoningEffort.value).toBe("low");
    expect(readModelIdPreference("default", "advisor", "codex")).toBe("gpt-4o");
    expect(readReasoningEffortPreference("default", "advisor", "codex")).toBe("low");
  });

  it("welcome applies and persists the server default when no preference is stored", () => {
    const { rt, handler } = setup();
    rt.activeAgentId.value = "codex";
    rt.modelId.value = "auto";

    handler(welcomeFrame({ effectiveModelReasoningEffort: "medium" }));

    expect(rt.modelId.value).toBe(SERVER_DEFAULT_MODEL);
    expect(rt.modelReasoningEffort.value).toBe("medium");
    expect(readModelIdPreference("default", "advisor", "codex")).toBe(SERVER_DEFAULT_MODEL);
    expect(readReasoningEffortPreference("default", "advisor", "codex")).toBe("medium");
  });

  it("restores lane-wide reasoning effort after switching to a new chat session", () => {
    const { rt, handler } = setup({ chatSessionId: "new-chat-session", preferenceLane: "actions" });
    rt.activeAgentId.value = "codex";
    writeReasoningEffortPreference("default", "actions", "codex", "max");

    handler({
      ...welcomeFrame({ effectiveModelReasoningEffort: "high" }),
      chatSessionId: "new-chat-session",
    });

    expect(rt.modelReasoningEffort.value).toBe("max");
    expect(readReasoningEffortPreference("default", "actions", "codex")).toBe("max");
  });

  it("handles a model override result without terminating the active chat turn", () => {
    const { rt, handler } = setup();
    rt.busy.value = true;
    rt.turnInFlight = true;

    handler({
      type: "result",
      ok: true,
      kind: "model_override",
      output: "Model switched to gpt-4o (low)",
      model: "gpt-4o",
      model_display_name: "gpt-4o",
      model_reasoning_effort: "low",
    });

    expect(rt.modelId.value).toBe("gpt-4o");
    expect(rt.modelReasoningEffort.value).toBe("low");
    expect(rt.busy.value).toBe(true);
    expect(rt.turnInFlight).toBe(true);
    expect(rt.laneStatus.value).toEqual({ kind: "info", message: "Model switched to: gpt-4o (low)" });
  });

  it("displays the alias while retaining the catalog ID as the session selection", () => {
    const { rt, handler } = setup();
    handler({ type: "result", ok: true, kind: "model_override", model: "catalog-9d631a", model_display_name: "My conversation model", model_reasoning_effort: "high" });
    expect(rt.modelId.value).toBe("catalog-9d631a");
    expect(rt.laneStatus.value?.message).toBe("Model switched to: My conversation model (high)");
    expect(rt.laneStatus.value?.message).not.toContain("catalog-9d631a");
  });

  it("surfaces a model override failure without changing the selected model", () => {
    const { rt, handler } = setup();
    rt.modelId.value = "gpt-4.1";

    handler({
      type: "result",
      ok: false,
      kind: "model_override",
      output: "Unknown or disabled model: missing-model",
    });

    expect(rt.modelId.value).toBe("gpt-4.1");
    expect(rt.laneStatus.value).toEqual({
      kind: "error",
      message: "Unknown or disabled model: missing-model",
    });
  });

  it("refreshes the saved selection and names the fallback after a removed conversation model is rejected", async () => {
    const refreshModelPreferences = vi.fn().mockResolvedValue({
      modelId: "fallback-id",
      label: "Fallback Model",
    });
    const { rt, handler } = setup({ refreshModelPreferences });
    rt.modelId.value = "removed-model";

    handler({
      type: "error",
      message: "Conversation model 'removed-model' is not available in the conversation service; select one of: Fallback Model.",
      errorInfo: {
        code: "conversation_model_unavailable",
        retryable: false,
        needsReset: false,
        requestedModel: "removed-model",
      },
    });

    await vi.waitFor(() => {
      expect(refreshModelPreferences).toHaveBeenCalledWith(rt);
      expect(rt.laneStatus.value?.message).toContain("已切换到可用模型：Fallback Model。请重新发送。");
    });
  });

  it("omits the prompt retry hint when a model_override fails with conversation_model_unavailable", async () => {
    const refreshModelPreferences = vi.fn().mockResolvedValue({
      modelId: "model-native-1",
      label: "gpt-5.6-luna",
    });
    const { rt, handler } = setup({ refreshModelPreferences });
    rt.modelId.value = "removed-model";

    handler({
      type: "result",
      ok: false,
      kind: "model_override",
      output: "Model 'removed-model' is not available for runtime 'native'.",
      errorInfo: {
        code: "conversation_model_unavailable",
        retryable: false,
        needsReset: false,
        requestedModel: "removed-model",
      },
    });

    await vi.waitFor(() => {
      expect(refreshModelPreferences).toHaveBeenCalledWith(rt);
      expect(rt.laneStatus.value?.message).toContain("已切换到可用模型：gpt-5.6-luna。");
      expect(rt.laneStatus.value?.message).not.toContain("请重新发送");
    });
  });

  it("silently reconciles passive sync model_override failures using server activeAgentId without an error banner", async () => {
    const observedAgents: string[] = [];
    const refreshModelPreferences = vi.fn(async (targetRt: typeof rt) => {
      observedAgents.push(targetRt.activeAgentId.value);
      return {
        modelId: "agy:claude-sonnet-4",
        label: "Claude Sonnet 4",
      };
    });
    const { rt, handler } = setup({ refreshModelPreferences });
    rt.activeAgentId.value = "native";
    rt.modelId.value = "model-7dca5c6a-73c9-40fc-8c5c-ef2897103660";
    rt.laneStatus.value = { kind: "progress", message: "Switching model: gemini-4-neon…" };

    handler({
      type: "result",
      ok: false,
      kind: "model_override",
      source: "sync",
      activeAgentId: "agy",
      output: "Model 'model-7dca5c6a-73c9-40fc-8c5c-ef2897103660' is not available for runtime 'agy'.",
      errorInfo: {
        code: "conversation_model_unavailable",
        retryable: false,
        needsReset: false,
        requestedModel: "model-7dca5c6a-73c9-40fc-8c5c-ef2897103660",
      },
    });

    await vi.waitFor(() => {
      expect(refreshModelPreferences).toHaveBeenCalledWith(rt);
      expect(observedAgents).toEqual(["agy"]);
      expect(rt.activeAgentId.value).toBe("agy");
      expect(rt.laneStatus.value).toBeNull();
    });

    // Must preserve an active non-progress lane notice (e.g. quota auto-resume info).
    rt.laneStatus.value = { kind: "info", message: "额度已耗尽，将于 14:30 自动恢复" };
    handler({
      type: "result",
      ok: false,
      kind: "model_override",
      source: "sync",
      activeAgentId: "agy",
      output: "Model 'model-7dca5c6a-73c9-40fc-8c5c-ef2897103660' is not available for runtime 'agy'.",
      errorInfo: {
        code: "conversation_model_unavailable",
        retryable: false,
        needsReset: false,
        requestedModel: "model-7dca5c6a-73c9-40fc-8c5c-ef2897103660",
      },
    });
    await vi.waitFor(() => {
      expect(refreshModelPreferences).toHaveBeenCalledTimes(2);
      expect(rt.laneStatus.value).toEqual({
        kind: "info",
        message: "额度已耗尽，将于 14:30 自动恢复",
      });
    });
  });

  it("syncs server activeAgentId on explicit model_override failure and suppresses contradictory same-model fallback", async () => {
    const observedAgents: string[] = [];
    const refreshModelPreferences = vi.fn(async (targetRt: typeof rt) => {
      observedAgents.push(targetRt.activeAgentId.value);
      return {
        modelId: "model-7dca5c6a-73c9-40fc-8c5c-ef2897103660",
        label: "gemini-4-neon",
      };
    });
    const { rt, handler } = setup({ refreshModelPreferences });
    rt.activeAgentId.value = "native";

    handler({
      type: "result",
      ok: false,
      kind: "model_override",
      activeAgentId: "agy",
      output: "Model 'model-7dca5c6a-73c9-40fc-8c5c-ef2897103660' is not available for runtime 'agy'.",
      errorInfo: {
        code: "conversation_model_unavailable",
        retryable: false,
        needsReset: false,
        requestedModel: "model-7dca5c6a-73c9-40fc-8c5c-ef2897103660",
      },
    });

    await vi.waitFor(() => {
      expect(refreshModelPreferences).toHaveBeenCalledWith(rt);
      expect(observedAgents).toEqual(["agy"]);
      expect(rt.activeAgentId.value).toBe("agy");
      expect(rt.laneStatus.value?.kind).toBe("error");
      expect(rt.laneStatus.value?.message).not.toContain("已切换到可用模型：gemini-4-neon");
    });
  });

  it("applies server-reconciled fallback agent and effective model on agents broadcast without error status", () => {
    const { rt, handler, send } = setup();
    rt.activeAgentId.value = "agy";
    rt.modelId.value = "gemini-4-hydrogen";
    writeModelPreference("default", "advisor", "native", { modelId: "model-native-saved", effort: "medium" });

    handler({
      type: "agents",
      activeAgentId: "native",
      effectiveModel: "model-native-default",
      effectiveModelReasoningEffort: "high",
      agents: [
        { id: "native", name: "Native", ready: true },
        { id: "agy", name: "Antigravity", ready: false, error: "Signed out." },
      ],
    });

    expect(rt.activeAgentId.value).toBe("native");
    expect(rt.modelId.value).toBe("model-native-saved");
    expect(rt.modelReasoningEffort.value).toBe("medium");
    expect(rt.laneStatus.value).toBeNull();
    expect(send).not.toHaveBeenCalled();
  });

  it("syncs set_agent and restores fallback model preference when an agents broadcast omits activeAgentId", () => {
    const { rt, handler, send } = setup();
    rt.activeAgentId.value = "agy";
    rt.modelId.value = "gemini-4-hydrogen";
    rt.modelReasoningEffort.value = "xhigh";
    writeModelPreference("default", "advisor", "native", { modelId: "model-native-saved" });
    writeReasoningEffortPreference("default", "acopilot", "native", "low");

    handler({
      type: "agents",
      agents: [
        { id: "native", name: "Native", ready: true },
        { id: "agy", name: "Antigravity", ready: false, error: "Signed out." },
      ],
    });

    expect(rt.activeAgentId.value).toBe("native");
    expect(rt.modelId.value).toBe("model-native-saved");
    expect(rt.modelReasoningEffort.value).toBe("low");
    expect(send).toHaveBeenCalledWith("set_agent", { agentId: "native" });
  });

  it("welcome scopes the stored preference lookup to the payload's active agent", () => {
    const { rt, handler } = setup();
    rt.activeAgentId.value = "codex";
    writeModelPreference("default", "advisor", "claude", { modelId: "claude-opus-5" });

    handler(welcomeFrame({ activeAgentId: "claude" }));

    expect(rt.activeAgentId.value).toBe("claude");
    expect(rt.modelId.value).toBe("claude-opus-5");
  });

  it("welcome applies the server default when only another agent has a stored preference", () => {
    const { rt, handler } = setup();
    rt.activeAgentId.value = "codex";
    rt.modelId.value = "auto";
    writeModelPreference("default", "advisor", "claude", { modelId: "claude-opus-5" });

    handler(welcomeFrame());

    expect(rt.modelId.value).toBe(SERVER_DEFAULT_MODEL);
    expect(readModelIdPreference("default", "advisor", "claude")).toBe("claude-opus-5");
  });

  it("result does not overwrite a stored lane+agent selection or persist the server default", () => {
    const { rt, handler } = setup();
    rt.activeAgentId.value = "codex";
    rt.modelId.value = "gpt-4o";
    rt.modelReasoningEffort.value = "low";
    writeModelPreference("default", "advisor", "codex", { modelId: "gpt-4o", effort: "low" });

    handler(resultFrame());

    expect(rt.modelId.value).toBe("gpt-4o");
    expect(rt.modelReasoningEffort.value).toBe("low");
    expect(readModelIdPreference("default", "advisor", "codex")).toBe("gpt-4o");
    expect(readReasoningEffortPreference("default", "advisor", "codex")).toBe("low");
  });

  it("result applies and persists the server default when no preference is stored", () => {
    const { rt, handler } = setup();
    rt.activeAgentId.value = "codex";
    rt.modelId.value = "auto";

    handler(resultFrame());

    expect(rt.modelId.value).toBe(SERVER_DEFAULT_MODEL);
    expect(readModelIdPreference("default", "advisor", "codex")).toBe(SERVER_DEFAULT_MODEL);
  });
});
