import { isTextInputElement } from "./dom";

type ViewportMetrics = { topPx: number; bottomPx: number; heightPx: number; leftPx: number; widthPx: number };
type InternalViewportMetrics = ViewportMetrics & { standaloneFullHeightPx: number | null };

let standaloneProbeEl: HTMLDivElement | null = null;
type CachedStandaloneProbe = {
  innerWidth: number;
  rawLayoutHeightPx: number;
  safeAreaTopPx: number;
  probeVhHeightPx: number;
};
let cachedStandaloneProbe: CachedStandaloneProbe | null = null;

function isIosStandalone(): boolean {
  return (
    typeof navigator !== "undefined" &&
    (navigator as Navigator & { standalone?: boolean }).standalone === true
  );
}

function isStandaloneDisplayMode(): boolean {
  const matchMediaStandalone =
    typeof window.matchMedia === "function" &&
    (window.matchMedia("(display-mode: standalone)").matches ||
      window.matchMedia("(display-mode: fullscreen)").matches);
  return matchMediaStandalone || isIosStandalone();
}

function invalidateStandaloneProbeCache(): void {
  cachedStandaloneProbe = null;
}

function getStandaloneProbe(): HTMLDivElement | null {
  if (typeof document === "undefined") return null;
  if (standaloneProbeEl?.isConnected) return standaloneProbeEl;
  const root = document.body ?? document.documentElement;
  if (!root) return null;
  const el = document.createElement("div");
  el.setAttribute("aria-hidden", "true");
  el.dataset.adsViewportProbe = "true";
  el.style.cssText =
    "position:fixed;top:0;left:0;width:0;height:100vh;padding-top:env(safe-area-inset-top,0px);box-sizing:border-box;visibility:hidden;pointer-events:none;";
  root.appendChild(el);
  standaloneProbeEl = el;
  return el;
}

function readStandaloneScreenHeightPx(innerWidth: number, innerHeight: number): number {
  const screen = window.screen;
  if (!screen || !Number.isFinite(screen.width) || !Number.isFinite(screen.height)) return 0;
  if (screen.width <= 0 || screen.height <= 0 || !Number.isFinite(innerWidth) || innerWidth <= 0) return 0;
  const portrait = innerHeight >= innerWidth;
  const expectedWidth = portrait
    ? Math.min(screen.width, screen.height)
    : Math.max(screen.width, screen.height);
  const expectedHeight = portrait
    ? Math.max(screen.width, screen.height)
    : Math.min(screen.width, screen.height);
  // Only treat screen height as the full standalone viewport when spanning the full screen
  // width (excludes iPad Split View, Slide Over, and windowed desktop PWAs).
  return Math.abs(innerWidth - expectedWidth) <= 2 ? Math.round(expectedHeight) : 0;
}

function readStandaloneTopInsetDeficit(rawLayoutHeightPx: number): number {
  const innerWidth = window.innerWidth;
  let safeAreaTopPx: number;
  let probeVhHeightPx: number;
  if (
    cachedStandaloneProbe &&
    cachedStandaloneProbe.innerWidth === innerWidth &&
    cachedStandaloneProbe.rawLayoutHeightPx === rawLayoutHeightPx
  ) {
    safeAreaTopPx = cachedStandaloneProbe.safeAreaTopPx;
    probeVhHeightPx = cachedStandaloneProbe.probeVhHeightPx;
  } else {
    const probe = getStandaloneProbe();
    if (!probe) return 0;
    const computed = window.getComputedStyle(probe);
    safeAreaTopPx = Math.max(0, Math.round(Number.parseFloat(computed.paddingTop) || 0));
    const probeRectHeight = safeAreaTopPx > 0 ? probe.getBoundingClientRect().height : 0;
    probeVhHeightPx = Number.isFinite(probeRectHeight) ? Math.round(probeRectHeight) : 0;
    cachedStandaloneProbe = { innerWidth, rawLayoutHeightPx, safeAreaTopPx, probeVhHeightPx };
  }
  if (safeAreaTopPx <= 0) return 0;
  // Restrict the screen.height fallback to iOS Home Screen web apps (navigator.standalone)
  // so non-iOS standalone PWAs with OS navigation bars cannot expand behind system chrome.
  const screenHeightPx = isIosStandalone() ? readStandaloneScreenHeightPx(innerWidth, rawLayoutHeightPx) : 0;
  const candidateFullHeightPx = Math.max(probeVhHeightPx, screenHeightPx);
  const deficit = candidateFullHeightPx - rawLayoutHeightPx;
  return deficit > 0 && deficit <= safeAreaTopPx + 2 ? deficit : 0;
}

