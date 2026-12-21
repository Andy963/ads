import { getProjectWebSocketLane } from "../../api/ws";
import type { SyncEventsResponse, LaneName } from "../../api/types";
import {
  normalizeModelId,
  normalizeReasoningEffort,
} from "../../lib/chatPreferences";
import {
  readLaneGenerationPreference,
  readModelIdPreference,
  readReasoningEffortPreference,
  renameProjectPreferences,
  writeLaneGenerationPreference,
} from "../../lib/preferencesStore";

import type { AppContext, PathValidateResponse, ProjectRuntime, ProjectTab } from "../controller";
import type { ChatActions } from "../chat";

import type { WsDeps } from "./types";
import { isReconnectNotice, pickReconnectNotice } from "./reconnectNotice";
import { createSyncEventSequencer } from "./syncSequencer";
import { createWsMessageHandler } from "./wsMessage";
import {
  clearPreviousSessionInputs,
  confirmChatSessionSwitch,
  pendingChatSessionSwitch,
  persistChatSessionSelection,
} from "./chatSessionSelection";
import { WIRE_ACOPILOT_SESSION_ID } from "../../lib/laneWire";
import { ACOPILOT_LANE_ID } from "../../lib/laneIds";
import { setLaneSyncInProgress, touchLaneConnectionPhase } from "../../lib/laneConnectionPhase";

const TERMINAL_BOOTSTRAP_COVERED_EVENT_TYPES = new Set([
  "history",
  "in_flight",
  "delta",
  "delta_snapshot",
  "result",
  "error",
  "status",
  "command",
  "command_snapshot",
  "patch",
  "explored",
  "plan",
  "agent",
  "subagent",
  "phase_complete",
]);
const BOOTSTRAP_HISTORY_WATCHDOG_MS = 5000;
const CONNECTION_BOOTSTRAP_WATCHDOG_MS = 5000;

