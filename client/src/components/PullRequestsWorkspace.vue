<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";

import { fetchIssueDetail, fetchIssues } from "../api/issues";
import { fetchPullRequestDetail, fetchPullRequests } from "../api/pullRequests";
import {
  getIssueFirstPageCache,
  type IssueCacheFilters,
} from "../lib/issueCache";
import {
  getPullRequestFirstPageCache,
  type PullRequestCacheFilters,
} from "../lib/pullRequestCache";
import type {
  IssueDetail,
  IssueInvolvement,
  IssueListQuery,
  IssueState,
  IssueSummary,
} from "../shared/issues.js";
import type {
  PullRequestChecks,
  PullRequestDetail,
  PullRequestInvolvement,
  PullRequestListQuery,
  PullRequestState,
  PullRequestSummary,
} from "../shared/pullRequests.js";

export type GitHubItemKind = "issue" | "pr";
export type GitHubKindFilter = "all" | GitHubItemKind;

export type GitHubFeedItem =
  | { kind: "issue"; number: number; item: IssueSummary }
  | { kind: "pr"; number: number; item: PullRequestSummary };

export type GitHubReferencePayload = {
  kind: GitHubItemKind;
  number: number;
  title: string;
  url: string;
  prompt: string;
};

const props = defineProps<{
  projectId: string;
  active?: boolean;
  initialKind?: GitHubKindFilter;
}>();

const emit = defineEmits<{
  (e: "referenceInAcopilot", payload: GitHubReferencePayload): void;
}>();

// ---------------------------------------------------------------------------
// Unified filter state
// ---------------------------------------------------------------------------
const kindFilter = ref<GitHubKindFilter>(props.initialKind ?? "all");
const stateFilter = ref<PullRequestState>("open");
const involvementFilter = ref<PullRequestInvolvement>("all");
const checksFilter = ref<PullRequestChecks>("all");
const labelDraft = ref("");
const labels = ref<string[]>([]);
const authorDraft = ref("");
const author = ref("");

const kindChoices: Array<{ id: GitHubKindFilter; label: string }> = [
  { id: "all", label: "All" },
  { id: "issue", label: "Issue" },
  { id: "pr", label: "PR" },
];
const stateChoices: Array<{ id: PullRequestState; label: string }> = [
  { id: "open", label: "Open" },
  { id: "closed", label: "Closed" },
  { id: "merged", label: "Merged" },
  { id: "all", label: "All" },
];
const involvementChoices: Array<{ id: PullRequestInvolvement; label: string }> = [
  { id: "all", label: "Everyone" },
  { id: "author", label: "Authored" },
  { id: "assignee", label: "Assigned" },
  { id: "mentions", label: "Mentions" },
  { id: "review-requested", label: "Review requested" },
];
const checkChoices: Array<{ id: PullRequestChecks; label: string }> = [
  { id: "all", label: "Any checks" },
  { id: "passing", label: "Passing" },
  { id: "failing", label: "Failing" },
  { id: "pending", label: "Pending" },
];

const prOnlyFiltersActive = computed(
  () =>
    stateFilter.value === "merged"
    || involvementFilter.value === "review-requested"
    || checksFilter.value !== "all",
);

const shouldFetchIssues = computed(() => kindFilter.value !== "pr" && !prOnlyFiltersActive.value);
const shouldFetchPrs = computed(() => kindFilter.value !== "issue");

function selectKind(nextKind: GitHubKindFilter): void {
  if (nextKind === "issue") {
    if (stateFilter.value === "merged") stateFilter.value = "open";
    if (involvementFilter.value === "review-requested") involvementFilter.value = "all";
    if (checksFilter.value !== "all") checksFilter.value = "all";
  }
  kindFilter.value = nextKind;
}

function selectState(nextState: PullRequestState): void {
  if (nextState === "merged" && kindFilter.value === "issue") {
    kindFilter.value = "all";
  }
  stateFilter.value = nextState;
}

function selectInvolvement(nextInvolvement: PullRequestInvolvement): void {
  if (nextInvolvement === "review-requested" && kindFilter.value === "issue") {
    kindFilter.value = "all";
  }
  involvementFilter.value = nextInvolvement;
}

function selectChecks(nextChecks: PullRequestChecks): void {
  if (nextChecks !== "all" && kindFilter.value === "issue") {
    kindFilter.value = "all";
  }
  checksFilter.value = nextChecks;
}

const prFilters = computed<PullRequestCacheFilters>(() => ({
  state: stateFilter.value,
  involvement: involvementFilter.value,
  labels: labels.value,
  author: author.value,
  checks: checksFilter.value,
}));

const issueFilters = computed<IssueCacheFilters>(() => ({
  state: (stateFilter.value === "merged" ? "open" : stateFilter.value) as IssueState,
  involvement: (involvementFilter.value === "review-requested" ? "all" : involvementFilter.value) as IssueInvolvement,
  labels: labels.value,
  author: author.value,
}));

const filterKey = computed(() =>
  JSON.stringify({
    kind: kindFilter.value,
    state: stateFilter.value,
    involvement: involvementFilter.value,
    checks: checksFilter.value,
    labels: labels.value,
    author: author.value,
  }),
);

// ---------------------------------------------------------------------------
// Unified feed state
// ---------------------------------------------------------------------------
const issueItems = ref<IssueSummary[]>([]);
const prItems = ref<PullRequestSummary[]>([]);
const issueNextCursor = ref<string | null>(null);
const prNextCursor = ref<string | null>(null);
const loading = ref(false);
const loadingMore = ref(false);
const error = ref("");
const cacheRestored = ref(false);

