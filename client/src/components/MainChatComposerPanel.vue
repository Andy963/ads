<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, useId, watch } from "vue";

import MainChatPendingImageViewer from "./MainChatPendingImageViewer.vue";
import MainChatModelSelectors from "./MainChatModelSelectors.vue";
import ModelBrandIcon from "./ModelBrandIcon.vue";
import type { AgyUsageQuotaSnapshot, ModelConfig } from "../api/types";
import type { LaneStatusAction } from "../app/controllerTypes";
import { copyTextToClipboard } from "../lib/clipboard";
import { isValidAgyVerificationUrl, openExternalAuthUrl } from "../lib/agyVerification";
import { buildComposerQuotaBorderStyle, resolveComposerQuotaBars } from "../lib/agyUsageQuota";
import { formatContextUsageBadge, type LaneContextUsage } from "../lib/contextUsage";
import { supportsAgentModel } from "../lib/model_agent";
import { resolveComposerImagePreview } from "./mainChat/attachmentPreview";
import type { IncomingImage, QueuedPrompt } from "./mainChat/types";
import { useMainChatComposer } from "./mainChat/useComposer";
import { useComposerActionMenu } from "./mainChat/useComposerActionMenu";
import { createTapActivation } from "../lib/tapActivation";
import {
  readLatestPromptPreference,
  writeLatestPromptPreference,
} from "../lib/preferencesStore";
import { buildVoiceBarStyle } from "../composables/useVoiceDictation";

type PendingImagePreview = {
  key: string;
  src: string;
  href: string;
  width?: number;
  height?: number;
};

type TextSelectionRange = {
  start: number;
  end: number;
};

const props = withDefaults(defineProps<{
  draft?: string;
  latestPromptKey?: string;
  queuedPrompts: QueuedPrompt[];
  pendingImages: IncomingImage[];
  connected: boolean;
  busy: boolean;
  inputLocked?: boolean;
  voiceInputActive?: boolean;
  apiToken?: string;
  runningTaskCount?: number;
  agents?: Array<{
    id: string;
    name: string;
    ready: boolean;
    error?: string;
    accountEmail?: string | null;
    tier?: string | null;
    usageQuota?: AgyUsageQuotaSnapshot | null;
  }>;
  activeAgentId?: string;
  models?: ModelConfig[];
  modelId?: string;
  modelReasoningEffort?: string;
  connectionStatusKind?: "info" | "progress" | "disconnected" | "error" | null;
  connectionStatusMessage?: string | null;
  connectionStatusAction?: LaneStatusAction | null;
  connectionPhase?: "connecting" | "syncing" | "reconnecting" | "error" | null;
  connectionPhaseMessage?: string | null;
  operationalError?: string | null;
  contextUsage?: LaneContextUsage | null;
}>(), { voiceInputActive: true });

const emit = defineEmits<{
  (e: "update:draft", value: string): void;
  (e: "send", content: string): void;
  (e: "sendImmediate", content: string): void;
  (e: "interrupt"): void;
  (e: "addImages", images: IncomingImage[]): void;
  (e: "clearImages"): void;
  (e: "removeImage", index: number): void;
  (e: "removeQueued", id: string): void;
  (e: "retryQueued", id: string): void;
  (e: "promoteQueued", id: string): void;
  (e: "switchAgent", agentId: string): void;
  (e: "setModel", modelId: string): void;
  (e: "setReasoningEffort", effort: string): void;
}>();

const canInterrupt = computed(() => props.busy && props.connected);
const contextUsageBadge = computed(() => formatContextUsageBadge(props.contextUsage));
const visibleQueuedPrompts = computed(() => props.queuedPrompts.filter((prompt) => prompt.origin !== "system"));
const hasScheduledQuotaResume = computed(() =>
  visibleQueuedPrompts.value.some(
    (prompt) => prompt.resumeOrigin === "quota_reset" && typeof prompt.notBeforeMs === "number" && prompt.notBeforeMs > 0,
  ),
);
const quotaNowMs = ref(Date.now());
let quotaCountdownTimer: ReturnType<typeof setInterval> | null = null;

function stopQuotaCountdownTimer(): void {
  if (quotaCountdownTimer !== null) {
    clearInterval(quotaCountdownTimer);
    quotaCountdownTimer = null;
  }
}

function isQuotaResumePrompt(prompt: QueuedPrompt): boolean {
  return prompt.resumeOrigin === "quota_reset";
}

