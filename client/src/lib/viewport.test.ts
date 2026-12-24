import fs from "node:fs";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

type ListenerRegistration = {
  target: EventTarget;
  type: string;
  listener: EventListenerOrEventListenerObject;
  options?: boolean | AddEventListenerOptions;
};

describe("chat visual viewport anchoring", () => {
  let viewport: EventTarget & { height: number; offsetTop: number; scale?: number };
  let input: HTMLTextAreaElement;
  let originalRootStyle: string | null;
  const listeners: ListenerRegistration[] = [];

  function trackListeners(target: EventTarget): void {
    const addEventListener = target.addEventListener.bind(target);
    vi.spyOn(target, "addEventListener").mockImplementation((type, listener, options) => {
      if (listener) listeners.push({ target, type, listener, options });
      addEventListener(type, listener, options);
    });
  }

  function cssVariable(name: string): string {
    return document.documentElement.style.getPropertyValue(name);
  }

  function updateViewport(height: number, offsetTop: number, eventType = "resize"): void {
    viewport.height = height;
    viewport.offsetTop = offsetTop;
    viewport.dispatchEvent(new Event(eventType));
    vi.advanceTimersByTime(32);
  }

  beforeEach(() => {
    vi.resetModules();
    vi.useFakeTimers();
    originalRootStyle = document.documentElement.getAttribute("style");
    viewport = Object.assign(new EventTarget(), { height: 844, offsetTop: 0 });
    vi.stubGlobal("visualViewport", viewport);
    vi.stubGlobal("innerHeight", 844);
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    trackListeners(window);
    trackListeners(document);
    input = document.createElement("textarea");
    document.body.appendChild(input);
  });

  afterEach(() => {
    for (const { target, type, listener, options } of listeners.splice(0)) {
      target.removeEventListener(type, listener, options);
    }
    input.remove();
    for (const probe of document.querySelectorAll("[data-ads-viewport-probe]")) {
      probe.remove();
    }
    delete (navigator as Navigator & { standalone?: boolean }).standalone;
    if (originalRootStyle === null) document.documentElement.removeAttribute("style");
    else document.documentElement.setAttribute("style", originalRootStyle);
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("tracks keyboard panning even when only a viewport scroll event fires", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    input.focus();
    updateViewport(440, 0);
    updateViewport(440, 120, "scroll");

    expect(cssVariable("--app-top")).toBe("120px");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("440px");
    expect(cssVariable("--app-bottom")).toBe("284px");
  });

  it("floors fractional viewport heights so #app never extends below the visual viewport", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    input.focus();
    updateViewport(440.7, 0);

    expect(cssVariable("--app-top")).toBe("0px");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("440px");
    expect(cssVariable("--app-bottom")).toBe("404px");
  });

  it("keeps the app bottom edge inside the visual viewport when panning is fractional", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    input.focus();
    updateViewport(440, 120.6);

    // Raw visual viewport spans [120.6, 560.6]; rounding the top up to 121 must not
    // push the bottom edge (121 + height) past 560.6.
    expect(cssVariable("--app-top")).toBe("121px");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("439px");
    expect(cssVariable("--app-bottom")).toBe("284px");
  });

  it("preserves the viewport offset after blur until the keyboard finishes closing", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    input.focus();
    updateViewport(440, 120);
    input.blur();
    vi.advanceTimersByTime(32);

    expect(cssVariable("--app-top")).toBe("120px");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("440px");
    expect(cssVariable("--app-bottom")).toBe("284px");

    updateViewport(844, 0);
    expect(cssVariable("--app-top")).toBe("0px");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("844px");
    expect(cssVariable("--app-bottom")).toBe("0px");
  });

  it("recovers after keyboard dismissal without a resize event while input remains focused", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    input.focus();
    updateViewport(440, 120);
    vi.advanceTimersByTime(2000);

    viewport.height = 844;
    viewport.offsetTop = 0;
    vi.advanceTimersByTime(250);
    expect(cssVariable("--app-top")).toBe("0px");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("844px");
  });

  it("recovers after blur when the keyboard closes after the event burst without a resize event", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    input.focus();
    updateViewport(440, 120);
    input.blur();
    vi.advanceTimersByTime(2500);

    viewport.height = 844;
    viewport.offsetTop = 0;
    vi.advanceTimersByTime(250);

    expect(document.activeElement).not.toBe(input);
    expect(cssVariable("--app-top")).toBe("0px");
    expect(cssVariable("--app-bottom")).toBe("0px");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("844px");
    expect(cssVariable("--app-bottom")).toBe("0px");
  });

  it("tracks silent browser viewport changes when no input is focused", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();

    viewport.height = 780;
    vi.advanceTimersByTime(250);
    expect(cssVariable("--ads-visual-viewport-height")).toBe("780px");

    viewport.height = 844;
    vi.advanceTimersByTime(250);
    expect(cssVariable("--ads-visual-viewport-height")).toBe("844px");
  });

  it("does not rewrite layout styles when fallback polling reads unchanged metrics", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    const setProperty = vi.spyOn(document.documentElement.style, "setProperty");

    vi.advanceTimersByTime(1000);
    expect(setProperty).not.toHaveBeenCalled();
  });

  it("suspends fallback polling in the background and refreshes when the page becomes visible", async () => {
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();

    viewport.height = 780;
    vi.advanceTimersByTime(1000);
    expect(cssVariable("--ads-visual-viewport-height")).toBe("844px");

    visibility.mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    vi.advanceTimersByTime(32);
    expect(cssVariable("--ads-visual-viewport-height")).toBe("780px");
  });

  it("refreshes immediately when a page is restored from the back-forward cache", async () => {
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();

    viewport.height = 780;
    window.dispatchEvent(new Event("pageshow"));
    vi.advanceTimersByTime(32);
    expect(cssVariable("--ads-visual-viewport-height")).toBe("780px");
  });

  it("uses the layout viewport when the visual viewport API is unavailable", async () => {
    vi.stubGlobal("visualViewport", undefined);
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    expect(cssVariable("--app-top")).toBe("0px");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("844px");

    vi.stubGlobal("innerHeight", 440);
    window.dispatchEvent(new Event("resize"));
    vi.advanceTimersByTime(32);
    expect(cssVariable("--ads-visual-viewport-height")).toBe("440px");
  });

  function stubStandaloneEnvironment(options: {
    standalone: boolean;
    iosStandalone?: boolean;
    safeAreaTopPx: number;
    probeVhHeightPx: number;
    innerWidth: number;
    innerHeight: number;
    screenWidth: number;
    screenHeight: number;
  }): { getBoundingClientRectSpy: ReturnType<typeof vi.spyOn> } {
    vi.stubGlobal("innerWidth", options.innerWidth);
    vi.stubGlobal("innerHeight", options.innerHeight);
    vi.stubGlobal("screen", { width: options.screenWidth, height: options.screenHeight });
    vi.stubGlobal("matchMedia", (query: string) => ({
      matches: options.standalone && query.includes("standalone"),
      media: query,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    }));
    Object.defineProperty(navigator, "standalone", {
      value: options.iosStandalone ?? false,
      configurable: true,
    });
    const nativeGetComputedStyle = window.getComputedStyle.bind(window);
    vi.spyOn(window, "getComputedStyle").mockImplementation((el: Element) => {
      const style = nativeGetComputedStyle(el);
      if (el instanceof HTMLElement && el.dataset.adsViewportProbe === "true") {
        return new Proxy(style, {
          get(target, prop) {
            if (prop === "paddingTop") return `${options.safeAreaTopPx}px`;
            const value = Reflect.get(target, prop);
            return typeof value === "function" ? value.bind(target) : value;
          },
        });
      }
      return style;
    });
    const nativeRect = Element.prototype.getBoundingClientRect;
    const getBoundingClientRectSpy = vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
      if (this instanceof HTMLElement && this.dataset.adsViewportProbe === "true") {
        return {
          top: 0,
          left: 0,
          right: 0,
          bottom: options.probeVhHeightPx,
          width: 0,
          height: options.probeVhHeightPx,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      }
      return nativeRect.call(this);
    });
    return { getBoundingClientRectSpy };
  }

  it("compensates iOS standalone top-inset height deficit when keyboard is closed, caches steady-state probe reads, and preserves keyboard clamping", async () => {
    const { getBoundingClientRectSpy } = stubStandaloneEnvironment({
      standalone: true,
      iosStandalone: true,
      safeAreaTopPx: 59,
      probeVhHeightPx: 852,
      innerWidth: 393,
      innerHeight: 793,
      screenWidth: 393,
      screenHeight: 852,
    });
    viewport.height = 793;
    viewport.offsetTop = 0;
    viewport.scale = 1;

    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();

    expect(cssVariable("--ads-visual-viewport-height")).toBe("852px");
    expect(cssVariable("--ads-standalone-full-height")).toBe("852px");
    expect(cssVariable("--app-top")).toBe("0px");
    expect(cssVariable("--app-bottom")).toBe("0px");

    // Steady-state 250ms polling reuses cached probe measurements without forcing layout.
    getBoundingClientRectSpy.mockClear();
    vi.advanceTimersByTime(1000);
    expect(getBoundingClientRectSpy).not.toHaveBeenCalled();

    // Keyboard opens: #app must clamp to visualViewport height so composer never sits behind keyboard.
    input.focus();
    updateViewport(457, 0);
    expect(cssVariable("--ads-visual-viewport-height")).toBe("457px");
    expect(cssVariable("--ads-standalone-full-height")).toBe("852px");
    expect(cssVariable("--app-top")).toBe("0px");
    expect(cssVariable("--app-bottom")).toBe("395px");

    // Keyboard pans vertically.
    updateViewport(457, 60, "scroll");
    expect(cssVariable("--ads-visual-viewport-height")).toBe("457px");
    expect(cssVariable("--app-top")).toBe("60px");
    expect(cssVariable("--app-bottom")).toBe("335px");

    // Keyboard dismisses: full standalone height restores seamlessly.
    input.blur();
    updateViewport(793, 0);
    expect(cssVariable("--ads-visual-viewport-height")).toBe("852px");
    expect(cssVariable("--app-top")).toBe("0px");
    expect(cssVariable("--app-bottom")).toBe("0px");
  });

  it("falls back to screen height via navigator.standalone even when matchMedia is false and 100vh probe is short", async () => {
    stubStandaloneEnvironment({
      standalone: false,
      iosStandalone: true,
      safeAreaTopPx: 59,
      probeVhHeightPx: 793,
      innerWidth: 393,
      innerHeight: 793,
      screenWidth: 393,
      screenHeight: 852,
    });
    viewport.height = 793;
    viewport.offsetTop = 0;

    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();

    expect(cssVariable("--ads-visual-viewport-height")).toBe("852px");
    expect(cssVariable("--ads-standalone-full-height")).toBe("852px");
    expect(cssVariable("--app-bottom")).toBe("0px");
  });

  it("does not apply screen height fallback on non-iOS standalone PWAs when 100vh matches layout height", async () => {
    stubStandaloneEnvironment({
      standalone: true,
      iosStandalone: false,
      safeAreaTopPx: 59,
      probeVhHeightPx: 793,
      innerWidth: 393,
      innerHeight: 793,
      screenWidth: 393,
      screenHeight: 852,
    });
    viewport.height = 793;
    viewport.offsetTop = 0;

    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();

    expect(cssVariable("--ads-visual-viewport-height")).toBe("793px");
    expect(cssVariable("--ads-standalone-full-height")).toBe("793px");
  });

  it("does not overshoot when standalone viewport already matches full screen", async () => {
    stubStandaloneEnvironment({
      standalone: true,
      safeAreaTopPx: 59,
      probeVhHeightPx: 852,
      innerWidth: 393,
      innerHeight: 852,
      screenWidth: 393,
      screenHeight: 852,
    });
    viewport.height = 852;
    viewport.offsetTop = 0;
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    expect(cssVariable("--ads-visual-viewport-height")).toBe("852px");
    expect(cssVariable("--ads-standalone-full-height")).toBe("852px");
    expect(cssVariable("--app-bottom")).toBe("0px");
  });

  it("does not expand past visual viewport during standalone pinch zoom", async () => {
    viewport.height = 793;
    viewport.offsetTop = 0;
    viewport.scale = 1.5;
    stubStandaloneEnvironment({
      standalone: true,
      safeAreaTopPx: 59,
      probeVhHeightPx: 852,
      innerWidth: 393,
      innerHeight: 793,
      screenWidth: 393,
      screenHeight: 852,
    });
    const { readViewportMetrics } = await import("./viewport");
    expect(readViewportMetrics().heightPx).toBe(793);
  });

  it("excludes narrower standalone split-view windows from screen height fallback", async () => {
    viewport.height = 1342;
    viewport.offsetTop = 0;
    viewport.scale = 1;
    stubStandaloneEnvironment({
      standalone: true,
      iosStandalone: true,
      safeAreaTopPx: 24,
      probeVhHeightPx: 1342,
      innerWidth: 500,
      innerHeight: 1342,
      screenWidth: 1024,
      screenHeight: 1366,
    });
    const { readViewportMetrics } = await import("./viewport");
    expect(readViewportMetrics().heightPx).toBe(1342);
  });

  it("leaves non-standalone browser tabs untouched and omits standalone full-height var", async () => {
    viewport.height = 793;
    viewport.offsetTop = 0;
    stubStandaloneEnvironment({
      standalone: false,
      safeAreaTopPx: 59,
      probeVhHeightPx: 852,
      innerWidth: 393,
      innerHeight: 793,
      screenWidth: 393,
      screenHeight: 852,
    });
    const { installViewportCssVars } = await import("./viewport");
    installViewportCssVars();
    expect(cssVariable("--ads-visual-viewport-height")).toBe("793px");
    expect(cssVariable("--ads-standalone-full-height")).toBe("");
  });

  it("keeps mobile Settings edge-to-edge without rounded bottom corners and preserves standalone shell height cascade", () => {
    const appCss = fs.readFileSync(path.resolve(__dirname, "../App.css"), "utf8");
    const globalCss = fs.readFileSync(path.resolve(__dirname, "../global.css"), "utf8");
    const indexHtml = fs.readFileSync(path.resolve(__dirname, "../../index.html"), "utf8");
    expect(appCss).toMatch(/\.mobileMainPanel\s*:deep\(\.modelManager\)[^{]*\{[^}]*border-radius:\s*0;/s);
    expect(indexHtml).toContain("height: var(--ads-standalone-full-height, 100vh);");
    expect(indexHtml).toContain("height: var(--ads-visual-viewport-height, 100vh);");
    expect(globalCss).not.toMatch(/html\s*,\s*body\s*\{[^}]*\bheight\s*:/s);
  });
});
