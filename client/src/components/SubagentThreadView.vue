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

// ---------------------------------------------------------------------------
// Mobile right-swipe back gesture
// ---------------------------------------------------------------------------
const SWIPE_BACK_IGNORE_SELECTOR = "pre, code, table, input, textarea, select, button, a, [contenteditable]";
const SWIPE_BACK_LOCK_PX = 12;
const SWIPE_BACK_RATIO = 1.35;
const SWIPE_BACK_THRESHOLD_RATIO = 0.28;
const SWIPE_BACK_THRESHOLD_MAX_PX = 110;
const SWIPE_BACK_FLICK_MIN_PX = 36;
const SWIPE_BACK_FLICK_VELOCITY_PX_PER_MS = 0.45;
const SWIPE_BACK_STALE_MS = 100;
const SWIPE_BACK_SETTLE_MS = 240;

type TouchSample = { x: number; time: number };

type SwipeBackGesture = {
  startX: number;
  startY: number;
  lastX: number;
  lastTime: number;
  samples: TouchSample[];
  width: number;
  tracking: boolean;
};

const rootRef = ref<HTMLElement | null>(null);
const swipeOffsetX = ref(0);
const swipeTracking = ref(false);
const swipeSettling = ref(false);
let swipeGesture: SwipeBackGesture | null = null;
let swipeSettleTimer: ReturnType<typeof setTimeout> | null = null;

function clearSwipeSettleTimer(): void {
  if (swipeSettleTimer !== null) {
    clearTimeout(swipeSettleTimer);
    swipeSettleTimer = null;
  }
}

function cancelSwipeBack(): void {
  const wasTracking = Boolean(swipeGesture?.tracking);
  swipeGesture = null;
  swipeTracking.value = false;
  if (wasTracking || swipeOffsetX.value !== 0) {
    springBackSwipe();
  }
}

function hasActiveSelection(): boolean {
  if (typeof window === "undefined" || typeof window.getSelection !== "function") return false;
  const selection = window.getSelection();
  return Boolean(selection && selection.rangeCount > 0 && !selection.isCollapsed);
}

function readSingleTouch(ev: TouchEvent): { x: number; y: number } | null {
  if (ev.touches.length !== 1) return null;
  const touch = ev.touches[0];
  if (!touch) return null;
  return { x: touch.clientX, y: touch.clientY };
}

function onSwipeBackTouchStart(ev: TouchEvent): void {
  if (ev.touches.length > 1) {
    cancelSwipeBack();
    return;
  }
  if (swipeGesture || swipeSettling.value) return;
  if (ev.target instanceof Element && ev.target.closest(SWIPE_BACK_IGNORE_SELECTOR)) return;
  if (hasActiveSelection()) return;
  const touch = readSingleTouch(ev);
  if (!touch) return;
  const width = rootRef.value?.clientWidth || (typeof window !== "undefined" ? window.innerWidth : 360) || 360;
  swipeGesture = {
    startX: touch.x,
    startY: touch.y,
    lastX: touch.x,
    lastTime: ev.timeStamp,
    samples: [{ x: touch.x, time: ev.timeStamp }],
    width,
    tracking: false,
  };
}

function onSwipeBackTouchMove(ev: TouchEvent): void {
  if (ev.touches.length > 1) {
    cancelSwipeBack();
    return;
  }
  const gesture = swipeGesture;
  if (!gesture) return;
  if (hasActiveSelection()) {
    cancelSwipeBack();
    return;
  }
  const touch = readSingleTouch(ev);
  if (!touch) return;
  const dx = touch.x - gesture.startX;
  const dy = touch.y - gesture.startY;
  if (!gesture.tracking) {
    const absX = Math.abs(dx);
    const absY = Math.abs(dy);
    if (absX >= SWIPE_BACK_LOCK_PX || absY >= SWIPE_BACK_LOCK_PX) {
      if (dx > 0 && absX >= absY * SWIPE_BACK_RATIO) {
        gesture.tracking = true;
        swipeTracking.value = true;
      } else {
        swipeGesture = null;
        return;
      }
    } else {
      return;
    }
  }
  gesture.lastX = touch.x;
  gesture.lastTime = ev.timeStamp;
  gesture.samples.push({ x: touch.x, time: ev.timeStamp });
  if (gesture.samples.length > 5) gesture.samples.shift();
  swipeOffsetX.value = Math.max(0, Math.min(gesture.width, dx));
}

