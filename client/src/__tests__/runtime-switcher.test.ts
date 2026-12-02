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
      allowedAgents: ["agy", "agy:work"],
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
    expect(supportsAgentModel({ agentId: "agy:work", model: agyModel })).toBe(true);
    expect(supportsAgentModel({ agentId: "agy:personal", model: agyModel })).toBe(false);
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

  it("renders runtime badge, allows switching ready runtimes, and disables unready runtimes", async () => {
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
        configJson: { allowedAgents: ["agy:host", "agy"], reasoningEfforts: ["medium", "high"] },
      },
    ];
    const agents = [
      { id: "native", name: "Native", ready: true },
      { id: "codex", name: "Codex", ready: false, error: "codex CLI not found" },
      {
        id: "agy:api-key",
        name: "API Key Agy",
        ready: true,
        isDefault: false,
      },
      {
        id: "agy:host",
        name: "alice@example.com",
        ready: true,
        isDefault: true,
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
    expect(wrapper.find('[data-testid="agent-picker-section"] [data-testid="agent-picker-item-agy:api-key"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="agent-picker-runtime-agy"]').text()).toContain("Antigravity");
    expect(wrapper.get('[data-testid="agent-picker-runtime-agy"]').text()).toContain("2 of 2 accounts ready");
    expect(wrapper.get('[data-testid="agy-account-picker-section"]').exists()).toBe(true);

    // Default Antigravity account is prioritized first even when passed later in `agents`.
    const agyPickerButtons = wrapper.findAll('[data-testid="agy-account-picker-section"] button');
    expect(agyPickerButtons.map((btn) => btn.attributes("data-testid"))).toEqual([
      "agent-picker-item-agy:host",
      "agent-picker-item-agy:api-key",
    ]);

    const codexBtn = wrapper.get('[data-testid="agent-picker-item-codex"]');
    expect(codexBtn.attributes("disabled")).toBeDefined();
    expect(codexBtn.text()).toContain("codex CLI not found");

    const agyBtn = wrapper.get('[data-testid="agent-picker-item-agy:host"]');
    expect(agyBtn.find(".settingsRowContent > .agyAccountRowTitle").exists()).toBe(true);
    expect(agyBtn.text()).toContain("alice@example.com");
    expect(agyBtn.text()).not.toContain("Host default");
    expect(agyBtn.get('[data-testid="agent-picker-default-agy:host"]').text()).toBe("Default");
    expect(agyBtn.get('[data-testid="agent-picker-tier-agy:host"]').text()).toBe("Pro");
    expect(agyBtn.find('[data-testid="agent-picker-detail-agy:host"]').exists()).toBe(false);

    const apiKeyBtn = wrapper.get('[data-testid="agent-picker-item-agy:api-key"]');
    expect(apiKeyBtn.text()).toContain("API Key Agy");
    expect(apiKeyBtn.text()).not.toContain("agy:api-key");
    expect(apiKeyBtn.find('[data-testid="agent-picker-default-agy:api-key"]').exists()).toBe(false);
    expect(apiKeyBtn.find('[data-testid="agent-picker-tier-agy:api-key"]').exists()).toBe(false);
    expect(apiKeyBtn.find('[data-testid="agent-picker-detail-agy:api-key"]').exists()).toBe(false);

    // Clicking the collapsed Antigravity runtime row selects the default ready account.
    await wrapper.get('[data-testid="agent-picker-runtime-agy"]').trigger("click");
    expect(wrapper.emitted("switchAgent")).toEqual([["agy:host"]]);

    await wrapper.setProps({ activeAgentId: "agy:api-key" });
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

  it("switches to a ready isolated Antigravity account when the default account is unavailable", async () => {
    const wrapper = mount(MainChatModelSelectors, {
      props: {
        connected: true,
        busy: false,
        agents: [
          { id: "native", name: "Native", ready: true },
          { id: "agy:host", name: "Google OAuth (Personal)", ready: false, isDefault: true, error: "Sign in required" },
          { id: "agy:api-key", name: "Gemini API Key", ready: true, isDefault: false },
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
            configJson: { allowedAgents: ["agy:api-key"] },
          },
        ],
        modelId: "",
      },
    });
    await flushPromises();

    await wrapper.get('[data-testid="chat-model-capsule"]').trigger("click");
    await flushPromises();

    const agyRuntimeBtn = wrapper.get('[data-testid="agent-picker-runtime-agy"]');
    expect(agyRuntimeBtn.attributes("disabled")).toBeUndefined();
    expect(agyRuntimeBtn.text()).toContain("1 of 2 accounts ready");
    const defaultAccountBtn = wrapper.get('[data-testid="agy-account-picker-section"] [data-testid="agent-picker-item-agy:host"]');
    expect(defaultAccountBtn.text()).toContain("Google OAuth (Personal)");
    expect(defaultAccountBtn.text()).not.toContain("Host default");
    expect(defaultAccountBtn.text()).toContain("Sign in required");
    expect(defaultAccountBtn.get('[data-testid="agent-picker-default-agy:host"]').text()).toBe("Default");
    await agyRuntimeBtn.trigger("click");
    expect(wrapper.emitted("switchAgent")).toEqual([["agy:api-key"]]);

    await wrapper.setProps({ activeAgentId: "agy:api-key" });
    await flushPromises();
    expect(wrapper.get('[data-testid="agent-picker-runtime-agy"]').text()).toContain("Gemini API Key · 1/2 ready");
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

  it("creates an isolated account without label, keeps Detected runtimes collapsed, completes OAuth flow, logs out, and deletes cleanly", async () => {
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "native",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        {
          id: "agy",
          name: "Antigravity",
          kind: "agy",
          ready: true,
          version: "1.5.18",
          accountEmail: "host@example.com",
          tier: "Ultra",
        },
        {
          id: "agy:api-key-acct",
          name: "Gemini API Key",
          kind: "agy",
          ready: true,
          version: "1.5.18",
        },
      ],
    };
    const accounts: AgyAccountView[] = [
      {
        id: "default",
        agentId: "agy",
        label: "Antigravity",
        isDefault: true,
        authMethod: "oauth-personal",
        hasApiKey: false,
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: "host@example.com",
        tier: "Ultra",
        error: null,
        modelCount: 2,
        loginPending: false,
        authorizationUrl: null,
      },
      {
        id: "api-key-acct",
        agentId: "agy:api-key-acct",
        label: "Gemini API Key",
        isDefault: false,
        authMethod: "gemini-api-key",
        hasApiKey: true,
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: null,
        tier: null,
        error: null,
        modelCount: 1,
        loginPending: false,
        authorizationUrl: null,
      },
    ];

    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") return structuredClone(snapshot);
        if (url === "/api/runtimes/agy/accounts") return structuredClone(accounts);
        return [];
      }),
      post: vi.fn(async (url: string, body?: Record<string, unknown>) => {
        if (url === "/api/runtimes/agy/accounts") {
          const created: AgyAccountView = {
            id: "acct-work1234",
            agentId: "agy:acct-work1234",
            label: String(body?.label ?? "Google OAuth (Personal)"),
            isDefault: false,
            authMethod: (body?.authMethod as AgyAccountView["authMethod"]) ?? "oauth-personal",
            hasApiKey: false,
            ready: false,
            status: "authentication_required",
            error: "Sign in required for this Antigravity account.",
            modelCount: 0,
            loginPending: false,
            authorizationUrl: null,
          };
          accounts.push(created);
          snapshot.agents.push({
            id: "agy:acct-work1234",
            name: created.label,
            kind: "agy",
            ready: false,
            error: created.error,
          });
          return structuredClone(created);
        }
        if (url === "/api/runtimes/agy/accounts/acct-work1234/login/start") {
          const acc = accounts.find((a) => a.id === "acct-work1234")!;
          acc.loginPending = true;
          acc.authorizationUrl = "https://accounts.google.com/o/oauth2/auth?response_type=code&state=s1";
          return {
            accountId: "acct-work1234",
            agentId: "agy:acct-work1234",
            flowId: "flow-1",
            authorizationUrl: acc.authorizationUrl,
            redirectUri: "https://antigravity.google/oauth-callback",
            state: "s1",
          };
        }
        if (url === "/api/runtimes/agy/accounts/acct-work1234/login/complete") {
          const acc = accounts.find((a) => a.id === "acct-work1234")!;
          acc.ready = true;
          acc.status = "ready";
          acc.accountEmail = "work@example.com";
          acc.tier = "Pro";
          acc.error = null;
          acc.modelCount = 2;
          acc.loginPending = false;
          acc.authorizationUrl = null;
          const rt = snapshot.agents.find((r) => r.id === "agy:acct-work1234")!;
          rt.ready = true;
          rt.accountEmail = "work@example.com";
          rt.tier = "Pro";
          rt.error = null;
          return structuredClone(acc);
        }
        if (url === "/api/runtimes/agy/accounts/acct-work1234/logout") {
          const acc = accounts.find((a) => a.id === "acct-work1234")!;
          acc.ready = false;
          acc.status = "authentication_required";
          acc.accountEmail = null;
          acc.tier = null;
          acc.error = "Signed out. Sign in again to use this account.";
          acc.modelCount = 0;
          acc.loginPending = false;
          acc.authorizationUrl = null;
          return structuredClone(acc);
        }
        if (url === "/api/runtimes/refresh") {
          return structuredClone(snapshot);
        }
        return { success: true };
      }),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async (url: string) => {
        if (url === "/api/runtimes/agy/accounts/acct-work1234") {
          const idx = accounts.findIndex((a) => a.id === "acct-work1234");
          if (idx >= 0) accounts.splice(idx, 1);
          const rtIdx = snapshot.agents.findIndex((r) => r.id === "agy:acct-work1234");
          if (rtIdx >= 0) snapshot.agents.splice(rtIdx, 1);
        }
        return { success: true };
      }),
    };

    const wrapper = mount(ModelManager, { props: { api: api as any } });
    await flushPromises();

    // Providers remains the default active tab and scopes Providers to Native runtime.
    expect(wrapper.get('[data-testid="provider-settings-tab"]').attributes("aria-pressed")).toBe("true");
    expect(wrapper.get('[data-testid="settings-providers-panel"]').text()).toContain(
      "Native runtime providers",
    );

    // Switch to Runtimes tab.
    await wrapper.get('[data-testid="runtime-settings-tab"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="settings-runtimes-panel"]').exists()).toBe(true);
    // Detected runtimes collapses all agy* accounts into a single Antigravity row without account details.
    const agyRuntimeRow = wrapper.get('[data-testid="runtime-row-agy"]');
    expect(agyRuntimeRow.text()).toContain("Ready");
    expect(agyRuntimeRow.text()).toContain("agy · v1.5.18");
    expect(agyRuntimeRow.text()).not.toContain("host@example.com");
    expect(agyRuntimeRow.text()).not.toContain("accounts ready");
    expect(agyRuntimeRow.find('[data-testid="runtime-tier-agy"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="runtime-row-agy:api-key-acct"]').exists()).toBe(false);

    // Host default card displays email & concise tier badge; API-key card omits them cleanly.
    expect(wrapper.get('[data-testid="agy-account-email-default"]').text()).toBe("host@example.com");
    expect(wrapper.get('[data-testid="agy-account-tier-default"]').text()).toBe("Ultra");
    expect(wrapper.find('[data-testid="agy-account-email-api-key-acct"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="agy-account-tier-api-key-acct"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="agy-account-row-api-key-acct"]').text()).not.toContain("·  ·");

    // Add isolated OAuth account without any label input.
    await wrapper.get('[data-testid="agy-account-add"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="agy-account-label"]').exists()).toBe(false);
    await wrapper.get('[data-testid="agy-account-form"]').trigger("submit");
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith(
      "/api/runtimes/agy/accounts",
      { authMethod: "oauth-personal" },
    );
    // Generic backend sign-in-required error is deduplicated against the status label.
    const newAccountCard = wrapper.get('[data-testid="agy-account-row-acct-work1234"]');
    expect(newAccountCard.text()).toContain("Sign in required");
    expect(newAccountCard.find('[data-testid="agy-account-error-acct-work1234"]').exists()).toBe(false);
    // Adding an account must NOT add a new row under Detected runtimes.
    expect(wrapper.find('[data-testid="runtime-row-agy:acct-work1234"]').exists()).toBe(false);

    // Start OAuth flow and verify Copy sign-in link works and reopening ModelManager restores Runtimes + login card.
    const writeTextMock = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: writeTextMock },
      configurable: true,
    });
    await wrapper.get('[data-testid="agy-login-start-acct-work1234"]').trigger("click");
    await flushPromises();
    const copyBtn = wrapper.get('[data-testid="agy-login-copy-acct-work1234"]');
    expect(copyBtn.text()).toContain("Copy sign-in link");
    await copyBtn.trigger("click");
    await flushPromises();
    expect(writeTextMock).toHaveBeenCalledWith(
      "https://accounts.google.com/o/oauth2/auth?response_type=code&state=s1",
    );
    expect(copyBtn.text()).toContain("Copied");
    expect(wrapper.get('[role="status"]').text()).toContain("Sign-in link copied");
    expect(wrapper.find('[data-testid="agy-login-share-acct-work1234"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="agy-login-paste-acct-work1234"]').exists()).toBe(false);

    expect((wrapper.emitted("changed") ?? []).length).toBeGreaterThanOrEqual(1);
    wrapper.unmount();
    const restoredWrapper = mount(ModelManager, { props: { api: api as any, initialTab: "models" } });
    await flushPromises();
    expect(restoredWrapper.get('[data-testid="settings-runtimes-panel"]').exists()).toBe(true);
    expect(restoredWrapper.get('[data-testid="agy-login-link-acct-work1234"]').attributes("href")).toContain(
      "https://accounts.google.com/o/oauth2/auth",
    );
    const codeInput = restoredWrapper.get('[data-testid="agy-login-code-acct-work1234"]');
    expect(codeInput.element.closest(".settingsField")).toBeNull();

    // Enter code and complete sign-in via Connect row.
    await codeInput.setValue("ok-code");
    await restoredWrapper.get('[data-testid="agy-login-complete-acct-work1234"]').trigger("click");
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith(
      "/api/runtimes/agy/accounts/acct-work1234/login/complete",
      { code: "ok-code" },
    );
    expect(restoredWrapper.get('[data-testid="agy-account-row-acct-work1234"]').text()).toContain("Ready · 2 models");
    expect(restoredWrapper.get('[data-testid="agy-account-email-acct-work1234"]').text()).toBe("work@example.com");
    expect(restoredWrapper.get('[data-testid="agy-account-tier-acct-work1234"]').text()).toBe("Pro");
    expect(restoredWrapper.find('[data-testid="runtime-row-agy:acct-work1234"]').exists()).toBe(false);

    // Ready account card stays compact (no inline action buttons); Sign out and delete live in the `⋯` action sheet.
    expect(
      restoredWrapper.get('[data-testid="agy-account-row-acct-work1234"]').findAll(".agyActionBtn"),
    ).toHaveLength(0);

    await restoredWrapper.get('[data-testid="agy-account-actions-acct-work1234"]').trigger("click");
    await flushPromises();
    expect(restoredWrapper.get('[data-testid="agy-account-actions-sheet"]').exists()).toBe(true);
    await restoredWrapper.get('[data-testid="agy-logout-acct-work1234"]').trigger("click");
    await flushPromises();
    expect(restoredWrapper.find('[data-testid="agy-account-actions-sheet"]').exists()).toBe(false);
    expect(restoredWrapper.get('[data-testid="agy-account-row-acct-work1234"]').text()).toContain("Signed out. Sign in again to use this account.");
    expect(restoredWrapper.find('[data-testid="agy-account-email-acct-work1234"]').exists()).toBe(false);
    expect(restoredWrapper.find('[data-testid="agy-account-tier-acct-work1234"]').exists()).toBe(false);
    // Unready OAuth account exposes 1-tap inline Sign in again.
    expect(restoredWrapper.find('[data-testid="agy-login-start-acct-work1234"]').exists()).toBe(true);

    await restoredWrapper.get('[data-testid="agy-account-actions-acct-work1234"]').trigger("click");
    await flushPromises();
    // Sheet avoids duplicate data-testid when inline Sign in button is present.
    expect(restoredWrapper.find('[data-testid="agy-sheet-login-start-acct-work1234"]').exists()).toBe(true);
    expect(restoredWrapper.findAll('[data-testid="agy-login-start-acct-work1234"]')).toHaveLength(1);
    await restoredWrapper.get('[data-testid="agy-delete-acct-work1234"]').trigger("click");
    await flushPromises();
    await restoredWrapper.get('[data-testid="agy-account-delete-confirm"] [data-testid="sheet-done"]').trigger("click");
    await flushPromises();
    expect(api.delete).toHaveBeenCalledWith("/api/runtimes/agy/accounts/acct-work1234");
    expect(restoredWrapper.find('[data-testid="agy-account-row-acct-work1234"]').exists()).toBe(false);
    expect((restoredWrapper.emitted("changed") ?? []).length).toBeGreaterThanOrEqual(3);

    restoredWrapper.unmount();
  });

  it("opens desktop sign-in via popup without double-opening, validates empty code, cancels cleanly, and aggregates isolated ready agy runtime", async () => {
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "native",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        { id: "agy", name: "Antigravity", kind: "agy", ready: false, error: "Sign in required" },
        {
          id: "agy:acct-iso",
          name: "isolated@example.com",
          kind: "agy",
          ready: true,
          version: "1.5.18",
          accountEmail: "isolated@example.com",
          tier: "Pro",
        },
      ],
    };
    const accounts: AgyAccountView[] = [
      {
        id: "default",
        agentId: "agy",
        label: "Antigravity",
        isDefault: true,
        authMethod: "oauth-personal",
        hasApiKey: false,
        ready: false,
        status: "authentication_required",
        error: "Sign in required",
        modelCount: 0,
        loginPending: false,
        authorizationUrl: null,
      },
      {
        id: "acct-iso",
        agentId: "agy:acct-iso",
        label: "isolated@example.com",
        isDefault: false,
        authMethod: "oauth-personal",
        hasApiKey: false,
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: "isolated@example.com",
        tier: "Pro",
        error: null,
        modelCount: 3,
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

    // Detected runtimes reports Ready for Antigravity via the ready isolated account without showing account details.
    const agyRuntimeRow = wrapper.get('[data-testid="runtime-row-agy"]');
    expect(agyRuntimeRow.text()).toContain("Ready");
    expect(agyRuntimeRow.text()).toContain("agy · v1.5.18");
    expect(agyRuntimeRow.text()).not.toContain("isolated@example.com");
    expect(agyRuntimeRow.find('[data-testid="runtime-tier-agy"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="runtime-row-agy:acct-iso"]').exists()).toBe(false);

    // Start login on default account via inline 1-tap Sign in; Default badge stays on the title row.
    const unreadyDefaultCard = wrapper.get('[data-testid="agy-account-row-default"]');
    expect(
      unreadyDefaultCard.get(".agyAccountTopRow .agyAccountIdentity .agyAccountTitle .agyAccountName").text(),
    ).toBe("Antigravity");
    expect(unreadyDefaultCard.text()).not.toContain("Host default");
    expect(
      unreadyDefaultCard
        .get('.agyAccountTopRow .agyAccountIdentity .agyAccountInlineBadges [data-testid="agy-account-default-default"]')
        .text(),
    ).toBe("Default");
    expect(unreadyDefaultCard.get(".agyAccountMetaRow .agyAccountStatus").text()).toBe("Sign in required");
    expect(unreadyDefaultCard.find('[data-testid="agy-account-error-default"]').exists()).toBe(false);
    await wrapper.get('[data-testid="agy-login-start-default"]').trigger("click");
    await flushPromises();
    expect(hasPendingAgyLoginView()).toBe(true);
    // Inline Sign in hides while the login flow box is active on the card.
    expect(unreadyDefaultCard.find('[data-testid="agy-login-start-default"]').exists()).toBe(false);

    const link = wrapper.get('[data-testid="agy-login-link-default"]');

    // Primary click opens popup without `noopener` in features, clears opener, navigates, and prevents default.
    const primaryClick = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 });
    link.element.dispatchEvent(primaryClick);
    expect(openSpy).toHaveBeenCalledWith("", "_blank", "popup=yes,width=540,height=720");
    expect(fakePopup.opener).toBeNull();
    expect(replaceMock).toHaveBeenCalledWith(authUrl);
    expect(focusMock).toHaveBeenCalled();
    expect(primaryClick.defaultPrevented).toBe(true);

    // Modifier click bypasses popup interception so browser handles background tab normally.
    openSpy.mockClear();
    const cmdClick = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0, metaKey: true });
    link.element.dispatchEvent(cmdClick);
    expect(openSpy).not.toHaveBeenCalled();
    expect(cmdClick.defaultPrevented).toBe(false);

    // Blocked popup (returns null) lets `<a target="_blank">` default navigation proceed.
    openSpy.mockReturnValueOnce(null);
    const blockedClick = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 });
    link.element.dispatchEvent(blockedClick);
    expect(blockedClick.defaultPrevented).toBe(false);

    // Empty code submission surfaces validation error clearly.
    await wrapper.get('[data-testid="agy-login-complete-default"]').trigger("click");
    await flushPromises();
    expect(wrapper.text()).toContain("Paste the code from the Antigravity page first.");

    // Cancel clears pending login state in localStorage.
    await wrapper.get('[data-testid="agy-login-cancel-default"]').trigger("click");
    await flushPromises();
    expect(hasPendingAgyLoginView()).toBe(false);

    // Verify 10-minute TTL expiry in agyPendingLogin helper.
    const baseNow = Date.now();
    markPendingAgyLoginView();
    expect(hasPendingAgyLoginView(baseNow + AGY_PENDING_LOGIN_TTL_MS - 1000)).toBe(true);
    expect(hasPendingAgyLoginView(baseNow + AGY_PENDING_LOGIN_TTL_MS + 1000)).toBe(false);
    clearPendingAgyLoginView();

    wrapper.unmount();
  });

  it("renders compact two-row account cards with inline host/active badges and routes actions through the overflow sheet", async () => {
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "agy:host",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        {
          id: "agy:host",
          name: "host@example.com",
          kind: "agy",
          ready: true,
          isDefault: true,
          version: "1.5.18",
          accountEmail: "host@example.com",
          tier: "Plus",
        },
        {
          id: "agy:gcp-acct",
          name: "my-gcp-project",
          kind: "agy",
          ready: true,
          isDefault: false,
          version: "1.5.18",
        },
      ],
    };
    const accounts: AgyAccountView[] = [
      {
        id: "host",
        agentId: "agy:host",
        label: "",
        isDefault: true,
        authMethod: "oauth-personal",
        hasApiKey: false,
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: "host@example.com",
        tier: "Plus",
        error: null,
        modelCount: 5,
        loginPending: false,
        authorizationUrl: null,
        usageQuotaSupported: true,
      },
      {
        id: "gcp-acct",
        agentId: "agy:gcp-acct",
        label: "Gemini Enterprise (GCP)",
        isDefault: false,
        authMethod: "oauth-business",
        gcpProject: "my-gcp-project",
        hasApiKey: false,
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: null,
        tier: null,
        error: null,
        modelCount: 2,
        loginPending: false,
        authorizationUrl: null,
        usageQuotaSupported: true,
      },
      {
        id: "api-key-acct",
        agentId: "agy:api-key-acct",
        label: "Gemini API Key",
        isDefault: false,
        authMethod: "gemini-api-key",
        hasApiKey: true,
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: null,
        tier: null,
        error: null,
        modelCount: 1,
        loginPending: false,
        authorizationUrl: null,
        usageQuotaSupported: false,
        usageQuotaUnsupportedReason:
          "API-key Antigravity accounts do not have 5-hour or weekly quota limits.",
      },
    ];

    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") return structuredClone(snapshot);
        if (url === "/api/runtimes/agy/accounts") return structuredClone(accounts);
        return [];
      }),
      post: vi.fn(async (url: string) => {
        if (url === "/api/runtimes/agy/accounts/host/login/start") {
          return {
            accountId: "host",
            agentId: "agy:host",
            flowId: "flow-reauth",
            authorizationUrl: "https://accounts.google.com/o/oauth2/auth?response_type=code&state=reauth",
            redirectUri: "https://antigravity.google/oauth-callback",
            state: "reauth",
          };
        }
        if (url === "/api/runtimes/agy/accounts/gcp-acct/default") {
          for (const acc of accounts) {
            acc.isDefault = acc.id === "gcp-acct";
          }
          accounts.sort((a, b) => Number(b.isDefault) - Number(a.isDefault));
          return structuredClone(accounts[0]);
        }
        return {};
      }),
      patch: vi.fn(async () => ({})),
      put: vi.fn(async () => ({})),
      delete: vi.fn(async (url: string) => {
        if (url === "/api/runtimes/agy/accounts/gcp-acct") {
          const idx = accounts.findIndex((a) => a.id === "gcp-acct");
          if (idx >= 0) accounts.splice(idx, 1);
          if (accounts.length > 0) accounts[0].isDefault = true;
        }
        return { success: true };
      }),
    };

    const wrapper = mount(ModelManager, { props: { api: api as any, agent: "agy:host" } });
    await flushPromises();
    await wrapper.get('[data-testid="runtime-settings-tab"]').trigger("click");
    await flushPromises();

    // Row 1 keeps email, Default badge, and Active badge inline together alongside the overflow trigger.
    const defaultCard = wrapper.get('[data-testid="agy-account-row-host"]');
    const defaultIdentity = defaultCard.get(".agyAccountTopRow .agyAccountIdentity");
    expect(defaultIdentity.get(".agyAccountTitle .agyAccountEmail").text()).toBe("host@example.com");
    expect(defaultIdentity.get(".agyAccountTitle").attributes("title")).toBe("host@example.com");
    expect(defaultCard.text()).not.toContain("Host default");
    expect(
      defaultIdentity.get('.agyAccountInlineBadges [data-testid="agy-account-default-host"]').text(),
    ).toBe("Default");
    expect(defaultIdentity.get('.agyAccountInlineBadges [data-testid="agy-account-active-host"]').text()).toBe("Active");
    expect(defaultCard.get(".agyAccountMetaRow .tierBadge").text()).toBe("Plus");
    expect(defaultCard.get(".agyAccountMetaRow .agyAccountStatus").text()).toBe("Ready · 5 models");
    expect(defaultCard.findAll(".agyActionBtn")).toHaveLength(0);
    expect(defaultCard.find('[data-testid="agy-account-actions-host"]').exists()).toBe(true);

    const gcpCard = wrapper.get('[data-testid="agy-account-row-gcp-acct"]');
    expect(gcpCard.get(".agyAccountTopRow .agyAccountTitle .agyAccountName").text()).toBe("my-gcp-project");
    expect(gcpCard.find(".agyAccountInlineBadges").exists()).toBe(false);
    expect(gcpCard.findAll(".agyActionBtn")).toHaveLength(0);
    expect(gcpCard.text()).not.toContain("agy:gcp-acct");
    expect(gcpCard.text()).not.toContain("Gemini Enterprise (GCP)");
    expect(gcpCard.text()).not.toContain("Host-default");

    const apiKeyCard = wrapper.get('[data-testid="agy-account-row-api-key-acct"]');
    expect(apiKeyCard.get(".agyAccountTopRow .agyAccountTitle .agyAccountName").text()).toBe("Gemini API Key");
    expect(apiKeyCard.find(".agyAccountInlineBadges").exists()).toBe(false);
    expect(apiKeyCard.find(".agyAccountMetaRow .tierBadge").exists()).toBe(false);
    expect(apiKeyCard.findAll(".agyActionBtn")).toHaveLength(0);
    expect(apiKeyCard.text()).not.toContain("agy:api-key-acct");
    expect(apiKeyCard.get(".agyAccountMetaRow .agyAccountStatus").text()).toBe("Ready · 1 model");

    expect(wrapper.get('[data-testid="agy-accounts-note"]').text()).toContain("default account");

    // Default account sheet omits Set as default, but allows Sign out and Delete uniformly.
    await wrapper.get('[data-testid="agy-account-actions-host"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="agy-account-actions-meta"]').text()).toBe(
      "Google OAuth (Personal) · Default · Active",
    );
    expect(wrapper.find('[data-testid="agy-set-default-host"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="agy-logout-host"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="agy-delete-host"]').exists()).toBe(true);
    // Triggering Re-authenticate from the sheet closes it and opens the inline login flow.
    await wrapper.get('[data-testid="agy-login-start-host"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="agy-account-actions-sheet"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="agy-login-flow-host"]').exists()).toBe(true);
    await wrapper.get('[data-testid="agy-login-cancel-host"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="agy-login-flow-host"]').exists()).toBe(false);

    // Non-default account exposes Set as default and promotes it cleanly.
    await wrapper.get('[data-testid="agy-account-actions-gcp-acct"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="agy-account-actions-meta"]').text()).toBe("Gemini Enterprise (GCP)");
    await wrapper.get('[data-testid="agy-set-default-gcp-acct"]').trigger("click");
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/accounts/gcp-acct/default", {});
    expect(wrapper.find('[data-testid="agy-account-default-gcp-acct"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="agy-account-default-host"]').exists()).toBe(false);

    // Deleting the newly promoted default account shows clear promotion confirmation copy and succeeds.
    await wrapper.get('[data-testid="agy-account-actions-gcp-acct"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-delete-gcp-acct"]').trigger("click");
    await flushPromises();
    const deleteConfirm = wrapper.get('[data-testid="agy-account-delete-confirm"]');
    expect(deleteConfirm.text()).toContain("promoted to default automatically");
    await deleteConfirm.get('[data-testid="sheet-done"]').trigger("click");
    await flushPromises();
    expect(api.delete).toHaveBeenCalledWith("/api/runtimes/agy/accounts/gcp-acct");
    expect(wrapper.find('[data-testid="agy-account-row-gcp-acct"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="agy-account-default-host"]').exists()).toBe(true);

    // API-key account sheet omits OAuth actions and shows API-key quota limitation note.
    await wrapper.get('[data-testid="agy-account-actions-api-key-acct"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="agy-account-actions-meta"]').text()).toBe("Gemini API Key");
    expect(wrapper.find('[data-testid="agy-set-default-api-key-acct"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="agy-login-start-api-key-acct"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="agy-sheet-login-start-api-key-acct"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="agy-logout-api-key-acct"]').exists()).toBe(false);
    expect(
      (wrapper.get('[data-testid="agy-usage-query-api-key-acct"]').element as HTMLButtonElement).disabled,
    ).toBe(true);
    expect(wrapper.get('[data-testid="agy-usage-unsupported-api-key-acct"]').text()).toContain("API-key");
    expect(wrapper.find('[data-testid="agy-delete-api-key-acct"]').exists()).toBe(true);
    await wrapper.get('[data-testid="agy-account-actions-sheet"] [data-testid="sheet-cancel"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="agy-account-actions-sheet"]').exists()).toBe(false);

    const addButton = wrapper.get('[data-testid="agy-account-add"]');
    expect(addButton.classes()).toContain("settingsRow");
    expect(addButton.element.previousElementSibling).toBe(apiKeyCard.element);

    wrapper.unmount();
  });

  it("renders cached 5h and weekly quota immediately and queries active and per-account usage on both default and isolated OAuth accounts", async () => {
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "native",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        { id: "agy:host", name: "host@example.com", kind: "agy", ready: true, isDefault: true, version: "1.5.18" },
        { id: "agy:work", name: "work@example.com", kind: "agy", ready: true, isDefault: false, version: "1.5.18" },
      ],
    };
    const accounts: AgyAccountView[] = [
      {
        id: "host",
        agentId: "agy:host",
        label: "",
        isDefault: true,
        authMethod: "oauth-personal",
        hasApiKey: false,
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: "host@example.com",
        tier: "Ultra",
        error: null,
        modelCount: 3,
        loginPending: false,
        authorizationUrl: null,
        usageQuotaSupported: true,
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
      {
        id: "work",
        agentId: "agy:work",
        label: "Work",
        isDefault: false,
        authMethod: "oauth-personal",
        hasApiKey: false,
        ready: true,
        status: "ready",
        version: "1.5.18",
        accountEmail: "work@example.com",
        tier: "Pro",
        error: null,
        modelCount: 2,
        loginPending: false,
        authorizationUrl: null,
        usageQuotaSupported: true,
        usageQuota: null,
      },
    ];

    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") return structuredClone(snapshot);
        if (url === "/api/runtimes/agy/accounts") return structuredClone(accounts);
        return [];
      }),
      post: vi.fn(async (url: string, body?: Record<string, unknown>) => {
        if (url === "/api/runtimes/agy/usage") {
          if (body?.activeAgentId === "agy:work") {
            const updatedWork = structuredClone(accounts[1]);
            updatedWork.usageQuota = {
              queriedAt: 1_795_903_000_000,
              groups: [
                {
                  name: "Gemini Models",
                  buckets: [
                    {
                      id: "gemini-5h",
                      name: "Five Hour Limit Remaining",
                      window: "5h",
                      remainingFraction: 0.77,
                      remainingPercent: 77,
                      resetTime: "2026-11-30T05:00:00Z",
                    },
                    {
                      id: "gemini-weekly",
                      name: "Weekly Limit Remaining",
                      window: "weekly",
                      remainingFraction: 0.91,
                      remainingPercent: 91,
                      resetTime: "2026-12-06T11:09:12Z",
                    },
                  ],
                },
              ],
            };
            accounts[1] = structuredClone(updatedWork);
            return updatedWork;
          }
          const updated = structuredClone(accounts[0]);
          updated.usageQuota = {
            queriedAt: 1_795_901_000_000,
            groups: [
              {
                name: "Gemini Models",
                buckets: [
                  {
                    id: "gemini-5h",
                    name: "Five Hour Limit Remaining",
                    window: "5h",
                    remainingFraction: 0.52,
                    remainingPercent: 52,
                    resetTime: "2026-11-30T05:00:00Z",
                  },
                  {
                    id: "gemini-weekly",
                    name: "Weekly Limit Remaining",
                    window: "weekly",
                    remainingFraction: 0.81,
                    remainingPercent: 81,
                    resetTime: "2026-12-06T11:09:12Z",
                  },
                ],
              },
            ],
          };
          accounts[0] = structuredClone(updated);
          return updated;
        }
        if (url === "/api/runtimes/agy/accounts/host/usage") {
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

    // Cached 5h and weekly quota render immediately on mount without invoking POST /usage.
    expect(api.post).not.toHaveBeenCalled();
    const quotaBox = wrapper.get('[data-testid="agy-usage-quota-host"]');
    expect(quotaBox.text()).toContain("Gemini Models");
    expect(quotaBox.text()).toContain("5h remaining");
    expect(quotaBox.text()).toContain("63%");
    expect(quotaBox.text()).toContain("Weekly remaining");
    expect(quotaBox.text()).toContain("86%");
    expect(quotaBox.text()).toContain("Last checked");
    expect(quotaBox.text().toLowerCase()).not.toContain("token");
    expect(quotaBox.text()).not.toContain("$");
    // Legacy `agent="agy"` matches the current default account cleanly.
    expect(wrapper.get('[data-testid="agy-account-active-host"]').text()).toBe("Active");

    // Non-default OAuth account also supports per-account Query usage in its action sheet.
    const isolatedCard = wrapper.get('[data-testid="agy-account-row-work"]');
    expect(isolatedCard.find('[data-testid="agy-usage-query-work"]').exists()).toBe(false);
    await wrapper.get('[data-testid="agy-account-actions-work"]').trigger("click");
    await flushPromises();
    const isolatedBtn = wrapper.get('[data-testid="agy-usage-query-work"]');
    expect((isolatedBtn.element as HTMLButtonElement).disabled).toBe(false);
    expect(wrapper.find('[data-testid="agy-usage-unsupported-work"]').exists()).toBe(false);
    await wrapper.get('[data-testid="agy-account-actions-sheet"] [data-testid="sheet-cancel"]').trigger("click");
    await flushPromises();

    // Clicking section active Query usage queries POST /api/runtimes/agy/usage with activeAgentId.
    await wrapper.get('[data-testid="agy-usage-query-active"]').trigger("click");
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/usage", { activeAgentId: "agy" });
    expect(wrapper.get('[data-testid="agy-usage-quota-host"]').text()).toContain("52%");
    expect(wrapper.get('[data-testid="agy-usage-quota-host"]').text()).toContain("81%");

    // Clicking per-account Query usage inside the default overflow sheet queries POST /api/runtimes/agy/accounts/host/usage.
    await wrapper.get('[data-testid="agy-account-actions-host"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-usage-query-host"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="agy-account-actions-sheet"]').exists()).toBe(false);
    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/accounts/host/usage", {});
    expect(wrapper.get('[data-testid="agy-usage-quota-host"]').text()).toContain("41%");
    expect(wrapper.get('[data-testid="agy-usage-quota-host"]').text()).toContain("79%");
    wrapper.unmount();

    // When a non-default OAuth account is active, clicking section Query usage updates that account's quota cleanly.
    const isoWrapper = mount(ModelManager, {
      props: { api: api as any, agent: "agy:work", initialSection: "runtimes" },
    });
    await flushPromises();
    expect(isoWrapper.get('[data-testid="agy-account-active-work"]').text()).toBe("Active");
    await isoWrapper.get('[data-testid="agy-usage-query-active"]').trigger("click");
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/usage", {
      activeAgentId: "agy:work",
    });
    expect(isoWrapper.get('[data-testid="agy-usage-quota-work"]').text()).toContain("77%");
    expect(isoWrapper.get('[data-testid="agy-usage-quota-work"]').text()).toContain("91%");
    isoWrapper.unmount();
  });

  it("resets Copy sign-in link feedback after 2s and surfaces clipboard errors cleanly", async () => {
    const authUrl = "https://accounts.google.com/o/oauth2/auth?response_type=code&state=copy-err";
    const api = {
      get: vi.fn(async (path: string) => {
        if (path === "/api/runtimes") {
          return {
            activeAgentId: "agy:acct-1",
            agents: [
              {
                id: "agy:acct-1",
                name: "Antigravity",
                kind: "agy",
                ready: false,
                isDefault: true,
                accountId: "acct-1",
                authMethod: "oauth-personal",
              },
            ],
          };
        }
        if (path === "/api/runtimes/agy/accounts") {
          return [
            {
              id: "acct-1",
              agentId: "agy:acct-1",
              label: "",
              isDefault: true,
              authMethod: "oauth-personal",
              hasApiKey: false,
              ready: false,
              status: "authentication_required",
              modelCount: 0,
              loginPending: true,
              authorizationUrl: authUrl,
              usageQuotaSupported: true,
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
      const copyBtn = wrapper.get('[data-testid="agy-login-copy-acct-1"]');
      expect(copyBtn.text()).toContain("Copy sign-in link");

      // 1. Successful copy flips button to "Copied" and reverts after 2000ms.
      await copyBtn.trigger("click");
      await Promise.resolve();
      await nextTick();
      expect(copyBtn.text()).toContain("Copied");
      expect(wrapper.get('[role="status"]').text()).toContain("Sign-in link copied");

      await vi.advanceTimersByTimeAsync(2000);
      await nextTick();
      expect(copyBtn.text()).toContain("Copy sign-in link");
      expect(copyBtn.text()).not.toContain("Copied");

      // 2. Copy succeeds (entering "Copied"), then an immediate failed copy clears "Copied" and shows error.
      await copyBtn.trigger("click");
      await Promise.resolve();
      await nextTick();
      expect(copyBtn.text()).toContain("Copied");

      await copyBtn.trigger("click");
      await Promise.resolve();
      await nextTick();
      expect(copyBtn.text()).toContain("Copy sign-in link");
      expect(copyBtn.text()).not.toContain("Copied");
      expect(wrapper.get('[role="alert"]').text()).toContain("Unable to copy sign-in link.");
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
});
