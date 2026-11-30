<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import type { ApiClient } from "../api/client";
import type {
  ModelConfig,
  RoleProfile,
  RuntimeAgentDescriptor,
  RuntimesSnapshot,
} from "../api/types";
import { supportsAgentModel } from "../lib/model_agent";
import HostDefaultIcon from "./HostDefaultIcon.vue";
import SettingsSheet from "./SettingsSheet.vue";
import "./modelSettings.css";

const EFFORT_ORDER = ["off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"] as const;

const props = defineProps<{ api: ApiClient }>();
const emit = defineEmits<{ (e: "changed"): void }>();

const profile = ref<RoleProfile | null>(null);
const models = ref<ModelConfig[]>([]);
const runtimes = ref<RuntimeAgentDescriptor[]>([]);
const defaultRuntimeId = ref("");
const busy = ref(false);
const error = ref("");
const message = ref("");
const picker = ref<"runtime" | "model" | "effort" | null>(null);

const showRuntimeControl = computed(() => runtimes.value.length > 0);

function isAgyAgentId(agentId: string): boolean {
  return agentId === "agy" || agentId.startsWith("agy:");
}

function formatRuntimeTitle(agent: RuntimeAgentDescriptor): string {
  if (agent.id === "agy") {
    return agent.accountEmail?.trim() || "Antigravity";
  }
  if (agent.id.startsWith("agy:")) {
    return agent.accountEmail?.trim() || agent.name?.trim() || "Antigravity account";
  }
  return agent.name?.trim() || agent.id;
}

function formatRuntimeDetail(agent: RuntimeAgentDescriptor): string {
  if (!agent.ready) {
    return agent.error?.trim() || "Unavailable";
  }
  if (isAgyAgentId(agent.id)) {
    const tier = agent.tier?.trim() || "";
    const email = agent.accountEmail?.trim() || "";
    if (email && tier) return tier;
    if (agent.id === "agy" && !email) return tier;
    return tier || "Antigravity";
  }
  const email = agent.accountEmail?.trim() || "";
  return email || "Ready";
}

function findModelMatch(pool: readonly ModelConfig[], reference: string | undefined): ModelConfig | undefined {
  const trimmed = String(reference ?? "").trim();
  if (!trimmed) return undefined;
  const exact = pool.find(model => model.id === trimmed);
  if (exact) return exact;
  const stripped = trimmed.replace(/^(codex|agy):/i, "").trim();
  const byModelId = pool.filter(model => model.modelId === trimmed || (stripped && model.modelId === stripped));
  return byModelId.length === 1 ? byModelId[0] : undefined;
}

const activeRuntimeId = computed(() => {
  if (!showRuntimeControl.value) return "";
  const explicit = String(profile.value?.agent_id ?? "").trim();
  if (explicit) return explicit;
  const matched = findModelMatch(models.value, profile.value?.model_id);
  if (matched) {
    const inferred = runtimes.value.find(agent => agent.ready && supportsAgentModel({ agentId: agent.id, model: matched }))
      ?? runtimes.value.find(agent => supportsAgentModel({ agentId: agent.id, model: matched }));
    if (inferred) return inferred.id;
  }
  return defaultRuntimeId.value || runtimes.value.find(agent => agent.ready)?.id || runtimes.value[0]?.id || "";
});

const selectedRuntime = computed(() =>
  runtimes.value.find(agent => agent.id === activeRuntimeId.value) ?? null,
);

const availableModels = computed(() => {
  if (showRuntimeControl.value && activeRuntimeId.value) {
    return models.value.filter(model => supportsAgentModel({ agentId: activeRuntimeId.value, model }));
  }
  return models.value;
});

const selectedModel = computed(() => {
  const pool = availableModels.value.length ? availableModels.value : models.value;
  return findModelMatch(pool, profile.value?.model_id);
});

const efforts = computed(() => {
  const config = selectedModel.value?.configJson;
  const raw = config && typeof config === "object" && !Array.isArray(config)
    ? (config as Record<string, unknown>).reasoningEfforts
    : null;
  const base = Array.isArray(raw)
    ? raw
      .map(entry => String(entry ?? "").trim().toLowerCase())
      .filter(entry => (EFFORT_ORDER as readonly string[]).includes(entry))
    : [];
  const options = base.length > 0 ? [...new Set(base)] : ["medium", "high"];
  const activeEffort = String(profile.value?.reasoning_effort ?? "").trim().toLowerCase();
  if (activeEffort && !options.includes(activeEffort)) {
    options.push(activeEffort);
  }
  return options.sort((a, b) => {
    const ai = (EFFORT_ORDER as readonly string[]).indexOf(a);
    const bi = (EFFORT_ORDER as readonly string[]).indexOf(b);
    return (ai === -1 ? EFFORT_ORDER.length : ai) - (bi === -1 ? EFFORT_ORDER.length : bi);
  });
});

