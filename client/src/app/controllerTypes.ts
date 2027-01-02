import type { Ref } from "vue";

import type { AgyUsageQuotaSnapshot, AgyVerificationChallenge } from "../api/types";
import type { LaneContextUsage } from "../lib/contextUsage";
import type { createLiveActivityWindow } from "../lib/live_activity";
import type { TurnTiming } from "../lib/workDuration";
import type { TranscriptViewport } from "./transcriptCache";

export type WorkspaceState = { path?: string; modified?: string[]; branch?: string };

export type ProjectTab = {
  id: string;
  name: string;
  path: string;
  sessionId: string;
  chatSessionId: string;
  initialized: boolean;
  createdAt: number;
  updatedAt: number;
  branch?: string;
  expanded?: boolean;
};

export type IncomingImage = { name?: string; mime?: string; data: string };

export type PreparedPromptPayload = {
  text: string;
  images?: IncomingImage[];
  agentId: string;
  model?: string;
  model_reasoning_effort: string;
  origin?: "system";
};

export type QueuedPrompt = {
  id: string;
  clientMessageId: string;
  text: string;
  images: IncomingImage[];
  createdAt: number;
  agentId?: string;
  model?: string;
  modelReasoningEffort?: string;
  replayIncomplete?: boolean;
  retryOriginal?: boolean;
  preparedPayload?: PreparedPromptPayload;
  restoredFromStorage?: boolean;
  deliveryStatus?: "offline" | "awaiting_ack" | "queued" | "running" | "failed";
  queuePosition?: number;
  queueAttempts?: number;
  queueError?: string;
  serverQueueTracked?: boolean;
  /** Internal prompts run a turn without appearing as user input. */
  origin?: "user" | "system";
  /** Lane generation the durable server row was written under. */
  queueLaneGeneration?: number;
  /** When true, promote to front of lane and interrupt the currently active turn. */
  interruptCurrent?: boolean;
  /** Earliest Unix epoch ms when a delayed queued prompt becomes eligible to run. */
  notBeforeMs?: number;
  /** Provenance marker for server-scheduled recovery entries (for example `quota_reset`). */
  resumeOrigin?: string;
  /** Recovery strategy (`retry_original` or `continue_session`). */
  resumeMode?: string;
  /** Current auto-resume attempt number in the chain. */
  resumeAttempt?: number;
  /** Configured maximum auto-resume attempts in the chain. */
  maxResumeAttempts?: number;
  /** Raw upstream quota reset notice associated with the scheduled recovery. */
  quotaResetNotice?: string;
};

export type ChatExecutionContext = {
  agentId?: string;
  model?: string;
  modelReasoningEffort?: string;
  effectiveAgentId?: string;
  effectiveModel?: string;
  effectiveModelReasoningEffort?: string;
};

/** One provider-native session the user can resume, as listed by the backend catalog. */
export type ResumableSession = {
  agentId: string;
  sessionId: string;
  cwd?: string;
  title?: string;
  preview?: string;
  messageCount?: number;
  /** Real user turns; absent when the backend could only scan part of the transcript. */
  userTurns?: number;
  /** A one-shot session: a single prompt answered once, with nothing to resume into. */
  singleTurn?: boolean;
  /** How many same-titled sessions this row stands for, when duplicates were collapsed. */
  duplicateCount?: number;
  /** How many provider sessions this one conversation produced; only the newest is offered. */
  forkCount?: number;
  createdAt?: number;
  updatedAt: number;
  source: "app_server" | "rollout_file" | "ads_link" | "claude_transcript" | "agy_summary" | "native_transcript";
  isCurrent?: boolean;
  linkedHistoryKey?: string;
  contextUsage?: LaneContextUsage | null;
};

/** Entries the backend withheld as noise, so the picker can offer to reveal them. */
export type ResumableSessionsHidden = {
  singleTurn: number;
  duplicates: number;
  /** Superseded fork-chain sessions; folded away permanently, not revealable. */
  forks: number;
};

export type AgentDescriptor = {
  id: string;
  name: string;
  ready: boolean;
  error?: string;
  accountEmail?: string;
  tier?: string;
  verification?: AgyVerificationChallenge | null;
  usageQuota?: AgyUsageQuotaSnapshot | null;
};

export type LaneStatusAction = {
  kind: "agy_verification";
  url: string;
  linkText?: string;
  learnMoreUrl?: string;
};

export type LaneStatus = {
  kind: "info" | "progress" | "disconnected" | "error";
  message: string;
  action?: LaneStatusAction;
};

export type ChatPatchFile = {
  path: string;
  added: number | null;
  removed: number | null;
};

export type ChatPatch = {
  files: ChatPatchFile[];
  diff: string;
  truncated?: boolean;
};

export type ChatPlanItemStatus = "pending" | "in_progress" | "completed";

