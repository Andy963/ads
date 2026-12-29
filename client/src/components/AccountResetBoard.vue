<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from "vue";
import type { ApiClient } from "../api/client";
import type { AccountResetListResponse, AccountResetRecord } from "../api/types";
import {
  ACCOUNT_RESET_PROVIDERS,
  FIVE_HOURS_MS,
  SEVEN_DAYS_MS,
  type AccountResetWindowState,
  type EvaluatedAccountReset,
  formatCountdown,
  formatResetLocalTime,
  parseDateTimeLocalInput,
  parseRelativeDurationMs,
  projectDurationToMinuteCeil,
  providerDisplayLabel,
  recordMatchesActiveAgyEmail,
  sortAccountResetItems,
  summarizeAccountResetBoard,
  toDateTimeLocalInput,
} from "../lib/accountResetBoard";
import SettingsSheet from "./SettingsSheet.vue";

const props = withDefaults(
  defineProps<{
    api: ApiClient;
    activeAgyEmail?: string | null;
    refreshTrigger?: number;
  }>(),
  {
    activeAgyEmail: null,
    refreshTrigger: 0,
  },
);

const records = ref<AccountResetRecord[]>([]);
const loadedOnce = ref(false);
const busy = ref(false);
const errorMessage = ref("");
const noticeMessage = ref("");
const nowMs = ref(Date.now());
let tickTimer: ReturnType<typeof setInterval> | null = null;
let stateVersion = 0;

const editorOpen = ref(false);
const editingId = ref<string | null>(null);
const editorError = ref("");
const form = reactive({
  name: "",
  provider: "agy",
  accountEmail: "",
  note: "",
  fiveHourExhausted: false,
  fiveHourLocal: "",
  fiveHourDuration: "",
  weeklyExhausted: false,
  weeklyLocal: "",
  weeklyDuration: "",
});
const editorBaseline = ref("");
const initialWindowSnapshot = ref<{
  fiveHourExhausted: boolean;
  fiveHourLocal: string;
  weeklyExhausted: boolean;
  weeklyLocal: string;
} | null>(null);
const fiveHourTouched = ref(false);
const weeklyTouched = ref(false);

const providerOptions = computed(() => {
  const current = form.provider.trim().toLowerCase();
  if (!current || ACCOUNT_RESET_PROVIDERS.some((item) => item.id === current)) {
    return ACCOUNT_RESET_PROVIDERS;
  }
  return [
    ...ACCOUNT_RESET_PROVIDERS,
    { id: current, label: providerDisplayLabel(current) },
  ];
});

function snapshotEditorState(): string {
  return JSON.stringify({
    name: form.name,
    provider: form.provider,
    accountEmail: form.accountEmail,
    note: form.note,
    fiveHourExhausted: form.fiveHourExhausted,
    fiveHourLocal: form.fiveHourLocal,
    fiveHourDuration: form.fiveHourDuration,
    weeklyExhausted: form.weeklyExhausted,
    weeklyLocal: form.weeklyLocal,
    weeklyDuration: form.weeklyDuration,
  });
}

const editorDirty = computed(() => editorOpen.value && snapshotEditorState() !== editorBaseline.value);

const sortedItems = computed<EvaluatedAccountReset[]>(() =>
  sortAccountResetItems(records.value, nowMs.value, props.activeAgyEmail),
);

const boardSummary = computed(() => summarizeAccountResetBoard(sortedItems.value, nowMs.value));

const hasActiveFutureReset = computed(() =>
  sortedItems.value.some(
    (item) =>
      (item.fiveHour.resetAt !== null && item.fiveHour.resetAt > nowMs.value) ||
      (item.weekly.resetAt !== null && item.weekly.resetAt > nowMs.value) ||
      item.agyGroups.some((group) =>
        group.buckets.some((bucket) => bucket.resetTimeMs !== null && !bucket.resetElapsed),
      ),
  ),
);

function stopTickTimer(): void {
  if (tickTimer !== null) {
    clearInterval(tickTimer);
    tickTimer = null;
  }
}

const summaryLabel = computed(() => {
  const s = boardSummary.value;
  if (s.total === 0) return "";
  const parts = [`${s.readyCount}/${s.total} ready`];
  if (s.nextRecoveryAt !== null) {
    parts.push(`Next ${formatResetLocalTime(s.nextRecoveryAt, nowMs.value)}`);
  }
  return parts.join(" · ");
});

