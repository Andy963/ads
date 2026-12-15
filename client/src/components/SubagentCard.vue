<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import MarkdownContent from "./MarkdownContent.vue";
import ModelBrandIcon from "./ModelBrandIcon.vue";
import type { SubagentCardData, SubagentStep } from "../app/controllerTypes";
import { resolveModelBrand } from "../lib/modelBrand";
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

type RoleIconKind = "research" | "review" | "code" | "plan" | "default";

const roleIconKind = computed<RoleIconKind>(() => {
  const role = roleBadge.value.toLowerCase();
  if (!role) return "default";
  if (/(?:research|explore|search|audit|inspect|scout)/.test(role)) return "research";
  if (/(?:review|security|verify|guard)/.test(role)) return "review";
  if (/(?:code|dev|implement|build|fix|refactor|engineer)/.test(role)) return "code";
  if (/(?:plan|architect|design)/.test(role)) return "plan";
  return "default";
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

const modelBrand = computed(() =>
  resolveModelBrand({
    agentId: props.subagent.runtimeId,
    modelId: props.subagent.modelId,
  }),
);

const brandLabel = computed(() => {
  const runtime = String(props.subagent.runtimeId ?? "").trim();
  switch (modelBrand.value) {
    case "antigravity":
      return "Antigravity";
    case "openai":
      return runtime.toLowerCase().startsWith("codex") ? "Codex (OpenAI)" : "OpenAI";
    case "anthropic":
      return "Anthropic";
    case "google":
      return "Google";
    case "deepseek":
      return "DeepSeek";
    case "generic":
    default:
      return runtime || "Model";
  }
});

const modelDisplayText = computed(() => {
  const runtime = String(props.subagent.runtimeId ?? "").trim();
  const model = String(props.subagent.modelId ?? "").trim();
  const effort = String(props.subagent.reasoningEffort ?? "").trim();
  const parts: string[] = [];
  if (model) {
    if (
      modelBrand.value === "generic" &&
      runtime &&
      !model.toLowerCase().startsWith(`${runtime.toLowerCase()}:`)
    ) {
      parts.push(runtime);
    }
    parts.push(model);
  } else if (runtime) {
    parts.push(runtime);
  }
  if (effort && (!model || !model.toLowerCase().endsWith(`-${effort.toLowerCase()}`))) {
    parts.push(effort);
  }
  return parts.join(" · ");
});

const modelTooltip = computed(() => {
  const runtime = String(props.subagent.runtimeId ?? "").trim();
  const model = String(props.subagent.modelId ?? "").trim();
  const effort = String(props.subagent.reasoningEffort ?? "").trim();
  const parts: string[] = [];
  if (runtime && (!model || !model.toLowerCase().startsWith(`${runtime.toLowerCase()}:`))) {
    parts.push(runtime);
  }
  if (model) parts.push(model);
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

const hasMetadataRow = computed(() =>
  Boolean(
    roleBadge.value ||
    modelDisplayText.value ||
    props.subagent.readOnly ||
    stepCount.value > 0 ||
    durationLabel.value,
  ),
);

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
      .replace(/!?\[([^\]]+)\]\([^)]*\)/g, "$1")
      .replace(/`/g, "")
      .replace(/\*\*/g, "")
      .replace(/__/g, "")
      .trim();
    if (!cleaned) continue;
    lines.push(cleaned);
    if (lines.length >= 2) break;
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
    <button
      type="button"
      :class="hasChildThread ? 'subagentCardTrigger' : 'subagentCardHeader'"
      :data-testid="hasChildThread ? 'subagent-card-open' : 'subagent-card-toggle'"
      :aria-expanded="hasChildThread ? undefined : legacyExpanded"
      @click="hasChildThread ? openChildThread() : toggleLegacyOuter()"
    >
      <div class="subagentCardHeaderRow">
        <span class="subagentTitle" :title="displayTitle">{{ displayTitle }}</span>
        <span class="subagentHeaderRight">
          <span
            class="subagentStatusIcon"
            :class="`subagentStatusIcon--${subagent.status}`"
            role="img"
            :data-status="subagent.status"
            :title="statusLabel"
            :aria-label="statusLabel"
            data-testid="subagent-status"
          >
            <svg
              v-if="subagent.status === 'running'"
              class="subagentSpinnerSvg"
              width="15"
              height="15"
              viewBox="0 0 20 20"
              fill="none"
              aria-hidden="true"
            >
              <circle cx="10" cy="10" r="7" stroke="currentColor" stroke-width="2" stroke-opacity="0.24" />
              <path d="M10 3a7 7 0 0 1 7 7" stroke="currentColor" stroke-width="2" stroke-linecap="round" />
            </svg>
            <svg
              v-else-if="subagent.status === 'completed'"
              width="15"
              height="15"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <circle cx="10" cy="10" r="7.25" />
              <path d="M6.8 10.2l2.1 2.1 4.3-4.4" />
            </svg>
            <svg
              v-else-if="subagent.status === 'cancelled'"
              width="15"
              height="15"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              aria-hidden="true"
            >
              <circle cx="10" cy="10" r="7.25" />
              <path d="M6.75 10h6.5" />
            </svg>
            <svg
              v-else
              width="15"
              height="15"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <circle cx="10" cy="10" r="7.25" />
              <path d="M10 6.4v4.3" />
              <circle cx="10" cy="13.4" r="0.8" fill="currentColor" stroke="none" />
            </svg>
          </span>
          <span
            v-if="hasChildThread"
            class="subagentOpenChevron"
            data-testid="subagent-open-chevron"
            aria-hidden="true"
          >
            <svg width="14" height="14" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M7.5 5l5 5-5 5" />
            </svg>
          </span>
          <span v-else class="subagentChevron" aria-hidden="true">
            <svg width="14" height="14" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path :d="chevronPath(legacyExpanded)" />
            </svg>
          </span>
        </span>
      </div>

      <div v-if="hasMetadataRow" class="subagentMetaRow" data-testid="subagent-meta-row">
        <div class="subagentMetaLeft">
          <span
            v-if="roleBadge"
            class="subagentMetaIcon subagentRoleIcon"
            role="img"
            :data-role="roleIconKind"
            :title="roleBadge"
            :aria-label="roleBadge"
            data-testid="subagent-role-badge"
          >
            <svg
              v-if="roleIconKind === 'research'"
              width="13"
              height="13"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <circle cx="9" cy="9" r="5.25" />
              <path d="M13 13l3.75 3.75" />
            </svg>
            <svg
              v-else-if="roleIconKind === 'review'"
              width="13"
              height="13"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <path d="M10 2.75L4 5.25v4.5c0 3.75 2.55 6.8 6 7.5 3.45-.7 6-3.75 6-7.5v-4.5l-6-2.5Z" />
              <path d="M7.5 10.1l1.7 1.7 3.3-3.4" />
            </svg>
            <svg
              v-else-if="roleIconKind === 'code'"
              width="13"
              height="13"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <path d="M7 6.5L3.25 10 7 13.5" />
              <path d="M13 6.5L16.75 10 13 13.5" />
              <path d="M11.2 4.5l-2.4 11" />
            </svg>
            <svg
              v-else-if="roleIconKind === 'plan'"
              width="13"
              height="13"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <rect x="4" y="3.5" width="12" height="13" rx="2" />
              <path d="M7.25 7.5h5.5M7.25 10.5h5.5M7.25 13.5h3.5" />
            </svg>
            <svg
              v-else
              width="13"
              height="13"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <circle cx="10" cy="10" r="6.5" />
              <path d="M10 6.8v3.2l2.1 1.4" />
            </svg>
          </span>

          <span v-if="modelDisplayText" class="subagentModelGroup" :title="modelTooltip">
            <span
              class="subagentMetaIcon subagentBrandIcon"
              :data-brand="modelBrand"
              :title="brandLabel"
              :aria-label="brandLabel"
              role="img"
              data-testid="subagent-brand-icon"
            >
              <ModelBrandIcon :brand="modelBrand" :size="13" fallback="model" />
            </span>
            <span class="subagentModelText" data-testid="subagent-model">{{ modelDisplayText }}</span>
          </span>

          <span
            v-if="subagent.readOnly"
            class="subagentMetaIcon subagentReadonlyIcon"
            role="img"
            title="只读"
            aria-label="只读"
            data-testid="subagent-readonly-badge"
          >
            <svg
              width="12"
              height="12"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.8"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <rect x="4.5" y="9" width="11" height="8" rx="2" />
              <path d="M7 9V6.5a3 3 0 0 1 6 0V9" />
            </svg>
          </span>
        </div>

        <div v-if="stepCount > 0 || durationLabel" class="subagentMetaRight">
          <span v-if="stepCount > 0" class="subagentStepCount" data-testid="subagent-step-count">{{ stepCount }} 步</span>
          <span v-if="stepCount > 0 && durationLabel" class="subagentMetaSep" aria-hidden="true">·</span>
          <span v-if="durationLabel" class="subagentDuration" data-testid="subagent-duration">{{ durationLabel }}</span>
        </div>
      </div>

      <div
        v-if="(hasChildThread || !legacyExpanded) && collapsedPreview"
        class="subagentVerdictPreview"
        data-testid="subagent-preview"
        :title="collapsedPreview"
      >
        {{ collapsedPreview }}
      </div>
      <div
        v-else-if="hasChildThread && isRunning"
        class="subagentVerdictPreview subagentVerdictPreview--muted"
      >
        正在独立子会话中执行…
      </div>
    </button>

    <!-- Legacy fallback expandable body for historical cards saved prior to childSessionId -->
    <div v-if="!hasChildThread && legacyExpanded" class="subagentCardBody" data-testid="subagent-card-body">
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

.subagentCard--failed {
  border-color: var(--danger-border-soft);
}

.subagentCardTrigger,
.subagentCardHeader {
  width: 100%;
  display: flex;
  flex-direction: column;
  gap: 5px;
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

.subagentCardTrigger:hover,
.subagentCardHeader:hover {
  background: var(--hover-subtle);
}

.subagentCardTrigger:focus-visible,
.subagentCardHeader:focus-visible {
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

.subagentTitle {
  flex: 1 1 auto;
  min-width: 0;
  font-weight: 650;
  color: var(--text-strong);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.subagentHeaderRight {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  flex: 0 0 auto;
  margin-left: auto;
}

.subagentStatusIcon {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: 0 0 auto;
}

.subagentStatusIcon--running {
  color: var(--accent);
}

.subagentStatusIcon--completed {
  color: var(--success);
}

.subagentStatusIcon--failed {
  color: var(--danger);
}

.subagentStatusIcon--cancelled {
  color: var(--muted);
}

.subagentSpinnerSvg {
  animation: subagentSpin 0.9s linear infinite;
}

@keyframes subagentSpin {
  to {
    transform: rotate(360deg);
  }
}

.subagentOpenChevron,
.subagentChevron {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: var(--muted);
  flex: 0 0 auto;
}

.subagentMetaRow {
  width: 100%;
  display: flex;
  align-items: center;
  flex-wrap: nowrap;
  gap: 10px;
  min-width: 0;
  font-size: 12px;
  line-height: 1.35;
  color: var(--muted);
}

.subagentMetaLeft {
  display: inline-flex;
  align-items: center;
  flex-wrap: nowrap;
  gap: 6px;
  flex: 1 1 auto;
  min-width: 0;
}

.subagentMetaIcon {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: 0 0 auto;
  color: var(--muted);
}

.subagentModelGroup {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  min-width: 0;
}

.subagentModelText {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 11.5px;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  color: var(--text-secondary);
}

.subagentMetaRight {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  flex: 0 0 auto;
  margin-left: auto;
  white-space: nowrap;
  font-size: 12px;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
}

.subagentMetaSep {
  opacity: 0.65;
}

.subagentStepCount,
.subagentDuration {
  white-space: nowrap;
}

.subagentVerdictPreview {
  width: 100%;
  font-size: 12.5px;
  line-height: 1.48;
  color: var(--text-secondary);
  white-space: pre-line;
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
  word-break: break-word;
}

.subagentVerdictPreview--muted {
  color: var(--muted-2);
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
</style>
