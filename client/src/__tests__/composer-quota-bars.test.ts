import fs from "node:fs";
import path from "node:path";

import { afterEach, describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";
import { nextTick } from "vue";

import MainChatComposerPanel from "../components/MainChatComposerPanel.vue";
import type { AgyUsageQuotaSnapshot, ModelConfig } from "../api/types";
import {
  buildComposerQuotaBorderStyle,
  normalizeAgyUsageQuotaSnapshot,
  resolveComposerQuotaBars,
} from "../lib/agyUsageQuota";

function makeModels(): ModelConfig[] {
  return [
    {
      id: "m-gemini",
      modelId: "gemini-4-neon",
      displayName: "Gemini 4 Neon",
      provider: "antigravity",
      isEnabled: true,
      isDefault: true,
      configJson: { allowedAgents: ["agy"], reasoningEfforts: ["high"] },
    },
    {
      id: "m-claude",
      modelId: "claude-sonnet-4",
      displayName: "Claude Sonnet 4",
      provider: "antigravity",
      isEnabled: true,
      isDefault: false,
      configJson: { allowedAgents: ["agy"], reasoningEfforts: ["high"] },
    },
    {
      id: "m-native",
      modelId: "gpt-5",
      displayName: "GPT-5",
      provider: "OpenAI",
      isEnabled: true,
      isDefault: true,
    },
  ];
}

function makeSnapshot(nowMs: number): AgyUsageQuotaSnapshot {
  const future5h = new Date(nowMs + 2 * 60 * 60 * 1000).toISOString();
  const futureWeekly = new Date(nowMs + 48 * 60 * 60 * 1000).toISOString();
  return {
    queriedAt: nowMs - 60_000,
    groups: [
      {
        name: "Gemini Models",
        description: "Gemini 4 Hydrogen, Gemini 3.8 Flash",
        buckets: [
          {
            id: "gemini-5h",
            name: "Five Hour Limit Remaining",
            window: "5h",
            remainingFraction: 0.72,
            remainingPercent: 72,
            resetTime: future5h,
          },
          {
            id: "gemini-weekly",
            name: "Weekly Limit Remaining",
            window: "weekly",
            remainingFraction: 0.35,
            remainingPercent: 35,
            resetTime: futureWeekly,
          },
        ],
      },
      {
        name: "Claude and GPT models",
        description: "Third-party models",
        buckets: [
          {
            id: "3p-5h",
            name: "Five Hour Limit Remaining",
            window: "5h",
            remainingFraction: 0.12,
            remainingPercent: 12,
            resetTime: future5h,
          },
          {
            id: "3p-weekly",
            name: "Weekly Limit Remaining",
            window: "weekly",
            remainingFraction: 0.9,
            remainingPercent: 90,
            resetTime: futureWeekly,
          },
        ],
      },
    ],
  };
}

describe("MainChatComposerPanel Antigravity quota top/bottom border bars", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("renders 5h (top) and weekly (bottom) border progress vars for active agy model group without extra DOM rows, and hides on native/codex", async () => {
    const fixedNow = Date.UTC(2026, 11, 16, 8, 0, 0);
    vi.useFakeTimers();
    vi.setSystemTime(fixedNow);

    const quota = makeSnapshot(fixedNow);
    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        agents: [
          { id: "native", name: "Native", ready: true },
          { id: "codex", name: "Codex", ready: true },
          { id: "agy", name: "Antigravity", ready: true, usageQuota: quota },
        ],
        activeAgentId: "agy",
        models: makeModels(),
        modelId: "m-gemini",
        modelReasoningEffort: "high",
      },
    });
    await nextTick();

    const inputWrap = wrapper.get('[data-testid="composer-input-wrap"]');
    const wrapEl = inputWrap.element as HTMLElement;

    // Renders purely via .inputWrap styling without extra quota widgets outside or inside .composer.
    expect(wrapper.find(".composer").element.children).toHaveLength(1);
    expect(inputWrap.classes()).toContain("inputWrap--quota");
    expect(inputWrap.attributes("data-quota-group")).toBe("Gemini Models");
    expect(inputWrap.attributes("data-quota-5h-percent")).toBe("72");
    expect(inputWrap.attributes("data-quota-5h-tone")).toBe("healthy");
    expect(inputWrap.attributes("data-quota-weekly-percent")).toBe("35");
    expect(inputWrap.attributes("data-quota-weekly-tone")).toBe("medium");
    expect(wrapEl.style.getPropertyValue("--quota-5h-pct")).toBe("72%");
    expect(wrapEl.style.getPropertyValue("--quota-5h-color")).toBe("#34c759");
    expect(wrapEl.style.getPropertyValue("--quota-weekly-pct")).toBe("35%");
    expect(wrapEl.style.getPropertyValue("--quota-weekly-color")).toBe("#ff9f0a");
    expect(wrapEl.style.getPropertyValue("--quota-5h-track")).toBe("");
    expect(wrapEl.style.getPropertyValue("--quota-weekly-track")).toBe("");
    expect(inputWrap.attributes("title")).toContain("Gemini Models");
    expect(inputWrap.attributes("title")).toContain("5h 72%");
    expect(inputWrap.attributes("title")).toContain("Weekly 35%");

    // Switching to Claude model selects the Claude/GPT quota group and updates semantic colors.
    await wrapper.setProps({ modelId: "m-claude" });
    await nextTick();
    expect(inputWrap.attributes("data-quota-group")).toBe("Claude and GPT models");
    expect(inputWrap.attributes("data-quota-5h-percent")).toBe("12");
    expect(inputWrap.attributes("data-quota-5h-tone")).toBe("low");
    expect(inputWrap.attributes("data-quota-weekly-percent")).toBe("90");
    expect(inputWrap.attributes("data-quota-weekly-tone")).toBe("healthy");
    expect(wrapEl.style.getPropertyValue("--quota-5h-color")).toBe("#ff3b30");
    expect(wrapEl.style.getPropertyValue("--quota-weekly-color")).toBe("#34c759");

    // Switching runtime to native or codex hides both quota bars cleanly.
    await wrapper.setProps({ activeAgentId: "native", modelId: "m-native" });
    await nextTick();
    expect(inputWrap.classes()).not.toContain("inputWrap--quota");
    expect(inputWrap.attributes("data-quota-group")).toBeUndefined();
    expect(wrapEl.style.getPropertyValue("--quota-5h-pct")).toBe("");
    expect(inputWrap.attributes("title")).toBeUndefined();

    await wrapper.setProps({ activeAgentId: "codex" });
    await nextTick();
    expect(inputWrap.classes()).not.toContain("inputWrap--quota");

    wrapper.unmount();
  });

  it("marks elapsed resetTime buckets as stale muted tone while keeping unexpired buckets active", async () => {
    const fixedNow = Date.UTC(2026, 11, 16, 8, 0, 0);
    vi.useFakeTimers();
    vi.setSystemTime(fixedNow);

    const quota = makeSnapshot(fixedNow);
    quota.groups[0]!.buckets[0]!.resetTime = new Date(fixedNow - 60_000).toISOString();

    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        agents: [{ id: "agy", name: "Antigravity", ready: true, usageQuota: quota }],
        activeAgentId: "agy",
        models: makeModels(),
        modelId: "m-gemini",
      },
    });
    await nextTick();

    const inputWrap = wrapper.get('[data-testid="composer-input-wrap"]');
    const wrapEl = inputWrap.element as HTMLElement;
    expect(inputWrap.attributes("data-quota-5h-tone")).toBe("stale");
    expect(wrapEl.style.getPropertyValue("--quota-5h-color")).toBe("rgba(148, 163, 184, 0.5)");
    expect(inputWrap.attributes("data-quota-weekly-tone")).toBe("medium");
    expect(inputWrap.attributes("title")).toContain("awaiting refresh");

    wrapper.unmount();
  });

  it("preserves explicit 0% fraction without null coercion clobbering", () => {
    const normalized = normalizeAgyUsageQuotaSnapshot({
      queried_at: 1_795_900_000_000,
      groups: [
        {
          name: "Gemini Models",
          buckets: [
            {
              id: "gemini-5h",
              window: "5h",
              remaining_fraction: 0.44,
              remaining_percent: null,
            },
          ],
        },
      ],
    });
    expect(normalized?.groups[0]?.buckets[0]?.remainingPercent).toBe(44);
  });

  it("ignores 1970-01-01T00:00:00Z sentinel reset timestamps without leaking raw text into tooltips", () => {
    const fixedNow = Date.UTC(2026, 11, 29, 8, 0, 0);
    const resolved = resolveComposerQuotaBars({
      activeAgentId: "agy",
      modelId: "m-claude",
      modelDisplayName: "Claude Sonnet 4",
      nowMs: fixedNow,
      agents: [
        {
          id: "agy",
          usageQuota: {
            queriedAt: fixedNow - 10_000,
            groups: [
              {
                name: "Claude and GPT models",
                buckets: [
                  {
                    id: "3p-5h",
                    name: "Five Hour Limit Remaining",
                    window: "5h",
                    remainingFraction: 1,
                    remainingPercent: 100,
                    resetTime: "1970-01-01T00:00:00Z",
                  },
                  {
                    id: "3p-weekly",
                    name: "Weekly Limit Remaining",
                    window: "weekly",
                    remainingFraction: 1,
                    remainingPercent: 100,
                    resetTime: "1970-01-01T00:00:00Z",
                  },
                ],
              },
            ],
          },
        },
      ],
    });

    expect(resolved).not.toBeNull();
    expect(resolved?.fiveHour).toMatchObject({
      percent: 100,
      resetTime: null,
      resetTimeMs: null,
      stale: false,
      tone: "healthy",
    });
    expect(resolved?.weekly).toMatchObject({
      percent: 100,
      resetTime: null,
      resetTimeMs: null,
      stale: false,
      tone: "healthy",
    });
    expect(resolved?.tooltip).toBe("Claude and GPT models · 5h 100% · Weekly 100%");
    expect(resolved?.tooltip).not.toContain("1970-01-01");
  });

  it("filters composer quota model matching by active agent compatibility", async () => {
    const fixedNow = Date.UTC(2026, 11, 16, 8, 0, 0);
    vi.useFakeTimers();
    vi.setSystemTime(fixedNow);

    const quota = makeSnapshot(fixedNow);
    const models: ModelConfig[] = [
      ...makeModels(),
      {
        id: "m-codex-claude",
        modelId: "claude-sonnet-4",
        displayName: "Codex Claude Mirror",
        provider: "codex",
        isEnabled: true,
        isDefault: false,
      },
      {
        id: "m-native-gpt",
        modelId: "gpt-5.4",
        displayName: "GPT-5.4",
        provider: "OpenAI",
        isEnabled: true,
        isDefault: false,
      },
    ];

    // Transient switch to agy while modelId still holds a native model resolves to agy's compatible default.
    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        agents: [{ id: "agy", name: "Antigravity", ready: true, usageQuota: quota }],
        activeAgentId: "agy",
        models,
        modelId: "m-native-gpt",
      },
    });
    await nextTick();

    const inputWrap = wrapper.get('[data-testid="composer-input-wrap"]');
    expect(inputWrap.attributes("data-quota-group")).toBe("Gemini Models");

    wrapper.unmount();
  });

  it("renders quota progress directly on the original 1px border without track overlays", () => {
    const style = buildComposerQuotaBorderStyle({
      groupName: "Gemini Models",
      queriedAt: 1_795_900_000_000,
      fiveHour: { percent: 72, resetTime: null, resetTimeMs: null, stale: false, tone: "healthy" },
      weekly: { percent: 35, resetTime: null, resetTimeMs: null, stale: false, tone: "medium" },
      hasActiveFutureReset: false,
      tooltip: "Gemini Models",
    });
    expect(style).toEqual({
      "--quota-5h-pct": "72%",
      "--quota-5h-color": "#34c759",
      "--quota-weekly-pct": "35%",
      "--quota-weekly-color": "#ff9f0a",
    });
    expect(style).not.toHaveProperty("--quota-5h-track");
    expect(style).not.toHaveProperty("--quota-weekly-track");

    const source = fs.readFileSync(
      path.resolve(process.cwd(), "src/components/MainChatComposerPanel.vue"),
      "utf8",
    );
    const quotaRule = source.match(/\.inputWrap--quota\s*\{([\s\S]*?)\}/)?.[1] ?? "";
    expect(quotaRule).toContain("border-color: transparent;");
    expect(quotaRule).toContain("background-origin: padding-box, border-box, border-box, border-box;");
    expect(quotaRule).toContain("background-clip: padding-box, border-box, border-box, border-box;");
    expect(quotaRule).toContain("max(0px, 100% - 2 * var(--composer-radius))");
    expect(quotaRule).toContain("calc(var(--composer-border-width) + 1px)");
    expect(quotaRule).not.toContain("2.5px");
    expect(quotaRule).not.toContain("--quota-5h-track");
    expect(quotaRule).not.toContain("--quota-weekly-track");

    const quotaFocusRule = source.match(/\.inputWrap--quota:focus-within\s*\{([\s\S]*?)\}/)?.[1] ?? "";
    expect(quotaFocusRule).toContain("border-color: transparent;");

    const focusRule = source.match(/\.inputWrap:focus-within\s*\{([\s\S]*?)\}/)?.[1] ?? "";
    expect(focusRule).toContain("--composer-border-color: var(--accent);");
    expect(focusRule).not.toMatch(/(?:^|[\s;])border-color\s*:/);
  });
});
