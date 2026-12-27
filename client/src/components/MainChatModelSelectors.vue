<script setup lang="ts">
import { computed, ref, watch } from "vue";

import type { ModelConfig } from "../api/types";
import { normalizeReasoningEffort } from "../lib/chatPreferences";
import { resolveModelBrand } from "../lib/modelBrand";
import { runPassiveModelSync } from "../lib/modelSyncContext";
import { supportsAgentModel } from "../lib/model_agent";
import SettingsSheet from "./SettingsSheet.vue";
import ReasoningEffortSlider from "./ReasoningEffortSlider.vue";

type AgentOption = {
  id: string;
  name: string;
  ready: boolean;
  error?: string;
  accountEmail?: string | null;
  tier?: string | null;
};

const DEFAULT_REASONING_EFFORTS = ["medium", "high"] as const;
const REASONING_EFFORT_LABELS: Record<string, string> = {
  off: "Off",
  none: "None",
  minimal: "Minimal",
  low: "Low",
  medium: "Medium",
  high: "High",
  xhigh: "Extra High",
  max: "Max",
  ultra: "Ultra",
};
const REASONING_EFFORT_SHORT_LABELS: Record<string, string> = {
  minimal: "Min",
  low: "Low",
  medium: "Med",
  high: "High",
  xhigh: "XHigh",
  max: "Max",
  ultra: "Ultra",
};

const props = defineProps<{
  connected: boolean;
  busy: boolean;
  inputLocked?: boolean;
  agents?: AgentOption[];
  activeAgentId?: string;
  models?: ModelConfig[];
  modelId?: string;
  modelReasoningEffort?: string;
}>();

const emit = defineEmits<{
  (e: "switchAgent", agentId: string): void;
  (e: "setModel", modelId: string): void;
  (e: "setReasoningEffort", effort: string): void;
  (e: "pickerClose"): void;
}>();

const pickerOpen = ref(false);
const agentOptions = computed(() => (Array.isArray(props.agents) ? props.agents : []));
const readyAgentIds = computed(() =>
  agentOptions.value
    .filter((agent) => Boolean(agent?.ready))
    .map((agent) => String(agent?.id ?? "").trim())
    .filter(Boolean),
);

const selectedAgentId = computed(() => {
  const active = String(props.activeAgentId ?? "").trim();
  if (active && agentOptions.value.some((agent) => String(agent?.id ?? "").trim() === active)) {
    return active;
  }
  return readyAgentIds.value[0] ?? active;
});

const activeAgent = computed(() =>
  agentOptions.value.find((agent) => String(agent?.id ?? "").trim() === selectedAgentId.value) ?? null,
);
const activeAgentReady = computed(() => {
  if (!selectedAgentId.value) return false;
  return readyAgentIds.value.includes(selectedAgentId.value);
});
const activeAgentUnavailable = computed(() => Boolean(activeAgent.value && !activeAgent.value.ready));

// Passive model/effort normalization must only fire once props.activeAgentId matches
// a ready selectedAgentId so an unavailable runtime never emits cross-runtime
// model_override frames or pollutes another agent's saved preferences.
const activeAgentSynced = computed(() => {
  const active = String(props.activeAgentId ?? "").trim();
  return Boolean(selectedAgentId.value) && active === selectedAgentId.value && activeAgentReady.value;
});

const modelOptions = computed(() =>
  (Array.isArray(props.models) ? props.models : []).filter((model) => model?.isEnabled !== false),
);

function normalizeModelId(value: unknown): string {
  return typeof value === "string" ? value.trim() : String(value ?? "").trim();
}

function isUnsetModelId(modelId: string): boolean {
  const id = String(modelId ?? "").trim().toLowerCase();
  return !id || id === "auto";
}

function modelKey(model: ModelConfig): string {
  return normalizeModelId(model.id);
}

function modelKeyOrEmpty(model: ModelConfig | null): string {
  return model ? modelKey(model) : "";
}

function formatModelLabel(model: ModelConfig): string {
  return String(model.displayName ?? "").trim() || String(model.modelId ?? "").trim() || "Model";
}

function isAgyAgentId(agentId: string): boolean {
  return agentId === "agy" || agentId.startsWith("agy:");
}

function runtimeBadgeLabel(agent: AgentOption | null): string {
  if (!agent) return "";
  return isAgyAgentId(agent.id) ? "Antigravity" : agent.name;
}