const sheetTitle = computed(() =>
  picker.value === "runtime"
    ? "Reviewer runtime"
    : picker.value === "model"
      ? "Reviewer model"
      : "Reasoning effort",
);

async function load(): Promise<void> {
  busy.value = true;
  error.value = "";
  try {
    const [saved, enabled, runtimesSnapshot] = await Promise.all([
      props.api.get<RoleProfile[]>("/api/role-profiles"),
      props.api.get<ModelConfig[]>("/api/models"),
      props.api.get<RuntimesSnapshot>("/api/runtimes").catch(() => null),
    ]);
    models.value = enabled;
    profile.value = saved.find((item) => item.role === "reviewer") ?? null;
    if (
      runtimesSnapshot &&
      typeof runtimesSnapshot === "object" &&
      !Array.isArray(runtimesSnapshot) &&
      Array.isArray(runtimesSnapshot.agents)
    ) {
      runtimes.value = runtimesSnapshot.agents;
      defaultRuntimeId.value = String(runtimesSnapshot.activeAgentId ?? "").trim();
    } else {
      runtimes.value = [];
      defaultRuntimeId.value = "";
    }
  } catch (err) {
    error.value = err instanceof Error ? err.message : "Could not load reviewer settings.";
  } finally {
    busy.value = false;
  }
}

async function persist(
  changes: Partial<Pick<RoleProfile, "agent_id" | "model_id" | "reasoning_effort">>,
): Promise<boolean> {
  if (!profile.value || busy.value) return false;
  busy.value = true;
  error.value = "";
  message.value = "";
  try {
    const saved = await props.api.put<RoleProfile>(
      `/api/role-profiles/${encodeURIComponent(profile.value.id)}`,
      changes,
    );
    Object.assign(profile.value, saved);
    message.value = "Selection saved. New Reviewer subagent runs use this configuration.";
    emit("changed");
    return true;
  } catch (err) {
    error.value = err instanceof Error ? err.message : "Could not save reviewer settings.";
    return false;
  } finally {
    busy.value = false;
  }
}

async function choose(value: string): Promise<void> {
  const changes = picker.value === "runtime"
    ? { agent_id: value }
    : picker.value === "model"
      ? (showRuntimeControl.value && activeRuntimeId.value
        ? { model_id: value, agent_id: activeRuntimeId.value }
        : { model_id: value })
      : { reasoning_effort: value };
  if (await persist(changes)) picker.value = null;
}

function openPicker(kind: "runtime" | "model" | "effort"): void {
  error.value = "";
  message.value = "";
  picker.value = kind;
}

onMounted(() => {
  void load();
});
</script>