function formatQuotaResumeTime(targetMs: number): string {
  const date = new Date(targetMs);
  if (Number.isNaN(date.getTime())) return "";
  const now = new Date(quotaNowMs.value);
  const hh = String(date.getHours()).padStart(2, "0");
  const mm = String(date.getMinutes()).padStart(2, "0");
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  if (sameDay) return `${hh}:${mm}`;
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${month}-${day} ${hh}:${mm}`;
}

function formatQuotaCountdown(targetMs: number, nowMs: number): string {
  const remainingMs = targetMs - nowMs;
  if (remainingMs <= 0) return "即将恢复";
  const totalMinutes = Math.ceil(remainingMs / 60_000);
  if (totalMinutes < 60) {
    return `${totalMinutes}m`;
  }
  const hours = Math.floor(totalMinutes / 60);
  const minutes = totalMinutes % 60;
  return minutes > 0 ? `${hours}h ${minutes}m` : `${hours}h`;
}

function formatQuotaResumeSummary(prompt: QueuedPrompt): string {
  if (typeof prompt.notBeforeMs === "number" && prompt.notBeforeMs > 0) {
    const localTime = formatQuotaResumeTime(prompt.notBeforeMs);
    if (prompt.notBeforeMs > quotaNowMs.value) {
      const countdown = formatQuotaCountdown(prompt.notBeforeMs, quotaNowMs.value);
      return localTime
        ? `额度已耗尽，将于 ${localTime} 自动恢复（剩余 ${countdown}）`
        : `额度已耗尽，将在 ${countdown} 后自动恢复`;
    }
    return "额度重置时间已到，正在等待自动恢复…";
  }
  return "正在立即恢复任务…";
}

const normalizedConnectionStatusKind = computed(() => props.connectionStatusKind ?? "info");
const validVerificationAction = computed<LaneStatusAction | null>(() => {
  const action = props.connectionStatusAction;
  if (!action || action.kind !== "agy_verification") return null;
  if (!isValidAgyVerificationUrl(action.url)) return null;
  return {
    kind: "agy_verification",
    url: action.url.trim(),
    linkText: action.linkText?.trim() || undefined,
    learnMoreUrl: isValidAgyVerificationUrl(action.learnMoreUrl) ? action.learnMoreUrl.trim() : undefined,
  };
});
const verificationLinkCopied = ref(false);
let verificationCopiedTimer: ReturnType<typeof setTimeout> | null = null;

function clearVerificationCopiedState(): void {
  verificationLinkCopied.value = false;
  if (verificationCopiedTimer !== null) {
    clearTimeout(verificationCopiedTimer);
    verificationCopiedTimer = null;
  }
}

function openVerificationLink(event: MouseEvent, url: string): void {
  if (!isValidAgyVerificationUrl(url)) {
    event.preventDefault();
    return;
  }
  openExternalAuthUrl(event, url);
}

async function copyVerificationLink(url: string): Promise<void> {
  if (!isValidAgyVerificationUrl(url)) return;
  const ok = await copyTextToClipboard(url);
  if (!ok) {
    clearVerificationCopiedState();
    return;
  }
  verificationLinkCopied.value = true;
  if (verificationCopiedTimer !== null) clearTimeout(verificationCopiedTimer);
  verificationCopiedTimer = setTimeout(() => {
    verificationLinkCopied.value = false;
    verificationCopiedTimer = null;
  }, 2000);
}

watch(
  () => validVerificationAction.value?.url ?? "",
  () => {
    clearVerificationCopiedState();
  },
);
const latestPrompt = ref("");
const latestPromptScopeKey = computed(() => String(props.latestPromptKey ?? "").trim());

function resolveLatestPromptScope(): { projectId: string; lane: string } {
  const scope = latestPromptScopeKey.value;
  const separator = scope.indexOf(":");
  if (!scope || separator <= 0) return { projectId: "", lane: "" };
  return {
    projectId: scope.slice(0, separator).trim(),
    lane: scope.slice(separator + 1).trim(),
  };
}

function loadLatestPrompt(): void {
  const { projectId, lane } = resolveLatestPromptScope();
  if (!projectId || !lane) {
    latestPrompt.value = "";
    return;
  }
  try {
    latestPrompt.value = readLatestPromptPreference(projectId, lane) ?? "";
  } catch {
    latestPrompt.value = "";
  }
}

function persistLatestPrompt(content: string): void {
  const prompt = String(content ?? "").trim();
  if (!prompt) return;
  latestPrompt.value = prompt;
  const { projectId, lane } = resolveLatestPromptScope();
  if (!projectId || !lane) return;
  try {
    writeLatestPromptPreference(projectId, lane, prompt);
  } catch {
    // Keep the in-memory fallback when browser storage is unavailable.
  }
}

watch(latestPromptScopeKey, loadLatestPrompt, { immediate: true });

function clamp(n: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, n));
}

function voiceBarStyle(level: number, index: number, total: number): Record<string, string> {
  return buildVoiceBarStyle(level, index, total, voiceWaveformReactive.value);
}

const pendingImageViewerOpen = ref(false);
const pendingImageViewerIndex = ref(0);

const pendingImagePreviews = computed<PendingImagePreview[]>(() => {
  const token = String(props.apiToken ?? "").trim();
  return props.pendingImages.map((image, idx) => {
    const resolved = resolveComposerImagePreview(String(image?.data ?? ""), { apiToken: token });
    const fallback = `pending-image-${idx + 1}`;
    const keySeed = resolved?.src ? resolved.src.slice(0, 96) : fallback;
    return {
      key: `${idx}-${keySeed}`,
      src: resolved?.src ?? "",
      href: resolved?.href ?? "",
      ...(resolved?.width && resolved?.height ? { width: resolved.width, height: resolved.height } : {}),
    };
  });
});

function openPendingImageViewer(index = 0): void {
  const total = props.pendingImages.length;
  if (!total) return;
  pendingImageViewerIndex.value = clamp(index, 0, total - 1);
  pendingImageViewerOpen.value = true;
}

function closePendingImageViewer(): void {
  pendingImageViewerOpen.value = false;
}

function removeAttachment(index: number): void {
  emit("removeImage", index);
  if (props.pendingImages.length <= 1) {
    emit("clearImages");
  }
}

watch(
  () => props.pendingImages.length,
  (len) => {
    if (len <= 0) {
      pendingImageViewerOpen.value = false;
      pendingImageViewerIndex.value = 0;
      return;
    }
    pendingImageViewerIndex.value = clamp(pendingImageViewerIndex.value, 0, len - 1);
  },
  { flush: "post" },
);

const {
  input,
  inputEl,
  hasContent,
  composerRowEl,
  leftActionsEl,
  rightActionsEl,
  composerExpanded,
  fileInputEl,
  send,
  onInput,
  onCompositionStart,
  onCompositionEnd,
  onInputKeydown,
  onPaste,
  recording,
  transcribing,
  voiceStatusKind,
  voiceStatusMessage,
  voiceWaveformLevels,
  voiceWaveformReactive,
  toggleRecording,
  cancelRecording,
  stopAndSend,
  triggerFileInput,
  onFileInputChange,
} = useMainChatComposer({
  isVoiceInputActive: () => props.voiceInputActive !== false,
  getDraft: () => String(props.draft ?? ""),
  getDraftScope: () => String(props.latestPromptKey ?? ""),
  onDraftChange: (draft) => emit("update:draft", draft),
  pendingImages: props.pendingImages,
  isBusy: () => props.busy,
  isInputLocked: () => Boolean(props.inputLocked),
  getApiToken: () => String(props.apiToken ?? ""),
  onSend: (content) => {
    try {
      persistLatestPrompt(content);
    } catch {
      // Browser storage must not prevent the prompt from being dispatched.
    }
    emit("send", content);
  },
  onSendImmediate: (content) => {
    try {
      persistLatestPrompt(content);
    } catch {
      // Browser storage must not prevent the prompt from being dispatched.
    }
    emit("sendImmediate", content);
  },
  onAddImages: (images) => emit("addImages", images),
});

const sendActivation = createTapActivation(send, { preserveFocus: true });

function onSendPointerDown(ev: PointerEvent): void {
  if (!recording.value) {
    sendActivation.onPointerDown(ev, undefined);
  }
}
function onSendPointerMove(ev: PointerEvent): void {
  if (!recording.value) {
    sendActivation.onPointerMove(ev);
  }
}
function onSendPointerCancel(ev: PointerEvent): void {
  if (!recording.value) {
    sendActivation.onPointerCancel(ev);
  }
}
function onSendPointerUp(ev: PointerEvent): void {
  if (!recording.value) {
    sendActivation.onPointerUp(ev);
  }
}
function onSendClick(ev: MouseEvent): void {
  if (recording.value) {
    stopAndSend();
  } else {
    sendActivation.onClick(ev, undefined);
  }
}

const composerRoot = ref<HTMLElement | null>(null);
const actionMenuId = useId();
const hasTextSelection = ref(false);
const actionMenuSelection = ref<TextSelectionRange | null>(null);
const {
  trigger: actionMenuTrigger,
  menu: actionMenuElement,
  open: actionMenuOpen,
  style: actionMenuStyle,
  toggle: toggleActionMenu,
  close: closeActionMenu,
} = useComposerActionMenu(composerRoot, () => Boolean(props.inputLocked));

const ACTION_MENU_POINTER_SLOP_PX = 10;
const ACTION_MENU_CLICK_SUPPRESS_MS = 700;
let actionMenuPointerCandidate: { pointerId: number; x: number; y: number } | null = null;
let actionMenuPointerActivationAt = 0;
let actionMenuClickSuppressTimer: ReturnType<typeof setTimeout> | null = null;

function clearActionMenuPointerCandidate(): void {
  actionMenuPointerCandidate = null;
}

function clearActionMenuClickSuppression(): void {
  actionMenuPointerActivationAt = 0;
  if (actionMenuClickSuppressTimer !== null) {
    clearTimeout(actionMenuClickSuppressTimer);
    actionMenuClickSuppressTimer = null;
  }
}

function rememberActionMenuSelection(): void {
  const el = inputEl.value;
  if (!el || props.inputLocked) return;
  const start = el.selectionStart;
  const end = el.selectionEnd;
  if (end <= start) return;
  actionMenuSelection.value = { start, end };
  hasTextSelection.value = true;
}

function releaseActionMenuSelection(): void {
  actionMenuSelection.value = null;
}

function toggleActionMenuFromInput(): void {
  if (actionMenuOpen.value) releaseActionMenuSelection();
  toggleActionMenu();
}

function markActionMenuPointerActivation(): void {
  actionMenuPointerActivationAt = Date.now();
  if (actionMenuClickSuppressTimer !== null) clearTimeout(actionMenuClickSuppressTimer);
  actionMenuClickSuppressTimer = setTimeout(() => {
    actionMenuPointerActivationAt = 0;
    actionMenuClickSuppressTimer = null;
  }, ACTION_MENU_CLICK_SUPPRESS_MS);
}

function onActionMenuPointerDown(event: PointerEvent): void {
  if (props.inputLocked || event.button > 0) {
    clearActionMenuPointerCandidate();
    return;
  }
  rememberActionMenuSelection();
  actionMenuPointerCandidate = { pointerId: event.pointerId, x: event.clientX, y: event.clientY };
  const target = event.currentTarget;
  if (target instanceof HTMLElement && target.setPointerCapture) {
    try {
      target.setPointerCapture(event.pointerId);
    } catch {
      clearActionMenuPointerCandidate();
    }
  }
}

function onActionMenuPointerUp(event: PointerEvent): void {
  const candidate = actionMenuPointerCandidate;
  clearActionMenuPointerCandidate();
  if (!candidate || candidate.pointerId !== event.pointerId || props.inputLocked) return;
  if (
    Math.abs(event.clientX - candidate.x) > ACTION_MENU_POINTER_SLOP_PX ||
    Math.abs(event.clientY - candidate.y) > ACTION_MENU_POINTER_SLOP_PX
  ) {
    return;
  }
  markActionMenuPointerActivation();
  toggleActionMenuFromInput();
}

function onActionMenuPointerCancel(): void {
  clearActionMenuPointerCandidate();
}

function onActionMenuClick(event: MouseEvent): void {
  if (
    actionMenuPointerActivationAt > 0 &&
    event.detail > 0 &&
    Date.now() - actionMenuPointerActivationAt < ACTION_MENU_CLICK_SUPPRESS_MS
  ) {
    clearActionMenuClickSuppression();
    return;
  }
  clearActionMenuClickSuppression();
  toggleActionMenuFromInput();
}

function attachFromActionMenu(): void {
  releaseActionMenuSelection();
  closeActionMenu();
  triggerFileInput();
}

const modelSelectorsRef = ref<InstanceType<typeof MainChatModelSelectors> | null>(null);

const activeModelOption = computed(() => {
  const allModels = Array.isArray(props.models) ? props.models : [];
  const activeAgent = String(props.activeAgentId ?? "").trim();
  const compatible = activeAgent
    ? allModels.filter((m) => supportsAgentModel({ agentId: activeAgent, model: m }))
    : allModels;
  const target = String(props.modelId ?? "").trim();
  if (target) {
    const exact = compatible.find((m) => m.id === target);
    if (exact) return exact;
    const legacy = compatible.find((m) => m.modelId === target);
    if (legacy) return legacy;
  }
  if (activeAgent && compatible.length > 0) {
    return compatible.find((m) => m.isDefault) ?? compatible[0] ?? null;
  }
  return null;
});

const composerQuotaBars = computed(() =>
  resolveComposerQuotaBars({
    activeAgentId: props.activeAgentId,
    agents: props.agents,
    modelId: activeModelOption.value?.modelId || props.modelId,
    modelDisplayName: activeModelOption.value?.displayName || modelSelectorsRef.value?.selectedModelLabel,
    nowMs: quotaNowMs.value,
  }),
);

const composerQuotaStyle = computed(() => buildComposerQuotaBorderStyle(composerQuotaBars.value));

const needsQuotaClock = computed(
  () => hasScheduledQuotaResume.value || Boolean(composerQuotaBars.value?.hasActiveFutureReset),
);

watch(
  needsQuotaClock,
  (active) => {
    stopQuotaCountdownTimer();
    if (!active) return;
    quotaNowMs.value = Date.now();
    quotaCountdownTimer = setInterval(() => {
      quotaNowMs.value = Date.now();
    }, 15_000);
  },
  { immediate: true },
);

const canChangeModel = computed(() => {
  if (props.inputLocked || !props.connected || props.busy) return false;
  return Boolean(modelSelectorsRef.value?.canOpenPicker);
});

const modelActionSummary = computed(() => {
  if (!props.connected) return "未连接";
  const summary = modelSelectorsRef.value?.activeModelSummary;
  if (summary) return summary;
  const unavailable = modelSelectorsRef.value?.activeAgentUnavailableLabel;
  if (unavailable) return unavailable;
  return "无可用模型";
});

const sendBrand = computed(() => {
  if (!props.connected || recording.value) return "generic" as const;
  return modelSelectorsRef.value?.activeModelBrand ?? ("generic" as const);
});

const sendDisabled = computed(
  () => !recording.value && (Boolean(props.inputLocked) || (!hasContent.value && props.pendingImages.length === 0) || transcribing.value),
);
const sendReady = computed(() => !sendDisabled.value);
const showStopButton = computed(
  () => canInterrupt.value && !recording.value && !hasContent.value && props.pendingImages.length === 0,
);

const sendButtonTitle = computed(() => {
  if (recording.value) return "停止并直接发送";
  if (canInterrupt.value) {
    return "加入排队（Ctrl/Cmd+Enter 立即中断发送）";
  }
  if (props.connected && modelSelectorsRef.value?.activeModelSummary) {
    return `发送（${modelSelectorsRef.value.activeModelSummary}）`;
  }
  return "发送";
});

const composerPlaceholder = computed(() => {
  if (!props.connected) return "Message...";
  if (sendBrand.value !== "generic") {
    return modelSelectorsRef.value?.activeModelCompactSummary || "Message...";
  }
  return (
    modelSelectorsRef.value?.activeModelSummary ||
    modelSelectorsRef.value?.activeAgentUnavailableLabel ||
    "Message..."
  );
});

function openModelPickerFromActionMenu(): void {
  releaseActionMenuSelection();
  closeActionMenu();
  modelSelectorsRef.value?.openPicker();
}

function onModelPickerClose(): void {
  actionMenuTrigger.value?.focus({ preventScroll: true });
}

async function restoreFromActionMenu(): Promise<void> {
  releaseActionMenuSelection();
  closeActionMenu();
  await restoreLatestPrompt();
}

async function quoteFromActionMenu(): Promise<void> {
  const selection = actionMenuSelection.value;
  releaseActionMenuSelection();
  closeActionMenu();
  await wrapSelectedTextWithTripleQuotes(selection);
}

const canRestoreLatestPrompt = computed(
  () => !props.inputLocked && !input.value.trim() && Boolean(latestPrompt.value.trim()),
);

watch(actionMenuOpen, (isOpen) => {
  if (!isOpen) releaseActionMenuSelection();
});

watch(
  () => Boolean(props.inputLocked),
  (locked) => {
    if (!locked) return;
    closeActionMenu();
    hasTextSelection.value = false;
  },
);

function updateTextSelection(): void {
  const el = inputEl.value;
  if (!el || props.inputLocked) {
    hasTextSelection.value = false;
    actionMenuSelection.value = null;
    return;
  }
  const start = el.selectionStart;
  const end = el.selectionEnd;
  hasTextSelection.value = end > start;
  actionMenuSelection.value = end > start ? { start, end } : null;
}

function clearTextSelectionState(): void {
  if (actionMenuSelection.value) {
    hasTextSelection.value = true;
    return;
  }
  hasTextSelection.value = false;
}

async function restoreLatestPrompt(): Promise<void> {
  if (!canRestoreLatestPrompt.value) return;
  const prompt = latestPrompt.value;
  input.value = prompt;
  await nextTick();
  const el = inputEl.value;
  if (!el) return;
  el.focus();
  el.setSelectionRange(prompt.length, prompt.length);
  updateTextSelection();
}

async function wrapSelectedTextWithTripleQuotes(selectionOverride: TextSelectionRange | null = null): Promise<void> {
  const el = inputEl.value;
  if (!el || props.inputLocked) return;
  const current = input.value;
  const currentSelection = { start: el.selectionStart, end: el.selectionEnd };
  const selection = selectionOverride ?? currentSelection;
  const start = Math.max(0, Math.min(selection.start, current.length));
  const end = Math.max(start, Math.min(selection.end, current.length));
  if (end <= start) return;
  const selected = current.slice(start, end);
  input.value = `${current.slice(0, start)}\"\"\"${selected}\"\"\"${current.slice(end)}`;
  await nextTick();
  el.focus();
  el.setSelectionRange(start + 3, end + 3);
  updateTextSelection();
}

