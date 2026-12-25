import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { nextTick } from "vue";
import { config, flushPromises, mount } from "@vue/test-utils";
import type { AgyAccountView, ModelConfig, RuntimesSnapshot } from "../api/types";
import {
  AGY_PENDING_LOGIN_TTL_MS,
  clearPendingAgyLoginView,
  hasPendingAgyLoginView,
  markPendingAgyLoginView,
} from "../lib/agyPendingLogin";
import { supportsAgentModel } from "../lib/model_agent";
import MainChatModelSelectors from "../components/MainChatModelSelectors.vue";
import ModelManager from "../components/ModelManager.vue";

describe("supportsAgentModel across native, codex, claude, and agy runtimes", () => {
  const providerBoundModel: ModelConfig = {
    id: "model-provider-gpt",
    modelId: "gpt-4.1",
    displayName: "GPT-4.1",
    provider: "OpenAI",
    providerId: "provider-openai",
    isEnabled: true,
    isDefault: true,
  };
  const codexAcpModel: ModelConfig = {
    id: "gpt-5.3-codex",
    modelId: "gpt-5.3-codex",
    displayName: "GPT-5.3 Codex",
    provider: "codex",
    providerId: null,
    isEnabled: true,
    isDefault: true,
    configJson: {
      allowedAgents: ["codex"],
      reasoningEfforts: ["medium", "high"],
      runtime: "codex",
    },
  };
  const claudeModel: ModelConfig = {
    id: "claude-sonnet-4",
    modelId: "claude-sonnet-4",
    displayName: "Claude Sonnet 4",
    provider: "Anthropic",
    providerId: "provider-anthropic",
    isEnabled: true,
    isDefault: false,
  };
  const agyModel: ModelConfig = {
    id: "gemini-2.5-pro",
    modelId: "gemini-2.5-pro",
    displayName: "Gemini 2.5 Pro",
    provider: "antigravity",
    isEnabled: true,
    isDefault: true,
    configJson: {
      allowedAgents: ["agy"],
      reasoningEfforts: ["low", "medium", "high"],
      runtime: "agy",
    },
  };

  const legacyProviderWithCodexTag: ModelConfig = {
    id: "model-legacy-provider",
    modelId: "gpt-5",
    displayName: "GPT-5 (Legacy Provider)",
    provider: "OpenAI",
    providerId: "provider-openai",
    isEnabled: true,
    isDefault: false,
    configJson: {
      allowedAgents: ["codex"],
    },
  };

  it("scopes Settings -> Providers models to native while codex and agy use ACP-discovered models", () => {
    expect(supportsAgentModel({ agentId: "native", model: providerBoundModel })).toBe(true);
    expect(supportsAgentModel({ agentId: "native", model: legacyProviderWithCodexTag })).toBe(true);
    expect(supportsAgentModel({ agentId: "native", model: claudeModel })).toBe(true);
    expect(supportsAgentModel({ agentId: "native", model: codexAcpModel })).toBe(false);
    expect(supportsAgentModel({ agentId: "native", model: agyModel })).toBe(false);

    expect(supportsAgentModel({ agentId: "codex", model: codexAcpModel })).toBe(true);
    expect(supportsAgentModel({ agentId: "codex", model: providerBoundModel })).toBe(false);
    expect(supportsAgentModel({ agentId: "codex", model: legacyProviderWithCodexTag })).toBe(false);
    expect(supportsAgentModel({ agentId: "codex", model: claudeModel })).toBe(false);
    expect(supportsAgentModel({ agentId: "codex", model: agyModel })).toBe(false);

    expect(supportsAgentModel({ agentId: "agy", model: agyModel })).toBe(true);
    expect(supportsAgentModel({ agentId: "agy", model: providerBoundModel })).toBe(false);
    expect(supportsAgentModel({ agentId: "agy", model: codexAcpModel })).toBe(false);
  });
});

