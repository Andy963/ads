import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";

import type { IssueDetail, IssueSummary } from "../shared/issues.js";
import type { PullRequestDetail, PullRequestSummary } from "../shared/pullRequests.js";

let prListImpl: (url: string) => Promise<unknown> = async () => ({ items: [], nextCursor: null, partial: false, fetchedAt: 1 });
let prDetailImpl: (projectId: string, number: number, signal?: AbortSignal) => Promise<unknown> = async () => ({ item: null, error: "missing", fetchedAt: 1 });
let prCachedRecord: unknown = null;
const prSavedPages: unknown[] = [];

let issueListImpl: (url: string) => Promise<unknown> = async () => ({ items: [], nextCursor: null, partial: false, fetchedAt: 1 });
let issueDetailImpl: (projectId: string, number: number, signal?: AbortSignal) => Promise<unknown> = async () => ({ item: null, error: "missing", fetchedAt: 1 });
let issueCachedRecord: unknown = null;
const issueSavedPages: unknown[] = [];

vi.mock("../api/pullRequests", () => ({
  fetchPullRequests: (query: unknown, _signal?: AbortSignal) => prListImpl(queryToUrl(query as Record<string, unknown>)),
  fetchPullRequestDetail: (projectId: string, number: number, signal?: AbortSignal) => prDetailImpl(projectId, number, signal),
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
  fetchIssueDetail: (projectId: string, number: number, signal?: AbortSignal) => issueDetailImpl(projectId, number, signal),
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

async function mountWorkspace(initialKind?: "all" | "issue" | "pr") {
  const PullRequestsWorkspace = (await import("../components/PullRequestsWorkspace.vue")).default;
  const wrapper = mount(PullRequestsWorkspace, {
    props: { projectId: "p1", active: true, ...(initialKind ? { initialKind } : {}) },
  });
  await flushPromises();
  return wrapper;
}

describe("PullRequestsWorkspace (Unified GitHub Feed)", () => {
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

  it("merges issues and pull requests into one descending-number feed with explicit type badges and no sub-lane tabs", async () => {
    issueListImpl = async () => ({
      items: [issueSummary(855, { title: "Queue promote" }), issueSummary(852, { title: "Spinner fix" })],
      nextCursor: null,
      partial: false,
      fetchedAt: 2,
    });
    prListImpl = async () => ({
      items: [prSummary(857, { title: "Implement queue promote" }), prSummary(854, { title: "Compact subagent" })],
      nextCursor: null,
      partial: false,
      fetchedAt: 2,
    });

    const wrapper = await mountWorkspace();

    // No Issues | PRs sub-lane tabs exist.
    expect(wrapper.find('[data-testid="github-section-issues"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="github-section-prs"]').exists()).toBe(false);

    // Rows are ordered by descending GitHub number (#857, #855, #854, #852).
    const badges = wrapper.findAll('[data-testid^="github-kind-badge-"]');
    expect(badges.map((node) => node.attributes("data-testid"))).toEqual([
      "github-kind-badge-857",
      "github-kind-badge-855",
      "github-kind-badge-854",
      "github-kind-badge-852",
    ]);
    expect(badges.map((node) => node.text())).toEqual(["PR", "Issue", "PR", "Issue"]);
    expect(wrapper.get('[data-testid="github-kind-badge-857"]').classes()).toContain("ghKindBadge--pr");
    expect(wrapper.get('[data-testid="github-kind-badge-855"]').classes()).toContain("ghKindBadge--issue");
  });

  it("renders cached first pages for issues and PRs before live refresh completes", async () => {
    issueCachedRecord = { items: [issueSummary(40, { title: "Cached issue" })], fetchedAt: 1 };
    prCachedRecord = { items: [prSummary(41, { title: "Cached PR" })], fetchedAt: 1 };
    let resolveIssues!: (value: unknown) => void;
    let resolvePrs!: (value: unknown) => void;
    issueListImpl = () => new Promise((resolve) => { resolveIssues = resolve; });
    prListImpl = () => new Promise((resolve) => { resolvePrs = resolve; });

    const wrapper = await mountWorkspace();

    expect(wrapper.get('[data-testid="issue-row-40"]').text()).toContain("Cached issue");
    expect(wrapper.get('[data-testid="pull-request-row-41"]').text()).toContain("Cached PR");
    expect(wrapper.get('[data-testid="github-cache-status"]').exists()).toBe(true);

    resolveIssues({ items: [issueSummary(44, { title: "Fresh issue" })], nextCursor: null, partial: false, fetchedAt: 2 });
    resolvePrs({ items: [prSummary(42, { title: "Fresh PR" })], nextCursor: null, partial: false, fetchedAt: 2 });
    await flushPromises();

    expect(wrapper.find('[data-testid="issue-row-40"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="pull-request-row-41"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="issue-row-44"]').text()).toContain("Fresh issue");
    expect(wrapper.get('[data-testid="pull-request-row-42"]').text()).toContain("Fresh PR");
    expect(issueSavedPages).toHaveLength(1);
    expect(prSavedPages).toHaveLength(1);
  });

  it("supports kind filters, PR-only filter auto-scoping, refresh, and unified cursor pagination without duplicates", async () => {
    const prQueries: Record<string, unknown>[] = [];
    const issueQueries: Record<string, unknown>[] = [];
    prListImpl = async (encoded) => {
      const query = JSON.parse(encoded) as Record<string, unknown>;
      prQueries.push(query);
      if (query.state === "merged") return { items: [prSummary(60, { state: "merged" })], nextCursor: null, partial: false, fetchedAt: 4 };
      if (query.state === "closed") return { items: [prSummary(50, { state: "closed" })], nextCursor: null, partial: false, fetchedAt: 3 };
      if (query.cursor) return { items: [prSummary(42), prSummary(43)], nextCursor: null, partial: false, fetchedAt: 3 };
      return { items: [prSummary(42)], nextCursor: "pr-cursor-2", partial: false, fetchedAt: 2 };
    };
    issueListImpl = async (encoded) => {
      const query = JSON.parse(encoded) as Record<string, unknown>;
      issueQueries.push(query);
      if (query.state === "closed") return { items: [issueSummary(51, { state: "closed" })], nextCursor: null, partial: false, fetchedAt: 3 };
      if (query.cursor) return { items: [issueSummary(41), issueSummary(39)], nextCursor: null, partial: false, fetchedAt: 3 };
      return { items: [issueSummary(41)], nextCursor: "issue-cursor-2", partial: false, fetchedAt: 2 };
    };

    const wrapper = await mountWorkspace();
    expect(wrapper.find('[data-testid="pull-request-row-42"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="issue-row-41"]').exists()).toBe(true);

    // Unified load more appends both cursors without duplicates.
    await wrapper.get('[data-testid="github-load-more"]').trigger("click");
    await flushPromises();
    expect(wrapper.findAll('button.prRow[data-testid^="pull-request-row-"]')).toHaveLength(2);
    expect(wrapper.findAll('button.prRow[data-testid^="issue-row-"]')).toHaveLength(2);
    expect(prQueries.some((query) => query.cursor === "pr-cursor-2")).toBe(true);
    expect(issueQueries.some((query) => query.cursor === "issue-cursor-2")).toBe(true);

    // State filter applies to both sources.
    await wrapper.get('[data-testid="github-filter-state-closed"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="pull-request-row-50"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="issue-row-51"]').exists()).toBe(true);

    // Selecting PR-only state ("merged") skips issue queries.
    const issueQueryCountBeforeMerged = issueQueries.length;
    await wrapper.get('[data-testid="github-filter-state-merged"]').trigger("click");
    await flushPromises();
    expect(issueQueries.length).toBe(issueQueryCountBeforeMerged);
    expect(wrapper.find('[data-testid="pull-request-row-60"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="issue-row-51"]').exists()).toBe(false);

    // Clicking "Issue" kind chip resets PR-only state ("merged" -> "open") and fetches only issues.
    const prQueryCountBeforeIssueKind = prQueries.length;
    await wrapper.get('[data-testid="github-filter-kind-issue"]').trigger("click");
    await flushPromises();
    expect(prQueries.length).toBe(prQueryCountBeforeIssueKind);
    expect(issueQueries.at(-1)?.state).toBe("open");
    expect(wrapper.find('[data-testid="issue-row-41"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="pull-request-row-60"]').exists()).toBe(false);

    // Explicit refresh passes refresh=true.
    await wrapper.get('[data-testid="github-refresh"]').trigger("click");
    await flushPromises();
    expect(issueQueries.at(-1)?.refresh).toBe(true);
  });

  it("keeps cached rows visible when the server returns an explicit offline error", async () => {
    prCachedRecord = { items: [prSummary(42)], fetchedAt: 1 };
    prListImpl = async () => ({ items: [], nextCursor: null, partial: false, error: "offline", fetchedAt: 2 });
    issueListImpl = async () => ({ items: [], nextCursor: null, partial: false, fetchedAt: 2 });
    const wrapper = await mountWorkspace();
    expect(wrapper.find('[data-testid="pull-request-row-42"]').exists()).toBe(true);
    expect(wrapper.get('[data-testid="github-list-error"]').text()).toContain("offline");
    expect(wrapper.get('[data-testid="github-list-error"]').text()).toContain("cached or partial rows");
  });

  it("ignores a stale pagination failure after the filter scope changes", async () => {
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
    const wrapper = await mountWorkspace("pr");
    await wrapper.get('[data-testid="github-load-more"]').trigger("click");
    await Promise.resolve();
    await wrapper.get('[data-testid="github-filter-state-closed"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="pull-request-row-60"]').exists()).toBe(true);

    rejectOldPage(new Error("stale page failure"));
    await flushPromises();
    expect(wrapper.find('[data-testid="github-list-error"]').exists()).toBe(false);

    await wrapper.get('[data-testid="github-load-more"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="pull-request-row-61"]').exists()).toBe(true);
  });

  it("loads PR and Issue details lazily, jumps to referenced issues in place, and emits Acopilot handoff", async () => {
    prListImpl = async () => ({ items: [prSummary(42, { title: "Fix issue #101" })], nextCursor: null, partial: false, fetchedAt: 1 });
    issueListImpl = async () => ({ items: [issueSummary(101, { title: "Dark mode support" })], nextCursor: null, partial: false, fetchedAt: 1 });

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
    issueDetailImpl = async (_projectId, num) => ({
      item: num === 101 ? targetIssue : null,
      fetchedAt: 4,
    });

    const wrapper = await mountWorkspace();
    expect(prDetailCalls).toBe(0);

    // Quick handoff directly from an Issue row in the unified feed.
    await wrapper.get('[data-testid="issue-row-handoff-101"]').trigger("click");
    expect(wrapper.emitted("referenceInAcopilot")?.[0]?.[0]).toEqual({
      kind: "issue",
      number: 101,
      title: "Dark mode support",
      url: "https://github.com/Andy963/ads/issues/101",
      prompt: "请处理 Issue #101: Dark mode support",
    });

    // Open PR detail lazily and verify detail kind badge & fields.
    await wrapper.get('[data-testid="pull-request-row-42"]').trigger("click");
    await flushPromises();
    expect(prDetailCalls).toBe(1);
    expect(wrapper.get('[data-testid="detail-kind-badge"]').text()).toBe("PR");
    expect(wrapper.get('[data-testid="pull-request-detail"]').text()).toContain("Closes #101");
    expect(wrapper.get('[data-testid="pull-request-detail"]').text()).toContain("client/src/App.vue");
    expect(wrapper.get('[data-testid="pull-request-detail"]').get("a").attributes("href")).toBe("https://github.com/Andy963/ads/pull/42");

    // Handoff from PR detail emits formatted prompt.
    await wrapper.get('[data-testid="pr-handoff-acopilot"]').trigger("click");
    expect(wrapper.emitted("referenceInAcopilot")?.[1]?.[0]).toEqual({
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

    // Clicking #101 opens Issue #101 detail in place within the same unified workspace.
    await wrapper.get('[data-testid="pr-issue-ref-101"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="detail-kind-badge"]').text()).toBe("Issue");
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Dark mode support");
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Ship it!");
  });

  it("embeds quick handoff inside each card without nested buttons and keeps card click vs handoff isolated", async () => {
    issueListImpl = async () => ({ items: [issueSummary(101, { title: "Card handoff issue" })], nextCursor: null, partial: false, fetchedAt: 1 });
    prListImpl = async () => ({ items: [prSummary(42, { title: "Card handoff PR" })], nextCursor: null, partial: false, fetchedAt: 1 });

    let issueDetailCalls = 0;
    issueDetailImpl = async () => {
      issueDetailCalls += 1;
      return {
        item: { ...issueSummary(101, { title: "Card handoff issue" }), body: "Issue details", comments: [] },
        fetchedAt: 2,
      };
    };

    const wrapper = await mountWorkspace();
    const workspace = wrapper.get('[data-testid="pull-requests-workspace"]');
    expect(workspace.attributes("data-detail-open")).toBe("false");
    expect(workspace.classes()).not.toContain("prWorkspace--detail-open");

    const issueCard = wrapper.get('[data-testid="issue-card-101"]');
    const prCard = wrapper.get('[data-testid="pull-request-card-42"]');
    expect(issueCard.find(".prCardTop").exists()).toBe(true);
    expect(issueCard.find('[data-testid="github-kind-badge-101"]').exists()).toBe(true);
    expect(issueCard.find('button.ghQuickHandoff[data-testid="issue-row-handoff-101"]').exists()).toBe(true);
    expect(issueCard.find('button.prRow[data-testid="issue-row-101"]').exists()).toBe(true);
    expect(prCard.find('button.ghQuickHandoff[data-testid="pr-row-handoff-42"]').exists()).toBe(true);
    expect(prCard.find('button.prRow[data-testid="pull-request-row-42"]').exists()).toBe(true);

    // Ensure no <button> contains another <button>.
    for (const button of wrapper.findAll("button")) {
      expect(button.findAll("button")).toHaveLength(0);
    }

    // Clicking in-card handoff emits referenceInAcopilot without opening detail.
    await wrapper.get('[data-testid="issue-row-handoff-101"]').trigger("click");
    await flushPromises();
    expect(wrapper.emitted("referenceInAcopilot")).toHaveLength(1);
    expect(issueDetailCalls).toBe(0);
    expect(workspace.attributes("data-detail-open")).toBe("false");

    // Clicking the card row opens detail without emitting referenceInAcopilot.
    await wrapper.get('[data-testid="issue-row-101"]').trigger("click");
    await flushPromises();
    expect(issueDetailCalls).toBe(1);
    expect(wrapper.emitted("referenceInAcopilot")).toHaveLength(1);
    expect(workspace.attributes("data-detail-open")).toBe("true");
    expect(workspace.classes()).toContain("prWorkspace--detail-open");
    expect(issueCard.classes()).toContain("active");
  });

  it("supports back and close actions from detail top bar while preserving feed scroll position across cross-references", async () => {
    prListImpl = async () => ({ items: [prSummary(42, { title: "Fix #101" })], nextCursor: null, partial: false, fetchedAt: 1 });
    issueListImpl = async () => ({ items: [issueSummary(101, { title: "Scroll anchor issue" })], nextCursor: null, partial: false, fetchedAt: 1 });
    prDetailImpl = async () => ({
      item: {
        ...prSummary(42, { title: "Fix #101" }),
        body: "Closes #101",
        mergeable: "MERGEABLE",
        mergeStateStatus: "CLEAN",
        reviewDecision: "APPROVED",
        checksDetail: [],
        reviews: [],
        files: [],
      },
      fetchedAt: 2,
    });
    issueDetailImpl = async () => ({
      item: { ...issueSummary(101, { title: "Scroll anchor issue" }), body: "Body #101", comments: [] },
      fetchedAt: 3,
    });

    const wrapper = await mountWorkspace();
    const workspace = wrapper.get('[data-testid="pull-requests-workspace"]');
    const listPane = wrapper.get(".prListPane").element as HTMLElement;
    listPane.scrollTop = 180;

    // Open PR #42 detail and simulate narrow-screen hidden list reporting scrollTop=0 before jumping to #101.
    await wrapper.get('[data-testid="pull-request-row-42"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="github-detail-topbar"]').text()).toContain("Andy963/ads #42");
    listPane.scrollTop = 0;

    await wrapper.get('[data-testid="pr-issue-ref-101"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="github-detail-topbar"]').text()).toContain("Andy963/ads #101");

    // Clicking back restores the feed and the original list scroll offset.
    await wrapper.get('[data-testid="github-detail-back"]').trigger("click");
    await flushPromises();
    expect(workspace.attributes("data-detail-open")).toBe("false");
    expect(wrapper.find('[data-testid="issue-detail"]').exists()).toBe(false);
    expect(listPane.scrollTop).toBe(180);

    // Desktop close button also closes an open detail pane without resetting visible list scroll.
    listPane.scrollTop = 0;
    await wrapper.get(".prListPane").trigger("scroll");
    await wrapper.get('[data-testid="pull-request-row-42"]').trigger("click");
    await flushPromises();
    expect(workspace.attributes("data-detail-open")).toBe("true");
    listPane.scrollTop = 240;
    await wrapper.get(".prListPane").trigger("scroll");
    await wrapper.get('[data-testid="github-detail-close"]').trigger("click");
    await flushPromises();
    expect(workspace.attributes("data-detail-open")).toBe("false");
    expect(wrapper.find('[data-testid="pull-request-detail"]').exists()).toBe(false);
    expect(listPane.scrollTop).toBe(240);
  });

  it("aborts in-flight detail fetches on back navigation and ignores stale completion", async () => {
    issueListImpl = async () => ({ items: [issueSummary(101, { title: "Slow issue" })], nextCursor: null, partial: false, fetchedAt: 1 });
    let capturedSignal: AbortSignal | undefined;
    let resolveDetail!: (value: unknown) => void;
    issueDetailImpl = (_projectId, _number, signal) => {
      capturedSignal = signal;
      return new Promise((resolve) => {
        resolveDetail = resolve;
      });
    };

    const wrapper = await mountWorkspace();
    const workspace = wrapper.get('[data-testid="pull-requests-workspace"]');

    await wrapper.get('[data-testid="issue-row-101"]').trigger("click");
    await flushPromises();
    expect(workspace.attributes("data-detail-open")).toBe("true");
    expect(wrapper.get('[data-testid="github-detail-topbar"]').exists()).toBe(true);
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Loading issue detail…");

    // Back button remains accessible during loading and aborts the pending fetch.
    await wrapper.get('[data-testid="github-detail-back"]').trigger("click");
    await flushPromises();
    expect(capturedSignal?.aborted).toBe(true);
    expect(workspace.attributes("data-detail-open")).toBe("false");
    expect(wrapper.find('[data-testid="issue-detail"]').exists()).toBe(false);

    // Resolving the stale fetch afterward must not reopen detail.
    resolveDetail({
      item: { ...issueSummary(101, { title: "Slow issue" }), body: "Late body", comments: [] },
      fetchedAt: 2,
    });
    await flushPromises();
    expect(workspace.attributes("data-detail-open")).toBe("false");
    expect(wrapper.find('[data-testid="issue-detail"]').exists()).toBe(false);
  });

  it("keeps detail loading active when an aborted fetch settles after reopening the same item", async () => {
    issueListImpl = async () => ({ items: [issueSummary(101, { title: "Race issue" })], nextCursor: null, partial: false, fetchedAt: 1 });
    const pendingRequests: Array<{
      signal: AbortSignal | undefined;
      resolve: (value: unknown) => void;
      reject: (reason: unknown) => void;
    }> = [];
    issueDetailImpl = (_projectId, _number, signal) =>
      new Promise((resolve, reject) => {
        pendingRequests.push({ signal, resolve, reject });
      });

    const wrapper = await mountWorkspace();

    // First click starts request 1.
    await wrapper.get('[data-testid="issue-row-101"]').trigger("click");
    await flushPromises();
    expect(pendingRequests).toHaveLength(1);
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Loading issue detail…");

    // Back + immediate re-open of the same issue aborts request 1 and starts request 2.
    await wrapper.get('[data-testid="github-detail-back"]').trigger("click");
    await wrapper.get('[data-testid="issue-row-101"]').trigger("click");
    await flushPromises();
    expect(pendingRequests).toHaveLength(2);
    expect(pendingRequests[0]?.signal?.aborted).toBe(true);
    expect(pendingRequests[1]?.signal?.aborted).toBe(false);

    // Request 1 rejects with AbortError after request 2 is already active: loading must stay true.
    pendingRequests[0]?.reject(new DOMException("Aborted", "AbortError"));
    await flushPromises();
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Loading issue detail…");

    // Double-clicking the same row starts request 3 and aborts request 2; non-aborting stale resolution of request 2 must be ignored.
    await wrapper.get('[data-testid="issue-row-101"]').trigger("click");
    await flushPromises();
    expect(pendingRequests).toHaveLength(3);
    expect(pendingRequests[1]?.signal?.aborted).toBe(true);

    pendingRequests[1]?.resolve({
      item: { ...issueSummary(101, { title: "Race issue" }), body: "Stale response", comments: [] },
      fetchedAt: 2,
    });
    await flushPromises();
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Loading issue detail…");
    expect(wrapper.get('[data-testid="issue-detail"]').text()).not.toContain("Stale response");

    pendingRequests[2]?.resolve({
      item: { ...issueSummary(101, { title: "Race issue" }), body: "Fresh response", comments: [] },
      fetchedAt: 3,
    });
    await flushPromises();
    expect(wrapper.get('[data-testid="issue-detail"]').text()).toContain("Fresh response");
  });
});
