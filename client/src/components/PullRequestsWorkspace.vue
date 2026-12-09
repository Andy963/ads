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

export type GitHubSection = "issues" | "prs";

export type GitHubReferencePayload = {
  kind: "issue" | "pr";
  number: number;
  title: string;
  url: string;
  prompt: string;
};

const SECTION_STORAGE_KEY = "ads.githubWorkspaceSection";

const props = defineProps<{
  projectId: string;
  active?: boolean;
  initialSection?: GitHubSection;
}>();

const emit = defineEmits<{
  (e: "referenceInAcopilot", payload: GitHubReferencePayload): void;
}>();

function readInitialSection(): GitHubSection {
  if (props.initialSection === "issues" || props.initialSection === "prs") {
    return props.initialSection;
  }
  try {
    const stored = globalThis.localStorage?.getItem(SECTION_STORAGE_KEY);
    if (stored === "issues" || stored === "prs") return stored;
  } catch {
    // Storage access is best-effort.
  }
  return "issues";
}

const activeSection = ref<GitHubSection>(readInitialSection());

function selectSection(section: GitHubSection): void {
  if (activeSection.value === section) return;
  activeSection.value = section;
  try {
    globalThis.localStorage?.setItem(SECTION_STORAGE_KEY, section);
  } catch {
    // Storage access is best-effort.
  }
  if (section === "issues" && !issuesLoadedOnce.value) {
    void loadIssueScope();
  } else if (section === "prs" && !prsLoadedOnce.value) {
    void loadPrScope();
  }
}

// ---------------------------------------------------------------------------
// Pull Requests state
// ---------------------------------------------------------------------------
const prState = ref<PullRequestState>("open");
const prInvolvement = ref<PullRequestInvolvement>("all");
const prChecks = ref<PullRequestChecks>("all");
const prLabelDraft = ref("");
const prLabels = ref<string[]>([]);
const prAuthorDraft = ref("");
const prAuthor = ref("");
const prItems = ref<PullRequestSummary[]>([]);
const prNextCursor = ref<string | null>(null);
const prLoading = ref(false);
const prLoadingMore = ref(false);
const prError = ref("");
const prCacheRestored = ref(false);
const prSelectedNumber = ref<number | null>(null);
const prDetail = ref<PullRequestDetail | null>(null);
const prDetailLoading = ref(false);
const prDetailError = ref("");
const prSentinel = ref<HTMLElement | null>(null);
const prsLoadedOnce = ref(false);
let prListController: AbortController | null = null;
let prLoadMoreController: AbortController | null = null;
let prDetailController: AbortController | null = null;
let prRequestGeneration = 0;
let prObserver: IntersectionObserver | null = null;

const prStateChoices: Array<{ id: PullRequestState; label: string }> = [
  { id: "open", label: "Open" },
  { id: "closed", label: "Closed" },
  { id: "merged", label: "Merged" },
  { id: "all", label: "All" },
];
const prInvolvementChoices: Array<{ id: PullRequestInvolvement; label: string }> = [
  { id: "all", label: "Everyone" },
  { id: "author", label: "Authored" },
  { id: "assignee", label: "Assigned" },
  { id: "mentions", label: "Mentions" },
  { id: "review-requested", label: "Review requested" },
];
const prCheckChoices: Array<{ id: PullRequestChecks; label: string }> = [
  { id: "all", label: "Any checks" },
  { id: "passing", label: "Passing" },
  { id: "failing", label: "Failing" },
  { id: "pending", label: "Pending" },
];

const prFilters = computed<PullRequestCacheFilters>(() => ({
  state: prState.value,
  involvement: prInvolvement.value,
  labels: prLabels.value,
  author: prAuthor.value,
  checks: prChecks.value,
}));

function buildPrQuery(cursor?: string, refresh = false): PullRequestListQuery {
  return {
    projectId: props.projectId,
    state: prState.value,
    involvement: prInvolvement.value,
    labels: prLabels.value,
    author: prAuthor.value,
    checks: prChecks.value,
    ...(cursor ? { cursor } : {}),
    limit: 20,
    ...(refresh ? { refresh: true } : {}),
  };
}