function formatReadyAgentDetail(agent: AgentOption): string {
  const email = typeof agent.accountEmail === "string" ? agent.accountEmail.trim() : "";
  if (isAgyAgentId(agent.id)) {
    if (email) return email;
    const name = String(agent.name ?? "").trim();
    return name && name !== "Antigravity" ? name : "";
  }
  return email ? `${email} · ${agent.id}` : agent.id;
}

function preferredModel(options: readonly ModelConfig[]): ModelConfig | null {
  return options.find((model) => model.isDefault) ?? options[0] ?? null;
}

const compatibleModelOptions = computed(() => {
  const agentId = selectedAgentId.value;
  if (!agentId || !activeAgentReady.value) return [];
  return modelOptions.value.filter((model) => supportsAgentModel({ agentId, model }));
});

const effectiveModelId = computed(() => {
  const options = compatibleModelOptions.value;
  if (options.length === 0) return "";
  const current = normalizeModelId(props.modelId);
  if (!isUnsetModelId(current) && options.some((model) => modelKey(model) === current)) return current;
  const legacy = options.filter((model) => model.modelId === current);
  if (legacy.length === 1) return modelKey(legacy[0]);
  return modelKeyOrEmpty(preferredModel(options));
});

watch(
  () => [
    Boolean(props.inputLocked),
    activeAgentSynced.value,
    selectedAgentId.value,
    props.modelId,
    compatibleModelOptions.value
      .map((model) => `${modelKey(model)}:${model.isDefault ? "default" : "standard"}`)
      .join("\n"),
  ],
  () => {
    if (props.inputLocked || !activeAgentSynced.value) return;
    const options = compatibleModelOptions.value;
    if (options.length === 0) return;
    const desired = effectiveModelId.value;
    if (!desired) return;
    const current = normalizeModelId(props.modelId);
    if (options.some((model) => modelKey(model) === current)) return;
    if (desired !== current) {
      runPassiveModelSync(() => emit("setModel", desired));
    }
  },
  { immediate: true },
);

const selectedModel = computed(() => {
  const modelId = effectiveModelId.value;
  return compatibleModelOptions.value.find((model) => modelKey(model) === modelId) ?? null;
});

const reasoningEffortOptions = computed(() => {
  if (!selectedModel.value) return [];
  const config = selectedModel.value.configJson;
  const raw = config && typeof config === "object" && !Array.isArray(config)
    ? (config as Record<string, unknown>).reasoningEfforts
    : null;
  if (!Array.isArray(raw)) return [...DEFAULT_REASONING_EFFORTS];
  const values = raw
    .map((entry) => String(entry ?? "").trim().toLowerCase())
    .filter((entry) => Boolean(REASONING_EFFORT_LABELS[entry]));
  const order = Object.keys(REASONING_EFFORT_LABELS);
  return values.length > 0 ? [...new Set(values)].sort((a, b) => order.indexOf(a) - order.indexOf(b)) : [...DEFAULT_REASONING_EFFORTS];
});

const reasoningEffortValue = computed(() => {
  const normalized = normalizeReasoningEffort(props.modelReasoningEffort);
  if (reasoningEffortOptions.value.includes(normalized)) return normalized;
  if (reasoningEffortOptions.value.includes("high")) return "high";
  return reasoningEffortOptions.value[0] ?? "";
});

watch(
  () => [
    Boolean(props.inputLocked),
    activeAgentSynced.value,
    selectedAgentId.value,
    effectiveModelId.value,
    String(props.modelReasoningEffort ?? "").trim().toLowerCase(),
    reasoningEffortOptions.value.join("\n"),
  ],
  () => {
    if (props.inputLocked || !activeAgentSynced.value || reasoningEffortOptions.value.length === 0) return;
    const current = String(props.modelReasoningEffort ?? "").trim().toLowerCase();
    if (!current || current === reasoningEffortValue.value) return;
    runPassiveModelSync(() => emit("setReasoningEffort", reasoningEffortValue.value));
  },
  { immediate: true },
);

const selectedModelLabel = computed(() => selectedModel.value ? formatModelLabel(selectedModel.value) : effectiveModelId.value || "Model");
const hasMultipleAgents = computed(() => agentOptions.value.length > 1);
const canChange = computed(() => props.connected && !props.busy && !props.inputLocked);
const canOpenPicker = computed(() =>
  canChange.value && (compatibleModelOptions.value.length > 0 || hasMultipleAgents.value),
);
const activeAgentUnavailableLabel = computed(() => {
  if (!activeAgentUnavailable.value || !activeAgent.value) return "";
  return `${runtimeBadgeLabel(activeAgent.value)} · 不可用`;
});