function finishSwipeBack(ev: TouchEvent, cancelled: boolean): void {
  const gesture = swipeGesture;
  swipeGesture = null;
  swipeTracking.value = false;
  if (!gesture || !gesture.tracking) return;
  if (cancelled || ev.touches.length > 0) {
    springBackSwipe();
    return;
  }
  const dx = Math.max(0, gesture.lastX - gesture.startX);
  const threshold = Math.min(SWIPE_BACK_THRESHOLD_MAX_PX, gesture.width * SWIPE_BACK_THRESHOLD_RATIO);
  let velocity = 0;
  const stale = ev.timeStamp - gesture.lastTime > SWIPE_BACK_STALE_MS;
  if (!stale && gesture.samples.length >= 2) {
    const newest = gesture.samples[gesture.samples.length - 1]!;
    const earliest = gesture.samples[0]!;
    const dt = newest.time - earliest.time;
    if (dt > 0) {
      velocity = (newest.x - earliest.x) / dt;
    }
  }
  if (
    dx >= threshold ||
    (dx >= SWIPE_BACK_FLICK_MIN_PX && velocity >= SWIPE_BACK_FLICK_VELOCITY_PX_PER_MS)
  ) {
    clearSwipeSettleTimer();
    swipeSettling.value = false;
    swipeOffsetX.value = 0;
    emit("back");
    return;
  }
  springBackSwipe();
}

function springBackSwipe(): void {
  clearSwipeSettleTimer();
  swipeSettling.value = true;
  swipeOffsetX.value = 0;
  swipeSettleTimer = setTimeout(() => {
    swipeSettling.value = false;
    swipeSettleTimer = null;
  }, SWIPE_BACK_SETTLE_MS);
}

const swipeContainerStyle = computed<Record<string, string> | undefined>(() => {
  if (!swipeTracking.value && !swipeSettling.value && swipeOffsetX.value === 0) return undefined;
  return {
    transform: `translate3d(${swipeOffsetX.value}px, 0, 0)`,
    transition: swipeSettling.value ? `transform ${SWIPE_BACK_SETTLE_MS}ms cubic-bezier(0.25, 1, 0.5, 1)` : "none",
  };
});

onBeforeUnmount(() => {
  if (timer !== null) {
    clearInterval(timer);
    timer = null;
  }
  clearSwipeSettleTimer();
});

// ---------------------------------------------------------------------------
// Header metadata formatting
// ---------------------------------------------------------------------------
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

type HeaderMetaPart = {
  key: string;
  text: string;
  title?: string;
  testId?: string;
  mono?: boolean;
  tabular?: boolean;
};

const headerMetaParts = computed<HeaderMetaPart[]>(() => {
  const parts: HeaderMetaPart[] = [];
  if (roleLabel.value) {
    parts.push({ key: "role", text: roleLabel.value, testId: "subagent-thread-role" });
  }
  if (modelBadge.value) {
    parts.push({ key: "model", text: modelBadge.value, title: modelBadge.value, mono: true });
  }
  if (props.subagent.readOnly) {
    parts.push({
      key: "readonly",
      text: "只读",
      title: "子代理以只读工具沙箱模式运行",
      testId: "subagent-thread-readonly",
    });
  }
  if (durationLabel.value) {
    parts.push({
      key: "duration",
      text: durationLabel.value,
      testId: "subagent-thread-duration",
      tabular: true,
    });
  }
  return parts;
});
</script>

