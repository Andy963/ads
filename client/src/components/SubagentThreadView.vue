<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import MainChat from "./MainChat.vue";
import type { ChatItem, SubagentCardData } from "../app/controllerTypes";
import { formatWorkDuration } from "../lib/workDuration";

const props = withDefaults(
  defineProps<{
    subagent: SubagentCardData;
    messages: ChatItem[];
    loading?: boolean;
    loadError?: string | null;
    connected?: boolean;
    busy?: boolean;
    serverClockOffsetMs?: number;
    workspaceRoot?: string | null;
  }>(),
  {
    loading: false,
    loadError: null,
    connected: false,
    busy: false,
    serverClockOffsetMs: 0,
    workspaceRoot: null,
  },
);

const emit = defineEmits<{
  (e: "back"): void;
  (e: "reload"): void;
}>();

const nowMs = ref(Date.now());
let timer: ReturnType<typeof setInterval> | null = null;

const isRunning = computed(() => props.busy || props.subagent.status === "running");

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

const roleLabel = computed(() => {
  const role = String(props.subagent.role ?? "").trim();
  if (!role || role.toLowerCase() === "subagent") return "";
  if (normalizeCompareLabel(role) === normalizeCompareLabel(displayTitle.value)) {
    return "";
  }
  return role.charAt(0).toUpperCase() + role.slice(1);
});

const statusLabel = computed(() => {
  if (isRunning.value) return "Running";
  switch (props.subagent.status) {
    case "completed":
      return "Done";
    case "cancelled":
      return "Cancelled";
    case "failed":
    default:
      return "Failed";
  }
});

const effectiveStatus = computed(() => (isRunning.value ? "running" : props.subagent.status));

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
</script>

<template>
  <div class="subagentThread" data-testid="subagent-thread-view">
    <header class="subagentThreadHeader" data-testid="subagent-thread-header">
      <button
        type="button"
        class="subagentBackBtn"
        data-testid="subagent-back-button"
        @click="emit('back')"
      >
        <svg width="15" height="15" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M12.5 5L7.5 10l5 5" />
        </svg>
        <span>返回 Acopilot</span>
      </button>

      <div class="subagentBreadcrumb">
        <span class="subagentBreadcrumbSep" aria-hidden="true">/</span>
        <span v-if="roleLabel" class="subagentRoleBadge" data-testid="subagent-thread-role">{{ roleLabel }}</span>
        <span class="subagentThreadTitle" :title="displayTitle">{{ displayTitle }}</span>
      </div>

      <div class="subagentHeaderBadges">
        <span v-if="modelBadge" class="subagentHeaderModel" :title="modelBadge">{{ modelBadge }}</span>
        <span
          v-if="subagent.readOnly"
          class="subagentHeaderPill"
          title="子代理以只读工具沙箱模式运行"
          data-testid="subagent-thread-readonly"
        >只读沙箱</span>
        <span v-if="durationLabel" class="subagentHeaderDuration" data-testid="subagent-thread-duration">{{ durationLabel }}</span>
        <span
          class="subagentHeaderStatus"
          :class="`subagentHeaderStatus--${effectiveStatus}`"
          data-testid="subagent-thread-status"
        >
          <span v-if="isRunning" class="subagentHeaderPulse" aria-hidden="true"></span>
          {{ statusLabel }}
        </span>
      </div>
    </header>

    <div v-if="loadError" class="subagentBanner subagentBanner--error" data-testid="subagent-load-error">
      <span>加载子会话失败：{{ loadError }}</span>
      <button type="button" class="subagentRetryBtn" data-testid="subagent-reload-button" @click="emit('reload')">
        重试
      </button>
    </div>

    <div class="subagentThreadBody">
      <div v-if="loading && messages.length === 0" class="subagentLoadingState" data-testid="subagent-loading">
        正在加载独立子会话记录…
      </div>
      <MainChat
        v-else
        class="chatHost chatHost--subagent"
        :messages="messages"
        :server-clock-offset-ms="serverClockOffsetMs"
        :queued-prompts="[]"
        :pending-images="[]"
        :connected="connected"
        :busy="isRunning"
        :read-only="true"
        :subagent-view="true"
        :workspace-root="workspaceRoot"
        :transcript-scope-key="`subagent:${subagent.childSessionId || subagent.id}`"
      />
    </div>

    <footer class="subagentReadonlyFooter" data-testid="subagent-readonly-footer">
      <span class="subagentFooterDot" :class="{ 'subagentFooterDot--live': isRunning }" aria-hidden="true"></span>
      <span>
        {{ isRunning ? "独立隔离上下文子会话运行中（只读审计视图，返回父会话不影响运行）" : "独立隔离上下文子会话（只读审计视图）" }}
      </span>
    </footer>
  </div>
</template>

