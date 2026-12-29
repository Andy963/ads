<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from "vue";
import type { ApiClient } from "../api/client";
import type {
  AgyAccountView,
  AgyLoginStartView,
  AgyUsageQuotaBucket,
  AgyUsageQuotaGroup,
  AgyVerificationChallenge,
  RuntimeAgentDescriptor,
  RuntimesSnapshot,
} from "../api/types";
import { clearPendingAgyLoginView, markPendingAgyLoginView } from "../lib/agyPendingLogin";
import {
  detectIosDevice,
  isValidAgyVerificationUrl,
  normalizeAgyVerificationChallenge,
  openExternalAuthUrl,
} from "../lib/agyVerification";
import { copyTextToClipboard } from "../lib/clipboard";
import AccountResetBoard from "./AccountResetBoard.vue";
import SettingsSheet from "./SettingsSheet.vue";

const props = defineProps<{ api: ApiClient }>();
const emit = defineEmits<{ (e: "changed"): void }>();

type FeedbackScope = "panel" | "account";
type FeedbackState = {
  scope: FeedbackScope;
  kind: "error" | "notice";
  message: string;
};

const runtimes = ref<RuntimeAgentDescriptor[]>([]);
const account = ref<AgyAccountView | null>(null);
const busy = ref(false);
const feedback = ref<FeedbackState | null>(null);
const copied = ref(false);
let copiedTimer: ReturnType<typeof setTimeout> | null = null;
const verificationCopied = ref(false);
let verificationCopiedTimer: ReturnType<typeof setTimeout> | null = null;

function clearFeedback(): void {
  feedback.value = null;
}

function setNotice(scope: FeedbackScope, message: string): void {
  feedback.value = { scope, kind: "notice", message };
}

function setError(scope: FeedbackScope, message: string): void {
  feedback.value = { scope, kind: "error", message };
}

const panelError = computed(() =>
  feedback.value?.kind === "error" && (feedback.value.scope === "panel" || !account.value)
    ? feedback.value.message
    : "",
);
const panelNotice = computed(() =>
  feedback.value?.kind === "notice" && (feedback.value.scope === "panel" || !account.value)
    ? feedback.value.message
    : "",
);
const accountError = computed(() =>
  feedback.value?.kind === "error" && feedback.value.scope === "account" && Boolean(account.value)
    ? feedback.value.message
    : "",
);
const accountNotice = computed(() =>
  feedback.value?.kind === "notice" && feedback.value.scope === "account" && Boolean(account.value)
    ? feedback.value.message
    : "",
);

const accountActionsOpen = ref(false);
const activeLogin = ref<{ authorizationUrl: string; code: string } | null>(null);
const resetBoardRefreshTrigger = ref(0);

const activeAgyAccount = computed<AgyAccountView | null>(() => {
  const target = account.value;
  if (!target || !isAccountSignedIn(target)) return null;
  return target;
});

const activeAgyEmail = computed(() => {
  const email = activeAgyAccount.value?.accountEmail?.trim();
  return email || null;
});

function handleAgyAccountUpdated(updated: AgyAccountView): void {
  const prev = account.value;
  account.value = updated;
  bumpResetBoardRefresh();
  const hadVerification = verificationForAccount(prev) !== null;
  const hasVerification = verificationForAccount(updated) !== null;
  if (
    !prev ||
    updated.accountEmail !== prev.accountEmail ||
    updated.status !== prev.status ||
    updated.ready !== prev.ready ||
    hadVerification !== hasVerification
  ) {
    emit("changed");
  }
}

function bumpResetBoardRefresh(): void {
  resetBoardRefreshTrigger.value += 1;
}

const isIosDevice = detectIosDevice();

const detectedRuntimes = computed<RuntimeAgentDescriptor[]>(() =>
  runtimes.value.map((runtime) => {
    if (runtime.id === "agy" || runtime.id.startsWith("agy:")) {
      return {
        ...runtime,
        id: "agy",
        name: "Antigravity",
        accountEmail: null,
        tier: null,
      };
    }
    return runtime;
  }),
);

function usageBucketsForGroup(group: AgyUsageQuotaGroup): AgyUsageQuotaBucket[] {
  return (group.buckets ?? []).filter(
    (bucket) => bucket.window === "5h" || bucket.window === "weekly",
  );
}

function usageGroupsForAccount(target: AgyAccountView): AgyUsageQuotaGroup[] {
  const groups = target.usageQuota?.groups;
  if (!Array.isArray(groups)) return [];
  return groups.filter((group) => usageBucketsForGroup(group).length > 0);
}

function usageWindowLabel(window: "5h" | "weekly"): string {
  return window === "5h" ? "5h remaining" : "Weekly remaining";
}