const untrackedActiveAgyEmail = computed(() => {
  const email = String(props.activeAgyEmail ?? "").trim();
  if (!email) return "";
  const alreadyTracked = records.value.some((record) =>
    recordMatchesActiveAgyEmail(record, email),
  );
  return alreadyTracked ? "" : email;
});

function extractRecords(raw: unknown): AccountResetRecord[] {
  if (Array.isArray(raw)) {
    return raw.filter((item): item is AccountResetRecord => Boolean(item && typeof item === "object"));
  }
  if (raw && typeof raw === "object" && Array.isArray((raw as AccountResetListResponse).records)) {
    return (raw as AccountResetListResponse).records;
  }
  return [];
}

async function loadRecords(silent = false): Promise<void> {
  const requestVersion = ++stateVersion;
  try {
    const res = await props.api.get<AccountResetListResponse | AccountResetRecord[]>(
      "/api/account-resets",
    );
    if (requestVersion !== stateVersion) return;
    records.value = extractRecords(res);
    loadedOnce.value = true;
    nowMs.value = Date.now();
  } catch (err) {
    if (requestVersion !== stateVersion) return;
    loadedOnce.value = true;
    if (!silent) {
      errorMessage.value = err instanceof Error ? err.message : "Failed to load account reset board.";
    }
  }
}

function clearFeedback(): void {
  errorMessage.value = "";
  noticeMessage.value = "";
}

function openCreateEditor(prefillEmail = ""): void {
  clearFeedback();
  editorError.value = "";
  editingId.value = null;
  form.name = prefillEmail;
  form.provider = "agy";
  form.accountEmail = prefillEmail;
  form.note = "";
  form.fiveHourExhausted = false;
  form.fiveHourLocal = "";
  form.fiveHourDuration = "";
  form.weeklyExhausted = false;
  form.weeklyLocal = "";
  form.weeklyDuration = "";
  initialWindowSnapshot.value = null;
  fiveHourTouched.value = false;
  weeklyTouched.value = false;
  editorOpen.value = true;
  editorBaseline.value = snapshotEditorState();
}

function openEditEditor(record: AccountResetRecord): void {
  clearFeedback();
  editorError.value = "";
  editingId.value = record.id;
  form.name = record.name;
  form.provider = record.provider || "agy";
  form.accountEmail = record.accountEmail || "";
  form.note = record.note || "";
  form.fiveHourExhausted = record.fiveHourExhausted;
  form.fiveHourLocal = toDateTimeLocalInput(record.fiveHourResetAt);
  form.fiveHourDuration = "";
  form.weeklyExhausted = record.weeklyExhausted;
  form.weeklyLocal = toDateTimeLocalInput(record.weeklyResetAt);
  form.weeklyDuration = "";
  initialWindowSnapshot.value = {
    fiveHourExhausted: form.fiveHourExhausted,
    fiveHourLocal: form.fiveHourLocal,
    weeklyExhausted: form.weeklyExhausted,
    weeklyLocal: form.weeklyLocal,
  };
  fiveHourTouched.value = false;
  weeklyTouched.value = false;
  editorOpen.value = true;
  editorBaseline.value = snapshotEditorState();
}

function closeEditor(): void {
  editorOpen.value = false;
  editorError.value = "";
}

function applyCurrentAgyPrefill(): void {
  const email = untrackedActiveAgyEmail.value || String(props.activeAgyEmail ?? "").trim();
  if (!email) return;
  form.provider = "agy";
  if (!form.name.trim()) {
    form.name = email;
  }
  form.accountEmail = email;
}

function setEditorPreset(window: "5h" | "weekly", deltaMs: number | null): void {
  editorError.value = "";
  const now = Date.now();
  if (window === "5h") {
    fiveHourTouched.value = true;
    form.fiveHourDuration = "";
    if (deltaMs === null) {
      form.fiveHourLocal = "";
      form.fiveHourExhausted = false;
    } else {
      form.fiveHourLocal = toDateTimeLocalInput(projectDurationToMinuteCeil(now, deltaMs));
      form.fiveHourExhausted = true;
    }
  } else {
    weeklyTouched.value = true;
    form.weeklyDuration = "";
    if (deltaMs === null) {
      form.weeklyLocal = "";
      form.weeklyExhausted = false;
    } else {
      form.weeklyLocal = toDateTimeLocalInput(projectDurationToMinuteCeil(now, deltaMs));
      form.weeklyExhausted = true;
    }
  }
}

