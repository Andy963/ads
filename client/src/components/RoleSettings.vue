<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import type { ApiClient } from "../api/client";
import type {
  ModelConfig,
  RoleProfile,
  RuntimeAgentDescriptor,
  RuntimesSnapshot,
  StoredRoleProfileValue,
} from "../api/types";
import { isTextInputElement } from "../lib/dom";
import { supportsAgentModel } from "../lib/model_agent";
import HostDefaultIcon from "./HostDefaultIcon.vue";
import SettingsSheet from "./SettingsSheet.vue";
import "./modelSettings.css";

const EFFORT_ORDER = ["off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"] as const;

const props = defineProps<{ api: ApiClient }>();
const emit = defineEmits<{ (e: "changed"): void }>();
const profiles = ref<RoleProfile[]>([]);
const models = ref<ModelConfig[]>([]);
const runtimes = ref<RuntimeAgentDescriptor[]>([]);
const defaultRuntimeId = ref("");
const selected = ref<StoredRoleProfileValue>("acopilot");
const baselines = ref<Record<string, RoleProfile>>({});
const busy = ref(false);
const error = ref("");
const message = ref("");
const picker = ref<"runtime" | "model" | "effort" | null>(null);
const panel = ref<HTMLElement | null>(null);
const keyboardOpen = ref(false);
let viewport: VisualViewport | null = null;
let media: MediaQueryList | null = null;
let revealTimer: number | null = null;
function updateKeyboard(): void {
  const element = panel.value;
  const active = document.activeElement;
  keyboardOpen.value = Boolean(media?.matches && viewport && element && active instanceof HTMLElement
    && element.contains(active) && isTextInputElement(active) && window.innerHeight - viewport.height * viewport.scale > 120);
  if (revealTimer !== null) window.clearTimeout(revealTimer);
  revealTimer = null;
  if (!keyboardOpen.value) return;
  revealTimer = window.setTimeout(() => {
    revealTimer = null;
    if (!element || !(document.activeElement instanceof HTMLTextAreaElement)) return;
    const bounds = element.getBoundingClientRect();
    const editor = document.activeElement.getBoundingClientRect();
    const actions = element.querySelector(".lanePromptActions")?.getBoundingClientRect();
    const bottom = Math.min(bounds.bottom, actions?.top ?? bounds.bottom);
    element.scrollTop += editor.bottom > bottom ? editor.bottom - bottom : Math.min(0, editor.top - bounds.top);
  }, 300);
}
const current = computed(() => profiles.value.find((profile) => profile.role === selected.value));
const dirty = computed(() => current.value && current.value.system_prompt !== baselines.value[current.value.id]?.system_prompt);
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
  const explicit = String(current.value?.agent_id ?? "").trim();
  if (explicit) return explicit;
  const matched = findModelMatch(models.value, current.value?.model_id);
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
  return findModelMatch(pool, current.value?.model_id);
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
  const activeEffort = String(current.value?.reasoning_effort ?? "").trim().toLowerCase();
  if (activeEffort && !options.includes(activeEffort)) {
    options.push(activeEffort);
  }
  return options.sort((a, b) => {
    const ai = (EFFORT_ORDER as readonly string[]).indexOf(a);
    const bi = (EFFORT_ORDER as readonly string[]).indexOf(b);
    return (ai === -1 ? EFFORT_ORDER.length : ai) - (bi === -1 ? EFFORT_ORDER.length : bi);
  });
});
const roles = [
  { id: "acopilot", label: "Acopilot" },
  { id: "reviewer", label: "Reviewer" },
] as const;
const currentRoleLabel = computed(
  () => roles.find((role) => role.id === selected.value)?.label ?? "Role",
);
const sheetTitle = computed(() =>
  picker.value === "runtime"
    ? `${currentRoleLabel.value} runtime`
    : picker.value === "model"
      ? "Role model"
      : "Reasoning effort",
);
let swipe: { identifier: number; x: number; y: number; role: StoredRoleProfileValue; horizontal: boolean } | null = null;
let suppressClickUntil = 0;
watch([busy, picker, selected], () => { swipe = null; });

