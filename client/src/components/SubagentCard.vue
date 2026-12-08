<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import MarkdownContent from "./MarkdownContent.vue";
import type { SubagentCardData, SubagentStep } from "../app/controllerTypes";
import { formatWorkDuration } from "../lib/workDuration";

const props = withDefaults(
  defineProps<{
    subagent: SubagentCardData;
    serverClockOffsetMs?: number;
  }>(),
  { serverClockOffsetMs: 0 },
);

const emit = defineEmits<{
  (e: "openSubagent", subagent: SubagentCardData): void;
}>();

// Legacy fallback fold state (only used for old persisted cards that predate childSessionId).
const legacyExpanded = ref(false);
const legacyPromptExpanded = ref(false);
const legacyExpandedStepIds = ref<Set<string>>(new Set());
const legacyOutputExpanded = ref(false);

const nowMs = ref(Date.now());
let timer: ReturnType<typeof setInterval> | null = null;

const isRunning = computed(() => props.subagent.status === "running");
const hasChildThread = computed(() => Boolean(String(props.subagent.childSessionId ?? "").trim()));

function syncTimer(): void {
  if (isRunning.value) {
    nowMs.value = Date.now();
    if (timer === null) {
      timer = setInterval(() => {
        nowMs.value = Date.now();
      }, 1000);
    }
  } else if (timer !== null) {
    clearInterval(timer);
    timer = null;
  }
}

watch(isRunning, syncTimer, { immediate: true });
watch(
  () => props.subagent.status,
  (status) => {
    if (status === "failed") {
      legacyOutputExpanded.value = true;
    }
  },
  { immediate: true },
);

onMounted(syncTimer);
onBeforeUnmount(() => {
  if (timer !== null) {
    clearInterval(timer);
    timer = null;
  }
});

const displayTitle = computed(() => {
  const title = String(props.subagent.title ?? "").trim();
  if (title) return title;
  const role = String(props.subagent.role ?? "").trim();
  if (role && role.toLowerCase() !== "subagent") return role;
  return "Subagent";
});

function normalizeCompareLabel(raw: string): string {
  return raw
    .trim()
    .replace(/^subagent\s*[·:|-]\s*/i, "")
    .replace(/\s+/g, " ")
    .toLowerCase();
}

const roleBadge = computed(() => {
  const role = String(props.subagent.role ?? "").trim();
  if (!role || role.toLowerCase() === "subagent") return "";
  if (normalizeCompareLabel(role) === normalizeCompareLabel(displayTitle.value)) {
    return "";
  }
  return role.charAt(0).toUpperCase() + role.slice(1);
});

const statusLabel = computed(() => {
  switch (props.subagent.status) {
    case "running":
      return "Running";
    case "completed":
      return "Done";
    case "cancelled":
      return "Cancelled";
    case "failed":
    default:
      return "Failed";
  }
});

const durationLabel = computed(() => {
  if (
    !isRunning.value &&
    typeof props.subagent.elapsedMs === "number" &&
    Number.isFinite(props.subagent.elapsedMs) &&
    props.subagent.elapsedMs >= 0
  ) {
    return formatWorkDuration(props.subagent.elapsedMs);
  }
  if (
    !isRunning.value &&
    typeof props.subagent.startedAt === "number" &&
    props.subagent.startedAt > 0 &&
    typeof props.subagent.completedAt === "number" &&
    props.subagent.completedAt >= props.subagent.startedAt
  ) {
    return formatWorkDuration(props.subagent.completedAt - props.subagent.startedAt);
  }
  if (isRunning.value && typeof props.subagent.startedAt === "number" && props.subagent.startedAt > 0) {
    const adjustedNow = nowMs.value + (props.serverClockOffsetMs ?? 0);
    const elapsed = Math.max(0, adjustedNow - props.subagent.startedAt);
    return formatWorkDuration(elapsed);
  }
  return "";
});

const modelBadge = computed(() => {
  const runtime = String(props.subagent.runtimeId ?? "").trim();
  const model = String(props.subagent.modelId ?? "").trim();
  const effort = String(props.subagent.reasoningEffort ?? "").trim();
  const parts: string[] = [];
  if (runtime && (!model || !model.toLowerCase().startsWith(`${runtime.toLowerCase()}:`))) {
    parts.push(runtime);
  }
  if (model) {
    parts.push(model);
  }
  if (effort && (!model || !model.toLowerCase().endsWith(`-${effort.toLowerCase()}`))) {
    parts.push(effort);
  }
  return parts.join(" · ");
});