function applyDurationField(window: "5h" | "weekly"): boolean {
  const raw = window === "5h" ? form.fiveHourDuration : form.weeklyDuration;
  if (!raw.trim()) return true;
  const durationMs = parseRelativeDurationMs(raw);
  if (durationMs === null) {
    editorError.value = `Invalid ${window === "5h" ? "5h" : "weekly"} duration. Use formats like 2h30m, 45m, or 3d 4h.`;
    return false;
  }
  const target = projectDurationToMinuteCeil(Date.now(), durationMs);
  if (window === "5h") {
    fiveHourTouched.value = true;
    form.fiveHourLocal = toDateTimeLocalInput(target);
    form.fiveHourExhausted = true;
    form.fiveHourDuration = "";
  } else {
    weeklyTouched.value = true;
    form.weeklyLocal = toDateTimeLocalInput(target);
    form.weeklyExhausted = true;
    form.weeklyDuration = "";
  }
  editorError.value = "";
  return true;
}

async function saveEditor(): Promise<void> {
  if (busy.value) return;
  editorError.value = "";

  const name = form.name.trim();
  if (!name) {
    editorError.value = "Account name is required.";
    return;
  }
  if (!applyDurationField("5h") || !applyDurationField("weekly")) {
    return;
  }

  const isEditing = Boolean(editingId.value);
  const initialWindows = initialWindowSnapshot.value;
  const fiveHourTimeChanged =
    !isEditing ||
    !initialWindows ||
    fiveHourTouched.value ||
    form.fiveHourLocal !== initialWindows.fiveHourLocal;
  const fiveHourExhaustedChanged =
    !isEditing ||
    !initialWindows ||
    fiveHourTouched.value ||
    form.fiveHourExhausted !== initialWindows.fiveHourExhausted;
  const weeklyTimeChanged =
    !isEditing ||
    !initialWindows ||
    weeklyTouched.value ||
    form.weeklyLocal !== initialWindows.weeklyLocal;
  const weeklyExhaustedChanged =
    !isEditing ||
    !initialWindows ||
    weeklyTouched.value ||
    form.weeklyExhausted !== initialWindows.weeklyExhausted;

  let fiveHourResetAt: number | null = null;
  if (fiveHourTimeChanged && form.fiveHourLocal.trim()) {
    fiveHourResetAt = parseDateTimeLocalInput(form.fiveHourLocal);
    if (fiveHourResetAt === null) {
      editorError.value = "Invalid 5h reset date/time.";
      return;
    }
  }

  let weeklyResetAt: number | null = null;
  if (weeklyTimeChanged && form.weeklyLocal.trim()) {
    weeklyResetAt = parseDateTimeLocalInput(form.weeklyLocal);
    if (weeklyResetAt === null) {
      editorError.value = "Invalid weekly reset date/time.";
      return;
    }
  }

  const payload: Record<string, unknown> = {
    name,
    provider: form.provider.trim() || "agy",
    accountEmail: form.accountEmail.trim(),
    note: form.note.trim(),
  };
  if (fiveHourTimeChanged) payload.fiveHourResetAt = fiveHourResetAt;
  if (fiveHourExhaustedChanged) payload.fiveHourExhausted = form.fiveHourExhausted;
  if (weeklyTimeChanged) payload.weeklyResetAt = weeklyResetAt;
  if (weeklyExhaustedChanged) payload.weeklyExhausted = form.weeklyExhausted;

  busy.value = true;
  clearFeedback();
  stateVersion += 1;
  try {
    if (editingId.value) {
      const updated = await props.api.patch<AccountResetRecord>(
        `/api/account-resets/${encodeURIComponent(editingId.value)}`,
        payload,
      );
      stateVersion += 1;
      records.value = records.value.map((item) => (item.id === updated.id ? updated : item));
      noticeMessage.value = `Updated "${updated.name}".`;
    } else {
      const created = await props.api.post<AccountResetRecord>("/api/account-resets", payload);
      stateVersion += 1;
      records.value = [created, ...records.value];
      noticeMessage.value = `Added "${created.name}".`;
    }
    nowMs.value = Date.now();
    editorOpen.value = false;
  } catch (err) {
    editorError.value = err instanceof Error ? err.message : "Failed to save account record.";
  } finally {
    busy.value = false;
  }
}

