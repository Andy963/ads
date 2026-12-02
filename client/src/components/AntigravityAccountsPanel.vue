<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from "vue";
import type { ApiClient } from "../api/client";
import type {
  AgyAccountView,
  AgyAuthMethod,
  AgyLoginStartView,
  AgyUsageQuotaBucket,
  AgyUsageQuotaGroup,
  RuntimeAgentDescriptor,
  RuntimesSnapshot,
} from "../api/types";
import { clearPendingAgyLoginView, markPendingAgyLoginView } from "../lib/agyPendingLogin";
import { copyTextToClipboard } from "../lib/clipboard";
import SettingsSheet from "./SettingsSheet.vue";

const props = defineProps<{ api: ApiClient; activeAgentId?: string | null }>();
const emit = defineEmits<{ (e: "changed"): void }>();

const AUTH_METHOD_LABELS: Record<AgyAuthMethod, string> = {
  "oauth-personal": "Google OAuth (Personal)",
  "oauth-business": "Gemini Enterprise (GCP)",
  "gemini-api-key": "Gemini API Key",
  "agent-platform": "Agent Platform",
};

const runtimes = ref<RuntimeAgentDescriptor[]>([]);
const accounts = ref<AgyAccountView[]>([]);
const busy = ref(false);
const usageQueryingTarget = ref<string | null>(null);
const error = ref("");
const notice = ref("");
const copiedAccountId = ref<string | null>(null);
let copiedTimer: ReturnType<typeof setTimeout> | null = null;

const normalizedActiveAgentId = computed(() => props.activeAgentId?.trim() || "");

function isActiveAgyAccount(account: AgyAccountView): boolean {
  const active = normalizedActiveAgentId.value;
  if (!active) return false;
  return account.agentId === active || (active === "agy" && account.isDefault);
}

function isUsageQuotaSupported(account: AgyAccountView): boolean {
  if (typeof account.usageQuotaSupported === "boolean") {
    return account.usageQuotaSupported;
  }
  return isOAuthAccount(account);
}

function usageQuotaUnsupportedReason(account: AgyAccountView): string {
  const serverReason = account.usageQuotaUnsupportedReason?.trim();
  if (serverReason) return serverReason;
  if (account.authMethod === "gemini-api-key" || account.authMethod === "agent-platform") {
    return "API-key Antigravity accounts do not have 5-hour or weekly quota limits.";
  }
  return "5-hour and weekly quota is only available for OAuth Antigravity accounts.";
}

function usageQuotaUnsupportedShortNote(account: AgyAccountView): string {
  if (account.authMethod === "gemini-api-key" || account.authMethod === "agent-platform") {
    return "5h & weekly quota is not available for API-key accounts.";
  }
  return "5h & weekly quota is only available for OAuth accounts.";
}

function usageBucketsForGroup(group: AgyUsageQuotaGroup): AgyUsageQuotaBucket[] {
  return (group.buckets ?? []).filter(
    (bucket) => bucket.window === "5h" || bucket.window === "weekly",
  );
}