export type ChatPlanItem = {
  text: string;
  status: ChatPlanItemStatus;
};

export type ChatPlan = {
  planId: string;
  status?: "in_progress" | "completed" | "failed";
  items: ChatPlanItem[];
};

export type SubagentStep = {
  id: string;
  kind: string;
  title: string;
  status: "running" | "completed" | "failed";
  detail?: string;
  output?: string;
  exitCode?: number;
  startedAt?: number;
  completedAt?: number;
};

export type SubagentTranscriptMode = "full_stream" | "acp_bridged" | "upstream_snapshot";

export type SubagentCardData = {
  id: string;
  childSessionId?: string;
  role: string;
  title: string;
  status: "running" | "completed" | "failed" | "cancelled";
  prompt?: string;
  startedAt?: number;
  completedAt?: number;
  elapsedMs?: number;
  runtimeId?: string;
  modelId?: string;
  reasoningEffort?: string;
  readOnly?: boolean;
  transcriptMode?: SubagentTranscriptMode;
  summary?: string;
  output?: string;
  steps: SubagentStep[];
  stepCount?: number;
  revision?: number;
};

export type ChatCommandMeta = {
  id?: string;
  kind?: string;
  title?: string;
  detail?: string;
  status?: "running" | "in_progress" | "completed" | "failed";
  exitCode?: number;
  output?: string;
};

export type ChatItem = {
  assistantTurnId?: string;
  assistantAggregate?: boolean;
  assistantCompleted?: boolean;
  providerCommandId?: string;
  id: string;
  role: "user" | "assistant" | "system";
  kind: "text" | "command" | "execute" | "patch" | "error" | "plan" | "thought" | "divider" | "agent_handoff" | "subagent";
  content: string;
  fullContent?: string;
  patch?: ChatPatch;
  plan?: ChatPlan;
  subagent?: SubagentCardData;
  commandMeta?: ChatCommandMeta;
  command?: string;
  commands?: string[];
  hiddenLineCount?: number;
  // When commands are truncated for UI safety, preserve the real count so the UI can
  // show "N total (M shown)" and avoid misleading the user.
  commandsTotal?: number;
  commandsShown?: number;
  commandsLimit?: number;
  retryCount?: number;
  transient?: boolean;
  ts?: number;
  streaming?: boolean;
  deliveryState?: "sending" | "unconfirmed";
  execution?: ChatExecutionContext;
  turnTiming?: TurnTiming;
  agentHandoff?: {
    messageId: string;
    status: "pending" | "running" | "delivered" | "failed" | "superseded" | "unknown";
    transitionRevision?: number;
    attempts?: number;
    fromLane?: string;
    fromRole?: string;
    toLane?: string;
    toRole?: string;
    issueId?: number;
    issueTitle?: string;
    issueUrl?: string;
    prNumber?: number;
    baseSha?: string;
    headSha?: string;
    correlationId?: string;
    lastError?: string;
  };
};

export type PendingAgentHandoffItem = NonNullable<ChatItem["agentHandoff"]> & {
  content: string;
  ts?: number;
};

export type ExecutePreviewState = {
  key: string;
  command: string;
  previewLines: string[];
  fullLines: string[];
  totalLines: number;
  remainder: string;
  /** Canonical wire output used for absolute-offset reconciliation. */
  outputText?: string;
  outputStartOffset?: number;
  outputEndOffset?: number;
  snapshotRevision?: number;
  terminal?: boolean;
  seenEventIds?: Set<string>;
};