async function deleteEditingRecord(): Promise<void> {
  const id = editingId.value;
  if (!id || busy.value) return;
  busy.value = true;
  editorError.value = "";
  clearFeedback();
  stateVersion += 1;
  try {
    await props.api.delete(`/api/account-resets/${encodeURIComponent(id)}`);
    stateVersion += 1;
    const removed = records.value.find((item) => item.id === id);
    records.value = records.value.filter((item) => item.id !== id);
    editorOpen.value = false;
    noticeMessage.value = removed ? `Removed "${removed.name}".` : "Account removed.";
  } catch (err) {
    editorError.value = err instanceof Error ? err.message : "Failed to delete account record.";
  } finally {
    busy.value = false;
  }
}

async function quickPatchRecord(
  record: AccountResetRecord,
  patch: Record<string, unknown>,
  successText: string,
): Promise<void> {
  if (busy.value) return;
  busy.value = true;
  clearFeedback();
  stateVersion += 1;
  try {
    const updated = await props.api.patch<AccountResetRecord>(
      `/api/account-resets/${encodeURIComponent(record.id)}`,
      patch,
    );
    stateVersion += 1;
    records.value = records.value.map((item) => (item.id === updated.id ? updated : item));
    nowMs.value = Date.now();
    noticeMessage.value = successText;
  } catch (err) {
    errorMessage.value = err instanceof Error ? err.message : "Failed to update account reset time.";
  } finally {
    busy.value = false;
  }
}

function quickMarkFiveHourExhausted(record: AccountResetRecord): void {
  const target = Date.now() + FIVE_HOURS_MS;
  void quickPatchRecord(
    record,
    { fiveHourResetAt: target, fiveHourExhausted: true },
    `Set 5h cooldown (+5h) for "${record.name}".`,
  );
}

function quickMarkWeeklyExhausted(record: AccountResetRecord): void {
  const target = Date.now() + SEVEN_DAYS_MS;
  void quickPatchRecord(
    record,
    { weeklyResetAt: target, weeklyExhausted: true },
    `Set weekly cooldown (+7d) for "${record.name}".`,
  );
}

function quickMarkReady(record: AccountResetRecord): void {
  void quickPatchRecord(
    record,
    {
      fiveHourResetAt: null,
      fiveHourExhausted: false,
      weeklyResetAt: null,
      weeklyExhausted: false,
    },
    `Marked "${record.name}" ready.`,
  );
}

function overallBadgeText(item: EvaluatedAccountReset): string {
  if (item.overall === "weekly_cooling") {
    if (item.weekly.remainingMs !== null) {
      return `Weekly · ${formatCountdown(item.weekly.remainingMs)}`;
    }
    return "Weekly cooling";
  }
  if (item.overall === "five_hour_cooling") {
    if (item.fiveHour.remainingMs !== null) {
      return `5h · ${formatCountdown(item.fiveHour.remainingMs)}`;
    }
    return "5h cooling";
  }
  if (item.overall === "reset_ready") {
    return "Reset · Ready";
  }
  return "Ready";
}

function overallToneClass(item: EvaluatedAccountReset): string {
  if (item.overall === "weekly_cooling") return "weekly";
  if (item.overall === "five_hour_cooling") return "cooling";
  return "ready";
}

function windowDetailText(windowState: AccountResetWindowState): string {
  if (windowState.kind === "cooling") {
    if (windowState.resetAt !== null && windowState.remainingMs !== null) {
      return `Resets ${formatResetLocalTime(windowState.resetAt, nowMs.value)} (${formatCountdown(windowState.remainingMs)})`;
    }
    return "Exhausted · reset time not set";
  }
  if (windowState.kind === "reset_elapsed") {
    if (windowState.resetAt !== null) {
      return `Reset elapsed (${formatResetLocalTime(windowState.resetAt, nowMs.value)})`;
    }
    return "Reset elapsed";
  }
  if (windowState.kind === "tracking" && windowState.resetAt !== null) {
    return `Refreshes ${formatResetLocalTime(windowState.resetAt, nowMs.value)}`;
  }
  return "Not set";
}

function shouldShowEmailSubtitle(record: AccountResetRecord): boolean {
  const email = record.accountEmail.trim();
  if (!email) return false;
  return email.toLowerCase() !== record.name.trim().toLowerCase();
}

function showMarkReadyAction(item: EvaluatedAccountReset): boolean {
  return (
    item.record.fiveHourExhausted ||
    item.record.weeklyExhausted ||
    item.record.fiveHourResetAt !== null ||
    item.record.weeklyResetAt !== null
  );
}

watch(
  () => props.refreshTrigger,
  (next, prev) => {
    if (next !== prev) {
      void loadRecords(true);
    }
  },
);

