<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";

import MarkdownContent from "./MarkdownContent.vue";
import MainChatPendingImageViewer from "./MainChatPendingImageViewer.vue";
import SubagentCard from "./SubagentCard.vue";
import ThinkingDots from "./mainChat/ThinkingDots.vue";
import type { ChatMessage, RenderMessage } from "./mainChat/types";
import type { ChatItem, SubagentCardData } from "../app/controllerTypes";
import { PATCH_DIFF_FALLBACK_KEY, splitUnifiedDiffByPath } from "../lib/patchDiff";
import { normalizeTurnSemanticOrder } from "../lib/chat_sync";
import { TURN_FAILURE_CARD_PREFIX, turnFailureCardId } from "../lib/turnFailure";
import {
  distillExecuteCommand,
  extractExecuteExitCode,
  unwrapExecuteCommand,
  type DistilledExecuteCommand,
} from "../lib/executeCommandDisplay";
import { resolveImageDimensions } from "../lib/attachmentDimensions";
import { formatTurnTimingLabel } from "../lib/workDuration";

const LIVE_STEP_MESSAGE_ID = "live-step";
const MARKDOWN_IMAGE_RE = /!\[([^\]]*)\]\(([^)]+)\)/g;

function userMessageText(content: string): string {
  if (!content) return "";
  return content.replace(MARKDOWN_IMAGE_RE, "").trim();
}

type ExecuteRowDisplay = {
  raw: string;
  distilled: DistilledExecuteCommand;
  exitCode: number | null;
  commandCount: number;
  multiCommandSummary: boolean;
  history: DistilledExecuteCommand[];
  canExpand: boolean;
  transitionKey: string;
};

function getExecuteRowDisplay(message: RenderMessage): ExecuteRowDisplay {
  const raw = unwrapExecuteCommand(message.command);
  const distilled = distillExecuteCommand(message.command);
  const exitCode = extractExecuteExitCode(message.fullContent ?? message.content);
  const rawCommands = Array.isArray(message.commands)
    ? message.commands.map((cmd) => String(cmd ?? "").trim()).filter(Boolean)
    : [];
  const commandCount =
    typeof message.commandsTotal === "number" && Number.isFinite(message.commandsTotal) && message.commandsTotal > 0
      ? Math.max(Math.floor(message.commandsTotal), rawCommands.length)
      : rawCommands.length;
  const multiCommandSummary = !message.streaming && exitCode === null && commandCount > 1;
  const history = rawCommands.length > 0
    ? rawCommands.map((cmd) => distillExecuteCommand(cmd))
    : multiCommandSummary && raw
      ? [distilled]
      : [];
  const canExpand = !message.streaming && history.length > 0 && (multiCommandSummary || history.length > 1);
  const transitionKey = message.streaming
    ? `run:${distilled.verb}:${distilled.target}`
    : multiCommandSummary
      ? `done:count:${commandCount}`
      : `done:${distilled.verb}:${distilled.target}:${exitCode ?? 0}`;
  return { raw, distilled, exitCode, commandCount, multiCommandSummary, history, canExpand, transitionKey };
}

function executeDisplayFor(message: RenderMessage): ExecuteRowDisplay {
  return executeDisplayByMessageId.value.get(message.id) ?? getExecuteRowDisplay(message);
}

type UserMessageAttachment = {
  alt: string;
  url: string;
  width?: number;
  height?: number;
};

function userMessageAttachments(content: string): UserMessageAttachment[] {
  if (!content) return [];
  const attachments: UserMessageAttachment[] = [];
  const re = new RegExp(MARKDOWN_IMAGE_RE.source, "g");
  let match: RegExpExecArray | null;
  while ((match = re.exec(content)) !== null) {
    const alt = match[1] || "";
    const rawUrl = match[2] || "";
    if (rawUrl) {
      const { cleanUrl, dimensions } = resolveImageDimensions(rawUrl);
      if (dimensions) {
        attachments.push({ alt, url: cleanUrl, width: dimensions.width, height: dimensions.height });
      } else {
        attachments.push({ alt, url: cleanUrl });
      }
    }
  }
  return attachments;
}

const props = withDefaults(defineProps<{
  messages: ChatMessage[];
  serverClockOffsetMs?: number;
  copiedMessageId: string | null;
  formatMessageTs: (ts: number) => string;
  liveStepExpanded: boolean;
  liveStepHasOverflow: boolean;
  liveStepCanToggleExpanded: boolean;
  liveStepOutlineItems: string[];
  liveStepOutlineHiddenCount: number;
  liveStepCollapsedTrivialOutline: boolean;
  workspaceRoot?: string | null;
  initialFirstLoadedId?: string;
  initialAnchorId?: string;
  autoScroll?: boolean;
  subagentView?: boolean;
  hasOlderHistory?: boolean;
  loadingOlderHistory?: boolean;
  canLoadOlderHistory?: boolean;
  canAutoLoadEarlier?: boolean;
}>(), {
  canLoadOlderHistory: true,
  canAutoLoadEarlier: true,
});

const emit = defineEmits<{
  (e: "copyMessage", message: RenderMessage): void;
  (e: "retryMessage", message: RenderMessage): void;
  (e: "retryAgentHandoff", messageId: string): void;
  (e: "openSubagent", subagent: SubagentCardData): void;
  (e: "toggleLiveStepExpanded"): void;
  (e: "beforeHistoryPrepend", options?: { userInitiated?: boolean }): void;
  (e: "loadOlderHistory"): void;
}>();

const openCommandTrees = ref<Set<string>>(new Set());
const expandedPatchKeys = ref<Set<string>>(new Set());
const expandedThoughtIds = ref<Set<string>>(new Set());
const collapsedStreamingThoughtIds = ref<Set<string>>(new Set());
const collapsedFailedToolIds = ref<Set<string>>(new Set());
const expandedSubagentToolIds = ref<Set<string>>(new Set());
const expandedSubagentToolGroupIds = ref<Set<string>>(new Set());
const expandedExecuteIds = ref<Set<string>>(new Set());
const messageImageViewerOpen = ref(false);
const messageImageViewerPreviews = ref<Array<{ key: string; src: string; href: string; width?: number; height?: number }>>([]);

function openMessageImageViewer(attachments: UserMessageAttachment[], startIndex = 0): void {
  messageImageViewerPreviews.value = attachments.map((a, i) => ({
    key: `msg-img-${i}-${a.url}`,
    src: a.url,
    href: a.url,
    ...(a.width && a.height ? { width: a.width, height: a.height } : {}),
  }));
  messageImageViewerOpen.value = true;
}
const messageListEl = ref<HTMLElement | null>(null);

const INITIAL_MESSAGE_WINDOW = 30;
const EARLIER_MESSAGE_PAGE_SIZE = 20;
const CHAT_TOP_THRESHOLD_PX = 240;
const MAX_EMPTY_REMOTE_CONTINUATIONS = 3;

const loadedStart = ref(0);
const loadingEarlierMessages = ref(false);
let pendingRemotePrepend = false;
let preRemoteRawMessageCount = 0;
let preRemoteFirstMessageId: string | null = null;
let emptyRemoteContinuationCount = 0;
let isUnmounted = false;
let messageScrollRoot: HTMLElement | null = null;
let earlierMessagesObserver: IntersectionObserver | null = null;

type PatchRenderRow = {
  key: string;
  path: string;
  added: number | null;
  removed: number | null;
  diff: string;
};

function isLiveStepRenderMessage(m: RenderMessage): boolean {
  return m.id === LIVE_STEP_MESSAGE_ID && m.role === "assistant" && m.kind === "text";
}

