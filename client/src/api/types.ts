import type { CanonicalLaneId, StoredRoleProfileValue } from "../shared/terminology.js";

/**
 * Role-profile values as the API stores and reports them.
 *
 * This is the shared `StoredRoleProfileValue`, not a client-local copy: role
 * profiles are limited to Acopilot and Reviewer. See ADR 0027.
 */
export type { StoredRoleProfileValue } from "../shared/terminology.js";

export type AuthStatus = {
  initialized: boolean;
};

export type AuthMe = {
  id: string;
  username: string;
};

export interface Attachment {
  id: string;
  url: string;
  sha256: string;
  width: number;
  height: number;
  contentType: string;
  sizeBytes: number;
  filename?: string | null;
}

export interface ModelConfig {
  id: string;
  modelId?: string | null;
  displayName: string;
  provider: string;
  providerId?: string | null;
  isEnabled: boolean;
  isDefault: boolean;
  configJson?: Record<string, unknown> | null;
}

export interface ModelProvider {
  id: string;
  name: string;
  baseUrl: string;
  credentialProfile?: string | null;
  wireApi?: string | null;
  isEnabled: boolean;
  hasCredential: boolean;
}

export interface AgyVerificationChallenge {
  url: string;
  linkText?: string | null;
  message?: string | null;
  learnMoreUrl?: string | null;
  detectedAt?: number | null;
}

export interface AgyUsageQuotaBucket {
  id: string;
  name: string;
  window: "5h" | "weekly";
  remainingFraction: number;
  remainingPercent: number;
  resetTime?: string | null;
}

export interface AgyUsageQuotaGroup {
  name: string;
  description?: string | null;
  buckets: AgyUsageQuotaBucket[];
}

export interface AgyUsageQuotaSnapshot {
  groups: AgyUsageQuotaGroup[];
  queriedAt: number;
}

export interface RuntimeAgentDescriptor {
  id: string;
  name: string;
  kind: string;
  ready: boolean;
  error?: string | null;
  accountId?: string | null;
  authMethod?: string | null;
  version?: string | null;
  accountEmail?: string | null;
  tier?: string | null;
  verification?: AgyVerificationChallenge | null;
  usageQuota?: AgyUsageQuotaSnapshot | null;
}

export interface RuntimesSnapshot {
  activeAgentId: string;
  agents: RuntimeAgentDescriptor[];
}

export type AgyAuthMethod = "oauth-personal";

export interface AgyAccountView {
  id: string;
  agentId: string;
  label: string;
  authMethod: AgyAuthMethod;
  ready: boolean;
  status: string;
  version?: string | null;
  accountEmail?: string | null;
  tier?: string | null;
  error?: string | null;
  modelCount: number;
  loginPending: boolean;
  authorizationUrl?: string | null;
  verification?: AgyVerificationChallenge | null;
  usageQuota?: AgyUsageQuotaSnapshot | null;
}

export interface AgyLoginStartView {
  accountId: string;
  agentId: string;
  flowId: string;
  authorizationUrl: string;
  redirectUri: string;
  state: string;
}

export interface AccountResetRecord {
  id: string;
  name: string;
  provider: string;
  accountEmail: string;
  note: string;
  fiveHourResetAt: number | null;
  fiveHourExhausted: boolean;
  weeklyResetAt: number | null;
  weeklyExhausted: boolean;
  agyQuota?: AgyUsageQuotaSnapshot | null;
  lastSyncedAt?: number | null;
  createdAt: number;
  updatedAt: number;
}

export interface AccountResetListResponse {
  records: AccountResetRecord[];
}

/**
 * Lane identifiers as the API reports them.
 *
 * The server writes only canonical lane ids (see ADR 0027), so this is the
 * shared `CanonicalLaneId` rather than a client-local copy. Legacy spellings
 * never appear in a response; they are resolved at the boundary instead.
 */
export type LaneName = CanonicalLaneId;

export interface RoleProfile {
  id: string;
  role: StoredRoleProfileValue;
  name?: string;
  model_id: string;
  agent_id?: string | null;
  reasoning_effort: string;
  system_prompt: string;
  is_enabled?: number;
  is_default?: number;
  version?: number;
  updated_at?: number;
}

export interface LanePromptVersion {
  lane: LaneName;
  version: number;
  prompt: string;
  isBase: boolean;
  createdAt: number;
}

export interface LanePromptSnapshot {
  lane: LaneName;
  current: LanePromptVersion;
  base: LanePromptVersion;
  versions: LanePromptVersion[];
  updatedAt: number;
}

export type SyncEvent = {
  seq: number;
  type: string;
  eventId?: string | null;
  revision: number;
  ts: number;
  runId?: string | null;
  payload: Record<string, unknown>;
};

export type SyncEventsResponse = {
  laneGeneration?: number;
  events: SyncEvent[];
  latestSeq: number;
  minAvailableSeq: number;
  hasMore: boolean;
  truncated: boolean;
  snapshot?: Record<string, unknown> | null;
};