watch(
  hasActiveFutureReset,
  (active) => {
    stopTickTimer();
    if (!active) return;
    tickTimer = setInterval(() => {
      nowMs.value = Date.now();
    }, 30_000);
  },
  { immediate: true },
);

onMounted(() => {
  void loadRecords(true);
});

onBeforeUnmount(() => {
  stopTickTimer();
});
</script>

<template>
  <article class="settingsBlock" data-testid="account-reset-board">
    <div class="resetBoardHeader">
      <div class="resetBoardTitleGroup">
        <h2 class="settingsBlockTitle resetBoardTitle">Account reset board</h2>
        <small v-if="summaryLabel" class="resetBoardSummary" data-testid="account-reset-summary">
          {{ summaryLabel }}
        </small>
      </div>
      <button
        type="button"
        class="resetBoardAddBtn"
        data-testid="account-reset-add"
        :disabled="busy"
        @click="openCreateEditor()"
      >
        + Add
      </button>
    </div>

    <div class="settingsList">
      <div v-if="loadedOnce && sortedItems.length === 0" class="resetBoardEmpty" data-testid="account-reset-empty">
        <p class="resetBoardEmptyText">
          Track 5h and weekly reset times across your accounts without switching sessions.
        </p>
        <div class="resetBoardEmptyActions">
          <button
            type="button"
            class="resetQuickPill primary"
            data-testid="account-reset-empty-add"
            :disabled="busy"
            @click="openCreateEditor()"
          >
            Add account
          </button>
          <button
            v-if="untrackedActiveAgyEmail"
            type="button"
            class="resetQuickPill"
            data-testid="account-reset-track-current-agy"
            :disabled="busy"
            @click="openCreateEditor(untrackedActiveAgyEmail)"
          >
            Track {{ untrackedActiveAgyEmail }}
          </button>
        </div>
      </div>

      <div
        v-for="item in sortedItems"
        :key="item.record.id"
        class="resetAccountCard"
        :data-testid="`account-reset-card-${item.record.id}`"
        :data-reset-status="item.overall"
      >
        <div class="resetCardTop">
          <div class="resetCardIdentity">
            <span class="resetCardName" :title="item.record.name">{{ item.record.name }}</span>
            <span class="resetProviderBadge">{{ providerDisplayLabel(item.record.provider) }}</span>
            <span
              v-if="item.isActiveAgy"
              class="resetActiveBadge"
              :data-testid="`account-reset-current-${item.record.id}`"
            >
              Current
            </span>
          </div>
          <span
            class="resetStatusBadge"
            :class="overallToneClass(item)"
            :data-testid="`account-reset-status-${item.record.id}`"
          >
            {{ overallBadgeText(item) }}
          </span>
        </div>

        <div
          v-if="shouldShowEmailSubtitle(item.record) || item.record.note || item.record.lastSyncedAt"
          class="resetCardMeta"
        >
          <span v-if="shouldShowEmailSubtitle(item.record)">{{ item.record.accountEmail }}</span>
          <span v-if="item.record.note">{{ item.record.note }}</span>
          <span v-if="item.record.lastSyncedAt">
            Synced {{ formatResetLocalTime(item.record.lastSyncedAt, nowMs) }}
          </span>
        </div>

        <div class="resetWindowGrid">
          <div class="resetWindowCell" :class="item.fiveHour.kind">
            <span class="resetWindowLabel">5h window</span>
            <span class="resetWindowValue" :data-testid="`account-reset-5h-${item.record.id}`">
              {{ windowDetailText(item.fiveHour) }}
            </span>
          </div>
          <div class="resetWindowCell" :class="item.weekly.kind">
            <span class="resetWindowLabel">Weekly window</span>
            <span class="resetWindowValue" :data-testid="`account-reset-weekly-${item.record.id}`">
              {{ windowDetailText(item.weekly) }}
            </span>
          </div>
        </div>

        <div
          v-if="item.agyGroups.length > 0"
          class="resetAgyGroups"
          :data-testid="`account-reset-agy-groups-${item.record.id}`"
        >
          <div v-for="group in item.agyGroups" :key="group.name" class="resetAgyGroupRow">
            <span class="resetAgyGroupName">{{ group.name }}</span>
            <span class="resetAgyGroupBuckets">
              <span
                v-for="bucket in group.buckets"
                :key="bucket.id"
                class="resetAgyBucketChip"
                :class="bucket.tone"
              >
                {{ bucket.window === "5h" ? "5h" : "W" }} {{ bucket.percent }}%
                <template v-if="bucket.resetElapsed">· reset</template>
                <template v-else-if="bucket.resetTimeMs !== null">
                  · {{ formatResetLocalTime(bucket.resetTimeMs, nowMs) }}
                </template>
              </span>
            </span>
          </div>
        </div>

        <div class="resetQuickActions">
          <button
            type="button"
            class="resetQuickPill"
            :data-testid="`account-reset-quick-5h-${item.record.id}`"
            :disabled="busy"
            @click="quickMarkFiveHourExhausted(item.record)"
          >
            5h +5h
          </button>
          <button
            type="button"
            class="resetQuickPill"
            :data-testid="`account-reset-quick-weekly-${item.record.id}`"
            :disabled="busy"
            @click="quickMarkWeeklyExhausted(item.record)"
          >
            Weekly +7d
          </button>
          <button
            v-if="showMarkReadyAction(item)"
            type="button"
            class="resetQuickPill ready"
            :data-testid="`account-reset-quick-ready-${item.record.id}`"
            :disabled="busy"
            @click="quickMarkReady(item.record)"
          >
            Mark ready
          </button>
          <button
            type="button"
            class="resetQuickPill edit"
            :data-testid="`account-reset-edit-${item.record.id}`"
            :disabled="busy"
            @click="openEditEditor(item.record)"
          >
            Edit
          </button>
        </div>
      </div>
    </div>

    <p v-if="errorMessage" class="settingsFeedback resetBoardFeedback" role="alert" data-testid="account-reset-feedback">
      {{ errorMessage }}
    </p>
    <p v-else-if="noticeMessage" class="settingsFeedback resetBoardFeedback" role="status" data-testid="account-reset-feedback">
      {{ noticeMessage }}
    </p>
    <p class="settingsNote">
      Read-only tracking board. Matching Antigravity accounts update automatically when quota is refreshed.
    </p>

    <SettingsSheet
      v-if="editorOpen"
      :title="editingId ? 'Edit account reset' : 'Add account reset'"
      action-label="Save"
      :busy="busy"
      :dirty="editorDirty"
      test-id="account-reset-editor-sheet"
      action-test-id="account-reset-editor-save"
      @close="closeEditor"
      @submit="saveEditor"
    >
      <p v-if="editorError" class="settingsFeedback" role="alert" data-testid="account-reset-editor-error">
        {{ editorError }}
      </p>

      <div class="settingsBlock">
        <div class="settingsList">
          <label class="settingsField">
            <span>Provider</span>
            <select v-model="form.provider" data-testid="account-reset-field-provider">
              <option v-for="item in providerOptions" :key="item.id" :value="item.id">
                {{ item.label }}
              </option>
            </select>
          </label>
          <label class="settingsField">
            <span>Account name</span>
            <input
              v-model="form.name"
              type="text"
              autocomplete="off"
              placeholder="e.g. Main AGY or alice@gmail.com"
              data-testid="account-reset-field-name"
            />
          </label>
          <label class="settingsField">
            <span>Match email (optional)</span>
            <input
              v-model="form.accountEmail"
              type="email"
              autocomplete="off"
              autocapitalize="none"
              spellcheck="false"
              placeholder="alice@gmail.com (for AGY auto-refresh)"
              data-testid="account-reset-field-email"
            />
          </label>
          <label class="settingsField">
            <span>Note (optional)</span>
            <input
              v-model="form.note"
              type="text"
              autocomplete="off"
              placeholder="e.g. Pro, Claude quota"
              data-testid="account-reset-field-note"
            />
          </label>
        </div>
        <div v-if="!editingId && untrackedActiveAgyEmail" class="resetEditorHintRow">
          <button
            type="button"
            class="resetQuickPill"
            data-testid="account-reset-prefill-agy"
            @click="applyCurrentAgyPrefill"
          >
            Fill current AGY ({{ untrackedActiveAgyEmail }})
          </button>
        </div>
      </div>

      <div class="settingsBlock">
        <h3 class="settingsBlockTitle">5-hour window</h3>
        <div class="settingsList">
          <div class="settingsRow">
            <span class="settingsRowContent">5h exhausted / cooling</span>
            <input
              v-model="form.fiveHourExhausted"
              type="checkbox"
              class="settingsSwitch"
              data-testid="account-reset-field-5h-exhausted"
            />
          </div>
          <div class="settingsField">
            <span>Quick set or remaining duration (e.g. 2h30m)</span>
            <div class="resetDurationRow">
              <input
                v-model="form.fiveHourDuration"
                type="text"
                autocomplete="off"
                placeholder="2h30m"
                data-testid="account-reset-field-5h-duration"
                @keydown.enter.prevent="applyDurationField('5h')"
              />
              <button
                type="button"
                class="resetQuickPill"
                data-testid="account-reset-apply-5h-duration"
                @click="applyDurationField('5h')"
              >
                Apply
              </button>
              <button
                type="button"
                class="resetQuickPill"
                data-testid="account-reset-preset-5h"
                @click="setEditorPreset('5h', FIVE_HOURS_MS)"
              >
                +5h
              </button>
              <button
                type="button"
                class="resetQuickPill"
                data-testid="account-reset-clear-5h"
                @click="setEditorPreset('5h', null)"
              >
                Clear
              </button>
            </div>
          </div>
          <label class="settingsField">
            <span>Reset time (local)</span>
            <input
              v-model="form.fiveHourLocal"
              type="datetime-local"
              data-testid="account-reset-field-5h-time"
            />
          </label>
        </div>
      </div>

      <div class="settingsBlock">
        <h3 class="settingsBlockTitle">Weekly window</h3>
        <div class="settingsList">
          <div class="settingsRow">
            <span class="settingsRowContent">Weekly exhausted / cooling</span>
            <input
              v-model="form.weeklyExhausted"
              type="checkbox"
              class="settingsSwitch"
              data-testid="account-reset-field-weekly-exhausted"
            />
          </div>
          <div class="settingsField">
            <span>Quick set or remaining duration (e.g. 3d 4h)</span>
            <div class="resetDurationRow">
              <input
                v-model="form.weeklyDuration"
                type="text"
                autocomplete="off"
                placeholder="3d 4h"
                data-testid="account-reset-field-weekly-duration"
                @keydown.enter.prevent="applyDurationField('weekly')"
              />
              <button
                type="button"
                class="resetQuickPill"
                data-testid="account-reset-apply-weekly-duration"
                @click="applyDurationField('weekly')"
              >
                Apply
              </button>
              <button
                type="button"
                class="resetQuickPill"
                data-testid="account-reset-preset-weekly"
                @click="setEditorPreset('weekly', SEVEN_DAYS_MS)"
              >
                +7d
              </button>
              <button
                type="button"
                class="resetQuickPill"
                data-testid="account-reset-clear-weekly"
                @click="setEditorPreset('weekly', null)"
              >
                Clear
              </button>
            </div>
          </div>
          <label class="settingsField">
            <span>Reset time (local)</span>
            <input
              v-model="form.weeklyLocal"
              type="datetime-local"
              data-testid="account-reset-field-weekly-time"
            />
          </label>
        </div>
      </div>

      <div v-if="editingId" class="settingsBlock">
        <div class="settingsList">
          <button
            type="button"
            class="settingsRow destructive centered"
            data-testid="account-reset-editor-delete"
            :disabled="busy"
            @click="deleteEditingRecord"
          >
            Delete account
          </button>
        </div>
      </div>
    </SettingsSheet>
  </article>
