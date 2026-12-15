import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { config, flushPromises, mount } from "@vue/test-utils";
import type { AgyAccountView, RuntimesSnapshot } from "../api/types";
import type { ApiClient } from "../api/client";
import { createChatActions } from "../app/chat";
import { createAppContext, type AppContext } from "../app/controller";
import { createWsMessageHandler } from "../app/projectsWs/wsMessage";
import {
  isValidAgyVerificationUrl,
  normalizeAgyVerificationChallenge,
} from "../lib/agyVerification";
import AntigravityAccountsPanel from "../components/AntigravityAccountsPanel.vue";
import MainChatComposerPanel from "../components/MainChatComposerPanel.vue";

const VALID_VERIFY_URL =
  "https://accounts.google.com/v3/signin/continue?plt=testToken123&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini&sarp=1";
const LEARN_MORE_URL = "https://support.google.com/accounts?p=al_alert";

describe("agyVerification URL validation", () => {
  it("accepts official Google verification and help URLs and rejects OAuth or untrusted hosts", () => {
    expect(isValidAgyVerificationUrl(VALID_VERIFY_URL)).toBe(true);
    expect(isValidAgyVerificationUrl(LEARN_MORE_URL)).toBe(true);
    expect(isValidAgyVerificationUrl("https://myaccount.google.com/security")).toBe(true);

    expect(
      isValidAgyVerificationUrl(
        "https://accounts.google.com/o/oauth2/auth?response_type=code&state=s1",
      ),
    ).toBe(false);
    expect(isValidAgyVerificationUrl("http://accounts.google.com/v3/signin/continue")).toBe(false);
    expect(isValidAgyVerificationUrl("https://accounts.google.com:8443/v3/signin/continue")).toBe(false);
    expect(isValidAgyVerificationUrl("https://evil.example.com/v3/signin/continue")).toBe(false);
    expect(isValidAgyVerificationUrl("javascript:alert(1)")).toBe(false);
    expect(isValidAgyVerificationUrl("https://accounts.google.com/v3/signin/continue?a=1 b=2")).toBe(
      false,
    );
    expect(
      isValidAgyVerificationUrl("https://accounts.google.com/.well-known/openid-configuration"),
    ).toBe(false);
    expect(isValidAgyVerificationUrl("https://accounts.google.com/")).toBe(false);

    const normalized = normalizeAgyVerificationChallenge({
      url: VALID_VERIFY_URL,
      linkText: "Verify your account",
      message: "Verify your account to continue.",
      learnMoreUrl: "https://evil.example.com/phish",
      detectedAt: 1_700_000_000_000,
    });
    expect(normalized).toEqual({
      url: VALID_VERIFY_URL,
      linkText: "Verify your account",
      message: "Verify your account to continue.",
      learnMoreUrl: null,
      detectedAt: 1_700_000_000_000,
    });
  });
});

