import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";

import type { IssueDetail, IssueSummary } from "../shared/issues.js";
import type { PullRequestDetail, PullRequestSummary } from "../shared/pullRequests.js";

let prListImpl: (url: string) => Promise<unknown> = async () => ({ items: [], nextCursor: null, partial: false, fetchedAt: 1 });
let prDetailImpl: (projectId: string, number: number) => Promise<unknown> = async () => ({ item: null, error: "missing", fetchedAt: 1 });
let prCachedRecord: unknown = null;
const prSavedPages: unknown[] = [];

let issueListImpl: (url: string) => Promise<unknown> = async () => ({ items: [], nextCursor: null, partial: false, fetchedAt: 1 });
let issueDetailImpl: (projectId: string, number: number) => Promise<unknown> = async () => ({ item: null, error: "missing", fetchedAt: 1 });
let issueCachedRecord: unknown = null;
const issueSavedPages: unknown[] = [];

vi.mock("../api/pullRequests", () => ({
  fetchPullRequests: (query: unknown, _signal?: AbortSignal) => prListImpl(queryToUrl(query as Record<string, unknown>)),
  fetchPullRequestDetail: (projectId: string, number: number) => prDetailImpl(projectId, number),
}));

vi.mock("../lib/pullRequestCache", () => ({
  getPullRequestFirstPageCache: () => ({
    load: async () => prCachedRecord,
    save: async (_projectId: string, _filters: unknown, items: unknown, fetchedAt: number) => {
      prSavedPages.push({ items, fetchedAt });
    },
    clearProject: async () => undefined,
  }),
}));

vi.mock("../api/issues", () => ({
  fetchIssues: (query: unknown, _signal?: AbortSignal) => issueListImpl(queryToUrl(query as Record<string, unknown>)),
  fetchIssueDetail: (projectId: string, number: number) => issueDetailImpl(projectId, number),
}));

vi.mock("../lib/issueCache", () => ({
  getIssueFirstPageCache: () => ({
    load: async () => issueCachedRecord,
    save: async (_projectId: string, _filters: unknown, items: unknown, fetchedAt: number) => {
      issueSavedPages.push({ items, fetchedAt });
    },
    clearProject: async () => undefined,
  }),
}));

function queryToUrl(query: Record<string, unknown>): string {
  return JSON.stringify(query);
}

function prSummary(number: number, overrides: Partial<PullRequestSummary> = {}): PullRequestSummary {
  return {
    number,
    repository: "Andy963/ads",
    title: `PR ${number}`,
    url: `https://github.com/Andy963/ads/pull/${number}`,
    state: "open",
    isDraft: false,
    author: "andy",
    updatedAt: "2026-11-20T10:00:00Z",
    createdAt: "2026-11-19T10:00:00Z",
    labels: [{ name: "enhancement", color: "a2eeef" }],
    checks: "passing",
    additions: 7,
    deletions: 2,
    headRefName: "feature/prs",
    baseRefName: "dev",
    ...overrides,
  };
}

function issueSummary(number: number, overrides: Partial<IssueSummary> = {}): IssueSummary {
  return {
    number,
    repository: "Andy963/ads",
    title: `Issue ${number}`,
    url: `https://github.com/Andy963/ads/issues/${number}`,
    state: "open",
    author: "andy",
    assignees: ["andy"],
    commentsCount: 2,
    updatedAt: "2026-11-20T10:00:00Z",
    createdAt: "2026-11-19T10:00:00Z",
    labels: [{ name: "bug", color: "d73a4a" }],
    ...overrides,
  };
}

async function mountWorkspace(initialSection: "issues" | "prs" = "prs") {
  const PullRequestsWorkspace = (await import("../components/PullRequestsWorkspace.vue")).default;
  const wrapper = mount(PullRequestsWorkspace, {
    props: { projectId: "p1", active: true, initialSection },
  });
  await flushPromises();
  return wrapper;
}