const selectedItem = ref<{ kind: GitHubItemKind; number: number } | null>(null);
const issueDetail = ref<IssueDetail | null>(null);
const prDetail = ref<PullRequestDetail | null>(null);
const detailLoading = ref(false);
const detailError = ref("");

const listPaneRef = ref<HTMLElement | null>(null);
const sentinel = ref<HTMLElement | null>(null);
let listController: AbortController | null = null;
let loadMoreController: AbortController | null = null;
let detailController: AbortController | null = null;
let requestGeneration = 0;
let detailGeneration = 0;
let savedListScrollTop = 0;
let observer: IntersectionObserver | null = null;

const hasMore = computed(
  () =>
    (shouldFetchIssues.value && Boolean(issueNextCursor.value))
    || (shouldFetchPrs.value && Boolean(prNextCursor.value)),
);

const feedItems = computed<GitHubFeedItem[]>(() => {
  const byNumber = new Map<number, GitHubFeedItem>();
  if (shouldFetchPrs.value) {
    for (const item of prItems.value) {
      byNumber.set(item.number, { kind: "pr", number: item.number, item });
    }
  }
  if (shouldFetchIssues.value) {
    for (const item of issueItems.value) {
      if (!byNumber.has(item.number)) {
        byNumber.set(item.number, { kind: "issue", number: item.number, item });
      }
    }
  }
  return Array.from(byNumber.values()).sort((a, b) => b.number - a.number);
});

function buildPrQuery(cursor?: string, refresh = false): PullRequestListQuery {
  return {
    projectId: props.projectId,
    state: stateFilter.value,
    involvement: involvementFilter.value,
    labels: labels.value,
    author: author.value,
    checks: checksFilter.value,
    ...(cursor ? { cursor } : {}),
    limit: 20,
    ...(refresh ? { refresh: true } : {}),
  };
}

function buildIssueQuery(cursor?: string, refresh = false): IssueListQuery {
  return {
    projectId: props.projectId,
    state: issueFilters.value.state,
    involvement: issueFilters.value.involvement,
    labels: labels.value,
    author: author.value,
    ...(cursor ? { cursor } : {}),
    limit: 20,
    ...(refresh ? { refresh: true } : {}),
  };
}

function dedupeByNumber<T extends { number: number }>(existing: T[], incoming: T[]): T[] {
  const seen = new Set(existing.map((item) => item.number));
  return incoming.filter((item) => {
    if (seen.has(item.number)) return false;
    seen.add(item.number);
    return true;
  });
}

async function persistPrFirstPage(responseItems: PullRequestSummary[], fetchedAt: number): Promise<void> {
  const cache = getPullRequestFirstPageCache();
  if (!cache) return;
  try {
    await cache.save(props.projectId, prFilters.value, responseItems, fetchedAt);
  } catch {
    // IndexedDB is best-effort and may be unavailable in private contexts.
  }
}

async function persistIssueFirstPage(responseItems: IssueSummary[], fetchedAt: number): Promise<void> {
  const cache = getIssueFirstPageCache();
  if (!cache) return;
  try {
    await cache.save(props.projectId, issueFilters.value, responseItems, fetchedAt);
  } catch {
    // IndexedDB is best-effort and may be unavailable in private contexts.
  }
}

function isAbortError(cause: unknown): boolean {
  return cause instanceof DOMException && cause.name === "AbortError";
}

function mergeErrors(messages: string[]): string {
  const unique = Array.from(new Set(messages.map((msg) => msg.trim()).filter(Boolean)));
  return unique.join(" · ");
}

async function loadScope(forceRefresh = false, preserveSelection = false): Promise<void> {
  const generation = ++requestGeneration;
  listController?.abort();
  loadMoreController?.abort();
  listController = new AbortController();
  const signal = listController.signal;

  const fetchIssuesEnabled = shouldFetchIssues.value;
  const fetchPrsEnabled = shouldFetchPrs.value;

  loading.value = true;
  loadingMore.value = false;
  error.value = "";
  issueItems.value = [];
  prItems.value = [];
  issueNextCursor.value = null;
  prNextCursor.value = null;
  cacheRestored.value = false;
  if (!preserveSelection) {
    closeDetail(false);
  }

  const issueCache = getIssueFirstPageCache();
  const prCache = getPullRequestFirstPageCache();
  if (forceRefresh) {
    await Promise.all([
      issueCache?.clearProject(props.projectId).catch(() => undefined),
      prCache?.clearProject(props.projectId).catch(() => undefined),
    ]);
    if (generation !== requestGeneration) return;
  } else {
    const [issueRecord, prRecord] = await Promise.all([
      fetchIssuesEnabled && issueCache
        ? issueCache.load(props.projectId, issueFilters.value).catch(() => null)
        : Promise.resolve(null),
      fetchPrsEnabled && prCache
        ? prCache.load(props.projectId, prFilters.value).catch(() => null)
        : Promise.resolve(null),
    ]);
    if (generation !== requestGeneration) return;
    if (issueRecord) {
      issueItems.value = issueRecord.items;
      cacheRestored.value = true;
    }
    if (prRecord) {
      prItems.value = prRecord.items;
      cacheRestored.value = true;
    }
  }

  const errors: string[] = [];

  const issueTask = fetchIssuesEnabled
    ? (async () => {
        try {
          const response = await fetchIssues(buildIssueQuery(undefined, forceRefresh), signal);
          if (generation !== requestGeneration) return;
          if (response.error) {
            errors.push(response.error);
            if (response.items.length === 0 && issueItems.value.length > 0) {
              return;
            }
          }
          issueItems.value = response.items;
          issueNextCursor.value = response.nextCursor;
          await persistIssueFirstPage(response.items, response.fetchedAt);
        } catch (cause) {
          if (generation !== requestGeneration || isAbortError(cause)) return;
          errors.push(cause instanceof Error ? cause.message : String(cause));
        }
      })()
    : Promise.resolve();

  const prTask = fetchPrsEnabled
    ? (async () => {
        try {
          const response = await fetchPullRequests(buildPrQuery(undefined, forceRefresh), signal);
          if (generation !== requestGeneration) return;
          if (response.error) {
            errors.push(response.error);
            if (response.items.length === 0 && prItems.value.length > 0) {
              return;
            }
          }
          prItems.value = response.items;
          prNextCursor.value = response.nextCursor;
          await persistPrFirstPage(response.items, response.fetchedAt);
        } catch (cause) {
          if (generation !== requestGeneration || isAbortError(cause)) return;
          errors.push(cause instanceof Error ? cause.message : String(cause));
        }
      })()
    : Promise.resolve();

  await Promise.all([issueTask, prTask]);
  if (generation !== requestGeneration) return;
  error.value = mergeErrors(errors);
  cacheRestored.value = false;
  loading.value = false;
}