onBeforeUnmount(() => {
  stopQuotaCountdownTimer();
  clearActionMenuPointerCandidate();
  clearActionMenuClickSuppression();
  clearVerificationCopiedState();
});
</script>

<template>
  <div ref="composerRoot" class="composer">
    <div
      v-if="connectionPhase && connectionPhaseMessage"
      class="connectionPhasePill"
      :class="`connectionPhasePill--${connectionPhase}`"
      :data-connection-phase="connectionPhase"
      data-testid="lane-connection-phase"
      role="status"
      aria-live="polite"
      aria-atomic="true"
    >
      <span v-if="connectionPhase !== 'error'" class="connectionPhaseSpinner" aria-hidden="true" />
      <span class="connectionPhaseText">{{ connectionPhaseMessage }}</span>
    </div>

    <div
      v-if="connectionStatusMessage"
      class="laneStatusBar"
      :class="`laneStatusBar--${normalizedConnectionStatusKind}`"
      role="status"
      aria-live="polite"
      data-testid="lane-connection-status"
    >
      <span class="laneStatusDot" aria-hidden="true" />
      <div class="laneStatusBody">
        <span class="laneStatusText">{{ connectionStatusMessage }}</span>
        <div
          v-if="validVerificationAction"
          class="laneStatusActions"
          data-testid="lane-verification-actions"
        >
          <a
            :href="validVerificationAction.url"
            target="_blank"
            rel="noopener noreferrer"
            class="laneStatusActionBtn laneStatusActionBtn--primary"
            data-testid="lane-verification-open"
            @click="openVerificationLink($event, validVerificationAction.url)"
          >
            打开验证页面
          </a>
          <button
            type="button"
            class="laneStatusActionBtn"
            data-testid="lane-verification-copy"
            @click="copyVerificationLink(validVerificationAction.url)"
          >
            {{ verificationLinkCopied ? "已复制链接" : "复制验证链接" }}
          </button>
        </div>
      </div>
    </div>

    <div
      v-if="operationalError"
      class="laneStatusBar laneStatusBar--error"
      role="alert"
      data-testid="lane-operational-error"
    >
      <span class="laneStatusDot" aria-hidden="true" />
      <span class="laneStatusText">{{ operationalError }}</span>
    </div>

    <div v-if="visibleQueuedPrompts.length" class="queue" aria-label="排队消息">
      <div
        v-for="(q, idx) in visibleQueuedPrompts"
        :key="q.id"
        class="queue-item"
        :class="{ 'queue-item--quota': isQuotaResumePrompt(q) }"
        :data-testid="isQuotaResumePrompt(q) ? 'quota-resume-item' : undefined"
      >
        <template v-if="isQuotaResumePrompt(q)">
          <span class="queue-badge queue-badge--quota" title="额度重置后自动恢复">
            自动恢复<template v-if="q.resumeAttempt && q.maxResumeAttempts"> {{ q.resumeAttempt }}/{{ q.maxResumeAttempts }}</template>
          </span>
          <span class="queue-controls queue-controls--quota">
            <button
              v-if="q.deliveryStatus !== 'failed' && q.deliveryStatus !== 'running'"
              class="queue-pill-action queue-pill-action--retry"
              type="button"
              :disabled="!connected"
              :title="connected ? '忽略等待时间并立即尝试恢复' : '当前未连接，重连后可立即重试'"
              aria-label="立即重试"
              :data-testid="`quota-retry-now-${q.id}`"
              @click="emit('promoteQueued', q.id)"
            >
              立即重试
            </button>
            <button
              class="queue-pill-action queue-pill-action--cancel"
              type="button"
              title="取消自动恢复"
              aria-label="取消自动恢复"
              :data-testid="`quota-cancel-${q.id}`"
              @click="emit('removeQueued', q.id)"
            >
              取消
            </button>
          </span>
          <div class="queue-text">
            <span>{{ formatQuotaResumeSummary(q) }}</span>
            <span
              v-if="q.resumeMode === 'retry_original' && q.text"
              class="queue-sub"
            > · {{ q.text }}</span>
          </div>
        </template>
        <template v-else>
          <span class="queue-badge" :title="`第 ${idx + 1} 条排队消息`">#{{ idx + 1 }}</span>
          <span class="queue-controls">
            <button
              v-if="q.deliveryStatus !== 'failed' && q.deliveryStatus !== 'running'"
              class="queue-action queue-action--promote"
              type="button"
              title="立即交给 AI（中断当前并置顶执行）"
              aria-label="立即交给 AI"
              :data-testid="`queue-promote-${q.id}`"
              @click="emit('promoteQueued', q.id)"
            >
              <svg width="14" height="14" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                <path d="M11.3 1.046A1 1 0 0 1 12 2v5h4a1 1 0 0 1 .82 1.573l-7 10A1 1 0 0 1 8 18v-5H4a1 1 0 0 1-.82-1.573l7-10a1 1 0 0 1 1.12-.38Z" />
              </svg>
            </button>
            <button
              v-if="q.deliveryStatus === 'failed'"
              class="queue-action queue-action--retry"
              type="button"
              :title="q.queueError || '重试'"
              aria-label="重试排队消息"
              @click="emit('retryQueued', q.id)"
            >
              <svg width="14" height="14" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                <path d="M10 3.5a6.5 6.5 0 1 1-6.26 8.33.75.75 0 1 1 1.44-.43A5 5 0 1 0 7.2 6.7H5.25V5.2a.75.75 0 0 1 1.5 0v.8h.8a.75.75 0 0 1 0 1.5H5.25V6a.75.75 0 0 1 1.5 0v.9A6.48 6.48 0 0 1 10 3.5Z" />
              </svg>
            </button>
            <button
              class="queue-action queue-action--remove"
              type="button"
              title="移除"
              aria-label="移除排队消息"
              @click="emit('removeQueued', q.id)"
            >
              <svg width="14" height="14" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                <path
                  fill-rule="evenodd"
                  d="M4.22 4.22a.75.75 0 0 1 1.06 0L10 8.94l4.72-4.72a.75.75 0 1 1 1.06 1.06L11.06 10l4.72 4.72a.75.75 0 1 1-1.06 1.06L10 11.06l-4.72 4.72a.75.75 0 1 1-1.06-1.06L8.94 10 4.22 5.28a.75.75 0 0 1 0-1.06Z"
                  clip-rule="evenodd"
                />
              </svg>
            </button>
          </span>
          <div class="queue-text">
            <span>{{ q.text || `[图片 x${q.imagesCount}]` }}</span>
            <span v-if="q.text && q.imagesCount" class="queue-sub"> · 图片 x{{ q.imagesCount }}</span>
          </div>
        </template>
      </div>
    </div>

    <div v-if="pendingImages.length" class="attachmentsBar" aria-label="已粘贴图片">
      <div class="attachmentsStrip" aria-label="图片附件缩略图">
        <div
          v-for="(img, idx) in pendingImagePreviews"
          :key="img.key"
          class="attachmentsThumbItem"
          :data-testid="`attachment-item-${idx}`"
        >
          <button
            class="attachmentsThumb"
            type="button"
            :title="`预览图片 ${idx + 1}`"
            :aria-label="`预览图片 ${idx + 1}`"
            @click="openPendingImageViewer(idx)"
          >
            <img v-if="img.src" class="attachmentsThumbImg" :src="img.src" alt="" />
            <span v-else class="attachmentsThumbFallback">图片</span>
          </button>
          <button
            class="attachmentsRemoveBadge"
            type="button"
            :title="`删除图片 ${idx + 1}`"
            :aria-label="`删除图片 ${idx + 1}`"
            :data-testid="`attachment-remove-${idx}`"
            :disabled="inputLocked"
            @click.stop="removeAttachment(idx)"
          >
            <svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <line x1="18" y1="6" x2="6" y2="18" />
              <line x1="6" y1="6" x2="18" y2="18" />
            </svg>
          </button>
        </div>
      </div>
    </div>

    <div v-if="contextUsageBadge" class="composerMetaRow">
      <span
        class="contextUsagePill"
        :class="`contextUsagePill--${contextUsageBadge.tone}`"
        :title="contextUsageBadge.tooltip"
        :data-context-tone="contextUsageBadge.tone"
        data-testid="composer-context-usage"
      >
        <span v-if="contextUsageBadge.barWidth !== null" class="contextUsageBar" aria-hidden="true">
          <span class="contextUsageBarFill" :style="{ width: `${contextUsageBadge.barWidth}%` }" />
        </span>
        <span class="contextUsageText">{{ contextUsageBadge.label }}</span>
      </span>
    </div>

    <div
      class="inputWrap"
      :class="{ 'inputWrap--quota': Boolean(composerQuotaBars) }"
      :style="composerQuotaStyle"
      :title="composerQuotaBars?.tooltip || undefined"
      :data-quota-group="composerQuotaBars?.groupName || undefined"
      :data-quota-5h-percent="composerQuotaBars?.fiveHour ? String(composerQuotaBars.fiveHour.percent) : undefined"
      :data-quota-5h-tone="composerQuotaBars?.fiveHour?.tone || undefined"
      :data-quota-weekly-percent="composerQuotaBars?.weekly ? String(composerQuotaBars.weekly.percent) : undefined"
      :data-quota-weekly-tone="composerQuotaBars?.weekly?.tone || undefined"
      data-testid="composer-input-wrap"
    >
      <div class="composerHiddenModelSelectors" aria-hidden="true">
        <MainChatModelSelectors
          ref="modelSelectorsRef"
          :connected="connected"
          :busy="busy"
          :input-locked="inputLocked"
          :agents="agents"
          :active-agent-id="activeAgentId"
          :models="models"
          :model-id="modelId"
          :model-reasoning-effort="modelReasoningEffort"
          @switch-agent="emit('switchAgent', $event)"
          @set-model="emit('setModel', $event)"
          @set-reasoning-effort="emit('setReasoningEffort', $event)"
          @picker-close="onModelPickerClose"
        />
      </div>
      <div
        ref="composerRowEl"
        class="composerMainRow"
        :class="{
          'composerMainRow--expanded': composerExpanded,
          'composerMainRow--recording': recording || transcribing,
        }"
      >
        <div ref="leftActionsEl" class="composerMainRowLeft">
          <input
            ref="fileInputEl"
            type="file"
            accept="image/*"
            multiple
            class="hiddenFileInput"
            tabindex="-1"
            aria-hidden="true"
            :disabled="inputLocked"
            @change="onFileInputChange"
          />
          <button
            v-if="recording || transcribing"
            type="button"
            class="voiceCancelBtn"
            title="取消录音"
            aria-label="取消录音"
            data-testid="voice-cancel-btn"
            @click="cancelRecording"
          >
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <line x1="18" y1="6" x2="6" y2="18" />
              <line x1="6" y1="6" x2="18" y2="18" />
            </svg>
          </button>
          <button
            v-else
            ref="actionMenuTrigger"
            class="attachIcon composerActionToggle"
            type="button"
            title="更多输入操作"
            aria-label="更多输入操作"
            :aria-expanded="actionMenuOpen"
            :aria-controls="actionMenuOpen ? actionMenuId : undefined"
            aria-haspopup="menu"
            data-testid="composer-actions-toggle"
            :disabled="inputLocked"
            @pointerdown="onActionMenuPointerDown"
            @pointerup="onActionMenuPointerUp"
            @pointercancel="onActionMenuPointerCancel"
            @touchstart="rememberActionMenuSelection"
            @mousedown="rememberActionMenuSelection"
            @click.stop="onActionMenuClick"
          >
            <svg width="18" height="18" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path fill-rule="evenodd" d="M10 3a.75.75 0 0 1 .75.75v5.5h5.5a.75.75 0 0 1 0 1.5h-5.5v5.5a.75.75 0 0 1-1.5 0v-5.5h-5.5a.75.75 0 0 1 0-1.5h5.5v-5.5A.75.75 0 0 1 10 3Z" clip-rule="evenodd" />
            </svg>
          </button>
        </div>
        <div v-if="recording || transcribing" class="voiceWaveformContainer" aria-hidden="true">
          <template v-if="recording">
            <div
              class="voiceEqualizerBars"
              :class="{ 'voiceEqualizerBars--reactive': voiceWaveformReactive }"
            >
              <span
                v-for="(level, i) in voiceWaveformLevels"
                :key="`eq-${i}`"
                class="eqBar"
                :style="voiceBarStyle(level, i, voiceWaveformLevels.length)"
              />
            </div>
          </template>
          <template v-else-if="transcribing">
            <div class="voiceTranscribingState">
              <span class="voiceSpinner" />
              <span class="voiceTranscribingText">正在转录语音…</span>
            </div>
          </template>
        </div>
        <textarea
          v-show="!recording && !transcribing"
          ref="inputEl"
          :disabled="inputLocked"
          rows="1"
          class="composer-input"
          aria-label="Message"
          :placeholder="composerPlaceholder"
          title="Enter to send, Shift+Enter for a new line. Paste images to attach."
          @input="onInput"
          @change="onInput"
          @compositionstart="onCompositionStart"
          @compositionend="onCompositionEnd"
          @keydown="onInputKeydown"
          @paste="onPaste"
          @select="updateTextSelection"
          @keyup="updateTextSelection"
          @mouseup="updateTextSelection"
          @focus="updateTextSelection"
          @blur="clearTextSelectionState"
        />
        <div ref="rightActionsEl" class="composerMainRowRight">
          <div v-if="recording" class="voiceIndicator recording" aria-hidden="true" style="display: none;">
            <div class="voiceBars">
              <span class="bar" />
              <span class="bar" />
              <span class="bar" />
            </div>
          </div>
          <div v-else-if="transcribing" class="voiceIndicator transcribing" aria-hidden="true" style="display: none;">
            <span class="voiceSpinner" />
          </div>
          <button
            v-if="recording || transcribing"
            class="micIcon voiceStopBtn"
            :class="{ recording, transcribing }"
            :disabled="transcribing"
            type="button"
            title="停止录音并输入"
            data-testid="voice-stop-btn"
            @click="toggleRecording"
          >
            <svg width="12" height="12" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <rect x="4" y="4" width="12" height="12" rx="2" />
            </svg>
          </button>
          <button
            v-else
            class="micIcon"
            :class="{ recording, transcribing }"
            :disabled="canInterrupt || transcribing || (inputLocked && !recording)"
            type="button"
            title="语音输入（追加到输入框）"
            data-testid="composer-mic-btn"
            @click="toggleRecording"
          >
            <svg width="18" height="18" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path d="M10 13.5a3 3 0 0 0 3-3V6a3 3 0 0 0-6 0v4.5a3 3 0 0 0 3 3Z" />
              <path
                d="M5.5 10.5a.75.75 0 0 1 .75.75 3.75 3.75 0 1 0 7.5 0 .75.75 0 0 1 1.5 0 5.25 5.25 0 0 1-4.5 5.19V18a.75.75 0 0 1-1.5 0v-1.56a5.25 5.25 0 0 1-4.5-5.19.75.75 0 0 1 .75-.75Z"
              />
            </svg>
          </button>
          <button v-if="showStopButton" class="stopIcon" type="button" title="中断" @click="emit('interrupt')">
            <svg width="14" height="14" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <rect x="4" y="4" width="12" height="12" rx="2" />
            </svg>
            <span v-if="runningTaskCount > 0" class="runningBadge">{{ runningTaskCount }}</span>
          </button>
          <button
            v-else
            class="sendIcon"
            :class="{
              'sendIcon--activeVoice': recording,
              'sendIcon--branded': sendBrand !== 'generic',
            }"
            :disabled="sendDisabled"
            type="button"
            :title="sendButtonTitle"
            :data-brand="sendBrand"
            :data-send-ready="sendReady ? 'true' : 'false'"
            :data-queue-mode="canInterrupt ? 'queue' : 'send'"
            data-testid="composer-send-btn"
            @pointerdown="onSendPointerDown"
            @pointermove="onSendPointerMove"
            @pointercancel="onSendPointerCancel"
            @pointerup="onSendPointerUp"
            @click="onSendClick"
          >
            <ModelBrandIcon :brand="sendBrand" :size="18" :monochrome="sendReady" />
          </button>
        </div>
      </div>
      <Teleport to="body">
        <div
          v-if="actionMenuOpen"
          :id="actionMenuId"
          ref="actionMenuElement"
          class="actionSheet"
          :style="actionMenuStyle"
          role="menu"
          aria-label="输入操作"
          data-testid="composer-action-sheet"
          @click.stop
        >
          <button
            class="actionSheetItem"
            type="button"
            role="menuitem"
            data-testid="wrap-triple-quotes"
            :disabled="inputLocked || !hasTextSelection"
            @click="quoteFromActionMenu"
          >
            <span class="actionSheetIcon actionSheetIcon--mono" aria-hidden="true">&quot;&quot;&quot;</span>
            <span>快速引用选中文本</span>
          </button>
          <button
            class="actionSheetItem"
            type="button"
            role="menuitem"
            data-testid="restore-latest-prompt"
            :disabled="!canRestoreLatestPrompt"
            @click="restoreFromActionMenu"
          >
            <span class="actionSheetIcon" aria-hidden="true">↺</span>
            <span>恢复上一条输入</span>
          </button>
          <button
            class="actionSheetItem actionSheetItem--model"
            type="button"
            role="menuitem"
            data-testid="action-model-settings"
            :disabled="!canChangeModel"
            @click="openModelPickerFromActionMenu"
          >
            <span class="actionSheetIcon" aria-hidden="true">⚙️</span>
            <span class="actionSheetContent">
              <span class="actionSheetTitle">Model & reasoning</span>
              <small class="actionSheetDetail" data-testid="action-model-summary">{{ modelActionSummary }}</small>
            </span>
          </button>
          <button
            class="actionSheetItem"
            type="button"
            role="menuitem"
            data-testid="action-attach-image"
            :disabled="inputLocked"
            @click="attachFromActionMenu"
          >
            <span class="actionSheetIcon" aria-hidden="true">📎</span>
            <span>添加图片附件</span>
          </button>
        </div>
      </Teleport>
      <div
        v-if="(voiceStatusKind === 'ok' || voiceStatusKind === 'error') && voiceStatusMessage"
        class="voiceToast"
        :class="voiceStatusKind"
        role="status"
        aria-live="polite"
      >
        <svg v-if="voiceStatusKind === 'ok'" class="voiceToastIcon" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path
            fill-rule="evenodd"
            d="M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16Zm3.53-9.47a.75.75 0 0 1 0 1.06l-3.75 3.75a.75.75 0 0 1-1.06 0L6.47 11.1a.75.75 0 1 1 1.06-1.06l1.72 1.72 3.22-3.22a.75.75 0 0 1 1.06 0Z"
            clip-rule="evenodd"
          />
        </svg>
        <svg v-else class="voiceToastIcon" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path
            fill-rule="evenodd"
            d="M10 18a8 8 0 1 0 0-16 8 8 0 0 0 0 16Zm.75-11.25a.75.75 0 0 0-1.5 0v4.5a.75.75 0 0 0 1.5 0v-4.5Zm-1.5 7.5a.75.75 0 0 1 .75-.75h.01a.75.75 0 0 1 0 1.5H10a.75.75 0 0 1-.75-.75Z"
            clip-rule="evenodd"
          />
        </svg>
        <span class="voiceToastText">{{ voiceStatusMessage }}</span>
      </div>
    </div>

    <MainChatPendingImageViewer v-if="pendingImageViewerOpen" :previews="pendingImagePreviews" @close="closePendingImageViewer" />
  </div>