describe("PullRequestsWorkspace (Unified GitHub Issues & PRs)", () => {
  beforeEach(() => {
    prCachedRecord = null;
    prSavedPages.length = 0;
    prListImpl = async () => ({ items: [], nextCursor: null, partial: false, fetchedAt: 1 });
    prDetailImpl = async () => ({ item: null, error: "missing", fetchedAt: 1 });

    issueCachedRecord = null;
    issueSavedPages.length = 0;
    issueListImpl = async () => ({ items: [], nextCursor: null, partial: false, fetchedAt: 1 });
    issueDetailImpl = async () => ({ item: null, error: "missing", fetchedAt: 1 });
    globalThis.localStorage?.clear?.();
  });

  afterEach(() => {
    vi.clearAllMocks();
  });

  it("renders the cached first PR page before the live refresh completes", async () => {
    prCachedRecord = { items: [prSummary(41, { title: "Cached row" })], fetchedAt: 1 };
    let resolveList!: (value: unknown) => void;
    prListImpl = () => new Promise((resolve) => { resolveList = resolve; });
    const wrapper = await mountWorkspace("prs");

    expect(wrapper.get('[data-testid="pull-request-row-41"]').text()).toContain("Cached row");
    expect(wrapper.get('[data-testid="pr-cache-status"]').exists()).toBe(true);

    resolveList({ items: [prSummary(42, { title: "Fresh row" })], nextCursor: null, partial: false, fetchedAt: 2 });
    await flushPromises();
    expect(wrapper.find('[data-testid="pull-request-row-41"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="pull-request-row-42"]').text()).toContain("Fresh row");
    expect(prSavedPages).toHaveLength(1);
  });

  it("refreshes scoped PR filters and appends cursor pages without duplicates", async () => {
    const queries: Record<string, unknown>[] = [];
    prListImpl = async (encoded) => {
      const query = JSON.parse(encoded) as Record<string, unknown>;
      queries.push(query);
      if (query.state === "closed") return { items: [prSummary(50, { state: "closed" })], nextCursor: null, partial: false, fetchedAt: 3 };
      if (query.cursor) return { items: [prSummary(42), prSummary(43)], nextCursor: null, partial: false, fetchedAt: 3 };
      return { items: [prSummary(42)], nextCursor: "cursor-2", partial: false, fetchedAt: 2 };
    };
    const wrapper = await mountWorkspace("prs");
    expect(wrapper.find('[data-testid="pull-request-row-42"]').exists()).toBe(true);

    await wrapper.get(".prLoadMore").trigger("click");
    await flushPromises();
    expect(wrapper.findAll('[data-testid^="pull-request-row-"]')).toHaveLength(2);
    expect(wrapper.find('[data-testid="pull-request-row-43"]').exists()).toBe(true);
    expect(queries.some((query) => query.cursor === "cursor-2")).toBe(true);

    await wrapper.get('[data-testid="pr-filter-state-closed"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="pull-request-row-42"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="pull-request-row-50"]').exists()).toBe(true);
    expect(queries.at(-1)?.state).toBe("closed");

    await wrapper.get('[data-testid="pr-refresh"]').trigger("click");
    await flushPromises();
    expect(queries.at(-1)?.refresh).toBe(true);
  });

  it("keeps cached PR rows visible when the server returns an explicit offline error", async () => {
    prCachedRecord = { items: [prSummary(42)], fetchedAt: 1 };
    prListImpl = async () => ({ items: [], nextCursor: null, partial: false, error: "offline", fetchedAt: 2 });
    const wrapper = await mountWorkspace("prs");
    expect(wrapper.find('[data-testid="pull-request-row-42"]').exists()).toBe(true);
    expect(wrapper.get('[data-testid="pr-list-error"]').text()).toContain("offline");
    expect(wrapper.get('[data-testid="pr-list-error"]').text()).toContain("cached or partial rows");
  });

  it("ignores a stale PR pagination failure after the filter scope changes", async () => {
    let rejectOldPage!: (reason: unknown) => void;
    prListImpl = async (encoded) => {
      const query = JSON.parse(encoded) as Record<string, unknown>;
      if (query.state === "closed" && query.cursor === "closed-next") {
        return { items: [prSummary(61)], nextCursor: null, partial: false, fetchedAt: 4 };
      }
      if (query.state === "closed") {
        return { items: [prSummary(60, { state: "closed" })], nextCursor: "closed-next", partial: false, fetchedAt: 3 };
      }
      if (query.cursor === "old-next") {
        return new Promise((_, reject) => { rejectOldPage = reject; });
      }
      return { items: [prSummary(42)], nextCursor: "old-next", partial: false, fetchedAt: 1 };
    };
    const wrapper = await mountWorkspace("prs");
    await wrapper.get(".prLoadMore").trigger("click");
    await Promise.resolve();
    await wrapper.get('[data-testid="pr-filter-state-closed"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="pull-request-row-60"]').exists()).toBe(true);

    rejectOldPage(new Error("stale page failure"));
    await flushPromises();
    expect(wrapper.find('[data-testid="pr-list-error"]').exists()).toBe(false);

    await wrapper.get(".prLoadMore").trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="pull-request-row-61"]').exists()).toBe(true);
  });

  it("loads PR detail lazily, jumps to referenced issues, and emits Acopilot handoff", async () => {
    prListImpl = async () => ({ items: [prSummary(42, { title: "Fix issue #101" })], nextCursor: null, partial: false, fetchedAt: 1 });
    const detail: PullRequestDetail = {
      ...prSummary(42, { title: "Fix issue #101" }),
      body: "Closes #101\nRelated to #42 and #202",
      mergeable: "MERGEABLE",
      mergeStateStatus: "CLEAN",
      reviewDecision: "APPROVED",
      checksDetail: [{ name: "test", status: "COMPLETED", conclusion: "SUCCESS", detailsUrl: "https://ci" }],
      reviews: [{ author: "reviewer", state: "APPROVED", submittedAt: "2026-11-20T11:00:00Z" }],
      files: [{ path: "client/src/App.vue", additions: 2, deletions: 1 }],
    };
    const targetIssue: IssueDetail = {
      ...issueSummary(101, { title: "Dark mode support" }),
      body: "Add dark mode.",
      comments: [{ author: "reviewer", body: "Ship it!", createdAt: "2026-11-20T12:00:00Z" }],
    };
    let prDetailCalls = 0;
    prDetailImpl = async () => {
      prDetailCalls += 1;
      return { item: detail, fetchedAt: 2 };
    };
    issueListImpl = async () => ({ items: [issueSummary(101, { title: "Dark mode support" })], nextCursor: null, partial: false, fetchedAt: 3 });
    issueDetailImpl = async (_projectId, num) => ({
      item: num === 101 ? targetIssue : null,
      fetchedAt: 4,
    });

    const wrapper = await mountWorkspace("prs");
    expect(prDetailCalls).toBe(0);

    await wrapper.get('[data-testid="pull-request-row-42"]').trigger("click");
    await flushPromises();
    expect(prDetailCalls).toBe(1);
    expect(wrapper.get('[data-testid="pull-request-detail"]').text()).toContain("Closes #101");
    expect(wrapper.get('[data-testid="pull-request-detail"]').text()).toContain("client/src/App.vue");
    expect(wrapper.get('[data-testid="pull-request-detail"]').text()).toContain("reviewer");
    expect(wrapper.get('[data-testid="pull-request-detail"]').get("a").attributes("href")).toBe("https://github.com/Andy963/ads/pull/42");

    // Handoff from PR detail emits formatted prompt.
    await wrapper.get('[data-testid="pr-handoff-acopilot"]').trigger("click");
    expect(wrapper.emitted("referenceInAcopilot")?.[0]?.[0]).toEqual({
      kind: "pr",
      number: 42,
      title: "Fix issue #101",
      url: "https://github.com/Andy963/ads/pull/42",
      prompt: "请查看 PR #42: Fix issue #101",
    });

    // Cross-references omit self (#42) and include #101 and #202.
    expect(wrapper.find('[data-testid="pr-issue-ref-42"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="pr-issue-ref-101"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="pr-issue-ref-202"]').exists()).toBe(true);

    // Clicking #101 switches to Issues view and loads Issue #101 detail directly.
    await wrapper.get('[data-testid="pr-issue-ref-101"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="pull-requests-workspace"]').attributes("data-section")).toBe("issues");
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Dark mode support");
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Ship it!");
  });

  it("loads Issues by default, supports switching to PRs, filtering, pagination, and Acopilot handoff", async () => {
    const issueQueries: Record<string, unknown>[] = [];
    issueCachedRecord = { items: [issueSummary(90, { title: "Cached issue" })], fetchedAt: 1 };
    issueListImpl = async (encoded) => {
      const query = JSON.parse(encoded) as Record<string, unknown>;
      issueQueries.push(query);
      if (query.state === "closed") {
        return { items: [issueSummary(99, { state: "closed", title: "Closed issue" })], nextCursor: null, partial: false, fetchedAt: 4 };
      }
      if (query.cursor === "issue-p2") {
        return { items: [issueSummary(92, { title: "Second page issue" })], nextCursor: null, partial: false, fetchedAt: 3 };
      }
      return { items: [issueSummary(91, { title: "Open issue" })], nextCursor: "issue-p2", partial: false, fetchedAt: 2 };
    };
    prListImpl = async () => ({ items: [prSummary(12, { title: "Linked PR" })], nextCursor: null, partial: false, fetchedAt: 5 });

    const wrapper = await mountWorkspace("issues");
    expect(wrapper.get('[data-testid="pull-requests-workspace"]').attributes("data-section")).toBe("issues");
    expect(wrapper.get('[data-testid="issue-row-91"]').text()).toContain("Open issue");
    expect(issueSavedPages).toHaveLength(1);

    // Quick handoff directly from an Issue row.
    await wrapper.get('[data-testid="issue-row-handoff-91"]').trigger("click");
    expect(wrapper.emitted("referenceInAcopilot")?.[0]?.[0]).toEqual({
      kind: "issue",
      number: 91,
      title: "Open issue",
      url: "https://github.com/Andy963/ads/issues/91",
      prompt: "请处理 Issue #91: Open issue",
    });

    // Pagination appends without duplicates.
    await wrapper.get('[data-testid="issue-load-more"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="issue-row-92"]').exists()).toBe(true);

    // Filtering issues does not expose PR-only merged/checks filters.
    expect(wrapper.find('[data-testid="issue-filter-state-merged"]').exists()).toBe(false);
    await wrapper.get('[data-testid="issue-filter-state-closed"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="issue-row-99"]').exists()).toBe(true);
    expect(issueQueries.at(-1)?.state).toBe("closed");

    // Switching to PRs loads PRs lazily.
    await wrapper.get('[data-testid="github-section-prs"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="pull-requests-workspace"]').attributes("data-section")).toBe("prs");
    expect(wrapper.get('[data-testid="pull-request-row-12"]').text()).toContain("Linked PR");
  });
});