async function loadMore(): Promise<void> {
  if (loading.value || loadingMore.value || !hasMore.value) return;
  const generation = requestGeneration;
  loadMoreController?.abort();
  loadMoreController = new AbortController();
  const signal = loadMoreController.signal;

  const issueCursor = shouldFetchIssues.value ? issueNextCursor.value : null;
  const prCursor = shouldFetchPrs.value ? prNextCursor.value : null;

  loadingMore.value = true;
  error.value = "";
  const errors: string[] = [];

  const issueTask = issueCursor
    ? (async () => {
        try {
          const response = await fetchIssues(buildIssueQuery(issueCursor), signal);
          if (generation !== requestGeneration) return;
          issueItems.value = [...issueItems.value, ...dedupeByNumber(issueItems.value, response.items)];
          issueNextCursor.value = response.nextCursor;
          if (response.error) errors.push(response.error);
        } catch (cause) {
          if (generation !== requestGeneration || isAbortError(cause)) return;
          errors.push(cause instanceof Error ? cause.message : String(cause));
        }
      })()
    : Promise.resolve();

  const prTask = prCursor
    ? (async () => {
        try {
          const response = await fetchPullRequests(buildPrQuery(prCursor), signal);
          if (generation !== requestGeneration) return;
          prItems.value = [...prItems.value, ...dedupeByNumber(prItems.value, response.items)];
          prNextCursor.value = response.nextCursor;
          if (response.error) errors.push(response.error);
        } catch (cause) {
          if (generation !== requestGeneration || isAbortError(cause)) return;
          errors.push(cause instanceof Error ? cause.message : String(cause));
        }
      })()
    : Promise.resolve();

  await Promise.all([issueTask, prTask]);
  if (generation !== requestGeneration) return;
  error.value = mergeErrors(errors);
  loadingMore.value = false;
}

// ---------------------------------------------------------------------------
// Detail view & cross-references
// ---------------------------------------------------------------------------
const selectedRepository = computed(() => {
  const selected = selectedItem.value;
  if (!selected) return "";
  if (selected.kind === "pr") {
    return prDetail.value?.repository ?? prItems.value.find((item) => item.number === selected.number)?.repository ?? "";
  }
  return issueDetail.value?.repository ?? issueItems.value.find((item) => item.number === selected.number)?.repository ?? "";
});

function isListPaneHidden(): boolean {
  const element = listPaneRef.value;
  if (!element || typeof window === "undefined" || typeof window.getComputedStyle !== "function") {
    return false;
  }
  return window.getComputedStyle(element).display === "none";
}

function onListPaneScroll(): void {
  if (!listPaneRef.value || isListPaneHidden()) return;
  savedListScrollTop = listPaneRef.value.scrollTop;
}

function closeDetail(restoreScroll = true): void {
  detailGeneration += 1;
  detailController?.abort();
  detailController = null;
  const hadSelection = selectedItem.value !== null;
  selectedItem.value = null;
  issueDetail.value = null;
  prDetail.value = null;
  detailLoading.value = false;
  detailError.value = "";
  if (restoreScroll && hadSelection) {
    const targetScrollTop = savedListScrollTop;
    void nextTick(() => {
      if (listPaneRef.value) {
        listPaneRef.value.scrollTop = targetScrollTop;
      }
    });
  }
}

async function openDetailByKind(kind: GitHubItemKind, number: number): Promise<void> {
  if (selectedItem.value === null) {
    savedListScrollTop = listPaneRef.value?.scrollTop ?? 0;
  }
  const generation = ++detailGeneration;
  detailController?.abort();
  const controller = new AbortController();
  detailController = controller;

  selectedItem.value = { kind, number };
  issueDetail.value = null;
  prDetail.value = null;
  detailError.value = "";
  detailLoading.value = true;

  const isStaleRequest = (): boolean =>
    generation !== detailGeneration
    || detailController !== controller
    || selectedItem.value?.kind !== kind
    || selectedItem.value?.number !== number;

  try {
    if (kind === "pr") {
      const response = await fetchPullRequestDetail(props.projectId, number, controller.signal);
      if (isStaleRequest()) return;
      prDetail.value = response.item ?? null;
      detailError.value = response.error ?? "";
    } else {
      const response = await fetchIssueDetail(props.projectId, number, controller.signal);
      if (isStaleRequest()) return;
      issueDetail.value = response.item ?? null;
      detailError.value = response.error ?? "";
    }
  } catch (cause) {
    if (isStaleRequest() || isAbortError(cause)) return;
    detailError.value = cause instanceof Error ? cause.message : String(cause);
  } finally {
    if (!isStaleRequest()) {
      detailLoading.value = false;
    }
  }
}

