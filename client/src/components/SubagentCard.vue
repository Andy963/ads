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

// Level 1: Outer subagent card collapse state (collapsed by default for clean single-lane flow,
// auto-toggleable at any time).
const expanded = ref(false);
// Level 2: Per-step collapse state + Verdict/Findings section collapse state.
const expandedStepIds = ref<Set<string>>(new Set());
const verdictExpanded = ref(false);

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
  () => [props.subagent.status, props.subagent.defects?.length ?? 0] as const,
  ([status, defectCount]) => {
    if (status === "reject" && defectCount > 0) {
      verdictExpanded.value = true;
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

const roleLabel = computed(() => {
  const role = String(props.subagent.role ?? "").trim();
  if (!role) return "Subagent";
  return role.charAt(0).toUpperCase() + role.slice(1);
});

const statusLabel = computed(() => {
  switch (props.subagent.status) {
    case "running":
      return "Running";
    case "pass":
      return "PASS";
    case "reject": {
      const count = props.subagent.defects?.length ?? 0;
      return count > 0 ? `REJECT · ${count}` : "REJECT";
    }
    case "incomplete":
      return "INCOMPLETE";
    case "cancelled":
      return "Cancelled";
    case "failed":
    default:
      return "Failed";
  }
});

const durationLabel = computed(() => {
  if (typeof props.subagent.elapsedMs === "number" && Number.isFinite(props.subagent.elapsedMs) && props.subagent.elapsedMs >= 0) {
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
const defects = computed(() => (Array.isArray(props.subagent.defects) ? props.subagent.defects : []));

const hasVerdictSection = computed(() => {
  if (isRunning.value) return false;
  return Boolean(String(props.subagent.summary ?? "").trim()) || defects.value.length > 0;
});

const safePrUrl = computed(() => {
  const url = String(props.subagent.target?.prUrl ?? "").trim();
  return /^https?:\/\//i.test(url) ? url : "";
});

const safeIssueUrl = computed(() => {
  const url = String(props.subagent.target?.issueUrl ?? "").trim();
  return /^https?:\/\//i.test(url) ? url : "";
});

function shortSha(sha: string | undefined): string {
  return String(sha ?? "").trim().slice(0, 10);
}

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
  switch (kind) {
    case "target":
      return "Target";
    case "inspection":
      return "Inspect";
    case "verification":
      return "Verify";
    case "command":
      return "Cmd";
    case "publish":
      return "Issue";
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
      <span class="subagentRoleTag">Subagent · {{ roleLabel }}</span>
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
    <div v-if="!expanded && (subagent.summary || steps.length > 0)" class="subagentCollapsedPreview">
      <span v-if="subagent.summary" class="subagentPreviewText" :title="subagent.summary">{{ subagent.summary }}</span>
      <span v-if="steps.length > 0" class="subagentStepCountBadge">{{ steps.length }} 步</span>
    </div>

    <!-- Level 1 expanded body containing Level 2 collapsible items -->
    <div v-if="expanded" class="subagentCardBody" data-testid="subagent-card-body">
      <!-- Target metadata strip -->
      <div v-if="subagent.target" class="subagentMetaRow">
        <a
          v-if="subagent.target.prNumber && safePrUrl"
          :href="safePrUrl"
          target="_blank"
          rel="noopener noreferrer"
          class="subagentMetaLink"
        >PR #{{ subagent.target.prNumber }}</a>
        <span v-else-if="subagent.target.prNumber" class="subagentMetaChip">PR #{{ subagent.target.prNumber }}</span>

        <a
          v-if="subagent.target.issueId && safeIssueUrl"
          :href="safeIssueUrl"
          target="_blank"
          rel="noopener noreferrer"
          class="subagentMetaLink"
        >Issue #{{ subagent.target.issueId }}</a>
        <span v-else-if="subagent.target.issueId" class="subagentMetaChip">Issue #{{ subagent.target.issueId }}</span>

        <span v-if="subagent.target.branch" class="subagentMetaChip subagentMetaChip--mono">{{ subagent.target.branch }}</span>
        <span v-if="subagent.target.baseSha && subagent.target.headSha" class="subagentMetaChip subagentMetaChip--mono">
          {{ shortSha(subagent.target.baseSha) }}..{{ shortSha(subagent.target.headSha) }}
        </span>
        <span v-if="subagent.issueCommentPublished === true" class="subagentMetaChip subagentMetaChip--ok">
          Issue 评论已发布
        </span>
        <span v-else-if="subagent.issueCommentPublished === false" class="subagentMetaChip subagentMetaChip--warn" :title="subagent.issueCommentError">
          Issue 评论失败
        </span>
      </div>

      <!-- Level 2: Nested collapsible execution/verification step rows -->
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
              <span v-else-if="typeof step.exitCode === 'number'" class="subagentStepBadge" :class="step.exitCode === 0 ? 'subagentStepBadge--ok' : 'subagentStepBadge--failed'">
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

      <!-- Level 2: Collapsible Verdict & Findings section -->
      <div v-if="hasVerdictSection" class="subagentVerdictSection" data-testid="subagent-verdict-section">
        <button
          type="button"
          class="subagentSectionHeader"
          :aria-expanded="verdictExpanded"
          data-testid="subagent-verdict-toggle"
          @click="verdictExpanded = !verdictExpanded"
        >
          <span class="subagentStepChevron" aria-hidden="true">
            <svg width="12" height="12" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path :d="chevronPath(verdictExpanded)" />
            </svg>
          </span>
          <span class="subagentSectionTitle">审查结论</span>
          <span v-if="defects.length > 0" class="subagentDefectCount">{{ defects.length }} 项问题</span>
        </button>

        <div v-if="verdictExpanded" class="subagentVerdictBody" data-testid="subagent-verdict-body">
          <div v-if="subagent.summary" class="subagentVerdictSummary">
            <MarkdownContent :content="subagent.summary" />
          </div>
          <div v-if="defects.length > 0" class="subagentDefectList">
            <div v-for="(defect, idx) in defects" :key="idx" class="subagentDefectItem">
              <div class="subagentDefectHeader">
                <span class="subagentDefectSeverity" :class="`subagentDefectSeverity--${defect.severity}`">
                  {{ defect.severity }}
                </span>
                <span class="subagentDefectLocation">
                  {{ defect.file }}<template v-if="defect.line != null">:{{ defect.line }}</template>
                </span>
              </div>
              <div class="subagentDefectDesc">{{ defect.description }}</div>
            </div>
          </div>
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

.subagentCard--pass {
  border-color: rgba(26, 127, 55, 0.32);
}

.subagentCard--reject {
  border-color: rgba(207, 34, 46, 0.34);
}

.subagentCard--incomplete,
.subagentCard--failed {
  border-color: rgba(191, 135, 0, 0.36);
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

.subagentStatusPill--pass {
  background: rgba(26, 127, 55, 0.12);
  color: #1a7f37;
}

.subagentStatusPill--reject {
  background: rgba(207, 34, 46, 0.12);
  color: #cf222e;
}

.subagentStatusPill--incomplete,
.subagentStatusPill--failed {
  background: rgba(191, 135, 0, 0.14);
  color: #9a6700;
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

.subagentMetaRow {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  font-size: 12px;
}

.subagentMetaLink {
  font-weight: 600;
  color: var(--accent, #0969da);
  text-decoration: none;
  background: rgba(9, 105, 218, 0.08);
  border-radius: 6px;
  padding: 2px 7px;
}

.subagentMetaLink:hover {
  text-decoration: underline;
}

.subagentMetaChip {
  color: #475569;
  background: #ffffff;
  border: 1px solid #e2e8f0;
  border-radius: 6px;
  padding: 2px 7px;
}

.subagentMetaChip--mono {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 11px;
}

.subagentMetaChip--ok {
  color: #1a7f37;
  border-color: rgba(26, 127, 55, 0.25);
  background: rgba(26, 127, 55, 0.06);
}

.subagentMetaChip--warn {
  color: #9a6700;
  border-color: rgba(191, 135, 0, 0.28);
  background: rgba(191, 135, 0, 0.08);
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

.subagentVerdictSection {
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

.subagentDefectCount {
  font-size: 11px;
  font-weight: 700;
  color: #cf222e;
  background: rgba(207, 34, 46, 0.1);
  border-radius: 999px;
  padding: 1px 7px;
}

.subagentVerdictBody {
  border-top: 1px solid #f1f5f9;
  padding: 10px 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
  font-size: 13px;
}

.subagentDefectList {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.subagentDefectItem {
  border: 1px solid #e2e8f0;
  border-radius: 8px;
  padding: 8px 10px;
  background: #f8fafc;
}

.subagentDefectHeader {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 4px;
  flex-wrap: wrap;
}

.subagentDefectSeverity {
  font-size: 10px;
  font-weight: 700;
  text-transform: uppercase;
  border-radius: 4px;
  padding: 1px 6px;
}

.subagentDefectSeverity--blocker {
  background: rgba(207, 34, 46, 0.14);
  color: #cf222e;
}

.subagentDefectSeverity--warning {
  background: rgba(191, 135, 0, 0.14);
  color: #9a6700;
}

.subagentDefectLocation {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
  font-weight: 600;
  color: #0f172a;
  word-break: break-all;
}

.subagentDefectDesc {
  font-size: 12.5px;
  color: #334155;
  line-height: 1.5;
  white-space: pre-wrap;
}

@media (max-width: 640px) {
  .subagentModelBadge {
    display: none;
  }
}
</style>