function readViewportMetricsInternal(): InternalViewportMetrics {
  const rawLayoutHeightPx = Math.max(1, Math.round(window.innerHeight));
  const standalone = isStandaloneDisplayMode();
  const standaloneDeficitPx = standalone ? readStandaloneTopInsetDeficit(rawLayoutHeightPx) : 0;
  const layoutHeightPx = rawLayoutHeightPx + standaloneDeficitPx;
  const standaloneFullHeightPx = standalone ? layoutHeightPx : null;
  const viewport = window.visualViewport;
  if (!viewport) {
    return {
      topPx: 0,
      bottomPx: 0,
      heightPx: layoutHeightPx,
      leftPx: 0,
      widthPx: window.innerWidth,
      standaloneFullHeightPx,
    };
  }
  const rawTop = Number.isFinite(viewport.offsetTop) ? Math.max(0, viewport.offsetTop) : 0;
  const topPx = Math.round(rawTop);
  // #app is anchored at topPx with this height. Deriving the height from the raw
  // bottom edge (and flooring it) guarantees the app never extends below the visual
  // viewport; any rounding overshoot would push the composer's bottom border under
  // the on-screen keyboard.
  const rawVisualHeight = Number.isFinite(viewport.height) ? viewport.height : rawLayoutHeightPx;
  const rawBottom = rawTop + rawVisualHeight;
  const unzoomed = !Number.isFinite(viewport.scale) || Math.abs(viewport.scale - 1) <= 0.01;
  // In iOS standalone PWAs with black-translucent + viewport-fit=cover, WebKit reports
  // innerHeight and visualViewport.height short by env(safe-area-inset-top) while top: 0
  // starts at the physical top edge. Restore the full height only when no keyboard shrink,
  // vertical pan, or pinch zoom is active.
  const isFullStandaloneViewport =
    standaloneDeficitPx > 0 &&
    topPx === 0 &&
    unzoomed &&
    rawVisualHeight >= rawLayoutHeightPx - 1;
  const heightPx = isFullStandaloneViewport
    ? layoutHeightPx
    : Math.max(1, Math.floor(rawBottom - topPx));
  const bottomPx = Math.max(0, layoutHeightPx - topPx - heightPx);
  const leftPx = Number.isFinite(viewport.offsetLeft) ? Math.max(0, viewport.offsetLeft) : 0;
  const widthPx = Number.isFinite(viewport.width) ? Math.max(1, viewport.width) : window.innerWidth;
  return { topPx, bottomPx, heightPx, leftPx, widthPx, standaloneFullHeightPx };
}

export function readViewportMetrics(): ViewportMetrics {
  const { topPx, bottomPx, heightPx, leftPx, widthPx } = readViewportMetricsInternal();
  return { topPx, bottomPx, heightPx, leftPx, widthPx };
}

type MetricsState = {
  topPx: number;
  bottomPx: number;
  heightPx: number;
  standaloneFullHeightPx: number | null;
};