function dedupePrs(next: PullRequestSummary[]): PullRequestSummary[] {
  const seen = new Set(prItems.value.map((item) => item.number));
  return next.filter((item) => {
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

async function loadPrScope(forceRefresh = false): Promise<void> {
  prsLoadedOnce.value = true;
  const generation = ++prRequestGeneration;
  prListController?.abort();
  prLoadMoreController?.abort();
  prListController = new AbortController();
  prLoading.value = true;
  prLoadingMore.value = false;
  prError.value = "";
  prItems.value = [];
  prNextCursor.value = null;
  prCacheRestored.value = false;
  prSelectedNumber.value = null;
  prDetail.value = null;
  prDetailError.value = "";
  const cache = getPullRequestFirstPageCache();
  if (cache) {
    try {
      if (forceRefresh) {
        await cache.clearProject(props.projectId);
      } else {
        const record = await cache.load(props.projectId, prFilters.value);
        if (generation !== prRequestGeneration) return;
        if (record) {
          prItems.value = record.items;
          prCacheRestored.value = true;
        }
      }
    } catch {
      // Cache failures must not prevent a live refresh.
    }
  }
  try {
    const response = await fetchPullRequests(buildPrQuery(undefined, forceRefresh), prListController.signal);
    if (generation !== prRequestGeneration) return;
    prError.value = response.error ?? "";
    if (response.error && response.items.length === 0 && prItems.value.length > 0) {
      return;
    }
    prItems.value = response.items;
    prNextCursor.value = response.nextCursor;
    prCacheRestored.value = false;
    await persistPrFirstPage(response.items, response.fetchedAt);
  } catch (cause) {
    if (generation !== prRequestGeneration || (cause instanceof DOMException && cause.name === "AbortError")) return;
    prError.value = cause instanceof Error ? cause.message : String(cause);
  } finally {
    if (generation === prRequestGeneration) prLoading.value = false;
  }
}

async function loadMorePrs(): Promise<void> {
  if (prLoading.value || prLoadingMore.value || !prNextCursor.value) return;
  const generation = prRequestGeneration;
  prLoadMoreController?.abort();
  prLoadMoreController = new AbortController();
  prLoadingMore.value = true;
  prError.value = "";
  try {
    const response = await fetchPullRequests(buildPrQuery(prNextCursor.value), prLoadMoreController.signal);
    if (generation !== prRequestGeneration) return;
    prItems.value = [...prItems.value, ...dedupePrs(response.items)];
    prNextCursor.value = response.nextCursor;
    prError.value = response.error ?? "";
  } catch (cause) {
    if (generation !== prRequestGeneration || (cause instanceof DOMException && cause.name === "AbortError")) return;
    prError.value = cause instanceof Error ? cause.message : String(cause);
  } finally {
    if (generation === prRequestGeneration) prLoadingMore.value = false;
  }
}

async function openPrDetail(item: PullRequestSummary): Promise<void> {
  prSelectedNumber.value = item.number;
  prDetail.value = null;
  prDetailError.value = "";
  prDetailController?.abort();
  prDetailController = new AbortController();
  prDetailLoading.value = true;
  try {
    const response = await fetchPullRequestDetail(props.projectId, item.number, prDetailController.signal);
    if (prSelectedNumber.value !== item.number) return;
    prDetail.value = response.item ?? null;
    prDetailError.value = response.error ?? "";
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") return;
    prDetailError.value = cause instanceof Error ? cause.message : String(cause);
  } finally {
    if (prSelectedNumber.value === item.number) prDetailLoading.value = false;
  }
}

function applyPrLabels(): void {
  prLabels.value = [...new Set(prLabelDraft.value.split(",").map((value) => value.trim()).filter(Boolean))];
}

function applyPrAuthor(): void {
  prAuthor.value = prAuthorDraft.value.trim();
}

function clearPrFilters(): void {
  prState.value = "open";
  prInvolvement.value = "all";
  prChecks.value = "all";
  prLabelDraft.value = "";
  prLabels.value = [];
  prAuthorDraft.value = "";
  prAuthor.value = "";
}

// ---------------------------------------------------------------------------
// Issues state
// ---------------------------------------------------------------------------
const issueState = ref<IssueState>("open");
const issueInvolvement = ref<IssueInvolvement>("all");
const issueLabelDraft = ref("");
const issueLabels = ref<string[]>([]);
const issueAuthorDraft = ref("");
const issueAuthor = ref("");
const issueItems = ref<IssueSummary[]>([]);
const issueNextCursor = ref<string | null>(null);
const issueLoading = ref(false);
const issueLoadingMore = ref(false);
const issueError = ref("");
const issueCacheRestored = ref(false);
const issueSelectedNumber = ref<number | null>(null);
const issueDetail = ref<IssueDetail | null>(null);
const issueDetailLoading = ref(false);
const issueDetailError = ref("");
const issueSentinel = ref<HTMLElement | null>(null);
const issuesLoadedOnce = ref(false);
let issueListController: AbortController | null = null;
let issueLoadMoreController: AbortController | null = null;
let issueDetailController: AbortController | null = null;
let issueRequestGeneration = 0;
let issueObserver: IntersectionObserver | null = null;

const issueStateChoices: Array<{ id: IssueState; label: string }> = [
  { id: "open", label: "Open" },
  { id: "closed", label: "Closed" },
  { id: "all", label: "All" },
];
const issueInvolvementChoices: Array<{ id: IssueInvolvement; label: string }> = [
  { id: "all", label: "Everyone" },
  { id: "author", label: "Authored" },
  { id: "assignee", label: "Assigned" },
  { id: "mentions", label: "Mentions" },
];

const issueFilters = computed<IssueCacheFilters>(() => ({
  state: issueState.value,
  involvement: issueInvolvement.value,
  labels: issueLabels.value,
  author: issueAuthor.value,
}));

function buildIssueQuery(cursor?: string, refresh = false): IssueListQuery {
  return {
    projectId: props.projectId,
    state: issueState.value,
    involvement: issueInvolvement.value,
    labels: issueLabels.value,
    author: issueAuthor.value,
    ...(cursor ? { cursor } : {}),
    limit: 20,
    ...(refresh ? { refresh: true } : {}),
  };
}

function dedupeIssues(next: IssueSummary[]): IssueSummary[] {
  const seen = new Set(issueItems.value.map((item) => item.number));
  return next.filter((item) => {
    if (seen.has(item.number)) return false;
    seen.add(item.number);
    return true;
  });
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

async function loadIssueScope(forceRefresh = false, preserveSelection = false): Promise<void> {
  issuesLoadedOnce.value = true;
  const generation = ++issueRequestGeneration;
  issueListController?.abort();
  issueLoadMoreController?.abort();
  issueListController = new AbortController();
  issueLoading.value = true;
  issueLoadingMore.value = false;
  issueError.value = "";
  issueItems.value = [];
  issueNextCursor.value = null;
  issueCacheRestored.value = false;
  if (!preserveSelection) {
    issueSelectedNumber.value = null;
    issueDetail.value = null;
    issueDetailError.value = "";
  }
  const cache = getIssueFirstPageCache();
  if (cache) {
    try {
      if (forceRefresh) {
        await cache.clearProject(props.projectId);
      } else {
        const record = await cache.load(props.projectId, issueFilters.value);
        if (generation !== issueRequestGeneration) return;
        if (record) {
          issueItems.value = record.items;
          issueCacheRestored.value = true;
        }
      }
    } catch {
      // Cache failures must not prevent a live refresh.
    }
  }
  try {
    const response = await fetchIssues(buildIssueQuery(undefined, forceRefresh), issueListController.signal);
    if (generation !== issueRequestGeneration) return;
    issueError.value = response.error ?? "";
    if (response.error && response.items.length === 0 && issueItems.value.length > 0) {
      return;
    }
    issueItems.value = response.items;
    issueNextCursor.value = response.nextCursor;
    issueCacheRestored.value = false;
    await persistIssueFirstPage(response.items, response.fetchedAt);
  } catch (cause) {
    if (generation !== issueRequestGeneration || (cause instanceof DOMException && cause.name === "AbortError")) return;
    issueError.value = cause instanceof Error ? cause.message : String(cause);
  } finally {
    if (generation === issueRequestGeneration) issueLoading.value = false;
  }
}

async function loadMoreIssues(): Promise<void> {
  if (issueLoading.value || issueLoadingMore.value || !issueNextCursor.value) return;
  const generation = issueRequestGeneration;
  issueLoadMoreController?.abort();
  issueLoadMoreController = new AbortController();
  issueLoadingMore.value = true;
  issueError.value = "";
  try {
    const response = await fetchIssues(buildIssueQuery(issueNextCursor.value), issueLoadMoreController.signal);
    if (generation !== issueRequestGeneration) return;
    issueItems.value = [...issueItems.value, ...dedupeIssues(response.items)];
    issueNextCursor.value = response.nextCursor;
    issueError.value = response.error ?? "";
  } catch (cause) {
    if (generation !== issueRequestGeneration || (cause instanceof DOMException && cause.name === "AbortError")) return;
    issueError.value = cause instanceof Error ? cause.message : String(cause);
  } finally {
    if (generation === issueRequestGeneration) issueLoadingMore.value = false;
  }
}

async function openIssueDetailByNumber(issueNumber: number): Promise<void> {
  issueSelectedNumber.value = issueNumber;
  issueDetail.value = null;
  issueDetailError.value = "";
  issueDetailController?.abort();
  issueDetailController = new AbortController();
  issueDetailLoading.value = true;
  try {
    const response = await fetchIssueDetail(props.projectId, issueNumber, issueDetailController.signal);
    if (issueSelectedNumber.value !== issueNumber) return;
    issueDetail.value = response.item ?? null;
    issueDetailError.value = response.error ?? "";
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") return;
    issueDetailError.value = cause instanceof Error ? cause.message : String(cause);
  } finally {
    if (issueSelectedNumber.value === issueNumber) issueDetailLoading.value = false;
  }
}

function openIssueDetail(item: IssueSummary): void {
  void openIssueDetailByNumber(item.number);
}

function applyIssueLabels(): void {
  issueLabels.value = [...new Set(issueLabelDraft.value.split(",").map((value) => value.trim()).filter(Boolean))];
}

function applyIssueAuthor(): void {
  issueAuthor.value = issueAuthorDraft.value.trim();
}

function clearIssueFilters(): void {
  issueState.value = "open";
  issueInvolvement.value = "all";
  issueLabelDraft.value = "";
  issueLabels.value = [];
  issueAuthorDraft.value = "";
  issueAuthor.value = "";
}

// ---------------------------------------------------------------------------
// Shared formatting, cross-references, and Acopilot handoff
// ---------------------------------------------------------------------------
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

function jumpToIssue(issueNumber: number): void {
  activeSection.value = "issues";
  try {
    globalThis.localStorage?.setItem(SECTION_STORAGE_KEY, "issues");
  } catch {
    // Storage access is best-effort.
  }
  if (!issuesLoadedOnce.value) {
    void loadIssueScope(false, true);
  }
  void openIssueDetailByNumber(issueNumber);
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

function setupObservers(): void {
  prObserver?.disconnect();
  issueObserver?.disconnect();
  if (typeof IntersectionObserver === "undefined") return;
  if (prSentinel.value) {
    prObserver = new IntersectionObserver((entries) => {
      if (activeSection.value === "prs" && entries.some((entry) => entry.isIntersecting)) {
        void loadMorePrs();
      }
    }, { rootMargin: "240px 0px" });
    prObserver.observe(prSentinel.value);
  }
  if (issueSentinel.value) {
    issueObserver = new IntersectionObserver((entries) => {
      if (activeSection.value === "issues" && entries.some((entry) => entry.isIntersecting)) {
        void loadMoreIssues();
      }
    }, { rootMargin: "240px 0px" });
    issueObserver.observe(issueSentinel.value);
  }
}

watch(prFilters, () => {
  if (prsLoadedOnce.value) {
    void loadPrScope();
  }
});

watch(issueFilters, () => {
  if (issuesLoadedOnce.value) {
    void loadIssueScope();
  }
});

watch(
  () => props.projectId,
  () => {
    prsLoadedOnce.value = false;
    issuesLoadedOnce.value = false;
    prSelectedNumber.value = null;
    prDetail.value = null;
    issueSelectedNumber.value = null;
    issueDetail.value = null;
    if (activeSection.value === "issues") {
      void loadIssueScope();
    } else {
      void loadPrScope();
    }
  },
);

watch(activeSection, async () => {
  await nextTick();
  setupObservers();
});

onMounted(async () => {
  if (activeSection.value === "issues") {
    await loadIssueScope();
  } else {
    await loadPrScope();
  }
  await nextTick();
  setupObservers();
});

onBeforeUnmount(() => {
  prListController?.abort();
  prLoadMoreController?.abort();
  prDetailController?.abort();
  issueListController?.abort();
  issueLoadMoreController?.abort();
  issueDetailController?.abort();
  prObserver?.disconnect();
  issueObserver?.disconnect();
});
</script>

<template>
  <section
    class="prWorkspace"
    :data-active="active !== false"
    :data-section="activeSection"
    data-testid="pull-requests-workspace"
  >
    <div class="ghSectionBar">
      <div class="ghSectionTabs" role="tablist" aria-label="GitHub views">
        <button
          type="button"
          class="ghSectionTab"
          :class="{ active: activeSection === 'issues' }"
          role="tab"
          :aria-selected="activeSection === 'issues'"
          data-testid="github-section-issues"
          @click="selectSection('issues')"
        >
          Issues
        </button>
        <button
          type="button"
          class="ghSectionTab"
          :class="{ active: activeSection === 'prs' }"
          role="tab"
          :aria-selected="activeSection === 'prs'"
          data-testid="github-section-prs"
          @click="selectSection('prs')"
        >
          PRs
        </button>
      </div>
    </div>

    <!-- =================================================================== -->
    <!-- Issues view                                                         -->
    <!-- =================================================================== -->
    <template v-if="activeSection === 'issues'">
      <div class="prFilterScroller" role="group" aria-label="Issue filters">
        <div v-for="choice in issueStateChoices" :key="choice.id" class="prFilterGroup">
          <button
            type="button"
            class="prFilterChip"
            :class="{ active: issueState === choice.id }"
            :aria-pressed="issueState === choice.id"
            :data-testid="`issue-filter-state-${choice.id}`"
            @click="issueState = choice.id"
          >{{ choice.label }}</button>
        </div>
        <span class="prFilterDivider" aria-hidden="true" />
        <button
          v-for="choice in issueInvolvementChoices"
          :key="choice.id"
          type="button"
          class="prFilterChip"
          :class="{ active: issueInvolvement === choice.id }"
          :aria-pressed="issueInvolvement === choice.id"
          @click="issueInvolvement = choice.id"
        >{{ choice.label }}</button>
        <label class="prFilterInputWrap">
          <span>Labels</span>
          <input
            v-model="issueLabelDraft"
            class="prFilterInput"
            placeholder="bug, enhancement"
            @change="applyIssueLabels"
            @keydown.enter.prevent="applyIssueLabels"
          />
        </label>
        <label class="prFilterInputWrap">
          <span>Author</span>
          <input
            v-model="issueAuthorDraft"
            class="prFilterInput"
            placeholder="login"
            @change="applyIssueAuthor"
            @keydown.enter.prevent="applyIssueAuthor"
          />
        </label>
        <button type="button" class="prClearFilters" @click="clearIssueFilters">Clear</button>
        <button
          type="button"
          class="prRefresh"
          :disabled="issueLoading"
          data-testid="issue-refresh"
          @click="loadIssueScope(true)"
        >Refresh</button>
      </div>

      <div v-if="issueError" class="prNotice prNotice--error" role="status" data-testid="issue-list-error">
        {{ issueError }}{{ issueItems.length ? " · showing cached or partial rows" : "" }}
      </div>
      <div v-else-if="issueCacheRestored" class="prNotice" role="status" data-testid="issue-cache-status">
        Cached first page loaded; refreshing…
      </div>

      <div class="prContent">
        <div class="prListPane" :aria-busy="issueLoading">
          <div v-if="issueLoading && !issueItems.length" class="prState" role="status">Loading issues…</div>
          <div v-else-if="!issueItems.length" class="prState">
            <strong>No issues found</strong>
            <span>Adjust the filters or confirm this project has a GitHub remote.</span>
          </div>
          <ul v-else class="prList" aria-label="Issues">
            <li v-for="item in issueItems" :key="item.number" class="prRowContainer">
              <button
                type="button"
                class="prRow"
                :class="{ active: issueSelectedNumber === item.number }"
                :data-testid="`issue-row-${item.number}`"
                @click="openIssueDetail(item)"
              >
                <span class="prStateMark" :class="`prStateMark--issue-${item.state.toLowerCase()}`" aria-hidden="true" />
                <span class="prRowMain">
                  <span class="prRowTitleLine">
                    <span class="prRepoNumber">{{ item.repository }} #{{ item.number }}</span>
                    <span class="prTitle">{{ item.title }}</span>
                  </span>
                  <span class="prMeta">
                    <span>{{ item.author || "unknown" }}</span>
                    <span>updated {{ formatUpdatedAt(item.updatedAt) }}</span>
                    <span v-if="item.assignees.length">assignees: {{ item.assignees.join(", ") }}</span>
                    <span v-if="item.commentsCount > 0">{{ item.commentsCount }} comments</span>
                  </span>
                  <span v-if="item.labels.length" class="prLabels">
                    <span v-for="label in item.labels" :key="label.name" class="prLabel">{{ label.name }}</span>
                  </span>
                </span>
              </button>
              <button
                type="button"
                class="ghQuickHandoff"
                :data-testid="`issue-row-handoff-${item.number}`"
                title="引用到 Acopilot"
                @click="handoffIssue(item)"
              >
                引用到 Acopilot
              </button>
            </li>
          </ul>
          <div ref="issueSentinel" class="prSentinel" aria-hidden="true" />
          <button
            v-if="issueNextCursor"
            type="button"
            class="prLoadMore"
            data-testid="issue-load-more"
            :disabled="issueLoadingMore"
            @click="loadMoreIssues"
          >
            {{ issueLoadingMore ? "Loading…" : "Load more" }}
          </button>
        </div>

        <section
          v-if="issueSelectedNumber !== null"
          class="prDetail"
          aria-label="Issue detail"
          data-testid="issue-detail"
        >
          <div v-if="issueDetailLoading" class="prState" role="status">Loading issue detail…</div>
          <div v-else-if="issueDetailError && !issueDetail" class="prNotice prNotice--error" role="status">
            {{ issueDetailError }}
          </div>
          <template v-else-if="issueDetail">
            <header class="prDetailHeader">
              <div>
                <span class="prRepoNumber">{{ issueDetail.repository }} #{{ issueDetail.number }}</span>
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
            <div v-if="issueDetailError" class="prNotice prNotice--error" role="status">{{ issueDetailError }}</div>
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
                <li v-for="(comment, idx) in issueDetail.comments" :key="`${comment.author}:${comment.createdAt}:${idx}`" class="ghCommentItem">
                  <div class="ghCommentMeta">
                    <strong>{{ comment.author || "unknown" }}</strong>
                    <span>{{ formatUpdatedAt(comment.createdAt) }}</span>
                  </div>
                  <pre class="ghCommentBody">{{ comment.body }}</pre>
                </li>
              </ul>
            </section>
          </template>
        </section>
      </div>
    </template>

    <!-- =================================================================== -->
    <!-- Pull Requests view                                                  -->
    <!-- =================================================================== -->
    <template v-else>
      <div class="prFilterScroller" role="group" aria-label="Pull request filters">
        <div v-for="choice in prStateChoices" :key="choice.id" class="prFilterGroup">
          <button
            type="button"
            class="prFilterChip"
            :class="{ active: prState === choice.id }"
            :aria-pressed="prState === choice.id"
            :data-testid="`pr-filter-state-${choice.id}`"
            @click="prState = choice.id"
          >{{ choice.label }}</button>
        </div>
        <span class="prFilterDivider" aria-hidden="true" />
        <button
          v-for="choice in prInvolvementChoices"
          :key="choice.id"
          type="button"
          class="prFilterChip"
          :class="{ active: prInvolvement === choice.id }"
          :aria-pressed="prInvolvement === choice.id"
          @click="prInvolvement = choice.id"
        >{{ choice.label }}</button>
        <span class="prFilterDivider" aria-hidden="true" />
        <button
          v-for="choice in prCheckChoices"
          :key="choice.id"
          type="button"
          class="prFilterChip"
          :class="{ active: prChecks === choice.id }"
          :aria-pressed="prChecks === choice.id"
          @click="prChecks = choice.id"
        >{{ choice.label }}</button>
        <label class="prFilterInputWrap">
          <span>Labels</span>
          <input
            v-model="prLabelDraft"
            class="prFilterInput"
            placeholder="bug, enhancement"
            @change="applyPrLabels"
            @keydown.enter.prevent="applyPrLabels"
          />
        </label>
        <label class="prFilterInputWrap">
          <span>Author</span>
          <input
            v-model="prAuthorDraft"
            class="prFilterInput"
            placeholder="login"
            @change="applyPrAuthor"
            @keydown.enter.prevent="applyPrAuthor"
          />
        </label>
        <button type="button" class="prClearFilters" @click="clearPrFilters">Clear</button>
        <button type="button" class="prRefresh" :disabled="prLoading" data-testid="pr-refresh" @click="loadPrScope(true)">
          Refresh
        </button>
      </div>

      <div v-if="prError" class="prNotice prNotice--error" role="status" data-testid="pr-list-error">
        {{ prError }}{{ prItems.length ? " · showing cached or partial rows" : "" }}
      </div>
      <div v-else-if="prCacheRestored" class="prNotice" role="status" data-testid="pr-cache-status">
        Cached first page loaded; refreshing…
      </div>

      <div class="prContent">
        <div class="prListPane" :aria-busy="prLoading">
          <div v-if="prLoading && !prItems.length" class="prState" role="status">Loading pull requests…</div>
          <div v-else-if="!prItems.length" class="prState">
            <strong>No pull requests found</strong>
            <span>Adjust the filters or confirm this project has a GitHub remote.</span>
          </div>
          <ul v-else class="prList" aria-label="Pull requests">
            <li v-for="item in prItems" :key="item.number" class="prRowContainer">
              <button
                type="button"
                class="prRow"
                :class="{ active: prSelectedNumber === item.number }"
                :data-testid="`pull-request-row-${item.number}`"
                @click="openPrDetail(item)"
              >
                <span class="prStateMark" :class="`prStateMark--${item.state.toLowerCase()}`" aria-hidden="true" />
                <span class="prRowMain">
                  <span class="prRowTitleLine">
                    <span class="prRepoNumber">{{ item.repository }} #{{ item.number }}</span>
                    <span v-if="item.isDraft" class="prDraft">Draft</span>
                    <span class="prTitle">{{ item.title }}</span>
                  </span>
                  <span class="prMeta">
                    <span>{{ item.author || "unknown" }}</span>
                    <span>updated {{ formatUpdatedAt(item.updatedAt) }}</span>
                    <span class="prChecks" :class="`prChecks--${item.checks}`">{{ checkLabel(item.checks) }}</span>
                    <span class="prDiff prDiff--add">+{{ item.additions }}</span>
                    <span class="prDiff prDiff--del">-{{ item.deletions }}</span>
                  </span>
                  <span v-if="item.labels.length" class="prLabels">
                    <span v-for="label in item.labels" :key="label.name" class="prLabel">{{ label.name }}</span>
                  </span>
                </span>
              </button>
              <button
                type="button"
                class="ghQuickHandoff"
                :data-testid="`pr-row-handoff-${item.number}`"
                title="引用到 Acopilot"
                @click="handoffPr(item)"
              >
                引用到 Acopilot
              </button>
            </li>
          </ul>
          <div ref="prSentinel" class="prSentinel" aria-hidden="true" />
          <button v-if="prNextCursor" type="button" class="prLoadMore" :disabled="prLoadingMore" @click="loadMorePrs">
            {{ prLoadingMore ? "Loading…" : "Load more" }}
          </button>
        </div>

        <section
          v-if="prSelectedNumber !== null"
          class="prDetail"
          aria-label="Pull request detail"
          data-testid="pull-request-detail"
        >
          <div v-if="prDetailLoading" class="prState" role="status">Loading PR detail…</div>
          <div v-else-if="prDetailError && !prDetail" class="prNotice prNotice--error" role="status">{{ prDetailError }}</div>
          <template v-else-if="prDetail">
            <header class="prDetailHeader">
              <div>
                <span class="prRepoNumber">{{ prDetail.repository }} #{{ prDetail.number }}</span>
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
            <div v-if="prDetailError" class="prNotice prNotice--error" role="status">{{ prDetailError }}</div>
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
                @click="jumpToIssue(refNum)"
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
        </section>
      </div>
    </template>
  </section>
</template>

<style scoped>
.prWorkspace { height: 100%; min-height: 0; display: flex; flex-direction: column; background: var(--app-bg); }
.ghSectionBar {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 8px 12px 0;
}
.ghSectionTabs {
  display: inline-flex;
  padding: 3px;
  border-radius: 10px;
  background: var(--surface-2);
  border: 1px solid var(--border);
  gap: 2px;
}
.ghSectionTab {
  border: 0;
  border-radius: 7px;
  background: transparent;
  color: var(--muted);
  padding: 4px 14px;
  font: inherit;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
  transition: background-color 0.15s ease, color 0.15s ease;
}
.ghSectionTab.active {
  background: var(--surface);
  color: var(--text);
  box-shadow: var(--shadow-sm);
}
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
  display: flex;
  align-items: stretch;
  gap: 6px;
}
.prRow { flex: 1 1 auto; min-width: 0; border: 1px solid var(--border); border-radius: 12px; background: var(--surface); color: var(--text); padding: 10px; display: flex; gap: 9px; text-align: left; cursor: pointer; }
.prRow:hover, .prRow.active { border-color: var(--accent); background: var(--selection-bg); }
.ghQuickHandoff {
  flex: 0 0 auto;
  align-self: center;
  border: 1px solid var(--border);
  border-radius: 9px;
  background: var(--surface);
  color: var(--accent);
  padding: 5px 9px;
  font: inherit;
  font-size: 11px;
  font-weight: 600;
  white-space: nowrap;
  cursor: pointer;
}
.ghQuickHandoff:hover {
  border-color: var(--accent);
  background: var(--selection-bg);
}
.prStateMark { width: 9px; height: 9px; border-radius: 999px; margin-top: 5px; flex: 0 0 auto; background: #16a34a; }
.prStateMark--closed { background: #dc2626; }
.prStateMark--merged { background: #7c3aed; }
.prStateMark--issue-open { background: #16a34a; }
.prStateMark--issue-closed { background: #7c3aed; }
.prRowMain { min-width: 0; flex: 1; display: flex; flex-direction: column; gap: 5px; }
.prRowTitleLine { display: flex; gap: 7px; align-items: baseline; min-width: 0; flex-wrap: wrap; }
.prRepoNumber { color: var(--muted); font-size: 11px; font-family: var(--font-mono, monospace); }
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
.prDetail { min-height: 0; overflow-y: auto; padding: 12px; border-left: 1px solid var(--border); background: var(--surface); }
.prDetailHeader { display: flex; justify-content: space-between; align-items: flex-start; gap: 12px; flex-wrap: wrap; }
.prDetailHeader h2 { margin: 4px 0 0; font-size: 17px; }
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
@media (min-width: 980px) { .prContent { grid-template-columns: minmax(0, 1.35fr) minmax(320px, .9fr); } }
@media (max-width: 979px) { .prContent { display: flex; flex-direction: column; } .prListPane { flex: 1 1 auto; } .prDetail { flex: 0 0 min(52%, 440px); border-left: 0; border-top: 1px solid var(--border); } }
@media (max-width: 640px) {
  .prFilterInput { width: 92px; }
  .prRow { padding: 9px; }
  .prRowContainer { flex-direction: column; gap: 4px; }
  .ghQuickHandoff { align-self: flex-end; }
}
</style>