</template>

<style scoped>
.sendIcon,
.composerActionToggle,
.micIcon,
.stopIcon {
  touch-action: manipulation;
}

.composer {
  flex-shrink: 0;
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 8px 16px var(--app-safe-bottom, env(safe-area-inset-bottom, 0px));
  background: var(--app-bg, #ffffff);
  position: relative;
  z-index: 20;
}

.connectionPhasePill {
  align-self: flex-start;
  display: inline-flex;
  align-items: center;
  gap: 7px;
  max-width: min(100%, 32rem);
  min-height: 28px;
  box-sizing: border-box;
  padding: 5px 10px;
  border: 1px solid var(--accent-border-soft);
  border-radius: 999px;
  background: var(--accent-bg-soft);
  color: var(--accent-text);
  font-size: 12px;
  font-weight: 600;
  line-height: 1.35;
}

.connectionPhasePill--error {
  border-color: var(--danger-border-soft);
  background: var(--danger-bg-soft);
  color: var(--danger-text);
}

.connectionPhaseSpinner {
  width: 12px;
  height: 12px;
  box-sizing: border-box;
  flex: 0 0 12px;
  border: 2px solid currentColor;
  border-right-color: transparent;
  border-radius: 999px;
  animation: connectionPhaseSpin 0.8s linear infinite;
}

.connectionPhaseText {
  min-width: 0;
  overflow-wrap: anywhere;
}

@keyframes connectionPhaseSpin {
  to { transform: rotate(360deg); }
}

@media (prefers-reduced-motion: reduce) {
  .connectionPhaseSpinner {
    animation: none;
    border-right-color: currentColor;
    opacity: 0.65;
  }
}

.laneStatusBar {
  width: 100%;
  box-sizing: border-box;
  display: flex;
  align-items: flex-start;
  gap: 8px;
  padding: 6px 10px;
  border-radius: 10px;
  border: 1px solid var(--warning-border-soft);
  background: var(--warning-bg-soft);
  color: var(--warning-text);
  font-size: 12px;
  font-weight: 600;
}

.laneStatusBar--error {
  border-color: var(--danger-border-soft);
  background: var(--danger-bg-soft);
  color: var(--danger-text);
}

.laneStatusBar--info,
.laneStatusBar--progress {
  border-color: var(--accent-border-soft);
  background: var(--accent-bg-soft);
  color: var(--accent-text);
}

.laneStatusBar--progress .laneStatusDot {
  animation: laneStatusPulse 1.2s ease-in-out infinite;
}

@keyframes laneStatusPulse {
  50% {
    opacity: 0.35;
  }
}

.laneStatusDot {
  width: 8px;
  height: 8px;
  margin-top: 4px;
  border-radius: 999px;
  background: currentColor;
  flex-shrink: 0;
}

.laneStatusBody {
  flex: 1 1 auto;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.laneStatusText {
  min-width: 0;
  line-height: 1.35;
  white-space: pre-line;
  word-break: break-word;
}

.laneStatusActions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}

.laneStatusActionBtn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-height: 28px;
  padding: 4px 10px;
  border-radius: 7px;
  border: 1px solid currentColor;
  background: transparent;
  color: inherit;
  font-size: 12px;
  font-weight: 600;
  line-height: 1.2;
  text-decoration: none;
  cursor: pointer;
}