const activeProviderLabel = computed(() => {
  const modelProvider = String(selectedModel.value?.provider ?? "").trim();
  if (selectedAgentId.value === "native") {
    return modelProvider || runtimeBadgeLabel(activeAgent.value);
  }
  return runtimeBadgeLabel(activeAgent.value) || modelProvider;
});

const activeModelBrand = computed(() => {
  if (!compatibleModelOptions.value.length) return "generic" as const;
  return resolveModelBrand({
    agentId: selectedAgentId.value,
    provider: selectedModel.value?.provider,
    modelId: selectedModel.value?.modelId,
    displayName: selectedModel.value?.displayName,
  });
});

const activeModelCompactSummary = computed(() => {
  if (!compatibleModelOptions.value.length) return "";
  const parts: string[] = [selectedModelLabel.value];
  if (
    reasoningEffortOptions.value.length > 0 &&
    !(reasoningEffortOptions.value.length === 1 && (reasoningEffortOptions.value[0] === "none" || reasoningEffortOptions.value[0] === "off"))
  ) {
    const effort =
      REASONING_EFFORT_SHORT_LABELS[reasoningEffortValue.value] ||
      REASONING_EFFORT_LABELS[reasoningEffortValue.value] ||
      reasoningEffortValue.value;
    if (effort) parts.push(effort);
  }
  return parts.join(" · ");
});

const activeModelSummary = computed(() => {
  if (!activeModelCompactSummary.value) return "";
  return activeProviderLabel.value
    ? `${activeProviderLabel.value} · ${activeModelCompactSummary.value}`
    : activeModelCompactSummary.value;
});

const capsuleLabel = computed(() => {
  if (activeModelSummary.value) return activeModelSummary.value;
  if (activeAgentUnavailable.value && activeAgent.value) {
    const label = runtimeBadgeLabel(activeAgent.value);
    const reason = String(activeAgent.value.error ?? "").trim();
    return reason ? `${label} · Unavailable (${reason})` : `${label} · Unavailable`;
  }
  const agentPrefix = hasMultipleAgents.value && activeAgent.value ? `${runtimeBadgeLabel(activeAgent.value)} · ` : "";
  return `${agentPrefix}No models`;
});

const displayEfforts = computed(() => reasoningEffortOptions.value.map(id => ({
  id, label: REASONING_EFFORT_LABELS[id] || id,
})));

function togglePicker(): void {
  if (!canOpenPicker.value) return;
  pickerOpen.value = !pickerOpen.value;
  if (!pickerOpen.value) emit("pickerClose");
}

function closePicker(): void {
  pickerOpen.value = false;
  emit("pickerClose");
}

function selectAgent(agentId: string): void {
  if (!canChange.value || !readyAgentIds.value.includes(agentId)) return;
  if (agentId === selectedAgentId.value) return;
  emit("switchAgent", agentId);
}

function selectModel(modelId: string): void {
  if (!canChange.value || !compatibleModelOptions.value.some((model) => modelKey(model) === modelId)) return;
  emit("setModel", modelId);
}

function selectReasoningEffort(effort: string): void {
  if (!canChange.value || !reasoningEffortOptions.value.includes(effort)) return;
  emit("setReasoningEffort", effort);
}

function openPicker(): void {
  if (!canOpenPicker.value) return;
  pickerOpen.value = true;
}

defineExpose({
  openPicker,
  closePicker,
  togglePicker,
  pickerOpen,
  selectedModelLabel,
  activeProviderLabel,
  activeModelBrand,
  activeModelCompactSummary,
  activeModelSummary,
  activeAgentUnavailable,
  activeAgentUnavailableLabel,
  reasoningEffortValue,
  capsuleLabel,
  canChange,
  canOpenPicker,
  compatibleModelOptions,
  selectedAgentId,
});
</script>

