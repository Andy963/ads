import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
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
});