export type ProjectRuntime = {
  projectSessionId: string;
  chatSessionId: string;
  connected: Ref<boolean>;
  /** Terminal WebSocket/bootstrap error only; operational failures remain in wsError. */
  connectionError: Ref<string | null>;
  /** Server clock minus local clock in ms (derived from welcome.serverNowMs). */
  serverClockOffsetMs?: Ref<number>;
  /** Invalidates the derived connection phase for non-reactive runtime fields. */
  connectionPhaseRevision: Ref<number>;
  needsChatSync: boolean;
  syncInProgress: boolean;
  syncGeneration: number;
  transcriptCursor: number;
  transcriptReady: boolean;
  transcriptRestored: boolean;
  transcriptViewport: Ref<TranscriptViewport | null>;
  /** Canonical owner/project/session/lane tuple used for viewport writes. */
  transcriptScopeKey: Ref<string>;
  /** True only after the current lane has applied an authoritative bootstrap. */
  transcriptAuthoritative: Ref<boolean>;
  /** Monotonic signal for each authoritative bootstrap or catch-up commit. */
  transcriptAuthoritativeSeq: Ref<number>;
  /** Invalidates reading state when the current lane generation is replaced. */
  transcriptResetSeq: Ref<number>;
  transcriptAlignSeq: Ref<number>;
  transcriptCache?: {
    schedule: () => void;
    invalidate: (options?: { preserveAuthoritative?: boolean }) => void;
  };
  laneGeneration?: number;
  /** Client ids the user removed from a server-tracked card; see OutboxSnapshot. */
  dismissedPromptIds?: Set<string>;
  /** Client ids consumed by the server; see OutboxSnapshot. */
  consumedPromptIds?: Set<string>;
  /** Client ids with a durable server cancellation tombstone. */
  cancelledPromptIds?: Set<string>;
  /** Client ids retired because their lane generation is obsolete. */
  retiredPromptIds?: Set<string>;
  /** Prevents restored work from dispatching before server reconciliation. */
  promptReconciliationPending?: boolean;
  promptReconciliationIds?: Set<string>;
  laneGenerationScope?: string;
  lastConsumedResetGeneration?: number;
  legacySessionResetConsumed?: boolean;
  apiError: Ref<string | null>;
  apiNotice: Ref<string | null>;
  wsError: Ref<string | null>;
  threadWarning: Ref<string | null>;
  availableAgents: Ref<AgentDescriptor[]>;
  activeAgentId: Ref<string>;
  modelId: Ref<string>;
  modelReasoningEffort: Ref<string>;
  activeThreadId: Ref<string | null>;
  contextUsage?: Ref<LaneContextUsage | null>;
  workspacePath: Ref<string>;
  busy: Ref<boolean>;
  inputLocked: Ref<boolean>;
  laneStatus: Ref<LaneStatus | null>;
  turnInFlight: boolean;
  // Tracks whether the current WS turn already emitted a patch diff message.
  // Used to suppress redundant diff-like command outputs (e.g. `git diff`) in the same turn.
  turnHasPatch: boolean;
  pendingAckClientMessageId: string | null;
  messages: Ref<ChatItem[]>;
  recentCommands: Ref<string[]>;
  turnCommands: string[];
  turnCommandCount: number;
  executePreviewByKey: Map<
    string,
    ExecutePreviewState
  >;
  executeOrder: string[];
  /** Identity and ordering metadata for the single visible command block. */
  latestExecuteKey?: string;
  latestExecuteSequence?: number;
  latestExecuteTimestamp?: number;
  /** Command identities superseded during the current turn. */
  retiredExecuteKeys: Set<string>;
  seenCommandIds: Set<string>;
  /** Last absolute end offset observed for each assistant stream. */
  streamEndOffsets?: Map<string, number>;
  streamSnapshotRevisions?: Map<string, number>;
  /** Exact post-reconnect live delta suffix captured before a bootstrap delta_snapshot restores chars 0..startOffset. */
  streamLiveSuffixes?: Map<string, { startOffset: number; text: string }>;
  pendingImages: Ref<IncomingImage[]>;
  queuedPrompts: Ref<QueuedPrompt[]>;
  pendingAgentHandoffs: Ref<PendingAgentHandoffItem[]>;
  composerDraft: Ref<string>;
  resumableSessions: Ref<ResumableSession[]>;
  resumableSessionsBusy: Ref<boolean>;
  resumableSessionsError: Ref<string | null>;
  resumableSessionsHidden: Ref<ResumableSessionsHidden | null>;
  /** Continuation token for the next page, or null when the list is exhausted. */
  resumableSessionsNextCursor: Ref<string | null>;
  /** True when the server holds older history entries before the loaded window. */
  hasOlderHistory?: Ref<boolean>;
  /** True while an on-demand `history_page` request is in flight. */
  loadingOlderHistory?: Ref<boolean>;
  /** Oldest SQLite row id currently loaded; used as `beforeId` for the next page. */
  olderHistoryBeforeId?: number | null;
  /** Correlation id for the active in-flight `history_page` request. */
  olderHistoryRequestId?: string | null;
  ignoreNextHistory: boolean;
  /** Generation captured before a local history reset requested a bootstrap fence. */
  ignoreNextHistoryGeneration?: number;
  resumeReplacePending: boolean;
  awaitingBootstrapHistory: boolean;
  ws: unknown;
  /** Timer that forces a reconnect when the socket opens without completing bootstrap. */
  connectionWatchdogTimer: number | null;
  reconnectTimer: number | null;
  reconnectAttempts: number;
  pendingCdRequestedPath: string | null;
  suppressNextClearHistoryResult: boolean;
  noticeTimer: number | null;
  liveActivity: ReturnType<typeof createLiveActivityWindow>;
  liveActivityTtlTimer: number | null;
};

export type PathValidateResponse = {
  ok: boolean;
  allowed: boolean;
  exists: boolean;
  isDirectory: boolean;
  resolvedPath?: string;
  workspaceRoot?: string;
  projectSessionId?: string;
  error?: string;
  allowedDirs?: string[];
};
