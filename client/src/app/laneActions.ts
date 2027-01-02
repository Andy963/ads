 import {
   normalizeModelId,
   normalizeReasoningEffort,
 } from "../lib/chatPreferences";
 import {
   readModelIdPreference,
   readReasoningEffortPreference,
   writeModelPreference,
  writeReasoningEffortPreference,
 } from "../lib/preferencesStore";
 import { supportsAgentModel } from "../lib/model_agent";
 import { isPassiveModelSync } from "../lib/modelSyncContext";

 import type { ModelConfig } from "../api/types";
 import type { AppContext } from "./controller";
 import type { ChatActions } from "./chat";
 import type { IncomingImage, ProjectRuntime } from "./controller";

export type LaneDeps = {
  connectWs: (projectId?: string) => Promise<void>;
  connectAcopilotWs: (projectId?: string) => Promise<void>;
};

type RuntimeWebSocket = {
  send?: (
    type: string,
    payload?: unknown,
    options?: { clientMessageId?: string },
  ) => boolean;
};

function clearRuntimeNoticeTimer(rt: Pick<ProjectRuntime, "noticeTimer">): void {
   if (rt.noticeTimer === null) return;
   try {
     clearTimeout(rt.noticeTimer);
   } catch {
     // ignore
   }
   rt.noticeTimer = null;
 }

 export function createLaneActions(ctx: AppContext & ChatActions, deps: LaneDeps) {
   const {
     api,
     activeProjectId,
     activeProject,
    runtimeByProjectId,
    acopilotRuntimeByProjectId,
     normalizeProjectId,
     getRuntime,
     getAcopilotRuntime,
     activeRuntime,
     activeAcopilotRuntime,
    apiError,
    models,
    withWorkspaceQuery,
    pendingImages,
    clearConversationForResume,
    cancelPendingResume,
    clearPendingPromptReplayState,
    threadReset,
    enqueueMainPrompt,
    enqueuePrompt,
    removeQueuedPrompt,
    retryQueuedPrompt,
    promoteQueuedPrompt,
    randomUuid,
   } = ctx;

   const setNotice = (message: string, projectId: string = activeProjectId.value): void => {
     const pid = normalizeProjectId(projectId);
     const rt = getRuntime(pid);
     rt.apiNotice.value = message;
     clearRuntimeNoticeTimer(rt);
     rt.noticeTimer = window.setTimeout(() => {
       rt.noticeTimer = null;
       rt.apiNotice.value = null;
     }, 3000);
   };

   const clearNotice = (projectId: string = activeProjectId.value): void => {
     const pid = normalizeProjectId(projectId);
     const rt = getRuntime(pid);
     rt.apiNotice.value = null;
     clearRuntimeNoticeTimer(rt);
   };

   const resolveStorageSessionId = (rt: ProjectRuntime): string => {
     const projectSessionId = String(rt.projectSessionId ?? "").trim();
     if (projectSessionId) {
       return projectSessionId;
     }
     return String(activeProject.value?.sessionId ?? "").trim();
   };

   const reconcileRuntimeModel = (enabledModels: ModelConfig[], rt: ProjectRuntime): void => {
     const sessionId = resolveStorageSessionId(rt);
     if (!sessionId) return;
     if (enabledModels.length === 0) return;
     const agentId = String(rt.activeAgentId.value ?? "").trim();
     const compatibleModels = agentId
       ? enabledModels.filter((model) => supportsAgentModel({ agentId, model }))
       : enabledModels;
     const compatibleIds = new Set(
       compatibleModels.map((model) => String(model.id).trim()).filter(Boolean),
     );
     const knownIds = new Set(
       enabledModels.map((model) => String(model.id).trim()).filter(Boolean),
     );
     const fallback = compatibleModels.find((model) => model.isDefault) ?? compatibleModels[0] ?? null;
     const fallbackModelId = String(fallback?.id ?? "").trim();
     const stored = readModelIdPreference(sessionId, rt.chatSessionId, agentId);

     const storedModelId = stored === null ? null : normalizeModelId(stored);
     let candidate = storedModelId ?? normalizeModelId(rt.modelId.value);
     const legacyMatches = compatibleModels.filter((model) => model.modelId === candidate);
     if (!knownIds.has(candidate) && legacyMatches.length === 1) candidate = legacyMatches[0].id;
     if (candidate === "auto" || !compatibleIds.has(candidate)) {
       candidate = fallbackModelId || "auto";
     }

     rt.modelId.value = candidate;
     if (candidate !== "auto" && storedModelId !== candidate) {
       writeModelPreference(sessionId, rt.chatSessionId, agentId, { modelId: candidate });
     }
   };

   const loadModels = async (): Promise<void> => {
     models.value = await api.get<ModelConfig[]>("/api/models");
     const enabledModels = models.value.filter((m) => m.isEnabled);
     const runtimes = new Set<ProjectRuntime>([
       ...runtimeByProjectId.values(),
       ...acopilotRuntimeByProjectId.values(),
       activeRuntime.value,
       activeAcopilotRuntime.value,
     ]);
     for (const rt of runtimes) reconcileRuntimeModel(enabledModels, rt);
   };

   const refreshModelSelection = async (rt: ProjectRuntime): Promise<{ modelId: string; label: string } | null> => {
     await loadModels();
     const modelId = normalizeModelId(rt.modelId.value);
     if (!modelId || modelId === "auto") return null;
     const config = models.value.find((item) => item.id === modelId);
     return { modelId, label: config?.displayName?.trim() || config?.modelId || modelId };
   };

   const sendMainPrompt = (content: string): void => {
     apiError.value = null;
     const worker = activeRuntime.value;
     const text = String(content ?? "");
     const images = pendingImages.value.slice();
     pendingImages.value = [];
     if (text.trim().toLowerCase() === "/clear") {
       clearActiveChat();
       worker.composerDraft.value = "";
       return;
     }
     enqueueMainPrompt(text, images);
     worker.composerDraft.value = "";
   };

   const sendMainPromptImmediate = (content: string): void => {
     apiError.value = null;
     const worker = activeRuntime.value;
     const text = String(content ?? "");
     const images = pendingImages.value.slice();
     pendingImages.value = [];
     if (text.trim().toLowerCase() === "/clear") {
       clearActiveChat();
       worker.composerDraft.value = "";
       return;
     }
     enqueuePrompt(text, images, worker, { interruptCurrent: true });
     worker.composerDraft.value = "";
   };

   const sendAcopilotPrompt = (content: string): void => {
     apiError.value = null;
     const text = String(content ?? "");
     const advisor = activeAcopilotRuntime.value;
     const images = advisor.pendingImages.value.slice();
     advisor.pendingImages.value = [];
     if (text.trim().toLowerCase() === "/clear") {
       clearAcopilotChat();
       advisor.composerDraft.value = "";
       return;
     }
     enqueuePrompt(text, images, advisor);
     advisor.composerDraft.value = "";
   };

   const sendAcopilotPromptImmediate = (content: string): void => {
     apiError.value = null;
     const text = String(content ?? "");
     const advisor = activeAcopilotRuntime.value;
     const images = advisor.pendingImages.value.slice();
     advisor.pendingImages.value = [];
     if (text.trim().toLowerCase() === "/clear") {
       clearAcopilotChat();
       advisor.composerDraft.value = "";
       return;
     }
     enqueuePrompt(text, images, advisor, { interruptCurrent: true });
     advisor.composerDraft.value = "";
   };

   const persistReasoningEffort = (rt: ProjectRuntime, lane: "actions" | "acopilot"): void => {
     const sessionId = resolveStorageSessionId(rt);
     if (!sessionId) return;
     const effort = normalizeReasoningEffort(rt.modelReasoningEffort.value);
     writeReasoningEffortPreference(sessionId, lane, rt.activeAgentId.value, effort);
   };

   const persistModelId = (rt: ProjectRuntime): void => {
     const sessionId = resolveStorageSessionId(rt);
     if (!sessionId) return;
     const modelId = normalizeModelId(rt.modelId.value);
     const agentId = String(rt.activeAgentId.value ?? "").trim();
     if (agentId && modelId && modelId !== "auto") {
       const matched = models.value.find((item) => String(item.id).trim() === modelId);
       if (matched && !supportsAgentModel({ agentId, model: matched })) {
         return;
       }
     }
     writeModelPreference(sessionId, rt.chatSessionId, agentId, { modelId });
   };

  const sendModelOverride = (rt: ProjectRuntime, options: { passive?: boolean } = {}): void => {
    const model = normalizeModelId(rt.modelId.value);
    if (model === "auto") return;

    const socket = rt.ws as RuntimeWebSocket | null;
    if (!socket?.send) return;

    const passive = options.passive ?? isPassiveModelSync();
    const effort = normalizeReasoningEffort(rt.modelReasoningEffort.value);
    const payload: Record<string, unknown> = {
      model,
      model_reasoning_effort: effort,
    };
    if (passive) {
      payload.source = "sync";
    }
    const accepted = socket.send(
      "model_override",
      payload,
      { clientMessageId: randomUuid() },
    );
    if (accepted === false) {
      rt.laneStatus.value = { kind: "error", message: "Model switch failed: the current chat connection is unavailable." };
      return;
    }
    if (
      passive &&
      rt.laneStatus.value?.kind === "info" &&
      rt.laneStatus.value.message.includes("自动恢复")
    ) {
      return;
    }
    const config = models.value.find(item => item.id === model);
    const label = config?.displayName?.trim() || config?.modelId || "Model";
    rt.laneStatus.value = { kind: "progress", message: `Switching model: ${label}…` };
  };

   const setMainModelReasoningEffort = (effort: string): void => {
     apiError.value = null;
     const rt = activeRuntime.value;
     rt.modelReasoningEffort.value = normalizeReasoningEffort(effort);
     persistReasoningEffort(rt, "actions");
     sendModelOverride(rt);
   };

   const setMainModelId = (modelId: string): void => {
     apiError.value = null;
     const rt = activeRuntime.value;
     rt.modelId.value = normalizeModelId(modelId);
     persistModelId(rt);
     sendModelOverride(rt);
   };

   const setAcopilotModelReasoningEffort = (effort: string): void => {
     apiError.value = null;
     const rt = activeAcopilotRuntime.value;
     rt.modelReasoningEffort.value = normalizeReasoningEffort(effort);
     persistReasoningEffort(rt, "acopilot");
     sendModelOverride(rt);
   };

   const setAcopilotModelId = (modelId: string): void => {
     apiError.value = null;
     const rt = activeAcopilotRuntime.value;
     rt.modelId.value = normalizeModelId(modelId);
     persistModelId(rt);
     sendModelOverride(rt);
   };

   const alignRuntimeModelForAgent = (rt: ProjectRuntime, agentId: string, lane: "actions" | "acopilot"): void => {
     const nextAgentId = String(agentId ?? "").trim();
     if (!nextAgentId) return;
     const sessionId = resolveStorageSessionId(rt);
     if (sessionId) {
       try {
         const storedModel = readModelIdPreference(sessionId, rt.chatSessionId, nextAgentId);
         if (storedModel !== null) {
           rt.modelId.value = normalizeModelId(storedModel);
         }
         const storedEffort = readReasoningEffortPreference(sessionId, lane, nextAgentId, rt.chatSessionId);
         if (storedEffort !== null) {
           rt.modelReasoningEffort.value = normalizeReasoningEffort(storedEffort);
         }
       } catch {
         // ignore
       }
     }
     const current = normalizeModelId(rt.modelId.value);
     if (current === "auto") return;
     const enabledModels = models.value.filter((model) => model.isEnabled);
     const currentModel = enabledModels.find((model) => String(model.id).trim() === current);
     if (currentModel && supportsAgentModel({ agentId: nextAgentId, model: currentModel })) {
       return;
     }
     const compatibleModels = enabledModels.filter((model) => supportsAgentModel({ agentId: nextAgentId, model }));
     const fallback = compatibleModels.find((model) => model.isDefault) ?? compatibleModels[0] ?? null;
     const fallbackId = String(fallback?.id ?? "").trim();
     if (!fallbackId || fallbackId === current) return;
     rt.modelId.value = normalizeModelId(fallbackId);
     if (sessionId) {
       writeModelPreference(sessionId, rt.chatSessionId, nextAgentId, { modelId: rt.modelId.value });
     }
   };

   const switchMainAgent = (agentId: string): void => {
     apiError.value = null;
     const next = String(agentId ?? "").trim();
     if (!next) return;
     const rt = activeRuntime.value;
     if (!rt.availableAgents.value.some((agent) => agent.id === next && agent.ready)) return;
     if (rt.activeAgentId.value !== next && rt.contextUsage) {
       rt.contextUsage.value = null;
     }
     rt.activeAgentId.value = next;
     alignRuntimeModelForAgent(rt, next, "actions");
     const payload: Record<string, string> = { agentId: next };
     const nextModel = normalizeModelId(rt.modelId.value);
     if (nextModel && nextModel !== "auto") {
       payload.model = nextModel;
     }
     const nextEffort = normalizeReasoningEffort(rt.modelReasoningEffort.value);
     if (nextEffort) {
       payload.model_reasoning_effort = nextEffort;
     }
     rt.ws?.send?.("set_agent", payload);
   };

   const switchAcopilotAgent = (agentId: string): void => {
     apiError.value = null;
     const next = String(agentId ?? "").trim();
     if (!next) return;
     const rt = activeAcopilotRuntime.value;
     if (!rt.availableAgents.value.some((agent) => agent.id === next && agent.ready)) return;
     if (rt.activeAgentId.value !== next && rt.contextUsage) {
       rt.contextUsage.value = null;
     }
     rt.activeAgentId.value = next;
     alignRuntimeModelForAgent(rt, next, "acopilot");
     rt.ws?.send?.("set_agent", { agentId: next });
   };

   const interruptRuntime = (rt: ProjectRuntime): void => {
     const ws = rt.ws as { interrupt?: () => boolean } | null;
     if (ws?.interrupt?.() === true) return;
     const sessionId = String(rt.projectSessionId ?? "").trim();
     if (!sessionId) return;
     const params = new URLSearchParams({
       sessionId,
       chatSessionId: String(rt.chatSessionId ?? "").trim() || "main",
     });
     void api.post(withWorkspaceQuery(`/api/runs/interrupt?${params.toString()}`)).catch(() => {
       // Best-effort: user can retry or reconnect.
     });
   };

   const interruptActive = (): void => {
     interruptRuntime(activeRuntime.value);
   };

   const interruptAcopilot = (): void => {
     interruptRuntime(activeAcopilotRuntime.value);
   };

   const laneClearHistoryPayload = (rt: ProjectRuntime): { scope: "lane"; sourceChatSessionId: string } => ({
     scope: "lane",
     sourceChatSessionId: String(rt.chatSessionId ?? "").trim() || "main",
   });

  const clearActiveChat = (): void => {
    const rt = activeRuntime.value;
    const hadSocket = Boolean(rt.ws);
    rt.queuedPrompts.value = [];
    clearPendingPromptReplayState(rt);
    const accepted = threadReset(rt, {
      notice: "",
      warning: null,
      keepLatestTurn: false,
      clearBackendHistory: true,
      clearHistoryPayload: laneClearHistoryPayload(rt),
      resetThreadId: true,
      source: "user_clear_active_context",
    });
    if (!accepted && hadSocket) {
      void deps.connectWs(activeProjectId.value).catch(() => {});
    }
  };

  const clearAcopilotChat = (): void => {
    const rt = activeAcopilotRuntime.value;
    const hadSocket = Boolean(rt.ws);
    rt.queuedPrompts.value = [];
    if (rt.pendingAgentHandoffs) rt.pendingAgentHandoffs.value = [];
    clearPendingPromptReplayState(rt);
    const accepted = threadReset(rt, {
      notice: "",
      warning: null,
      keepLatestTurn: false,
      clearBackendHistory: true,
      clearHistoryPayload: laneClearHistoryPayload(rt),
      resetThreadId: true,
      source: "user_clear_advisor_context",
    });
    rt.ignoreNextHistory = false;
    rt.ignoreNextHistoryGeneration = undefined;
    if (!accepted && hadSocket) {
      void deps.connectAcopilotWs(activeProjectId.value).catch(() => {});
    }
  };

  const startNewAcopilotSession = (): void => {
    const rt = activeAcopilotRuntime.value;
    const hadSocket = Boolean(rt.ws);
    rt.queuedPrompts.value = [];
    if (rt.pendingAgentHandoffs) rt.pendingAgentHandoffs.value = [];
    clearPendingPromptReplayState(rt);
    const accepted = threadReset(rt, {
      notice: "",
      warning: null,
      keepLatestTurn: false,
      clearBackendHistory: true,
      clearHistoryPayload: {
        ...laneClearHistoryPayload(rt),
        mode: "new_session",
      },
      resetThreadId: true,
      source: "user_new_advisor_session",
    });
    rt.ignoreNextHistory = false;
    rt.ignoreNextHistoryGeneration = undefined;
    if (!accepted && hadSocket) {
      void deps.connectAcopilotWs(activeProjectId.value).catch(() => {});
    }
  };

  const resumeTaskThread = async (
    projectId: string = activeProjectId.value,
    options?: { sessionId?: string },
  ): Promise<void> => {
    const pid = normalizeProjectId(projectId);
    const rt = getRuntime(pid);
    rt.apiError.value = null;
    clearNotice(pid);

    if (rt.inputLocked.value) {
      return;
    }

    clearConversationForResume(rt);
    setNotice("正在恢复上下文…", pid);

    try {
      if (!rt.ws || !rt.connected.value) {
        await deps.connectWs(pid);
      }
      const sessionId = options?.sessionId?.trim();
      const sent = sessionId ? rt.ws?.send("task_resume", { threadId: sessionId }) : rt.ws?.send("task_resume");
      if (sent === false) {
        throw new Error("WebSocket 尚未连接，请稍后重试");
      }
    } catch (error) {
      const msg = error instanceof Error ? error.message : String(error);
      rt.apiError.value = msg;
      cancelPendingResume(rt);
      rt.laneStatus.value = { kind: "error", message: `恢复上下文失败：${msg}` };
    }
  };

   const listResumableSessions = async (
     projectId: string = activeProjectId.value,
     options?: {
       search?: string;
       includeAllCwds?: boolean;
       includeNoise?: boolean;
       agentId?: string;
       cursor?: string;
     },
   ): Promise<void> => {
     const pid = normalizeProjectId(projectId);
     const rt = getAcopilotRuntime(pid);
     rt.resumableSessionsBusy.value = true;
     rt.resumableSessionsError.value = null;

     try {
       if (!rt.ws || !rt.connected.value) {
         await deps.connectAcopilotWs(pid);
       }
       const sent = rt.ws?.send("session_list", {
         search: options?.search,
         includeAllCwds: options?.includeAllCwds === true,
         includeNoise: options?.includeNoise === true,
         agentId: options?.agentId,
         cursor: options?.cursor,
       });
       if (sent === false) {
         throw new Error("WebSocket not connected");
       }
     } catch (error) {
       const msg = error instanceof Error ? error.message : String(error);
       rt.resumableSessionsError.value = msg;
       rt.resumableSessionsBusy.value = false;
     }
   };

  const loadOlderHistoryForRuntime = (rt: ProjectRuntime, limit = 40): boolean => {
    if (
      !rt.connected.value ||
      !rt.ws ||
      rt.syncInProgress ||
      !rt.transcriptAuthoritative.value ||
      rt.awaitingBootstrapHistory
    ) {
      return false;
    }
    if (!rt.hasOlderHistory?.value) return false;
    if (rt.loadingOlderHistory?.value) return false;
    const beforeId = rt.olderHistoryBeforeId;
    if (typeof beforeId !== "number" || !Number.isSafeInteger(beforeId) || beforeId <= 0) {
      return false;
    }
    const ws = rt.ws as { send?: (type: string, payload?: unknown) => boolean };
    if (typeof ws.send !== "function") return false;
    const requestId = ctx.randomId("hp");
    rt.olderHistoryRequestId = requestId;
    if (rt.loadingOlderHistory) rt.loadingOlderHistory.value = true;
    const sent = ws.send("history_page", { beforeId, limit, requestId });
    if (!sent) {
      rt.olderHistoryRequestId = null;
      if (rt.loadingOlderHistory) rt.loadingOlderHistory.value = false;
      return false;
    }
    return true;
  };

  const loadOlderAcopilotHistory = (projectId: string = activeProjectId.value): boolean => {
    const pid = normalizeProjectId(projectId);
    return loadOlderHistoryForRuntime(getAcopilotRuntime(pid));
  };

  const loadOlderMainHistory = (projectId: string = activeProjectId.value): boolean => {
    const pid = normalizeProjectId(projectId);
    return loadOlderHistoryForRuntime(getRuntime(pid));
  };

  const resumeAcopilotThread = async (
    projectId: string = activeProjectId.value,
    options?: { sessionId?: string },
  ): Promise<void> => {
    const pid = normalizeProjectId(projectId);
    const rt = getAcopilotRuntime(pid);
    rt.apiError.value = null;
    clearNotice(pid);

    if (rt.inputLocked.value) {
      return;
    }

    clearConversationForResume(rt);
    setNotice("正在恢复上下文…", pid);

    try {
      if (!rt.ws || !rt.connected.value) {
        await deps.connectAcopilotWs(pid);
      }
      const sessionId = options?.sessionId?.trim();
      const sent = sessionId ? rt.ws?.send("task_resume", { threadId: sessionId }) : rt.ws?.send("task_resume");
      if (sent === false) {
        throw new Error("WebSocket 尚未连接，请稍后重试");
      }
    } catch (error) {
      const msg = error instanceof Error ? error.message : String(error);
      rt.apiError.value = msg;
      cancelPendingResume(rt);
      rt.laneStatus.value = { kind: "error", message: `恢复上下文失败：${msg}` };
    }
  };

   const addPendingImages = (images: IncomingImage[]): void => {
     pendingImages.value.push(...images);
   };

   const clearPendingImages = (): void => {
     pendingImages.value = [];
   };

   const removePendingImage = (index: number): void => {
     if (index >= 0 && index < pendingImages.value.length) {
       pendingImages.value.splice(index, 1);
     }
   };

   const addAcopilotPendingImages = (images: IncomingImage[]): void => {
     activeAcopilotRuntime.value.pendingImages.value.push(...images);
   };

   const clearAcopilotPendingImages = (): void => {
     activeAcopilotRuntime.value.pendingImages.value = [];
   };

   const removeAcopilotPendingImage = (index: number): void => {
     const list = activeAcopilotRuntime.value.pendingImages.value;
     if (index >= 0 && index < list.length) {
       list.splice(index, 1);
     }
   };

  const removeAcopilotQueuedPrompt = (promptId: string): void => {
    removeQueuedPrompt(promptId, activeAcopilotRuntime.value);
  };

  const retryAcopilotQueuedPrompt = (promptId: string): void => {
    retryQueuedPrompt(promptId, activeAcopilotRuntime.value);
  };

  const promoteAcopilotQueuedPrompt = (promptId: string): void => {
    promoteQueuedPrompt(promptId, activeAcopilotRuntime.value);
  };

  return {
    setNotice,
    clearNotice,
    loadModels,
    refreshModelSelection,
    sendMainPrompt,
    sendMainPromptImmediate,
    sendAcopilotPrompt,
    sendAcopilotPromptImmediate,
    switchMainAgent,
    switchAcopilotAgent,
    interruptActive,
    interruptAcopilot,
    clearActiveChat,
    clearAcopilotChat,
    startNewAcopilotSession,
    resumeTaskThread,
    listResumableSessions,
    loadOlderAcopilotHistory,
    loadOlderMainHistory,
    resumeAcopilotThread,
    addPendingImages,
    clearPendingImages,
    removePendingImage,
    addAcopilotPendingImages,
    clearAcopilotPendingImages,
    removeAcopilotPendingImage,
    removeAcopilotQueuedPrompt,
    retryAcopilotQueuedPrompt,
    promoteAcopilotQueuedPrompt,
    setMainModelReasoningEffort,
    setAcopilotModelReasoningEffort,
    setMainModelId,
    setAcopilotModelId,
  };
}

export type LaneActions = ReturnType<typeof createLaneActions>;