function clampedPercent(bucket: AgyUsageQuotaBucket): number {
  if (Number.isFinite(bucket.remainingPercent)) {
    return Math.min(100, Math.max(0, Math.round(bucket.remainingPercent)));
  }
  if (Number.isFinite(bucket.remainingFraction)) {
    return Math.min(100, Math.max(0, Math.round(bucket.remainingFraction * 100)));
  }
  return 0;
}

function usageToneClass(percent: number): string {
  if (percent < 20) return "low";
  if (percent < 50) return "medium";
  return "healthy";
}

function formatQuotaTimestamp(input: string | number | null | undefined): string {
  if (input === null || input === undefined || input === "") return "";
  const date = typeof input === "number" ? new Date(input) : new Date(input);
  const ms = date.getTime();
  if (Number.isNaN(ms)) {
    return typeof input === "string" ? input : "";
  }
  if (ms <= 0) return "";
  try {
    return new Intl.DateTimeFormat(undefined, {
      month: "short",
      day: "numeric",
      hour: "2-digit",
      minute: "2-digit",
    }).format(date);
  } catch {
    return date.toISOString();
  }
}

function verificationForAccount(target: AgyAccountView | null): AgyVerificationChallenge | null {
  if (!target) return null;
  return normalizeAgyVerificationChallenge(target.verification);
}

const activeVerification = computed<AgyVerificationChallenge | null>(() =>
  activeLogin.value ? null : verificationForAccount(account.value),
);

function isAccountSignedIn(target: AgyAccountView): boolean {
  return target.ready || target.status === "verification_required";
}

function accountDisplayName(target: AgyAccountView): string {
  const email = target.accountEmail?.trim();
  if (isAccountSignedIn(target) && email) return email;
  const explicit = target.label?.trim();
  if (explicit) return explicit;
  return "Google OAuth";
}

function hasInlineSignIn(target: AgyAccountView): boolean {
  return !target.ready && activeLogin.value === null && verificationForAccount(target) === null;
}

function statusLabel(target: AgyAccountView): string {
  if (target.status === "verification_required" || verificationForAccount(target)) {
    return "Verification required";
  }
  if (target.ready) {
    const count = target.modelCount;
    return count > 0 ? `Ready · ${count} model${count === 1 ? "" : "s"}` : "Ready";
  }
  if (target.status === "authentication_required") return "Sign in required";
  if (target.status === "binary_not_found") return "CLI not found";
  return "Unavailable";
}

function accountErrorDetail(target: AgyAccountView): string {
  if (target.ready || verificationForAccount(target)) return "";
  const detail = target.error?.trim() ?? "";
  if (!detail || detail === statusLabel(target)) return "";
  if (
    target.status === "authentication_required" &&
    detail.toLowerCase().startsWith("sign in required")
  ) {
    return "";
  }
  return detail;
}

function formatRuntimeDetail(runtime: RuntimeAgentDescriptor): string {
  if (!runtime.ready) {
    return runtime.error || "Unavailable";
  }
  const summary = runtime.id === "agy" ? "" : runtime.accountEmail?.trim() || "";
  const parts = [
    summary,
    runtime.id,
    runtime.version ? `v${runtime.version}` : "",
  ].filter(Boolean);
  return parts.join(" · ");
}

function syncPendingLogin(target: AgyAccountView | null): void {
  const pendingUrl = target?.loginPending ? target.authorizationUrl?.trim() : "";
  if (pendingUrl) {
    activeLogin.value = {
      authorizationUrl: pendingUrl,
      code: activeLogin.value?.code ?? "",
    };
  } else {
    activeLogin.value = null;
    clearPendingAgyLoginView();
  }
}

async function load(): Promise<void> {
  const [snapshot, accountList] = await Promise.all([
    props.api.get<RuntimesSnapshot>("/api/runtimes"),
    props.api.get<AgyAccountView[]>("/api/runtimes/agy/accounts"),
  ]);
  runtimes.value = Array.isArray(snapshot?.agents) ? snapshot.agents : [];
  account.value = Array.isArray(accountList) && accountList.length > 0 ? accountList[0] : null;
  syncPendingLogin(account.value);
}

async function perform(work: () => Promise<void>, scope: FeedbackScope = "panel"): Promise<void> {
  if (busy.value) return;
  busy.value = true;
  clearFeedback();
  try {
    await work();
  } catch (err) {
    setError(scope, err instanceof Error ? err.message : "Operation failed.");
  } finally {
    busy.value = false;
  }
}

async function runAccountAction(
  target: AgyAccountView,
  work: (item: AgyAccountView) => Promise<void>,
): Promise<void> {
  accountActionsOpen.value = false;
  await work(target);
}