<template>
  <div
    ref="rootRef"
    class="subagentThread"
    :class="{
      'subagentThread--swiping': swipeTracking,
      'subagentThread--settling': swipeSettling,
    }"
    :style="swipeContainerStyle"
    data-testid="subagent-thread-view"
    @touchstart.passive="onSwipeBackTouchStart"
    @touchmove.passive="onSwipeBackTouchMove"
    @touchend="finishSwipeBack($event, false)"
    @touchcancel="finishSwipeBack($event, true)"
  >
    <header class="subagentThreadHeader" data-testid="subagent-thread-header">
      <button
        type="button"
        class="subagentBackBtn"
        aria-label="返回对话"
        title="返回对话 (Esc)"
        data-testid="subagent-back-button"
        @click="emit('back')"
      >
        <svg width="20" height="20" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M12.5 4.5L7 10l5.5 5.5" />
        </svg>
      </button>

      <div class="subagentHeaderMain">
        <div class="subagentThreadTitle" :title="displayTitle">{{ displayTitle }}</div>
        <div v-if="headerMetaParts.length" class="subagentHeaderMeta">
          <template v-for="(part, idx) in headerMetaParts" :key="part.key">
            <span v-if="idx > 0" class="subagentMetaDot" aria-hidden="true">·</span>
            <span
              class="subagentMetaPart"
              :class="{
                'subagentMetaPart--mono': part.mono,
                'subagentMetaPart--tabular': part.tabular,
              }"
              :title="part.title"
              :data-testid="part.testId"
            >{{ part.text }}</span>
          </template>
        </div>
      </div>

      <span
        class="subagentHeaderStatus"
        :class="`subagentHeaderStatus--${effectiveStatus}`"
        data-testid="subagent-thread-status"
      >
        <span v-if="isRunning" class="subagentHeaderPulse" aria-hidden="true"></span>
        {{ statusLabel }}
      </span>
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
      <div class="subagentFooterStatus">
        <span class="subagentFooterDot" :class="{ 'subagentFooterDot--live': isRunning }" aria-hidden="true"></span>
        <span class="subagentFooterStatusText">{{ isRunning ? "子会话运行中 · 只读视图" : "只读子会话" }}</span>
      </div>
      <button
        type="button"
        class="subagentFooterBackBtn"
        data-testid="subagent-footer-back-button"
        @click="emit('back')"
      >
        <svg width="14" height="14" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M12.5 5L7.5 10l5 5" />
        </svg>
        <span>返回对话</span>
      </button>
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

.subagentThread--swiping,
.subagentThread--settling {
  will-change: transform;
}

.subagentThread--swiping {
  box-shadow: -8px 0 24px rgba(0, 0, 0, 0.08);
}

.subagentThreadHeader {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 8px 12px 8px 6px;
  border-bottom: 1px solid var(--border);
  background: var(--surface-header-translucent);
  backdrop-filter: blur(12px);
  flex: 0 0 auto;
  min-width: 0;
  min-height: 52px;
}

.subagentBackBtn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 38px;
  height: 38px;
  padding: 0;
  border-radius: 10px;
  border: 0;
  background: transparent;
  color: var(--accent);
  cursor: pointer;
  flex: 0 0 auto;
  transition: background-color 120ms ease, transform 100ms ease;
}

.subagentBackBtn:hover {
  background: var(--hover-bg);
}

.subagentBackBtn:active {
  background: var(--selection-bg);
  transform: scale(0.94);
}

.subagentHeaderMain {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
  flex: 1 1 auto;
}

.subagentThreadTitle {
  font-size: 14px;
  font-weight: 650;
  line-height: 1.25;
  color: var(--text-strong);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  min-width: 0;
}

.subagentHeaderMeta {
  display: flex;
  align-items: center;
  gap: 5px;
  min-width: 0;
  font-size: 11.5px;
  line-height: 1.25;
  color: var(--muted);
  overflow: hidden;
  white-space: nowrap;
}

.subagentMetaDot {
  color: var(--muted-2);
  flex: 0 0 auto;
}

.subagentMetaPart {
  flex: 0 0 auto;
  white-space: nowrap;
}

.subagentMetaPart--mono {
  flex: 0 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 11px;
}

.subagentMetaPart--tabular {
  font-variant-numeric: tabular-nums;
}

.subagentHeaderStatus {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  font-size: 11px;
  font-weight: 700;
  border-radius: 999px;
  padding: 3px 9px;
  white-space: nowrap;
  flex: 0 0 auto;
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
  justify-content: space-between;
  gap: 10px;
  padding: 8px 14px calc(8px + env(safe-area-inset-bottom, 0px));
  border-top: 1px solid var(--border);
  background: var(--surface-header-translucent);
  backdrop-filter: blur(12px);
  color: var(--muted);
  font-size: 12px;
  flex: 0 0 auto;
}

.subagentFooterStatus {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  min-width: 0;
}

.subagentFooterStatusText {
  min-width: 0;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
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

.subagentFooterBackBtn {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  min-height: 32px;
  padding: 5px 13px 5px 10px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text-strong);
  font: inherit;
  font-size: 12.5px;
  font-weight: 600;
  cursor: pointer;
  flex: 0 0 auto;
  transition: background-color 120ms ease, border-color 120ms ease, transform 100ms ease;
}

.subagentFooterBackBtn:hover {
  background: var(--hover-bg);
  border-color: var(--border-strong);
}

.subagentFooterBackBtn:active {
  background: var(--selection-bg);
  transform: scale(0.97);
}
</style>