describe("AntigravityAccountsPanel verification card", () => {
  beforeEach(() => {
    config.global.stubs.teleport = true;
  });

  afterEach(() => {
    delete config.global.stubs.teleport;
    vi.restoreAllMocks();
  });

  it("renders verification actions, copies link, and clears card after re-check", async () => {
    let verified = false;
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    const getSnapshot = (): RuntimesSnapshot => ({
      activeAgentId: "agy",
      agents: [
        {
          id: "agy",
          name: "Antigravity",
          kind: "agy",
          ready: verified,
          version: "1.5.24",
          accountEmail: "alice@example.com",
          verification: verified
            ? null
            : {
                url: VALID_VERIFY_URL,
                linkText: "Verify your account",
                message: "Verify your account to continue.",
                learnMoreUrl: LEARN_MORE_URL,
              },
        },
      ],
    });
    const getAccounts = (): AgyAccountView[] => [
      {
        id: "default",
        agentId: "agy",
        label: "alice@example.com",
        authMethod: "oauth-personal",
        ready: verified,
        status: verified ? "ready" : "verification_required",
        version: "1.5.24",
        accountEmail: "alice@example.com",
        error: verified ? null : "Verify your account to continue.",
        modelCount: verified ? 20 : 0,
        loginPending: false,
        verification: verified
          ? null
          : {
              url: VALID_VERIFY_URL,
              linkText: "Verify your account",
              message: "Verify your account to continue.",
              learnMoreUrl: LEARN_MORE_URL,
            },
      },
    ];

    const api = {
      get: vi.fn(async (path: string) => {
        if (path === "/api/runtimes") return getSnapshot();
        if (path === "/api/runtimes/agy/accounts") return getAccounts();
        throw new Error(`Unexpected GET ${path}`);
      }),
      post: vi.fn(async (path: string) => {
        if (path === "/api/runtimes/agy/accounts/default/refresh") {
          verified = true;
          return getAccounts()[0];
        }
        throw new Error(`Unexpected POST ${path}`);
      }),
    } as unknown as ApiClient;

    const wrapper = mount(AntigravityAccountsPanel, { props: { api } });
    await flushPromises();

    // Displays email and Verification required badge without inline Sign in button.
    expect(wrapper.get('[data-testid="agy-account-email-default"]').text()).toBe("alice@example.com");
    expect(wrapper.find('[data-testid="agy-login-start-default"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="agy-verification-flow-default"]').exists()).toBe(true);

    const openLink = wrapper.get('[data-testid="agy-verification-link-default"]');
    expect(openLink.attributes("href")).toBe(VALID_VERIFY_URL);
    expect(openLink.attributes("target")).toBe("_blank");

    const learnMore = wrapper.get('[data-testid="agy-verification-learn-more-default"]');
    expect(learnMore.attributes("href")).toBe(LEARN_MORE_URL);

    await wrapper.get('[data-testid="agy-verification-copy-default"]').trigger("click");
    await flushPromises();
    expect(writeText).toHaveBeenCalledWith(VALID_VERIFY_URL);
    expect(wrapper.get('[data-testid="agy-verification-copy-default"]').text()).toContain("Copied");
    expect(wrapper.get('[data-testid="agy-accounts-block"] [role="status"]').text()).toContain(
      "Verification link copied",
    );
    expect(wrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);

    await wrapper.get('[data-testid="agy-verification-recheck-default"]').trigger("click");
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/accounts/default/refresh", {});
    expect(wrapper.find('[data-testid="agy-verification-flow-default"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="agy-accounts-block"] [role="status"]').text()).toContain(
      "Verified and refreshed",
    );
    expect(wrapper.find('[data-testid="runtimes-panel-feedback"]').exists()).toBe(false);
    expect(wrapper.emitted("changed")?.length).toBeGreaterThanOrEqual(1);

    wrapper.unmount();
  });

  it("allows signing out and re-authenticating from actions sheet when verification_required", async () => {
    let signedOut = false;
    const getAccounts = (): AgyAccountView[] => [
      {
        id: "default",
        agentId: "agy",
        label: signedOut ? "Google OAuth" : "alice@example.com",
        authMethod: "oauth-personal",
        ready: false,
        status: signedOut ? "authentication_required" : "verification_required",
        version: "1.5.24",
        accountEmail: signedOut ? null : "alice@example.com",
        error: signedOut ? "Sign in required" : "Verify your account to continue.",
        modelCount: 0,
        loginPending: false,
        verification: signedOut
          ? null
          : {
              url: VALID_VERIFY_URL,
              linkText: "Verify your account",
              message: "Verify your account to continue.",
            },
      },
    ];
    const api = {
      get: vi.fn(async (path: string) => {
        if (path === "/api/runtimes") return { activeAgentId: "agy", agents: [] } as RuntimesSnapshot;
        if (path === "/api/runtimes/agy/accounts") return getAccounts();
        throw new Error(`Unexpected GET ${path}`);
      }),
      post: vi.fn(async (path: string) => {
        if (path === "/api/runtimes/agy/accounts/default/logout") {
          signedOut = true;
          return getAccounts()[0];
        }
        throw new Error(`Unexpected POST ${path}`);
      }),
    } as unknown as ApiClient;

    const wrapper = mount(AntigravityAccountsPanel, { props: { api } });
    await flushPromises();

    await wrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();

    expect(wrapper.get('[data-testid="agy-login-start-default"]').text()).toBe("Re-authenticate");
    const logoutBtn = wrapper.get('[data-testid="agy-logout-default"]');
    expect(logoutBtn.text()).toBe("Sign out");
    await logoutBtn.trigger("click");
    await flushPromises();

    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/accounts/default/logout", {});
    expect(wrapper.find('[data-testid="agy-verification-flow-default"]').exists()).toBe(false);
    expect(wrapper.emitted("changed")?.length).toBeGreaterThanOrEqual(1);

    wrapper.unmount();
  });

  it("emits changed when Query usage clears verification on an already-ready account", async () => {
    const initialAccount: AgyAccountView = {
      id: "default",
      agentId: "agy",
      label: "alice@example.com",
      authMethod: "oauth-personal",
      ready: true,
      status: "ready",
      version: "1.5.24",
      accountEmail: "alice@example.com",
      error: null,
      modelCount: 10,
      loginPending: false,
      verification: {
        url: VALID_VERIFY_URL,
        linkText: "Verify your account",
        message: "Verify your account to continue.",
      },
    };
    const clearedAccount: AgyAccountView = {
      ...initialAccount,
      verification: null,
    };
    const api = {
      get: vi.fn(async (path: string) => {
        if (path === "/api/runtimes") return { activeAgentId: "agy", agents: [] } as RuntimesSnapshot;
        if (path === "/api/runtimes/agy/accounts") return [initialAccount];
        throw new Error(`Unexpected GET ${path}`);
      }),
      post: vi.fn(async (path: string) => {
        if (path === "/api/runtimes/agy/accounts/default/usage") {
          return clearedAccount;
        }
        throw new Error(`Unexpected POST ${path}`);
      }),
    } as unknown as ApiClient;

    const wrapper = mount(AntigravityAccountsPanel, { props: { api } });
    await flushPromises();

    await wrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-usage-query-default"]').trigger("click");
    await flushPromises();

    expect(api.post).toHaveBeenCalledWith("/api/runtimes/agy/accounts/default/usage", {});
    expect(wrapper.find('[data-testid="agy-verification-flow-default"]').exists()).toBe(false);
    expect(wrapper.emitted("changed")?.length).toBe(1);

    wrapper.unmount();
  });
});

