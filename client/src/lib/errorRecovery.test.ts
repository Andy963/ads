import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  AUTO_RELOAD_OPT_IN_KEY,
  RELOAD_LOG_KEY,
  errorRecoveryGeneration,
  isAutoReloadRecoveryEnabled,
  notifyRuntimeRenderError,
  resetRuntimeRecoveryForTests,
} from "./errorRecovery";

describe("runtime render error recovery", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    localStorage.clear();
    resetRuntimeRecoveryForTests();
  });

  afterEach(() => {
    resetRuntimeRecoveryForTests();
    vi.restoreAllMocks();
    vi.useRealTimers();
    localStorage.clear();
  });

  it("stays disabled by default without writing storage, reloading, or alerting", () => {
    const reload = vi.fn();
    const alertSpy = vi.spyOn(window, "alert").mockImplementation(() => {});

    expect(isAutoReloadRecoveryEnabled()).toBe(false);
    expect(
      notifyRuntimeRenderError(
        new RangeError("Maximum call stack size exceeded"),
        "component update",
        { reload },
      ),
    ).toBe(false);
    expect(errorRecoveryGeneration.value).toBe(0);
    expect(localStorage.getItem(RELOAD_LOG_KEY)).toBeNull();

    vi.advanceTimersByTime(1000);
    expect(reload).not.toHaveBeenCalled();
    expect(alertSpy).not.toHaveBeenCalled();
  });

  it("ignores non-render errors even when opt-in recovery is enabled", () => {
    localStorage.setItem(AUTO_RELOAD_OPT_IN_KEY, "1");
    const reload = vi.fn();

    expect(isAutoReloadRecoveryEnabled()).toBe(true);
    expect(notifyRuntimeRenderError(new Error("Network timeout"), "event handler", { reload })).toBe(false);
    expect(localStorage.getItem(RELOAD_LOG_KEY)).toBeNull();

    vi.advanceTimersByTime(1000);
    expect(reload).not.toHaveBeenCalled();
  });

  it("schedules a single bounded reload when explicitly opted in and coalesces duplicates", () => {
    localStorage.setItem(AUTO_RELOAD_OPT_IN_KEY, "1");
    const reload = vi.fn();

    expect(
      notifyRuntimeRenderError(
        new RangeError("Maximum call stack size exceeded"),
        "component update",
        { reload },
      ),
    ).toBe(true);
    expect(
      notifyRuntimeRenderError(
        new TypeError("Cannot read properties of null (reading 'parentNode')"),
        "patch",
        { reload },
      ),
    ).toBe(false);
    expect(errorRecoveryGeneration.value).toBe(0);

    const saved = JSON.parse(localStorage.getItem(RELOAD_LOG_KEY) ?? "[]") as number[];
    expect(saved).toHaveLength(1);

    vi.advanceTimersByTime(349);
    expect(reload).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("prunes expired timestamps and enforces the reload limit without blocking alerts", () => {
    const now = Date.now();
    vi.setSystemTime(now);
    localStorage.setItem(AUTO_RELOAD_OPT_IN_KEY, "1");
    localStorage.setItem(
      RELOAD_LOG_KEY,
      JSON.stringify([now - 15 * 60 * 1000, now - 60_000, now - 30_000, now - 5_000]),
    );
    const reload = vi.fn();
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const alertSpy = vi.spyOn(window, "alert").mockImplementation(() => {});

    expect(
      notifyRuntimeRenderError(new TypeError("null is not an object"), "render", { reload }),
    ).toBe(false);

    const pruned = JSON.parse(localStorage.getItem(RELOAD_LOG_KEY) ?? "[]") as number[];
    expect(pruned).toHaveLength(3);
    expect(warnSpy).toHaveBeenCalledTimes(1);
    expect(alertSpy).not.toHaveBeenCalled();

    vi.advanceTimersByTime(1000);
    expect(reload).not.toHaveBeenCalled();
  });

  it("fails closed when recovery log storage is corrupted or unavailable", () => {
    localStorage.setItem(AUTO_RELOAD_OPT_IN_KEY, "1");
    localStorage.setItem(RELOAD_LOG_KEY, '{"bad":true}');
    const reload = vi.fn();

    expect(notifyRuntimeRenderError(new TypeError("null is not an object"), "render", { reload })).toBe(false);

    localStorage.setItem(RELOAD_LOG_KEY, "{not-json");
    expect(notifyRuntimeRenderError(new TypeError("null is not an object"), "render", { reload })).toBe(false);

    vi.advanceTimersByTime(1000);
    expect(reload).not.toHaveBeenCalled();
  });
});