function escapeHtml(text: string): string {
  return String(text)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function formatPatchStatHtml(added: number | null | undefined, removed: number | null | undefined): string {
  if (typeof added !== "number" || typeof removed !== "number") {
    return `<span class="patchCardStatBinary">(binary)</span>`;
  }
  return (
    `<span class="patchCardStat">(` +
    `<span class="patchCardStatAdd">+${added}</span> ` +
    `<span class="patchCardStatDel">-${removed}</span>` +
    `)</span>`
  );
}

function patchRowTitle(row: PatchRenderRow): string {
  const title = String(row.path ?? "").trim();
  return title || "补丁";
}

function patchRowMeta(row: PatchRenderRow): string {
  const parts: string[] = [];
  parts.push(formatPatchStatHtml(row.added, row.removed));
  return parts.join(" ");
}

function patchDiffLineKind(line: string): "add" | "del" | "meta" | "hunk" | "ctx" {
  if (!line) return "ctx";
  if (line.startsWith("diff --git ")) return "meta";
  if (line.startsWith("index ")) return "meta";
  if (line.startsWith("new file mode ")) return "meta";
  if (line.startsWith("deleted file mode ")) return "meta";
  if (line.startsWith("similarity index ")) return "meta";
  if (line.startsWith("rename from ")) return "meta";
  if (line.startsWith("rename to ")) return "meta";
  if (line.startsWith("Binary files ")) return "meta";
  if (line.startsWith("--- ") || line.startsWith("+++ ")) return "meta";
  if (line.startsWith("@@")) return "hunk";
  if (line.startsWith("+")) return "add";
  if (line.startsWith("-")) return "del";
  return "ctx";
}

function renderPatchDiffHtml(raw: unknown): string {
  const text = String(raw ?? "");
  if (!text) return "";

  const normalized = text.replace(/\r\n/g, "\n");
  const lines = normalized.split("\n");
  return lines
    .map((line) => {
      const kind = patchDiffLineKind(line);
      return `<span class="patchCardDiffLine patchCardDiffLine--${kind}">${escapeHtml(line)}</span>`;
    })
    .join("\n");
}

function patchExpandKey(messageId: string, rowKey: string): string {
  return `${messageId}::${rowKey}`;
}

function buildPatchRows(m: RenderMessage): PatchRenderRow[] {
  const files = Array.isArray(m.patch?.files) ? m.patch.files : [];
  const diff = String(m.patch?.diff ?? m.content ?? "").trimEnd();
  const diffByPath = splitUnifiedDiffByPath(diff);
  const fallbackDiff = diffByPath.get(PATCH_DIFF_FALLBACK_KEY) ?? "";
  const rows: PatchRenderRow[] = [];
  const seen = new Set<string>();
  let fallbackUsed = false;

  for (const file of files) {
    const filePath = String(file?.path ?? "").trim();
    if (!filePath || seen.has(filePath)) continue;
    const rowDiff = diffByPath.get(filePath) ?? (!fallbackUsed && files.length === 1 ? fallbackDiff : "");
    if (rowDiff === fallbackDiff && rowDiff) fallbackUsed = true;
    rows.push({
      key: filePath,
      path: filePath,
      added: file?.added ?? null,
      removed: file?.removed ?? null,
      diff: rowDiff,
    });
    seen.add(filePath);
  }

  for (const [path, section] of diffByPath.entries()) {
    if (path === PATCH_DIFF_FALLBACK_KEY || seen.has(path) || !section.trim()) continue;
    rows.push({
      key: path,
      path,
      added: null,
      removed: null,
      diff: section,
    });
    seen.add(path);
  }

  if (!rows.length && fallbackDiff) {
    rows.push({
      key: PATCH_DIFF_FALLBACK_KEY,
      path: "补丁",
      added: null,
      removed: null,
      diff: fallbackDiff,
    });
    fallbackUsed = true;
  }

  if (!fallbackUsed && fallbackDiff) {
    rows.push({
      key: `${PATCH_DIFF_FALLBACK_KEY}:extra`,
      path: "补丁",
      added: null,
      removed: null,
      diff: fallbackDiff,
    });
  }

  return rows;
}

function isPatchExpanded(messageId: string, rowKey: string): boolean {
  return expandedPatchKeys.value.has(patchExpandKey(messageId, rowKey));
}

function togglePatchExpanded(messageId: string, rowKey: string): void {
  const key = patchExpandKey(messageId, rowKey);
  const next = new Set(expandedPatchKeys.value);
  if (next.has(key)) next.delete(key);
  else next.add(key);
  expandedPatchKeys.value = next;
}

const renderMessages = computed<RenderMessage[]>(() => {
  if (props.subagentView) {
    const grouped: RenderMessage[] = [];
    let pendingTools: ChatMessage[] = [];
    const flushTools = () => {
      if (pendingTools.length === 0) return;
      const first = pendingTools[0]!;
      const last = pendingTools[pendingTools.length - 1]!;
      grouped.push({
        ...last,
        id: pendingTools.length === 1 ? first.id : `subagent-tools:${first.id}`,
        stackItems: pendingTools.slice(),
      });
      pendingTools = [];
    };
    for (const msg of props.messages) {
      if (msg.kind === "command" && msg.commandMeta) {
        pendingTools.push({ ...msg });
      } else {
        flushTools();
        grouped.push({ ...msg });
      }
    }
    flushTools();
    return grouped;
  }

  const rawOrdered = normalizeTurnSemanticOrder(props.messages as ChatItem[]) as ChatMessage[];
  const turns: ChatMessage[][] = [];
  let currentTurn: ChatMessage[] = [];
  for (const msg of rawOrdered) {
    if (msg.role === "user" && currentTurn.length > 0) {
      turns.push(currentTurn);
      currentTurn = [];
    }
    currentTurn.push(msg);
  }
  if (currentTurn.length > 0) turns.push(currentTurn);

  const processed: ChatMessage[] = [];
  for (let turnIdx = 0; turnIdx < turns.length; turnIdx += 1) {
    const turn = turns[turnIdx]!;
    const turnPatches = turn
      .filter((m) => (m.kind === "patch" && Boolean(m.patch || m.content)) || Boolean(m.patch))
      .map((m) => m.patch ?? (m.content ? { files: [], diff: m.content } : null))
      .filter(Boolean);

    let mergedPatch: ChatMessage["patch"] | undefined;
    if (turnPatches.length > 0) {
      const allFiles = turnPatches.flatMap((p) => p?.files ?? []);
      const allDiffs = turnPatches.map((p) => p?.diff ?? "").filter(Boolean).join("\n\n");
      const truncated = turnPatches.some((p) => p?.truncated);
      if (allFiles.length > 0 || allDiffs.trim()) {
        mergedPatch = {
          files: allFiles,
          diff: allDiffs,
          truncated: truncated || undefined,
        };
      }
    }

    const visibleTurn: ChatMessage[] = [];
    for (const msg of turn) {
      if (msg.kind === "thought" || msg.kind === "plan" || msg.kind === "patch" || msg.kind === "command") {
        continue;
      }
      if (
        !msg.streaming &&
        msg.role === "assistant" &&
        msg.kind === "text" &&
        !String(msg.content ?? "").trim() &&
        !msg.patch &&
        !String(msg.id ?? "").startsWith("live-")
      ) {
        continue;
      }
      visibleTurn.push({ ...msg });
    }

    if (mergedPatch) {
      // A patch is supplementary metadata, never a standalone message. Only
      // fold it into a substantive assistant explanation; creating an empty
      // bubble would make a patch look like an unsolicited response.
      const target = [...visibleTurn]
        .reverse()
        .find((m) => m.role === "assistant" && m.kind === "text" && String(m.content ?? "").trim());
      if (target) {
        target.patch = mergedPatch;
      }
    }

    // While an execute command is actively running in the current turn (e.g. a
    // background build while the assistant posts a waiting note), keep the
    // running command row pinned at the bottom of the turn so live work is
    // never stranded above newer bubbles. Completed cards stay chronological.
    if (turnIdx === turns.length - 1) {
      const runningExecutes: ChatMessage[] = [];
      const others: ChatMessage[] = [];
      for (const msg of visibleTurn) {
        if (msg.kind === "execute" && msg.streaming === true) {
          runningExecutes.push(msg);
        } else {
          others.push(msg);
        }
      }
      if (runningExecutes.length > 0) {
        processed.push(...others, ...runningExecutes);
        continue;
      }
    }

    processed.push(...visibleTurn);
  }

  // The transcript keeps a single replaceable command slot: a new command
  // supersedes the previous one, so only the latest execute block is visible.
  let latestExecuteIndex = -1;
  for (let index = processed.length - 1; index >= 0; index -= 1) {
    if (processed[index]?.kind === "execute") {
      latestExecuteIndex = index;
      break;
    }
  }
  if (latestExecuteIndex < 0) return processed;
  return processed.filter((msg, index) => msg.kind !== "execute" || index === latestExecuteIndex);
});

const loadedMessages = computed<RenderMessage[]>(() =>
  renderMessages.value.slice(loadedStart.value),
);

const hasEarlierMessages = computed(() => loadedStart.value > 0 || Boolean(props.hasOlderHistory));

const executeDisplayByMessageId = computed(() => {
  const map = new Map<string, ExecuteRowDisplay>();
  for (const message of loadedMessages.value) {
    if (message.kind === "execute") {
      map.set(message.id, getExecuteRowDisplay(message));
    }
  }
  return map;
});

function isNearTop(): boolean {
  const root = messageScrollRoot;
  if (!root) return false;
  return root.scrollTop <= CHAT_TOP_THRESHOLD_PX;
}

function canAutoLoadEarlierMessages(): boolean {
  if (props.autoScroll || !props.canAutoLoadEarlier) return false;
  if (loadedStart.value > 0) return !loadingEarlierMessages.value;
  return Boolean(
    props.canLoadOlderHistory &&
    props.hasOlderHistory &&
    !props.loadingOlderHistory &&
    !pendingRemotePrepend,
  );
}

async function loadEarlierMessages(options?: { userInitiated?: boolean }): Promise<void> {
  if (isUnmounted || loadingEarlierMessages.value || !hasEarlierMessages.value) return;
  const userInitiated = options?.userInitiated === true;
  if (loadedStart.value > 0) {
    loadingEarlierMessages.value = true;
    emit("beforeHistoryPrepend", { userInitiated });
    // MainChat releases its streaming turn anchor here. Give WebKit one frame
    // to re-enable native scroll anchoring before inserting older rows.
    await new Promise<void>((resolve) => {
      if (typeof requestAnimationFrame === "function") requestAnimationFrame(() => resolve());
      else resolve();
    });
    if (isUnmounted) {
      loadingEarlierMessages.value = false;
      return;
    }
    loadedStart.value = Math.max(0, loadedStart.value - EARLIER_MESSAGE_PAGE_SIZE);
    try {
      await nextTick();
    } finally {
      loadingEarlierMessages.value = false;
    }
    return;
  }
  if (!props.canLoadOlderHistory || !props.hasOlderHistory || props.loadingOlderHistory || pendingRemotePrepend) return;
  pendingRemotePrepend = true;
  preRemoteRawMessageCount = props.messages.length;
  preRemoteFirstMessageId = props.messages[0]?.id ?? null;
  emit("beforeHistoryPrepend", { userInitiated });
  await new Promise<void>((resolve) => {
    if (typeof requestAnimationFrame === "function") requestAnimationFrame(() => resolve());
    else resolve();
  });
  if (isUnmounted || !props.canLoadOlderHistory || !props.hasOlderHistory || props.loadingOlderHistory) {
    pendingRemotePrepend = false;
    return;
  }
  emit("loadOlderHistory");
  await nextTick();
  if (!props.loadingOlderHistory) {
    pendingRemotePrepend = false;
  }
}

async function onLoadOlderClick(): Promise<void> {
  emptyRemoteContinuationCount = 0;
  await loadEarlierMessages({ userInitiated: true });
}

function handleMessageScrollRootScroll(): void {
  const root = messageScrollRoot;
  if (!root || root.scrollTop > 0) return;
  if (!canAutoLoadEarlierMessages()) return;
  void loadEarlierMessages();
}

function observeEarlierMessagesSentinel(): void {
  earlierMessagesObserver?.disconnect();
  earlierMessagesObserver = null;

  const sentinel = messageListEl.value?.querySelector<HTMLElement>("[data-testid='load-earlier-sentinel']");
  if (!sentinel || !messageScrollRoot || typeof IntersectionObserver === "undefined") return;

  earlierMessagesObserver = new IntersectionObserver(
    (entries) => {
      if (entries.some((entry) => entry.isIntersecting) && isNearTop() && canAutoLoadEarlierMessages()) {
        void loadEarlierMessages();
      }
    },
    { root: messageScrollRoot, rootMargin: `${CHAT_TOP_THRESHOLD_PX}px 0px 0px 0px` },
  );
  earlierMessagesObserver.observe(sentinel);
}

watch(
  renderMessages,
  (next, previous) => {
    if (next.length === 0) {
      loadedStart.value = 0;
      emptyRemoteContinuationCount = 0;
      return;
    }

    if (!previous?.length) {
      if (props.autoScroll !== false) {
        loadedStart.value = Math.max(0, next.length - INITIAL_MESSAGE_WINDOW);
        return;
      }
      const restoredIndex = next.findIndex((message) => message.id === props.initialFirstLoadedId);
      const anchorIndex = next.findIndex((message) => message.id === props.initialAnchorId);
      const restored = [restoredIndex, anchorIndex].filter((index) => index >= 0);
      loadedStart.value = restored.length > 0 ? Math.min(...restored) : Math.max(0, next.length - INITIAL_MESSAGE_WINDOW);
      return;
    }

    // Anchor to the previous window, not a slice of the already-updated transcript.
    // Tail appends, backfills, and live-row removal must retain every surviving loaded row.
    const loadedIds = new Set(previous.slice(loadedStart.value).map((message) => message.id));
    const firstSurvivingIndex = next.findIndex((message) => loadedIds.has(message.id));
    if (pendingRemotePrepend && firstSurvivingIndex > 0) {
      pendingRemotePrepend = false;
      emptyRemoteContinuationCount = 0;
      loadedStart.value = Math.max(0, firstSurvivingIndex - EARLIER_MESSAGE_PAGE_SIZE);
      return;
    }
    // A reload can hydrate a short cached prefix with the complete transcript.
    // Keep only the newest page in that case; otherwise the old prefix keeps
    // the history sentinel in view and eagerly expands every earlier page.
    if (loadedStart.value === 0 && firstSurvivingIndex === 0 && next.length > previous.length + 2) {
      loadedStart.value = Math.max(0, next.length - INITIAL_MESSAGE_WINDOW);
      return;
    }
    loadedStart.value = firstSurvivingIndex >= 0
      ? firstSurvivingIndex
      : Math.max(0, next.length - INITIAL_MESSAGE_WINDOW);
  },
  { immediate: true },
);

watch(
  () => props.loadingOlderHistory,
  (loading, wasLoading) => {
    if (!wasLoading || loading) return;
    const headPrependedRaw =
      props.messages.length > preRemoteRawMessageCount &&
      (props.messages[0]?.id ?? null) !== preRemoteFirstMessageId;
    if (
      !isUnmounted &&
      pendingRemotePrepend &&
      loadedStart.value === 0 &&
      props.canLoadOlderHistory &&
      props.hasOlderHistory &&
      headPrependedRaw &&
      emptyRemoteContinuationCount < MAX_EMPTY_REMOTE_CONTINUATIONS
    ) {
      // The previous server page returned only rows filtered out by renderMessages
      // (e.g. superseded execute/status entries). Continue fetching automatically
      // up to a strict cap so scrolling does not stall at the top.
      emptyRemoteContinuationCount += 1;
      preRemoteRawMessageCount = props.messages.length;
      preRemoteFirstMessageId = props.messages[0]?.id ?? null;
      emit("loadOlderHistory");
      void nextTick().then(() => {
        if (!props.loadingOlderHistory) {
          pendingRemotePrepend = false;
        }
      });
      return;
    }
    pendingRemotePrepend = false;
  },
  { flush: "post" },
);

// Reobserve only when the sentinel mounts or disappears. Rearming it after every
// page can repeatedly fire while still intersecting and eagerly mount all history.
watch(hasEarlierMessages, observeEarlierMessagesSentinel, { flush: "post" });

const workDurationNowMs = ref(Date.now());
let workDurationTimer: ReturnType<typeof setInterval> | null = null;

const runningTurnTimingKey = computed(() =>
  loadedMessages.value
    .filter(
      (message) =>
        !isTurnFailureCard(message) &&
        (message.role === "user" || message.kind === "agent_handoff") &&
        message.turnTiming?.status === "running" &&
        typeof message.turnTiming.startedAt === "number" &&
        message.turnTiming.startedAt > 0,
    )
    .map((message) => `${message.id}:${message.turnTiming!.startedAt}`)
    .join(","),
);

function stopWorkDurationTimer(): void {
  if (workDurationTimer !== null) {
    clearInterval(workDurationTimer);
    workDurationTimer = null;
  }
}

function syncWorkDurationTimer(): void {
  if (runningTurnTimingKey.value) {
    workDurationNowMs.value = Date.now();
    if (workDurationTimer === null) {
      workDurationTimer = setInterval(() => {
        workDurationNowMs.value = Date.now();
      }, 1000);
    }
  } else {
    stopWorkDurationTimer();
  }
}

function handleWorkDurationVisibilityChange(): void {
  if (typeof document !== "undefined" && document.visibilityState === "visible" && runningTurnTimingKey.value) {
    workDurationNowMs.value = Date.now();
  }
}

watch(runningTurnTimingKey, syncWorkDurationTimer, { immediate: true });

function turnDurationLabel(message: RenderMessage): string {
  if (message.role !== "user" && message.kind !== "agent_handoff") return "";
  if (!message.turnTiming) return "";
  return formatTurnTimingLabel(
    message.turnTiming,
    workDurationNowMs.value,
    props.serverClockOffsetMs ?? 0,
  );
}

onMounted(() => {
  messageScrollRoot = (messageListEl.value?.closest(".chat") as HTMLElement | null) ?? messageListEl.value?.parentElement ?? null;
  messageScrollRoot?.addEventListener("scroll", handleMessageScrollRootScroll, { passive: true });
  observeEarlierMessagesSentinel();
  if (typeof document !== "undefined") {
    document.addEventListener("visibilitychange", handleWorkDurationVisibilityChange);
  }
});

onBeforeUnmount(() => {
  isUnmounted = true;
  stopWorkDurationTimer();
  if (typeof document !== "undefined") {
    document.removeEventListener("visibilitychange", handleWorkDurationVisibilityChange);
  }
  earlierMessagesObserver?.disconnect();
  earlierMessagesObserver = null;
  messageScrollRoot?.removeEventListener("scroll", handleMessageScrollRootScroll);
  messageScrollRoot = null;
});

defineExpose({ loadEarlierMessages });

watch(
  () =>
    renderMessages.value.flatMap((m) =>
      Array.isArray(m.stackItems) && m.stackItems.length > 0
        ? [m.id, ...m.stackItems.map((s) => s.id)]
        : [m.id],
    ),
  (ids) => {
    const visibleIds = new Set(ids);
    const prune = (refSet: { value: Set<string> }) => {
      if (refSet.value.size === 0) return;
      const next = new Set([...refSet.value].filter((id) => visibleIds.has(id)));
      if (next.size !== refSet.value.size) {
        refSet.value = next;
      }
    };
    prune(expandedThoughtIds);
    prune(collapsedStreamingThoughtIds);
    prune(expandedSubagentToolIds);
    prune(expandedSubagentToolGroupIds);
    prune(collapsedFailedToolIds);
    prune(expandedExecuteIds);
  },
  { immediate: true },
);

watch(
  () =>
    renderMessages.value
      .filter((m) => Boolean(m.patch))
      .flatMap((m) =>
        buildPatchRows(m as RenderMessage)
          .map((row) => patchExpandKey(String(m.id ?? "").trim(), row.key))
          .filter(Boolean),
      )
      .filter(Boolean),
  (keys) => {
    const visibleKeys = new Set(keys);
    const next = new Set([...expandedPatchKeys.value].filter((key) => visibleKeys.has(key)));
    if (next.size !== expandedPatchKeys.value.size) {
      expandedPatchKeys.value = next;
    }
  },
  { immediate: true },
);

function getCommands(content: unknown): string[] {
  return String(content ?? "")
    .split("\n")
    .filter((line) => line.match(/^\$\s*/))
    .map((line) => line.replace(/^\$\s*/, ""));
}

const commandTreeCommandsById = computed(() => {
  const map = new Map<string, string[]>();
  for (const m of renderMessages.value) {
    if (m.kind !== "command") continue;
    map.set(m.id, getCommands(m.content));
  }
  return map;
});

function getCommandTreeCommands(m: RenderMessage): string[] {
  return commandTreeCommandsById.value.get(m.id) ?? [];
}

function getCommandTreeShownCount(m: RenderMessage): number {
  if (typeof m.commandsShown === "number" && Number.isFinite(m.commandsShown) && m.commandsShown >= 0) return m.commandsShown;
  return getCommandTreeCommands(m).length;
}

function getCommandTreeTotalCount(m: RenderMessage): number {
  const shown = getCommandTreeShownCount(m);
  if (typeof m.commandsTotal === "number" && Number.isFinite(m.commandsTotal) && m.commandsTotal >= 0) return m.commandsTotal;
  return shown;
}

function hasCommandTreeOverflow(m: RenderMessage): boolean {
  return getCommandTreeTotalCount(m) > getCommandTreeShownCount(m);
}

function isCommandTreeOpen(id: string, commandsCount: number): boolean {
  void commandsCount;
  return openCommandTrees.value.has(id);
}

function toggleCommandTree(id: string): void {
  const next = new Set(openCommandTrees.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  openCommandTrees.value = next;
}

function isExecuteExpanded(id: string): boolean {
  return expandedExecuteIds.value.has(id);
}

function toggleExecuteExpanded(id: string): void {
  const next = new Set(expandedExecuteIds.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  expandedExecuteIds.value = next;
}

function isThoughtExpanded(m: RenderMessage): boolean {
  if (m.streaming) {
    return !collapsedStreamingThoughtIds.value.has(m.id);
  }
  return expandedThoughtIds.value.has(m.id);
}

function toggleThoughtExpanded(m: RenderMessage): void {
  if (m.streaming) {
    const next = new Set(collapsedStreamingThoughtIds.value);
    if (next.has(m.id)) next.delete(m.id);
    else next.add(m.id);
    collapsedStreamingThoughtIds.value = next;
    return;
  }
  const next = new Set(expandedThoughtIds.value);
  if (next.has(m.id)) next.delete(m.id);
  else next.add(m.id);
  expandedThoughtIds.value = next;
}

function thoughtPreviewSnippet(content: unknown): string {
  const firstLine = String(content ?? "")
    .split("\n")
    .map((line) => line.trim())
    .find(Boolean) ?? "";
  return firstLine.length > 96 ? `${firstLine.slice(0, 96)}…` : firstLine;
}

function subagentToolHasBody(m: ChatMessage): boolean {
  const meta = m.commandMeta;
  if (!meta) return false;
  return Boolean(String(meta.detail ?? "").trim() || String(meta.output ?? "").trim());
}

function isSubagentStepRunning(m: ChatMessage): boolean {
  const status = String(m.commandMeta?.status ?? "").trim().toLowerCase();
  return status === "running" || status === "in_progress";
}

function isSubagentStepFailed(m: ChatMessage): boolean {
  const status = String(m.commandMeta?.status ?? "").trim().toLowerCase();
  if (status === "failed") return true;
  return typeof m.commandMeta?.exitCode === "number" && m.commandMeta.exitCode !== 0;
}

function isSubagentStepShellCommand(kind: string | undefined): boolean {
  const normalized = String(kind ?? "").trim().toLowerCase();
  return normalized === "command" || normalized === "execute" || normalized === "shell";
}

function formatSubagentStepLine(m: ChatMessage): { verb: string; target: string; raw: string } {
  const meta = m.commandMeta;
  const rawTitle = String(meta?.title ?? m.content ?? "").trim();
  if (isSubagentStepShellCommand(meta?.kind)) {
    const distilled = distillExecuteCommand(rawTitle);
    if (distilled.verb) {
      return { verb: distilled.verb, target: distilled.target, raw: distilled.raw || rawTitle };
    }
  }
  const kindLabel = subagentToolKindLabel(meta?.kind);
  const kindPrefixRe = new RegExp(`^${kindLabel}\\s+`, "i");
  const target = rawTitle.replace(kindPrefixRe, "").trim();
  return {
    verb: kindLabel,
    target: target || rawTitle,
    raw: rawTitle || kindLabel,
  };
}

type SubagentToolGroupDisplay = {
  items: ChatMessage[];
  isSingle: boolean;
  running: boolean;
  failed: boolean;
  exitCode: number | null;
  summaryText: string;
  activeLine: { verb: string; target: string; raw: string };
  canExpand: boolean;
  transitionKey: string;
};

function subagentToolGroupFor(m: RenderMessage): SubagentToolGroupDisplay {
  const items = Array.isArray(m.stackItems) && m.stackItems.length > 0 ? m.stackItems : [m];
  const isSingle = items.length === 1;
  const runningItem = [...items].reverse().find((item) => isSubagentStepRunning(item));
  const failedItem = [...items].reverse().find((item) => isSubagentStepFailed(item));
  const activeItem = runningItem ?? failedItem ?? items[items.length - 1]!;
  const running = Boolean(runningItem);
  const failed = !running && Boolean(failedItem);
  const exitCode =
    failed && typeof failedItem?.commandMeta?.exitCode === "number" && failedItem.commandMeta.exitCode !== 0
      ? failedItem.commandMeta.exitCode
      : null;
  const activeLine = formatSubagentStepLine(activeItem);
  const allShellCommands = items.every((item) => isSubagentStepShellCommand(item.commandMeta?.kind));
  const summaryText =
    !running && !failed && !isSingle
      ? `Ran ${items.length} ${allShellCommands ? "commands" : "steps"}`
      : "";
  const canExpand = isSingle ? subagentToolHasBody(items[0]!) : true;
  const transitionKey = running
    ? `run:${activeLine.verb}:${activeLine.target}:${items.length}`
    : summaryText
      ? `done:group:${items.length}`
      : `done:${activeLine.verb}:${activeLine.target}:${exitCode ?? 0}`;
  return {
    items,
    isSingle,
    running,
    failed,
    exitCode,
    summaryText,
    activeLine,
    canExpand,
    transitionKey,
  };
}

function isSubagentToolGroupExpanded(m: RenderMessage): boolean {
  const group = subagentToolGroupFor(m);
  if (group.isSingle) {
    return isSubagentToolExpanded(group.items[0]!);
  }
  if (expandedSubagentToolGroupIds.value.has(m.id)) return true;
  return group.failed && !collapsedFailedToolIds.value.has(m.id);
}

function toggleSubagentToolGroupExpanded(m: RenderMessage): void {
  const group = subagentToolGroupFor(m);
  if (!group.canExpand) return;
  if (group.isSingle) {
    toggleSubagentToolExpanded(group.items[0]!);
    return;
  }
  const currentlyOpen = isSubagentToolGroupExpanded(m);
  const nextExpanded = new Set(expandedSubagentToolGroupIds.value);
  const nextCollapsed = new Set(collapsedFailedToolIds.value);
  if (currentlyOpen) {
    nextExpanded.delete(m.id);
    if (group.failed) nextCollapsed.add(m.id);
  } else {
    nextExpanded.add(m.id);
    nextCollapsed.delete(m.id);
  }
  expandedSubagentToolGroupIds.value = nextExpanded;
  collapsedFailedToolIds.value = nextCollapsed;
}

function isSubagentToolExpanded(m: ChatMessage): boolean {
  if (expandedSubagentToolIds.value.has(m.id)) return true;
  return isSubagentStepFailed(m) && !collapsedFailedToolIds.value.has(m.id);
}

function toggleSubagentToolExpanded(m: ChatMessage): void {
  if (!subagentToolHasBody(m)) return;
  const currentlyOpen = isSubagentToolExpanded(m);
  const nextExpanded = new Set(expandedSubagentToolIds.value);
  const nextCollapsed = new Set(collapsedFailedToolIds.value);
  if (currentlyOpen) {
    nextExpanded.delete(m.id);
    if (isSubagentStepFailed(m)) nextCollapsed.add(m.id);
  } else {
    nextExpanded.add(m.id);
    nextCollapsed.delete(m.id);
  }
  expandedSubagentToolIds.value = nextExpanded;
  collapsedFailedToolIds.value = nextCollapsed;
}

function subagentToolKindLabel(kind: string | undefined): string {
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
    default:
      return "Tool";
  }
}

function caretPath(open: boolean): string {
  return open ? "M6 8l4 4 4-4" : "M8 6l4 4-4 4";
}

function shouldShowMsgActions(m: RenderMessage): boolean {
  if (m.role === "system") return false;
  if (m.streaming && String(m.content ?? "").length === 0) return false;
  if (m.kind === "patch" || m.kind === "thought" || m.kind === "divider") return false;
  return true;
}

function shouldUseCompactBubble(m: RenderMessage): boolean {
  return !shouldShowMsgActions(m);
}

function isTurnFailureCard(m: RenderMessage): boolean {
  return m.role === "system" && m.kind === "error" && m.id.startsWith(TURN_FAILURE_CARD_PREFIX);
}

function agentHandoffStatusLabel(status: string | undefined): string {
  switch (status) {
    case "pending": return "等待执行";
    case "running": return "交付中";
    case "delivered": return "已交付";
    case "failed": return "交付失败";
    case "superseded": return "已过期";
    default: return "历史交付";
  }
}

function agentHandoffTarget(m: RenderMessage): string {
  const handoff = m.agentHandoff;
  if (!handoff) return "Reviewer → Acopilot";
  const issue = handoff.issueId ? `Issue #${handoff.issueId}` : "当前 Issue";
  const pr = handoff.prNumber ? ` · PR #${handoff.prNumber}` : "";
  return `${issue}${pr}`;
}

function agentHandoffIssueUrl(m: RenderMessage): string {
  const value = String(m.agentHandoff?.issueUrl ?? "").trim();
  return value.startsWith("https://github.com/") ? value : "";
}

function shortSha(value: string | undefined): string {
  return String(value ?? "").trim().slice(0, 12);
}

function getTurnFailureForUser(message: RenderMessage): RenderMessage | null {
  if (message.role !== "user") return null;
  // The card id embeds its user message id, so the retry control follows the
  // turn that failed no matter where the card sits in the loaded window.
  const failure = loadedMessages.value.find((m) => m.id === turnFailureCardId(message.id));
  return failure && isTurnFailureCard(failure) ? failure : null;
}

function retryUserTurn(message: RenderMessage): void {
  const failure = getTurnFailureForUser(message);
  if (failure) {
    emit("retryMessage", failure);
    return;
  }
  if (message.role === "user" && message.deliveryState === "unconfirmed") {
    emit("retryMessage", message);
  }
}

const ASSISTANT_BUBBLE_TINTS = ["purple", "blue", "green", "amber", "pink"] as const;
type AssistantBubbleTint = typeof ASSISTANT_BUBBLE_TINTS[number];

// Keep tint selection independent of transcript order as history is loaded.
function hashMessageId(id: string): number {
  let hash = 2166136261;
  for (let index = 0; index < id.length; index += 1) {
    hash ^= id.charCodeAt(index);
    hash = Math.imul(hash, 16777619);
  }
  return hash >>> 0;
}

function getAssistantTint(m: RenderMessage): AssistantBubbleTint | undefined {
  if (m.role !== "assistant" || m.kind !== "text" || m.id === LIVE_STEP_MESSAGE_ID) return undefined;
  const tintIndex = hashMessageId(m.id) % ASSISTANT_BUBBLE_TINTS.length;
  return ASSISTANT_BUBBLE_TINTS[tintIndex];
}
</script>

<template>
  <div
    ref="messageListEl"
    class="messageList"
    :data-total-messages="renderMessages.length"
    :data-loaded-messages="loadedMessages.length"
    :data-loaded-start="loadedStart"
  >
    <div v-if="messages.length === 0" class="chat-empty">
      <span>{{ subagentView ? "暂无子会话消息…" : "直接开始对话…" }}</span>
    </div>
    <div
      v-if="hasEarlierMessages"
      class="messageHistorySentinel"
      data-testid="load-earlier-sentinel"
    >
      <span v-if="loadingOlderHistory" class="messageHistoryLoading" data-testid="load-earlier-loading">
        加载更早消息…
      </span>
      <button
        v-else
        type="button"
        class="messageHistoryAction"
        data-testid="load-earlier-button"
        :disabled="loadedStart === 0 && !canLoadOlderHistory"
        @click="void onLoadOlderClick()"
      >
        加载更早消息
      </button>
    </div>
    <template v-for="(m, messageIndex) in loadedMessages" :key="m.id">
      <div
        v-if="!isTurnFailureCard(m)"
        class="msg"
        :data-id="m.id"
        :data-role="m.role"
        :data-kind="m.kind"
        :data-delivery-state="m.deliveryState || undefined"
        :data-tint="getAssistantTint(m)"
      >
        <div v-if="subagentView && m.kind === 'thought'" class="subagentThoughtCard" data-testid="subagent-thought-block">
          <button
            type="button"
            class="subagentThoughtHeader"
            :aria-expanded="isThoughtExpanded(m)"
            :data-testid="`subagent-thought-toggle-${m.id}`"
            @click="toggleThoughtExpanded(m)"
          >
            <span class="command-caret" aria-hidden="true">
              <svg width="13" height="13" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <path :d="caretPath(isThoughtExpanded(m))" />
              </svg>
            </span>
            <span class="subagentThoughtLabel">思考过程</span>
            <span v-if="!isThoughtExpanded(m) && thoughtPreviewSnippet(m.content)" class="subagentThoughtPreview">
              {{ thoughtPreviewSnippet(m.content) }}
            </span>
            <span v-if="m.streaming" class="thoughtSpinner" aria-label="Thinking..."></span>
          </button>
          <div v-if="isThoughtExpanded(m)" class="subagentThoughtBody" :data-testid="`subagent-thought-body-${m.id}`">
            <MarkdownContent :content="m.content" />
          </div>
        </div>
        <div
          v-else-if="subagentView && m.kind === 'command' && m.commandMeta"
          :class="[
            'bubble',
            'bubble--compact',
            'execute-block',
            'subagentToolGroup',
            subagentToolGroupFor(m).running
              ? 'execute-block--running'
              : subagentToolGroupFor(m).failed
                ? 'execute-block--failed'
                : 'execute-block--done',
            { 'execute-block--expandable': subagentToolGroupFor(m).canExpand },
          ]"
          :data-tool-id="subagentToolGroupFor(m).isSingle ? m.commandMeta.id : undefined"
          data-testid="subagent-tool-group"
        >
          <component
            :is="subagentToolGroupFor(m).canExpand ? 'button' : 'div'"
            :type="subagentToolGroupFor(m).canExpand ? 'button' : undefined"
            class="execute-header"
            :class="{ 'execute-header--toggle': subagentToolGroupFor(m).canExpand }"
            :aria-expanded="subagentToolGroupFor(m).canExpand ? isSubagentToolGroupExpanded(m) : undefined"
            :data-testid="
              subagentToolGroupFor(m).isSingle
                ? `subagent-tool-toggle-${m.commandMeta.id ?? m.id}`
                : 'subagent-tool-group-toggle'
            "
            @click="subagentToolGroupFor(m).canExpand ? toggleSubagentToolGroupExpanded(m) : undefined"
          >
            <div class="execute-left">
              <span
                v-if="subagentToolGroupFor(m).running"
                class="execute-spinner"
                role="status"
                aria-label="Running..."
                data-testid="execute-spinner"
              >
                <span class="execute-spinner-ring" aria-hidden="true" />
              </span>
              <span
                v-else-if="subagentToolGroupFor(m).failed"
                class="execute-status-icon execute-status-icon--failed"
                aria-hidden="true"
              >×</span>
              <span
                v-else
                class="execute-status-icon execute-status-icon--done"
                aria-hidden="true"
              >✓</span>
              <div
                class="execute-cmd"
                :data-message-id="m.id"
                :title="subagentToolGroupFor(m).activeLine.raw"
              >
                <span
                  :key="subagentToolGroupFor(m).transitionKey"
                  class="execute-cmd-line"
                  :class="{ 'execute-cmd-line--summary': !subagentToolGroupFor(m).running }"
                >
                  <template v-if="subagentToolGroupFor(m).summaryText">
                    <span class="execute-cmd-summary">{{ subagentToolGroupFor(m).summaryText }}</span>
                  </template>
                  <template v-else>
                    <span class="execute-cmd-verb">{{ subagentToolGroupFor(m).activeLine.verb }}</span>
                    <template v-if="subagentToolGroupFor(m).activeLine.target">
                      {{ " " }}<span class="execute-cmd-target">{{ subagentToolGroupFor(m).activeLine.target }}</span>
                    </template>
                  </template>
                  <template v-if="subagentToolGroupFor(m).exitCode !== null">
                    {{ " " }}<span class="execute-exit-badge" data-testid="execute-exit-badge">exit {{ subagentToolGroupFor(m).exitCode }}</span>
                  </template>
                </span>
              </div>
              <span
                v-if="subagentToolGroupFor(m).running && subagentToolGroupFor(m).items.length > 1"
                class="execute-step-index"
                data-testid="execute-step-index"
              >#{{ subagentToolGroupFor(m).items.length }}</span>
              <span
                v-else-if="subagentToolGroupFor(m).canExpand"
                class="execute-chevron"
                :class="{ 'execute-chevron--open': isSubagentToolGroupExpanded(m) }"
                aria-hidden="true"
              >▸</span>
            </div>
          </component>

          <!-- Single-step body directly underneath when expanded -->
          <div
            v-if="subagentToolGroupFor(m).isSingle && subagentToolHasBody(m) && isSubagentToolGroupExpanded(m)"
            class="subagentToolBody subagentToolBody--compact"
            :data-testid="`subagent-tool-body-${m.commandMeta.id ?? m.id}`"
          >
            <div v-if="m.commandMeta.detail" class="subagentToolDetail">{{ m.commandMeta.detail }}</div>
            <pre v-if="m.commandMeta.output" class="subagentToolOutput">{{ m.commandMeta.output }}</pre>
          </div>

          <!-- Multi-step compact history list when expanded -->
          <div
            v-else-if="!subagentToolGroupFor(m).isSingle && isSubagentToolGroupExpanded(m)"
            class="execute-history-list subagentToolHistoryList"
            data-testid="subagent-tool-history-list"
          >
            <div
              v-for="(stepMsg, stepIdx) in subagentToolGroupFor(m).items"
              :key="stepMsg.id"
              class="subagentToolStepItem"
              :data-tool-id="stepMsg.commandMeta?.id"
              data-testid="subagent-tool-card"
            >
              <component
                :is="subagentToolHasBody(stepMsg) ? 'button' : 'div'"
                :type="subagentToolHasBody(stepMsg) ? 'button' : undefined"
                class="subagentToolStepRow"
                :class="{ 'subagentToolStepRow--toggle': subagentToolHasBody(stepMsg) }"
                :aria-expanded="subagentToolHasBody(stepMsg) ? isSubagentToolExpanded(stepMsg) : undefined"
                :data-testid="`subagent-tool-toggle-${stepMsg.commandMeta?.id ?? stepMsg.id}`"
                @click="subagentToolHasBody(stepMsg) ? toggleSubagentToolExpanded(stepMsg) : undefined"
              >
                <span class="execute-history-index">{{ stepIdx + 1 }}</span>
                <span
                  v-if="isSubagentStepRunning(stepMsg)"
                  class="execute-spinner execute-spinner--sm"
                  aria-hidden="true"
                >
                  <span class="execute-spinner-ring execute-spinner-ring--sm" />
                </span>
                <span
                  v-else-if="isSubagentStepFailed(stepMsg)"
                  class="execute-status-icon execute-status-icon--failed"
                  aria-hidden="true"
                >×</span>
                <span
                  v-else
                  class="execute-status-icon execute-status-icon--done"
                  aria-hidden="true"
                >✓</span>
                <span class="execute-history-text" :title="formatSubagentStepLine(stepMsg).raw">
                  <span class="execute-cmd-verb">{{ formatSubagentStepLine(stepMsg).verb }}</span>
                  <template v-if="formatSubagentStepLine(stepMsg).target">
                    {{ " " }}<span class="execute-cmd-target">{{ formatSubagentStepLine(stepMsg).target }}</span>
                  </template>
                </span>
                <span
                  v-if="typeof stepMsg.commandMeta?.exitCode === 'number' && stepMsg.commandMeta.exitCode !== 0"
                  class="execute-exit-badge"
                >exit {{ stepMsg.commandMeta.exitCode }}</span>
                <span
                  v-if="subagentToolHasBody(stepMsg)"
                  class="execute-chevron"
                  :class="{ 'execute-chevron--open': isSubagentToolExpanded(stepMsg) }"
                  aria-hidden="true"
                >▸</span>
              </component>
              <div
                v-if="subagentToolHasBody(stepMsg) && isSubagentToolExpanded(stepMsg)"
                class="subagentToolBody subagentToolBody--nested"
                :data-testid="`subagent-tool-body-${stepMsg.commandMeta?.id ?? stepMsg.id}`"
              >
                <div v-if="stepMsg.commandMeta?.detail" class="subagentToolDetail">{{ stepMsg.commandMeta.detail }}</div>
                <pre v-if="stepMsg.commandMeta?.output" class="subagentToolOutput">{{ stepMsg.commandMeta.output }}</pre>
              </div>
            </div>
          </div>
        </div>
        <div
          v-else-if="subagentView && m.kind === 'patch' && m.patch && buildPatchRows(m).length > 0"
          class="patchCard subagentStandalonePatch"
          data-testid="subagent-patch-card"
        >
          <div v-for="(row, rowIdx) in buildPatchRows(m)" :key="row.key" class="patchCardRow">
            <div class="patchCardHeader">
              <div class="patchCardSummary">
                <div class="patchCardTitle" :title="patchRowTitle(row)">{{ patchRowTitle(row) }}</div>
                <div v-if="patchRowMeta(row)" class="patchCardMeta" v-html="patchRowMeta(row)"></div>
              </div>
              <button
                v-if="row.diff"
                class="patchCardToggle"
                type="button"
                :aria-expanded="isPatchExpanded(m.id, row.key)"
                :data-testid="`patch-toggle-${m.id}-${rowIdx}`"
                @click.stop="togglePatchExpanded(m.id, row.key)"
              >
                {{ isPatchExpanded(m.id, row.key) ? "收起" : "展开" }}
              </button>
            </div>
            <div v-if="row.diff && isPatchExpanded(m.id, row.key)" class="patchCardBody">
              <pre class="patchCardDiff" v-html="renderPatchDiffHtml(row.diff)"></pre>
            </div>
          </div>
          <div v-if="m.patch?.truncated" class="patchCardNote">Diff 已截断，避免刷屏。</div>
        </div>
        <div v-else-if="m.kind === 'command'" class="command-block">
        <button
          class="command-tree-header"
          type="button"
          aria-label="Toggle commands"
          :aria-expanded="isCommandTreeOpen(m.id, getCommandTreeCommands(m).length)"
          @click="toggleCommandTree(m.id)"
        >
          <span v-if="getCommandTreeCommands(m).length > 0" class="command-caret" aria-hidden="true">
            <svg
              width="14"
              height="14"
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <path :d="caretPath(isCommandTreeOpen(m.id, getCommandTreeCommands(m).length))" />
            </svg>
          </span>
          <span class="prompt-tag">执行</span>
          <span class="command-count">
            {{ getCommandTreeTotalCount(m) }} 条命令<span v-if="hasCommandTreeOverflow(m)">（显示最近 {{ getCommandTreeShownCount(m) }} 条）</span>
          </span>
        </button>
        <div v-if="isCommandTreeOpen(m.id, getCommandTreeCommands(m).length)" class="command-tree">
          <div v-for="(cmd, cIdx) in getCommandTreeCommands(m)" :key="cIdx" class="command-tree-item">
            <span class="command-tree-branch">├─</span>
            <span class="command-cmd">{{ cmd }}</span>
          </div>
        </div>
        </div>
        <div
          v-else-if="m.kind === 'execute'"
          :class="[
            'bubble',
            'bubble--compact',
            'execute-block',
            m.streaming
              ? 'execute-block--running'
              : executeDisplayFor(m).exitCode !== null
                ? 'execute-block--failed'
                : 'execute-block--done',
            { 'execute-block--expandable': executeDisplayFor(m).canExpand },
          ]"
        >
        <component
          :is="executeDisplayFor(m).canExpand ? 'button' : 'div'"
          :type="executeDisplayFor(m).canExpand ? 'button' : undefined"
          class="execute-header"
          :class="{ 'execute-header--toggle': executeDisplayFor(m).canExpand }"
          :aria-expanded="executeDisplayFor(m).canExpand ? isExecuteExpanded(m.id) : undefined"
          :data-testid="executeDisplayFor(m).canExpand ? 'execute-expand-toggle' : undefined"
          @click="executeDisplayFor(m).canExpand ? toggleExecuteExpanded(m.id) : undefined"
        >
          <div class="execute-left">
            <span
              v-if="m.streaming"
              class="execute-spinner"
              role="status"
              aria-label="Running..."
              data-testid="execute-spinner"
            >
              <span class="execute-spinner-ring" aria-hidden="true" />
            </span>
            <span
              v-else-if="executeDisplayFor(m).exitCode !== null"
              class="execute-status-icon execute-status-icon--failed"
              aria-hidden="true"
            >×</span>
            <span
              v-else
              class="execute-status-icon execute-status-icon--done"
              aria-hidden="true"
            >✓</span>
            <div
              class="execute-cmd"
              :data-message-id="m.id"
              :title="executeDisplayFor(m).raw"
            >
              <span
                :key="executeDisplayFor(m).transitionKey"
                class="execute-cmd-line"
                :class="{ 'execute-cmd-line--summary': !m.streaming }"
              >
                <template v-if="executeDisplayFor(m).multiCommandSummary">
                  <span class="execute-cmd-summary">Ran {{ executeDisplayFor(m).commandCount }} commands</span>
                </template>
                <template v-else>
                  <span class="execute-cmd-verb">{{ executeDisplayFor(m).distilled.verb }}</span>
                  <template v-if="executeDisplayFor(m).distilled.target">
                    {{ " " }}<span class="execute-cmd-target">{{ executeDisplayFor(m).distilled.target }}</span>
                  </template>
                </template>
                <template v-if="!m.streaming && executeDisplayFor(m).exitCode !== null">
                  {{ " " }}<span class="execute-exit-badge" data-testid="execute-exit-badge">exit {{ executeDisplayFor(m).exitCode }}</span>
                </template>
              </span>
            </div>
            <span
              v-if="m.streaming && executeDisplayFor(m).commandCount > 1"
              class="execute-step-index"
              data-testid="execute-step-index"
            >#{{ executeDisplayFor(m).commandCount }}</span>
            <span
              v-else-if="executeDisplayFor(m).canExpand"
              class="execute-chevron"
              :class="{ 'execute-chevron--open': isExecuteExpanded(m.id) }"
              aria-hidden="true"
            >▸</span>
          </div>
        </component>
        <div
          v-if="executeDisplayFor(m).canExpand && isExecuteExpanded(m.id)"
          class="execute-history-list"
          data-testid="execute-history-list"
        >
          <div
            v-for="(entry, hIdx) in executeDisplayFor(m).history"
            :key="`${m.id}:h:${hIdx}`"
            class="execute-history-row"
            :title="entry.raw"
          >
            <span class="execute-history-index">{{ hIdx + 1 }}</span>
            <span class="execute-history-text">
              <span class="execute-cmd-verb">{{ entry.verb }}</span>
              <template v-if="entry.target">
                {{ " " }}<span class="execute-cmd-target">{{ entry.target }}</span>
              </template>
            </span>
          </div>
          <div
            v-if="executeDisplayFor(m).commandCount > executeDisplayFor(m).history.length"
            class="execute-history-note"
          >
            显示最近 {{ executeDisplayFor(m).history.length }} / {{ executeDisplayFor(m).commandCount }} 条命令
          </div>
        </div>
        </div>
        <div v-else-if="m.kind === 'divider'" class="sessionBoundaryDivider" data-testid="session-boundary-divider">
        <div class="sessionBoundaryLine">
          <span class="sessionBoundaryTag">⚡ New Session Initialized</span>
        </div>
        <div class="sessionBoundaryNotice">
          {{ m.content || "Previous messages above are retained for review only and are NOT injected into model prompt context." }}
        </div>
        </div>
        <SubagentCard
          v-else-if="m.kind === 'subagent' && m.subagent"
          :subagent="m.subagent"
          :server-clock-offset-ms="serverClockOffsetMs"
          @open-subagent="emit('openSubagent', $event)"
        />
        <div
          v-else-if="m.kind === 'agent_handoff'"
          class="agentHandoffCard"
          :data-status="m.agentHandoff?.status ?? 'unknown'"
          :data-message-id="m.agentHandoff?.messageId"
          data-testid="agent-handoff-card"
        >
          <div class="agentHandoffHeader">
            <span class="agentHandoffRoute">Reviewer <span aria-hidden="true">→</span> Acopilot</span>
            <span class="agentHandoffStatus">{{ agentHandoffStatusLabel(m.agentHandoff?.status) }}</span>
          </div>
          <div class="agentHandoffTitle">
            <a
              v-if="agentHandoffIssueUrl(m)"
              :href="agentHandoffIssueUrl(m)"
              target="_blank"
              rel="noopener noreferrer"
            >{{ agentHandoffTarget(m) }}</a>
            <span v-else>{{ agentHandoffTarget(m) }}</span>
          </div>
          <div v-if="m.agentHandoff?.issueTitle" class="agentHandoffIssue">{{ m.agentHandoff.issueTitle }}</div>
          <div v-if="m.agentHandoff?.headSha" class="agentHandoffMeta">
            head {{ shortSha(m.agentHandoff.headSha) }}
            <span v-if="m.agentHandoff?.baseSha"> · base {{ shortSha(m.agentHandoff.baseSha) }}</span>
          </div>
          <div class="agentHandoffBody"><MarkdownContent :content="m.content" /></div>
          <div v-if="m.agentHandoff?.lastError" class="agentHandoffError">{{ m.agentHandoff.lastError }}</div>
          <button
            v-if="m.agentHandoff?.status === 'failed' && m.agentHandoff?.messageId"
            class="agentHandoffRetry"
            type="button"
            data-testid="agent-handoff-retry"
            @click.stop="emit('retryAgentHandoff', m.agentHandoff.messageId)"
          >重试交付</button>
        </div>
        <div
          v-else
          :class="[
            'bubble',
            {
              'bubble--compact': shouldUseCompactBubble(m),
              'bubble--retryNotice': m.kind === 'error' && (m.retryCount ?? 0) > 0,
            },
          ]"
        >
          <span v-if="m.kind === 'error' && (m.retryCount ?? 0) > 0" class="retryBadge">x{{ m.retryCount }}</span>
        <div v-if="m.role === 'assistant' && m.kind === 'text' && m.streaming && String(m.content ?? '').length === 0" class="typing" aria-label="AI is thinking">
          <span class="thinkingLabel">thinking</span>
          <ThinkingDots />
        </div>
        <div v-else-if="isLiveStepRenderMessage(m)" class="liveStep">
          <div
            class="liveStepBody"
            :data-expanded="String(liveStepExpanded)"
            :data-outline-only="String(!liveStepExpanded && liveStepOutlineItems.length > 0)"
            :data-trivial-outline="String(liveStepCollapsedTrivialOutline)"
            :class="{ 'liveStepBody--clamped': liveStepHasOverflow && !liveStepExpanded && liveStepCanToggleExpanded }"
          >
            <MarkdownContent :content="m.content" />
            <div v-if="!liveStepExpanded && liveStepOutlineItems.length > 0" class="liveStepOutline" aria-hidden="true">
              <div v-for="(title, idx) in liveStepOutlineItems" :key="idx" class="liveStepOutlineItem" :title="title">
                <span class="liveStepOutlineBullet" aria-hidden="true">•</span>
                <span class="liveStepOutlineText">{{ title }}</span>
              </div>
              <div v-if="liveStepOutlineHiddenCount > 0" class="liveStepOutlineMore">+{{ liveStepOutlineHiddenCount }} 条</div>
            </div>
          </div>
          <div v-if="liveStepCanToggleExpanded" class="liveStepToggleRow">
            <button class="liveStepToggleBtn" type="button" :aria-expanded="liveStepExpanded" @click.stop="emit('toggleLiveStepExpanded')">
              {{ liveStepExpanded ? "收起" : "展开" }}
            </button>
          </div>
        </div>
          <div v-else>
            <template v-if="m.role === 'user'">
              <MarkdownContent
                v-if="userMessageText(m.content)"
                :content="userMessageText(m.content)"
              />
              <div
                v-if="userMessageAttachments(m.content).length"
                class="msgAttachmentGrid"
                :class="{ 'msgAttachmentGrid--single': userMessageAttachments(m.content).length === 1 }"
                data-testid="msg-attachment-grid"
              >
                <button
                  v-for="(att, attIdx) in userMessageAttachments(m.content)"
                  :key="attIdx"
                  type="button"
                  class="msgAttachmentThumb"
                  :title="att.alt || `附件图片 ${attIdx + 1}`"
                  :aria-label="att.alt || `附件图片 ${attIdx + 1}`"
                  :data-testid="`msg-attachment-thumb-${attIdx}`"
                  @click="openMessageImageViewer(userMessageAttachments(m.content), attIdx)"
                >
                  <img
                    :src="att.url"
                    :alt="att.alt || ''"
                    :width="att.width"
                    :height="att.height"
                    :style="att.width && att.height ? { aspectRatio: `${att.width} / ${att.height}` } : undefined"
                    class="msgAttachmentImg"
                  />
                </button>
              </div>
            </template>
            <template v-else>
              <MarkdownContent :content="m.content" />
            </template>
            <div v-if="m.patch && buildPatchRows(m).length > 0" class="patchCard foldedPatch">
              <div v-for="(row, rowIdx) in buildPatchRows(m)" :key="row.key" class="patchCardRow">
                <div class="patchCardHeader">
                  <div class="patchCardSummary">
                    <div class="patchCardTitle" :title="patchRowTitle(row)">{{ patchRowTitle(row) }}</div>
                    <div v-if="patchRowMeta(row)" class="patchCardMeta" v-html="patchRowMeta(row)"></div>
                  </div>
                  <button
                    v-if="row.diff"
                    class="patchCardToggle"
                    type="button"
                    :aria-expanded="isPatchExpanded(m.id, row.key)"
                    :data-testid="`patch-toggle-${m.id}-${rowIdx}`"
                    @click.stop="togglePatchExpanded(m.id, row.key)"
                  >
                    {{ isPatchExpanded(m.id, row.key) ? "收起" : "展开" }}
                  </button>
                </div>
                <div v-if="row.diff && isPatchExpanded(m.id, row.key)" class="patchCardBody">
                  <pre class="patchCardDiff" v-html="renderPatchDiffHtml(row.diff)"></pre>
                </div>
              </div>
              <div v-if="m.patch?.truncated" class="patchCardNote">Diff 已截断，避免刷屏。</div>
            </div>
          </div>
          <div v-if="shouldShowMsgActions(m)" class="msgActions">
          <span v-if="m.ts" class="msgTime">{{ formatMessageTs(m.ts) }}</span>
          <span
            v-if="m.role === 'user' && m.deliveryState === 'sending'"
            class="msgDeliveryBadge msgDeliveryBadge--sending"
            data-testid="msg-delivery-status"
          >发送中…</span>
          <span
            v-else-if="m.role === 'user' && m.deliveryState === 'unconfirmed'"
            class="msgDeliveryBadge msgDeliveryBadge--unconfirmed"
            data-testid="msg-delivery-status"
          >未送达</span>
          <button
            v-if="m.role === 'user' && (getTurnFailureForUser(m) || m.deliveryState === 'unconfirmed')"
            class="turnFailureRetryBtn"
            type="button"
            data-testid="inline-turn-retry"
            :aria-label="m.deliveryState === 'unconfirmed' ? '重新发送' : 'Retry message'"
            :title="m.deliveryState === 'unconfirmed' ? '重新发送' : 'Retry'"
            @click="retryUserTurn(m)"
          >
            <svg
              width="14"
              height="14"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <path d="M20 11a8.1 8.1 0 0 0-15.5-2M4 5v4h4" />
              <path d="M4 13a8.1 8.1 0 0 0 15.5 2M20 19v-4h-4" />
            </svg>
          </button>
          <button class="msgCopyBtn" type="button" aria-label="复制消息" @click="emit('copyMessage', m)">
            <svg
              v-if="copiedMessageId === m.id"
              width="14"
              height="14"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <path d="M20 6L9 17l-5-5" />
            </svg>
            <svg
              v-else
              width="14"
              height="14"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="1.75"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <rect x="9" y="9" width="11" height="11" rx="2" />
              <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
            </svg>
          </button>
          </div>
        </div>
      </div>
      <div
        v-if="!isTurnFailureCard(m) && turnDurationLabel(m)"
        class="turnDurationRow"
        :class="{
          'turnDurationRow--running': m.turnTiming?.status === 'running',
          'turnDurationRow--stopped': m.turnTiming?.status === 'stopped',
          'turnDurationRow--failed': m.turnTiming?.status === 'failed',
        }"
        :data-status="m.turnTiming?.status"
        :data-turn-id="m.id"
        data-testid="turn-duration-row"
      >
        <span v-if="m.turnTiming?.status === 'running'" class="turnDurationDot" aria-hidden="true"></span>
        <span class="turnDurationText">{{ turnDurationLabel(m) }}</span>
      </div>
    </template>
    <MainChatPendingImageViewer
      v-if="messageImageViewerOpen"
      :previews="messageImageViewerPreviews"
      @close="messageImageViewerOpen = false"
    />
  </div>