let lastMetrics: MetricsState = {
  topPx: Number.NaN,
  bottomPx: Number.NaN,
  heightPx: Number.NaN,
  standaloneFullHeightPx: null,
};
function applyViewportVars(): void {
  const next = readViewportMetricsInternal();
  const heightPx = next.heightPx;
  const appTopPx = next.topPx;
  const appBottomPx = next.bottomPx;
  const standaloneFullHeightPx = next.standaloneFullHeightPx;
  if (
    appTopPx === lastMetrics.topPx &&
    appBottomPx === lastMetrics.bottomPx &&
    heightPx === lastMetrics.heightPx &&
    standaloneFullHeightPx === lastMetrics.standaloneFullHeightPx
  ) {
    return;
  }
  if (appTopPx !== lastMetrics.topPx) {
    document.documentElement.style.setProperty("--app-top", `${appTopPx}px`);
  }
  if (appBottomPx !== lastMetrics.bottomPx) {
    document.documentElement.style.setProperty("--app-bottom", `${appBottomPx}px`);
  }
  if (heightPx !== lastMetrics.heightPx) {
    document.documentElement.style.setProperty("--ads-visual-viewport-height", `${heightPx}px`);
  }
  if (standaloneFullHeightPx !== lastMetrics.standaloneFullHeightPx) {
    if (standaloneFullHeightPx !== null) {
      document.documentElement.style.setProperty("--ads-standalone-full-height", `${standaloneFullHeightPx}px`);
    } else {
      document.documentElement.style.removeProperty("--ads-standalone-full-height");
    }
  }
  lastMetrics = { topPx: appTopPx, bottomPx: appBottomPx, heightPx, standaloneFullHeightPx };
}

let heightRaf = 0;
function scheduleApplyViewportVars(): void {
  if (heightRaf) cancelAnimationFrame(heightRaf);
  heightRaf = requestAnimationFrame(() => {
    heightRaf = 0;
    applyViewportVars();
  });
}

function resetWindowScroll(): void {
  if (window.scrollX !== 0 || window.scrollY !== 0) {
    window.scrollTo(0, 0);
  }
  const docEl = document.documentElement;
  if (docEl.scrollLeft !== 0) docEl.scrollLeft = 0;
  if (docEl.scrollTop !== 0) docEl.scrollTop = 0;
  const body = document.body;
  if (body.scrollLeft !== 0) body.scrollLeft = 0;
  if (body.scrollTop !== 0) body.scrollTop = 0;
}

function scheduleBurst(): void {
  invalidateStandaloneProbeCache();
  resetWindowScroll();
  scheduleApplyViewportVars();
  for (const delay of [50, 150, 300, 500, 800, 1200, 1800]) {
    window.setTimeout(scheduleApplyViewportVars, delay);
  }
}

let installed = false;

export function installViewportCssVars(): void {
  if (installed) return;
  installed = true;

  applyViewportVars();
  window.addEventListener("pageshow", scheduleBurst, { passive: true });
  window.addEventListener("resize", scheduleBurst, { passive: true });
  window.addEventListener("orientationchange", scheduleBurst, { passive: true });
  window.addEventListener("scroll", scheduleBurst, { passive: true });
  window.visualViewport?.addEventListener("resize", scheduleBurst, { passive: true });
  window.visualViewport?.addEventListener("scroll", scheduleBurst, { passive: true });
  document.addEventListener(
    "visibilitychange",
    () => {
      if (document.visibilityState === "visible") scheduleBurst();
    },
    { passive: true },
  );
  document.addEventListener(
    "focusin",
    (ev) => {
      if (isTextInputElement(ev.target)) scheduleBurst();
    },
    { passive: true },
  );
  document.addEventListener(
    "focusout",
    (ev) => {
      if (isTextInputElement(ev.target)) scheduleBurst();
    },
    { passive: true },
  );

  // Mobile browsers can omit the final resize after blur or browser toolbar
  // animations. Poll visible pages even after the text field loses focus.
  window.setInterval(() => {
    if (document.visibilityState !== "visible") return;
    applyViewportVars();
  }, 250);
}