<template>
  <div class="modelSelectors" role="group" aria-label="Model settings">
    <!-- Consolidated capsule button -->
    <button
      type="button"
      class="modelCapsule"
      :class="{ 'modelCapsule--disabled': !canOpenPicker }"
      data-testid="chat-model-capsule"
      :disabled="!canOpenPicker"
      :title="capsuleLabel"
      @click="togglePicker"
    >
      <span v-if="hasMultipleAgents && activeAgent" class="modelCapsuleAgent" data-testid="chat-capsule-agent">{{ runtimeBadgeLabel(activeAgent) }}</span>
      <span class="modelCapsuleText" data-testid="chat-capsule-text">{{ compatibleModelOptions.length ? selectedModelLabel : activeAgentUnavailable ? "Unavailable" : "No models" }}</span>
      <span v-if="compatibleModelOptions.length" class="modelCapsuleEffort" data-testid="chat-capsule-effort">{{ REASONING_EFFORT_SHORT_LABELS[reasoningEffortValue] || reasoningEffortValue }}</span>
      <span class="modelCapsuleChevron" aria-hidden="true">▾</span>
    </button>

    <!-- Legacy programmatic controls stay out of keyboard and screen-reader navigation. -->
    <div class="sr-native-selectors" aria-hidden="true">
      <label class="modelField" :class="{ 'modelField--disabled': !canChange || !compatibleModelOptions.length }">
        <span class="modelFieldValue" data-testid="chat-model-value">
          {{ compatibleModelOptions.length ? selectedModelLabel : "No models" }}
        </span>
        <select
          class="modelSelect"
          tabindex="-1"
          aria-label="Model"
          :title="selectedModelLabel"
          data-testid="chat-model-select"
          :value="effectiveModelId"
          :disabled="!canChange || !compatibleModelOptions.length"
          @change="selectModel(($event.target as HTMLSelectElement).value)"
        >
          <option v-if="!compatibleModelOptions.length" value="" disabled>No models</option>
          <option v-else-if="!selectedModel && effectiveModelId" :value="effectiveModelId" disabled>{{ effectiveModelId }}</option>
          <option
            v-for="model in compatibleModelOptions"
            :key="modelKey(model)"
            :value="modelKey(model)"
            data-testid="chat-model-option"
            :data-model-id="modelKey(model)"
          >{{ formatModelLabel(model) }}</option>
        </select>
      </label>
      <label class="modelField" :class="{ 'modelField--disabled': !canChange || !reasoningEffortOptions.length }">
        <span class="modelFieldValue" data-testid="chat-effort-value">
          {{ REASONING_EFFORT_SHORT_LABELS[reasoningEffortValue] || REASONING_EFFORT_LABELS[reasoningEffortValue] || "Effort" }}
        </span>
        <select
          class="modelSelect"
          tabindex="-1"
          aria-label="Reasoning effort"
          :title="REASONING_EFFORT_LABELS[reasoningEffortValue] || 'Reasoning effort'"
          data-testid="chat-reasoning-effort"
          :value="reasoningEffortValue"
          :disabled="!canChange || !reasoningEffortOptions.length"
          @change="selectReasoningEffort(($event.target as HTMLSelectElement).value)"
        >
          <option v-if="!reasoningEffortOptions.length" value="" disabled>Effort</option>
          <option
            v-for="effort in reasoningEffortOptions"
            :key="effort"
            :value="effort"
            :aria-label="REASONING_EFFORT_LABELS[effort]"
            :data-reasoning-effort="effort"
          >{{ REASONING_EFFORT_SHORT_LABELS[effort] ?? REASONING_EFFORT_LABELS[effort] ?? effort }}</option>
        </select>
      </label>
    </div>

    <SettingsSheet
      v-if="pickerOpen"
      title="Model & reasoning"
      action-label="Done"
      action-test-id="model-picker-done"
      close-label=""
      test-id="model-picker-sheet"
      @close="closePicker"
      @submit="closePicker"
    >
      <div v-if="hasMultipleAgents" class="settingsBlock" data-testid="agent-picker-section">
        <h2 class="settingsBlockTitle">Runtime</h2>
        <div class="settingsList">
          <button
            v-for="agent in agentOptions"
            :key="agent.id"
            type="button"
            class="settingsRow"
            :aria-pressed="agent.id === selectedAgentId"
            :disabled="!canChange || !agent.ready"
            :data-testid="`agent-picker-item-${agent.id}`"
            @click="selectAgent(agent.id)"
          >
            <span class="settingsRowContent">
              <span>
                {{ runtimeBadgeLabel(agent) }}
                <small
                  v-if="agent.ready && agent.tier"
                  class="agentTierBadge"
                  :data-testid="`agent-picker-tier-${agent.id}`"
                >{{ agent.tier }}</small>
              </span>
              <small v-if="!agent.ready" class="settingsDetail">{{ agent.error || 'Unavailable' }}</small>
              <small
                v-else-if="formatReadyAgentDetail(agent)"
                class="settingsDetail"
                :data-testid="`agent-picker-detail-${agent.id}`"
              >{{ formatReadyAgentDetail(agent) }}</small>
            </span>
            <span class="settingsCheckmark" aria-hidden="true">{{ agent.id === selectedAgentId ? '✓' : '' }}</span>
          </button>
        </div>
      </div>
      <div class="settingsBlock">
        <h2 class="settingsBlockTitle">Conversation models</h2>
        <div class="settingsList">
          <button v-for="model in compatibleModelOptions" :key="modelKey(model)" type="button" class="settingsRow"
            :aria-pressed="modelKey(model) === effectiveModelId" :disabled="!canChange"
            :data-testid="`model-picker-item-${modelKey(model)}`" @click="selectModel(modelKey(model))">
            <span class="settingsRowContent"><span>{{ formatModelLabel(model) }}</span><small class="settingsDetail">{{ model.provider }}</small></span>
            <span class="settingsCheckmark" aria-hidden="true">{{ modelKey(model) === effectiveModelId ? '✓' : '' }}</span>
          </button>
        </div>
        <p v-if="!compatibleModelOptions.length" class="settingsNote">
          {{ activeAgentUnavailable ? (activeAgent?.error || "Selected runtime is unavailable. Sign in or choose another runtime above.") : "Enable conversation models in Models → Chat first." }}
        </p>
      </div>
      <div v-if="selectedModel" class="settingsBlock">
        <div class="settingsList">
          <ReasoningEffortSlider :options="displayEfforts" :model-value="reasoningEffortValue" :disabled="!canChange" @change="selectReasoningEffort" />
        </div>
        <p class="settingsNote">{{ reasoningEffortOptions.length > 1 ? 'Slide to a configured level. Release to apply.' : 'This model has one configured reasoning level.' }}</p>
      </div>
    </SettingsSheet>
  </div>
