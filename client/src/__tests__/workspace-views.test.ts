import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { shallowMount } from "@vue/test-utils";
import { defineComponent } from "vue";

vi.mock("../api/client", () => {
  class ApiClient {
    constructor(_: { baseUrl: string }) {}
    async get<T>(url: string): Promise<T> {
      if (url === "/api/models") return [] as T;
      if (url === "/api/projects") return {
        projects: [{ id: "p1", workspaceRoot: "/w/ads", name: "ads", chatSessionId: "main" }],
        activeProjectId: "p1",
      } as T;
      if (url.startsWith("/api/paths/subdirs")) return { dirs: [], allowedDirs: [] } as T;
      if (url.startsWith("/api/paths/validate")) return { ok: false } as T;
      return {} as T;
    }
    async post<T>(): Promise<T> { return {} as T; }
    async patch<T>(): Promise<T> { return {} as T; }
    async delete<T>(): Promise<T> { return {} as T; }
  }
  return { ApiClient };
});

vi.mock("../api/ws", () => {
  class AdsWebSocket {
    onOpen?: () => void;
    onClose?: () => void;
    onError?: () => void;
    onMessage?: (message: unknown) => void;
    constructor(_: unknown) {}
    connect(): void { queueMicrotask(() => this.onOpen?.()); }
    close(): void {}
    send(): void {}
    sendPrompt(): void {}
    interrupt(): void {}
    clearHistory(): void {}
    cancelPrompt(): void {}
  }
  return {
    AdsWebSocket,
    getProjectWebSocketLane: (options: { lane: "actions" | "acopilot"; sessionId: string }) => new AdsWebSocket(options),
  };
});

vi.mock("../api/subagents", () => ({
  fetchSubagentDetail: vi.fn(async () => ({
    session: {
      childSessionId: "subagent-test-1",
      subagentId: "sub-1",
      authUserId: "u-1",
      sessionId: "p1",
      parentNamespace: "acopilot",
      parentChatSessionId: "acopilot",
      parentLogicalHistoryKey: "u-1::p1::acopilot",
      parentLaneGeneration: 1,
      parentClientMessageId: "cm-1",
      childHistoryKey: "u-1::p1::subagent-test-1",
      role: "research",
      title: "PR Clean-Room Reviewer",
      prompt: "Audit PR #861.",
      readOnly: true,
      transcriptMode: "full_thread",
      status: "completed",
      summary: "Audit complete.",
      output: "All checks passed.",
      startedAt: 1_700_000_000_000,
      completedAt: 1_700_000_005_000,
      elapsedMs: 5000,
      revision: 1,
      updatedAt: 1_700_000_005_000,
    },
    inFlight: false,
    latestSeq: 1,
    history: [
      { role: "user", text: "Audit PR #861.", ts: 1_700_000_000_000, kind: "text" },
      { role: "assistant", text: "All checks passed.", ts: 1_700_000_005_000, kind: "text" },
    ],
    events: [],
    hasMore: false,
    truncated: false,
  })),
}));

vi.mock("../components/LoginGate.vue", () => ({
  default: defineComponent({
    name: "LoginGate",
    emits: ["logged-in"],
    mounted() { queueMicrotask(() => this.$emit("logged-in", { id: "u-1", username: "admin" })); },
    template: "<div />",
  }),
}));

async function settleUi(wrapper: { vm: { $nextTick: () => Promise<void> } }): Promise<void> {
  for (let index = 0; index < 8; index += 1) {
    await wrapper.vm.$nextTick();
    await Promise.resolve();
  }
}