.laneStatusActionBtn--primary {
  border-color: transparent;
  background: var(--accent);
  color: #ffffff;
}

.laneStatusActionBtn:hover {
  opacity: 0.9;
}

.pendingHandoffs {
  width: 100%;
  display: flex;
  flex-direction: column;
  gap: 6px;
  max-height: 180px;
  overflow-y: auto;
  overflow-x: hidden;
  overscroll-behavior: contain;
}

.pendingHandoffItem {
  flex: 0 0 auto;
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 8px 12px;
  border-radius: var(--radius);
  border: 1px solid rgba(99, 102, 241, 0.32);
  background: rgba(99, 102, 241, 0.08);
  font-size: 12.5px;
  line-height: 1.45;
}

.pendingHandoffHeader {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}

.pendingHandoffRoute {
  font-size: 11.5px;
  font-weight: 700;
  color: var(--handoff-issue);
}

.pendingHandoffStatus {
  font-size: 11px;
  font-weight: 600;
  padding: 1px 7px;
  border-radius: 999px;
  background: var(--handoff-status-bg);
  color: var(--handoff-route);
}

.pendingHandoffMetaRow {
  display: flex;
  align-items: baseline;
  flex-wrap: wrap;
  gap: 6px;
}

.pendingHandoffTarget {
  font-weight: 600;
  color: var(--text);
  text-decoration: none;
}

