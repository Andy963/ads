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
  background: var(--app-bg);
}

.subagentThreadHeader {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 10px 14px;
  border-bottom: 1px solid var(--border);
  background: var(--surface-header-translucent);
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
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text-strong);
  font: inherit;
  font-size: 12.5px;
  font-weight: 600;
  cursor: pointer;
  flex: 0 0 auto;
  transition: background-color 120ms ease, border-color 120ms ease;
}

.subagentBackBtn:hover {
  background: var(--hover-bg);
  border-color: var(--border-strong);
}

.subagentBreadcrumb {
  display: flex;
  align-items: center;
  gap: 7px;
  min-width: 0;
  flex: 1 1 180px;
}

.subagentBreadcrumbSep {
  color: var(--muted-2);
  flex: 0 0 auto;
}

.subagentRoleBadge {
  flex: 0 0 auto;
  font-size: 11px;
  font-weight: 700;
  color: var(--text-secondary);
  background: var(--surface-muted);
  border-radius: 999px;
  padding: 2px 8px;
  white-space: nowrap;
}

.subagentThreadTitle {
  font-size: 13.5px;
  font-weight: 650;
  color: var(--text-strong);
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
  color: var(--text-secondary);
  background: var(--surface);
  border: 1px solid var(--border);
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
  color: var(--text-secondary);
  background: var(--surface-muted);
  border: 1px solid var(--border);
  border-radius: 999px;
  padding: 1px 8px;
  white-space: nowrap;
}

.subagentHeaderPill--snapshot {
  color: var(--orange-banner-text);
  background: var(--warning-bg-soft);
  border-color: var(--warning-border-soft);
}

.subagentHeaderDuration {
  font-size: 12px;
  color: var(--muted);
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
  background: var(--accent-soft);
  color: var(--github-accent);
}

.subagentHeaderStatus--completed {
  background: var(--success-bg-soft);
  color: var(--success-text);
}

.subagentHeaderStatus--failed {
  background: var(--danger-bg-muted);
  color: var(--danger-text);
}

.subagentHeaderStatus--cancelled {
  background: var(--neutral-badge-bg);
  color: var(--neutral-badge-fg);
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
  background: var(--warning-bg-soft);
  color: var(--warning-text);
  border-bottom: 1px solid var(--warning-border-soft);
}

.subagentBanner--error {
  background: var(--danger-bg-soft);
  color: var(--danger-text-strong);
  border-bottom: 1px solid var(--danger-border-soft);
}

.subagentRetryBtn {
  padding: 3px 10px;
  border-radius: 6px;
  border: 1px solid var(--danger-border-soft);
  background: var(--surface);
  color: var(--danger-text-strong);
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
  color: var(--muted);
}

.subagentReadonlyFooter {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 7px;
  padding: 8px 14px;
  border-top: 1px solid var(--border);
  background: var(--surface-header-translucent);
  color: var(--muted);
  font-size: 12px;
  flex: 0 0 auto;
}

.subagentFooterDot {
  width: 7px;
  height: 7px;
  border-radius: 999px;
  background: var(--muted-2);
  flex: 0 0 auto;
}

.subagentFooterDot--live {
  background: var(--github-accent);
  animation: subagentThreadPulse 1.4s ease-in-out infinite;
}
</style>