</template>

<style scoped>
.modelSelectors {
  display: flex;
  align-items: center;
  width: 100%;
  min-width: 0;
}

/* Keep the selector visually attached to the lane surface while giving it
   enough contrast to read as an interactive control. */
.modelCapsule {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  height: 28px;
  padding: 0 10px;
  border: 1px solid var(--capsule-border);
  border-radius: 9px;
  background: var(--capsule-bg);
  color: var(--text);
  font-size: 13px;
  font-weight: 600;
  line-height: 18px;
  cursor: pointer;
  width: 100%;
  min-width: 0;
  box-shadow: var(--shadow-sm);
  transition: background-color 0.2s ease, border-color 0.2s ease, color 0.2s ease, box-shadow 0.2s ease, transform 0.12s ease;
  white-space: nowrap;
}

/* Cap the model segment to roughly one lane tab on wide viewports. The label
   is a user-editable alias, so the cap is a fixed length, never derived from
   the text; on narrow viewports the pill splits the space naturally. */
@media (min-width: 901px) {
  .modelCapsule {
    max-width: 100%;
  }
}

.modelCapsuleAgent {
  flex: 0 0 auto;
  font-size: 11px;
  font-weight: 600;
  padding: 1px 6px;
  border-radius: 6px;
  background: var(--capsule-agent-bg);
  color: var(--text);
}

.agentTierBadge {
  margin-left: 6px;
  padding: 1px 6px;
  border-radius: 6px;
  font-size: 11px;
  font-weight: 600;
  background: var(--accent-soft);
  color: var(--settings-tint, var(--accent));
}

.modelCapsuleEffort { flex: 0 0 auto; font-size: 11px; opacity: .8; }

.modelCapsule:hover:not(:disabled) {
  border-color: var(--border-strong);
  background-color: var(--surface);
  box-shadow: var(--shadow-md);
}

.modelCapsule:active:not(:disabled) {
  transform: translateY(1px);
  box-shadow: var(--shadow-sm);
}

.modelCapsule:focus-visible {
  outline: none;
  box-shadow: 0 0 0 3px var(--focus-ring), var(--shadow-md);
}

.modelCapsule--disabled {
  opacity: 0.55;
  cursor: not-allowed;
  background: transparent;
  box-shadow: none;
}

.modelCapsuleIcon {
  font-size: 11px;
  color: #eab308;
  flex-shrink: 0;
}

.modelCapsuleText {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  min-width: 0;
}

.modelCapsuleChevron {
  font-size: 10px;
  color: var(--muted);
  flex-shrink: 0;
}

/* Visually hide native selects while preserving DOM presence & test compatibility */
.sr-native-selectors {
  position: absolute;
  width: 1px;
  height: 1px;
  padding: 0;
  margin: -1px;
  overflow: hidden;
  clip: rect(0, 0, 0, 0);
  white-space: nowrap;
  border: 0;
}

.modelField {
  height: 28px;
  font-size: 12px;
}

.modelSelect {
  width: 100%;
  min-width: 0;
  font-size: 16px;
}

</style>