describe("MainChatModelSelectors runtime switcher", () => {
  beforeEach(() => {
    config.global.stubs.teleport = true;
  });

  afterEach(() => {
    delete config.global.stubs.teleport;
  });

  it("renders flat runtime options, switches ready runtimes, and disables unready runtimes", async () => {
    const models: ModelConfig[] = [
      {
        id: "gpt-4.1",
        modelId: "gpt-4.1",
        displayName: "GPT-4.1",
        provider: "OpenAI",
        isEnabled: true,
        isDefault: true,
      },
      {
        id: "gemini-2.5-pro",
        modelId: "gemini-2.5-pro",
        displayName: "Gemini 2.5 Pro",
        provider: "antigravity",
        isEnabled: true,
        isDefault: true,
        configJson: { allowedAgents: ["agy"], reasoningEfforts: ["medium", "high"] },
      },
    ];
    const agents = [
      { id: "native", name: "Native", ready: true },
      { id: "codex", name: "Codex", ready: false, error: "codex CLI not found" },
      {
        id: "agy",
        name: "Antigravity",
        ready: true,
        accountEmail: "alice@example.com",
        tier: "Pro",
      },
    ];

    const wrapper = mount(MainChatModelSelectors, {
      props: {
        connected: true,
        busy: false,
        agents,
        activeAgentId: "native",
        models,
        modelId: "gpt-4.1",
        modelReasoningEffort: "high",
      },
    });
    await flushPromises();

    expect(wrapper.get('[data-testid="chat-capsule-agent"]').text()).toBe("Native");
    await wrapper.get('[data-testid="chat-model-capsule"]').trigger("click");
    await flushPromises();

    expect(wrapper.get('[data-testid="agent-picker-section"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="agy-account-picker-section"]').exists()).toBe(false);

    const codexBtn = wrapper.get('[data-testid="agent-picker-item-codex"]');
    expect(codexBtn.attributes("disabled")).toBeDefined();
    expect(codexBtn.text()).toContain("codex CLI not found");

    const agyBtn = wrapper.get('[data-testid="agent-picker-item-agy"]');
    expect(agyBtn.text()).toContain("Antigravity");
    expect(agyBtn.get('[data-testid="agent-picker-tier-agy"]').text()).toBe("Pro");
    expect(agyBtn.get('[data-testid="agent-picker-detail-agy"]').text()).toBe("alice@example.com");
    expect(agyBtn.text()).not.toContain("· agy");

    await agyBtn.trigger("click");
    expect(wrapper.emitted("switchAgent")).toEqual([["agy"]]);

    await wrapper.setProps({ activeAgentId: "agy" });
    await flushPromises();
    expect(wrapper.get('[data-testid="chat-capsule-agent"]').text()).toBe("Antigravity");

    wrapper.unmount();
  });

  it("allows opening picker to switch runtime even when active runtime has zero models", async () => {
    const wrapper = mount(MainChatModelSelectors, {
      props: {
        connected: true,
        busy: false,
        agents: [
          { id: "native", name: "Native", ready: true },
          { id: "agy", name: "Antigravity", ready: true, accountEmail: "solo@example.com" },
        ],
        activeAgentId: "native",
        models: [
          {
            id: "gemini-2.5-pro",
            modelId: "gemini-2.5-pro",
            displayName: "Gemini 2.5 Pro",
            provider: "antigravity",
            isEnabled: true,
            isDefault: true,
            configJson: { allowedAgents: ["agy"] },
          },
        ],
        modelId: "",
      },
    });
    await flushPromises();

    const capsule = wrapper.get('[data-testid="chat-model-capsule"]');
    expect(capsule.attributes("disabled")).toBeUndefined();
    await capsule.trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="agent-picker-section"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="agy-account-picker-section"]').exists()).toBe(false);
    const singleAgy = wrapper.get('[data-testid="agent-picker-item-agy"]');
    expect(singleAgy.get('[data-testid="agent-picker-detail-agy"]').text()).toBe("solo@example.com");
    expect(singleAgy.text()).not.toContain("· agy");

    await wrapper.setProps({
      agents: [
        { id: "native", name: "Native", ready: true },
        { id: "agy", name: "Antigravity", ready: true },
      ],
    });
    await flushPromises();
    expect(wrapper.find('[data-testid="agent-picker-detail-agy"]').exists()).toBe(false);
    wrapper.unmount();
  });
});