function startSwipe(event: TouchEvent): void {
  swipe = null;
  suppressClickUntil = 0;
  if (!media?.matches || busy.value || picker.value || event.touches.length !== 1) return;
  const target = event.target;
  // Editing, text selection and actionable rows keep their native gestures.
  if (target instanceof Element && target.closest("textarea, input, select, [contenteditable], a, button:not(.lanePromptLane)")) return;
  const touch = event.touches[0];
  // Leave screen-edge navigation to the app drawer and the browser.
  if (touch.clientX <= 32 || touch.clientX >= window.innerWidth - 32) return;
  swipe = { identifier: touch.identifier, x: touch.clientX, y: touch.clientY, role: selected.value, horizontal: false };
}
function moveSwipe(event: TouchEvent): void {
  if (!swipe) return;
  if (event.touches.length !== 1 || event.touches[0].identifier !== swipe.identifier) { swipe = null; return; }
  const dx = Math.abs(event.touches[0].clientX - swipe.x);
  const dy = Math.abs(event.touches[0].clientY - swipe.y);
  if (!swipe.horizontal && Math.max(dx, dy) >= 10) {
    if (dx <= dy * 1.3) { swipe = null; return; }
    swipe.horizontal = true;
  }
  if (swipe.horizontal && event.cancelable) event.preventDefault();
}
function endSwipe(event: TouchEvent): void {
  const gesture = swipe;
  swipe = null;
  if (!gesture || busy.value || picker.value || event.touches.length) return;
  const touch = Array.from(event.changedTouches).find(item => item.identifier === gesture.identifier);
  if (!touch) return;
  const dx = touch.clientX - gesture.x;
  const dy = touch.clientY - gesture.y;
  if (Math.abs(dx) < 40 || Math.abs(dx) <= Math.abs(dy) * 1.3) return;
  if (event.cancelable) event.preventDefault();
  suppressClickUntil = Date.now() + 400;
  const index = roles.findIndex(role => role.id === gesture.role);
  const next = roles[index + (dx < 0 ? 1 : -1)];
  if (next) selected.value = next.id;
}
function guardSwipeClick(event: MouseEvent): void {
  if (event.detail && Date.now() < suppressClickUntil) { event.preventDefault(); event.stopPropagation(); }
}
watch(selected, () => { error.value = ""; message.value = ""; });
async function load(): Promise<void> {
  busy.value = true;
  try {
    const [saved, enabled, runtimesSnapshot] = await Promise.all([
      props.api.get<RoleProfile[]>("/api/role-profiles"),
      props.api.get<ModelConfig[]>("/api/models"),
      props.api.get<RuntimesSnapshot>("/api/runtimes").catch(() => null),
    ]);
    models.value = enabled;
    profiles.value = saved;
    baselines.value = Object.fromEntries(saved.map(profile => [profile.id, { ...profile }]));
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
  } catch (err) { error.value = err instanceof Error ? err.message : "Could not load roles."; }
  finally { busy.value = false; }
}
async function persist(
  changes: Partial<Pick<RoleProfile, "agent_id" | "model_id" | "reasoning_effort" | "system_prompt">>,
): Promise<boolean> {
  if (!current.value || busy.value) return false;
  busy.value = true;
  error.value = "";
  message.value = "";
  const profile = current.value;
  const promptDraft = profile.system_prompt;
  try {
    const saved = await props.api.put<RoleProfile>(`/api/role-profiles/${encodeURIComponent(profile.id)}`, changes);
    Object.assign(profile, saved);
    baselines.value[profile.id] = { ...saved };
    // Saving a runtime, model or effort must not commit or discard the instruction draft.
    if (changes.system_prompt === undefined) profile.system_prompt = promptDraft;
    message.value = changes.system_prompt !== undefined ? "Instructions saved. New turns use this configuration." : "Selection saved. New turns use this configuration.";
    emit("changed");
    return true;
  } catch (err) { error.value = err instanceof Error ? err.message : "Could not save role."; return false; }
  finally { busy.value = false; }
}
async function save(): Promise<void> {
  if (current.value && dirty.value && current.value.system_prompt.trim()) await persist({ system_prompt: current.value.system_prompt });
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
function reset(): void {
  if (current.value) current.value.system_prompt = baselines.value[current.value.id].system_prompt;
  error.value = "";
  message.value = "";
}
onMounted(() => {
  void load();
  viewport = window.visualViewport ?? null;
  media = window.matchMedia?.("(max-width: 900px)") ?? null;
  viewport?.addEventListener("resize", updateKeyboard);
  viewport?.addEventListener("scroll", updateKeyboard);
  media?.addEventListener("change", updateKeyboard);
});
onBeforeUnmount(() => {
  if (revealTimer !== null) window.clearTimeout(revealTimer);
  viewport?.removeEventListener("resize", updateKeyboard);
  viewport?.removeEventListener("scroll", updateKeyboard);
  media?.removeEventListener("change", updateKeyboard);
});
</script>

<template>
  <section ref="panel" class="iosSettings lanePromptPanel" :class="{ 'lanePromptPanel--keyboard-open': keyboardOpen }" :aria-busy="busy" data-testid="lane-prompt-panel"
    @focusin="updateKeyboard" @focusout="updateKeyboard" @touchstart.passive="startSwipe" @touchmove="moveSwipe" @touchend="endSwipe" @touchcancel="swipe = null" @click.capture="guardSwipeClick">
    <nav class="lanePromptLaneSelector" aria-label="Agent role">
      <button v-for="role in roles" :key="role.id" type="button" class="lanePromptLane" :class="{ active: selected === role.id }" :aria-pressed="selected === role.id" :disabled="busy" :data-testid="`lane-prompt-lane-${role.id}`" @click="selected = role.id">{{ role.label }}</button>
    </nav>
    <p v-if="error && !picker" class="settingsFeedback" role="alert" data-testid="lane-prompt-error">{{ error }}</p>
    <p v-if="message" class="settingsFeedback" role="status" data-testid="lane-prompt-status">{{ message }}</p>
    <template v-if="current">
      <label class="lanePromptField"><span class="settingsBlockTitle">System instructions</span><textarea v-model="current.system_prompt" class="lanePromptTextarea" aria-label="System instructions" data-testid="lane-prompt-editor" maxlength="100000" :disabled="busy" /></label>
      <div class="roleControlsBar settingsBlock">
        <h2 class="settingsBlockTitle">Model settings</h2>
        <div class="settingsList">
          <button v-if="showRuntimeControl" type="button" class="settingsRow" data-testid="role-runtime-select" :disabled="busy" @click="openPicker('runtime')">
            <span class="settingsRowContent">
              <span>Runtime</span>
              <small class="settingsDetail roleRuntimeSummary">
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
          <button type="button" class="settingsRow" data-testid="role-model-select" :disabled="busy" @click="openPicker('model')">
            <span class="settingsRowContent"><span>Model</span><small class="settingsDetail">{{ selectedModel ? (selectedModel.displayName || selectedModel.modelId) : 'Choose an enabled conversation model' }}<template v-if="selectedModel"> · {{ selectedModel.provider }}</template></small></span><span class="settingsChevron" aria-hidden="true">›</span>
          </button>
          <button type="button" class="settingsRow" data-testid="role-effort-select" :disabled="busy" @click="openPicker('effort')">
            <span class="settingsRowContent"><span>Reasoning effort</span><small class="settingsDetail effortLabel">{{ current.reasoning_effort }}</small></span><span class="settingsChevron" aria-hidden="true">›</span>
          </button>
        </div>
        <p class="settingsNote">Model and effort selections save automatically. Instructions are saved separately.</p>
      </div>
      <div class="lanePromptActions">
        <button type="button" class="roleDiscard" data-testid="lane-prompt-reset" :disabled="busy || !dirty" @click="reset">Discard</button>
        <button type="button" class="settingsPrimary" data-testid="lane-prompt-save" :disabled="busy || !dirty || !current.system_prompt.trim()" @click="save">{{ busy ? 'Saving…' : 'Save instructions' }}</button>
      </div>
    </template>
    <SettingsSheet v-if="picker && current" :title="sheetTitle" :busy="busy" test-id="role-selection-sheet" @close="picker = null">
      <p v-if="error" class="settingsFeedback" role="alert">{{ error }}</p>
      <div v-if="picker === 'runtime'" class="settingsBlock settingsList">
        <button
          v-for="agent in runtimes"
          :key="agent.id"
          type="button"
          class="settingsRow"
          :disabled="busy || !agent.ready"
          :aria-pressed="activeRuntimeId === agent.id"
          :data-testid="'role-runtime-' + agent.id"
          @click="choose(agent.id)"
        >
          <span class="settingsRowContent">
            <span class="roleRuntimeTitle">
              <span class="roleRuntimeTitleText">{{ formatRuntimeTitle(agent) }}</span>
              <HostDefaultIcon v-if="agent.id === 'agy'" />
            </span>
            <small v-if="formatRuntimeDetail(agent)" class="settingsDetail">{{ formatRuntimeDetail(agent) }}</small>
          </span>
          <span class="settingsCheckmark" aria-hidden="true">{{ activeRuntimeId === agent.id ? '✓' : '' }}</span>
        </button>
      </div>
      <div v-else-if="picker === 'model'" class="settingsBlock settingsList">
        <button v-for="model in availableModels" :key="model.id" type="button" class="settingsRow" :disabled="busy" :aria-pressed="selectedModel?.id === model.id" :data-testid="'role-model-' + model.id" @click="choose(model.id)">
          <span class="settingsRowContent"><span>{{ model.displayName || model.modelId }}</span><small class="settingsDetail">{{ model.provider }}</small></span>
          <span class="settingsCheckmark" aria-hidden="true">{{ selectedModel?.id === model.id ? '✓' : '' }}</span>
        </button>
      </div>
      <div v-else class="settingsBlock settingsList">
        <button v-for="effort in efforts" :key="effort" type="button" class="settingsRow effortLabel" :disabled="busy" :aria-pressed="current.reasoning_effort === effort" :data-testid="'role-effort-' + effort" @click="choose(effort)">
          <span class="settingsRowContent">{{ effort }}</span><span class="settingsCheckmark" aria-hidden="true">{{ current.reasoning_effort === effort ? '✓' : '' }}</span>
        </button>
      </div>
      <p v-if="picker === 'model' && !availableModels.length" class="settingsNote">Enable conversation models in Models → Chat first. You can still save instructions.</p>
      <p class="settingsNote">Choose a row to save. Cancel keeps the current selection.</p>
    </SettingsSheet>
  </section>
</template>

<style scoped>
.lanePromptPanel { display: flex; flex-direction: column; min-width: 0; min-height: 0; flex: 1; gap: 16px; overflow: auto; padding: 12px 16px; background: var(--settings-background); overscroll-behavior: contain; }
.lanePromptLaneSelector { display: flex; flex: 0 0 auto; gap: 2px; padding: 3px; border-radius: 11px; background: var(--segmented-bg); }
.lanePromptLane { flex: 1; min-width: 0; min-height: 44px; padding: 8px 4px; border: 0; border-radius: 8px; background: none; font-size: 14px; color: inherit; }
.lanePromptLane.active { background: var(--settings-surface); box-shadow: 0 1px 3px #0002; font-weight: 600; }
.roleControlsBar.settingsBlock { margin: 0; flex: 0 0 auto; }
.lanePromptField { display: flex; flex-direction: column; flex: 1 0 auto; min-height: 160px; }
.lanePromptTextarea { width: 100%; flex: 1; min-height: 240px; resize: vertical; box-sizing: border-box; font-size: 16px; line-height: 20px; padding: 12px 16px; border: 0; border-radius: 12px; background: var(--settings-surface); color: var(--settings-text); }
.lanePromptTextarea:focus-visible { outline: 2px solid var(--settings-tint); outline-offset: -2px; }
.settingsRowContent > .roleRuntimeTitle { display: inline-flex; align-items: center; gap: 6px; min-width: 0; }
.roleRuntimeTitleText { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.roleRuntimeSummary { display: inline-flex; align-items: center; gap: 6px; }
.effortLabel { text-transform: capitalize; }
.lanePromptActions { display: flex; flex: 0 0 auto; align-items: center; gap: 12px; position: sticky; bottom: 0; background: var(--settings-background); padding: 8px 0 max(8px, env(safe-area-inset-bottom, 0px)); }
.lanePromptActions .settingsPrimary { width: auto; flex: 1; min-height: 44px; font-size: 16px; }
.roleDiscard { min-height: 44px; padding: 8px 12px; border: 0; background: none; color: var(--settings-tint); font-size: 16px; }
.settingsFeedback { flex: 0 0 auto; margin: 0; }
@media (max-width: 900px) {
  .lanePromptPanel { padding: 8px 12px; gap: 10px; }
  .lanePromptLaneSelector { padding: 2px; border-radius: 9px; }
  .lanePromptLane { min-height: 32px; padding: 4px; border-radius: 7px; }
  .lanePromptTextarea { padding: 10px 12px; }
  .lanePromptPanel--keyboard-open { gap: 4px; padding-block: 4px; }
  .lanePromptPanel--keyboard-open .lanePromptField > span { display: none; }
  .lanePromptPanel--keyboard-open .roleControlsBar { display: none; }
  .lanePromptPanel--keyboard-open .lanePromptField { flex: 1; min-height: 0; }
  .lanePromptPanel--keyboard-open .lanePromptTextarea { flex: 1 1 auto; min-height: 0; }
  .lanePromptPanel--keyboard-open .lanePromptActions { bottom: 0; margin: 6px 0 0; padding: 4px 0; }
  .lanePromptPanel--keyboard-open [role="status"] { display: none; }
}
</style>