function openFeedItem(entry: GitHubFeedItem): void {
  void openDetailByKind(entry.kind, entry.number);
}

const prReferencedIssues = computed<number[]>(() => {
  const current = prDetail.value;
  if (!current) return [];
  const source = `${current.title}\n${current.body}`;
  const matches = new Set<number>();
  const pattern = /(?:^|[^\w/])#(\d+)\b/g;
  for (const match of source.matchAll(pattern)) {
    const num = Number.parseInt(match[1] ?? "", 10);
    if (Number.isFinite(num) && num >= 1 && num !== current.number) {
      matches.add(num);
      if (matches.size >= 12) break;
    }
  }
  return Array.from(matches);
});

function jumpToReferencedNumber(targetNumber: number): void {
  const existingPr = prItems.value.some((item) => item.number === targetNumber);
  void openDetailByKind(existingPr ? "pr" : "issue", targetNumber);
}

// ---------------------------------------------------------------------------
// Filter controls, formatting, and Acopilot handoff
// ---------------------------------------------------------------------------
function applyLabels(): void {
  labels.value = [...new Set(labelDraft.value.split(",").map((value) => value.trim()).filter(Boolean))];
}

function applyAuthor(): void {
  author.value = authorDraft.value.trim();
}

function clearFilters(): void {
  kindFilter.value = "all";
  stateFilter.value = "open";
  involvementFilter.value = "all";
  checksFilter.value = "all";
  labelDraft.value = "";
  labels.value = [];
  authorDraft.value = "";
  author.value = "";
}

function handoffIssue(item: Pick<IssueSummary, "number" | "title" | "url">): void {
  emit("referenceInAcopilot", {
    kind: "issue",
    number: item.number,
    title: item.title,
    url: item.url,
    prompt: `请处理 Issue #${item.number}: ${item.title}`,
  });
}

function handoffPr(item: Pick<PullRequestSummary, "number" | "title" | "url">): void {
  emit("referenceInAcopilot", {
    kind: "pr",
    number: item.number,
    title: item.title,
    url: item.url,
    prompt: `请查看 PR #${item.number}: ${item.title}`,
  });
}

function handoffEntry(entry: GitHubFeedItem): void {
  if (entry.kind === "pr") {
    handoffPr(entry.item);
  } else {
    handoffIssue(entry.item);
  }
}

function formatUpdatedAt(value: string): string {
  const timestamp = Date.parse(value);
  if (!Number.isFinite(timestamp)) return value || "-";
  return new Date(timestamp).toLocaleString();
}

function checkLabel(value: PullRequestSummary["checks"]): string {
  if (value === "passing") return "Checks passing";
  if (value === "failing") return "Checks failing";
  if (value === "pending") return "Checks pending";
  return "Checks unknown";
}

function stateMarkClass(entry: GitHubFeedItem): string {
  const normalized = entry.item.state.toLowerCase();
  return entry.kind === "issue" ? `prStateMark--issue-${normalized}` : `prStateMark--${normalized}`;
}

function setupObserver(): void {
  observer?.disconnect();
  if (typeof IntersectionObserver === "undefined" || !sentinel.value) return;
  observer = new IntersectionObserver(
    (entries) => {
      if (entries.some((entry) => entry.isIntersecting)) {
        void loadMore();
      }
    },
    { rootMargin: "240px 0px" },
  );
  observer.observe(sentinel.value);
}

watch(filterKey, () => {
  void loadScope();
});

watch(
  () => props.projectId,
  () => {
    void loadScope();
  },
);

onMounted(async () => {
  await loadScope();
  await nextTick();
  setupObserver();
});

onBeforeUnmount(() => {
  listController?.abort();
  loadMoreController?.abort();
  detailController?.abort();
  observer?.disconnect();
});
</script>