describe("project workspace views", () => {
  let previousInnerWidth: number;

  beforeEach(() => {
    previousInnerWidth = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { value: 1200, configurable: true });
    localStorage.clear();
  });

  afterEach(() => {
    Object.defineProperty(window, "innerWidth", { value: previousInnerWidth, configurable: true });
    localStorage.clear();
    vi.clearAllMocks();
  });

  it("renders PRs as a project data view without lane status, transcript, or model controls", async () => {
    const App = (await import("../App.vue")).default;
    const wrapper = shallowMount(App, { global: { stubs: { LoginGate: false, PullRequestsWorkspace: true } } });
    await settleUi(wrapper);

    const tabs = wrapper.findAll('[role="tab"]').map((tab) => tab.attributes("data-testid"));
    expect(tabs).toEqual(["lane-tab-acopilot", "lane-tab-prs"]);
    expect(wrapper.find('[data-testid="lane-model-controls"]').exists()).toBe(false);

    await wrapper.get('[data-testid="lane-tab-prs"]').trigger("click");
    await settleUi(wrapper);

    expect(wrapper.get(".app").attributes("data-active-workspace-view")).toBe("prs");
    expect(wrapper.find('[data-testid="lane-tab-status-prs"]').exists()).toBe(false);
    expect(wrapper.find('pull-requests-workspace-stub').attributes("projectid")).toBe("p1");
    expect(wrapper.get('[data-testid="lane-panel-acopilot"]').isVisible()).toBe(false);
    expect(wrapper.find('[data-testid="lane-panel-actions"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="lane-panel-prs"]').isVisible()).toBe(true);
    expect(wrapper.find('[data-testid="active-project-context"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="lane-new-session"]').exists()).toBe(false);

    Object.defineProperty(window, "innerWidth", { value: 390, configurable: true });
    window.dispatchEvent(new Event("resize"));
    await settleUi(wrapper);
    expect(wrapper.get(".app").attributes("data-active-workspace-view")).toBe("prs");
    Object.defineProperty(window, "innerWidth", { value: 1200, configurable: true });
    window.dispatchEvent(new Event("resize"));
    await settleUi(wrapper);

    await wrapper.get('[data-testid="lane-tab-acopilot"]').trigger("click");
    await settleUi(wrapper);
    expect(wrapper.get(".app").attributes("data-active-workspace-view")).toBe("acopilot");
    expect(wrapper.get('[data-testid="lane-panel-acopilot"]').attributes("style") ?? "").not.toContain("display: none");
    expect(wrapper.get('[data-testid="lane-panel-acopilot"]').attributes("aria-hidden")).toBeUndefined();
    expect(wrapper.get('[data-testid="lane-panel-prs"]').attributes("style") ?? "").toContain("display: none");
    expect(wrapper.get('[data-testid="lane-panel-prs"]').attributes("aria-hidden")).toBe("true");
    expect(wrapper.find('pull-requests-workspace-stub').exists()).toBe(false);
    expect(wrapper.find('[data-testid="lane-new-session"]').exists()).toBe(true);
  });

  it("hides lane session actions from the mobile PR view", async () => {
    Object.defineProperty(window, "innerWidth", { value: 390, configurable: true });
    const App = (await import("../App.vue")).default;
    const wrapper = shallowMount(App, { global: { stubs: { LoginGate: false, PullRequestsWorkspace: true } } });
    await settleUi(wrapper);

    expect(wrapper.find('[data-testid="mobile-context-menu-toggle"]').exists()).toBe(true);
    await wrapper.get('[data-testid="lane-tab-prs"]').trigger("click");
    await settleUi(wrapper);
    expect(wrapper.find('[data-testid="mobile-context-menu-toggle"]').exists()).toBe(false);

    await wrapper.get('[data-testid="lane-tab-acopilot"]').trigger("click");
    await settleUi(wrapper);
    expect(wrapper.find('[data-testid="mobile-context-menu-toggle"]').exists()).toBe(true);
  });

  it("uses an equal 2-column lane tab layout and 50% sliding pill for Acopilot and PRs", async () => {
    const fs = await import("node:fs");
    const path = await import("node:path");
    const css = fs.readFileSync(path.resolve(process.cwd(), "src/App.css"), "utf8");
    expect(css).toContain("grid-template-columns: repeat(2, minmax(0, 1fr));");
    expect(css).not.toContain("grid-template-columns: repeat(3, minmax(0, 1fr));");
    expect(css).toContain("width: 50%;");
    expect(css).not.toContain("width: 33.333333%;");
    expect(css).not.toContain('data-testid="lane-tab-actions"');
    expect(css).toContain('lane-tab-prs"].active)::before {\n    transform: translateX(calc(var(--lane-pill-progress, 1) * 100%));');
  });

  it("hands off a referenced GitHub issue or PR back to Acopilot composer draft", async () => {
    const App = (await import("../App.vue")).default;
    const wrapper = shallowMount(App, { global: { stubs: { LoginGate: false, PullRequestsWorkspace: true } } });
    await settleUi(wrapper);

    await wrapper.get('[data-testid="lane-tab-prs"]').trigger("click");
    await settleUi(wrapper);
    expect(wrapper.get(".app").attributes("data-active-workspace-view")).toBe("prs");

    const ghStub = wrapper.findComponent({ name: "PullRequestsWorkspace" });
    ghStub.vm.$emit("referenceInAcopilot", {
      kind: "issue",
      number: 847,
      title: "Unified GitHub workspace",
      url: "https://github.com/Andy963/ads/issues/847",
      prompt: "请处理 Issue #847: Unified GitHub workspace",
    });
    await settleUi(wrapper);

    expect(wrapper.get(".app").attributes("data-active-workspace-view")).toBe("acopilot");
    const mainChat = wrapper.findComponent({ name: "MainChatView" });
    expect(mainChat.props("draft")).toBe("请处理 Issue #847: Unified GitHub workspace");

    // A second handoff appends on a new line without discarding the existing draft.
    await wrapper.get('[data-testid="lane-tab-prs"]').trigger("click");
    await settleUi(wrapper);
    const ghStub2 = wrapper.findComponent({ name: "PullRequestsWorkspace" });
    ghStub2.vm.$emit("referenceInAcopilot", {
      kind: "pr",
      number: 848,
      title: "Brand icon PR",
      url: "https://github.com/Andy963/ads/pull/848",
      prompt: "请查看 PR #848: Brand icon PR",
    });
    await settleUi(wrapper);
    expect(mainChat.props("draft")).toBe("请处理 Issue #847: Unified GitHub workspace\n请查看 PR #848: Brand icon PR");
  });

  it("hides lane tabs while viewing a subagent thread and restores them on Escape or back with modal guards", async () => {
    const App = (await import("../App.vue")).default;
    const wrapper = shallowMount(App, {
      global: { stubs: { LoginGate: false, PullRequestsWorkspace: true, SubagentThreadView: true } },
    });
    await settleUi(wrapper);

    expect(wrapper.find('[data-testid="chat-control-surface"]').exists()).toBe(true);
    expect(wrapper.findComponent({ name: "SubagentThreadView" }).exists()).toBe(false);

    const openSubagent = async () => {
      const mainChat = wrapper.findComponent({ name: "MainChatView" });
      mainChat.vm.$emit("open-subagent", {
        id: "sub-1",
        childSessionId: "subagent-test-1",
        role: "research",
        title: "PR Clean-Room Reviewer",
        status: "completed",
        readOnly: true,
        steps: [],
      });
      await settleUi(wrapper);
    };

    await openSubagent();

    expect(wrapper.find('[data-testid="chat-control-surface"]').exists()).toBe(false);
    const subagentView = wrapper.findComponent({ name: "SubagentThreadView" });
    expect(subagentView.exists()).toBe(true);
    expect(subagentView.props("loadError")).toBeNull();

    // Escape must NOT close the subagent thread when a nested modal dialog (e.g., image viewer) is mounted.
    const modal = document.createElement("div");
    modal.setAttribute("aria-modal", "true");
    document.body.appendChild(modal);
    try {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
      await settleUi(wrapper);
      expect(wrapper.findComponent({ name: "SubagentThreadView" }).exists()).toBe(true);
    } finally {
      modal.remove();
    }

    // Escape with defaultPrevented must also be ignored.
    const cancelledEsc = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
    cancelledEsc.preventDefault();
    window.dispatchEvent(cancelledEsc);
    await settleUi(wrapper);
    expect(wrapper.findComponent({ name: "SubagentThreadView" }).exists()).toBe(true);

    // Escape without modals closes the active subagent thread and restores lane tabs.
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    await settleUi(wrapper);

    expect(wrapper.findComponent({ name: "SubagentThreadView" }).exists()).toBe(false);
    expect(wrapper.find('[data-testid="chat-control-surface"]').exists()).toBe(true);

    // Re-open and verify emitting `back` from SubagentThreadView closes it cleanly and restores lane tabs.
    await openSubagent();
    expect(wrapper.find('[data-testid="chat-control-surface"]').exists()).toBe(false);
    wrapper.findComponent({ name: "SubagentThreadView" }).vm.$emit("back");
    await settleUi(wrapper);

    expect(wrapper.findComponent({ name: "SubagentThreadView" }).exists()).toBe(false);
    expect(wrapper.find('[data-testid="chat-control-surface"]').exists()).toBe(true);
    wrapper.unmount();
  });

  it("suppresses drawer and lane swipes only while subagent is visible on mobile, and preserves mobile settings Escape/edge-swipe", async () => {
    Object.defineProperty(window, "innerWidth", { value: 390, configurable: true });
    const App = (await import("../App.vue")).default;
    const wrapper = shallowMount(App, {
      global: { stubs: { LoginGate: false, PullRequestsWorkspace: true, SubagentThreadView: true } },
    });
    await settleUi(wrapper);

    const dispatchTouch = async (target: Element, type: string, x: number | null, y: number | null, timeStamp: number) => {
      const ev = new Event(type, { bubbles: true, cancelable: true });
      Object.defineProperty(ev, "touches", {
        value: x !== null && y !== null ? [{ clientX: x, clientY: y }] : [],
      });
      Object.defineProperty(ev, "timeStamp", { value: timeStamp });
      target.dispatchEvent(ev);
      await settleUi(wrapper);
    };

    const mainChat = wrapper.findComponent({ name: "MainChatView" });
    mainChat.vm.$emit("open-subagent", {
      id: "sub-1",
      childSessionId: "subagent-test-1",
      role: "research",
      title: "PR Clean-Room Reviewer",
      status: "completed",
      readOnly: true,
      steps: [],
    });
    await settleUi(wrapper);
    expect(wrapper.find('[data-testid="chat-control-surface"]').exists()).toBe(false);

    // 1. Left-edge swipe while viewing subagent must NOT open the mobile project drawer.
    const appEl = wrapper.get(".app").element;
    await dispatchTouch(appEl, "touchstart", 10, 180, 10);
    await dispatchTouch(appEl, "touchmove", 180, 184, 50);
    await dispatchTouch(appEl, "touchend", null, null, 60);
    expect(wrapper.find('[data-testid="mobile-drawer"]').exists()).toBe(false);

    // 2. Lane swipe inside .lanePanels must NOT track while viewing subagent.
    const lanePanelsEl = wrapper.get(".lanePanels").element;
    await dispatchTouch(lanePanelsEl, "touchstart", 300, 180, 100);
    await dispatchTouch(lanePanelsEl, "touchmove", 120, 182, 140);
    expect(wrapper.get(".lanePanelsTrack").classes()).not.toContain("lanePanelsTrack--dragging");
    await dispatchTouch(lanePanelsEl, "touchend", null, null, 150);

    // 3. Navigating into Mobile Settings via the drawer menu yields drawer/Escape control back to Settings.
    await wrapper.get('[data-testid="mobile-drawer-toggle"]').trigger("click");
    await settleUi(wrapper);
    expect(wrapper.find('[data-testid="mobile-drawer"]').exists()).toBe(true);
    await wrapper.get('[data-testid="mobile-drawer-section-models"]').trigger("click");
    await settleUi(wrapper);
    expect(wrapper.find('[data-testid="mobile-drawer"]').exists()).toBe(false);

    // Escape in Mobile Settings must NOT close the hidden subagent thread.
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    await settleUi(wrapper);

    // Left-edge swipe in Mobile Settings MUST still reopen the mobile drawer.
    await dispatchTouch(appEl, "touchstart", 10, 180, 200);
    await dispatchTouch(appEl, "touchmove", 180, 184, 240);
    await dispatchTouch(appEl, "touchend", null, null, 250);
    expect(wrapper.find('[data-testid="mobile-drawer"]').exists()).toBe(true);

    // Returning to Projects shows the subagent thread was preserved (not closed by Escape in Settings).
    await wrapper.get('[data-testid="mobile-drawer-section-projects"]').trigger("click");
    await settleUi(wrapper);
    expect(wrapper.findComponent({ name: "SubagentThreadView" }).exists()).toBe(true);
    wrapper.unmount();
  });
});