async function refreshAllRuntimes(): Promise<void> {
  await perform(async () => {
    await props.api.post<RuntimesSnapshot>("/api/runtimes/refresh", {});
    await load();
    bumpResetBoardRefresh();
    emit("changed");
    setNotice("panel", "Runtimes re-probed.");
  }, "panel");
}

async function refreshAccount(target: AgyAccountView): Promise<void> {
  await perform(async () => {
    await props.api.post<AgyAccountView>(
      `/api/runtimes/agy/accounts/${encodeURIComponent(target.id)}/refresh`,
      {},
    );
    await load();
    bumpResetBoardRefresh();
    emit("changed");
    setNotice("account", `Refreshed "${accountDisplayName(account.value ?? target)}".`);
  }, "account");
}

async function queryUsage(target: AgyAccountView): Promise<void> {
  await perform(async () => {
    try {
      const updated = await props.api.post<AgyAccountView>(
        `/api/runtimes/agy/accounts/${encodeURIComponent(target.id)}/usage`,
        {},
      );
      account.value = updated;
      bumpResetBoardRefresh();
      const hadVerification = verificationForAccount(target) !== null;
      const hasVerification = verificationForAccount(updated) !== null;
      if (
        updated.accountEmail !== target.accountEmail ||
        updated.status !== target.status ||
        updated.ready !== target.ready ||
        hadVerification !== hasVerification
      ) {
        emit("changed");
      }
      setNotice("account", `Updated 5h & weekly quota for "${accountDisplayName(updated)}".`);
    } catch (err) {
      await load().catch(() => {});
      throw err;
    }
  }, "account");
}

async function startLogin(target: AgyAccountView): Promise<void> {
  await perform(async () => {
    const started = await props.api.post<AgyLoginStartView>(
      `/api/runtimes/agy/accounts/${encodeURIComponent(target.id)}/login/start`,
      {},
    );
    activeLogin.value = {
      authorizationUrl: started.authorizationUrl,
      code: "",
    };
    markPendingAgyLoginView();
  }, "account");
}

async function recheckVerification(target: AgyAccountView): Promise<void> {
  await perform(async () => {
    await props.api.post<AgyAccountView>(
      `/api/runtimes/agy/accounts/${encodeURIComponent(target.id)}/refresh`,
      {},
    );
    await load();
    emit("changed");
    if (verificationForAccount(account.value)) {
      setNotice("account", "Google account verification is still required. Open the updated link and try again.");
    } else {
      setNotice("account", `Verified and refreshed "${accountDisplayName(account.value ?? target)}".`);
    }
  }, "account");
}

function openSignInLink(event: MouseEvent, url: string): void {
  openExternalAuthUrl(event, url, isIosDevice);
}

function openVerificationLink(event: MouseEvent, url: string): void {
  if (!isValidAgyVerificationUrl(url)) {
    event.preventDefault();
    return;
  }
  openExternalAuthUrl(event, url, isIosDevice);
}

function clearCopiedState(): void {
  copied.value = false;
  if (copiedTimer !== null) {
    clearTimeout(copiedTimer);
    copiedTimer = null;
  }
}

function clearVerificationCopiedState(): void {
  verificationCopied.value = false;
  if (verificationCopiedTimer !== null) {
    clearTimeout(verificationCopiedTimer);
    verificationCopiedTimer = null;
  }
}

async function copyVerificationLink(): Promise<void> {
  const url = activeVerification.value?.url?.trim();
  if (!url || !isValidAgyVerificationUrl(url)) return;
  clearFeedback();
  const ok = await copyTextToClipboard(url);
  if (!ok) {
    clearVerificationCopiedState();
    setError("account", "Unable to copy verification link.");
    return;
  }
  verificationCopied.value = true;
  if (verificationCopiedTimer !== null) clearTimeout(verificationCopiedTimer);
  verificationCopiedTimer = setTimeout(() => {
    verificationCopied.value = false;
    verificationCopiedTimer = null;
  }, 2000);
  setNotice(
    "account",
    "Verification link copied. Open it in your browser, complete verification, then click Re-check.",
  );
}

async function copySignInLink(): Promise<void> {
  const url = activeLogin.value?.authorizationUrl?.trim();
  if (!url) return;
  clearFeedback();
  const ok = await copyTextToClipboard(url);
  if (!ok) {
    clearCopiedState();
    setError("account", "Unable to copy sign-in link.");
    return;
  }
  copied.value = true;
  if (copiedTimer !== null) clearTimeout(copiedTimer);
  copiedTimer = setTimeout(() => {
    copied.value = false;
    copiedTimer = null;
  }, 2000);
  setNotice("account", "Sign-in link copied. Open it in your browser, then paste the code below.");
}