<style scoped>
.subagentThread {
  display: flex;
  flex-direction: column;
  flex: 1 1 auto;
  min-height: 0;
  min-width: 0;
  width: 100%;
  height: 100%;
  background: var(--bg, #ffffff);
}

.subagentThreadHeader {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 10px 14px;
  border-bottom: 1px solid var(--border, #e2e8f0);
  background: rgba(248, 250, 252, 0.92);
  flex: 0 0 auto;
  min-width: 0;
  flex-wrap: wrap;
}

.subagentBackBtn {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 5px 10px;
  border-radius: 8px;
  border: 1px solid var(--border, #cbd5e1);
  background: #ffffff;
  color: #0f172a;
  font: inherit;
  font-size: 12.5px;
  font-weight: 600;
  cursor: pointer;
  flex: 0 0 auto;
  transition: background-color 120ms ease, border-color 120ms ease;
}

.subagentBackBtn:hover {
  background: #f1f5f9;
  border-color: #94a3b8;
}

.subagentBreadcrumb {
  display: flex;
  align-items: center;
  gap: 7px;
  min-width: 0;
  flex: 1 1 180px;
}

.subagentBreadcrumbSep {
  color: #94a3b8;
  flex: 0 0 auto;
}

.subagentRoleBadge {
  flex: 0 0 auto;
  font-size: 11px;
  font-weight: 700;
  color: #334155;
  background: #e2e8f0;
  border-radius: 999px;
  padding: 2px 8px;
  white-space: nowrap;
}

.subagentThreadTitle {
  font-size: 13.5px;
  font-weight: 650;
  color: #0f172a;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  min-width: 0;
}

.subagentHeaderBadges {
  display: flex;
  align-items: center;
  gap: 7px;
  flex: 0 0 auto;
  margin-left: auto;
  flex-wrap: wrap;
}

.subagentHeaderModel {
  font-size: 11px;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  color: #475569;
  background: #ffffff;
  border: 1px solid #e2e8f0;
  border-radius: 6px;
  padding: 2px 6px;
  max-width: 180px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.subagentHeaderPill {
  font-size: 11px;
  font-weight: 600;
  color: #475569;
  background: #f1f5f9;
  border: 1px solid #e2e8f0;
  border-radius: 999px;
  padding: 1px 8px;
  white-space: nowrap;
}

.subagentHeaderPill--snapshot {
  color: #9a3412;
  background: rgba(245, 158, 11, 0.14);
  border-color: rgba(245, 158, 11, 0.34);
}

.subagentHeaderDuration {
  font-size: 12px;
  color: #64748b;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.subagentHeaderStatus {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: 11px;
  font-weight: 700;
  border-radius: 999px;
  padding: 2px 9px;
  white-space: nowrap;
}

.subagentHeaderStatus--running {
  background: rgba(9, 105, 218, 0.12);
  color: #0969da;
}

.subagentHeaderStatus--completed {
  background: rgba(26, 127, 55, 0.12);
  color: #1a7f37;
}

.subagentHeaderStatus--failed {
  background: rgba(207, 34, 46, 0.12);
  color: #cf222e;
}

.subagentHeaderStatus--cancelled {
  background: rgba(100, 116, 139, 0.14);
  color: #475569;
}

.subagentHeaderPulse {
  width: 6px;
  height: 6px;
  border-radius: 999px;
  background: currentColor;
  animation: subagentThreadPulse 1.4s ease-in-out infinite;
}

@keyframes subagentThreadPulse {
  0%, 100% { opacity: 0.35; }
  50% { opacity: 1; }
}

.subagentBanner {
  padding: 8px 14px;
  font-size: 12px;
  line-height: 1.45;
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}

.subagentBanner--snapshot {
  background: rgba(254, 243, 199, 0.65);
  color: #92400e;
  border-bottom: 1px solid rgba(245, 158, 11, 0.28);
}

.subagentBanner--error {
  background: rgba(254, 226, 226, 0.85);
  color: #991b1b;
  border-bottom: 1px solid rgba(239, 68, 68, 0.28);
}

.subagentRetryBtn {
  padding: 3px 10px;
  border-radius: 6px;
  border: 1px solid rgba(153, 27, 27, 0.35);
  background: #ffffff;
  color: #991b1b;
  font: inherit;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
}

.subagentThreadBody {
  flex: 1 1 auto;
  min-height: 0;
  min-width: 0;
  display: flex;
  flex-direction: column;
}

.subagentLoadingState {
  padding: 28px 16px;
  text-align: center;
  font-size: 13px;
  color: #64748b;
}

.subagentReadonlyFooter {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 7px;
  padding: 8px 14px;
  border-top: 1px solid var(--border, #e2e8f0);
  background: rgba(248, 250, 252, 0.88);
  color: #64748b;
  font-size: 12px;
  flex: 0 0 auto;
}

.subagentFooterDot {
  width: 7px;
  height: 7px;
  border-radius: 999px;
  background: #94a3b8;
  flex: 0 0 auto;
}

.subagentFooterDot--live {
  background: #0969da;
  animation: subagentThreadPulse 1.4s ease-in-out infinite;
}
</style>