describe("AntigravityAccountsPanel inside ModelManager Runtimes tab", () => {
  beforeEach(() => {
    config.global.stubs.teleport = true;
    localStorage.clear();
    sessionStorage.clear();
  });

  afterEach(() => {
    delete config.global.stubs.teleport;
    vi.restoreAllMocks();
    localStorage.clear();
    sessionStorage.clear();
  });

  it("renders single host-default OAuth account without multi-account chrome, completes login, and signs out cleanly", async () => {
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "native",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        {
          id: "agy",
          name: "Antigravity",
          kind: "agy",
          ready: false,
          version: "1.5.18",
          error: "Sign in required for Antigravity.",
        },
      ],
    };
    const accounts: AgyAccountView[] = [
      {
        id: "default",
        agentId: "agy",
        label: "Google OAuth",
        authMethod: "oauth-personal",
        ready: false,
        status: "authentication_required",
        version: "1.5.18",
        accountEmail: null,
        tier: null,
        error: "Sign in required for Antigravity.",
        modelCount: 0,
        loginPending: false,
        authorizationUrl: null,
      },
    ];

    const authUrl = "https://accounts.google.com/o/oauth2/auth?response_type=code&state=s1";
    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") return structuredClone(snapshot);
        if (url === "/api/runtimes/agy/accounts") return structuredClone(accounts);
        return [];
      }),
      post: vi.fn(async (url: string) => {
        if (url === "/api/runtimes/agy/accounts/default/login/start") {
          accounts[0].loginPending = true;
          accounts[0].authorizationUrl = authUrl;
          return {
            accountId: "default",
            agentId: "agy",
            flowId: "flow-1",
            authorizationUrl: authUrl,
            redirectUri: "https://antigravity.google/oauth-callback",
            state: "s1",
          };
        }
        if (url === "/api/runtimes/agy/accounts/default/login/complete") {
          const postLoginQuota = {
            queriedAt: 1_764_500_000_000,
            groups: [
              {
                name: "Gemini Models",
                buckets: [
                  {
                    id: "gemini-5h",
                    name: "Five Hour Limit Remaining",
                    window: "5h" as const,
                    remainingFraction: 0.6331,
                    remainingPercent: 63,
                    resetTime: "2026-11-30T03:58:31Z",
                  },
                  {
                    id: "gemini-weekly",
                    name: "Weekly Limit Remaining",
                    window: "weekly" as const,
                    remainingFraction: 0.8612,
                    remainingPercent: 86,
                    resetTime: "2026-12-06T11:09:12Z",
                  },
                ],
              },
            ],
          };
          accounts[0].ready = true;
          accounts[0].status = "ready";
          accounts[0].accountEmail = "work@example.com";
          accounts[0].label = "work@example.com";
          accounts[0].tier = "Pro";
          accounts[0].error = null;
          accounts[0].modelCount = 2;
          accounts[0].loginPending = false;
          accounts[0].authorizationUrl = null;
          accounts[0].usageQuota = postLoginQuota;
          snapshot.agents[1].ready = true;
          snapshot.agents[1].accountEmail = "work@example.com";
          snapshot.agents[1].tier = "Pro";
          snapshot.agents[1].error = null;
          snapshot.agents[1].usageQuota = postLoginQuota;
          return structuredClone(accounts[0]);
        }
        if (url === "/api/runtimes/agy/accounts/default/logout") {
          accounts[0].ready = false;
          accounts[0].status = "authentication_required";
          accounts[0].accountEmail = null;
          accounts[0].label = "Google OAuth";
          accounts[0].tier = null;
          accounts[0].error = "Signed out. Sign in with Google OAuth to use Antigravity.";
          accounts[0].modelCount = 0;
          accounts[0].loginPending = false;
          accounts[0].authorizationUrl = null;
          accounts[0].usageQuota = null;
          snapshot.agents[1].ready = false;
          snapshot.agents[1].accountEmail = null;
          snapshot.agents[1].tier = null;
          snapshot.agents[1].error = accounts[0].error;
          snapshot.agents[1].usageQuota = null;
          return structuredClone(accounts[0]);
        }
        if (url === "/api/runtimes/refresh") {
          return structuredClone(snapshot);
        }
        return { success: true };
      }),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({ success: true })),
    };

    const wrapper = mount(ModelManager, { props: { api: api as any } });
    await flushPromises();

    expect(wrapper.get('[data-testid="runtime-settings-tab"]').attributes("aria-pressed")).toBe("true");
    expect(wrapper.get('[data-testid="settings-runtimes-panel"]').exists()).toBe(true);

    await wrapper.get('[data-testid="provider-settings-tab"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="settings-providers-panel"]').text()).toContain(
      "Native runtime providers",
    );

    await wrapper.get('[data-testid="runtime-settings-tab"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="settings-runtimes-panel"]').exists()).toBe(true);

    // No Add / Delete / Set-default / Default / Active multi-account chrome.
    expect(wrapper.find('[data-testid="agy-account-add"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="agy-account-default-default"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="agy-account-active-default"]').exists()).toBe(false);

    const card = wrapper.get('[data-testid="agy-account-row-default"]');
    expect(card.text()).toContain("Google OAuth");
    expect(card.text()).toContain("Sign in required");
    expect(card.find('[data-testid="agy-account-error-default"]').exists()).toBe(false);

    // Start OAuth flow and verify Copy sign-in link works and reopening ModelManager restores Runtimes + login card.
    const writeTextMock = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: writeTextMock },
      configurable: true,
    });
    await wrapper.get('[data-testid="agy-login-start-default"]').trigger("click");
    await flushPromises();
    const copyBtn = wrapper.get('[data-testid="agy-login-copy-default"]');
    expect(copyBtn.text()).toContain("Copy sign-in link");
    await copyBtn.trigger("click");
    await flushPromises();
    expect(writeTextMock).toHaveBeenCalledWith(authUrl);
    expect(copyBtn.text()).toContain("Copied");
    expect(wrapper.get('[data-testid="agy-accounts-block"] [role="status"]').text()).toContain(
      "Sign-in link copied",
    );
    expect(wrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);

    wrapper.unmount();
    localStorage.setItem("ads.modelSettingsSection", "providers");
    const restoredWrapper = mount(ModelManager, { props: { api: api as any, initialTab: "models" } });
    await flushPromises();
    expect(restoredWrapper.get('[data-testid="settings-runtimes-panel"]').exists()).toBe(true);
    expect(localStorage.getItem("ads.modelSettingsSection")).toBe("providers");
    expect(restoredWrapper.get('[data-testid="agy-login-link-default"]').attributes("href")).toBe(authUrl);
    const codeInput = restoredWrapper.get('[data-testid="agy-login-code-default"]');
    expect(codeInput.element.closest(".settingsField")).toBeNull();

    await codeInput.setValue("ok-code");
    await restoredWrapper.get('[data-testid="agy-login-complete-default"]').trigger("click");
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith(
      "/api/runtimes/agy/accounts/default/login/complete",
      { code: "ok-code" },
    );

    // Detected runtimes keeps Antigravity row free of account email or tier.
    const agyRuntimeRow = restoredWrapper.get('[data-testid="runtime-row-agy"]');
    expect(agyRuntimeRow.text()).toContain("Ready");
    expect(agyRuntimeRow.text()).toContain("agy · v1.5.18");
    expect(agyRuntimeRow.text()).not.toContain("work@example.com");
    expect(agyRuntimeRow.find('[data-testid="runtime-tier-agy"]').exists()).toBe(false);

    const readyCard = restoredWrapper.get('[data-testid="agy-account-row-default"]');
    expect(readyCard.text()).toContain("Ready · 2 models");
    expect(readyCard.get('[data-testid="agy-account-email-default"]').text()).toBe("work@example.com");
    expect(readyCard.get('[data-testid="agy-account-tier-default"]').text()).toBe("Pro");
    expect(readyCard.get('[data-testid="agy-usage-quota-default"]').text()).toContain("63%");
    expect(readyCard.get('[data-testid="agy-usage-quota-default"]').text()).toContain("86%");
    expect(readyCard.findAll(".agyActionBtn")).toHaveLength(0);

    // Overflow sheet contains Query usage, Refresh models, Re-authenticate, Sign out (and NO Set as default / Delete).
    await restoredWrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();
    expect(restoredWrapper.get('[data-testid="agy-account-actions-sheet"]').exists()).toBe(true);
    expect(restoredWrapper.get('[data-testid="agy-account-actions-meta"]').text()).toBe("Google OAuth");
    expect(restoredWrapper.find('[data-testid="agy-set-default-default"]').exists()).toBe(false);
    expect(restoredWrapper.find('[data-testid="agy-delete-default"]').exists()).toBe(false);
    expect(restoredWrapper.find('[data-testid="agy-login-start-default"]').exists()).toBe(true);
    await restoredWrapper.get('[data-testid="agy-logout-default"]').trigger("click");
    await flushPromises();
    expect(restoredWrapper.get('[data-testid="agy-accounts-block"] [role="status"]').text()).toContain(
      "Signed out",
    );
    expect(restoredWrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);
    expect(restoredWrapper.find('[data-testid="agy-account-actions-sheet"]').exists()).toBe(false);
    expect(restoredWrapper.get('[data-testid="agy-account-row-default"]').text()).toContain(
      "Signed out. Sign in with Google OAuth to use Antigravity.",
    );
    expect(restoredWrapper.find('[data-testid="agy-account-email-default"]').exists()).toBe(false);
    expect(restoredWrapper.find('[data-testid="agy-account-tier-default"]').exists()).toBe(false);
    expect(restoredWrapper.find('[data-testid="agy-usage-quota-default"]').exists()).toBe(false);
    expect(restoredWrapper.find('[data-testid="agy-login-start-default"]').exists()).toBe(true);

    // Sheet avoids duplicate data-testid when inline Sign in button is present.
    await restoredWrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();
    expect(restoredWrapper.find('[data-testid="agy-sheet-login-start-default"]').exists()).toBe(true);
    expect(restoredWrapper.findAll('[data-testid="agy-login-start-default"]')).toHaveLength(1);
    expect((restoredWrapper.emitted("changed") ?? []).length).toBeGreaterThanOrEqual(2);

    restoredWrapper.unmount();
  });

  it("opens desktop sign-in via popup without double-opening, validates empty code, and cancels cleanly", async () => {
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "native",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        { id: "agy", name: "Antigravity", kind: "agy", ready: false, error: "Sign in required" },
      ],
    };
    const accounts: AgyAccountView[] = [
      {
        id: "default",
        agentId: "agy",
        label: "Google OAuth",
        authMethod: "oauth-personal",
        ready: false,
        status: "authentication_required",
        error: "Sign in required",
        modelCount: 0,
        loginPending: false,
        authorizationUrl: null,
      },
    ];

    const authUrl = "https://accounts.google.com/o/oauth2/auth?response_type=code&state=s2";
    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") return structuredClone(snapshot);
        if (url === "/api/runtimes/agy/accounts") return structuredClone(accounts);
        return [];
      }),
      post: vi.fn(async (url: string) => {
        if (url === "/api/runtimes/agy/accounts/default/login/start") {
          accounts[0].loginPending = true;
          accounts[0].authorizationUrl = authUrl;
          return {
            accountId: "default",
            agentId: "agy",
            flowId: "flow-2",
            authorizationUrl: authUrl,
            redirectUri: "https://antigravity.google/oauth-callback",
            state: "s2",
          };
        }
        if (url === "/api/runtimes/agy/accounts/default/login/cancel") {
          accounts[0].loginPending = false;
          accounts[0].authorizationUrl = null;
          return { success: true };
        }
        return { success: true };
      }),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({ success: true })),
    };

    const replaceMock = vi.fn();
    const focusMock = vi.fn();
    const fakePopup: { opener: unknown; location: { replace: ReturnType<typeof vi.fn> }; focus: ReturnType<typeof vi.fn> } = {
      opener: window,
      location: { replace: replaceMock },
      focus: focusMock,
    };
    const openSpy = vi.spyOn(window, "open").mockReturnValue(fakePopup as unknown as Window);

    const wrapper = mount(ModelManager, { props: { api: api as any } });
    await flushPromises();
    await wrapper.get('[data-testid="runtime-settings-tab"]').trigger("click");
    await flushPromises();

    await wrapper.get('[data-testid="agy-login-start-default"]').trigger("click");
    await flushPromises();
    expect(hasPendingAgyLoginView()).toBe(true);
    expect(wrapper.find('[data-testid="agy-login-start-default"]').exists()).toBe(false);

    const link = wrapper.get('[data-testid="agy-login-link-default"]');

    const primaryClick = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 });
    link.element.dispatchEvent(primaryClick);
    expect(openSpy).toHaveBeenCalledWith("", "_blank", "popup=yes,width=540,height=720");
    expect(fakePopup.opener).toBeNull();
    expect(replaceMock).toHaveBeenCalledWith(authUrl);
    expect(focusMock).toHaveBeenCalled();
    expect(primaryClick.defaultPrevented).toBe(true);

    openSpy.mockClear();
    const cmdClick = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0, metaKey: true });
    link.element.dispatchEvent(cmdClick);
    expect(openSpy).not.toHaveBeenCalled();
    expect(cmdClick.defaultPrevented).toBe(false);

    openSpy.mockReturnValueOnce(null);
    const blockedClick = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 });
    link.element.dispatchEvent(blockedClick);
    expect(blockedClick.defaultPrevented).toBe(false);

    await wrapper.get('[data-testid="agy-login-complete-default"]').trigger("click");
    await flushPromises();
    expect(wrapper.text()).toContain("Paste the code from the Antigravity page first.");

    await wrapper.get('[data-testid="agy-login-cancel-default"]').trigger("click");
    await flushPromises();
    expect(hasPendingAgyLoginView()).toBe(false);

    const baseNow = Date.now();
    markPendingAgyLoginView();
    expect(hasPendingAgyLoginView(baseNow + AGY_PENDING_LOGIN_TTL_MS - 1000)).toBe(true);
    expect(hasPendingAgyLoginView(baseNow + AGY_PENDING_LOGIN_TTL_MS + 1000)).toBe(false);
    clearPendingAgyLoginView();

    wrapper.unmount();
  });

  it("renders cached 5h and weekly quota immediately and queries usage on demand", async () => {
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "agy",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        { id: "agy", name: "Antigravity", kind: "agy", ready: true, version: "1.5.18" },
      ],
    };
    const accounts: AgyAccountView[] = [
      {
        id: "default",
        agentId: "agy",
        label: "host@example.com",
        authMethod: "oauth-personal",
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: "host@example.com",
        tier: "Ultra",
        error: null,
        modelCount: 3,
        loginPending: false,
        authorizationUrl: null,
        usageQuota: {
          queriedAt: 1_795_900_000_000,
          groups: [
            {
              name: "Gemini Models",
              description: "Gemini 4 Hydrogen, Gemini 3.8 Flash",
              buckets: [
                {
                  id: "gemini-5h",
                  name: "Five Hour Limit Remaining",
                  window: "5h",
                  remainingFraction: 0.6331,
                  remainingPercent: 63,
                  resetTime: "2026-11-30T03:58:31Z",
                },
                {
                  id: "gemini-weekly",
                  name: "Weekly Limit Remaining",
                  window: "weekly",
                  remainingFraction: 0.8612,
                  remainingPercent: 86,
                  resetTime: "2026-12-06T11:09:12Z",
                },
              ],
            },
          ],
        },
      },
    ];

    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") return structuredClone(snapshot);
        if (url === "/api/runtimes/agy/accounts") return structuredClone(accounts);
        return [];
      }),
      post: vi.fn(async (url: string) => {
        if (url === "/api/runtimes/agy/accounts/default/usage") {
          const updated = structuredClone(accounts[0]);
          updated.usageQuota = {
            queriedAt: 1_795_902_000_000,
            groups: [
              {
                name: "Gemini Models",
                buckets: [
                  {
                    id: "gemini-5h",
                    name: "Five Hour Limit Remaining",
                    window: "5h",
                    remainingFraction: 0.41,
                    remainingPercent: 41,
                    resetTime: "2026-11-30T05:00:00Z",
                  },
                  {
                    id: "gemini-weekly",
                    name: "Weekly Limit Remaining",
                    window: "weekly",
                    remainingFraction: 0.79,
                    remainingPercent: 79,
                    resetTime: "2026-12-06T11:09:12Z",
                  },
                ],
              },
            ],
          };
          accounts[0] = structuredClone(updated);
          return updated;
        }
        return {};
      }),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({})),
    };

    const wrapper = mount(ModelManager, {
      props: { api: api as any, agent: "agy", initialSection: "runtimes" },
    });
    await flushPromises();

    expect(api.post).not.toHaveBeenCalled();
    expect(wrapper.find('[data-testid="agy-usage-query-active"]').exists()).toBe(false);
    const quotaBox = wrapper.get('[data-testid="agy-usage-quota-default"]');
    expect(quotaBox.text()).toContain("Gemini Models");
    expect(quotaBox.find(".agyUsageGroupDesc").exists()).toBe(false);
    expect(quotaBox.text()).not.toContain("Gemini 4 Hydrogen");
    expect(quotaBox.text()).toContain("5h remaining");
    expect(quotaBox.text()).toContain("63%");
    expect(quotaBox.text()).toContain("Weekly remaining");
    expect(quotaBox.text()).toContain("86%");
    expect(quotaBox.text()).toContain("Last checked");
    expect(quotaBox.text().toLowerCase()).not.toContain("token");
    expect(quotaBox.text()).not.toContain("$");
    expect(wrapper.get('[data-testid="agy-accounts-note"]').text().trim()).toBe(
      "Host Antigravity OAuth session.",
    );

    await wrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-usage-query-default"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="agy-account-actions-sheet"]').exists()).toBe(false);
    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/accounts/default/usage", {});
    expect(wrapper.get('[data-testid="agy-usage-quota-default"]').text()).toContain("41%");
    expect(wrapper.get('[data-testid="agy-usage-quota-default"]').text()).toContain("79%");
    expect(wrapper.get('[data-testid="agy-accounts-block"] [role="status"]').text()).toContain(
      'Updated 5h & weekly quota for "host@example.com".',
    );
    expect(wrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);

    wrapper.unmount();
  });

  it("updates displayed account email and emits changed when /usage detects external drift", async () => {
    const accounts: AgyAccountView[] = [
      {
        id: "default",
        agentId: "agy",
        label: "old@example.com",
        authMethod: "oauth-personal",
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: "old@example.com",
        tier: "Pro",
        error: null,
        modelCount: 2,
        loginPending: false,
        authorizationUrl: null,
        usageQuota: null,
      },
    ];
    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") {
          return {
            activeAgentId: "agy",
            agents: [
              { id: "native", name: "Native", kind: "native", ready: true },
              { id: "agy", name: "Antigravity", kind: "agy", ready: true, version: "1.5.18" },
            ],
          };
        }
        if (url === "/api/runtimes/agy/accounts") return structuredClone(accounts);
        return [];
      }),
      post: vi.fn(async (url: string) => {
        if (url === "/api/runtimes/agy/accounts/default/usage") {
          const updated: AgyAccountView = {
            ...structuredClone(accounts[0]),
            label: "new@example.com",
            accountEmail: "new@example.com",
            tier: null,
            usageQuota: {
              queriedAt: 1_795_905_000_000,
              groups: [
                {
                  name: "Gemini Models",
                  buckets: [
                    {
                      id: "gemini-5h",
                      name: "Five Hour Limit Remaining",
                      window: "5h",
                      remainingFraction: 0.9,
                      remainingPercent: 90,
                    },
                  ],
                },
              ],
            },
          };
          accounts[0] = structuredClone(updated);
          return updated;
        }
        return {};
      }),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({})),
    };

    const wrapper = mount(ModelManager, {
      props: { api: api as any, agent: "agy", initialSection: "runtimes" },
    });
    await flushPromises();

    expect(wrapper.text()).toContain("old@example.com");
    await wrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-usage-query-default"]').trigger("click");
    await flushPromises();

    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/accounts/default/usage", {});
    expect(wrapper.text()).toContain("new@example.com");
    expect(wrapper.emitted("changed")?.length).toBe(1);

    wrapper.unmount();
  });

  it("resets Copy sign-in link feedback after 2s and surfaces clipboard errors cleanly", async () => {
    const authUrl = "https://accounts.google.com/o/oauth2/auth?response_type=code&state=copy-err";
    const api = {
      get: vi.fn(async (path: string) => {
        if (path === "/api/runtimes") {
          return {
            activeAgentId: "agy",
            agents: [
              {
                id: "agy",
                name: "Antigravity",
                kind: "agy",
                ready: false,
                accountId: "default",
                authMethod: "oauth-personal",
              },
            ],
          };
        }
        if (path === "/api/runtimes/agy/accounts") {
          return [
            {
              id: "default",
              agentId: "agy",
              label: "Google OAuth",
              authMethod: "oauth-personal",
              ready: false,
              status: "authentication_required",
              modelCount: 0,
              loginPending: true,
              authorizationUrl: authUrl,
            },
          ];
        }
        return [];
      }),
      post: vi.fn(async () => ({})),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({})),
    };

    const writeTextMock = vi
      .fn()
      .mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce(undefined)
      .mockRejectedValueOnce(new Error("clipboard blocked"));
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: writeTextMock },
      configurable: true,
    });
    const originalExecCommand = (document as Document & { execCommand?: unknown }).execCommand;
    Object.defineProperty(document, "execCommand", {
      value: vi.fn(() => false),
      configurable: true,
      writable: true,
    });

    const wrapper = mount(ModelManager, {
      props: { api: api as any, initialSection: "runtimes" },
    });
    await flushPromises();

    vi.useFakeTimers();
    try {
      const copyBtn = wrapper.get('[data-testid="agy-login-copy-default"]');
      expect(copyBtn.text()).toContain("Copy sign-in link");

      await copyBtn.trigger("click");
      await Promise.resolve();
      await nextTick();
      expect(copyBtn.text()).toContain("Copied");
      expect(wrapper.get('[data-testid="agy-accounts-block"] [role="status"]').text()).toContain(
        "Sign-in link copied",
      );
      expect(wrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);

      await vi.advanceTimersByTimeAsync(2000);
      await nextTick();
      expect(copyBtn.text()).toContain("Copy sign-in link");
      expect(copyBtn.text()).not.toContain("Copied");

      await copyBtn.trigger("click");
      await Promise.resolve();
      await nextTick();
      expect(copyBtn.text()).toContain("Copied");

      await copyBtn.trigger("click");
      await Promise.resolve();
      await nextTick();
      expect(copyBtn.text()).toContain("Copy sign-in link");
      expect(copyBtn.text()).not.toContain("Copied");
      expect(wrapper.get('[data-testid="agy-accounts-block"] [role="alert"]').text()).toContain(
        "Unable to copy sign-in link.",
      );
      expect(wrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);
    } finally {
      vi.useRealTimers();
      if (originalExecCommand === undefined) {
        delete (document as Document & { execCommand?: unknown }).execCommand;
      } else {
        Object.defineProperty(document, "execCommand", {
          value: originalExecCommand,
          configurable: true,
          writable: true,
        });
      }
      wrapper.unmount();
    }
  });

  it("scopes account feedback inside agy-accounts-block while keeping panel/detected-runtime feedback at top", async () => {
    const authUrl = "https://accounts.google.com/o/oauth2/auth?response_type=code&state=scope-test";
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "agy",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        { id: "agy", name: "Antigravity", kind: "agy", ready: true, version: "1.5.24" },
      ],
    };
    const account: AgyAccountView = {
      id: "default",
      agentId: "agy",
      label: "alice@example.com",
      authMethod: "oauth-personal",
      ready: true,
      status: "ready",
      version: "1.5.24",
      accountEmail: "alice@example.com",
      error: null,
      modelCount: 2,
      loginPending: false,
      authorizationUrl: null,
      usageQuota: null,
    };

    const api = {
      get: vi.fn(async (path: string) => {
        if (path === "/api/runtimes") return structuredClone(snapshot);
        if (path === "/api/runtimes/agy/accounts") return [structuredClone(account)];
        throw new Error(`Unexpected GET ${path}`);
      }),
      post: vi.fn(async (path: string) => {
        if (path === "/api/runtimes/agy/accounts/default/usage") {
          throw new Error("Quota endpoint unavailable");
        }
        if (path === "/api/runtimes/agy/accounts/default/login/start") {
          return {
            accountId: "default",
            agentId: "agy",
            flowId: "flow-scope",
            authorizationUrl: authUrl,
            redirectUri: "https://antigravity.google/oauth-callback",
            state: "scope-test",
          };
        }
        if (path === "/api/runtimes/refresh") {
          return structuredClone(snapshot);
        }
        return {};
      }),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({})),
    };

    const wrapper = mount(ModelManager, {
      props: { api: api as any, initialSection: "runtimes" },
    });
    await flushPromises();

    // Query usage error stays inside agy-accounts-block, not above detected-runtimes-block.
    await wrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-usage-query-default"]').trigger("click");
    await flushPromises();

    expect(wrapper.get('[data-testid="agy-accounts-block"] [role="alert"]').text()).toContain(
      "Quota endpoint unavailable",
    );
    expect(wrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);

    // Refresh all runtimes clears account feedback and renders notice at panel level.
    await wrapper.get('[data-testid="runtimes-refresh-all"]').trigger("click");
    await flushPromises();

    expect(wrapper.get('[data-testid="runtimes-panel-feedback"][role="status"]').text()).toContain(
      "Runtimes re-probed.",
    );
    expect(wrapper.find('[data-testid="agy-account-feedback"]').exists()).toBe(false);

    // Empty login code validation error renders inside agy-accounts-block.
    await wrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-login-start-default"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-login-complete-default"]').trigger("click");
    await flushPromises();

    expect(wrapper.get('[data-testid="agy-accounts-block"] [role="alert"]').text()).toContain(
      "Paste the code from the Antigravity page first.",
    );
    expect(wrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);

    wrapper.unmount();

    // Initial load() failure renders alert at panel level when account is absent.
    const failingApi = {
      get: vi.fn(async () => {
        throw new Error("Failed to probe runtimes");
      }),
      post: vi.fn(async () => ({})),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({})),
    };
    const failingWrapper = mount(ModelManager, {
      props: { api: failingApi as any, initialSection: "runtimes" },
    });
    await flushPromises();

    expect(failingWrapper.get('[data-testid="runtimes-panel-feedback"][role="alert"]').text()).toContain(
      "Failed to probe runtimes",
    );
    expect(failingWrapper.find('[data-testid="agy-accounts-block"]').exists()).toBe(false);
    failingWrapper.unmount();
  });
});