<template>
  <section
    class="prWorkspace"
    :class="{ 'prWorkspace--detail-open': selectedItem !== null }"
    :data-active="active !== false"
    :data-detail-open="selectedItem !== null ? 'true' : 'false'"
    :data-kind="kindFilter"
    data-testid="pull-requests-workspace"
  >
    <div class="prFilterScroller" role="group" aria-label="GitHub filters">
      <div v-for="choice in kindChoices" :key="choice.id" class="prFilterGroup">
        <button
          type="button"
          class="prFilterChip"
          :class="{ active: kindFilter === choice.id }"
          :aria-pressed="kindFilter === choice.id"
          :data-testid="`github-filter-kind-${choice.id}`"
          @click="selectKind(choice.id)"
        >{{ choice.label }}</button>
      </div>
      <span class="prFilterDivider" aria-hidden="true" />
      <div v-for="choice in stateChoices" :key="choice.id" class="prFilterGroup">
        <button
          type="button"
          class="prFilterChip"
          :class="{ active: stateFilter === choice.id }"
          :aria-pressed="stateFilter === choice.id"
          :data-testid="`github-filter-state-${choice.id}`"
          @click="selectState(choice.id)"
        >{{ choice.label }}</button>
      </div>
      <span class="prFilterDivider" aria-hidden="true" />
      <button
        v-for="choice in involvementChoices"
        :key="choice.id"
        type="button"
        class="prFilterChip"
        :class="{ active: involvementFilter === choice.id }"
        :aria-pressed="involvementFilter === choice.id"
        :data-testid="`github-filter-involvement-${choice.id}`"
        @click="selectInvolvement(choice.id)"
      >{{ choice.label }}</button>
      <span class="prFilterDivider" aria-hidden="true" />
      <button
        v-for="choice in checkChoices"
        :key="choice.id"
        type="button"
        class="prFilterChip"
        :class="{ active: checksFilter === choice.id }"
        :aria-pressed="checksFilter === choice.id"
        :data-testid="`github-filter-checks-${choice.id}`"
        @click="selectChecks(choice.id)"
      >{{ choice.label }}</button>
      <label class="prFilterInputWrap">
        <span>Labels</span>
        <input
          v-model="labelDraft"
          class="prFilterInput"
          placeholder="bug, enhancement"
          @change="applyLabels"
          @keydown.enter.prevent="applyLabels"
        />
      </label>
      <label class="prFilterInputWrap">
        <span>Author</span>
        <input
          v-model="authorDraft"
          class="prFilterInput"
          placeholder="login"
          @change="applyAuthor"
          @keydown.enter.prevent="applyAuthor"
        />
      </label>
      <button type="button" class="prClearFilters" data-testid="github-clear-filters" @click="clearFilters">Clear</button>
      <button
        type="button"
        class="prRefresh"
        :disabled="loading"
        data-testid="github-refresh"
        @click="loadScope(true)"
      >
        Refresh
      </button>
    </div>

    <div v-if="error" class="prNotice prNotice--error" role="status" data-testid="github-list-error">
      {{ error }}{{ feedItems.length ? " · showing cached or partial rows" : "" }}
    </div>
    <div v-else-if="cacheRestored" class="prNotice" role="status" data-testid="github-cache-status">
      Cached first page loaded; refreshing…
    </div>

    <div class="prContent">
      <div ref="listPaneRef" class="prListPane" :aria-busy="loading" @scroll="onListPaneScroll">
        <div v-if="loading && !feedItems.length" class="prState" role="status">Loading issues and pull requests…</div>
        <div v-else-if="!feedItems.length" class="prState">
          <strong>No issues or pull requests found</strong>
          <span>Adjust the filters or confirm this project has a GitHub remote.</span>
        </div>
        <ul v-else class="prList" aria-label="GitHub issues and pull requests">
          <li
            v-for="entry in feedItems"
            :key="`${entry.kind}:${entry.number}`"
            class="prRowContainer"
            :class="{ active: selectedItem?.kind === entry.kind && selectedItem.number === entry.number }"
            :data-testid="entry.kind === 'pr' ? `pull-request-card-${entry.number}` : `issue-card-${entry.number}`"
          >
            <div class="prCardTop">
              <div class="prCardTopLeft">
                <span class="prStateMark" :class="stateMarkClass(entry)" aria-hidden="true" />
                <span
                  class="ghKindBadge"
                  :class="entry.kind === 'pr' ? 'ghKindBadge--pr' : 'ghKindBadge--issue'"
                  :data-testid="`github-kind-badge-${entry.number}`"
                >{{ entry.kind === "pr" ? "PR" : "Issue" }}</span>
                <span class="prRepoNumber">{{ entry.item.repository }} #{{ entry.number }}</span>
                <span v-if="entry.kind === 'pr' && entry.item.isDraft" class="prDraft">Draft</span>
              </div>
              <button
                type="button"
                class="ghQuickHandoff"
                :data-testid="entry.kind === 'pr' ? `pr-row-handoff-${entry.number}` : `issue-row-handoff-${entry.number}`"
                title="引用到 Acopilot"
                @click="handoffEntry(entry)"
              >
                引用到 Acopilot
              </button>
            </div>
            <button
              type="button"
              class="prRow"
              :class="{ active: selectedItem?.kind === entry.kind && selectedItem.number === entry.number }"
              :data-testid="entry.kind === 'pr' ? `pull-request-row-${entry.number}` : `issue-row-${entry.number}`"
              @click="openFeedItem(entry)"
            >
              <span class="prRowMain">
                <span class="prTitle">{{ entry.item.title }}</span>
                <span class="prMeta">
                  <span>{{ entry.item.author || "unknown" }}</span>
                  <span>updated {{ formatUpdatedAt(entry.item.updatedAt) }}</span>
                  <template v-if="entry.kind === 'pr'">
                    <span class="prChecks" :class="`prChecks--${entry.item.checks}`">{{ checkLabel(entry.item.checks) }}</span>
                    <span class="prDiff prDiff--add">+{{ entry.item.additions }}</span>
                    <span class="prDiff prDiff--del">-{{ entry.item.deletions }}</span>
                  </template>
                  <template v-else>
                    <span v-if="entry.item.assignees.length">assignees: {{ entry.item.assignees.join(", ") }}</span>
                    <span v-if="entry.item.commentsCount > 0">{{ entry.item.commentsCount }} comments</span>
                  </template>
                </span>
                <span v-if="entry.item.labels.length" class="prLabels">
                  <span v-for="label in entry.item.labels" :key="label.name" class="prLabel">{{ label.name }}</span>
                </span>
              </span>
            </button>
          </li>
        </ul>
        <div ref="sentinel" class="prSentinel" aria-hidden="true" />
        <button
          v-if="hasMore"
          type="button"
          class="prLoadMore"
          data-testid="github-load-more"
          :disabled="loadingMore"
          @click="loadMore"
        >
          {{ loadingMore ? "Loading…" : "Load more" }}
        </button>
      </div>

      <section
        v-if="selectedItem !== null"
        class="prDetail"
        :aria-label="selectedItem.kind === 'pr' ? 'Pull request detail' : 'Issue detail'"
        :data-testid="selectedItem.kind === 'pr' ? 'pull-request-detail' : 'issue-detail'"
      >
        <div class="prDetailTopBar" data-testid="github-detail-topbar">
          <button
            type="button"
            class="prDetailBackBtn"
            data-testid="github-detail-back"
            aria-label="返回列表"
            @click="closeDetail()"
          >
            <svg width="16" height="16" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M12.5 4.5L7 10l5.5 5.5" />
            </svg>
            <span>返回列表</span>
          </button>
          <div class="ghDetailTopMeta">
            <span
              class="ghKindBadge"
              :class="selectedItem.kind === 'pr' ? 'ghKindBadge--pr' : 'ghKindBadge--issue'"
              data-testid="detail-kind-badge"
            >{{ selectedItem.kind === "pr" ? "PR" : "Issue" }}</span>
            <span class="prRepoNumber">{{ selectedRepository ? `${selectedRepository} #${selectedItem.number}` : `#${selectedItem.number}` }}</span>
          </div>
          <button
            type="button"
            class="prDetailCloseBtn"
            data-testid="github-detail-close"
            aria-label="关闭详情"
            title="关闭详情"
            @click="closeDetail()"
          >
            ×
          </button>
        </div>

        <div class="prDetailScroll">
          <div v-if="detailLoading" class="prState" role="status">
            {{ selectedItem.kind === "pr" ? "Loading PR detail…" : "Loading issue detail…" }}
          </div>
          <div
            v-else-if="detailError && !issueDetail && !prDetail"
            class="prNotice prNotice--error"
            role="status"
          >
            {{ detailError }}
          </div>
          <template v-else-if="selectedItem.kind === 'issue' && issueDetail">
            <header class="prDetailHeader">
              <div>
                <h2>{{ issueDetail.title }}</h2>
              </div>
              <div class="ghDetailActions">
                <button
                  type="button"
                  class="ghHandoffBtn"
                  data-testid="issue-handoff-acopilot"
                  @click="handoffIssue(issueDetail)"
                >
                  引用到 Acopilot
                </button>
                <a :href="issueDetail.url" target="_blank" rel="noopener noreferrer" class="prOpenLink">Open on host</a>
              </div>
            </header>
            <div v-if="detailError" class="prNotice prNotice--error" role="status">{{ detailError }}</div>
            <div class="prDetailFacts">
              <span>{{ issueDetail.state }}</span>
              <span>by {{ issueDetail.author || "unknown" }}</span>
              <span v-if="issueDetail.assignees.length">assignees: {{ issueDetail.assignees.join(", ") }}</span>
              <span>{{ issueDetail.comments.length }} comments</span>
            </div>
            <div v-if="issueDetail.labels.length" class="prLabels ghDetailLabels">
              <span v-for="label in issueDetail.labels" :key="label.name" class="prLabel">{{ label.name }}</span>
            </div>
            <pre v-if="issueDetail.body" class="prDetailBody">{{ issueDetail.body }}</pre>
            <section v-if="issueDetail.comments.length" class="prDetailSection">
              <h3>Comments</h3>
              <ul class="ghCommentList">
                <li
                  v-for="(comment, idx) in issueDetail.comments"
                  :key="`${comment.author}:${comment.createdAt}:${idx}`"
                  class="ghCommentItem"
                >
                  <div class="ghCommentMeta">
                    <strong>{{ comment.author || "unknown" }}</strong>
                    <span>{{ formatUpdatedAt(comment.createdAt) }}</span>
                  </div>
                  <pre class="ghCommentBody">{{ comment.body }}</pre>
                </li>
              </ul>
            </section>
          </template>
          <template v-else-if="selectedItem.kind === 'pr' && prDetail">
            <header class="prDetailHeader">
              <div>
                <h2>{{ prDetail.title }}</h2>
              </div>
              <div class="ghDetailActions">
                <button
                  type="button"
                  class="ghHandoffBtn"
                  data-testid="pr-handoff-acopilot"
                  @click="handoffPr(prDetail)"
                >
                  引用到 Acopilot
                </button>
                <a :href="prDetail.url" target="_blank" rel="noopener noreferrer" class="prOpenLink">Open on host</a>
              </div>
            </header>
            <div v-if="detailError" class="prNotice prNotice--error" role="status">{{ detailError }}</div>
            <div class="prDetailFacts">
              <span>{{ prDetail.state }}</span>
              <span>{{ prDetail.reviewDecision || "No review decision" }}</span>
              <span>{{ prDetail.mergeable || "Mergeability unknown" }}</span>
              <span>{{ prDetail.headRefName }} → {{ prDetail.baseRefName }}</span>
            </div>
            <div v-if="prReferencedIssues.length" class="ghRefRow" data-testid="pr-referenced-issues">
              <span class="ghRefLabel">Referenced:</span>
              <button
                v-for="refNum in prReferencedIssues"
                :key="refNum"
                type="button"
                class="ghRefChip"
                :data-testid="`pr-issue-ref-${refNum}`"
                @click="jumpToReferencedNumber(refNum)"
              >
                #{{ refNum }}
              </button>
            </div>
            <pre v-if="prDetail.body" class="prDetailBody">{{ prDetail.body }}</pre>
            <section v-if="prDetail.checksDetail.length" class="prDetailSection">
              <h3>Checks</h3>
              <ul>
                <li v-for="check in prDetail.checksDetail" :key="check.name">
                  <span>{{ check.name }}</span>
                  <span>{{ check.conclusion || check.status }}</span>
                </li>
              </ul>
            </section>
            <section v-if="prDetail.files.length" class="prDetailSection">
              <h3>Files</h3>
              <ul>
                <li v-for="file in prDetail.files" :key="file.path">
                  <span>{{ file.path }}</span>
                  <span>+{{ file.additions }} -{{ file.deletions }}</span>
                </li>
              </ul>
            </section>
            <section v-if="prDetail.reviews.length" class="prDetailSection">
              <h3>Reviews</h3>
              <ul>
                <li v-for="review in prDetail.reviews" :key="`${review.author}:${review.submittedAt}`">
                  <span>{{ review.author }}</span>
                  <span>{{ review.state }} · {{ formatUpdatedAt(review.submittedAt) }}</span>
                </li>
              </ul>
            </section>
          </template>
        </div>
      </section>
    </div>
  </section>