function usageGroupsForAccount(account: AgyAccountView): AgyUsageQuotaGroup[] {
  const groups = account.usageQuota?.groups;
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
  if (Number.isNaN(date.getTime())) {
    return typeof input === "string" ? input : "";
  }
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

function applyUpdatedAccount(updated: AgyAccountView): void {
  const idx = accounts.value.findIndex((item) => item.id === updated.id);
  if (idx >= 0) {
    accounts.value = [
      ...accounts.value.slice(0, idx),
      updated,
      ...accounts.value.slice(idx + 1),
    ];
  } else {
    accounts.value = [...accounts.value, updated];
  }
}

const accountDialog = ref(false);
const accountEditor = ref<HTMLFormElement | null>(null);
const accountActionsTargetId = ref<string | null>(null);
const deleteTarget = ref<AgyAccountView | null>(null);

const accountActionsTarget = computed<AgyAccountView | null>(() => {
  const id = accountActionsTargetId.value;
  if (!id) return null;
  return accounts.value.find((item) => item.id === id) ?? null;
});

const accountForm = reactive<{
  authMethod: AgyAuthMethod;
  apiKey: string;
  gcpProject: string;
  gcpLocation: string;
}>({
  authMethod: "oauth-personal",
  apiKey: "",
  gcpProject: "",
  gcpLocation: "",
});

const activeLogins = ref<Record<string, { authorizationUrl: string; code: string }>>({});

const isIosDevice =
  typeof navigator !== "undefined" &&
  (/iPad|iPhone|iPod/.test(navigator.userAgent) ||
    (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1));

const needsApiKey = computed(
  () => accountForm.authMethod === "gemini-api-key" || accountForm.authMethod === "agent-platform",
);
const needsGcp = computed(
  () => accountForm.authMethod === "oauth-business" || accountForm.authMethod === "agent-platform",
);

/** Collapse all Antigravity account routes (`agy`, `agy:*`) into a single Detected Runtime entry without account details. */
const detectedRuntimes = computed<RuntimeAgentDescriptor[]>(() => {
  const nonAgy: RuntimeAgentDescriptor[] = [];
  const agyEntries: RuntimeAgentDescriptor[] = [];
  for (const runtime of runtimes.value) {
    if (runtime.id === "agy" || runtime.id.startsWith("agy:")) {
      agyEntries.push(runtime);
    } else {
      nonAgy.push(runtime);
    }
  }
  if (agyEntries.length === 0) {
    return nonAgy;
  }
  const defaultEntry =
    agyEntries.find((entry) => entry.isDefault) ??
    agyEntries.find((entry) => entry.id === "agy") ??
    agyEntries[0];
  const readyEntries = agyEntries.filter((entry) => entry.ready);
  if (readyEntries.length === 0) {
    return [
      ...nonAgy,
      {
        ...defaultEntry,
        id: "agy",
        name: "Antigravity",
        accountEmail: null,
        tier: null,
      },
    ];
  }
  const version = readyEntries.find((entry) => entry.version)?.version ?? defaultEntry.version ?? null;
  return [
    ...nonAgy,
    {
      id: "agy",
      name: "Antigravity",
      kind: "agy",
      ready: true,
      version,
      accountEmail: null,
      tier: null,
      error: null,
    },
  ];
});

function accountDisplayName(account: AgyAccountView): string {
  const email = account.accountEmail?.trim();
  if (account.ready && email) return email;
  const project = account.gcpProject?.trim();
  if (project) return project;
  const explicit = account.label?.trim();
  if (explicit) return explicit;
  return AUTH_METHOD_LABELS[account.authMethod] || "Antigravity account";
}

function isOAuthAccount(account: AgyAccountView): boolean {
  return account.authMethod === "oauth-personal" || account.authMethod === "oauth-business";
}

function hasInlineSignIn(account: AgyAccountView): boolean {
  return isOAuthAccount(account) && !account.ready && !activeLogins.value[account.id];
}

function accountErrorDetail(account: AgyAccountView): string {
  if (account.ready) return "";
  const detail = account.error?.trim() ?? "";
  if (!detail || detail === statusLabel(account)) return "";
  if (
    account.status === "authentication_required" &&
    detail.toLowerCase().startsWith("sign in required")
  ) {
    return "";
  }
  return detail;
}

function accountSheetMeta(account: AgyAccountView): string {
  const parts: string[] = [];
  const methodLabel = AUTH_METHOD_LABELS[account.authMethod] || account.authMethod;
  if (methodLabel) parts.push(methodLabel);
  if (account.isDefault) parts.push("Default");
  if (isActiveAgyAccount(account)) parts.push("Active");
  return parts.join(" · ");
}

function openAccountActions(account: AgyAccountView): void {
  accountActionsTargetId.value = account.id;
}

function closeAccountActions(): void {
  accountActionsTargetId.value = null;
}

async function runAccountAction(
  account: AgyAccountView,
  work: (target: AgyAccountView) => Promise<void>,
): Promise<void> {
  closeAccountActions();
  await work(account);
}

function requestDeleteAccount(account: AgyAccountView): void {
  closeAccountActions();
  error.value = "";
  deleteTarget.value = account;
}

function syncPendingLogins(list: AgyAccountView[]): void {
  const next: Record<string, { authorizationUrl: string; code: string }> = {};
  let hasAnyPending = false;
  for (const account of list) {
    const pendingUrl = account.loginPending ? account.authorizationUrl?.trim() : "";
    if (pendingUrl) {
      hasAnyPending = true;
      next[account.id] = {
        authorizationUrl: pendingUrl,
        code: activeLogins.value[account.id]?.code ?? "",
      };
    }
  }
  activeLogins.value = next;
  if (!hasAnyPending) {
    clearPendingAgyLoginView();
  }
}

async function load(): Promise<void> {
  const [snapshot, accountList] = await Promise.all([
    props.api.get<RuntimesSnapshot>("/api/runtimes"),
    props.api.get<AgyAccountView[]>("/api/runtimes/agy/accounts"),
  ]);
  runtimes.value = Array.isArray(snapshot?.agents) ? snapshot.agents : [];
  accounts.value = Array.isArray(accountList) ? accountList : [];
  syncPendingLogins(accounts.value);
}

async function perform(work: () => Promise<void>): Promise<void> {
  if (busy.value) return;
  busy.value = true;
  error.value = "";
  notice.value = "";
  try {
    await work();
  } catch (err) {
    error.value = err instanceof Error ? err.message : "Operation failed.";
  } finally {
    busy.value = false;
  }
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

function statusLabel(account: AgyAccountView): string {
  if (account.ready) {
    const count = account.modelCount;
    return count > 0 ? `Ready · ${count} model${count === 1 ? "" : "s"}` : "Ready";
  }
  if (account.status === "authentication_required") return "Sign in required";
  if (account.status === "binary_not_found") return "CLI not found";
  return "Unavailable";
}

function openCreateAccount(): void {
  Object.assign(accountForm, {
    authMethod: "oauth-personal" as AgyAuthMethod,
    apiKey: "",
    gcpProject: "",
    gcpLocation: "",
  });
  error.value = "";
  accountDialog.value = true;
}

function closeCreateAccount(): void {
  accountDialog.value = false;
  accountForm.apiKey = "";
}

async function saveAccount(): Promise<void> {
  if (accountEditor.value && !accountEditor.value.reportValidity()) return;
  await perform(async () => {
    const payload: Record<string, unknown> = {
      authMethod: accountForm.authMethod,
    };
    if (needsApiKey.value && accountForm.apiKey.trim()) {
      payload.apiKey = accountForm.apiKey.trim();
    }
    if (needsGcp.value) {
      if (accountForm.gcpProject.trim()) payload.gcpProject = accountForm.gcpProject.trim();
      if (accountForm.gcpLocation.trim()) payload.gcpLocation = accountForm.gcpLocation.trim();
    }
    const created = await props.api.post<AgyAccountView>("/api/runtimes/agy/accounts", payload);
    closeCreateAccount();
    await load();
    emit("changed");
    const name = accountDisplayName(created);
    notice.value = created.ready
      ? `Account "${name}" is ready.`
      : `Account "${name}" added. Click Sign in to authenticate.`;
  });
}

async function refreshAllRuntimes(): Promise<void> {
  await perform(async () => {
    await props.api.post<RuntimesSnapshot>("/api/runtimes/refresh", {});
    await load();
    emit("changed");
    notice.value = "Runtimes re-probed.";
  });
}

async function refreshAccount(account: AgyAccountView): Promise<void> {
  await perform(async () => {
    await props.api.post<AgyAccountView>(
      `/api/runtimes/agy/accounts/${encodeURIComponent(account.id)}/refresh`,
      {},
    );
    await load();
    emit("changed");
    notice.value = `Refreshed "${accountDisplayName(account)}".`;
  });
}

async function queryActiveUsage(): Promise<void> {
  await perform(async () => {
    usageQueryingTarget.value = "active";
    try {
      const payload = normalizedActiveAgentId.value
        ? { activeAgentId: normalizedActiveAgentId.value }
        : {};
      const updated = await props.api.post<AgyAccountView>("/api/runtimes/agy/usage", payload);
      applyUpdatedAccount(updated);
      notice.value = `Updated 5h & weekly quota for "${accountDisplayName(updated)}".`;
    } catch (err) {
      await load().catch(() => {});
      throw err;
    } finally {
      usageQueryingTarget.value = null;
    }
  });
}

async function queryAccountUsage(account: AgyAccountView): Promise<void> {
  if (!isUsageQuotaSupported(account)) {
    notice.value = "";
    error.value = usageQuotaUnsupportedReason(account);
    return;
  }
  await perform(async () => {
    usageQueryingTarget.value = account.id;
    try {
      const updated = await props.api.post<AgyAccountView>(
        `/api/runtimes/agy/accounts/${encodeURIComponent(account.id)}/usage`,
        {},
      );
      applyUpdatedAccount(updated);
      notice.value = `Updated 5h & weekly quota for "${accountDisplayName(updated)}".`;
    } catch (err) {
      await load().catch(() => {});
      throw err;
    } finally {
      usageQueryingTarget.value = null;
    }
  });
}

async function startLogin(account: AgyAccountView): Promise<void> {
  await perform(async () => {
    const started = await props.api.post<AgyLoginStartView>(
      `/api/runtimes/agy/accounts/${encodeURIComponent(account.id)}/login/start`,
      {},
    );
    activeLogins.value = {
      ...activeLogins.value,
      [account.id]: {
        authorizationUrl: started.authorizationUrl,
        code: "",
      },
    };
    markPendingAgyLoginView();
  });
}

function openSignInLink(event: MouseEvent, url: string): void {
  if (
    !url ||
    isIosDevice ||
    event.button !== 0 ||
    event.metaKey ||
    event.ctrlKey ||
    event.shiftKey ||
    event.altKey
  ) {
    return;
  }
  // On desktop (including desktop PWA), open a dedicated popup without `noopener` in
  // features (which forces `window.open` to return `null` per HTML spec and causes a
  // duplicate `_blank` tab), sever `opener` while on `about:blank`, then navigate.
  if (typeof window.open === "function") {
    const popup = window.open("", "_blank", "popup=yes,width=540,height=720");
    if (popup) {
      event.preventDefault();
      try {
        popup.opener = null;
      } catch {
        // Ignore read-only opener in restricted environments.
      }
      if (typeof popup.location?.replace === "function") {
        popup.location.replace(url);
      } else if (popup.location) {
        popup.location.href = url;
      }
      popup.focus?.();
    }
  }
}

async function copySignInLink(accountId: string): Promise<void> {
  const url = activeLogins.value[accountId]?.authorizationUrl?.trim();
  if (!url) return;
  error.value = "";
  const ok = await copyTextToClipboard(url);
  if (!ok) {
    clearCopiedState(accountId);
    notice.value = "";
    error.value = "Unable to copy sign-in link.";
    return;
  }
  copiedAccountId.value = accountId;
  if (copiedTimer !== null) clearTimeout(copiedTimer);
  copiedTimer = setTimeout(() => {
    copiedAccountId.value = null;
    copiedTimer = null;
  }, 2000);
  notice.value = "Sign-in link copied. Open it in your browser, then paste the code below.";
}

function clearCopiedState(accountId?: string): void {
  if (accountId && copiedAccountId.value !== accountId) return;
  copiedAccountId.value = null;
  if (copiedTimer !== null) {
    clearTimeout(copiedTimer);
    copiedTimer = null;
  }
}

async function completeLogin(account: AgyAccountView): Promise<void> {
  const pending = activeLogins.value[account.id];
  const code = pending?.code.trim() ?? "";
  if (!code) {
    error.value = "Paste the code from the Antigravity page first.";
    return;
  }
  await perform(async () => {
    try {
      await props.api.post<AgyAccountView>(
        `/api/runtimes/agy/accounts/${encodeURIComponent(account.id)}/login/complete`,
        { code },
      );
    } catch (err) {
      await load().catch(() => {});
      throw err;
    }
    const next = { ...activeLogins.value };
    delete next[account.id];
    activeLogins.value = next;
    clearCopiedState(account.id);
    if (Object.keys(next).length === 0) {
      clearPendingAgyLoginView();
    }
    await load();
    emit("changed");
    const updated = accounts.value.find((item) => item.id === account.id) ?? account;
    notice.value = `Signed in to "${accountDisplayName(updated)}".`;
  });
}

async function cancelLogin(account: AgyAccountView): Promise<void> {
  await perform(async () => {
    await props.api.post(
      `/api/runtimes/agy/accounts/${encodeURIComponent(account.id)}/login/cancel`,
      {},
    );
    const next = { ...activeLogins.value };
    delete next[account.id];
    activeLogins.value = next;
    clearCopiedState(account.id);
    if (Object.keys(next).length === 0) {
      clearPendingAgyLoginView();
    }
  });
}

async function setDefaultAccount(account: AgyAccountView): Promise<void> {
  await perform(async () => {
    await props.api.post<AgyAccountView>(
      `/api/runtimes/agy/accounts/${encodeURIComponent(account.id)}/default`,
      {},
    );
    await load();
    emit("changed");
    const updated = accounts.value.find((item) => item.id === account.id) ?? account;
    notice.value = `"${accountDisplayName(updated)}" is now the default Antigravity account.`;
  });
}

async function logoutAccount(account: AgyAccountView): Promise<void> {
  await perform(async () => {
    await props.api.post<AgyAccountView>(
      `/api/runtimes/agy/accounts/${encodeURIComponent(account.id)}/logout`,
      {},
    );
    await load();
    emit("changed");
    notice.value = `Signed out "${accountDisplayName(account)}".`;
  });
}

async function confirmDeleteAccount(): Promise<void> {
  const target = deleteTarget.value;
  if (!target) return;
  await perform(async () => {
    await props.api.delete(`/api/runtimes/agy/accounts/${encodeURIComponent(target.id)}`);
    deleteTarget.value = null;
    clearCopiedState(target.id);
    await load();
    emit("changed");
    notice.value = `Deleted "${accountDisplayName(target)}".`;
  });
}

onMounted(() => perform(load));
onBeforeUnmount(() => {
  clearCopiedState();
  accountForm.apiKey = "";
});
</script>

<template>
  <div data-testid="settings-runtimes-panel">
    <p v-if="error && !accountDialog && !deleteTarget" class="settingsFeedback" role="alert">{{ error }}</p>
    <p v-if="notice" class="settingsFeedback" role="status">{{ notice }}</p>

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

    <article class="settingsBlock" data-testid="agy-accounts-block">
      <div class="agySectionHeader">
        <h2 class="settingsBlockTitle">Antigravity accounts</h2>
        <button
          type="button"
          class="agyActionBtn agyHeaderActionBtn"
          data-testid="agy-usage-query-active"
          :disabled="busy || accounts.length === 0"
          @click="queryActiveUsage"
        >
          {{ usageQueryingTarget !== null ? "Querying…" : "Query usage" }}
        </button>
      </div>
      <div class="settingsList">
        <div
          v-for="account in accounts"
          :key="account.id"
          class="agyAccountCard"
          :data-testid="`agy-account-row-${account.id}`"
        >
          <div
            v-if="activeLogins[account.id]"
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
                  <span
                    v-if="account.isDefault || isActiveAgyAccount(account)"
                    class="agyAccountInlineBadges"
                  >
                    <small
                      v-if="account.isDefault"
                      class="defaultBadge"
                      :data-testid="`agy-account-default-${account.id}`"
                    >Default</small>
                    <small
                      v-if="isActiveAgyAccount(account)"
                      class="activeBadge"
                      :data-testid="`agy-account-active-${account.id}`"
                    >Active</small>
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
              v-model="activeLogins[account.id].code"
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
                :href="activeLogins[account.id].authorizationUrl"
                target="_blank"
                rel="noopener noreferrer"
                class="agyLoginActionRow"
                :data-testid="`agy-login-link-${account.id}`"
                @click="openSignInLink($event, activeLogins[account.id].authorizationUrl)"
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
                @click="copySignInLink(account.id)"
              >
                <svg class="agyLoginRowIcon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <rect x="9" y="9" width="11" height="11" rx="2" />
                  <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
                </svg>
                <span>{{ copiedAccountId === account.id ? "Copied" : "Copy sign-in link" }}</span>
              </button>
            </div>
          </div>

          <template v-else>
            <div class="settingsRow agyAccountHeader">
              <div class="agyAccountTopRow">
                <div class="agyAccountIdentity">
                  <span class="agyAccountTitle" :title="accountDisplayName(account)">
                    <span
                      v-if="account.ready && account.accountEmail"
                      class="agyAccountEmail"
                      :data-testid="`agy-account-email-${account.id}`"
                    >{{ account.accountEmail }}</span>
                    <span v-else class="agyAccountName">{{ accountDisplayName(account) }}</span>
                  </span>
                  <span
                    v-if="account.isDefault || isActiveAgyAccount(account)"
                    class="agyAccountInlineBadges"
                  >
                    <small
                      v-if="account.isDefault"
                      class="defaultBadge"
                      :data-testid="`agy-account-default-${account.id}`"
                    >Default</small>
                    <small
                      v-if="isActiveAgyAccount(account)"
                      class="activeBadge"
                      :data-testid="`agy-account-active-${account.id}`"
                    >Active</small>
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
                    @click="openAccountActions(account)"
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
                <span v-else class="runtimeBadge agyAccountStatus" :class="{ ready: account.ready }">{{ statusLabel(account) }}</span>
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
                  <small v-if="group.description" class="agyUsageGroupDesc">{{ group.description }}</small>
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
                    <small v-if="bucket.resetTime" class="agyUsageResetTime">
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

        <button
          type="button"
          class="settingsRow tinted"
          data-testid="agy-account-add"
          :disabled="busy"
          @click="openCreateAccount"
        >
          <span aria-hidden="true">＋</span>Add Antigravity account
        </button>
      </div>
      <p class="settingsNote" data-testid="agy-accounts-note">
        The default account syncs OAuth credentials with the host CLI and handles legacy Antigravity routing. 5h and weekly quota is supported for OAuth accounts.
      </p>
    </article>

    <SettingsSheet
      v-if="accountActionsTarget"
      :title="accountDisplayName(accountActionsTarget)"
      test-id="agy-account-actions-sheet"
      @close="closeAccountActions"
    >
      <p class="settingsNote agySheetMeta" data-testid="agy-account-actions-meta">
        {{ accountSheetMeta(accountActionsTarget) }}
      </p>
      <div class="settingsBlock settingsList">
        <button
          v-if="!accountActionsTarget.isDefault"
          type="button"
          class="settingsRow tinted"
          :data-testid="`agy-set-default-${accountActionsTarget.id}`"
          :disabled="busy"
          @click="runAccountAction(accountActionsTarget, setDefaultAccount)"
        >
          Set as default
        </button>
        <button
          type="button"
          class="settingsRow tinted"
          :data-testid="`agy-usage-query-${accountActionsTarget.id}`"
          :disabled="busy || !isUsageQuotaSupported(accountActionsTarget) || accountActionsTarget.status === 'binary_not_found'"
          :title="isUsageQuotaSupported(accountActionsTarget) ? 'Query official agy /usage 5h and weekly remaining quota' : usageQuotaUnsupportedReason(accountActionsTarget)"
          @click="runAccountAction(accountActionsTarget, queryAccountUsage)"
        >
          Query usage
        </button>
        <button
          type="button"
          class="settingsRow tinted"
          :data-testid="`agy-refresh-${accountActionsTarget.id}`"
          :disabled="busy"
          @click="runAccountAction(accountActionsTarget, refreshAccount)"
        >
          Refresh models
        </button>
        <button
          v-if="isOAuthAccount(accountActionsTarget)"
          type="button"
          class="settingsRow tinted"
          :data-testid="hasInlineSignIn(accountActionsTarget) ? `agy-sheet-login-start-${accountActionsTarget.id}` : `agy-login-start-${accountActionsTarget.id}`"
          :disabled="busy || accountActionsTarget.status === 'binary_not_found'"
          @click="runAccountAction(accountActionsTarget, startLogin)"
        >
          {{ accountActionsTarget.ready ? "Re-authenticate" : "Sign in" }}
        </button>
        <button
          v-if="accountActionsTarget.ready && isOAuthAccount(accountActionsTarget)"
          type="button"
          class="settingsRow"
          :data-testid="`agy-logout-${accountActionsTarget.id}`"
          :disabled="busy"
          @click="runAccountAction(accountActionsTarget, logoutAccount)"
        >
          Sign out
        </button>
      </div>
      <p
        v-if="!isUsageQuotaSupported(accountActionsTarget)"
        class="settingsNote"
        :title="usageQuotaUnsupportedReason(accountActionsTarget)"
        :data-testid="`agy-usage-unsupported-${accountActionsTarget.id}`"
      >
        {{ usageQuotaUnsupportedShortNote(accountActionsTarget) }}
      </p>
      <div class="settingsBlock settingsList">
        <button
          type="button"
          class="settingsRow destructive"
          :data-testid="`agy-delete-${accountActionsTarget.id}`"
          :disabled="busy"
          @click="requestDeleteAccount(accountActionsTarget)"
        >
          Delete account
        </button>
      </div>
    </SettingsSheet>

    <SettingsSheet
      v-if="accountDialog"
      title="Add Antigravity account"
      action-label="Add"
      action-test-id="agy-account-save"
      test-id="agy-account-dialog"
      :busy="busy"
      @close="closeCreateAccount"
      @submit="saveAccount"
    >
      <form ref="accountEditor" data-testid="agy-account-form" @submit.prevent="saveAccount">
        <p v-if="error" class="settingsFeedback" role="alert">{{ error }}</p>
        <fieldset :disabled="busy">
          <div class="settingsBlock settingsList">
            <label class="settingsField">
              <span>Authentication method</span>
              <select v-model="accountForm.authMethod" data-testid="agy-account-auth-method">
                <option value="oauth-personal">Google OAuth (Personal)</option>
                <option value="oauth-business">Gemini Enterprise (GCP OAuth)</option>
                <option value="gemini-api-key">Gemini API Key</option>
                <option value="agent-platform">Agent Platform</option>
              </select>
            </label>
            <label v-if="needsApiKey" class="settingsField">
              <span>API Key</span>
              <input
                v-model="accountForm.apiKey"
                type="password"
                autocomplete="new-password"
                autocapitalize="none"
                spellcheck="false"
                :required="accountForm.authMethod === 'gemini-api-key'"
                data-testid="agy-account-api-key"
                placeholder="Enter Gemini API key"
              />
            </label>
            <label v-if="needsGcp" class="settingsField">
              <span>GCP Project</span>
              <input
                v-model="accountForm.gcpProject"
                type="text"
                autocapitalize="none"
                spellcheck="false"
                :required="accountForm.authMethod === 'oauth-business'"
                data-testid="agy-account-gcp-project"
                placeholder="my-gcp-project"
              />
            </label>
            <label v-if="needsGcp" class="settingsField">
              <span>GCP Location</span>
              <input
                v-model="accountForm.gcpLocation"
                type="text"
                autocapitalize="none"
                spellcheck="false"
                :required="accountForm.authMethod === 'oauth-business'"
                data-testid="agy-account-gcp-location"
                placeholder="us-central1"
              />
            </label>
          </div>
          <p class="settingsNote">
            <template v-if="accountForm.authMethod === 'oauth-personal' || accountForm.authMethod === 'oauth-business'">
              After adding, sign in with Google to bind your account email automatically.
            </template>
            <template v-else>
              API keys are encrypted on the server and never written to browser storage or plaintext profile files.
            </template>
          </p>
        </fieldset>
      </form>
    </SettingsSheet>

    <SettingsSheet
      v-if="deleteTarget"
      title="Delete account?"
      action-label="Delete"
      destructive
      :busy="busy"
      test-id="agy-account-delete-confirm"
      @close="deleteTarget = null; error = ''"
      @submit="confirmDeleteAccount"
    >
      <div class="settingsBlock">
        <p>Delete {{ accountDisplayName(deleteTarget) }}?</p>
        <p class="settingsNote">
          <template v-if="deleteTarget.isDefault">
            This removes the isolated Antigravity profile directory and stored credentials on the server. Because this is the current default account, another saved account will be promoted to default automatically if one exists.
          </template>
          <template v-else>
            This removes the isolated Antigravity profile directory and stored credentials on the server.
          </template>
        </p>
        <p v-if="error" class="settingsFeedback" role="alert">{{ error }}</p>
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
  color: #248a3d;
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
  background: rgba(0, 122, 255, 0.12);
  color: var(--settings-tint);
}
.defaultBadge {
  display: inline-flex;
  align-items: center;
  padding: 2px 7px;
  border-radius: 6px;
  font-size: 11px;
  line-height: 1.3;
  white-space: nowrap;
  font-weight: 600;
  background: rgba(15, 23, 42, 0.08);
  color: var(--settings-secondary);
}
.activeBadge {
  display: inline-flex;
  align-items: center;
  padding: 2px 7px;
  border-radius: 6px;
  font-size: 11px;
  line-height: 1.3;
  white-space: nowrap;
  font-weight: 600;
  background: rgba(36, 138, 61, 0.14);
  color: #248a3d;
}
.agySectionHeader {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 6px;
}
.agySectionHeader .settingsBlockTitle {
  margin: 0;
}
.agyActionBtn.agyHeaderActionBtn {
  min-height: 28px;
  padding: 4px 10px;
  font-size: 12px;
  white-space: nowrap;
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
.agyUsageGroupDesc {
  font-size: 11px;
  color: var(--settings-secondary);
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
  color: #248a3d;
}
.agyUsagePercent.medium {
  color: #b25000;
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
.agyAccountInlineBadges {
  display: inline-flex;
  flex-wrap: nowrap;
  align-items: center;
  gap: 6px;
  flex: 0 0 auto;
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
.agyAccountCard + .agyAccountCard,
.agyAccountCard + .settingsRow {
  border-top: 0.5px solid var(--settings-separator);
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
  color: #8e8e93;
}
.agyCodeInput:focus {
  outline: none;
  border-color: var(--settings-tint);
  background: var(--settings-surface);
  box-shadow: 0 0 0 2px rgba(0, 122, 255, 0.14);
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
  .agyLoginBox {
    padding: 12px 12px 6px;
  }
  .agyUsageQuotaBox {
    margin: 0 12px 12px;
  }
}
</style>
