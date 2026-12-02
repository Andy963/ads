import { mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ApiClient } from "../api/client";
import ModelManager from "../components/ModelManager.vue";
import SettingsSheet from "../components/SettingsSheet.vue";
import { installKeyboardScrollIntoView, scrollFocusedFieldIntoView } from "./keyboardScroll";

function setRect(el: HTMLElement, rect: { top: number; bottom: number; height?: number }): void {
  const height = rect.height ?? rect.bottom - rect.top;
  vi.spyOn(el, "getBoundingClientRect").mockReturnValue({
    x: 0,
    y: rect.top,
    top: rect.top,
    bottom: rect.bottom,
    left: 0,
    right: 360,
    width: 360,
    height,
    toJSON: () => ({}),
  } as DOMRect);
}

describe("keyboardScroll", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    document.body.innerHTML = "";
  });

  it("scrolls an occluded input and its action block into view when the container shrinks", () => {
    const container = document.createElement("div");
    const block = document.createElement("div");
    block.setAttribute("data-keyboard-keep-visible", "");
    const input = document.createElement("input");
    block.appendChild(input);
    container.appendChild(block);
    document.body.appendChild(container);

    container.scrollTop = 40;
    setRect(container, { top: 44, bottom: 320 });
    setRect(input, { top: 340, bottom: 384 });
    setRect(block, { top: 260, bottom: 472 });

    scrollFocusedFieldIntoView(container, input);

    // Visible band is [60, 304]; block bottom (472) is 168px past visibleBottom,
    // which fits without pushing input top (340 - 168 = 172) above visibleTop (60).
    expect(container.scrollTop).toBe(208);
  });

  it("never pushes the focused input above the top edge when the block is taller than the viewport", () => {
    const container = document.createElement("div");
    const block = document.createElement("div");
    block.setAttribute("data-keyboard-keep-visible", "");
    const input = document.createElement("input");
    block.appendChild(input);
    container.appendChild(block);
    document.body.appendChild(container);

    container.scrollTop = 0;
    setRect(container, { top: 44, bottom: 200 });
    setRect(input, { top: 180, bottom: 224 });
    setRect(block, { top: 120, bottom: 420 });

    scrollFocusedFieldIntoView(container, input);

    // Visible band is [60, 184]; maxDelta is 180 - 60 = 120 so input stays at top edge.
    expect(container.scrollTop).toBe(120);
  });

  it("re-aligns the focused input when visualViewport resizes after keyboard opens", () => {
    const viewport = Object.assign(new EventTarget(), {
      height: 800,
      offsetTop: 0,
      width: 390,
      offsetLeft: 0,
    });
    vi.stubGlobal("visualViewport", viewport);

    const container = document.createElement("div");
    const input = document.createElement("input");
    container.appendChild(input);
    document.body.appendChild(container);

    let containerBottom = 740;
    vi.spyOn(container, "getBoundingClientRect").mockImplementation(
      () =>
        ({
          x: 0,
          y: 44,
          top: 44,
          bottom: containerBottom,
          left: 0,
          right: 390,
          width: 390,
          height: containerBottom - 44,
          toJSON: () => ({}),
        }) as DOMRect,
    );
    setRect(input, { top: 460, bottom: 504 });

    const stop = installKeyboardScrollIntoView(container);
    input.focus();
    input.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    vi.advanceTimersByTime(400);
    expect(container.scrollTop).toBe(0);

    // On-screen keyboard shrinks the visual viewport and the scroll container.
    containerBottom = 340;
    viewport.height = 380;
    viewport.dispatchEvent(new Event("resize"));
    vi.advanceTimersByTime(20);

    // Input bottom (504) exceeded visibleBottom (324) by 180px.
    expect(container.scrollTop).toBe(180);
    stop();
  });

  it("clamps visible bounds against window.visualViewport even when container rect stays tall", () => {
    const viewport = Object.assign(new EventTarget(), {
      height: 360,
      offsetTop: 0,
      width: 768,
      offsetLeft: 0,
    });
    vi.stubGlobal("visualViewport", viewport);

    const container = document.createElement("div");
    const input = document.createElement("input");
    container.appendChild(input);
    document.body.appendChild(container);

    container.scrollTop = 0;
    setRect(container, { top: 44, bottom: 720 });
    setRect(input, { top: 420, bottom: 464 });

    scrollFocusedFieldIntoView(container, input);

    // Visual viewport bottom (360) minus 16px edge padding = 344; input bottom (464) exceeds by 120px.
    expect(container.scrollTop).toBe(120);
  });

  it("wires keyboard scroll into ModelManager .settingsBody and SettingsSheet .sheetBody", async () => {
    const viewport = Object.assign(new EventTarget(), {
      height: 800,
      offsetTop: 0,
      width: 390,
      offsetLeft: 0,
    });
    vi.stubGlobal("visualViewport", viewport);

    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") {
          return {
            activeAgentId: "native",
            agents: [{ id: "agy", name: "Antigravity", kind: "agy", ready: false }],
          };
        }
        if (url === "/api/runtimes/agy/accounts") {
          return [
            {
              id: "default",
              agentId: "agy",
              label: "Antigravity",
              isDefault: true,
              authMethod: "oauth-personal",
              hasApiKey: false,
              ready: false,
              status: "authentication_required",
              error: null,
              modelCount: 0,
              loginPending: true,
              authorizationUrl: "https://accounts.google.com/o/oauth2/auth?state=s1",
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

    const manager = mount(ModelManager, {
      attachTo: document.body,
      props: { api: api as unknown as ApiClient, initialSection: "runtimes" },
    });
    await vi.runAllTimersAsync();

    const settingsBody = manager.get(".settingsBody").element as HTMLElement;
    const codeInput = manager.get('[data-testid="agy-login-code-default"]').element as HTMLInputElement;
    setRect(settingsBody, { top: 44, bottom: 340 });
    setRect(codeInput, { top: 400, bottom: 444 });

    codeInput.focus();
    codeInput.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    viewport.height = 380;
    viewport.dispatchEvent(new Event("resize"));
    vi.advanceTimersByTime(20);
    expect(settingsBody.scrollTop).toBeGreaterThan(0);
    manager.unmount();

    // Verify SettingsSheet wires installKeyboardScrollIntoView to .sheetBody.
    viewport.height = 800;
    const sheet = mount(SettingsSheet, {
      attachTo: document.body,
      props: { title: "Edit" },
      slots: { default: '<input data-testid="sheet-test-input" />' },
    });
    await vi.runAllTimersAsync();

    const sheetBody = document.body.querySelector(".sheetBody") as HTMLElement;
    const sheetInput = document.body.querySelector('[data-testid="sheet-test-input"]') as HTMLInputElement;
    setRect(sheetBody, { top: 60, bottom: 320 });
    setRect(sheetInput, { top: 380, bottom: 420 });

    sheetInput.focus();
    sheetInput.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    viewport.height = 360;
    viewport.dispatchEvent(new Event("resize"));
    vi.advanceTimersByTime(20);
    expect(sheetBody.scrollTop).toBeGreaterThan(0);
    sheet.unmount();
  });
});