async function completeLogin(target: AgyAccountView): Promise<void> {
  const code = activeLogin.value?.code.trim() ?? "";
  if (!code) {
    setError("account", "Paste the code from the Antigravity page first.");
    return;
  }
  await perform(async () => {
    try {
      await props.api.post<AgyAccountView>(
        `/api/runtimes/agy/accounts/${encodeURIComponent(target.id)}/login/complete`,
        { code },
      );
    } catch (err) {
      await load().catch(() => {});
      throw err;
    }
    activeLogin.value = null;
    clearCopiedState();
    clearPendingAgyLoginView();
    await load();
    bumpResetBoardRefresh();
    emit("changed");
    setNotice("account", `Signed in to "${accountDisplayName(account.value ?? target)}".`);
  }, "account");
}

async function cancelLogin(target: AgyAccountView): Promise<void> {
  await perform(async () => {
    await props.api.post(
      `/api/runtimes/agy/accounts/${encodeURIComponent(target.id)}/login/cancel`,
      {},
    );
    activeLogin.value = null;
    clearCopiedState();
    clearPendingAgyLoginView();
  }, "account");
}

async function logoutAccount(target: AgyAccountView): Promise<void> {
  await perform(async () => {
    await props.api.post<AgyAccountView>(
      `/api/runtimes/agy/accounts/${encodeURIComponent(target.id)}/logout`,
      {},
    );
    await load();
    emit("changed");
    setNotice("account", `Signed out "${accountDisplayName(target)}".`);
  }, "account");
}

onMounted(() => perform(load, "panel"));
onBeforeUnmount(() => {
  clearCopiedState();
  clearVerificationCopiedState();
});
</script>