</template>

<style scoped>
.chat-empty {
  padding: 18px;
  text-align: center;
  color: var(--muted-2);
  font-size: 14px;
}

.messageHistorySentinel {
  min-height: 1px;
  display: flex;
  justify-content: center;
}

.messageHistoryLoading {
  padding: 6px 12px 12px;
  font-size: 12px;
  color: var(--muted-2);
  user-select: none;
}

.messageHistoryAction {
  appearance: none;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--muted);
  border-radius: 999px;
  padding: 4px 12px;
  margin: 4px 0 10px;
  font-size: 12px;
  line-height: 1.4;
  cursor: pointer;
}

.messageHistoryAction:hover:not(:disabled) {
  color: var(--text);
  border-color: var(--border-strong, var(--border));
}

.messageHistoryAction:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}

/* Loaded rows need real geometry for native prepend anchoring in WebKit.
   The history window bounds mount cost instead of substituting intrinsic heights. */
.msg {
  display: flex;
  margin-bottom: 18px;
  width: 100%;
  max-width: 100%;
  min-width: 0;
  box-sizing: border-box;
  overflow: visible;
  justify-content: flex-start;
}

.msg[data-role="user"] {
  justify-content: flex-end;
  margin-bottom: 8px;
}

.turnDurationRow {
  display: flex;
  align-items: center;
  gap: 6px;
  margin: -2px 0 10px 4px;
  font-size: 12px;
  line-height: 1.35;
  color: var(--github-muted, #64748b);
  font-variant-numeric: tabular-nums;
  user-select: none;
}

.turnDurationRow--running {
  color: var(--github-muted, #475569);
}

.turnDurationRow--stopped {
  color: var(--github-muted, #64748b);
}

.turnDurationRow--failed {
  color: var(--danger-text);
}

.turnDurationDot {
  width: 6px;
  height: 6px;
  border-radius: 999px;
  flex: 0 0 auto;
  background: var(--accent, #0969da);
  animation: turnDurationPulse 1.6s ease-in-out infinite;
}

.turnDurationText {
  white-space: nowrap;
}

@keyframes turnDurationPulse {
  0%,
  100% {
    opacity: 0.4;
    transform: scale(0.85);
  }
  50% {
    opacity: 1;
    transform: scale(1);
  }
}

@media (prefers-reduced-motion: reduce) {
  .turnDurationDot {
    animation: none;
    opacity: 0.85;
  }
}

.command-block {
  width: 100%;
  max-width: 100%;
  overflow: hidden;
  border-radius: 12px;
  padding: 8px 14px;
  border: 1px solid var(--github-border);
  background: var(--surface-translucent);
}

.execute-block {
  width: 100%;
  max-width: 100%;
  overflow: hidden;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  display: flex;
  flex-direction: column;
}

.execute-header {
  display: flex;
  align-items: center;
  flex-wrap: nowrap;
  gap: 8px;
  padding: 0;
  flex: 0 0 auto;
  min-width: 0;
  overflow: hidden;
  justify-content: flex-start;
  text-align: left;
}

.execute-left {
  display: flex;
  align-items: center;
  flex-wrap: nowrap;
  gap: 8px;
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
}

.execute-header--toggle {
  width: 100%;
  border: 0;
  padding: 0;
  margin: 0;
  background: transparent;
  color: inherit;
  font: inherit;
  cursor: pointer;
}

.execute-spinner {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 14px;
  height: 14px;
  flex: 0 0 auto;
}

.execute-spinner-ring {
  display: block;
  width: 13px;
  height: 13px;
  border-radius: 50%;
  border: 2px solid color-mix(in srgb, var(--accent, #0969da) 24%, transparent);
  border-top-color: var(--accent, #0969da);
  box-sizing: border-box;
  animation: execute-ring-spin 0.75s linear infinite;
  will-change: transform;
}

@keyframes execute-ring-spin {
  to {
    transform: rotate(360deg);
  }
}

@keyframes execute-ring-pulse {
  0%,
  100% {
    opacity: 1;
  }

  50% {
    opacity: 0.35;
  }
}

.execute-chevron {
  flex: 0 0 auto;
  font-size: 11px;
  color: var(--muted-2);
  transition: transform 0.15s ease;
}

.execute-chevron--open {
  transform: rotate(90deg);
}

.execute-history-list {
  margin-top: 8px;
  padding-top: 7px;
  border-top: 1px solid var(--border);
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.execute-history-row {
  display: flex;
  align-items: baseline;
  gap: 7px;
  font-size: 12px;
  line-height: 1.4;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  min-width: 0;
}

.execute-history-index {
  flex: 0 0 auto;
  min-width: 16px;
  font-size: 10.5px;
  color: var(--muted-2);
  font-variant-numeric: tabular-nums;
}

.execute-history-text {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.execute-history-note {
  margin-top: 2px;
  font-size: 11px;
  color: var(--muted-2);
}

.execute-status-icon {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 1ch;
  flex: 0 0 auto;
  font-size: 13px;
  font-weight: 700;
  line-height: 1;
}

.execute-status-icon--done {
  color: var(--success);
}

.execute-status-icon--failed {
  color: var(--danger-text);
}

.execute-cmd {
  display: flex;
  align-items: baseline;
  font-size: 13px;
  line-height: 1.4;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  flex: 1 1 0;
  width: 0;
  min-width: 0;
  white-space: nowrap;
  overflow: hidden;
  text-align: left;
  -webkit-mask-image: linear-gradient(to right, #000 0%, #000 calc(100% - 20px), transparent 100%);
  mask-image: linear-gradient(to right, #000 0%, #000 calc(100% - 20px), transparent 100%);
}

.execute-cmd-line {
  display: inline-flex;
  align-items: baseline;
  gap: 6px;
  min-width: 0;
  white-space: nowrap;
  animation: execute-line-enter 160ms ease-out;
}

@keyframes execute-line-enter {
  from {
    opacity: 0;
    transform: translateY(4px);
  }

  to {
    opacity: 1;
    transform: translateY(0);
  }
}

.execute-cmd-verb {
  color: var(--text-strong);
  font-weight: 600;
}

.execute-block--done .execute-cmd-verb {
  color: var(--text-secondary);
  font-weight: 500;
}

.execute-block--failed .execute-cmd-verb {
  color: var(--danger-text-strong);
  font-weight: 600;
}

.execute-cmd-target {
  color: var(--muted);
}

.execute-cmd-summary {
  color: var(--muted);
  font-weight: 500;
}

.execute-exit-badge {
  display: inline-flex;
  align-items: center;
  padding: 0 5px;
  border-radius: 4px;
  font-size: 11px;
  font-weight: 600;
  color: var(--danger-text);
  background: var(--danger-bg-muted);
}

.execute-step-index {
  flex: 0 0 auto;
  font-size: 11px;
  color: var(--muted-2);
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

@media (prefers-reduced-motion: reduce) {
  .execute-spinner-ring {
    animation: execute-ring-pulse 1.6s ease-in-out infinite;
  }

  .execute-cmd-line {
    animation: none;
  }
}

.patchCard {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.patchCardRow {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.patchCardRow + .patchCardRow {
  padding-top: 10px;
  border-top: 1px solid rgba(148, 163, 184, 0.16);
}

.patchCardHeader {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  min-width: 0;
}

.patchCardSummary {
  min-width: 0;
  display: flex;
  align-items: baseline;
  gap: 8px;
  flex-wrap: wrap;
}

.patchCardTitle {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
  font-weight: 800;
  color: var(--text-strong);
}

.patchCardMeta {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
  color: var(--muted);
  white-space: nowrap;
}

.patchCardMeta :deep(.patchCardStatAdd) {
  color: var(--success);
  font-weight: 800;
}

.patchCardMeta :deep(.patchCardStatDel) {
  color: var(--danger-text);
  font-weight: 800;
}

.patchCardMeta :deep(.patchCardStatBinary) {
  color: var(--muted);
  font-weight: 700;
}

.patchCardMetaExtra {
  color: var(--muted);
}

.patchCardToggle {
  flex: 0 0 auto;
  border: 1px solid var(--border-strong);
  background: var(--surface-translucent);
  color: var(--text-strong);
  border-radius: 999px;
  padding: 4px 10px;
  font-size: 12px;
  line-height: 1.2;
  font-weight: 700;
  cursor: pointer;
}

.patchCardToggle:hover {
  background: var(--surface-elevated);
}

.patchCardBody {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.patchCardDiff {
  margin: 0;
  padding: 10px 12px;
  border-radius: 10px;
  border: 1px solid var(--github-border);
  background: var(--github-code-bg);
  color: var(--github-text);
  font-size: 14px;
  line-height: 1.45;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  overflow: auto;
  white-space: pre;
}

.patchCardDiff :deep(.patchCardDiffLine--add) {
  color: var(--success-text);
}

.patchCardDiff :deep(.patchCardDiffLine--del) {
  color: var(--danger-text);
}

.patchCardDiff :deep(.patchCardDiffLine--meta) {
  color: var(--muted);
}

.patchCardDiff :deep(.patchCardDiffLine--hunk) {
  color: var(--diff-hunk-color);
}

.patchCardNote {
  font-size: 12px;
  color: var(--muted);
}

.foldedPatch {
  margin-top: 10px;
  padding-top: 10px;
  border-top: 1px solid rgba(148, 163, 184, 0.2);
}

.command-tree-header {
  width: 100%;
  padding: 4px 0;
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 10px;
  border: none;
  background: transparent;
  cursor: pointer;
  text-align: left;
  font: inherit;
  color: inherit;
}

.command-caret {
  width: 20px;
  height: 20px;
  display: grid;
  place-items: center;
  border: none;
  background: transparent;
  color: var(--muted);
  cursor: inherit;
  padding: 0;
}

.command-tree-header:hover .command-caret {
  color: var(--text-strong);
}

.prompt-tag {
  color: var(--accent);
  font-size: 12px;
  font-weight: 600;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  text-transform: none;
}

.command-count {
  color: var(--muted-2);
  font-size: 12px;
  margin-left: 0;
}

.command-tree {
  padding-left: 8px;
}

.command-tree-item {
  display: flex;
  align-items: flex-start;
  gap: 6px;
  padding: 2px 0;
  max-width: 100%;
  overflow: hidden;
}

.command-tree-branch {
  color: var(--muted-2);
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 14px;
  user-select: none;
  flex-shrink: 0;
}

.command-cmd {
  color: var(--muted);
  font-size: 14px;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  white-space: pre-wrap;
  word-break: break-word;
  overflow-wrap: anywhere;
  min-width: 0;
}

.bubble {
  width: 100%;
  max-width: 100%;
  min-width: 0;
  box-sizing: border-box;
  border-radius: 0;
  padding: 4px 0 24px;
  border: none;
  background: transparent;
  box-shadow: none;
  position: relative;
  overflow: visible;
  overflow-wrap: anywhere;
  word-break: break-word;
}

.bubble--compact {
  padding: 0;
}

.bubble--retryNotice {
  padding-right: 52px;
}

.turnFailureRetryBtn {
  width: 24px;
  height: 24px;
  display: grid;
  place-items: center;
  padding: 0;
  border: none;
  border-radius: 999px;
  background: transparent;
  color: var(--danger-text);
  cursor: pointer;
}

.turnFailureRetryBtn:hover {
  background: var(--danger-bg-muted);
  color: var(--danger-text-strong);
}

.retryBadge {
  position: absolute;
  top: 8px;
  right: 10px;
  min-width: 28px;
  height: 20px;
  padding: 0 7px;
  box-sizing: border-box;
  border-radius: 999px;
  background: var(--orange-banner-bg);
  border: 1px solid var(--orange-banner-border);
  color: var(--orange-banner-text);
  font-size: 12px;
  font-weight: 600;
  line-height: 18px;
  text-align: center;
  white-space: nowrap;
}

.msgActions {
  position: absolute;
  left: 0;
  bottom: 2px;
  display: inline-flex;
  gap: 8px;
  align-items: center;
  opacity: 0.55;
  transition: opacity 120ms ease;
}

.msg:hover .msgActions {
  opacity: 1;
}

.msgCopyBtn {
  width: 30px;
  height: 30px;
  padding: 2px;
  box-sizing: border-box;
  border: none;
  background: transparent;
  color: var(--muted);
  border-radius: 0;
  cursor: pointer;
  display: grid;
  place-items: center;
}

.msgCopyBtn:hover {
  color: var(--text-strong);
}

.msgTime {
  font-size: 12px;
  line-height: 1;
  padding: 2px;
  color: var(--muted-2);
  white-space: nowrap;
  user-select: none;
}

.msg[data-role="user"] .bubble {
  width: fit-content;
  max-width: 78%;
  min-width: 0;
  box-sizing: border-box;
  padding: 9px 14px;
  border: none;
  border-radius: 18px 18px 4px 18px;
  background: var(--bubble-user-bg);
  color: var(--bubble-user-fg);
  overflow: visible;
}

.msg[data-role="user"] .bubble :deep(.md) {
  color: inherit;
}

.msg[data-role="assistant"] .bubble {
  width: 100%;
  max-width: 100%;
  min-width: 0;
  box-sizing: border-box;
  padding: 10px 16px 24px;
  border: 1px solid var(--bubble-tint-purple-border);
  border-radius: 18px;
  box-shadow: var(--shadow-sm);
  background: var(--bubble-tint-purple-bg);
  color: var(--bubble-tint-purple-fg);
  overflow: visible;
}

.msg[data-role="assistant"] .bubble :deep(.md) {
  color: inherit;
}

.msg[data-role="assistant"][data-tint="purple"] .bubble {
  background: var(--bubble-tint-purple-bg);
  border: 1px solid var(--bubble-tint-purple-border);
  color: var(--bubble-tint-purple-fg);
}

.msg[data-role="assistant"][data-tint="blue"] .bubble {
  background: var(--bubble-tint-blue-bg);
  border: 1px solid var(--bubble-tint-blue-border);
  color: var(--bubble-tint-blue-fg);
}

.msg[data-role="assistant"][data-tint="green"] .bubble {
  background: var(--bubble-tint-green-bg);
  border: 1px solid var(--bubble-tint-green-border);
  color: var(--bubble-tint-green-fg);
}

.msg[data-role="assistant"][data-tint="amber"] .bubble {
  background: var(--bubble-tint-amber-bg);
  border: 1px solid var(--bubble-tint-amber-border);
  color: var(--bubble-tint-amber-fg);
}

.msg[data-role="assistant"][data-tint="pink"] .bubble {
  background: var(--bubble-tint-pink-bg);
  border: 1px solid var(--bubble-tint-pink-border);
  color: var(--bubble-tint-pink-fg);
}

.msg[data-id="live-step"] .bubble {
  background: transparent;
  padding: 4px 0 24px;
  border-radius: 0;
  border: none;
  box-shadow: none;
}

.msg[data-id="live-step"] .bubble :deep(.md) {
  color: var(--github-text);
}

.msg[data-role="assistant"] .msgActions {
  left: 16px;
  bottom: 4px;
}

.msg[data-role="system"] .bubble {
  padding: 10px 14px;
  border-radius: 12px;
  border: 1px solid var(--bubble-system-border);
  background: var(--bubble-system-bg);
}

.agentHandoffCard {
  width: min(760px, 100%);
  box-sizing: border-box;
  padding: 14px 16px;
  border: 1px solid var(--handoff-border);
  border-radius: 14px;
  background: var(--handoff-bg);
  color: var(--handoff-fg);
  box-shadow: var(--handoff-shadow);
}

.agentHandoffHeader {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}

.agentHandoffRoute {
  font-size: 12px;
  font-weight: 700;
  letter-spacing: 0.02em;
  color: var(--handoff-route);
}

.agentHandoffStatus {
  padding: 2px 8px;
  border-radius: 999px;
  background: var(--handoff-status-bg);
  color: var(--handoff-route);
  font-size: 11px;
  font-weight: 650;
}

.agentHandoffCard[data-status="running"] .agentHandoffStatus {
  background: var(--handoff-running-bg);
  color: var(--handoff-running-fg);
}

.agentHandoffCard[data-status="delivered"] .agentHandoffStatus {
  background: var(--success-bg-soft);
  color: var(--success-text);
}

.agentHandoffCard[data-status="failed"] .agentHandoffStatus {
  background: var(--danger-bg-muted);
  color: var(--danger-text);
}

.agentHandoffCard[data-status="superseded"] .agentHandoffStatus {
  background: var(--neutral-badge-bg);
  color: var(--neutral-badge-fg);
}

.agentHandoffTitle {
  margin-top: 8px;
  font-size: 14px;
  font-weight: 700;
}

.agentHandoffTitle a {
  color: inherit;
  text-decoration: underline;
  text-underline-offset: 2px;
}

.agentHandoffIssue {
  margin-top: 2px;
  color: var(--handoff-issue);
  font-size: 12px;
}

.agentHandoffMeta {
  margin-top: 6px;
  color: var(--muted);
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 11px;
}

.agentHandoffBody {
  margin-top: 10px;
  color: var(--handoff-body);
  font-size: 13px;
  line-height: 1.55;
}

.agentHandoffError {
  margin-top: 8px;
  padding: 8px 10px;
  border-radius: 8px;
  background: var(--danger-bg-soft);
  color: var(--danger-text-strong);
  font-size: 12px;
}

.agentHandoffRetry {
  margin-top: 10px;
  padding: 5px 10px;
  border: 1px solid var(--danger-border-soft);
  border-radius: 8px;
  background: var(--surface-translucent);
  color: var(--danger-text-strong);
  font-size: 12px;
  font-weight: 650;
  cursor: pointer;
}

.msg[data-kind="error"] .bubble {
  padding: 10px 14px 22px;
  border: 1px solid var(--orange-banner-border);
  border-color: var(--orange-banner-border);
  border-radius: 12px;
  background: var(--orange-banner-bg);
  color: var(--orange-error-fg);
}

.msg[data-kind="error"] .bubble :deep(.md) {
  color: inherit;
}

.msg[data-kind="execute"] .bubble {
  width: 100%;
  max-width: 100%;
  min-width: 0;
  box-sizing: border-box;
  padding: 10px 14px;
  border: none;
  border-radius: 12px;
  background: var(--bubble-execute-bg);
  overflow: hidden;
}

.msg[data-role="user"] .msgActions {
  position: static;
  display: flex;
  flex-wrap: wrap;
  justify-content: flex-start;
  margin-top: 2px;
  gap: 6px;
}

.msg[data-role="user"][data-delivery-state="unconfirmed"] .msgActions,
.msg[data-role="user"][data-delivery-state="sending"] .msgActions {
  opacity: 1;
}

.msgDeliveryBadge {
  display: inline-flex;
  align-items: center;
  padding: 1px 6px;
  border-radius: 999px;
  font-size: 11px;
  font-weight: 600;
  line-height: 1.4;
}

.msgDeliveryBadge--sending {
  color: var(--muted);
  background: var(--surface-translucent);
}

.msgDeliveryBadge--unconfirmed {
  color: var(--danger-text);
  background: var(--danger-bg-muted);
}

.msg[data-role="user"] .msgCopyBtn {
  width: 24px;
  height: 24px;
}

.msg[data-role="user"] .bubble :deep(.md > :last-child) {
  margin-bottom: 0;
}

.msgAttachmentGrid {
  display: grid;
  grid-template-columns: repeat(2, 80px);
  gap: 6px;
  margin-top: 6px;
  width: fit-content;
  max-width: 100%;
}

.msgAttachmentGrid--single {
  grid-template-columns: minmax(0, 160px);
}

.msgAttachmentThumb {
  width: 80px;
  height: 80px;
  border-radius: 8px;
  border: 1px solid var(--border-subtle);
  overflow: hidden;
  padding: 0;
  background: var(--hover-subtle);
  cursor: pointer;
  display: block;
  transition: transform 0.12s ease, box-shadow 0.12s ease;
}

.msgAttachmentGrid--single .msgAttachmentThumb {
  width: 160px;
  height: 160px;
  max-width: 100%;
  max-height: 160px;
}

.msgAttachmentThumb:hover {
  transform: scale(1.02);
  box-shadow: var(--shadow-md);
}

.msgAttachmentThumb:focus-visible {
  outline: none;
  box-shadow: 0 0 0 3px var(--focus-ring);
}

.msgAttachmentImg {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
}

.thoughtCard {
  border-left: 3px solid #8b5cf6;
  background: var(--surface-subtle);
}

.thoughtCardHeader {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 8px;
  background: transparent;
  border: none;
  padding: 0;
  text-align: left;
  cursor: pointer;
  font-size: 13px;
  color: var(--text-secondary);
}

.thoughtCardSummary {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 12px;
  color: var(--muted);
}

.thoughtCardToggleText {
  flex-shrink: 0;
  font-size: 12px;
  color: var(--accent);
  font-weight: 500;
}

.thoughtCardBody {
  margin-top: 8px;
  padding-top: 8px;
  border-top: 1px dashed var(--github-border);
  font-size: 13px;
  color: var(--text-secondary);
}

.msg[data-id="live-step"] .liveStepBody {
  position: relative;
}

.msg[data-id="live-step"] .liveStepBody[data-outline-only="true"] :deep(.md) {
  visibility: hidden;
}

.msg[data-id="live-step"] .liveStepBody[data-trivial-outline="true"] :deep(.md) {
  min-height: 0;
  max-height: none;
}

.msg[data-id="live-step"] .liveStepOutline {
  position: absolute;
  inset: 0;
  display: flex;
  flex-direction: column;
  justify-content: flex-start;
  gap: 2px;
  font-style: italic;
  pointer-events: none;
}

.msg[data-id="live-step"] .liveStepOutlineItem {
  display: flex;
  align-items: baseline;
  gap: 6px;
  min-width: 0;
}

.msg[data-id="live-step"] .liveStepOutlineBullet {
  color: var(--live-step-outline-bullet);
  flex: 0 0 auto;
}

.msg[data-id="live-step"] .liveStepOutlineText {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--live-step-outline-text);
  font-weight: 700;
  min-width: 0;
}

.msg[data-id="live-step"] .liveStepOutlineMore {
  color: var(--live-step-outline-more);
  font-size: 12px;
  font-weight: 650;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.msg[data-id="live-step"] .liveStepBody :deep(.md) {
  font-style: italic;
  max-height: 4.8em;
  max-height: 3lh;
  min-height: 4.8em;
  min-height: 3lh;
  overflow: hidden;
  overscroll-behavior: contain;
}

.msg[data-id="live-step"] .liveStepBody[data-expanded="true"] :deep(.md) {
  max-height: none;
  min-height: 0;
  overflow: visible;
}

.msg[data-id="live-step"] .liveStepBody.liveStepBody--clamped::after {
  content: "";
  position: absolute;
  left: 0;
  right: 0;
  bottom: 0;
  height: 1.6em;
  background: linear-gradient(to bottom, var(--live-step-fade-from), var(--live-step-fade-to));
  pointer-events: none;
}

.msg[data-id="live-step"] .liveStepToggleRow {
  margin-top: 6px;
  display: flex;
  justify-content: flex-end;
}

.msg[data-id="live-step"] .liveStepToggleBtn {
  border: 1px solid var(--github-border);
  background: var(--live-step-btn-bg);
  color: var(--github-muted);
  border-radius: 999px;
  padding: 4px 10px;
  font-size: 12px;
  line-height: 1.2;
  font-weight: 700;
  cursor: pointer;
}

.msg[data-id="live-step"] .liveStepToggleBtn:hover {
  background: var(--live-step-btn-hover-bg);
  color: var(--github-text);
}

.msg[data-kind="command"] .bubble {
  background: var(--surface-translucent);
  border-color: var(--github-border);
}

.typing {
  display: inline-flex;
  align-items: baseline;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 13px;
  line-height: 1;
  color: var(--muted-2);
}

.thinkingLabel {
  font-style: italic;
}

.msg[data-kind="divider"] {
  width: 100%;
  margin: 18px 0;
  display: flex;
  justify-content: center;
  align-items: center;
}

.sessionBoundaryDivider {
  width: 100%;
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 6px;
  user-select: none;
  padding: 2px 0;
}

.sessionBoundaryLine {
  position: relative;
  width: 100%;
  display: flex;
  align-items: center;
  justify-content: center;
}

.sessionBoundaryLine::before,
.sessionBoundaryLine::after {
  content: "";
  flex: 1;
  border-bottom: 1px dashed var(--border, #cbd5e1);
}

.sessionBoundaryTag {
  padding: 3px 12px;
  font-size: 12px;
  font-weight: 700;
  letter-spacing: 0.04em;
  color: var(--warning);
  background: var(--warning-bg-soft);
  border: 1px solid var(--warning-border-soft);
  border-radius: 9999px;
  margin: 0 12px;
  white-space: nowrap;
  display: inline-flex;
  align-items: center;
  gap: 4px;
}

.sessionBoundaryNotice {
  font-size: 12px;
  line-height: 1.45;
  color: var(--muted, #64748b);
  text-align: center;
  max-width: 90%;
  word-break: break-word;
}

.thoughtSpinner {
  display: inline-block;
  width: 9px;
  height: 9px;
  border: 1.5px solid rgba(139, 92, 246, 0.3);
  border-top-color: #8b5cf6;
  border-radius: 50%;
  animation: actionSpin 0.8s linear infinite;
  margin-left: 6px;
  vertical-align: middle;
}

@media (max-width: 900px) {
  .msg[data-role="user"] .bubble {
    width: 100%;
    max-width: 100%;
    border-radius: 18px;
  }
}

@keyframes actionSpin {
  to {
    transform: rotate(360deg);
  }
}

.subagentThoughtCard {
  width: 100%;
  max-width: 100%;
  border-radius: 10px;
  border: 1px solid var(--thought-card-border);
  background: var(--thought-card-bg);
  overflow: hidden;
  box-sizing: border-box;
}

.subagentThoughtHeader {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 7px 11px;
  border: 0;
  background: transparent;
  color: var(--thought-card-fg);
  font: inherit;
  font-size: 12px;
  font-weight: 650;
  text-align: left;
  cursor: pointer;
}

.subagentThoughtHeader:hover {
  background: rgba(139, 92, 246, 0.1);
}

.subagentThoughtLabel {
  flex: 0 0 auto;
  letter-spacing: 0.01em;
}

.subagentThoughtPreview {
  flex: 1 1 auto;
  min-width: 0;
  font-weight: 450;
  color: var(--thought-card-preview);
  opacity: 0.78;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.subagentThoughtBody {
  border-top: 1px solid var(--thought-card-border);
  padding: 9px 12px;
  font-size: 13px;
  line-height: 1.55;
  color: var(--thought-card-body-fg);
  background: var(--thought-card-body-bg);
}

.subagentToolCard {
  width: 100%;
  max-width: 100%;
  border: 1px solid var(--border-subtle);
  border-radius: 10px;
  background: var(--surface);
  overflow: hidden;
  box-sizing: border-box;
}

.subagentToolCard--running,
.subagentToolCard--in_progress {
  border-color: var(--accent-border-soft);
}

.subagentToolCard--failed {
  border-color: var(--danger-border-soft);
}

.subagentToolHeader {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 8px 11px;
  border: 0;
  background: transparent;
  font: inherit;
  font-size: 12.5px;
  color: var(--text-strong);
  text-align: left;
  cursor: pointer;
  min-width: 0;
}

.subagentToolHeader:disabled {
  cursor: default;
}

.subagentToolCard--expandable .subagentToolHeader:hover {
  background: var(--hover-subtle);
}

.subagentToolChevron {
  width: 12px;
  height: 12px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: var(--muted);
  flex: 0 0 auto;
}

.subagentToolKind {
  flex: 0 0 auto;
  font-size: 10px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.03em;
  color: var(--text-secondary);
  background: var(--surface-muted);
  border-radius: 4px;
  padding: 1px 6px;
}

.subagentToolTitle {
  flex: 1 1 auto;
  min-width: 0;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
  color: var(--text-strong);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.subagentToolRight {
  flex: 0 0 auto;
  margin-left: auto;
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.subagentToolBadge {
  font-size: 10.5px;
  font-weight: 700;
  border-radius: 999px;
  padding: 1px 7px;
  white-space: nowrap;
}

.subagentToolBadge--running {
  background: var(--accent-soft);
  color: var(--github-accent);
}

.subagentToolBadge--ok {
  background: var(--success-bg-soft);
  color: var(--success-text);
}

.subagentToolBadge--failed {
  background: var(--danger-bg-muted);
  color: var(--danger-text);
}

.subagentToolGroup {
  width: 100%;
  max-width: 100%;
  box-sizing: border-box;
}

.execute-spinner--sm {
  width: 12px;
  height: 12px;
}

.execute-spinner-ring--sm {
  width: 11px;
  height: 11px;
  border-width: 1.75px;
}

.subagentToolHistoryList {
  gap: 5px;
}

.subagentToolStepItem {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
}

.subagentToolStepRow {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 6px;
  border: 0;
  padding: 2px 0;
  margin: 0;
  background: transparent;
  color: inherit;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
  line-height: 1.4;
  text-align: left;
  min-width: 0;
}

.subagentToolStepRow--toggle {
  cursor: pointer;
}

.subagentToolStepRow--toggle:hover {
  opacity: 0.85;
}

.subagentToolBody--compact {
  margin-top: 8px;
  border-radius: 6px;
  border: 1px solid var(--border-subtle);
}

.subagentToolBody--nested {
  margin-left: 22px;
  border-radius: 6px;
  border: 1px solid var(--border-subtle);
}

.subagentToolBody {
  border-top: 1px solid var(--border-subtle);
  padding: 8px 11px 10px;
  background: var(--surface-subtle);
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.subagentToolDetail {
  font-size: 12px;
  color: var(--text-secondary);
  word-break: break-word;
}

.subagentToolOutput {
  margin: 0;
  padding: 8px 10px;
  border-radius: 6px;
  background: var(--terminal-bg);
  color: var(--terminal-fg);
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 11.5px;
  line-height: 1.45;
  max-height: 300px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-word;
}

.subagentStandalonePatch {
  width: 100%;
  margin-top: 0;
}
</style>
