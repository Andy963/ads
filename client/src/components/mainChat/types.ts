import type { ChatCommandMeta, ChatPatch, ChatPlan, SubagentCardData } from "../../app/controllerTypes";
import type { TurnTiming } from "../../lib/workDuration";

export type ChatMessage = {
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
  commandsTotal?: number;
  commandsShown?: number;
  commandsLimit?: number;
  retryCount?: number;
  transient?: boolean;
  ts?: number;
  streaming?: boolean;
  deliveryState?: "sending" | "unconfirmed";
  execution?: {
    agentId?: string;
    model?: string;
    modelReasoningEffort?: string;
    effectiveAgentId?: string;
    effectiveModel?: string;
    effectiveModelReasoningEffort?: string;
  };
  turnTiming?: TurnTiming;
  agentHandoff?: AgentHandoff;
};

export type AgentHandoff = {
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

export type PendingAgentHandoff = AgentHandoff & {
  content: string;
  ts?: number;
};

export type RenderMessage = ChatMessage & {
  stackCount?: number;
  stackUnderlays?: number;
  stackItems?: ChatMessage[];
};

export type IncomingImage = { name?: string; mime?: string; data: string };
export type QueuedPrompt = {
  id: string;
  text: string;
  imagesCount: number;
  deliveryStatus?: "offline" | "awaiting_ack" | "queued" | "running" | "failed";
  queueError?: string;
  origin?: "user" | "system";
  notBeforeMs?: number;
  resumeOrigin?: string;
  resumeMode?: string;
  resumeAttempt?: number;
  maxResumeAttempts?: number;
  quotaResetNotice?: string;
};
