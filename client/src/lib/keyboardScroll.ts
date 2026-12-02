import { isTextInputElement } from "./dom";
import { readViewportMetrics } from "./viewport";

const EDGE_PADDING_PX = 16;
const FOLLOW_UP_DELAYS_MS = [120, 320];

export function scrollFocusedFieldIntoView(container: HTMLElement, target: HTMLElement): void {
  if (!container.isConnected || !target.isConnected || !container.contains(target)) return;
  const containerRect = container.getBoundingClientRect();
  const targetRect = target.getBoundingClientRect();
  if (containerRect.height <= 0 || targetRect.height <= 0) return;

  const viewport = readViewportMetrics();
  const visibleTop = Math.max(containerRect.top, viewport.topPx) + EDGE_PADDING_PX;
  const visibleBottom =
    Math.min(containerRect.bottom, viewport.topPx + viewport.heightPx) - EDGE_PADDING_PX;
  if (visibleBottom <= visibleTop) return;

  let desiredBottom = targetRect.bottom;
  const keepBlock = target.closest<HTMLElement>("[data-keyboard-keep-visible]");
  if (keepBlock && container.contains(keepBlock)) {
    const blockRect = keepBlock.getBoundingClientRect();
    const maxRevealBottom = targetRect.top + (visibleBottom - visibleTop);
    desiredBottom = Math.min(Math.max(targetRect.bottom, blockRect.bottom), maxRevealBottom);
  }

  let delta = 0;
  if (targetRect.top < visibleTop) {
    delta = targetRect.top - visibleTop;
  } else if (desiredBottom > visibleBottom) {
    delta = desiredBottom - visibleBottom;
    const maxDelta = Math.max(0, targetRect.top - visibleTop);
    delta = Math.min(delta, maxDelta);
  }

  if (Math.abs(delta) >= 1) {
    container.scrollTop = Math.max(0, container.scrollTop + delta);
  }
}

export function installKeyboardScrollIntoView(container: HTMLElement): () => void {
  let focusedTarget: HTMLElement | null = null;
  let rafId = 0;
  const timers = new Set<number>();

  const clearScheduled = (): void => {
    if (rafId) {
      cancelAnimationFrame(rafId);
      rafId = 0;
    }
    for (const id of timers) {
      window.clearTimeout(id);
    }
    timers.clear();
  };

  const runAlign = (): void => {
    if (!focusedTarget || !focusedTarget.isConnected || !container.contains(focusedTarget)) {
      focusedTarget = null;
      return;
    }
    if (document.activeElement && document.activeElement !== focusedTarget) {
      if (isTextInputElement(document.activeElement) && container.contains(document.activeElement)) {
        focusedTarget = document.activeElement as HTMLElement;
      } else {
        focusedTarget = null;
        return;
      }
    }
    scrollFocusedFieldIntoView(container, focusedTarget);
  };

  const scheduleAlign = (): void => {
    clearScheduled();
    rafId = requestAnimationFrame(() => {
      rafId = 0;
      runAlign();
    });
    for (const delay of FOLLOW_UP_DELAYS_MS) {
      const id = window.setTimeout(() => {
        timers.delete(id);
        runAlign();
      }, delay);
      timers.add(id);
    }
  };

  const onFocusIn = (event: FocusEvent): void => {
    if (!isTextInputElement(event.target)) return;
    focusedTarget = event.target as HTMLElement;
    scheduleAlign();
  };

  const onFocusOut = (): void => {
    const id = window.setTimeout(() => {
      timers.delete(id);
      if (isTextInputElement(document.activeElement) && container.contains(document.activeElement)) {
        focusedTarget = document.activeElement as HTMLElement;
        return;
      }
      focusedTarget = null;
      clearScheduled();
    }, 0);
    timers.add(id);
  };

  const onViewportChange = (): void => {
    if (!focusedTarget) return;
    scheduleAlign();
  };

  container.addEventListener("focusin", onFocusIn, { passive: true });
  container.addEventListener("focusout", onFocusOut, { passive: true });
  window.addEventListener("resize", onViewportChange, { passive: true });
  window.visualViewport?.addEventListener("resize", onViewportChange, { passive: true });
  window.visualViewport?.addEventListener("scroll", onViewportChange, { passive: true });

  return () => {
    clearScheduled();
    container.removeEventListener("focusin", onFocusIn);
    container.removeEventListener("focusout", onFocusOut);
    window.removeEventListener("resize", onViewportChange);
    window.visualViewport?.removeEventListener("resize", onViewportChange);
    window.visualViewport?.removeEventListener("scroll", onViewportChange);
  };
}