const steps = computed<SubagentStep[]>(() => (Array.isArray(props.subagent.steps) ? props.subagent.steps : []));

const stepCount = computed(() => {
  const explicit =
    typeof props.subagent.stepCount === "number" &&
    Number.isFinite(props.subagent.stepCount) &&
    props.subagent.stepCount > 0
      ? Math.floor(props.subagent.stepCount)
      : 0;
  return Math.max(explicit, steps.value.length);
});

const promptText = computed(() => String(props.subagent.prompt ?? "").trim());

const outputContent = computed(() => {
  const output = String(props.subagent.output ?? "").trim();
  if (output) return output;
  return String(props.subagent.summary ?? "").trim();
});

function sanitizePreviewText(raw: string): string {
  const lines: string[] = [];
  for (const rawLine of raw.split("\n")) {
    const trimmed = rawLine.trim();
    if (!trimmed || /^[-=*_`]{3,}$/.test(trimmed) || trimmed.startsWith("```")) continue;
    const cleaned = trimmed
      .replace(/^#+\s*/, "")
      .replace(/^[-*•]\s+/, "")
      .replace(/\*\*/g, "")
      .replace(/__/g, "")
      .trim();
    if (!cleaned) continue;
    lines.push(cleaned);
    if (lines.length >= 3) break;
  }
  return lines.join("\n");
}

function echoesPrompt(candidate: string): boolean {
  const normCandidate = candidate
    .replace(/\s+/g, " ")
    .trim()
    .replace(/(?:\.{3}|…)+$/, "")
    .trim()
    .toLowerCase();
  const normPrompt = promptText.value.replace(/\s+/g, " ").trim().toLowerCase();
  if (!normCandidate || !normPrompt) return false;
  return normCandidate === normPrompt || (normCandidate.length >= 24 && normPrompt.startsWith(normCandidate));
}

const activeRunningStepLabel = computed(() => {
  if (!isRunning.value) return "";
  const runningStep = [...steps.value].reverse().find((step) => step.status === "running");
  if (!runningStep?.title) return "";
  return runningStep.title.trim();
});

const collapsedPreview = computed(() => {
  if (isRunning.value) {
    if (activeRunningStepLabel.value) return activeRunningStepLabel.value;
    const liveSummary = String(props.subagent.summary ?? "").trim();
    if (liveSummary && !echoesPrompt(liveSummary)) return sanitizePreviewText(liveSummary);
    return "";
  }
  const summary = String(props.subagent.summary ?? "").trim();
  if (summary && !echoesPrompt(summary)) {
    const cleaned = sanitizePreviewText(summary);
    if (cleaned) return cleaned;
  }
  const output = String(props.subagent.output ?? "").trim();
  if (output && !echoesPrompt(output)) {
    const cleaned = sanitizePreviewText(output);
    if (cleaned) return cleaned;
  }
  return "";
});

const hasOutputSection = computed(() => {
  if (isRunning.value) return false;
  return Boolean(outputContent.value);
});

function openChildThread(): void {
  if (!hasChildThread.value) return;
  emit("openSubagent", props.subagent);
}

function toggleLegacyOuter(): void {
  legacyExpanded.value = !legacyExpanded.value;
}

function stepHasBody(step: SubagentStep): boolean {
  return Boolean(String(step.detail ?? "").trim() || String(step.output ?? "").trim());
}

function isStepExpanded(stepId: string): boolean {
  return legacyExpandedStepIds.value.has(stepId);
}

function toggleStep(step: SubagentStep): void {
  if (!stepHasBody(step)) return;
  const next = new Set(legacyExpandedStepIds.value);
  if (next.has(step.id)) next.delete(step.id);
  else next.add(step.id);
  legacyExpandedStepIds.value = next;
}

function stepKindLabel(kind: string): string {
  switch (String(kind ?? "").trim().toLowerCase()) {
    case "read":
    case "inspection":
      return "Read";
    case "search":
      return "Search";
    case "edit":
    case "write":
      return "Edit";
    case "command":
    case "execute":
    case "shell":
      return "Cmd";
    case "thought":
      return "Think";
    case "tool":
      return "Tool";
    default:
      return "Step";
  }
}

function stepDurationLabel(step: SubagentStep): string {
  if (
    typeof step.startedAt === "number" &&
    typeof step.completedAt === "number" &&
    step.completedAt >= step.startedAt
  ) {
    return formatWorkDuration(step.completedAt - step.startedAt);
  }
  return "";
}

function chevronPath(open: boolean): string {
  return open ? "M6 8l4 4 4-4" : "M8 6l4 4-4 4";
}
</script>

<template>
  <section
    class="subagentCard"
    :class="[
      `subagentCard--${subagent.status}`,
      {
        'subagentCard--clickable': hasChildThread,
        'subagentCard--expanded': !hasChildThread && legacyExpanded,
      },
    ]"
    :data-subagent-id="subagent.id"
    :data-child-session-id="subagent.childSessionId || undefined"
    :data-transcript-mode="subagent.transcriptMode || undefined"
    :data-status="subagent.status"
    data-testid="subagent-card"
  >
    <!-- Primary T3-Code-style click-through entry for first-class child threads -->
    <button
      v-if="hasChildThread"
      type="button"
      class="subagentCardTrigger"
      data-testid="subagent-card-open"
      @click="openChildThread"
    >
      <div class="subagentCardHeaderRow">
        <span
          class="subagentStatusDot"
          :class="`subagentStatusDot--${subagent.status}`"
          aria-hidden="true"
        ></span>
        <span class="subagentTitle" :title="displayTitle">{{ displayTitle }}</span>
        <span v-if="roleBadge" class="subagentRoleTag" data-testid="subagent-role-badge">{{ roleBadge }}</span>
        <span v-if="modelBadge" class="subagentModelBadge" :title="modelBadge">{{ modelBadge }}</span>
        <span v-if="subagent.readOnly" class="subagentMetaPill" data-testid="subagent-readonly-badge">只读</span>
        <span class="subagentHeaderRight">
          <span v-if="durationLabel" class="subagentDuration" data-testid="subagent-duration">{{ durationLabel }}</span>
          <span class="subagentStatusPill" :class="`subagentStatusPill--${subagent.status}`" data-testid="subagent-status">
            {{ statusLabel }}
          </span>
        </span>
      </div>
      <div v-if="collapsedPreview" class="subagentVerdictPreview" data-testid="subagent-preview" :title="collapsedPreview">
        {{ collapsedPreview }}
      </div>
      <div class="subagentPreviewRow">
        <span v-if="!collapsedPreview" class="subagentPreviewText subagentPreviewText--muted">
          {{ isRunning ? "正在独立子会话中执行…" : "查看完整独立子会话记录" }}
        </span>
        <span v-if="stepCount > 0" class="subagentStepCountBadge" data-testid="subagent-step-count">{{ stepCount }} 步</span>
        <span class="subagentOpenCta" data-testid="subagent-open-cta">
          查看子会话
          <svg width="13" height="13" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M7 5l5 5-5 5" />
          </svg>
        </span>
      </div>
    </button>

    <!-- Legacy fallback for historical cards saved prior to childSessionId -->
    <template v-else>
      <button
        type="button"
        class="subagentCardHeader"
        :aria-expanded="legacyExpanded"
        data-testid="subagent-card-toggle"
        @click="toggleLegacyOuter"
      >
        <span class="subagentChevron" aria-hidden="true">
          <svg width="14" height="14" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <path :d="chevronPath(legacyExpanded)" />
          </svg>
        </span>
        <span
          class="subagentStatusDot"
          :class="`subagentStatusDot--${subagent.status}`"
          aria-hidden="true"
        ></span>
        <span class="subagentTitle" :title="displayTitle">{{ displayTitle }}</span>
        <span v-if="roleBadge" class="subagentRoleTag">{{ roleBadge }}</span>
        <span v-if="modelBadge" class="subagentModelBadge" :title="modelBadge">{{ modelBadge }}</span>
        <span class="subagentHeaderRight">
          <span v-if="durationLabel" class="subagentDuration" data-testid="subagent-duration">{{ durationLabel }}</span>
          <span class="subagentStatusPill" :class="`subagentStatusPill--${subagent.status}`" data-testid="subagent-status">
            {{ statusLabel }}
          </span>
        </span>
      </button>

      <div v-if="!legacyExpanded && (collapsedPreview || stepCount > 0)" class="subagentCollapsedPreview">
        <span v-if="collapsedPreview" class="subagentPreviewText" :title="collapsedPreview">{{ collapsedPreview }}</span>
        <span v-if="stepCount > 0" class="subagentStepCountBadge" data-testid="subagent-step-count">{{ stepCount }} 步</span>
      </div>

      <div v-if="legacyExpanded" class="subagentCardBody" data-testid="subagent-card-body">
        <div v-if="promptText" class="subagentSection" data-testid="subagent-prompt-section">
          <button
            type="button"
            class="subagentSectionHeader"
            :aria-expanded="legacyPromptExpanded"
            data-testid="subagent-prompt-toggle"
            @click="legacyPromptExpanded = !legacyPromptExpanded"
          >
            <span class="subagentStepChevron" aria-hidden="true">
              <svg width="12" height="12" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <path :d="chevronPath(legacyPromptExpanded)" />
              </svg>
            </span>
            <span class="subagentSectionTitle">任务指令</span>
          </button>

          <div v-if="legacyPromptExpanded" class="subagentSectionBody" data-testid="subagent-prompt-body">
            <pre class="subagentPromptPre">{{ promptText }}</pre>
          </div>
        </div>

        <div v-if="steps.length > 0" class="subagentStepList" data-testid="subagent-step-list">
          <div
            v-for="step in steps"
            :key="step.id"
            class="subagentStepCard"
            :class="[`subagentStepCard--${step.status}`, { 'subagentStepCard--expandable': stepHasBody(step) }]"
            :data-step-id="step.id"
            data-testid="subagent-step"
          >
            <button
              type="button"
              class="subagentStepHeader"
              :disabled="!stepHasBody(step)"
              :aria-expanded="stepHasBody(step) ? isStepExpanded(step.id) : undefined"
              :data-testid="`subagent-step-toggle-${step.id}`"
              @click="toggleStep(step)"
            >
              <span class="subagentStepChevron" :class="{ 'subagentStepChevron--placeholder': !stepHasBody(step) }" aria-hidden="true">
                <svg v-if="stepHasBody(step)" width="12" height="12" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                  <path :d="chevronPath(isStepExpanded(step.id))" />
                </svg>
              </span>
              <span class="subagentStepKind">{{ stepKindLabel(step.kind) }}</span>
              <span class="subagentStepTitle" :title="step.title">{{ step.title }}</span>
              <span class="subagentStepRight">
                <span v-if="stepDurationLabel(step)" class="subagentStepDuration">{{ stepDurationLabel(step) }}</span>
                <span v-if="step.status === 'running'" class="subagentStepBadge subagentStepBadge--running">running</span>
                <span
                  v-else-if="typeof step.exitCode === 'number'"
                  class="subagentStepBadge"
                  :class="step.exitCode === 0 ? 'subagentStepBadge--ok' : 'subagentStepBadge--failed'"
                >
                  exit {{ step.exitCode }}
                </span>
                <span v-else class="subagentStepBadge" :class="step.status === 'failed' ? 'subagentStepBadge--failed' : 'subagentStepBadge--ok'">
                  {{ step.status === "failed" ? "failed" : "done" }}
                </span>
              </span>
            </button>

            <div
              v-if="stepHasBody(step) && isStepExpanded(step.id)"
              class="subagentStepBody"
              :data-testid="`subagent-step-body-${step.id}`"
            >
              <div v-if="step.detail" class="subagentStepDetail">{{ step.detail }}</div>
              <pre v-if="step.output" class="subagentStepOutput">{{ step.output }}</pre>
            </div>
          </div>
        </div>

        <div v-if="hasOutputSection" class="subagentSection" data-testid="subagent-output-section">
          <button
            type="button"
            class="subagentSectionHeader"
            :aria-expanded="legacyOutputExpanded"
            data-testid="subagent-output-toggle"
            @click="legacyOutputExpanded = !legacyOutputExpanded"
          >
            <span class="subagentStepChevron" aria-hidden="true">
              <svg width="12" height="12" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <path :d="chevronPath(legacyOutputExpanded)" />
              </svg>
            </span>
            <span class="subagentSectionTitle">返回结果</span>
          </button>

          <div v-if="legacyOutputExpanded" class="subagentSectionBody" data-testid="subagent-output-body">
            <MarkdownContent :content="outputContent" />
          </div>
        </div>
      </div>
    </template>
  </section>
</template>

<style scoped>
.subagentCard {
  width: 100%;
  max-width: 100%;
  border-radius: 12px;
  border: 1px solid var(--github-border);
  background: var(--surface-translucent);
  overflow: hidden;
  box-sizing: border-box;
  transition: border-color 140ms ease, box-shadow 140ms ease, background-color 140ms ease;
}

.subagentCard--clickable:hover {
  border-color: var(--accent-border-soft);
  box-shadow: var(--shadow-sm);
}

.subagentCard--running {
  border-color: var(--accent-border-soft);
}

.subagentCard--completed {
  border-color: var(--success-border-soft);
}

.subagentCard--failed {
  border-color: var(--danger-border-soft);
}

.subagentCard--cancelled {
  border-color: var(--border-strong);
}

.subagentCardTrigger {
  width: 100%;
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 10px 12px;
  border: 0;
  background: transparent;
  color: var(--text-strong);
  font: inherit;
  font-size: 13px;
  text-align: left;
  cursor: pointer;
  min-width: 0;
}

.subagentCardTrigger:hover {
  background: var(--hover-subtle);
}

.subagentCardTrigger:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}

.subagentCardHeaderRow {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}

.subagentPreviewRow {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 12px;
  color: var(--muted);
  min-width: 0;
}

.subagentVerdictPreview {
  width: 100%;
  padding-left: 15px;
  box-sizing: border-box;
  font-size: 12.5px;
  line-height: 1.48;
  color: var(--text-secondary);
  white-space: pre-line;
  display: -webkit-box;
  -webkit-line-clamp: 3;
  -webkit-box-orient: vertical;
  overflow: hidden;
  word-break: break-word;
}

.subagentStatusDot {
  width: 7px;
  height: 7px;
  border-radius: 999px;
  flex: 0 0 auto;
  background: var(--muted);
}

.subagentStatusDot--running {
  background: var(--accent);
  animation: subagentPulse 1.5s ease-in-out infinite;
}

.subagentStatusDot--completed {
  background: var(--success);
}

.subagentStatusDot--failed {
  background: var(--danger);
}

.subagentStatusDot--cancelled {
  background: var(--muted);
}

.subagentPreviewText--muted {
  color: var(--muted-2);
}

.subagentMetaPill {
  flex: 0 0 auto;
  font-size: 10.5px;
  font-weight: 600;
  color: var(--text-secondary);
  background: var(--surface-muted);
  border: 1px solid var(--border-subtle);
  border-radius: 999px;
  padding: 1px 7px;
  white-space: nowrap;
}

.subagentOpenCta {
  flex: 0 0 auto;
  margin-left: auto;
  display: inline-flex;
  align-items: center;
  gap: 2px;
  font-size: 12px;
  font-weight: 600;
  color: var(--accent);
  white-space: nowrap;
}

.subagentCardHeader {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 10px 12px;
  border: 0;
  background: transparent;
  color: var(--text-strong);
  font: inherit;
  font-size: 13px;
  text-align: left;
  cursor: pointer;
  min-width: 0;
}

.subagentCardHeader:hover {
  background: var(--hover-subtle);
}

.subagentChevron {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: var(--muted);
  flex: 0 0 auto;
}

.subagentPulseDot {
  width: 7px;
  height: 7px;
  border-radius: 999px;
  background: var(--accent);
  flex: 0 0 auto;
  animation: subagentPulse 1.5s ease-in-out infinite;
}

@keyframes subagentPulse {
  0%, 100% { opacity: 0.35; transform: scale(0.85); }
  50% { opacity: 1; transform: scale(1); }
}

.subagentRoleTag {
  flex: 0 0 auto;
  font-size: 11px;
  font-weight: 700;
  color: var(--text-secondary);
  background: var(--surface-muted);
  border: 1px solid var(--border-subtle);
  border-radius: 999px;
  padding: 1px 8px;
  white-space: nowrap;
}

.subagentTitle {
  flex: 1 1 auto;
  min-width: 0;
  font-weight: 650;
  color: var(--text-strong);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.subagentModelBadge {
  flex: 0 1 auto;
  max-width: 180px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 11px;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  color: var(--text-secondary);
  background: var(--surface-subtle);
  border: 1px solid var(--border-subtle);
  border-radius: 6px;
  padding: 1px 6px;
}

.subagentHeaderRight {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  flex: 0 0 auto;
  margin-left: auto;
}

.subagentDuration {
  font-size: 12px;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.subagentStatusPill {
  font-size: 11px;
  font-weight: 700;
  border-radius: 999px;
  padding: 2px 8px;
  white-space: nowrap;
}

.subagentStatusPill--running {
  background: var(--accent-soft);
  color: var(--github-accent);
}

.subagentStatusPill--completed {
  background: var(--success-bg-soft);
  color: var(--success-text);
}

.subagentStatusPill--failed {
  background: var(--danger-bg-muted);
  color: var(--danger-text);
}

.subagentStatusPill--cancelled {
  background: var(--neutral-badge-bg);
  color: var(--neutral-badge-fg);
}

.subagentCollapsedPreview {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 0 12px 9px 34px;
  font-size: 12px;
  color: var(--muted);
  min-width: 0;
}

.subagentPreviewText {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.subagentStepCountBadge {
  flex: 0 0 auto;
  font-size: 11px;
  color: var(--muted);
  background: var(--surface-muted);
  border-radius: 999px;
  padding: 1px 7px;
  white-space: nowrap;
}

.subagentCardBody {
  border-top: 1px solid var(--border);
  padding: 10px 12px 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
  background: var(--surface-subtle);
}

.subagentStepList {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.subagentStepCard {
  border: 1px solid var(--border-subtle);
  border-radius: 8px;
  background: var(--surface);
  overflow: hidden;
}

.subagentStepHeader {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 7px;
  padding: 7px 10px;
  border: 0;
  background: transparent;
  font: inherit;
  font-size: 12px;
  color: var(--text-strong);
  text-align: left;
  cursor: pointer;
  min-width: 0;
}

.subagentStepHeader:disabled {
  cursor: default;
}

.subagentStepCard--expandable .subagentStepHeader:hover {
  background: var(--hover-subtle);
}

.subagentStepChevron {
  width: 12px;
  height: 12px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: var(--muted);
  flex: 0 0 auto;
}

.subagentStepKind {
  flex: 0 0 auto;
  font-size: 10px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.03em;
  color: var(--text-secondary);
  background: var(--surface-muted);
  border-radius: 4px;
  padding: 1px 5px;
}

.subagentStepTitle {
  flex: 1 1 auto;
  min-width: 0;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
  color: var(--text-strong);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.subagentStepRight {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  flex: 0 0 auto;
  margin-left: auto;
}

.subagentStepDuration {
  font-size: 11px;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
}

.subagentStepBadge {
  font-size: 10px;
  font-weight: 700;
  border-radius: 4px;
  padding: 1px 6px;
  white-space: nowrap;
}

.subagentStepBadge--running {
  background: var(--accent-soft);
  color: var(--github-accent);
}

.subagentStepBadge--ok {
  background: var(--success-bg-soft);
  color: var(--success-text);
}

.subagentStepBadge--failed {
  background: var(--danger-bg-muted);
  color: var(--danger-text);
}

.subagentStepBody {
  border-top: 1px solid var(--border-subtle);
  padding: 8px 10px;
  background: var(--surface-subtle);
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.subagentStepDetail {
  font-size: 12px;
  color: var(--text-secondary);
  word-break: break-word;
}

.subagentStepOutput {
  margin: 0;
  padding: 8px 10px;
  border-radius: 6px;
  background: var(--terminal-bg);
  color: var(--terminal-fg);
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 11.5px;
  line-height: 1.45;
  max-height: 240px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-word;
}

.subagentSection {
  border: 1px solid var(--border-subtle);
  border-radius: 8px;
  background: var(--surface);
  overflow: hidden;
}

.subagentSectionHeader {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 7px;
  padding: 8px 10px;
  border: 0;
  background: transparent;
  font: inherit;
  font-size: 12px;
  font-weight: 650;
  color: var(--text-strong);
  text-align: left;
  cursor: pointer;
}

.subagentSectionHeader:hover {
  background: var(--hover-subtle);
}

.subagentSectionTitle {
  flex: 1 1 auto;
}

.subagentSectionBody {
  border-top: 1px solid var(--border-subtle);
  padding: 10px 12px;
  display: flex;
  flex-direction: column;
  gap: 8px;
  font-size: 13px;
}

.subagentPromptPre {
  margin: 0;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
  line-height: 1.5;
  color: var(--text-secondary);
  white-space: pre-wrap;
  word-break: break-word;
}

@media (max-width: 640px) {
  .subagentCardHeader,
  .subagentCardHeaderRow {
    flex-wrap: wrap;
    row-gap: 4px;
  }

  .subagentModelBadge {
    max-width: 140px;
  }
}
</style>