<template>
  <section class="reviewerSettings" :aria-busy="busy" data-testid="reviewer-model-settings">
    <p class="settingsNote introduction">Independent model configuration for the inline read-only Reviewer subagent.</p>
    <p v-if="error && !picker" class="settingsFeedback" role="alert" data-testid="reviewer-settings-error">{{ error }}</p>
    <p v-if="message" class="settingsFeedback" role="status" data-testid="reviewer-settings-status">{{ message }}</p>
    <div v-if="profile" class="settingsBlock">
      <div class="settingsList">
        <button v-if="showRuntimeControl" type="button" class="settingsRow" data-testid="reviewer-runtime-select" :disabled="busy" @click="openPicker('runtime')">
          <span class="settingsRowContent">
            <span>Runtime</span>
            <small class="settingsDetail reviewerRuntimeSummary">
              <template v-if="selectedRuntime">
                <span>{{ formatRuntimeTitle(selectedRuntime) }}</span>
                <HostDefaultIcon v-if="selectedRuntime.id === 'agy'" />
                <template v-if="!selectedRuntime.ready"> · {{ selectedRuntime.error || 'Unavailable' }}</template>
              </template>
              <template v-else-if="activeRuntimeId">
                <span>{{ activeRuntimeId === 'agy' ? 'Antigravity' : (isAgyAgentId(activeRuntimeId) ? 'Antigravity account' : activeRuntimeId) }}</span>
                <HostDefaultIcon v-if="activeRuntimeId === 'agy'" />
                <span> · Unavailable</span>
              </template>
              <template v-else>Choose a runtime</template>
            </small>
          </span>
          <span class="settingsChevron" aria-hidden="true">›</span>
        </button>
        <button type="button" class="settingsRow" data-testid="reviewer-model-select" :disabled="busy" @click="openPicker('model')">
          <span class="settingsRowContent">
            <span>Model</span>
            <small class="settingsDetail">{{ selectedModel ? (selectedModel.displayName || selectedModel.modelId) : 'Choose an enabled conversation model' }}<template v-if="selectedModel"> · {{ selectedModel.provider }}</template></small>
          </span>
          <span class="settingsChevron" aria-hidden="true">›</span>
        </button>
        <button type="button" class="settingsRow" data-testid="reviewer-effort-select" :disabled="busy" @click="openPicker('effort')">
          <span class="settingsRowContent">
            <span>Reasoning effort</span>
            <small class="settingsDetail effortLabel">{{ profile.reasoning_effort }}</small>
          </span>
          <span class="settingsChevron" aria-hidden="true">›</span>
        </button>
      </div>
      <p class="settingsNote">Changes save automatically.</p>
    </div>

    <SettingsSheet v-if="picker && profile" :title="sheetTitle" :busy="busy" test-id="reviewer-selection-sheet" @close="picker = null">
      <p v-if="error" class="settingsFeedback" role="alert">{{ error }}</p>
      <div v-if="picker === 'runtime'" class="settingsBlock settingsList">
        <button
          v-for="agent in runtimes"
          :key="agent.id"
          type="button"
          class="settingsRow"
          :disabled="busy || !agent.ready"
          :aria-pressed="activeRuntimeId === agent.id"
          :data-testid="'reviewer-runtime-' + agent.id"
          @click="choose(agent.id)"
        >
          <span class="settingsRowContent">
            <span class="reviewerRuntimeTitle">
              <span class="reviewerRuntimeTitleText">{{ formatRuntimeTitle(agent) }}</span>
              <HostDefaultIcon v-if="agent.id === 'agy'" />
            </span>
            <small v-if="formatRuntimeDetail(agent)" class="settingsDetail">{{ formatRuntimeDetail(agent) }}</small>
          </span>
          <span class="settingsCheckmark" aria-hidden="true">{{ activeRuntimeId === agent.id ? '✓' : '' }}</span>
        </button>
      </div>
      <div v-else-if="picker === 'model'" class="settingsBlock settingsList">
        <button
          v-for="model in availableModels"
          :key="model.id"
          type="button"
          class="settingsRow"
          :disabled="busy"
          :aria-pressed="selectedModel?.id === model.id"
          :data-testid="'reviewer-model-' + model.id"
          @click="choose(model.id)"
        >
          <span class="settingsRowContent">
            <span>{{ model.displayName || model.modelId }}</span>
            <small class="settingsDetail">{{ model.provider }}</small>
          </span>
          <span class="settingsCheckmark" aria-hidden="true">{{ selectedModel?.id === model.id ? '✓' : '' }}</span>
        </button>
      </div>
      <div v-else class="settingsBlock settingsList">
        <button
          v-for="effort in efforts"
          :key="effort"
          type="button"
          class="settingsRow effortLabel"
          :disabled="busy"
          :aria-pressed="profile.reasoning_effort === effort"
          :data-testid="'reviewer-effort-' + effort"
          @click="choose(effort)"
        >
          <span class="settingsRowContent">{{ effort }}</span>
          <span class="settingsCheckmark" aria-hidden="true">{{ profile.reasoning_effort === effort ? '✓' : '' }}</span>
        </button>
      </div>
      <p v-if="picker === 'model' && !availableModels.length" class="settingsNote">Enable conversation models in Models → Chat first.</p>
      <p class="settingsNote">Choose a row to save. Cancel keeps the current selection.</p>
    </SettingsSheet>
  </section>
</template>

<style scoped>
.reviewerSettings { display: flex; flex-direction: column; gap: 12px; }
.introduction { margin: 10px 0 0; }
.settingsRowContent > .reviewerRuntimeTitle { display: inline-flex; align-items: center; gap: 6px; min-width: 0; }
.reviewerRuntimeTitleText { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.reviewerRuntimeSummary { display: inline-flex; align-items: center; gap: 6px; }
.effortLabel { text-transform: capitalize; }
@media (max-width: 900px) {
  .introduction { margin-top: 4px; }
}
</style>
