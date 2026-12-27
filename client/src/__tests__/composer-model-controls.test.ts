import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";

import MainChatComposerPanel from "../components/MainChatComposerPanel.vue";
import ModelBrandIcon from "../components/ModelBrandIcon.vue";
import type { ModelConfig } from "../api/types";
import { resolveModelBrand } from "../lib/modelBrand";

function model(): ModelConfig {
  return {
    id: "m1",
    displayName: "Model One",
    provider: "openai",
    isEnabled: true,
    isDefault: true,
    configJson: { reasoningEfforts: ["medium", "high"] },
  };
}

describe("composer model controls", () => {
  beforeEach(() => {
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(new DOMRect(16, 240, 32, 32));
  });

  afterEach(() => {
    vi.restoreAllMocks();
    document.body.innerHTML = "";
  });

  it("does not render the full-width model selector row and exposes Model & reasoning in the action menu", async () => {
    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        agents: [{ id: "codex", name: "Codex", ready: true }],
        activeAgentId: "codex",
        models: [model()],
        modelId: "m1",
        modelReasoningEffort: "medium",
      },
      attachTo: document.body,
    });

    // Acceptance Criterion: The composer no longer renders the full-width model selector row above the input.
    expect(wrapper.find('[data-testid="composer-model-controls"]').exists()).toBe(false);

    // Open the composer action sheet (+)
    await wrapper.get('[data-testid="composer-actions-toggle"]').trigger("click");
    await wrapper.vm.$nextTick();

    const modelAction = document.body.querySelector('[data-testid="action-model-settings"]') as HTMLButtonElement | null;
    expect(modelAction).not.toBeNull();
    expect(modelAction?.disabled).toBe(false);
    expect(modelAction?.textContent).toContain("Model & reasoning");
    expect(modelAction?.textContent).toContain("Model One · Med");

    // Activating the entry opens the model picker
    modelAction?.click();
    await wrapper.vm.$nextTick();
    expect(document.body.querySelector('[data-testid="model-picker-sheet"]')).not.toBeNull();

    const selector = wrapper.findComponent({ name: "MainChatModelSelectors" });
    selector.vm.$emit("setModel", "m1");
    selector.vm.$emit("setReasoningEffort", "high");
    await wrapper.vm.$nextTick();
    expect(wrapper.emitted("setModel")?.[0]).toEqual(["m1"]);
    expect(wrapper.emitted("setReasoningEffort")?.[0]).toEqual(["high"]);

    // Dismissing the picker restores focus to the trigger
    const doneBtn = document.body.querySelector('[data-testid="model-picker-done"]') as HTMLButtonElement | null;
    doneBtn?.click();
    await wrapper.vm.$nextTick();
    expect(document.activeElement).toBe(wrapper.get('[data-testid="composer-actions-toggle"]').element);

    wrapper.unmount();
    document.body.innerHTML = "";
  });

  it("disables the model action entry while busy or input-locked", async () => {
    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: true,
        inputLocked: false,
        agents: [{ id: "codex", name: "Codex", ready: true }],
        activeAgentId: "codex",
        models: [model()],
        modelId: "m1",
        modelReasoningEffort: "high",
      },
      attachTo: document.body,
    });

    await wrapper.get('[data-testid="composer-actions-toggle"]').trigger("click");
    await wrapper.vm.$nextTick();

    const modelAction = document.body.querySelector('[data-testid="action-model-settings"]') as HTMLButtonElement | null;
    expect(modelAction).not.toBeNull();
    expect(modelAction?.disabled).toBe(true);
    wrapper.unmount();
    document.body.innerHTML = "";
  });

  it("shows an unavailable state when no models exist", async () => {
    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        agents: [{ id: "codex", name: "Codex", ready: true }],
        activeAgentId: "codex",
        models: [],
      },
      attachTo: document.body,
    });
    await wrapper.get('[data-testid="composer-actions-toggle"]').trigger("click");
    await wrapper.vm.$nextTick();
    const summary = document.body.querySelector('[data-testid="action-model-summary"]');
    expect(summary?.textContent).toBe("无可用模型");
    expect(wrapper.get("textarea.composer-input").attributes("placeholder")).toBe("Message...");
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-brand")).toBe("generic");
    wrapper.unmount();
    document.body.innerHTML = "";
  });

  it("keeps Model & reasoning actionable to switch runtimes manually when the active runtime is unavailable", async () => {
    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        agents: [
          { id: "native", name: "Native", ready: true },
          { id: "agy", name: "Antigravity", ready: false, error: "Signed out." },
        ],
        activeAgentId: "agy",
        models: [model()],
        modelId: "agy:gemini-4-neon",
      },
      attachTo: document.body,
    });
    await wrapper.vm.$nextTick();

    expect(wrapper.get("textarea.composer-input").attributes("placeholder")).toBe("Antigravity · 不可用");
    expect(wrapper.emitted("switchAgent")).toBeUndefined();

    await wrapper.get('[data-testid="composer-actions-toggle"]').trigger("click");
    await wrapper.vm.$nextTick();

    const modelAction = document.body.querySelector('[data-testid="action-model-settings"]') as HTMLButtonElement | null;
    expect(modelAction).not.toBeNull();
    expect(modelAction?.disabled).toBe(false);
    expect(document.body.querySelector('[data-testid="action-model-summary"]')?.textContent).toBe("Antigravity · 不可用");

    modelAction?.click();
    await wrapper.vm.$nextTick();
    expect(document.body.querySelector('[data-testid="model-picker-sheet"]')).not.toBeNull();
    const nativeBtn = document.body.querySelector('[data-testid="agent-picker-item-native"]') as HTMLButtonElement | null;
    expect(nativeBtn).not.toBeNull();
    nativeBtn?.click();
    await wrapper.vm.$nextTick();
    expect(wrapper.emitted("switchAgent")).toEqual([["native"]]);

    wrapper.unmount();
    document.body.innerHTML = "";
  });

  it("resolves provider brands for runtimes, providers, and model names", () => {
    expect(resolveModelBrand({ agentId: "agy", provider: "antigravity", modelId: "gemini-4-neon" })).toBe("antigravity");
    expect(resolveModelBrand({ agentId: "agy:work", provider: "google", modelId: "claude-4" })).toBe("antigravity");
    expect(resolveModelBrand({ agentId: "codex", provider: "codex", modelId: "o4-mini" })).toBe("openai");
    expect(resolveModelBrand({ agentId: "native", provider: "OpenAI", modelId: "gpt-5" })).toBe("openai");
    expect(resolveModelBrand({ agentId: "native", provider: "Anthropic", modelId: "claude-sonnet-4" })).toBe("anthropic");
    expect(resolveModelBrand({ agentId: "native", provider: "Google AI", modelId: "gemini-2.5-pro" })).toBe("google");
    expect(resolveModelBrand({ agentId: "native", provider: "DeepSeek", modelId: "deepseek-r1" })).toBe("deepseek");
    expect(resolveModelBrand({ agentId: "native", provider: "OpenRouter", modelId: "anthropic/claude-3.7-sonnet" })).toBe("anthropic");
    expect(resolveModelBrand({ agentId: "native", provider: "Local Gateway", modelId: "my-custom-llm" })).toBe("generic");
  });

  it("renders provider brand icons in the send button and compact placeholders for recognized brands", async () => {
    const nativeOpenAiModel: ModelConfig = {
      id: "m-native-openai",
      modelId: "gpt-5",
      displayName: "GPT-5",
      provider: "OpenAI",
      providerId: "prov-openai",
      isEnabled: true,
      isDefault: true,
      configJson: { reasoningEfforts: ["medium", "high"] },
    };
    const nativeAnthropicModel: ModelConfig = {
      id: "m-native-claude",
      modelId: "claude-sonnet-4",
      displayName: "Claude Sonnet 4",
      provider: "Anthropic",
      providerId: "prov-anthropic",
      isEnabled: true,
      isDefault: false,
      configJson: { reasoningEfforts: ["medium", "high"] },
    };
    const nativeGenericModel: ModelConfig = {
      id: "m-native-custom",
      modelId: "local-llm",
      displayName: "Local LLM",
      provider: "CustomGW",
      providerId: "prov-custom",
      isEnabled: true,
      isDefault: false,
      configJson: { reasoningEfforts: ["medium", "high"] },
    };
    const agyModel: ModelConfig = {
      id: "m-agy",
      modelId: "gemini-4-neon",
      displayName: "Gemini 4 Neon",
      provider: "antigravity",
      isEnabled: true,
      isDefault: true,
      configJson: { allowedAgents: ["agy"], reasoningEfforts: ["high", "xhigh"] },
    };
    const codexModel: ModelConfig = {
      id: "m-codex",
      modelId: "o4-mini",
      displayName: "o4-mini",
      provider: "codex",
      isEnabled: true,
      isDefault: true,
      configJson: { allowedAgents: ["codex"], reasoningEfforts: ["off"] },
    };

    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [],
        pendingImages: [],
        connected: true,
        busy: false,
        agents: [
          { id: "native", name: "Native", ready: true },
          { id: "agy", name: "Antigravity", ready: true },
          { id: "codex", name: "Codex", ready: true },
        ],
        activeAgentId: "agy",
        models: [nativeOpenAiModel, nativeAnthropicModel, nativeGenericModel, agyModel, codexModel],
        modelId: "m-agy",
        modelReasoningEffort: "xhigh",
      },
      attachTo: document.body,
    });
    await wrapper.vm.$nextTick();

    const textarea = wrapper.get("textarea.composer-input");
    const sendBtn = wrapper.get('[data-testid="composer-send-btn"]');
    expect(wrapper.findComponent(ModelBrandIcon).exists()).toBe(true);
    expect(sendBtn.attributes("data-brand")).toBe("antigravity");
    expect(sendBtn.classes()).toContain("sendIcon--branded");
    expect(sendBtn.attributes("data-send-ready")).toBe("false");
    expect(sendBtn.get("svg path").attributes("fill")).toMatch(/^url\(#.+\)$/);
    expect(sendBtn.attributes("title")).toBe("发送（Antigravity · Gemini 4 Neon · XHigh）");
    expect(textarea.attributes("placeholder")).toBe("Gemini 4 Neon · XHigh");

    // Typing a draft flips the branded button into ready state with white icon over the brand fill.
    await textarea.setValue("hello");
    await wrapper.vm.$nextTick();
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-send-ready")).toBe("true");
    expect(wrapper.get('[data-testid="composer-send-btn"] svg path').attributes("fill")).toBe("currentColor");
    await textarea.setValue("");
    await wrapper.vm.$nextTick();
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-send-ready")).toBe("false");
    expect(wrapper.get('[data-testid="composer-send-btn"] svg path').attributes("fill")).toMatch(/^url\(#.+\)$/);

    // Action menu keeps the full provider + model + effort summary.
    await wrapper.get('[data-testid="composer-actions-toggle"]').trigger("click");
    await wrapper.vm.$nextTick();
    expect(document.body.querySelector('[data-testid="action-model-summary"]')?.textContent).toBe(
      "Antigravity · Gemini 4 Neon · XHigh",
    );
    await wrapper.get('[data-testid="composer-actions-toggle"]').trigger("click");
    await wrapper.vm.$nextTick();

    // Native OpenAI shows the OpenAI brand icon and compact placeholder.
    await wrapper.setProps({ activeAgentId: "native", modelId: "m-native-openai", modelReasoningEffort: "high" });
    await wrapper.vm.$nextTick();
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-brand")).toBe("openai");
    expect(textarea.attributes("placeholder")).toBe("GPT-5 · High");

    // Native Anthropic shows the Anthropic brand icon and compact placeholder.
    await wrapper.setProps({ activeAgentId: "native", modelId: "m-native-claude", modelReasoningEffort: "medium" });
    await wrapper.vm.$nextTick();
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-brand")).toBe("anthropic");
    expect(textarea.attributes("placeholder")).toBe("Claude Sonnet 4 · Med");

    // Unrecognized custom provider falls back to generic arrow and keeps provider prefix in placeholder.
    await wrapper.setProps({ activeAgentId: "native", modelId: "m-native-custom", modelReasoningEffort: "high" });
    await wrapper.vm.$nextTick();
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-brand")).toBe("generic");
    expect(wrapper.get('[data-testid="composer-send-btn"]').classes()).not.toContain("sendIcon--branded");
    expect(textarea.attributes("placeholder")).toBe("CustomGW · Local LLM · High");

    // Codex with reasoning disabled shows OpenAI icon and omits effort suffix.
    await wrapper.setProps({ activeAgentId: "codex", modelId: "m-codex", modelReasoningEffort: "off" });
    await wrapper.vm.$nextTick();
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-brand")).toBe("openai");
    expect(textarea.attributes("placeholder")).toBe("o4-mini");

    // Busy state swaps send icon to stop icon while preserving the compact placeholder.
    await wrapper.setProps({ busy: true });
    await wrapper.vm.$nextTick();
    expect(wrapper.find('[data-testid="composer-send-btn"]').exists()).toBe(false);
    expect(wrapper.find(".stopIcon").exists()).toBe(true);
    expect(textarea.attributes("placeholder")).toBe("o4-mini");

    // Disconnected state falls back to the generic arrow and neutral placeholder.
    await wrapper.setProps({ connected: false, busy: false });
    await wrapper.vm.$nextTick();
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-brand")).toBe("generic");
    expect(textarea.attributes("placeholder")).toBe("Message...");

    // Single-runtime Codex setup shows OpenAI icon and compact placeholder.
    await wrapper.setProps({
      connected: true,
      agents: [{ id: "codex", name: "Codex", ready: true }],
      activeAgentId: "codex",
      models: [model()],
      modelId: "m1",
      modelReasoningEffort: "medium",
    });
    await wrapper.vm.$nextTick();
    expect(wrapper.get('[data-testid="composer-send-btn"]').attributes("data-brand")).toBe("openai");
    expect(textarea.attributes("placeholder")).toBe("Model One · Med");

    wrapper.unmount();
    document.body.innerHTML = "";
  });
});