.pendingHandoffTarget:hover {
  text-decoration: underline;
}

.pendingHandoffSha {
  font-family: var(--mono);
  font-size: 11px;
  color: var(--muted);
}

.pendingHandoffSummary {
  color: var(--muted);
  white-space: pre-line;
  word-break: break-word;
}

.queue {
  width: 100%;
  display: flex;
  flex-direction: column;
  gap: 6px;
  max-height: 220px;
  overflow-y: auto;
  overflow-x: hidden;
  overscroll-behavior: contain;
}

.queue-item {
  flex: 0 0 auto;
  /* Float-based first-line flow: the badge and control cluster occupy only the
     first text line; later lines reclaim the full card content width. The card
     itself is the three-line scroll viewport so floats stay contained per card. */
  font-size: 12.5px;
  line-height: 1.92;
  max-height: calc(1.92em * 3 + 16px);
  overflow-y: auto;
  overflow-x: hidden;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: var(--muted-2) transparent;
  padding: 8px 12px;
  border-radius: var(--radius);
  border: 1px solid var(--border);
  background: var(--surface);
}

.queue-item::-webkit-scrollbar {
  width: 4px;
}

.queue-item::-webkit-scrollbar-thumb {
  background: var(--muted-2);
  border-radius: 999px;
}

.queue-badge {
  float: left;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  padding: 1px 6px;
  border-radius: 999px;
  background: var(--selection-bg);
  color: var(--accent);
  font-size: 11px;
  font-weight: 700;
  font-family: var(--font-mono, monospace);
  line-height: 1.4;
  margin: 1px 8px 1px 0;
}

.queue-controls {
  float: right;
  display: inline-flex;
  align-items: center;
  gap: 4px;
  /* Never taller than one text line, or the float would keep narrowing
     the second line as well. */
  height: 1.92em;
  margin-left: 8px;
}

.queue-text {
  color: var(--text);
  font-weight: 400;
  word-break: break-word;
  overflow-wrap: anywhere;
  white-space: pre-wrap;
}

.queue-sub {
  color: var(--muted);
  font-weight: 600;
  font-size: 11.5px;
}

.queue-action {
  width: 24px;
  height: 24px;
  border-radius: 6px;
  border: none;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
  display: grid;
  place-items: center;
  flex-shrink: 0;
  transition: color 0.12s ease, background 0.12s ease;
}

.queue-action:hover {
  color: var(--danger);
  background: var(--hover-bg);
}

.queue-action--retry:hover,
.queue-action--promote:hover {
  color: var(--accent);
  background: var(--selection-bg);
}

.queue-item--quota {
  border-color: color-mix(in srgb, var(--accent) 42%, var(--border));
  background: color-mix(in srgb, var(--selection-bg) 45%, var(--surface));
}

.queue-badge--quota {
  background: color-mix(in srgb, var(--accent) 16%, transparent);
  color: var(--accent);
}

.queue-controls--quota {
  gap: 6px;
}

.queue-pill-action {
  height: 22px;
  padding: 0 8px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text);
  font-size: 11px;
  font-weight: 600;
  line-height: 1;
  cursor: pointer;
  white-space: nowrap;
  transition: color 0.12s ease, background 0.12s ease, border-color 0.12s ease;
}

.queue-pill-action--retry:hover:not(:disabled) {
  color: var(--accent);
  border-color: var(--accent);
  background: var(--selection-bg);
}

.queue-pill-action:disabled {
  opacity: 0.45;
  cursor: not-allowed;
}

.queue-pill-action--cancel:hover {
  color: var(--danger);
  border-color: var(--danger);
  background: var(--hover-bg);
}

.inputWrap {
  --composer-radius: var(--radius);
  --composer-border-width: 1px;
  --composer-border-color: var(--border);
  width: 100%;
  box-sizing: border-box;
  position: relative;
  border-radius: var(--composer-radius);
  border: var(--composer-border-width) solid var(--composer-border-color);
  background: var(--surface);
  box-shadow: none;
  display: flex;
  flex-direction: column;
  transition: border-color 0.15s, box-shadow 0.15s;
}

.inputWrap:focus-within {
  --composer-border-color: var(--accent);
  box-shadow: 0 0 0 2px var(--focus-ring);
}

.inputWrap--quota {
  border-color: transparent;
  background-color: var(--surface);
  background-image:
    linear-gradient(var(--surface), var(--surface)),
    linear-gradient(
      to right,
      var(--quota-5h-color, transparent) 0%,
      var(--quota-5h-color, transparent) var(--quota-5h-pct, 0%),
      transparent var(--quota-5h-pct, 0%),
      transparent 100%
    ),
    linear-gradient(
      to right,
      var(--quota-weekly-color, transparent) 0%,
      var(--quota-weekly-color, transparent) var(--quota-weekly-pct, 0%),
      transparent var(--quota-weekly-pct, 0%),
      transparent 100%
    ),
    linear-gradient(var(--composer-border-color), var(--composer-border-color));
  background-size:
    100% 100%,
    max(0px, 100% - 2 * var(--composer-radius)) calc(var(--composer-border-width) + 1px),
    max(0px, 100% - 2 * var(--composer-radius)) calc(var(--composer-border-width) + 1px),
    100% 100%;
  background-position: left top, center top, center bottom, left top;
  background-repeat: no-repeat, no-repeat, no-repeat, no-repeat;
  background-origin: padding-box, border-box, border-box, border-box;
  background-clip: padding-box, border-box, border-box, border-box;
}

