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

// Level 1: Outer subagent card collapse state (collapsed by default for clean single-lane flow).
const expanded = ref(false);
// Level 2: Per-section & per-step collapse state.
const promptExpanded = ref(false);
const expandedStepIds = ref<Set<string>>(new Set());
const outputExpanded = ref(false);

const nowMs = ref(Date.now());
let timer: ReturnType<typeof setInterval> | null = null;

const isRunning = computed(() => props.subagent.status === "running");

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
      outputExpanded.value = true;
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

const roleBadge = computed(() => {
  const role = String(props.subagent.role ?? "").trim();
  if (!role || role.toLowerCase() === "subagent") return "Subagent";
  const label = role.charAt(0).toUpperCase() + role.slice(1);
  return `Subagent · ${label}`;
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
    typeof props.subagent.elapsedMs === "number" &&
    Number.isFinite(props.subagent.elapsedMs) &&
    props.subagent.elapsedMs >= 0
  ) {
    return formatWorkDuration(props.subagent.elapsedMs);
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
  if (runtime && model && !model.startsWith(`${runtime}:`)) {
    return `${runtime} · ${model}`;
  }
  return model || runtime || "";
});

const steps = computed<SubagentStep[]>(() => (Array.isArray(props.subagent.steps) ? props.subagent.steps : []));

const promptText = computed(() => String(props.subagent.prompt ?? "").trim());

const outputContent = computed(() => {
  const output = String(props.subagent.output ?? "").trim();
  if (output) return output;
  return String(props.subagent.summary ?? "").trim();
});

const collapsedPreview = computed(() => {
  const summary = String(props.subagent.summary ?? "").trim();
  if (summary) return summary;
  const output = String(props.subagent.output ?? "").trim();
  if (output) return output.split("\n")[0]?.trim() ?? "";
  if (promptText.value) return promptText.value.split("\n")[0]?.trim() ?? "";
  return "";
});

const hasOutputSection = computed(() => {
  if (isRunning.value) return false;
  return Boolean(outputContent.value);
});

function toggleOuter(): void {
  expanded.value = !expanded.value;
}

function stepHasBody(step: SubagentStep): boolean {
  return Boolean(String(step.detail ?? "").trim() || String(step.output ?? "").trim());
}

function isStepExpanded(stepId: string): boolean {
  return expandedStepIds.value.has(stepId);
}