describe("Chat lane verification error handling", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("populates laneStatus action from WS agy_verification_required error and rejects untrusted URLs", () => {
    const ctx = createAppContext();
    const chat = createChatActions(ctx as AppContext);
    const rt = ctx.getAcopilotRuntime("default");
    rt.projectSessionId = "default";
    rt.chatSessionId = "advisor";
    rt.connected.value = true;
    rt.turnInFlight = true;
    rt.messages.value = [
      { id: "cm-1", role: "user", kind: "text", content: "hi", ts: 1000 },
    ];

    const handleWs = createWsMessageHandler({
      projects: ctx.projects,
      pid: "default",
      rt,
      preferenceLane: "acopilot",
      wsInstance: { send: vi.fn() },
      maxTurnCommands: 64,
      randomId: ctx.randomId,
      updateProject: vi.fn(),
      applyResumeHistory: chat.applyResumeHistory,
      cancelPendingResume: chat.cancelPendingResume,
      clearPendingPrompt: chat.clearPendingPrompt,
      clearStepLive: chat.clearStepLive,
      commandKeyForWsEvent: chat.commandKeyForWsEvent,
      finalizeAssistant: chat.finalizeAssistant,
      finalizeCommandBlock: chat.finalizeCommandBlock,
      flushQueuedPrompts: chat.flushQueuedPrompts,
      enqueuePrompt: chat.enqueuePrompt,
      ingestCommand: chat.ingestCommand,
      ingestCommandActivity: chat.ingestCommandActivity,
      ingestExploredActivity: chat.ingestExploredActivity,
      pushMessageBeforeLive: chat.pushMessageBeforeLive,
      threadReset: chat.threadReset,
      upsertExecuteBlock: chat.upsertExecuteBlock,
      upsertLiveActivity: chat.upsertLiveActivity,
      upsertStreamingDelta: chat.upsertStreamingDelta,
      replaceStreamingText: chat.replaceStreamingText,
    });

    handleWs({
      type: "error",
      clientMessageId: "cm-1",
      message: "Verify your account to continue.",
      errorInfo: {
        code: "agy_verification_required",
        retryable: true,
        needsReset: false,
        verificationUrl: VALID_VERIFY_URL,
        verificationLinkText: "Verify your account",
        learnMoreUrl: LEARN_MORE_URL,
      },
      ts: 1100,
    });

    expect(rt.laneStatus.value).toEqual({
      kind: "error",
      message: "⚠️ Verify your account to continue.\n请在浏览器中完成 Google 账号验证后点击重试。",
      action: {
        kind: "agy_verification",
        url: VALID_VERIFY_URL,
        linkText: "Verify your account",
        learnMoreUrl: LEARN_MORE_URL,
      },
    });

    // Untrusted host must not attach an actionable link.
    handleWs({
      type: "error",
      clientMessageId: "cm-1",
      message: "Verify your account to continue.",
      errorInfo: {
        code: "agy_verification_required",
        retryable: true,
        verificationUrl: "https://evil.example.com/verify",
      },
      ts: 1200,
    });
    expect(rt.laneStatus.value?.action).toBeUndefined();
  });

  it("renders Open and Copy buttons in MainChatComposerPanel for valid verification action", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText },
      configurable: true,
    });

    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        connectionStatusKind: "error",
        connectionStatusMessage: "⚠️ Verify your account to continue.",
        connectionStatusAction: {
          kind: "agy_verification",
          url: VALID_VERIFY_URL,
          linkText: "Verify your account",
        },
      },
    });
    await flushPromises();

    const openBtn = wrapper.get('[data-testid="lane-verification-open"]');
    expect(openBtn.attributes("href")).toBe(VALID_VERIFY_URL);
    expect(openBtn.attributes("target")).toBe("_blank");

    const copyBtn = wrapper.get('[data-testid="lane-verification-copy"]');
    await copyBtn.trigger("click");
    await flushPromises();
    expect(writeText).toHaveBeenCalledWith(VALID_VERIFY_URL);
    expect(copyBtn.text()).toContain("已复制链接");

    // Reject untrusted URLs in component defense-in-depth guard.
    await wrapper.setProps({
      connectionStatusAction: {
        kind: "agy_verification",
        url: "https://evil.example.com/verify",
      },
    });
    await flushPromises();
    expect(wrapper.find('[data-testid="lane-verification-actions"]').exists()).toBe(false);

    wrapper.unmount();
  });
});