.inputWrap--quota:focus-within {
  border-color: transparent;
}

.hiddenFileInput {
  position: absolute;
  left: 0;
  top: 0;
  width: 34px;
  height: 34px;
  margin: 0;
  padding: 0;
  border: 0;
  overflow: hidden;
  opacity: 0;
  pointer-events: none;
}

.composerHiddenModelSelectors {
  position: absolute;
  width: 0;
  height: 0;
  overflow: hidden;
  opacity: 0;
  pointer-events: none;
}

.composerMainRow {
  display: grid;
  grid-template-columns: auto minmax(0, 1fr) auto;
  grid-template-areas: "left input right";
  align-items: flex-end;
  padding: 8px;
  flex-shrink: 0;
  column-gap: 2px;
  row-gap: 2px;
}
.composerMetadataRow {
  display: flex;
  align-items: center;
  min-width: 0;
  padding: 6px 8px 0;
}
.composerMetadataRow :deep(.modelSelectors) {
  min-width: 0;
  max-width: 100%;
}

.composerMainRow--expanded {
  grid-template-areas:
    "input input input"
    "left . right";
  row-gap: 2px;
}

.composerMainRow--recording {
  background: var(--surface-2, #f1f5f9);
  border-radius: calc(var(--composer-radius, 24px) - var(--composer-border-width, 1px));
  align-items: center;
  min-height: 68px;
  padding: 4px 8px;
  box-shadow: inset 0 1px 2px rgba(0, 0, 0, 0.04);
  transition: background-color 0.2s ease, border-radius 0.2s ease;
}

.voiceCancelBtn {
  width: 32px;
  height: 32px;
  border-radius: 50%;
  border: none;
  background: var(--surface-3, rgba(148, 163, 184, 0.25));
  color: var(--text, #0f172a);
  display: grid;
  place-items: center;
  cursor: pointer;
  transition: background-color 0.15s ease, transform 0.1s ease;
}

.voiceCancelBtn:hover:not(:disabled) {
  background: var(--surface-3-hover);
}

.voiceCancelBtn:active:not(:disabled) {
  transform: scale(0.95);
}

.voiceCancelBtn:disabled {
  opacity: 0.4;
  cursor: not-allowed;
}

.voiceWaveformContainer {
  grid-area: input;
  display: flex;
  align-items: center;
  justify-content: center;
  height: 60px;
  overflow: hidden;
  padding: 0 6px;
  user-select: none;
}

.voiceEqualizerBars {
  display: flex;
  align-items: center;
  gap: 3px;
  height: 100%;
  max-width: 100%;
}

.eqBar {
  width: 6px;
  min-height: 8px;
  height: 8px;
  border-radius: 999px;
  background: var(--text, #334155);
  flex-shrink: 0;
  animation: eqWave 0.9s ease-in-out infinite alternate;
  transition: height 130ms ease-out, opacity 200ms linear;
}

.voiceEqualizerBars--reactive .eqBar {
  animation: none;
  will-change: height, opacity;
}

@keyframes eqWave {
  0% {
    height: 8px;
  }
  100% {
    height: 40px;
  }
}

.voiceTranscribingState {
  display: flex;
  align-items: center;
  gap: 8px;
  color: var(--accent);
  font-size: 13px;
  font-weight: 600;
}

.voiceTranscribingText {
  animation: voicePulse 1.5s ease-in-out infinite;
}

@keyframes voicePulse {
  0%, 100% { opacity: 0.65; }
  50% { opacity: 1; }
}

.micIcon.voiceStopBtn {
  width: 34px;
  height: 34px;
  border-radius: 50%;
  border: none;
  background: var(--surface-3, rgba(148, 163, 184, 0.28));
  color: var(--text, #0f172a);
  display: grid;
  place-items: center;
  cursor: pointer;
  transition: background-color 0.15s ease, transform 0.1s ease;
}

.micIcon.voiceStopBtn:hover:not(:disabled) {
  background: var(--surface-3-hover);
}

.micIcon.voiceStopBtn:active:not(:disabled) {
  transform: scale(0.95);
}

.sendIcon--activeVoice {
  background: var(--accent) !important;
  opacity: 1 !important;
  cursor: pointer !important;
  box-shadow: 0 1px 4px var(--focus-ring);
}

.sendIcon--activeVoice:active {
  transform: scale(0.95);
}

.composerMainRowLeft,
.composerMainRowRight {
  display: flex;
  flex: 0 0 auto;
  min-height: 34px;
  gap: 6px;
  align-items: center;
}

.composerMainRowLeft {
  position: relative;
  grid-area: left;
}

.composerMainRowRight {
  grid-area: right;
}

.composerMainRow--recording .composerMainRowRight {
  gap: 16px;
}

.attachIcon {
  width: 34px;
  height: 34px;
  border-radius: 50%;
  border: none;
  background: transparent;
  color: var(--muted, #64748b);
  display: grid;
  place-items: center;
  cursor: pointer;
  transition: color 0.15s, background-color 0.15s;
}

.attachIcon:hover:not(:disabled) {
  color: var(--text);
  background: var(--hover-press);
}

.attachIcon:disabled {
  cursor: not-allowed;
  opacity: 0.35;
}

.composerActionToggle:focus-visible,
.micIcon:focus-visible,
.sendIcon:focus-visible,
.stopIcon:focus-visible,
.actionSheetItem:focus-visible {
  outline: none;
  box-shadow: inset 0 0 0 2px var(--accent);
}

.actionSheet {
  position: fixed;
  z-index: 200;
  overflow-y: auto;
  overscroll-behavior: contain;
  padding: 0;
  display: grid;
  grid-auto-rows: max-content;
  gap: 0;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--surface);
  box-shadow: var(--shadow-lg);
}

.actionSheetItem {
  display: flex;
  align-items: center;
  gap: 10px;
  width: 100%;
  min-height: 44px;
  padding: 10px 12px;
  border: none;
  border-radius: 0;
  background: transparent;
  color: var(--text);
  text-align: left;
  font-size: 15px;
  font-weight: 400;
  cursor: pointer;
}

.actionSheetItem:hover:not(:disabled) {
  background: var(--hover-bg);
  color: var(--accent);
}
.actionSheetItem + .actionSheetItem { border-top: .5px solid var(--border); }

.actionSheetItem:disabled {
  color: var(--muted-2);
  cursor: not-allowed;
  opacity: 0.6;
}

.actionSheetIcon {
  width: 22px;
  flex: 0 0 22px;
  text-align: center;
  font-size: 15px;
  line-height: 1;
}

.actionSheetIcon--mono {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 11px;
  font-weight: 900;
  letter-spacing: -1px;
}

.actionSheetContent {
  display: flex;
  flex-direction: column;
  min-width: 0;
  flex: 1 1 auto;
}

.actionSheetTitle {
  font-size: 14px;
  font-weight: 500;
  line-height: 1.3;
  color: var(--text);
}

.actionSheetDetail {
  font-size: 11px;
  color: var(--muted);
  line-height: 1.3;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.voiceIndicator {
  width: 22px;
  height: 18px;
  display: grid;
  place-items: center;
}

.voiceIndicator.recording {
  color: var(--danger-2);
}

.voiceIndicator.transcribing {
  color: var(--accent);
}

.voiceBars {
  display: flex;
  gap: 2px;
  align-items: flex-end;
  height: 14px;
}

.voiceBars .bar {
  width: 3px;
  border-radius: 3px;
  background: currentColor;
  animation: voiceBars 0.45s ease-in-out infinite;
}

.voiceBars .bar:nth-child(2) {
  animation-delay: 0.08s;
}

.voiceBars .bar:nth-child(3) {
  animation-delay: 0.16s;
}

.voiceSpinner {
  width: 14px;
  height: 14px;
  border-radius: 999px;
  border: 2px solid rgba(37, 99, 235, 0.22);
  border-top-color: currentColor;
  animation: voiceSpin 0.75s linear infinite;
}

.voiceToast {
  position: absolute;
  right: 8px;
  top: -36px;
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 6px 10px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface);
  box-shadow: var(--shadow-sm);
  font-size: 12px;
  color: var(--muted);
  max-width: min(72vw, 380px);
  pointer-events: none;
  animation: voiceToastIn 0.14s ease-out;
}

.voiceToast.ok {
  border-color: var(--success-border-soft);
  background: var(--success-bg-soft);
  color: var(--success-text);
}

.voiceToast.error {
  border-color: var(--danger-border-soft);
  background: var(--danger-bg-soft);
  color: var(--danger-text);
}

.voiceToastIcon {
  width: 14px;
  height: 14px;
  display: block;
  flex-shrink: 0;
}

.voiceToastText {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.attachmentsBar {
  width: 100%;
  box-sizing: border-box;
  display: flex;
  align-items: center;
  min-height: 56px;
  margin-bottom: 4px;
  padding: 4px 6px 2px;
}

.attachmentsStrip {
  display: flex;
  align-items: center;
  gap: 10px;
  overflow-x: auto;
  max-width: 100%;
  padding: 6px 4px;
}

.attachmentsThumbItem {
  position: relative;
  flex: 0 0 auto;
  width: 48px;
  height: 48px;
}

.attachmentsThumb {
  width: 48px;
  height: 48px;
  border-radius: 8px;
  border: 1px solid var(--border, rgba(226, 232, 240, 0.9));
  background: var(--surface-2, rgba(15, 23, 42, 0.04));
  overflow: hidden;
  box-sizing: border-box;
  padding: 0;
  display: block;
  cursor: pointer;
  transition: transform 0.1s ease, box-shadow 0.15s ease;
}

.attachmentsThumb:hover {
  transform: scale(1.02);
  box-shadow: 0 2px 6px rgba(0, 0, 0, 0.08);
}

.attachmentsThumb:focus-visible {
  outline: none;
  box-shadow: 0 0 0 3px rgba(37, 99, 235, 0.14);
}

.attachmentsThumbImg {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
}

.attachmentsThumbFallback {
  width: 100%;
  height: 100%;
  display: grid;
  place-items: center;
  font-size: 10.5px;
  font-weight: 700;
  color: var(--muted);
}

.attachmentsRemoveBadge {
  position: absolute;
  top: -5px;
  right: -5px;
  width: 18px;
  height: 18px;
  border-radius: 50%;
  border: 1.5px solid var(--surface, #ffffff);
  background: #475569;
  color: #ffffff;
  display: grid;
  place-items: center;
  cursor: pointer;
  padding: 0;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.2);
  z-index: 2;
  transition: background-color 0.15s ease, transform 0.1s ease;
}

.attachmentsRemoveBadge:hover {
  background: #ef4444;
  transform: scale(1.1);
}

.attachmentsRemoveBadge:active {
  transform: scale(0.95);
}

.composer-input {
  grid-area: input;
  flex: 1 1 auto;
  min-width: 0;
  width: 100%;
  resize: none;
  overflow-y: hidden;
  min-height: 34px;
  border-radius: 0;
  border: none;
  padding: 6px 4px 6px 2px;
  font-size: 16px;
  line-height: 1.5;
  background: transparent;
  color: var(--text);
  box-sizing: border-box;
}

.composer-input::placeholder {
  color: var(--muted-2, #94a3b8);
  font-size: 12.5px;
  line-height: 24px;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.composer-input:focus {
  outline: none;
  background: transparent;
  box-shadow: none;
}

.micIcon {
  width: 34px;
  height: 34px;
  border-radius: 50%;
  border: none;
  background: transparent;
  color: var(--muted, #64748b);
  display: grid;
  place-items: center;
  cursor: pointer;
  transition: color 0.15s, background-color 0.15s, transform 0.1s;
}

.micIcon:hover:not(:disabled) {
  color: var(--text-strong);
}

.micIcon:active:not(:disabled) {
  transform: scale(0.98);
}

.micIcon:disabled {
  opacity: 0.35;
  cursor: not-allowed;
}

.micIcon.recording {
  color: var(--danger-2);
}

.micIcon.recording:hover:not(:disabled) {
  color: var(--danger-text);
}

.micIcon.transcribing {
  color: var(--accent);
}

.sendIcon {
  width: 34px;
  height: 34px;
  border-radius: 50%;
  border: 1px solid transparent;
  background: var(--accent);
  color: #ffffff;
  display: grid;
  place-items: center;
  cursor: pointer;
  box-shadow: none;
  transition: background-color 0.15s, border-color 0.15s, color 0.15s, filter 0.15s, box-shadow 0.15s, transform 0.1s;
}

.sendIcon:disabled {
  background: var(--hover-bg);
  color: var(--muted-2);
  box-shadow: none;
  cursor: not-allowed;
}

.sendIcon--branded:disabled {
  background: var(--surface-2);
  border-color: var(--border);
}

.sendIcon--branded[data-brand="antigravity"]:disabled {
  color: #4f46e5;
}

.sendIcon--branded[data-brand="openai"]:disabled {
  color: #10a37f;
}

.sendIcon--branded[data-brand="anthropic"]:disabled {
  color: #d97757;
}

.sendIcon--branded[data-brand="google"]:disabled {
  color: #4285f4;
}

.sendIcon--branded[data-brand="deepseek"]:disabled {
  color: #4d6bfe;
}

.sendIcon:hover:not(:disabled) {
  background: var(--accent-2);
}

.sendIcon--branded[data-brand="antigravity"]:not(:disabled) {
  background: linear-gradient(135deg, #4285f4 0%, #6366f1 55%, #a855f7 100%);
  color: #ffffff;
}

.sendIcon--branded[data-brand="antigravity"]:hover:not(:disabled) {
  background: linear-gradient(135deg, #4285f4 0%, #6366f1 55%, #a855f7 100%);
  filter: brightness(0.93);
}

.sendIcon--branded[data-brand="openai"]:not(:disabled) {
  background: #10a37f;
  color: #ffffff;
}

.sendIcon--branded[data-brand="openai"]:hover:not(:disabled) {
  background: #0d8a6a;
}

.sendIcon--branded[data-brand="anthropic"]:not(:disabled) {
  background: #d97757;
  color: #ffffff;
}

.sendIcon--branded[data-brand="anthropic"]:hover:not(:disabled) {
  background: #c56544;
}

.sendIcon--branded[data-brand="google"]:not(:disabled) {
  background: linear-gradient(135deg, #4285f4 0%, #9b72cb 55%, #d96570 100%);
  color: #ffffff;
}

.sendIcon--branded[data-brand="google"]:hover:not(:disabled) {
  background: linear-gradient(135deg, #4285f4 0%, #9b72cb 55%, #d96570 100%);
  filter: brightness(0.93);
}

.sendIcon--branded[data-brand="deepseek"]:not(:disabled) {
  background: #4d6bfe;
  color: #ffffff;
}

.sendIcon--branded[data-brand="deepseek"]:hover:not(:disabled) {
  background: #3b59ec;
}

.sendIcon:active:not(:disabled) {
  transform: scale(0.94);
}

.stopIcon {
  position: relative;
  width: 34px;
  height: 34px;
  border-radius: 50%;
  border: none;
  background: #ef4444;
  color: #ffffff;
  display: grid;
  place-items: center;
  cursor: pointer;
  transition: background-color 0.15s;
}

.runningBadge {
  position: absolute;
  top: -4px;
  right: -4px;
  min-width: 14px;
  height: 14px;
  padding: 0 3px;
  border-radius: 7px;
  background: #dc2626;
  color: #fff;
  font-size: 10px;
  font-weight: 600;
  line-height: 14px;
  text-align: center;
}

.stopIcon:hover {
  background: #dc2626;
}

@media (max-width: 900px) {
  .composer {
    padding-left: 8px;
    padding-right: 8px;
  }

  .actionSheet {
    width: min(270px, calc(100vw - 40px));
  }
}

.composerMetaRow {
  width: 100%;
  display: flex;
  justify-content: flex-end;
  padding: 0 4px;
}

.contextUsagePill {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  max-width: 100%;
  padding: 1px 7px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--muted);
  font-family: var(--mono, ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace);
  font-size: 11px;
  line-height: 1.45;
  white-space: nowrap;
}

.contextUsagePill--warn {
  color: #b45309;
  border-color: rgba(245, 158, 11, 0.45);
}

.contextUsagePill--danger {
  color: var(--danger, #dc2626);
  border-color: rgba(220, 38, 38, 0.45);
}

.contextUsageBar {
  width: 26px;
  height: 4px;
  border-radius: 999px;
  background: rgba(148, 163, 184, 0.28);
  overflow: hidden;
  flex: 0 0 auto;
}

.contextUsageBarFill {
  display: block;
  height: 100%;
  border-radius: 999px;
  background: var(--accent, #4f46e5);
}

.contextUsagePill--warn .contextUsageBarFill {
  background: #f59e0b;
}

.contextUsagePill--danger .contextUsageBarFill {
  background: var(--danger, #dc2626);
}

.contextUsageText {
  overflow: hidden;
  text-overflow: ellipsis;
}

@keyframes voiceBars {
  0%,
  100% {
    height: 4px;
    opacity: 0.55;
  }

  50% {
    height: 14px;
    opacity: 1;
  }
}

@keyframes voiceSpin {
  to {
    transform: rotate(360deg);
  }
}

@keyframes voiceToastIn {
  from {
    transform: translateY(4px);
    opacity: 0;
  }

  to {
    transform: translateY(0);
    opacity: 1;
  }
}
</style>