</template>

<style scoped>
.resetBoardHeader {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  margin: 0 16px 7px;
}
.resetBoardTitleGroup {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 4px 10px;
  min-width: 0;
}
.resetBoardTitle {
  margin: 0;
}
.resetBoardSummary {
  font-size: 12px;
  color: var(--settings-secondary);
  font-variant-numeric: tabular-nums;
}
.resetBoardAddBtn {
  flex: 0 0 auto;
  min-height: 28px;
  padding: 4px 12px;
  border: 0;
  border-radius: 999px;
  background: var(--settings-tint);
  color: #ffffff;
  font-size: 12px;
  font-weight: 600;
  white-space: nowrap;
}
.resetBoardEmpty {
  padding: 14px 16px;
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.resetBoardEmptyText {
  margin: 0;
  font-size: 14px;
  line-height: 1.4;
  color: var(--settings-secondary);
}
.resetBoardEmptyActions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
}
.resetAccountCard {
  position: relative;
  padding: 12px 16px;
  display: flex;
  flex-direction: column;
  gap: 8px;
  background: var(--settings-surface);
}
.resetAccountCard + .resetAccountCard::before {
  content: "";
  position: absolute;
  height: 0.5px;
  background: var(--settings-separator);
  left: 16px;
  right: 0;
  top: 0;
}
.resetCardTop {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  min-width: 0;
}
.resetCardIdentity {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
  min-width: 0;
  flex: 1 1 auto;
}
.resetCardName {
  font-size: 15px;
  font-weight: 600;
  color: var(--settings-text);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 100%;
}
.resetProviderBadge,
.resetActiveBadge {
  display: inline-flex;
  align-items: center;
  padding: 2px 7px;
  border-radius: 6px;
  font-size: 11px;
  line-height: 1.3;
  font-weight: 600;
  white-space: nowrap;
}
.resetProviderBadge {
  background: rgba(128, 128, 128, 0.14);
  color: var(--settings-secondary);
}
.resetActiveBadge {
  background: var(--accent-soft);
  color: var(--settings-tint);
}
.resetStatusBadge {
  flex: 0 0 auto;
  padding: 3px 8px;
  border-radius: 999px;
  font-size: 11px;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}