</template>

<style scoped>
.prWorkspace { height: 100%; min-height: 0; display: flex; flex-direction: column; background: var(--app-bg); }
.prFilterScroller { flex: 0 0 auto; display: flex; gap: 6px; align-items: center; overflow-x: auto; padding: 8px 12px; border-bottom: 1px solid var(--border); }
.prFilterGroup { display: contents; }
.prFilterChip, .prClearFilters, .prRefresh { flex: 0 0 auto; border: 1px solid var(--border); border-radius: 999px; background: var(--surface); color: var(--muted); padding: 4px 9px; font: inherit; font-size: 12px; cursor: pointer; }
.prFilterChip.active { background: var(--selection-bg); border-color: var(--accent); color: var(--accent); font-weight: 700; }
.prClearFilters { color: var(--danger); }
.prRefresh { color: var(--accent); }
.prFilterDivider { flex: 0 0 1px; height: 20px; background: var(--border); }
.prFilterInputWrap { flex: 0 0 auto; display: flex; align-items: center; gap: 5px; font-size: 11px; color: var(--muted); }
.prFilterInput { width: 110px; border: 1px solid var(--border); border-radius: 8px; padding: 4px 7px; background: var(--surface); color: var(--text); font: inherit; font-size: 12px; }
.prNotice { margin: 8px 12px 0; padding: 7px 10px; border-radius: 9px; background: var(--surface-2); color: var(--muted); font-size: 12px; }
.prNotice--error { background: var(--danger-bg-soft); color: var(--danger-text); }
.prContent { flex: 1 1 auto; min-height: 0; display: grid; grid-template-columns: minmax(0, 1fr); overflow: hidden; }
.prListPane { min-height: 0; overflow-y: auto; padding: 8px 12px 16px; }
.prList { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 7px; }
.prRowContainer {
  position: relative;
  display: flex;
  flex-direction: column;
  gap: 5px;
  border: 1px solid var(--border);
  border-radius: 12px;
  background: var(--surface);
  color: var(--text);
  padding: 10px;
  transition: border-color 0.15s ease, background-color 0.15s ease;
}
.prRowContainer:hover, .prRowContainer.active {
  border-color: var(--accent);
  background: var(--selection-bg);
}
.prCardTop {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 8px;
  min-width: 0;
}
.prCardTopLeft {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
  min-width: 0;
  min-height: 22px;
  flex: 1 1 auto;
}
.prRow {
  width: 100%;
  min-width: 0;
  border: 0;
  border-radius: 0;
  background: transparent;
  color: inherit;
  padding: 0;
  display: flex;
  text-align: left;
  cursor: pointer;
  font: inherit;
}
.prRow::after {
  content: "";
  position: absolute;
  inset: 0;
  z-index: 0;
  border-radius: 12px;
}
.prRow:focus-visible {
  outline: none;
}
.prRow:focus-visible::after {
  box-shadow: 0 0 0 3px var(--focus-ring);
}
.ghQuickHandoff {
  position: relative;
  z-index: 1;
  flex: 0 0 auto;
  border: 1px solid var(--accent-border-soft);
  border-radius: 999px;
  background: var(--accent-bg-soft);
  color: var(--accent-text);
  padding: 2px 9px;
  font: inherit;
  font-size: 11px;
  font-weight: 600;
  line-height: 1.5;
  white-space: nowrap;
  cursor: pointer;
}
.ghQuickHandoff:hover, .prRowContainer.active .ghQuickHandoff:hover {
  border-color: var(--accent);
  background: var(--surface);
  color: var(--accent);
}
.prRowContainer.active .ghQuickHandoff {
  background: var(--surface);
  border-color: var(--accent-border-soft);
}
.ghQuickHandoff:focus-visible {
  outline: none;
  box-shadow: 0 0 0 3px var(--focus-ring);
}
.prStateMark { width: 9px; height: 9px; border-radius: 999px; margin-top: 0; flex: 0 0 auto; background: #16a34a; }
.prStateMark--closed { background: #dc2626; }
.prStateMark--merged { background: #7c3aed; }
.prStateMark--issue-open { background: #16a34a; }
.prStateMark--issue-closed { background: #7c3aed; }
.prRowMain { min-width: 0; flex: 1; display: flex; flex-direction: column; gap: 5px; }
.ghKindBadge {
  display: inline-flex;
  align-items: center;
  padding: 1px 6px;
  border-radius: 999px;
  font-size: 10px;
  font-weight: 700;
  letter-spacing: 0.02em;
  line-height: 1.4;
  border: 1px solid transparent;
  flex: 0 0 auto;
}
.ghKindBadge--issue {
  background: var(--success-bg-soft);
  border-color: var(--success-border-soft);
  color: var(--success-text);
}
.ghKindBadge--pr {
  background: var(--accent-bg-soft);
  border-color: var(--accent-border-soft);
  color: var(--accent-text);
}
.prRepoNumber { color: var(--muted); font-size: 11px; font-family: var(--font-mono, monospace); overflow-wrap: anywhere; }
.prTitle { font-size: 13px; font-weight: 650; }
.prDraft { font-size: 10px; padding: 1px 5px; border-radius: 999px; background: var(--surface-2); color: var(--muted); }
.prMeta { display: flex; gap: 9px; align-items: center; flex-wrap: wrap; color: var(--muted); font-size: 11px; }
.prChecks--passing { color: var(--success-text); }
.prChecks--failing { color: var(--danger-text); }
.prChecks--pending { color: var(--warning); }
.prDiff--add { color: var(--success-text); }
.prDiff--del { color: var(--danger-text); }
.prLabels { display: flex; gap: 4px; flex-wrap: wrap; }
.ghDetailLabels { margin-top: 8px; }
.prLabel { padding: 1px 6px; border: 1px solid var(--border); border-radius: 999px; font-size: 10px; color: var(--muted); }
.prState { margin: 28px auto; max-width: 420px; display: flex; flex-direction: column; align-items: center; gap: 6px; color: var(--muted); text-align: center; }
.prSentinel { height: 1px; }
.prLoadMore { display: block; margin: 12px auto 0; border: 1px solid var(--border); border-radius: 9px; background: var(--surface); color: var(--accent); padding: 6px 12px; cursor: pointer; }
.prDetail { min-height: 0; display: flex; flex-direction: column; overflow: hidden; border-left: 1px solid var(--border); background: var(--surface); }
.prDetailTopBar { flex: 0 0 auto; display: flex; align-items: center; gap: 8px; padding: 8px 12px; border-bottom: 1px solid var(--border); background: var(--surface); }
.prDetailBackBtn {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  flex: 0 0 auto;
  border: 1px solid var(--border);
  border-radius: 999px;
  background: var(--surface-2);
  color: var(--text);
  padding: 4px 10px 4px 6px;
  font: inherit;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
}
.prDetailBackBtn:hover { border-color: var(--accent); color: var(--accent); }
.ghDetailTopMeta { display: flex; align-items: center; gap: 6px; min-width: 0; flex: 1 1 auto; overflow: hidden; }
.ghDetailTopMeta .prRepoNumber { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.prDetailCloseBtn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: 0 0 auto;
  width: 26px;
  height: 26px;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--surface);
  color: var(--muted);
  font: inherit;
  font-size: 16px;
  line-height: 1;
  cursor: pointer;
}
.prDetailCloseBtn:hover { border-color: var(--accent); color: var(--text); background: var(--surface-2); }
.prDetailScroll { flex: 1 1 auto; min-height: 0; overflow-y: auto; padding: 12px; -webkit-overflow-scrolling: touch; }
.prDetailHeader { display: flex; justify-content: space-between; align-items: flex-start; gap: 12px; flex-wrap: wrap; }
.prDetailHeader h2 { margin: 0; font-size: 16px; line-height: 1.35; overflow-wrap: anywhere; }
.ghDetailActions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
.ghHandoffBtn {
  border: 1px solid var(--accent);
  border-radius: 8px;
  background: var(--accent);
  color: #ffffff;
  padding: 5px 10px;
  font: inherit;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
}
.ghHandoffBtn:hover { opacity: 0.92; }
.prOpenLink { flex: 0 0 auto; color: var(--accent); font-size: 12px; }
.prDetailFacts { display: flex; flex-wrap: wrap; gap: 7px; margin-top: 10px; }
.prDetailFacts span { padding: 2px 7px; border-radius: 999px; background: var(--surface-2); color: var(--muted); font-size: 11px; }
.ghRefRow { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; margin-top: 10px; }
.ghRefLabel { font-size: 11px; color: var(--muted); }
.ghRefChip {
  border: 1px solid var(--border);
  border-radius: 999px;
  background: var(--selection-bg);
  color: var(--accent);
  padding: 2px 8px;
  font: inherit;
  font-size: 11px;
  font-weight: 600;
  cursor: pointer;
}
.ghRefChip:hover { border-color: var(--accent); }
.prDetailBody { margin-top: 12px; padding: 10px; border-radius: 10px; background: var(--surface-2); white-space: pre-wrap; font: inherit; font-size: 12px; line-height: 1.5; overflow-wrap: anywhere; }
.prDetailSection { margin-top: 14px; }
.prDetailSection h3 { margin: 0 0 6px; font-size: 13px; }
.prDetailSection ul { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 5px; }
.prDetailSection li { display: flex; justify-content: space-between; gap: 12px; padding: 5px 0; border-top: 1px solid var(--border); font-size: 11px; }
.ghCommentList { gap: 8px; }
.ghCommentItem { flex-direction: column; gap: 4px; }
.ghCommentMeta { display: flex; justify-content: space-between; gap: 8px; color: var(--muted); font-size: 11px; }
.ghCommentBody { margin: 0; white-space: pre-wrap; font: inherit; font-size: 12px; line-height: 1.45; color: var(--text); overflow-wrap: anywhere; }
@media (min-width: 980px) {
  .prWorkspace--detail-open .prContent { grid-template-columns: minmax(0, 1.35fr) minmax(320px, .9fr); }
  .prDetailBackBtn { display: none; }
}
@media (max-width: 979px) {
  .prContent { display: flex; flex-direction: column; }
  .prListPane { flex: 1 1 auto; }
  .prWorkspace--detail-open .prFilterScroller,
  .prWorkspace--detail-open > .prNotice,
  .prWorkspace--detail-open .prListPane { display: none; }
  .prDetail { flex: 1 1 auto; border-left: 0; }
  .prDetailCloseBtn { display: none; }
}
@media (max-width: 640px) {
  .prFilterInput { width: 92px; }
  .prRowContainer { padding: 9px; }
}
</style>