<template>
  <div data-testid="settings-runtimes-panel">
    <p v-if="panelError" class="settingsFeedback" role="alert" data-testid="runtimes-panel-feedback">{{ panelError }}</p>
    <p v-if="panelNotice" class="settingsFeedback" role="status" data-testid="runtimes-panel-feedback">{{ panelNotice }}</p>

    <article class="settingsBlock" data-testid="detected-runtimes-block">
      <h2 class="settingsBlockTitle">Detected runtimes</h2>
      <div class="settingsList">
        <div
          v-for="runtime in detectedRuntimes"
          :key="runtime.id"
          class="settingsRow"
          :data-testid="`runtime-row-${runtime.id}`"
        >
          <span class="settingsRowContent">
            <span class="runtimeNameRow">
              <span>{{ runtime.name }}</span>
              <small
                v-if="runtime.ready && runtime.tier"
                class="tierBadge"
                :data-testid="`runtime-tier-${runtime.id}`"
              >{{ runtime.tier }}</small>
            </span>
            <small class="settingsDetail">
              {{ formatRuntimeDetail(runtime) }}
            </small>
          </span>
          <span class="runtimeBadge" :class="{ ready: runtime.ready }">
            {{ runtime.ready ? "Ready" : "Unavailable" }}
          </span>
        </div>
        <button
          type="button"
          class="settingsRow tinted"
          data-testid="runtimes-refresh-all"
          :disabled="busy"
          @click="refreshAllRuntimes"
        >
          Refresh all runtimes
        </button>
      </div>
    </article>

    <article v-if="account" class="settingsBlock" data-testid="agy-accounts-block">
      <h2 class="settingsBlockTitle">Antigravity account</h2>
      <div class="settingsList">
        <div class="agyAccountCard" :data-testid="`agy-account-row-${account.id}`">
          <div
            v-if="activeLogin"
            class="agyLoginBox"
            data-keyboard-keep-visible
            :data-testid="`agy-login-flow-${account.id}`"
          >
            <div class="agyLoginHeader">
              <div class="agyLoginHeaderText">
                <div class="agyAccountIdentity">
                  <span class="agyAccountTitle" :title="accountDisplayName(account)">
                    <span class="agyAccountName">{{ accountDisplayName(account) }}</span>
                  </span>
                </div>
                <p class="agyLoginHint">
                  Open the Google sign-in link, then paste the code here.
                </p>
              </div>
              <button
                type="button"
                class="agyCancelPill"
                :data-testid="`agy-login-cancel-${account.id}`"
                :disabled="busy"
                @click="cancelLogin(account)"
              >
                Cancel
              </button>
            </div>
            <input
              v-model="activeLogin.code"
              type="text"
              class="agyCodeInput"
              autocomplete="off"
              autocapitalize="none"
              spellcheck="false"
              aria-label="Code from the Antigravity page"
              :data-testid="`agy-login-code-${account.id}`"
              placeholder="Code from the Antigravity page"
              @keydown.enter.prevent="completeLogin(account)"
            />
            <div class="agyLoginActionList">
              <button
                type="button"
                class="agyLoginActionRow"
                :data-testid="`agy-login-complete-${account.id}`"
                :disabled="busy"
                @click="completeLogin(account)"
              >
                <svg class="agyLoginRowIcon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <circle cx="12" cy="12" r="9" />
                  <circle cx="12" cy="9.5" r="2.75" />
                  <path d="M7.4 18.2a5.5 5.5 0 0 1 9.2 0" />
                </svg>
                <span>Connect</span>
              </button>
              <a
                :href="activeLogin.authorizationUrl"
                target="_blank"
                rel="noopener noreferrer"
                class="agyLoginActionRow"
                :data-testid="`agy-login-link-${account.id}`"
                @click="openSignInLink($event, activeLogin.authorizationUrl)"
              >
                <svg class="agyLoginRowIcon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <circle cx="12" cy="12" r="9" />
                  <path d="M3.6 9h16.8M3.6 15h16.8M12 3a13.5 13.5 0 0 1 0 18M12 3a13.5 13.5 0 0 0 0 18" />
                </svg>
                <span>Open sign-in page</span>
              </a>
              <button
                type="button"
                class="agyLoginActionRow"
                :data-testid="`agy-login-copy-${account.id}`"
                :disabled="busy"
                @click="copySignInLink"
              >
                <svg class="agyLoginRowIcon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <rect x="9" y="9" width="11" height="11" rx="2" />
                  <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
                </svg>
                <span>{{ copied ? "Copied" : "Copy sign-in link" }}</span>
              </button>
            </div>
          </div>

          <template v-else>
            <div class="settingsRow agyAccountHeader">
              <div class="agyAccountTopRow">
                <div class="agyAccountIdentity">
                  <span class="agyAccountTitle" :title="accountDisplayName(account)">
                    <span
                      v-if="isAccountSignedIn(account) && account.accountEmail"
                      class="agyAccountEmail"
                      :data-testid="`agy-account-email-${account.id}`"
                    >{{ account.accountEmail }}</span>
                    <span v-else class="agyAccountName">{{ accountDisplayName(account) }}</span>
                  </span>
                </div>
                <div class="agyAccountControls">
                  <button
                    v-if="hasInlineSignIn(account)"
                    type="button"
                    class="agyActionBtn agyInlineSignInBtn"
                    :data-testid="`agy-login-start-${account.id}`"
                    :disabled="busy || account.status === 'binary_not_found'"
                    @click="startLogin(account)"
                  >
                    Sign in
                  </button>
                  <button
                    type="button"
                    class="settingsIconButton agyAccountMoreBtn"
                    :aria-label="`Actions for ${accountDisplayName(account)}`"
                    :data-testid="`agy-account-actions-${account.id}`"
                    :disabled="busy"
                    @click="accountActionsOpen = true"
                  >
                    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                      <circle cx="5" cy="12" r="1.6" />
                      <circle cx="12" cy="12" r="1.6" />
                      <circle cx="19" cy="12" r="1.6" />
                    </svg>
                  </button>
                </div>
              </div>
              <div class="agyAccountMetaRow">
                <small
                  v-if="account.ready && account.tier"
                  class="tierBadge"
                  :data-testid="`agy-account-tier-${account.id}`"
                >{{ account.tier }}</small>
                <small
                  v-if="accountErrorDetail(account)"
                  class="settingsDetail agyAccountError"
                  :data-testid="`agy-account-error-${account.id}`"
                >{{ accountErrorDetail(account) }}</small>
                <span
                  v-else
                  class="runtimeBadge agyAccountStatus"
                  :class="{
                    ready: account.ready && !activeVerification,
                    warning: Boolean(activeVerification),
                  }"
                >{{ statusLabel(account) }}</span>
              </div>
            </div>

            <div
              v-if="activeVerification"
              class="agyVerificationBox"
              :data-testid="`agy-verification-flow-${account.id}`"
            >
              <div class="agyVerificationHeader">
                <p class="agyVerificationTitle">Google account verification required</p>
                <p class="agyLoginHint">
                  {{ activeVerification.message || "Verify your account in your browser to continue." }}
                  No code is required — return here and re-check once verified.
                </p>
              </div>
              <div class="agyLoginActionList">
                <a
                  :href="activeVerification.url"
                  target="_blank"
                  rel="noopener noreferrer"
                  class="agyLoginActionRow agyVerificationPrimaryRow"
                  :data-testid="`agy-verification-link-${account.id}`"
                  @click="openVerificationLink($event, activeVerification.url)"
                >
                  <svg class="agyLoginRowIcon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <circle cx="12" cy="12" r="9" />
                    <path d="M3.6 9h16.8M3.6 15h16.8M12 3a13.5 13.5 0 0 1 0 18M12 3a13.5 13.5 0 0 0 0 18" />
                  </svg>
                  <span>{{ activeVerification.linkText || "Open verification page" }}</span>
                </a>
                <button
                  type="button"
                  class="agyLoginActionRow"
                  :data-testid="`agy-verification-copy-${account.id}`"
                  :disabled="busy"
                  @click="copyVerificationLink"
                >
                  <svg class="agyLoginRowIcon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <rect x="9" y="9" width="11" height="11" rx="2" />
                    <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
                  </svg>
                  <span>{{ verificationCopied ? "Copied" : "Copy verification link" }}</span>
                </button>
                <button
                  type="button"
                  class="agyLoginActionRow"
                  :data-testid="`agy-verification-recheck-${account.id}`"
                  :disabled="busy"
                  @click="recheckVerification(account)"
                >
                  <svg class="agyLoginRowIcon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="M20 11a8.1 8.1 0 0 0-15.5-2M4 5v4h4" />
                    <path d="M4 13a8.1 8.1 0 0 0 15.5 2M20 19v-4h-4" />
                  </svg>
                  <span>I've verified — Re-check</span>
                </button>
                <a
                  v-if="activeVerification.learnMoreUrl"
                  :href="activeVerification.learnMoreUrl"
                  target="_blank"
                  rel="noopener noreferrer"
                  class="agyVerificationLearnMore"
                  :data-testid="`agy-verification-learn-more-${account.id}`"
                >
                  Learn more
                </a>
              </div>
            </div>

            <div
              v-if="usageGroupsForAccount(account).length > 0"
              class="agyUsageQuotaBox"
              :data-testid="`agy-usage-quota-${account.id}`"
            >
              <div
                v-for="group in usageGroupsForAccount(account)"
                :key="group.name"
                class="agyUsageGroup"
              >
                <div class="agyUsageGroupHeader">
                  <span class="agyUsageGroupName">{{ group.name }}</span>
                </div>
                <div class="agyUsageBuckets">
                  <div
                    v-for="bucket in usageBucketsForGroup(group)"
                    :key="bucket.id"
                    class="agyUsageBucket"
                    :data-testid="`agy-usage-bucket-${account.id}-${bucket.id}`"
                  >
                    <div class="agyUsageBucketTop">
                      <span class="agyUsageWindowLabel">{{ usageWindowLabel(bucket.window) }}</span>
                      <span
                        class="agyUsagePercent"
                        :class="usageToneClass(clampedPercent(bucket))"
                      >{{ clampedPercent(bucket) }}%</span>
                    </div>
                    <div class="agyUsageBarTrack" aria-hidden="true">
                      <div
                        class="agyUsageBarFill"
                        :class="usageToneClass(clampedPercent(bucket))"
                        :style="{ width: `${clampedPercent(bucket)}%` }"
                      />
                    </div>
                    <small v-if="formatQuotaTimestamp(bucket.resetTime)" class="agyUsageResetTime">
                      Resets {{ formatQuotaTimestamp(bucket.resetTime) }}
                    </small>
                  </div>
                </div>
              </div>
              <div
                v-if="account.usageQuota?.queriedAt"
                class="agyUsageCheckedAt"
                :data-testid="`agy-usage-checked-at-${account.id}`"
              >
                Last checked {{ formatQuotaTimestamp(account.usageQuota.queriedAt) }}
              </div>
            </div>
          </template>
        </div>
      </div>
      <p v-if="accountError" class="settingsFeedback agyAccountFeedback" role="alert" data-testid="agy-account-feedback">
        {{ accountError }}
      </p>
      <p v-if="accountNotice" class="settingsFeedback agyAccountFeedback" role="status" data-testid="agy-account-feedback">
        {{ accountNotice }}
      </p>
      <p class="settingsNote" data-testid="agy-accounts-note">
        Host Antigravity OAuth session.
      </p>
    </article>

    <AccountResetBoard
      :api="api"
      :active-agy-email="activeAgyEmail"
      :active-agy-account="activeAgyAccount"
      :refresh-trigger="resetBoardRefreshTrigger"
      @agy-account-updated="handleAgyAccountUpdated"
    />

    <SettingsSheet
      v-if="accountActionsOpen && account"
      :title="accountDisplayName(account)"
      test-id="agy-account-actions-sheet"
      @close="accountActionsOpen = false"
    >
      <p class="settingsNote agySheetMeta" data-testid="agy-account-actions-meta">
        Google OAuth
      </p>
      <div class="settingsBlock settingsList">
        <button
          type="button"
          class="settingsRow tinted"
          :data-testid="`agy-usage-query-${account.id}`"
          :disabled="busy || account.status === 'binary_not_found'"
          title="Query official agy /usage 5h and weekly remaining quota"
          @click="runAccountAction(account, queryUsage)"
        >
          Query usage
        </button>
        <button
          type="button"
          class="settingsRow tinted"
          :data-testid="`agy-refresh-${account.id}`"
          :disabled="busy"
          @click="runAccountAction(account, refreshAccount)"
        >
          Refresh models
        </button>
        <button
          type="button"
          class="settingsRow tinted"
          :data-testid="hasInlineSignIn(account) ? `agy-sheet-login-start-${account.id}` : `agy-login-start-${account.id}`"
          :disabled="busy || account.status === 'binary_not_found'"
          @click="runAccountAction(account, startLogin)"
        >
          {{ isAccountSignedIn(account) ? "Re-authenticate" : "Sign in" }}
        </button>
        <button
          v-if="isAccountSignedIn(account)"
          type="button"
          class="settingsRow"
          :data-testid="`agy-logout-${account.id}`"
          :disabled="busy"
          @click="runAccountAction(account, logoutAccount)"
        >
          Sign out
        </button>
      </div>
    </SettingsSheet>
  </div>