export function createWebSocketActions(ctx: AppContext & ChatActions, deps: WsDeps) {
  const {
    api,
    loggedIn,
    projects,
    activeProjectId,
    pendingSwitchProjectId,
    runtimeByProjectId,
    acopilotRuntimeByProjectId,
    normalizeProjectId,
    getRuntime,
    getAcopilotRuntime,
    maxTurnCommands,
    maxWsClients,
    projectAccessOrder,
  } = ctx;

  const {
    clearStepLive,
    sealActiveStreamingAssistant,
    finalizeCommandBlock,
    applyStreamingDisconnectCleanup,
    pushMessageBeforeLive,
    flushQueuedPrompts,
    applyResumeHistory,
    cancelPendingResume,
    upsertStreamingDelta,
    replaceStreamingText,
    ingestExploredActivity,
    upsertLiveActivity,
    clearPendingPrompt,
    clearPendingPromptReplayState,
    clearPendingAckTimer,
    setUserMessageDeliveryState,
    markUnacknowledgedUserMessagesUnconfirmed,
    markPromptConsumed,
    markPromptCancelled,
    markPromptRetired,
    reconcilePromptOutbox,
    applyPromptReconciliation,
    dismissPromptByClientMessageId,
    removeQueuedPrompt,
    threadReset,
    finalizeAssistant,
    commandKeyForWsEvent,
    ingestCommand,
    upsertExecuteBlock,
    ingestCommandActivity,
    enqueuePrompt,
    setMessages,
  } = ctx;

  const restoreReasoningEffort = (rt: ProjectRuntime, lane: "actions" | "acopilot"): void => {
    const sessionId = String(rt.projectSessionId ?? "").trim();
    if (!sessionId) return;
    const stored = readReasoningEffortPreference(sessionId, lane, rt.activeAgentId.value, rt.chatSessionId);
    if (stored !== null) {
      rt.modelReasoningEffort.value = normalizeReasoningEffort(stored);
    }
  };

  const restoreModelId = (rt: ProjectRuntime): void => {
    const sessionId = String(rt.projectSessionId ?? "").trim();
    if (!sessionId) return;
    const stored = readModelIdPreference(sessionId, rt.chatSessionId, rt.activeAgentId.value);
    if (stored !== null) {
      rt.modelId.value = normalizeModelId(stored);
    }
  };

  const clearReconnectTimer = (rt: {
    reconnectTimer: number | null;
    connectionPhaseRevision: { value: number };
  }): void => {
    if (rt.reconnectTimer === null) return;
    try {
      clearTimeout(rt.reconnectTimer);
    } catch {
      // ignore
    }
    rt.reconnectTimer = null;
    touchLaneConnectionPhase(rt);
  };

  const clearConnectionWatchdog = (rt: { connectionWatchdogTimer: number | null }): void => {
    if (rt.connectionWatchdogTimer === null) return;
    try {
      clearTimeout(rt.connectionWatchdogTimer);
    } catch {
      // ignore
    }
    rt.connectionWatchdogTimer = null;
  };

  const clearOlderHistoryLoadInFlight = (rt: ProjectRuntime): void => {
    if (rt.loadingOlderHistory) rt.loadingOlderHistory.value = false;
    rt.olderHistoryRequestId = null;
  };

  const closeRuntimeConnection = (rt: ProjectRuntime): void => {
    clearReconnectTimer(rt);
    clearConnectionWatchdog(rt);
    clearOlderHistoryLoadInFlight(rt);
    rt.syncGeneration += 1;
    setLaneSyncInProgress(rt, false);
    rt.connectionError.value = null;
    const prev = rt.ws;
    rt.ws = null;
    try {
      prev?.close();
    } catch {
      // ignore
    }
    rt.connected.value = false;
    rt.transcriptAuthoritative.value = false;
  };

  const closeAllConnections = (): void => {
    for (const rt of runtimeByProjectId.values()) {
      rt.reconnectAttempts = 0;
      touchLaneConnectionPhase(rt);
      closeRuntimeConnection(rt);
    }
    for (const rt of acopilotRuntimeByProjectId.values()) {
      rt.reconnectAttempts = 0;
      touchLaneConnectionPhase(rt);
      closeRuntimeConnection(rt);
    }
  };

  const mergeProjectsInto = (target: ProjectTab, candidate: ProjectTab): ProjectTab => {
    const name = target.name || candidate.name;
    const initialized = target.initialized || candidate.initialized;
    const createdAt = Math.min(target.createdAt, candidate.createdAt);
    const updatedAt = Date.now();
    return { ...target, ...candidate, name, initialized, createdAt, updatedAt };
  };

  const replaceProjectId = (oldId: string, next: ProjectTab): void => {
    const current = projects.value.slice();
    const existingIdx = current.findIndex((p) => p.id === next.id);
    const oldIdx = current.findIndex((p) => p.id === oldId);
    if (oldIdx < 0) {
      return;
    }

    if (existingIdx >= 0 && existingIdx !== oldIdx) {
      const merged = mergeProjectsInto(current[existingIdx]!, next);
      current[existingIdx] = merged;
      current.splice(oldIdx, 1);
    } else {
      current[oldIdx] = next;
    }

    projects.value = current;
    if (activeProjectId.value === oldId) {
      activeProjectId.value = next.id;
    }
    if (pendingSwitchProjectId.value === oldId) {
      pendingSwitchProjectId.value = next.id;
    }
    const oldKey = normalizeProjectId(oldId);
    const nextKey = normalizeProjectId(next.id);
    if (oldKey !== nextKey) {
      const rt = runtimeByProjectId.get(oldKey);
      if (rt) {
        if (!runtimeByProjectId.has(nextKey)) {
          runtimeByProjectId.set(nextKey, rt);
        }
        runtimeByProjectId.delete(oldKey);
      }
      const acopilotRt = acopilotRuntimeByProjectId.get(oldKey);
      if (acopilotRt) {
        if (!acopilotRuntimeByProjectId.has(nextKey)) {
          acopilotRuntimeByProjectId.set(nextKey, acopilotRt);
        }
        acopilotRuntimeByProjectId.delete(oldKey);
      }
      renameProjectPreferences(oldKey, nextKey);
    }
    deps.persistProjects();
  };

  const resolveProjectIdentity = async (project: ProjectTab): Promise<{ sessionId: string; path: string } | null> => {
    if (String(project.id ?? "").trim() === "default") {
      return null;
    }
    const rawPath = String(project.path ?? "").trim();
    if (!rawPath) {
      return null;
    }
    try {
      const result = await api.get<PathValidateResponse>(`/api/paths/validate?path=${encodeURIComponent(rawPath)}`);
      if (!result.ok) {
        return null;
      }
      const sessionId = String(result.projectSessionId ?? "").trim();
      if (!sessionId) {
        return null;
      }
      const workspaceRoot = String(result.workspaceRoot ?? "").trim();
      const resolvedPath = String(result.resolvedPath ?? "").trim();
      const normalizedPath = workspaceRoot || resolvedPath || rawPath;
      return { sessionId, path: normalizedPath };
    } catch {
      return null;
    }
  };

  // A lane selector, not a wire id. It is canonical; the wire value is derived
  // only at the boundary in resolveChatSessionId.
  type WsMode = LaneName;

  const resolveChatSessionId = (project: ProjectTab, mode: WsMode): string => {
    if (mode === ACOPILOT_LANE_ID) {
      return WIRE_ACOPILOT_SESSION_ID;
    }
    return String(project.chatSessionId ?? "").trim() || "main";
  };

  const syncCursorKey = (rt: ProjectRuntime, chatSessionIdOverride?: string): string | null => {
    const sessionId = String(rt.projectSessionId ?? "").trim();
    const chatSessionId = String(chatSessionIdOverride ?? rt.chatSessionId ?? "").trim() || "main";
    return sessionId ? `ads.syncCursor.${sessionId}.${chatSessionId}` : null;
  };

  const laneGenerationScopeKey = (rt: ProjectRuntime, chatSessionIdOverride?: string): string => {
    const sessionId = String(rt.projectSessionId ?? "").trim();
    const chatSessionId = String(chatSessionIdOverride ?? rt.chatSessionId ?? "").trim() || "main";
    return `${sessionId}::${chatSessionId}`;
  };

  const readLaneGeneration = (rt: ProjectRuntime, chatSessionIdOverride?: string): number | null => {
    const sessionId = String(rt.projectSessionId ?? "").trim();
    if (!sessionId) return null;
    const chatSessionId = String(chatSessionIdOverride ?? rt.chatSessionId ?? "").trim() || "main";
    return readLaneGenerationPreference(sessionId, chatSessionId);
  };

  const writeLaneGeneration = (rt: ProjectRuntime, generation: number, chatSessionIdOverride?: string): void => {
    const sessionId = String(rt.projectSessionId ?? "").trim();
    if (!sessionId) return;
    const chatSessionId = String(chatSessionIdOverride ?? rt.chatSessionId ?? "").trim() || "main";
    writeLaneGenerationPreference(sessionId, chatSessionId, generation);
  };

  const clearOutboxForGenerationChange = (rt: ProjectRuntime): void => {
    rt.queuedPrompts.value = [];
    if (rt.pendingAgentHandoffs) rt.pendingAgentHandoffs.value = [];
    rt.pendingAckClientMessageId = null;
    clearPendingPrompt(rt);
  };

  const readSyncCursor = (rt: ProjectRuntime, chatSessionIdOverride?: string): number => {
    // Match `resumeOptions`: a positive in-memory or atomically hydrated cursor
    // is valid for resume even while `transcriptReady` is cleared mid-bootstrap,
    // so the sequencer initial cursor and handshake `afterSeq` never diverge.
    if (chatSessionIdOverride && chatSessionIdOverride !== rt.chatSessionId) return 0;
    return Number.isSafeInteger(rt.transcriptCursor) && rt.transcriptCursor > 0
      ? rt.transcriptCursor
      : 0;
  };

  const writeSyncCursor = (rt: ProjectRuntime, seq: number, chatSessionIdOverride?: string): void => {
    rt.transcriptCursor = Number.isSafeInteger(seq) && seq > 0 ? seq : 0;
    rt.transcriptCache?.schedule();
    const key = syncCursorKey(rt, chatSessionIdOverride);
    if (!key) return;
    try {
      const lastSeq = Number.isFinite(seq) && seq > 0 ? Math.floor(seq) : 0;
      if (lastSeq === 0) {
        sessionStorage.removeItem(key);
        return;
      }
      sessionStorage.setItem(key, JSON.stringify({ lastSeq, updatedAt: Date.now() }));
    } catch {
      // ignore
    }
  };

  const resumeOptions = (rt: ProjectRuntime): { afterSeq: number; laneGeneration: number } | undefined => {
    // A committed cursor is enough to continue this lane. `transcriptReady` is
    // cleared while a bootstrap is still being applied, and requiring it turned
    // every reconnect in that window into a full snapshot replay. Generation
    // changes and local resets zero the cursor, so they still get a snapshot.
    const afterSeq = Number.isSafeInteger(rt.transcriptCursor) ? rt.transcriptCursor : 0;
    const laneGeneration = Number.isSafeInteger(rt.laneGeneration) ? Number(rt.laneGeneration) : 0;
    if (afterSeq <= 0 || laneGeneration < 1) return undefined;
    return { afterSeq, laneGeneration };
  };

  const syncEventsPath = (
    rt: ProjectRuntime,
    project: ProjectTab,
    afterSeq: number,
    chatSessionIdOverride?: string,
  ): string | null => {
    const sessionId = String(rt.projectSessionId ?? "").trim();
    const chatSessionId = String(chatSessionIdOverride ?? rt.chatSessionId ?? "").trim() || "main";
    if (!sessionId) return null;
    const params = new URLSearchParams({
      sessionId,
      chatSessionId,
      afterSeq: String(Math.max(0, Math.floor(afterSeq))),
      limit: "500",
    });
    const isDefaultProject = String(project.id ?? project.sessionId ?? "").trim() === "default";
    const workspaceRoot = isDefaultProject
      ? ""
      : String(project.path ?? rt.workspacePath.value ?? "").trim();
    if (workspaceRoot) params.set("workspace", workspaceRoot);
    return `/api/sync/events?${params.toString()}`;
  };

  const scheduleReconnect = (
    mode: WsMode,
    projectId: string,
    rt: {
      reconnectTimer: number | null;
      reconnectAttempts: number;
      connectionPhaseRevision: { value: number };
    },
    reason: string,
  ): void => {
    void reason;
    if (!loggedIn.value) return;
    if (rt.reconnectTimer !== null) return;

    const attempt = Math.min(6, rt.reconnectAttempts);
    const delayMs = Math.min(15_000, 800 * Math.pow(2, attempt));
    rt.reconnectAttempts += 1;
    touchLaneConnectionPhase(rt);
    rt.reconnectTimer = window.setTimeout(() => {
      rt.reconnectTimer = null;
      touchLaneConnectionPhase(rt);
      const connectFn = mode === ACOPILOT_LANE_ID ? connectAcopilotWs : connectWs;
      void connectFn(projectId).catch(() => {
        scheduleReconnect(mode, projectId, rt, "connect failed");
      });
    }, delayMs);
  };

  const getRuntimeForMode = (mode: WsMode, pid: string): ProjectRuntime => {
    if (mode === ACOPILOT_LANE_ID) {
      return getAcopilotRuntime(pid);
    }
    return getRuntime(pid);
  };

  /**
   * Overlapping connect calls for one lane must share a single handshake.
   * A second socket opened in that window closes the first one while the
   * browser is still connecting, which the server can only record as 1006.
   */
  const connectInFlight = new Map<string, Promise<void>>();

  const connectWsInternal = (mode: WsMode, projectId: string = activeProjectId.value): Promise<void> => {
    const key = `${mode}:${normalizeProjectId(projectId)}`;
    const pending = connectInFlight.get(key);
    if (pending) return pending;
    const run = runConnect(mode, projectId).finally(() => {
      if (connectInFlight.get(key) === run) connectInFlight.delete(key);
    });
    connectInFlight.set(key, run);
    return run;
  };

  const runConnect = async (mode: WsMode, projectId: string): Promise<void> => {
    if (!loggedIn.value) return;
    const preferenceLane = mode === ACOPILOT_LANE_ID ? "acopilot" : "actions";
    let pid = normalizeProjectId(projectId);
    let project = projects.value.find((p) => p.id === pid) ?? null;
    if (!project) return;

    const chatSessionId = resolveChatSessionId(project, mode);
    const initialRt = getRuntimeForMode(mode, pid);
    const opened = initialRt.ws as { isConnecting?: () => boolean } | null;
    if (opened && typeof opened.isConnecting === "function" && opened.isConnecting()) {
      // The handshake for this lane is already running; reusing it keeps the
      // server from recording an abnormal close on the socket being replaced.
      return;
    }
    let rt = initialRt;
    rt.inputLocked ??= { value: false };
    rt.laneStatus ??= { value: null };
    rt.projectSessionId = String(project.sessionId ?? "").trim();
    rt.chatSessionId = chatSessionId;
    const initialLaneGenerationScope = laneGenerationScopeKey(rt, chatSessionId);
    if (rt.laneGenerationScope !== initialLaneGenerationScope) {
      rt.laneGeneration = readLaneGeneration(rt, chatSessionId) ?? undefined;
      rt.laneGenerationScope = initialLaneGenerationScope;
      rt.lastConsumedResetGeneration = undefined;
      rt.legacySessionResetConsumed = false;
    }
    restoreReasoningEffort(rt, preferenceLane);
    restoreModelId(rt);
    rt.syncGeneration += 1;
    setLaneSyncInProgress(rt, false);

    clearReconnectTimer(rt);
    clearConnectionWatchdog(rt);
    clearOlderHistoryLoadInFlight(rt);
    rt.connected.value = false;
    rt.transcriptAuthoritative.value = false;

    const prev = rt.ws as { close: () => void } | null;
    rt.ws = null;
    try {
      prev?.close();
    } catch {
      // ignore
    }

    const hasEstablishedIdentity =
      String(project.id ?? "").trim() === "default" ||
      (Boolean(String(project.sessionId ?? "").trim()) && Boolean(String(project.path ?? "").trim()));

    if (!hasEstablishedIdentity) {
      const identity = await resolveProjectIdentity(project);
      if (initialRt.ws !== null) {
        // Runtime connection changed while resolving project identity. Avoid reconnecting.
        return;
      }

      if (identity && (identity.sessionId !== project.sessionId || identity.path !== project.path)) {
        const nextProject: ProjectTab = {
          ...project,
          id: identity.sessionId,
          sessionId: identity.sessionId,
          path: identity.path,
          updatedAt: Date.now(),
        };
        replaceProjectId(project.id, nextProject);
        pid = nextProject.id;
        project = nextProject;
      }

      rt = getRuntimeForMode(mode, pid);
      if (rt !== initialRt) {
        rt.syncGeneration += 1;
        setLaneSyncInProgress(rt, false);
      }
      rt.projectSessionId = String(project.sessionId ?? "").trim();
      rt.chatSessionId = resolveChatSessionId(project, mode);
      const finalLaneGenerationScope = laneGenerationScopeKey(rt, rt.chatSessionId);
      if (rt.laneGenerationScope !== finalLaneGenerationScope) {
        rt.laneGeneration = readLaneGeneration(rt, rt.chatSessionId) ?? undefined;
        rt.laneGenerationScope = finalLaneGenerationScope;
        rt.lastConsumedResetGeneration = undefined;
        rt.legacySessionResetConsumed = false;
      }
      restoreReasoningEffort(rt, preferenceLane);
      restoreModelId(rt);
    }

    const actionsRuntime = getRuntime(pid);
    const acopilotRuntime = getAcopilotRuntime(pid);
    const actionsChatSessionId = resolveChatSessionId(project, "actions");
    const acopilotChatSessionId = resolveChatSessionId(project, ACOPILOT_LANE_ID);
    actionsRuntime.chatSessionId = actionsChatSessionId;
    acopilotRuntime.chatSessionId = acopilotChatSessionId;
    const lane = mode === ACOPILOT_LANE_ID ? "acopilot" : "actions";
    const wsInstance = getProjectWebSocketLane({
      projectId: pid,
      sessionId: project.sessionId,
      lane,
      configs: {
        actions: {
          chatSessionId: actionsChatSessionId,
          resume: resumeOptions(actionsRuntime),
        },
        acopilot: {
          chatSessionId: acopilotChatSessionId,
          resume: resumeOptions(acopilotRuntime),
        },
      },
    });

    rt.ws = wsInstance;
    touchLaneConnectionPhase(rt);
    // A reconnect may reuse the cached transcript while the new bootstrap is
    // still pending. MainChat must not treat that cache as authoritative until
    // this connection commits its history baseline.
    rt.transcriptAuthoritative.value = false;
    let syncGeneration = rt.syncGeneration;
    let disconnectCleanupDone = false;
    let disconnectWasBusy = false;
    let handleWsPayload: ((msg: unknown) => void) | null = null;
    type DeferredBootstrapHistory = {
      payload: Record<string, unknown>;
      seq: number | null;
      afterSeq: number | null;
      arrivalOrder: number;
    };
    let deferredBootstrapHistory: DeferredBootstrapHistory[] = [];
    let bootstrapHistoryArrivalOrder = 0;
    let bootstrapHistoryApplyScheduled = false;
    let deferredBootstrapPromptQueueSnapshots: Record<string, unknown>[] = [];
    let deferredRuntimeSnapshots: Record<string, unknown>[] = [];
    let bootstrapBoundarySeq = 0;
    let bootstrapReportedInFlight: boolean | null = null;
    let bootstrapHistoryExpected = false;
    let snapshotBootstrapPending = false;
    let resumeBootstrapPending = false;
    let observedTerminalSeq = 0;
    let welcomeSeen = false;
    let awaitingSessionSelection = false;
    let bootstrapHistoryWait: Promise<void> | null = null;
    let resolveBootstrapHistoryWait: (() => void) | null = null;
    let bootstrapHistoryWatchdogTimer: number | null = null;
    let syncRetryTimer: number | null = null;
    let syncRetryAttempts = 0;
    let syncChatSessionId = String(rt.chatSessionId ?? "").trim() || "main";
    let syncLaneEpoch = 0;
    const createChatSequencer = (chatSessionId: string) =>
      createSyncEventSequencer({
        initialCursor: readSyncCursor(rt, chatSessionId),
        writeCursor: (seq) => writeSyncCursor(rt, seq, chatSessionId),
      });
    let sequencer = createChatSequencer(syncChatSessionId);
    let wasNearBottomBeforeDisconnect =
      rt.transcriptViewport.value === null || rt.transcriptViewport.value.following !== false;

    const triggerBottomAlignmentPass = (): void => {
      if (wasNearBottomBeforeDisconnect) {
        rt.transcriptAlignSeq.value += 1;
      }
    };

    const isCurrentSync = (expectedLaneEpoch: number = syncLaneEpoch): boolean =>
      rt.ws === wsInstance &&
      rt.syncGeneration === syncGeneration &&
      rt.connected.value &&
      !pendingChatSessionSwitch(rt) &&
      !awaitingSessionSelection &&
      expectedLaneEpoch === syncLaneEpoch;

    const clearSyncRetryTimer = (): void => {
      if (syncRetryTimer === null) return;
      try {
        clearTimeout(syncRetryTimer);
      } catch {
        // ignore
      }
      syncRetryTimer = null;
    };

    const expectBootstrapHistory = (): void => {
      bootstrapHistoryExpected = true;
      if (bootstrapHistoryWait) return;
      bootstrapHistoryWait = new Promise<void>((resolve) => {
        resolveBootstrapHistoryWait = resolve;
      });
    };

    const finishBootstrapHistoryWait = (): void => {
      resolveBootstrapHistoryWait?.();
      resolveBootstrapHistoryWait = null;
    };

    const selectBootstrapHistory = (): Record<string, unknown> | null => {
      if (deferredBootstrapHistory.length === 0) return null;
      const candidates = deferredBootstrapHistory.slice().sort((left, right) => {
        const leftBarrier = left.seq ?? left.afterSeq ?? -1;
        const rightBarrier = right.seq ?? right.afterSeq ?? -1;
        return leftBarrier - rightBarrier || left.arrivalOrder - right.arrivalOrder;
      });
      return candidates[candidates.length - 1]?.payload ?? null;
    };

    const clearDeferredBootstrapHistory = (): void => {
      deferredBootstrapHistory = [];
    };

    const clearDeferredBootstrapPromptQueueSnapshots = (): void => {
      deferredBootstrapPromptQueueSnapshots = [];
    };

    const applyDeferredBootstrapPromptQueueSnapshots = (): void => {
      if (deferredBootstrapPromptQueueSnapshots.length === 0) return;
      const snapshots = deferredBootstrapPromptQueueSnapshots.slice();
      deferredBootstrapPromptQueueSnapshots = [];
      for (const snapshot of snapshots) {
        handleWsPayload?.(snapshot);
      }
    };

    const clearDeferredRuntimeSnapshots = (): void => {
      deferredRuntimeSnapshots = [];
    };

    const markTranscriptAuthoritative = (): void => {
      clearConnectionWatchdog(rt);
      rt.transcriptReady = true;
      rt.transcriptRestored = false;
      rt.transcriptAuthoritative.value = true;
      rt.transcriptAuthoritativeSeq.value += 1;
    };

    const finishResumeBootstrap = (): void => {
      // Resume can replay durable events over the socket after welcome. The
      // cached baseline is authoritative only once that advertised tail lands.
      if (!resumeBootstrapPending || sequencer.getLastAppliedSeq() < bootstrapBoundarySeq) return;
      resumeBootstrapPending = false;
      markTranscriptAuthoritative();
      rt.transcriptCache?.schedule();
    };

    const applyDeferredRuntimeSnapshots = (terminalFenceSeq = 0): void => {
      if (deferredRuntimeSnapshots.length === 0) return;
      const snapshots = deferredRuntimeSnapshots.slice();
      deferredRuntimeSnapshots = [];
      snapshots.sort((left, right) => {
        const leftBarrier = Number(left.afterSeq ?? left.snapshotSeq ?? 0);
        const rightBarrier = Number(right.afterSeq ?? right.snapshotSeq ?? 0);
        return (Number.isFinite(leftBarrier) ? leftBarrier : 0) - (Number.isFinite(rightBarrier) ? rightBarrier : 0);
      });
      for (const snapshot of snapshots) {
        if (terminalFenceSeq > 0) {
          const barrierRaw = Number(snapshot.afterSeq ?? snapshot.snapshotSeq ?? snapshot.seq);
          const barrier = Number.isFinite(barrierRaw) && barrierRaw > 0 ? Math.floor(barrierRaw) : 0;
          // A bootstrap runtime row is a point-in-time view. If a durable
          // terminal event committed after that point, replaying the row would
          // resurrect an already-finished stream or command.
          if (barrier <= 0 || barrier <= terminalFenceSeq) continue;
        }
        handleWsPayload?.(snapshot);
      }
    };

    const applyIdleBootstrapHistory = (): void => {
      bootstrapHistoryApplyScheduled = false;
      if (rt.ws !== wsInstance || rt.syncGeneration !== syncGeneration) return;
      if (pendingChatSessionSwitch(rt) || awaitingSessionSelection) return;
      if (!snapshotBootstrapPending && (sequencer.isBuffering() || rt.syncInProgress)) return;
      const history = selectBootstrapHistory();
      if (!history) return;
      clearDeferredBootstrapHistory();
      bootstrapHistoryExpected = false;
      finishBootstrapHistoryWait();
      bootstrapHistoryWait = null;
      clearBootstrapHistoryWatchdog();
      let hadDeferredQueueSnapshots = false;
      if (snapshotBootstrapPending) {
        sequencer.replaceWithSnapshot(bootstrapBoundarySeq, () => applyAuthoritativeHistory(history));
        hadDeferredQueueSnapshots = deferredBootstrapPromptQueueSnapshots.length > 0;
        applyDeferredBootstrapPromptQueueSnapshots();
        snapshotBootstrapPending = false;
        sequencer.completeCatchUp();
        setLaneSyncInProgress(rt, false);
        rt.needsChatSync = false;
      } else {
        handleWsPayload?.(history);
        hadDeferredQueueSnapshots = deferredBootstrapPromptQueueSnapshots.length > 0;
        applyDeferredBootstrapPromptQueueSnapshots();
      }
      markTranscriptAuthoritative();
      rt.transcriptCache?.schedule();
      const bootstrapQueueReconciledIdle =
        hadDeferredQueueSnapshots && !rt.busy.value && !rt.turnInFlight;
      const terminalBootstrapFence =
        (bootstrapReportedInFlight === false && hasTerminalAssistantHistory(history)) ||
        bootstrapQueueReconciledIdle
          ? bootstrapBoundarySeq
          : 0;
      applyDeferredRuntimeSnapshots(Math.max(terminalBootstrapFence, observedTerminalSeq));
      if (wasNearBottomBeforeDisconnect) {
        triggerBottomAlignmentPass();
      }
      void flushQueuedPrompts(rt);
    };

    const scheduleIdleBootstrapHistory = (): void => {
      if (bootstrapHistoryApplyScheduled) return;
      bootstrapHistoryApplyScheduled = true;
      const scheduledLaneEpoch = syncLaneEpoch;
      Promise.resolve().then(() => {
        if (scheduledLaneEpoch !== syncLaneEpoch) return;
        applyIdleBootstrapHistory();
      });
    };

    const deferBootstrapHistory = (payload: Record<string, unknown>): void => {
      const seqRaw = Number(payload.seq);
      const afterRaw = Number(payload.afterSeq);
      deferredBootstrapHistory.push({
        payload,
        seq: Number.isFinite(seqRaw) && seqRaw > 0 ? Math.floor(seqRaw) : null,
        afterSeq: Number.isFinite(afterRaw) && afterRaw >= 0 ? Math.floor(afterRaw) : null,
        arrivalOrder: bootstrapHistoryArrivalOrder++,
      });
      // The first history frame releases the waiter; selecting the latest
      // candidate at the barrier below prevents a later sibling/bootstrap
      // frame from overwriting it with an older snapshot.
      finishBootstrapHistoryWait();
      if (snapshotBootstrapPending || (!sequencer.isBuffering() && !rt.syncInProgress)) scheduleIdleBootstrapHistory();
    };

    const clearBootstrapHistoryWatchdog = (): void => {
      if (bootstrapHistoryWatchdogTimer === null) return;
      try {
        clearTimeout(bootstrapHistoryWatchdogTimer);
      } catch {
        // ignore
      }
      bootstrapHistoryWatchdogTimer = null;
    };

    const armBootstrapHistoryWatchdog = (): void => {
      clearBootstrapHistoryWatchdog();
      bootstrapHistoryWatchdogTimer = window.setTimeout(() => {
        bootstrapHistoryWatchdogTimer = null;
        if (!isCurrentSync()) return;

        if (snapshotBootstrapPending) {
          wsInstance.close();
          return;
        }

        if (bootstrapHistoryExpected) {
          bootstrapHistoryExpected = false;
          finishBootstrapHistoryWait();
        }

        if (!rt.awaitingBootstrapHistory && !rt.inputLocked.value) return;
        if (rt.busy.value || rt.turnInFlight || rt.resumeReplacePending) {
          return;
        }

        rt.awaitingBootstrapHistory = false;
        rt.inputLocked.value = false;
        if (rt.laneStatus.value?.kind === "progress") {
          rt.laneStatus.value = null;
        }
        void flushQueuedPrompts(rt);
      }, BOOTSTRAP_HISTORY_WATCHDOG_MS);
    };

    const waitForBootstrapHistory = async (): Promise<void> => {
      if (!bootstrapHistoryExpected || !bootstrapHistoryWait) return;
      await bootstrapHistoryWait;
    };

    const switchSyncChatLane = (chatSessionId: string): boolean => {
      const nextChatSessionId = String(chatSessionId ?? "").trim() || "main";
      if (nextChatSessionId === syncChatSessionId) return false;

      syncLaneEpoch += 1;
      bootstrapHistoryApplyScheduled = false;
      ctx.transcriptCache.attach(rt, {
        projectId: pid,
        sessionId: project.sessionId,
        chatSessionId: nextChatSessionId,
        workspace: project.path,
        lane: mode === ACOPILOT_LANE_ID ? "acopilot" : "actions",
      });
      wasNearBottomBeforeDisconnect = rt.transcriptViewport.value?.following !== false;
      rt.chatSessionId = nextChatSessionId;
      ctx.bindPromptOutbox(rt);
      rt.transcriptReady = false;
      rt.transcriptCursor = 0;
      snapshotBootstrapPending = false;
      resumeBootstrapPending = false;
      observedTerminalSeq = 0;
      syncChatSessionId = nextChatSessionId;
      clearSyncRetryTimer();
      syncRetryAttempts = 0;
      sequencer.abortCatchUp();
      sequencer = createChatSequencer(syncChatSessionId);
      clearDeferredBootstrapHistory();
      clearDeferredBootstrapPromptQueueSnapshots();
      clearDeferredRuntimeSnapshots();
      bootstrapBoundarySeq = 0;
      bootstrapReportedInFlight = null;
      bootstrapHistoryExpected = false;
      finishBootstrapHistoryWait();
      bootstrapHistoryWait = null;
      clearBootstrapHistoryWatchdog();
      rt.needsChatSync = false;
      setLaneSyncInProgress(rt, false);
      rt.awaitingBootstrapHistory = false;
      return true;
    };

    const resetChatSyncForGeneration = (options?: {
      invalidateConnection?: boolean;
      preserveViewport?: boolean;
      preserveAuthoritative?: boolean;
    }): void => {
      syncLaneEpoch += 1;
      bootstrapHistoryApplyScheduled = false;
      clearSyncRetryTimer();
      syncRetryAttempts = 0;
      if (!options?.preserveViewport) {
        rt.transcriptCache?.invalidate({ preserveAuthoritative: options?.preserveAuthoritative });
      }
      if (!options?.preserveAuthoritative) {
        rt.transcriptAuthoritative.value = false;
      }
      rt.transcriptReady = false;
      clearOlderHistoryLoadInFlight(rt);
      if (!options?.preserveViewport) {
        if (rt.hasOlderHistory) rt.hasOlderHistory.value = false;
        rt.olderHistoryBeforeId = null;
      }
      snapshotBootstrapPending = false;
      resumeBootstrapPending = false;
      observedTerminalSeq = 0;
      sequencer.abortCatchUp();
      sequencer.resetCursor();
      clearDeferredBootstrapHistory();
      clearDeferredBootstrapPromptQueueSnapshots();
      clearDeferredRuntimeSnapshots();
      bootstrapBoundarySeq = 0;
      bootstrapReportedInFlight = null;
      bootstrapHistoryExpected = false;
      finishBootstrapHistoryWait();
      bootstrapHistoryWait = null;
      clearBootstrapHistoryWatchdog();
      rt.needsChatSync = false;
      setLaneSyncInProgress(rt, false);
      rt.awaitingBootstrapHistory = false;
      if (options?.invalidateConnection) {
        rt.syncGeneration += 1;
        // Lane epochs fence the outstanding request; the current socket must
        // still be able to accept the subsequent in-band reset bootstrap.
        syncGeneration = rt.syncGeneration;
      }
    };

    const consumeSessionReset = (payload: Record<string, unknown>): boolean => {
      const effectiveChatSessionId = String(rt.chatSessionId ?? "").trim() || "main";
      const resetScope = String(payload.scope ?? "").trim().toLowerCase() || "lane";
      const sourceChatSessionId = String(payload.sourceChatSessionId ?? "").trim();
      if (resetScope === "shared" && effectiveChatSessionId === WIRE_ACOPILOT_SESSION_ID) {
        return false;
      }
      if (resetScope !== "shared" && sourceChatSessionId !== effectiveChatSessionId) {
        return false;
      }

      const laneGenerations = payload.laneGenerations;
      const generationFromMap =
        laneGenerations && typeof laneGenerations === "object" && !Array.isArray(laneGenerations)
          ? Number((laneGenerations as Record<string, unknown>)[effectiveChatSessionId])
          : Number.NaN;
      const generationValue = Number.isFinite(generationFromMap)
        ? generationFromMap
        : Number(payload.laneGeneration);
      const hasGeneration = Number.isFinite(generationValue) && generationValue >= 1;

      if (!hasGeneration) {
        if (rt.legacySessionResetConsumed) return false;
        rt.legacySessionResetConsumed = true;
      } else {
        const generation = Math.floor(generationValue);
        const scopeKey = laneGenerationScopeKey(rt, effectiveChatSessionId);
        const knownGeneration =
          rt.laneGenerationScope === scopeKey
            ? rt.laneGeneration ?? null
            : readLaneGeneration(rt, effectiveChatSessionId);
        if (knownGeneration !== null && generation < knownGeneration) {
          return false;
        }
        const duplicate =
          rt.laneGenerationScope === scopeKey && rt.lastConsumedResetGeneration === generation;
        rt.laneGeneration = generation;
        rt.laneGenerationScope = scopeKey;
        writeLaneGeneration(rt, generation, effectiveChatSessionId);
        if (duplicate) return false;
        rt.lastConsumedResetGeneration = generation;
      }

      clearOutboxForGenerationChange(rt);
      rt.transcriptResetSeq.value += 1;
      const preserveAuthoritative = Boolean(rt.connected.value && rt.transcriptAuthoritative.value);
      resetChatSyncForGeneration({ invalidateConnection: true, preserveAuthoritative });
      return true;
    };

    const showSyncRecoveryNotice = (): void => {
      rt.apiNotice.value = "同步记录窗口已过期，已从后端快照恢复。";
      if (rt.noticeTimer !== null) {
        try {
          clearTimeout(rt.noticeTimer);
        } catch {
          // ignore
        }
      }
      rt.noticeTimer = window.setTimeout(() => {
        rt.noticeTimer = null;
        rt.apiNotice.value = null;
      }, 3000);
    };

    const isTerminalPromptQueuePayload = (payload: Record<string, unknown>): boolean => {
      if (payload.type !== "prompt_queue") return false;
      const entry =
        payload.entry && typeof payload.entry === "object" && !Array.isArray(payload.entry)
          ? (payload.entry as Record<string, unknown>)
          : null;
      if (!entry) return false;
      const status = String(entry.status ?? "").trim();
      if (status !== "completed" && status !== "failed") return false;
      const entryGen = Number(entry.laneGeneration);
      if (entryGen > 0 && Number(rt.laneGeneration) > 0 && entryGen !== Number(rt.laneGeneration)) {
        return false;
      }
      if (Array.isArray(payload.entries)) {
        const entryId = String(entry.clientMessageId ?? "").trim();
        const hasOtherRunning = payload.entries.some((raw) => {
          if (!raw || typeof raw !== "object" || Array.isArray(raw)) return false;
          const record = raw as Record<string, unknown>;
          const id = String(record.clientMessageId ?? "").trim();
          if (id && id === entryId) return false;
          const gen = Number(record.laneGeneration);
          if (gen > 0 && Number(rt.laneGeneration) > 0 && gen !== Number(rt.laneGeneration)) {
            return false;
          }
          return String(record.status ?? "").trim() === "running";
        });
        if (hasOtherRunning) return false;
      }
      return true;
    };

    const applySyncPayload = (payload: Record<string, unknown>): void => {
      if (
        (payload.type === "result" && !payload.kind) ||
        (payload.type === "error" && !payload.transient) ||
        isTerminalPromptQueuePayload(payload)
      ) {
        observedTerminalSeq = Math.max(observedTerminalSeq, Number(payload.seq) || 0);
      }
      handleWsPayload?.(payload);
    };

    const applyAuthoritativeHistory = (payload: Record<string, unknown>): void => {
      clearStepLive(rt, { skipMessageUpdate: true });
      finalizeCommandBlock(rt, { skipMessageUpdate: true });
      rt.streamEndOffsets?.clear();
      rt.streamSnapshotRevisions?.clear();
      rt.streamLiveSuffixes?.clear();
      rt.ignoreNextHistory = false;
      rt.ignoreNextHistoryGeneration = undefined;
      applySyncPayload({ ...payload, authoritative: true });
    };

    function hasTerminalAssistantHistory(payload: Record<string, unknown>): boolean {
      const items = Array.isArray(payload.items) ? payload.items : [];
      for (let index = items.length - 1; index >= 0; index -= 1) {
        const item = items[index];
        if (!item || typeof item !== "object" || Array.isArray(item)) continue;
        const role = String((item as Record<string, unknown>).role ?? "").trim();
        const kind = String((item as Record<string, unknown>).kind ?? "").trim();
        const text = String((item as Record<string, unknown>).text ?? "").trim();
        if (!role || !text) continue;
        if ((role === "ai" || role === "assistant") && !kind.startsWith("assistant_phase:")) return true;
        if (role === "user") return false;
      }
      return false;
    }

    const scheduleSyncRetry = (): void => {
      if (!isCurrentSync() || syncRetryTimer !== null) return;
      const retryLaneEpoch = syncLaneEpoch;
      const delayMs = Math.min(15_000, 800 * Math.pow(2, Math.min(6, syncRetryAttempts)));
      syncRetryAttempts += 1;
      syncRetryTimer = window.setTimeout(() => {
        syncRetryTimer = null;
        if (!isCurrentSync(retryLaneEpoch) || !rt.needsChatSync) return;
        void syncChatEvents();
      }, delayMs);
    };

    async function syncChatEvents(): Promise<void> {
      const operationLaneEpoch = syncLaneEpoch;
      const activeSequencer = sequencer;
      if (rt.syncInProgress || !isCurrentSync(operationLaneEpoch)) return;
      const path = syncEventsPath(rt, project, activeSequencer.getLastAppliedSeq(), syncChatSessionId);
      if (!path) return;
      activeSequencer.beginCatchUp();
      setLaneSyncInProgress(rt, true);
      try {
        let completed = false;
        const catchUpStartSeq = activeSequencer.getLastAppliedSeq();
        let afterSeq = catchUpStartSeq;
        const catchUpPayloads: Record<string, unknown>[] = [];
        for (let page = 0; page < 20; page++) {
          const pagePath = syncEventsPath(rt, project, afterSeq, syncChatSessionId);
          if (!pagePath) throw new Error("Sync path is unavailable");
          const response = await api.get<Partial<SyncEventsResponse>>(pagePath);
          if (!isCurrentSync(operationLaneEpoch)) return;
          if (!Array.isArray(response.events) || !Number.isSafeInteger(response.latestSeq)) {
            throw new Error("Invalid sync response");
          }
          if (response.laneGeneration !== undefined && response.laneGeneration !== rt.laneGeneration) {
            rt.transcriptCache?.invalidate();
            rt.transcriptReady = false;
            wsInstance.close();
            return;
          }
          if (response.truncated) {
            await waitForBootstrapHistory();
            if (!isCurrentSync(operationLaneEpoch)) return;
            const latestSeq = Number(response.latestSeq);
            const snapshot = response.snapshot;
            activeSequencer.replaceWithSnapshot(
              Number.isFinite(latestSeq) && latestSeq > 0 ? Math.floor(latestSeq) : 0,
              () => {
                if (snapshot && typeof snapshot === "object" && !Array.isArray(snapshot)) {
                  applyAuthoritativeHistory(snapshot);
                } else {
                  throw new Error("Missing sync snapshot");
                }
              },
            );
            showSyncRecoveryNotice();
            clearDeferredBootstrapHistory();
            applyDeferredBootstrapPromptQueueSnapshots();
            applyDeferredRuntimeSnapshots(snapshot && hasTerminalAssistantHistory(snapshot) ? Number(response.latestSeq) : 0);
            bootstrapHistoryExpected = false;
            bootstrapHistoryWait = null;
            completed = true;
            break;
          }
          const events = Array.isArray(response.events) ? response.events : [];
          for (const event of events) {
            const seq = Number(event.seq);
            if (!Number.isFinite(seq) || seq <= afterSeq) continue;
            const eventTs = Number(event.ts);
            const payload = event.payload && typeof event.payload === "object" && !Array.isArray(event.payload)
              ? {
                  ...event.payload,
                  ...(!Object.prototype.hasOwnProperty.call(event.payload, "ts") && Number.isFinite(eventTs) && eventTs > 0
                    ? { ts: Math.floor(eventTs) }
                    : {}),
                  seq,
                }
              : { type: event.type, ...(Number.isFinite(eventTs) && eventTs > 0 ? { ts: Math.floor(eventTs) } : {}), seq };
            catchUpPayloads.push(payload);
            afterSeq = Math.floor(seq);
          }
          if (!response.hasMore) {
            completed = true;
            break;
          }
          if (events.length === 0) throw new Error("Sync response hasMore without events");
        }
        if (!completed) throw new Error("Sync catch-up exceeded page limit");
        await waitForBootstrapHistory();
        if (!isCurrentSync(operationLaneEpoch)) return;
        rt.needsChatSync = false;
        const bootstrapHistory = selectBootstrapHistory();
        clearDeferredBootstrapHistory();
        bootstrapHistoryExpected = false;
        bootstrapHistoryWait = null;
        clearBootstrapHistoryWatchdog();
        const bootstrapHasTerminalAssistant = Boolean(
          bootstrapHistory && hasTerminalAssistantHistory(bootstrapHistory),
        );
        const terminalBootstrapIsAuthoritative =
          bootstrapHasTerminalAssistant && bootstrapReportedInFlight === false;
        if (bootstrapHistory) {
          handleWsPayload?.(bootstrapHistory);
        }
        const terminalPatchSeqs = new Set<number>();
        let finalTerminalPatchSeq = 0;
        let terminalFenceSeq = 0;
        for (const payload of catchUpPayloads) {
          const payloadType = String(payload.type ?? "").trim();
          const payloadKind = String(payload.kind ?? "").trim();
          const transientError = payloadType === "error" && Boolean(payload.transient) && Boolean(payload.retryable);
          if (transientError || (payloadType !== "error" && !(payloadType === "result" && !payloadKind))) continue;
          const payloadSeq = Number(payload.seq);
          if (Number.isFinite(payloadSeq) && payloadSeq > terminalFenceSeq) {
            terminalFenceSeq = Math.floor(payloadSeq);
          }
        }
        if (terminalBootstrapIsAuthoritative) {
          let terminalResultIndex = -1;
          for (let index = catchUpPayloads.length - 1; index >= 0; index -= 1) {
            const payload = catchUpPayloads[index]!;
            const seq = Number(payload.seq);
            if (!Number.isFinite(seq) || seq > bootstrapBoundarySeq) continue;
            if (
              String(payload.type ?? "").trim() === "result" &&
              payload.ok === true &&
              !String(payload.kind ?? "").trim()
            ) {
              terminalResultIndex = index;
              break;
            }
          }
          if (terminalResultIndex >= 0) {
            let terminalTurnStartSeq = catchUpStartSeq;
            for (let index = terminalResultIndex - 1; index >= 0; index -= 1) {
              const payload = catchUpPayloads[index]!;
              const seq = Number(payload.seq);
              if (!Number.isFinite(seq)) continue;
              const type = String(payload.type ?? "").trim();
              if (type === "in_flight" && payload.inFlight === true) {
                terminalTurnStartSeq = Math.floor(seq);
                break;
              }
              if (type === "result") {
                terminalTurnStartSeq = Math.floor(seq) + 1;
                break;
              }
            }
            const terminalResultSeq = Number(catchUpPayloads[terminalResultIndex]!.seq);
            for (const payload of catchUpPayloads) {
              const seq = Number(payload.seq);
              if (
                String(payload.type ?? "").trim() === "patch" &&
                Number.isFinite(seq) &&
                seq >= terminalTurnStartSeq &&
                seq <= terminalResultSeq
              ) {
                const normalizedSeq = Math.floor(seq);
                terminalPatchSeqs.add(normalizedSeq);
                finalTerminalPatchSeq = normalizedSeq;
              }
            }
          }
        }
        for (const payload of catchUpPayloads) {
          const seq = Number(payload.seq);
          const type = String(payload.type ?? "").trim();
          const withinTerminalBootstrapBoundary =
            terminalBootstrapIsAuthoritative &&
            Number.isFinite(seq) &&
            seq <= bootstrapBoundarySeq;
          const normalizedSeq = Number.isFinite(seq) ? Math.floor(seq) : 0;
          const replayTerminalPatch = terminalPatchSeqs.has(normalizedSeq);
          const coveredByTerminalBootstrap =
            withinTerminalBootstrapBoundary &&
            TERMINAL_BOOTSTRAP_COVERED_EVENT_TYPES.has(type);
          activeSequencer.applyCatchUp(payload, () => {
            if (replayTerminalPatch) {
              applySyncPayload({
                ...payload,
                syncReplayMode: "terminal-artifact",
                syncReplayFinal: normalizedSeq === finalTerminalPatchSeq,
              });
            } else if (!coveredByTerminalBootstrap) {
              applySyncPayload(payload);
            }
          });
        }
        applyDeferredBootstrapPromptQueueSnapshots();
        activeSequencer.completeCatchUp();
        markTranscriptAuthoritative();
        if (wasNearBottomBeforeDisconnect) {
          triggerBottomAlignmentPass();
        }
        // Bootstrap snapshots are current-state rows rather than another
        // history stream. Apply them after completeCatchUp() so any buffered
        // live terminal frame advances observedTerminalSeq first; prefix
        // reconciliation in consumeAssistantSnapshot safely restores 0..N
        // ahead of any buffered live delta(N..M).
        applyDeferredRuntimeSnapshots(
          Math.max(
            terminalFenceSeq,
            terminalBootstrapIsAuthoritative ? bootstrapBoundarySeq : 0,
            observedTerminalSeq,
          ),
        );
        syncRetryAttempts = 0;
        clearSyncRetryTimer();
      } catch {
        if (isCurrentSync(operationLaneEpoch)) {
          // Keep barrier-tagged live frames queued for the retry. Dropping them
          // here loses transient deltas that have no individual replay row;
          // the retry will first fetch the missing cursor range and then
          // release the preserved frames in order.
          activeSequencer.abortCatchUp({ preserveLive: true });
          rt.needsChatSync = true;
          scheduleSyncRetry();
        }
      } finally {
        if (isCurrentSync(operationLaneEpoch)) {
          setLaneSyncInProgress(rt, false);
          rt.transcriptCache?.schedule();
          if (!rt.needsChatSync) void flushQueuedPrompts(rt);
        }
      }
    }

    const dropReconnectBusyMessage = () => {
      const items = rt.messages.value;
      for (let i = items.length - 1; i >= 0; i--) {
        const item = items[i]!;
        if (item.role === "system" && item.kind === "text" && isReconnectNotice(String(item.content ?? ""))) {
          setMessages([...items.slice(0, i), ...items.slice(i + 1)], rt);
          return;
        }
      }
    };

    const cleanupTerminalCloseState = () => {
      clearReconnectTimer(rt);
      rt.reconnectAttempts = 0;
      touchLaneConnectionPhase(rt);
      clearConnectionWatchdog(rt);
      clearBootstrapHistoryWatchdog();
      rt.busy.value = false;
      rt.turnInFlight = false;
      rt.turnHasPatch = false;
      rt.inputLocked.value = false;
      rt.laneStatus.value = null;
      clearPendingPromptReplayState(rt);
      dropReconnectBusyMessage();
    };

    const cleanupDisconnectState = (options?: { showReconnectMessage?: boolean }) => {
      const showReconnectMessage = options?.showReconnectMessage ?? true;
      if (disconnectCleanupDone) return;
      wasNearBottomBeforeDisconnect =
        rt.transcriptViewport.value === null || rt.transcriptViewport.value.following !== false;
      disconnectCleanupDone = true;
      disconnectWasBusy = rt.busy.value;
      rt.needsChatSync = true;
      rt.connected.value = false;
      rt.transcriptAuthoritative.value = false;
      clearOlderHistoryLoadInFlight(rt);
      clearConnectionWatchdog(rt);
      rt.queuedPrompts.value = rt.queuedPrompts.value.map((prompt) =>
        prompt.deliveryStatus === "awaiting_ack" || prompt.deliveryStatus === "queued"
          ? { ...prompt, deliveryStatus: "offline" }
          : prompt,
      );
      clearSyncRetryTimer();
      clearBootstrapHistoryWatchdog();
      finishBootstrapHistoryWait();
      clearStepLive(rt);
      applyStreamingDisconnectCleanup(rt);
      markUnacknowledgedUserMessagesUnconfirmed(rt);
      // Reset per-stream delta tracking on disconnect: alignAndBackfillHistory
      // may remove the disconnect-marked streaming tail on reconnect, and stale
      // pre-disconnect streamEndOffsets must not reject the bootstrap delta_snapshot
      // that restores chars 0..N.
      rt.streamEndOffsets?.clear();
      rt.streamSnapshotRevisions?.clear();
      rt.streamLiveSuffixes?.clear();
      // Keep command previews across a transport disconnect. They are runtime
      // state and the coalesced command snapshot will reconcile them after the
      // next connection; clearing them here loses the old block before that
      // reconciliation can happen.
      if (disconnectWasBusy && showReconnectMessage) {
        const reconnectContent = pickReconnectNotice({
          hasPendingAck: Boolean(String(rt.pendingAckClientMessageId ?? "").trim()),
        });
        rt.inputLocked.value = true;
        rt.laneStatus.value = { kind: "progress", message: reconnectContent };
      }
    };

    const armConnectionWatchdog = (): void => {
      clearConnectionWatchdog(rt);
      rt.connectionWatchdogTimer = window.setTimeout(() => {
        rt.connectionWatchdogTimer = null;
        if (rt.ws !== wsInstance || rt.transcriptAuthoritative.value) return;
        cleanupDisconnectState({ showReconnectMessage: true });
        try {
          wsInstance.close();
        } catch {
          // ignore
        }
        scheduleReconnect(mode, pid, rt, "bootstrap timeout");
      }, CONNECTION_BOOTSTRAP_WATCHDOG_MS);
    };

    wsInstance.onOpen = () => {
      if (rt.ws !== wsInstance) return;
      clearBootstrapHistoryWatchdog();
      clearOlderHistoryLoadInFlight(rt);
      rt.connected.value = true;
      rt.transcriptAuthoritative.value = false;
      rt.wsError.value = null;
      rt.connectionError.value = null;
      rt.reconnectAttempts = 0;
      touchLaneConnectionPhase(rt);
      rt.awaitingBootstrapHistory = false;
      clearReconnectTimer(rt);
      armConnectionWatchdog();
      if (pendingChatSessionSwitch(rt)) {
        // Reconcile only after the requested session has been bootstrapped.
        setLaneSyncInProgress(rt, true);
      } else {
        reconcilePromptOutbox(rt, wsInstance);
      }
    };

    wsInstance.onClose = (ev) => {
      if (rt.ws !== wsInstance) return;
      const terminalClose = ev.code === 4401 || ev.code === 4403 || ev.code === 4409;
      cleanupDisconnectState({ showReconnectMessage: !terminalClose });

      if (ev.code === 4401) {
        cleanupTerminalCloseState();
        rt.connectionError.value = "Unauthorized";
        rt.wsError.value = rt.connectionError.value;
        ctx.handleAuthRequired?.();
        return;
      }
      if (ev.code === 4409) {
        cleanupTerminalCloseState();
        rt.connectionError.value = "Max clients reached (increase ADS_WEB_MAX_CLIENTS)";
        rt.wsError.value = rt.connectionError.value;
        const activeId = activeProjectId.value;
        const candidateId = projectAccessOrder?.value.find((id) => id !== activeId);
        if (candidateId) {
          if (projectAccessOrder) {
            projectAccessOrder.value = projectAccessOrder.value.filter((id) => id !== candidateId);
          }
          const art = runtimeByProjectId.get(candidateId);
          if (art) closeRuntimeConnection(art);
          const crt = acopilotRuntimeByProjectId.get(candidateId);
          if (crt) closeRuntimeConnection(crt);
        }
        return;
      }
      if (ev.code === 4403) {
        cleanupTerminalCloseState();
        const reason = String((ev as CloseEvent).reason ?? "").trim();
        rt.connectionError.value = reason ? `Forbidden: ${reason}` : "Forbidden";
        rt.wsError.value = rt.connectionError.value;
        return;
      }

      const reason = String((ev as CloseEvent).reason ?? "").trim();
      rt.wsError.value = `WebSocket closed (${ev.code || "unknown"})${reason ? `: ${reason}` : ""}`;
      scheduleReconnect(mode, pid, rt, "close");
    };

    wsInstance.onError = () => {
      if (rt.ws !== wsInstance) return;
      cleanupDisconnectState();
      rt.wsError.value = "WebSocket error";
      scheduleReconnect(mode, pid, rt, "error");
    };

    const createMessageHandler = () => createWsMessageHandler({
      projects,
      pid,
      rt,
      preferenceLane,
      wsInstance,
      maxTurnCommands,
      randomId: ctx.randomId,
      updateProject: deps.updateProject,
      refreshModelPreferences: deps.refreshModelPreferences,
      applyResumeHistory,
      cancelPendingResume,
      clearPendingPrompt,
      clearPendingAckTimer,
      setUserMessageDeliveryState,
      markPromptConsumed,
      markPromptCancelled,
      markPromptRetired,
      applyPromptReconciliation,
      dismissPromptByClientMessageId,
      removeQueuedPrompt,
      consumeSessionReset,
      clearStepLive,
      sealActiveStreamingAssistant,
      commandKeyForWsEvent,
      finalizeAssistant,
      finalizeCommandBlock,
      flushQueuedPrompts,
      enqueuePrompt,
      ingestCommand,
      ingestCommandActivity,
      ingestExploredActivity,
      pushMessageBeforeLive,
      threadReset,
      upsertExecuteBlock,
      upsertLiveActivity,
      upsertStreamingDelta,
      replaceStreamingText,
    });
    let handleMessage = createMessageHandler();
    handleWsPayload = handleMessage;

    wsInstance.onMessage = (msg) => {
      if (rt.ws !== wsInstance) return;
      const intent = mode === "actions" ? pendingChatSessionSwitch(rt) : undefined;
      if (intent) {
        const rec = msg && typeof msg === "object" ? msg as Record<string, unknown> : null;
        // Old bootstrap/live frames can already be in flight when the user
        // requests a switch. They cannot unlock or replay the new outbox.
        if (rec?.type !== "welcome") return;
        if (String(rec.chatSessionId ?? "").trim() !== intent.chatSessionId) {
          setLaneSyncInProgress(rt, true);
          if (intent.sentOn !== wsInstance) {
            if (wsInstance.switchChatSession(intent.chatSessionId)) intent.sentOn = wsInstance;
            else wsInstance.close();
          }
          return;
        }
      }
      if (msg && typeof msg === "object" && !Array.isArray(msg)) {
        const rec = msg as Record<string, unknown>;
        if (mode === "actions" && rec.type === "error" && rec.code === "session_changed") {
          const rejectedSession = String(rec.chat_session_id ?? "").trim();
          const rejectedInput = String(rec.clientMessageId ?? rec.client_message_id ?? "").trim();
          if (rejectedSession && rejectedSession !== syncChatSessionId) return;
          if (!rejectedSession && rejectedInput && rt.retiredPromptIds?.has(rejectedInput)) return;
          // This rejection is a selection barrier, not a terminal turn error
          // (which would immediately flush the next queued old-session input).
          awaitingSessionSelection = true;
          ctx.transcriptCache.suspendRuntime(rt);
          resetChatSyncForGeneration();
          clearPreviousSessionInputs(ctx, rt);
          setLaneSyncInProgress(rt, true);
          rt.inputLocked.value = true;
          rt.laneStatus.value = { kind: "info", message: String(rec.message ?? "Chat session changed; synchronizing.") };
          return;
        }
        if (awaitingSessionSelection && rec.type !== "welcome") return;
        const seq = Number(rec.seq);
        if (rec.type === "session_reset") {
          // Reset is a control barrier, not a replay event. It must invalidate
          // an outstanding HTTP range before that old generation can commit.
          handleMessage(msg);
          return;
        }
        if (rec.type === "history" && !(Number.isFinite(seq) && seq > 0)) {
          deferBootstrapHistory(rec);
          return;
        }
        if (rec.type === "history_page_result" && !(Number.isFinite(seq) && seq > 0)) {
          handleMessage(msg);
          return;
        }
        if (rec.type === "agents" && !(Number.isFinite(seq) && seq > 0)) {
          // Agent availability is transient current-state data from the bootstrap
          // or agent-switch notification. It must not be queued behind sync catch-up,
          // otherwise selector UI (agent/model/reasoning) disappears during catch-up.
          handleMessage(msg);
          return;
        }
        if (
          rec.type === "prompt_queue_snapshot" &&
          (snapshotBootstrapPending || deferredBootstrapHistory.length > 0 || sequencer.isBuffering() || rt.syncInProgress)
        ) {
          deferredBootstrapPromptQueueSnapshots.push(rec);
          if (snapshotBootstrapPending && deferredBootstrapHistory.length > 0) {
            scheduleIdleBootstrapHistory();
          }
          return;
        }
        if (
          rec.bootstrap === true &&
          (rec.type === "delta_snapshot" || rec.type === "command_snapshot" || rec.type === "status")
        ) {
          deferredRuntimeSnapshots.push(rec);
          if (snapshotBootstrapPending && deferredBootstrapHistory.length > 0) {
            scheduleIdleBootstrapHistory();
          } else if (!sequencer.isBuffering() && !rt.syncInProgress) {
            if (deferredBootstrapHistory.length > 0) scheduleIdleBootstrapHistory();
            else applyDeferredRuntimeSnapshots(observedTerminalSeq);
          }
          return;
        }
      }
      if (msg && typeof msg === "object" && !Array.isArray(msg)) {
        const rec = msg as Record<string, unknown>;
        const latestSeq = Number(rec.latestSeq);
        if (rec.type === "welcome") {
          const serverMaxClients = Number(rec.maxClients);
          if (Number.isSafeInteger(serverMaxClients) && serverMaxClients > 0 && maxWsClients) {
            maxWsClients.value = serverMaxClients;
          }
          const serverChatSessionId = String(rec.chatSessionId ?? "").trim();
          const serverLaneGeneration = Number(rec.laneGeneration);
          const hasServerLaneGeneration = Number.isFinite(serverLaneGeneration) && serverLaneGeneration >= 1;
          const welcomeChatSessionId = serverChatSessionId || syncChatSessionId;
          const welcomeLaneGenerationScope = laneGenerationScopeKey(rt, welcomeChatSessionId);
          const runtimeLaneGeneration =
            rt.laneGenerationScope === welcomeLaneGenerationScope ? rt.laneGeneration ?? null : null;
          const previousLaneGeneration = hasServerLaneGeneration
            ? runtimeLaneGeneration ?? readLaneGeneration(rt, welcomeChatSessionId)
            : null;
          if (
            hasServerLaneGeneration &&
            previousLaneGeneration !== null &&
            Math.floor(serverLaneGeneration) < previousLaneGeneration &&
            (welcomeSeen || rec.historyMode !== "snapshot")
          ) {
            try {
              wsInstance.close();
            } catch {
              // ignore
            }
            return;
          }
          if (awaitingSessionSelection && welcomeChatSessionId === syncChatSessionId) {
            // A rejected selection may resolve back to the original session.
            // Reopen its suspended writer before committing the new baseline.
            ctx.transcriptCache.attach(rt, {
              projectId: pid, sessionId: project.sessionId, chatSessionId: welcomeChatSessionId,
              workspace: project.path, lane: mode === ACOPILOT_LANE_ID ? "acopilot" : "actions",
            });
            wasNearBottomBeforeDisconnect = rt.transcriptViewport.value?.following !== false;
          }
          const sameSessionSnapshot = welcomeSeen && rec.historyMode === "snapshot" && welcomeChatSessionId === syncChatSessionId;
          const sessionChanged = Boolean(serverChatSessionId && serverChatSessionId !== rt.chatSessionId);
          if (sessionChanged) {
            clearPreviousSessionInputs(ctx, rt);
            clearStepLive(rt);
            finalizeCommandBlock(rt);
            rt.recentCommands.value = [];
            rt.seenCommandIds.clear();
            rt.executePreviewByKey.clear();
            rt.executeOrder = [];
            rt.turnCommands = [];
            rt.turnCommandCount = 0;
            rt.streamEndOffsets?.clear();
            rt.streamSnapshotRevisions?.clear();
            rt.streamLiveSuffixes?.clear();
            rt.activeThreadId.value = null;
            rt.threadWarning.value = null;
            rt.ignoreNextHistory = false;
            rt.ignoreNextHistoryGeneration = undefined;
            rt.suppressNextClearHistoryResult = false;
            if (rt.hasOlderHistory) rt.hasOlderHistory.value = false;
            if (rt.loadingOlderHistory) rt.loadingOlderHistory.value = false;
            rt.olderHistoryBeforeId = null;
            rt.olderHistoryRequestId = null;
          }
          if (serverChatSessionId && mode === "actions") {
            // getRuntime() derives the transcript binding from this project.
            // Persist locally before any reactive lookup can reattach the old
            // identity; do not echo a server selection back through PATCH.
            persistChatSessionSelection(projects, pid, serverChatSessionId, deps.persistProjects);
          }
          if (serverChatSessionId && switchSyncChatLane(serverChatSessionId)) {
            // Command and terminal fences belong to one chat, even if its
            // replacement happens to use the same lane generation number.
            handleMessage = createMessageHandler();
            handleWsPayload = handleMessage;
          }
          // attach() may already have restored the destination session's own
          // cache. Clearing it here loses its viewport before bootstrap arrives.
          if (sessionChanged && !rt.transcriptRestored) setMessages([], rt);
          if (intent) {
            confirmChatSessionSwitch(rt);
            setLaneSyncInProgress(rt, false);
          }
          const generationChanged =
            hasServerLaneGeneration &&
            previousLaneGeneration !== null &&
            previousLaneGeneration !== Math.floor(serverLaneGeneration);
          if (hasServerLaneGeneration) {
            rt.laneGeneration = Math.floor(serverLaneGeneration);
            rt.laneGenerationScope = welcomeLaneGenerationScope;
            writeLaneGeneration(rt, rt.laneGeneration, welcomeChatSessionId);
          }
          if (generationChanged) {
            clearOutboxForGenerationChange(rt);
            rt.transcriptResetSeq.value += 1;
          }
          if (generationChanged || sameSessionSnapshot) {
            // A snapshot is a new sync transaction even for A -> B -> A. Fence
            // old HTTP operations before releasing the selection gate; a
            // normal resume must keep its cached cursor and current epoch.
            const preserveAuthoritative = Boolean(
              !sessionChanged &&
              !awaitingSessionSelection &&
              rt.connected.value &&
              rt.transcriptAuthoritative.value &&
              rec.historyMode === "snapshot" &&
              rec.bootstrapHistory !== true,
            );
            resetChatSyncForGeneration({
              preserveViewport: !generationChanged,
              preserveAuthoritative,
            });
          }
          if (generationChanged) {
            rt.lastConsumedResetGeneration = Math.floor(serverLaneGeneration);
            const welcomeRecord = rec as Record<string, unknown> & { reset?: boolean };
            welcomeRecord.reset = true;
          }
          awaitingSessionSelection = false;
          welcomeSeen = true;
          if (typeof rec.inFlight === "boolean") {
            bootstrapReportedInFlight = rec.inFlight;
          }
          if (Number.isFinite(latestSeq) && latestSeq > 0) {
            bootstrapBoundarySeq = Math.floor(latestSeq);
          }
          if (rec.bootstrapHistory === true) expectBootstrapHistory();
          snapshotBootstrapPending = rec.historyMode === "snapshot" && rec.bootstrapHistory === true;
          resumeBootstrapPending = rec.historyMode === "resume" && rec.bootstrapHistory !== true;
          if (rec.historyMode === "snapshot") {
            // The server's authoritative snapshot already covers latestSeq.
            // Buffer concurrent live frames until that baseline is committed.
            setLaneSyncInProgress(rt, true);
            rt.transcriptReady = false;
            sequencer.beginCatchUp();
         } else if (rec.historyMode === "resume") {
           // In resume mode, catch-up sequence events are streamed directly over
           // WebSocket immediately following welcome. No secondary HTTP GET is needed.
           rt.needsChatSync = false;
           setLaneSyncInProgress(rt, false);
           if (rec.bootstrapHistory !== true) {
             scheduleIdleBootstrapHistory();
           }
          } else if (rec.historyMode !== "snapshot" && Number.isFinite(latestSeq) && latestSeq > sequencer.getLastAppliedSeq()) {
            rt.needsChatSync = true;
            sequencer.beginCatchUp();
            void syncChatEvents();
          } else {
            rt.needsChatSync = false;
            // With no cursor gap the history frame is still the baseline for
            // runtime snapshots sent in the same bootstrap. Apply it through
            // the deferred path instead of letting a later generic observer
            // race the snapshot.
            if (rec.bootstrapHistory !== true) {
              scheduleIdleBootstrapHistory();
            }
          }
          // `welcome` establishes the cursor boundary and must not be queued
          // as an ordinary unsequenced live frame. Queueing it after
          // beginCatchUp caused duplicate handling and stale barriers.
          // The message handler owns thread/model/session state updates for
          // welcome. Invoke it exactly once, outside the sequencer, after the
          // cursor boundary has been established.
          if (intent || sessionChanged) reconcilePromptOutbox(rt, wsInstance);
          handleMessage(msg);
          finishResumeBootstrap();
          if (rec.historyMode === "snapshot" && rec.bootstrapHistory !== true) {
            sequencer.replaceWithSnapshot(bootstrapBoundarySeq, () => applyAuthoritativeHistory({ type: "history", items: [] }));
            sequencer.completeCatchUp();
            setLaneSyncInProgress(rt, false);
            rt.needsChatSync = false;
            markTranscriptAuthoritative();
            rt.transcriptCache?.schedule();
            if (wasNearBottomBeforeDisconnect) {
              triggerBottomAlignmentPass();
            }
            void flushQueuedPrompts(rt);
         } else if (rec.historyMode === "resume" && !rt.awaitingBootstrapHistory && !rt.inputLocked.value) {
           void flushQueuedPrompts(rt);
          }
          // `handleMessage` derives `awaitingBootstrapHistory` from the
          // welcome context and queued prompts, so arm the watchdog only after
          // that state has been updated.
          if (
            rec.bootstrapHistory === true ||
            rt.awaitingBootstrapHistory ||
            rt.inputLocked.value
          ) {
            armBootstrapHistoryWatchdog();
          }
          return;
        }
      }
      sequencer.observe(msg, () => applySyncPayload(msg as Record<string, unknown>));
      finishResumeBootstrap();
    };

    wsInstance.connect();
  };

  const connectWs = async (projectId: string = activeProjectId.value): Promise<void> =>
    connectWsInternal("actions", projectId);

  const connectAcopilotWs = async (projectId: string = activeProjectId.value): Promise<void> =>
    connectWsInternal(ACOPILOT_LANE_ID, projectId);

  const handleVisibilityChange = (): void => {
    if (typeof document === "undefined" || document.visibilityState !== "visible") return;
    for (const rt of [...runtimeByProjectId.values(), ...acopilotRuntimeByProjectId.values()]) {
      rt.reconnectAttempts = 0;
      touchLaneConnectionPhase(rt);
      clearReconnectTimer(rt);
    }
    if (loggedIn.value) {
      const pid = activeProjectId.value;
      const rt = getRuntime(pid);
      const acopilotRt = getAcopilotRuntime(pid);
      if (rt.ws && (!rt.connected.value || !rt.transcriptAuthoritative.value)) {
        void connectWs(pid);
      }
      if (!acopilotRt.ws || !acopilotRt.connected.value || !acopilotRt.transcriptAuthoritative.value) {
        void connectAcopilotWs(pid);
      }
    }
  };

  const dispose = (): void => {
    if (typeof document !== "undefined") {
      document.removeEventListener("visibilitychange", handleVisibilityChange);
    }
  };

  if (typeof document !== "undefined") {
    document.addEventListener("visibilitychange", handleVisibilityChange);
  }

  return {
    clearReconnectTimer,
    closeRuntimeConnection,
    closeAllConnections,
    connectWs,
    connectAcopilotWs,
    handleVisibilityChange,
    dispose,
  };
}