.resetStatusBadge.ready {
  background: rgba(52, 199, 89, 0.14);
  color: var(--success-ios);
}
.resetStatusBadge.cooling {
  background: rgba(255, 159, 10, 0.16);
  color: var(--warning);
}
.resetStatusBadge.weekly {
  background: rgba(255, 59, 48, 0.14);
  color: var(--settings-danger);
}
.resetCardMeta {
  display: flex;
  flex-wrap: wrap;
  gap: 4px 10px;
  font-size: 12px;
  color: var(--settings-secondary);
}
.resetWindowGrid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(150px, 1fr));
  gap: 8px;
}
.resetWindowCell {
  padding: 8px 10px;
  border-radius: 8px;
  border: 0.5px solid var(--settings-separator);
  background: rgba(128, 128, 128, 0.04);
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.resetWindowCell.cooling {
  border-color: rgba(255, 159, 10, 0.45);
  background: rgba(255, 159, 10, 0.06);
}
.resetWindowCell.reset_elapsed {
  border-color: rgba(52, 199, 89, 0.4);
  background: rgba(52, 199, 89, 0.06);
}
.resetWindowLabel {
  font-size: 11px;
  color: var(--settings-secondary);
}
.resetWindowValue {
  font-size: 12px;
  font-weight: 500;
  font-variant-numeric: tabular-nums;
  color: var(--settings-text);
}
.resetAgyGroups {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 6px 8px;
  border-radius: 8px;
  background: rgba(128, 128, 128, 0.05);
}
.resetAgyGroupRow {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 4px 8px;
  font-size: 11px;
}
.resetAgyGroupName {
  color: var(--settings-secondary);
  font-weight: 500;
}
.resetAgyGroupBuckets {
  display: inline-flex;
  flex-wrap: wrap;
  gap: 6px;
}
.resetAgyBucketChip {
  font-variant-numeric: tabular-nums;
  font-weight: 600;
}
.resetAgyBucketChip.healthy {
  color: var(--success-ios);
}
.resetAgyBucketChip.medium {
  color: var(--warning);
}
.resetAgyBucketChip.low {
  color: var(--settings-danger);
}
.resetAgyBucketChip.stale {
  color: var(--settings-secondary);
}
.resetQuickActions {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  padding-top: 2px;
}
.resetQuickPill {
  min-height: 28px;
  padding: 4px 10px;
  border: 1px solid var(--settings-separator);
  border-radius: 999px;
  background: transparent;
  color: var(--settings-text);
  font-size: 12px;
  font-weight: 500;
  white-space: nowrap;
}
.resetQuickPill.primary {
  border-color: var(--settings-tint);
  background: var(--settings-tint);
  color: #ffffff;
}
.resetQuickPill.ready {
  border-color: rgba(52, 199, 89, 0.45);
  color: var(--success-ios);
}
.resetQuickPill.edit {
  margin-left: auto;
  color: var(--settings-tint);
}
.resetQuickPill:active:not(:disabled) {
  background: var(--hover-bg);
}
.resetDurationRow {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}
.resetDurationRow input {
  flex: 1 1 90px;
}
.resetEditorHintRow {
  margin: 8px 16px 0;
}
.resetBoardFeedback {
  margin: 10px 16px 0;
}
@media (max-width: 900px) {
  .resetBoardHeader {
    margin: 0 12px 7px;
  }
  .resetAccountCard {
    padding: 11px 12px;
  }
  .resetBoardEmpty {
    padding: 12px;
  }
  .resetBoardFeedback {
    margin: 10px 12px 0;
  }
}
</style>