</template>

<style scoped>
.settingsRowContent > .runtimeNameRow {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}
.runtimeBadge {
  flex: 0 0 auto;
  white-space: nowrap;
  font-size: 12px;
  font-weight: 500;
  color: var(--settings-secondary);
}
.runtimeBadge.ready {
  color: var(--success-ios);
}
.runtimeBadge.warning {
  color: var(--warning);
}
.tierBadge {
  display: inline-flex;
  align-items: center;
  padding: 2px 7px;
  border-radius: 6px;
  font-size: 11px;
  line-height: 1.3;
  white-space: nowrap;
  font-weight: 600;
  background: var(--accent-soft);
  color: var(--settings-tint);
}
.agyActionBtn:disabled {
  opacity: 0.45;
  cursor: not-allowed;
}
.agyUsageQuotaBox {
  margin: 0 16px 12px;
  padding: 10px 12px;
  border: 1px solid var(--settings-separator);
  border-radius: 10px;
  background: rgba(128, 128, 128, 0.05);
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.agyUsageGroup {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.agyUsageGroup + .agyUsageGroup {
  padding-top: 8px;
  border-top: 0.5px solid var(--settings-separator);
}
.agyUsageGroupHeader {
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.agyUsageGroupName {
  font-size: 13px;
  font-weight: 600;
  color: var(--settings-text);
}
.agyUsageBuckets {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(170px, 1fr));
  gap: 8px 12px;
}
.agyUsageBucket {
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.agyUsageBucketTop {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 8px;
  font-size: 12px;
}
.agyUsageWindowLabel {
  color: var(--settings-secondary);
}
.agyUsagePercent {
  font-weight: 600;
  font-variant-numeric: tabular-nums;
  color: var(--settings-text);
}
.agyUsagePercent.healthy {
  color: var(--success-ios);
}
.agyUsagePercent.medium {
  color: var(--warning);
}
.agyUsagePercent.low {
  color: var(--settings-danger);
}
.agyUsageBarTrack {
  height: 5px;
  border-radius: 999px;
  background: rgba(128, 128, 128, 0.18);
  overflow: hidden;
}
.agyUsageBarFill {
  height: 100%;
  border-radius: 999px;
  transition: width 0.2s ease;
}
.agyUsageBarFill.healthy {
  background: #34c759;
}
.agyUsageBarFill.medium {
  background: #ff9f0a;
}
.agyUsageBarFill.low {
  background: #ff3b30;
}
.agyUsageResetTime {
  font-size: 11px;
  color: var(--settings-secondary);
}
.agyUsageCheckedAt {
  font-size: 11px;
  color: var(--settings-secondary);
  border-top: 0.5px solid var(--settings-separator);
  padding-top: 6px;
}
.agyAccountTopRow {
  display: flex;
  flex-wrap: nowrap;
  align-items: center;
  gap: 8px;
  width: 100%;
  min-width: 0;
}
.agyAccountIdentity {
  display: flex;
  flex-wrap: nowrap;
  align-items: center;
  gap: 6px;
  flex: 1 1 auto;
  min-width: 0;
}
.agyAccountTitle {
  flex: 0 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.agyAccountEmail,
.agyAccountName {
  color: var(--settings-text);
  font-weight: 500;
}
.agyAccountControls {
  display: inline-flex;
  flex-wrap: nowrap;
  align-items: center;
  gap: 6px;
  flex: 0 0 auto;
  margin-left: auto;
}
.agyActionBtn.agyInlineSignInBtn {
  min-height: 30px;
  padding: 5px 14px;
  border: 0;
  border-radius: 999px;
  background: var(--settings-tint);
  color: #ffffff;
  font-size: 13px;
  font-weight: 600;
  white-space: nowrap;
}
.agyAccountControls .agyAccountMoreBtn {
  width: 34px;
  height: 34px;
  flex: 0 0 34px;
  margin: -5px -6px -5px 0;
}
.agyAccountControls .agyAccountMoreBtn svg {
  width: 20px;
  height: 20px;
}
.agyAccountMetaRow {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
  min-width: 0;
}
.agyAccountMetaRow .tierBadge + .agyAccountStatus {
  margin-left: auto;
}
.agyAccountMetaRow .agyAccountError {
  margin-top: 0;
}
p.settingsNote.agySheetMeta {
  margin-top: 12px;
}
.agyAccountCard .settingsRow.agyAccountHeader {
  flex-direction: column;
  align-items: stretch;
  gap: 4px;
  min-height: 0;
  padding: 12px 16px;
}
.agyActionBtn {
  min-height: 32px;
  padding: 6px 12px;
  border: 1px solid var(--settings-separator);
  border-radius: 8px;
  background: transparent;
  color: var(--settings-text);
  font-size: 13px;
  font-weight: 500;
  line-height: 1.25;
}
.agyLoginBox {
  display: flex;
  flex-direction: column;
  gap: 12px;
  padding: 14px 16px 8px;
  background: var(--settings-surface);
}
.agyVerificationBox {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 12px 16px 8px;
  border-top: 0.5px solid var(--settings-separator);
  background: var(--settings-surface);
}
.agyVerificationHeader {
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.agyVerificationTitle {
  margin: 0;
  font-size: 14px;
  font-weight: 600;
  color: var(--warning);
}
.agyVerificationPrimaryRow {
  color: var(--settings-tint);
  font-weight: 500;
}
.agyVerificationPrimaryRow .agyLoginRowIcon {
  color: var(--settings-tint);
}
.agyVerificationLearnMore {
  padding: 4px 6px 2px;
  font-size: 13px;
  color: var(--settings-secondary);
  text-decoration: underline;
  align-self: flex-start;
}
.agyLoginHeader {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
}
.agyLoginHeaderText {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
  flex: 1 1 auto;
}
.agyLoginHint {
  margin: 0;
  font-size: 14px;
  line-height: 1.4;
  color: var(--settings-secondary);
}
.agyCancelPill {
  flex: 0 0 auto;
  min-height: 32px;
  padding: 5px 14px;
  border: 1px solid var(--settings-separator);
  border-radius: 999px;
  background: var(--settings-background);
  color: var(--settings-text);
  font-size: 13px;
  font-weight: 600;
  white-space: nowrap;
}
.agyCancelPill:active:not(:disabled) {
  background: var(--hover-bg);
}
.agyCodeInput {
  -webkit-appearance: none;
  appearance: none;
  display: block;
  min-width: 0;
  width: 100%;
  box-sizing: border-box;
  height: 44px;
  margin: 0;
  padding: 10px 12px;
  border: 1px solid var(--settings-separator);
  border-radius: 10px;
  background: var(--settings-background);
  color: var(--settings-text);
  font-size: 16px;
  line-height: 22px;
}
.agyCodeInput::placeholder {
  color: var(--muted-2);
}
.agyCodeInput:focus {
  outline: none;
  border-color: var(--settings-tint);
  background: var(--settings-surface);
  box-shadow: 0 0 0 2px var(--focus-ring);
}
.agyLoginActionList {
  display: flex;
  flex-direction: column;
  margin: 0 -4px;
}
.agyLoginActionRow {
  display: flex;
  align-items: center;
  gap: 12px;
  width: 100%;
  min-height: 44px;
  padding: 8px 6px;
  border: 0;
  border-radius: 8px;
  background: transparent;
  color: var(--settings-text);
  font-size: 16px;
  font-weight: 400;
  text-align: left;
  text-decoration: none;
  box-sizing: border-box;
  cursor: pointer;
}
.agyLoginActionRow:active:not(:disabled) {
  background: var(--hover-bg);
}
.settingsFeedback.agyAccountFeedback {
  margin: 10px 16px 0;
}
.agyLoginRowIcon {
  width: 20px;
  height: 20px;
  flex: 0 0 20px;
  color: var(--settings-text);
}
@media (max-width: 900px) {
  .agyAccountCard .settingsRow.agyAccountHeader {
    padding: 11px 12px;
  }
  .agyLoginBox,
  .agyVerificationBox {
    padding: 12px 12px 6px;
  }
  .agyUsageQuotaBox {
    margin: 0 12px 12px;
  }
  .settingsFeedback.agyAccountFeedback {
    margin: 10px 12px 0;
  }
}
</style>