function toggleStep(step: SubagentStep): void {
  if (!stepHasBody(step)) return;
  const next = new Set(expandedStepIds.value);
  if (next.has(step.id)) next.delete(step.id);
  else next.add(step.id);
  expandedStepIds.value = next;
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
    :class="[`subagentCard--${subagent.status}`, { 'subagentCard--expanded': expanded }]"
    :data-subagent-id="subagent.id"
    :data-status="subagent.status"
    data-testid="subagent-card"
  >
    <!-- Level 1: Outer collapsible card header -->
    <button
      type="button"
      class="subagentCardHeader"
      :aria-expanded="expanded"
      data-testid="subagent-card-toggle"
      @click="toggleOuter"
    >
      <span class="subagentChevron" aria-hidden="true">
        <svg width="14" height="14" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
          <path :d="chevronPath(expanded)" />
        </svg>
      </span>
      <span v-if="isRunning" class="subagentPulseDot" aria-hidden="true"></span>
      <span class="subagentRoleTag">{{ roleBadge }}</span>
      <span class="subagentTitle" :title="subagent.title">{{ subagent.title }}</span>
      <span v-if="modelBadge" class="subagentModelBadge" :title="modelBadge">{{ modelBadge }}</span>
      <span class="subagentHeaderRight">
        <span v-if="durationLabel" class="subagentDuration" data-testid="subagent-duration">{{ durationLabel }}</span>
        <span class="subagentStatusPill" :class="`subagentStatusPill--${subagent.status}`" data-testid="subagent-status">
          {{ statusLabel }}
        </span>
      </span>
    </button>

    <!-- Collapsed 1-line summary bar -->
    <div v-if="!expanded && (collapsedPreview || steps.length > 0)" class="subagentCollapsedPreview">
      <span v-if="collapsedPreview" class="subagentPreviewText" :title="collapsedPreview">{{ collapsedPreview }}</span>
      <span v-if="steps.length > 0" class="subagentStepCountBadge">{{ steps.length }} 步</span>
    </div>

    <!-- Level 1 expanded body containing Level 2 collapsible items -->
    <div v-if="expanded" class="subagentCardBody" data-testid="subagent-card-body">
      <!-- Level 2: Collapsible Prompt / Task section -->
      <div v-if="promptText" class="subagentSection" data-testid="subagent-prompt-section">
        <button
          type="button"
          class="subagentSectionHeader"
          :aria-expanded="promptExpanded"
          data-testid="subagent-prompt-toggle"
          @click="promptExpanded = !promptExpanded"
        >
          <span class="subagentStepChevron" aria-hidden="true">
            <svg width="12" height="12" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path :d="chevronPath(promptExpanded)" />
            </svg>
          </span>
          <span class="subagentSectionTitle">任务指令</span>
        </button>

        <div v-if="promptExpanded" class="subagentSectionBody" data-testid="subagent-prompt-body">
          <pre class="subagentPromptPre">{{ promptText }}</pre>
        </div>
      </div>

      <!-- Level 2: Nested collapsible tool/execution step rows -->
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

      <!-- Level 2: Collapsible Output / Result section -->
      <div v-if="hasOutputSection" class="subagentSection" data-testid="subagent-output-section">
        <button
          type="button"
          class="subagentSectionHeader"
          :aria-expanded="outputExpanded"
          data-testid="subagent-output-toggle"
          @click="outputExpanded = !outputExpanded"
        >
          <span class="subagentStepChevron" aria-hidden="true">
            <svg width="12" height="12" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path :d="chevronPath(outputExpanded)" />
            </svg>
          </span>
          <span class="subagentSectionTitle">返回结果</span>
        </button>

        <div v-if="outputExpanded" class="subagentSectionBody" data-testid="subagent-output-body">
          <MarkdownContent :content="outputContent" />
        </div>
      </div>
    </div>
  </section>
</template>

<style scoped>
.subagentCard {
  width: 100%;
  max-width: 100%;
  border-radius: 12px;
  border: 1px solid var(--github-border, #d0d7de);
  background: rgba(255, 255, 255, 0.96);
  overflow: hidden;
  box-sizing: border-box;
}

.subagentCard--running {
  border-color: rgba(9, 105, 218, 0.35);
}

.subagentCard--completed {
  border-color: rgba(26, 127, 55, 0.32);
}

.subagentCard--failed {
  border-color: rgba(207, 34, 46, 0.34);
}

.subagentCard--cancelled {
  border-color: rgba(100, 116, 139, 0.34);
}

.subagentCardHeader {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 10px 12px;
  border: 0;
  background: transparent;
  color: #0f172a;
  font: inherit;
  font-size: 13px;
  text-align: left;
  cursor: pointer;
  min-width: 0;
}

.subagentCardHeader:hover {
  background: rgba(15, 23, 42, 0.025);
}

.subagentChevron {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: #64748b;
  flex: 0 0 auto;
}

.subagentPulseDot {
  width: 7px;
  height: 7px;
  border-radius: 999px;
  background: var(--accent, #0969da);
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
  color: #334155;
  background: #f1f5f9;
  border: 1px solid #e2e8f0;
  border-radius: 999px;
  padding: 1px 8px;
  white-space: nowrap;
}

.subagentTitle {
  flex: 1 1 auto;
  min-width: 0;
  font-weight: 650;
  color: #0f172a;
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
  color: #475569;
  background: #f8fafc;
  border: 1px solid #e2e8f0;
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
  color: #64748b;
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
  background: rgba(9, 105, 218, 0.12);
  color: #0969da;
}

.subagentStatusPill--completed {
  background: rgba(26, 127, 55, 0.12);
  color: #1a7f37;
}

.subagentStatusPill--failed {
  background: rgba(207, 34, 46, 0.12);
  color: #cf222e;
}

.subagentStatusPill--cancelled {
  background: rgba(100, 116, 139, 0.14);
  color: #475569;
}

.subagentCollapsedPreview {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 0 12px 9px 34px;
  font-size: 12px;
  color: #64748b;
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
  color: #64748b;
  background: #f1f5f9;
  border-radius: 999px;
  padding: 1px 7px;
  white-space: nowrap;
}

.subagentCardBody {
  border-top: 1px solid rgba(148, 163, 184, 0.22);
  padding: 10px 12px 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
  background: rgba(248, 250, 252, 0.65);
}

.subagentStepList {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.subagentStepCard {
  border: 1px solid #e2e8f0;
  border-radius: 8px;
  background: #ffffff;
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
  color: #0f172a;
  text-align: left;
  cursor: pointer;
  min-width: 0;
}

.subagentStepHeader:disabled {
  cursor: default;
}

.subagentStepCard--expandable .subagentStepHeader:hover {
  background: rgba(15, 23, 42, 0.025);
}

.subagentStepChevron {
  width: 12px;
  height: 12px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: #64748b;
  flex: 0 0 auto;
}

.subagentStepKind {
  flex: 0 0 auto;
  font-size: 10px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.03em;
  color: #475569;
  background: #f1f5f9;
  border-radius: 4px;
  padding: 1px 5px;
}

.subagentStepTitle {
  flex: 1 1 auto;
  min-width: 0;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
  color: #0f172a;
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
  color: #64748b;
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
  background: rgba(9, 105, 218, 0.12);
  color: #0969da;
}

.subagentStepBadge--ok {
  background: rgba(26, 127, 55, 0.12);
  color: #1a7f37;
}

.subagentStepBadge--failed {
  background: rgba(207, 34, 46, 0.12);
  color: #cf222e;
}

.subagentStepBody {
  border-top: 1px solid #f1f5f9;
  padding: 8px 10px;
  background: #f8fafc;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.subagentStepDetail {
  font-size: 12px;
  color: #475569;
  word-break: break-word;
}

.subagentStepOutput {
  margin: 0;
  padding: 8px 10px;
  border-radius: 6px;
  background: #0f172a;
  color: #e2e8f0;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 11.5px;
  line-height: 1.45;
  max-height: 240px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-word;
}

.subagentSection {
  border: 1px solid #e2e8f0;
  border-radius: 8px;
  background: #ffffff;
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
  color: #0f172a;
  text-align: left;
  cursor: pointer;
}

.subagentSectionHeader:hover {
  background: rgba(15, 23, 42, 0.025);
}

.subagentSectionTitle {
  flex: 1 1 auto;
}

.subagentSectionBody {
  border-top: 1px solid #f1f5f9;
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
  color: #334155;
  white-space: pre-wrap;
  word-break: break-word;
}

@media (max-width: 640px) {
  .subagentCardHeader {
    flex-wrap: wrap;
    row-gap: 4px;
  }

  .subagentModelBadge {
    max-width: 140px;
  }
}
</style>
