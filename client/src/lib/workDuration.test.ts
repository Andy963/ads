import { describe, expect, it } from "vitest";

import {
  computeTurnElapsedMs,
  formatTurnTimingLabel,
  formatWorkDuration,
  parseTurnTimingFromHistoryKind,
} from "./workDuration";

describe("workDuration", () => {
  it("formats settled durations with ms, tenths under 10s, rounded seconds, minutes, and hours", () => {
    expect(formatWorkDuration(-500)).toBe("1ms");
    expect(formatWorkDuration(0)).toBe("1ms");
    expect(formatWorkDuration(42)).toBe("42ms");
    expect(formatWorkDuration(999)).toBe("999ms");
    expect(formatWorkDuration(999.6)).toBe("1.0s");
    expect(formatWorkDuration(1000)).toBe("1.0s");
    expect(formatWorkDuration(1240)).toBe("1.2s");
    expect(formatWorkDuration(9949)).toBe("9.9s");
    expect(formatWorkDuration(9950)).toBe("10s");
    expect(formatWorkDuration(10_000)).toBe("10s");
    expect(formatWorkDuration(59_499)).toBe("59s");
    expect(formatWorkDuration(59_500)).toBe("1m 0s");
    expect(formatWorkDuration(2_371_000)).toBe("39m 31s");
    expect(formatWorkDuration(3_599_499)).toBe("59m 59s");
    expect(formatWorkDuration(3_599_500)).toBe("1h 0m 0s");
    expect(formatWorkDuration(3_661_000)).toBe("1h 1m 1s");
  });

  it("formats live ticking durations in whole floored seconds", () => {
    expect(formatWorkDuration(-100, { live: true })).toBe("0s");
    expect(formatWorkDuration(0, { live: true })).toBe("0s");
    expect(formatWorkDuration(999, { live: true })).toBe("0s");
    expect(formatWorkDuration(1_000, { live: true })).toBe("1s");
    expect(formatWorkDuration(59_999, { live: true })).toBe("59s");
    expect(formatWorkDuration(60_000, { live: true })).toBe("1m 0s");
    expect(formatWorkDuration(3_665_900, { live: true })).toBe("1h 1m 5s");
  });

  it("applies serverClockOffsetMs and clamps negative skew to 0 while running", () => {
    const running = { startedAt: 100_000, status: "running" as const };
    // Client clock 5s behind server -> +5000ms offset.
    expect(computeTurnElapsedMs(running, 102_000, 5_000)).toBe(7_000);
    // Client clock 10s ahead of server -> -10000ms offset -> clamped to 0.
    expect(computeTurnElapsedMs(running, 105_000, -10_000)).toBe(0);
    // Missing startedAt returns null so queued prompts never show a timer.
    expect(computeTurnElapsedMs({ status: "running" }, 105_000, 0)).toBeNull();
  });

  it("renders localized labels for running, completed, stopped, and failed turns", () => {
    const running = { startedAt: 10_000, status: "running" as const };
    expect(formatTurnTimingLabel(running, 15_400, 0, "en-US")).toBe("Working for 5s");
    expect(formatTurnTimingLabel(running, 15_400, 0, "zh-CN")).toBe("已运行 5s");

    const completed = { startedAt: 10_000, completedAt: 2_381_000, elapsedMs: 2_371_000, status: "completed" as const };
    expect(formatTurnTimingLabel(completed, 9_999_999, 0, "en-US")).toBe("Worked for 39m 31s");
    expect(formatTurnTimingLabel(completed, 9_999_999, 0, "zh-CN")).toBe("工作了 39m 31s");

    const stopped = { startedAt: 10_000, completedAt: 14_200, elapsedMs: 4_200, status: "stopped" as const };
    expect(formatTurnTimingLabel(stopped, 9_999_999, 0, "en-US")).toBe("Stopped after 4.2s");
    expect(formatTurnTimingLabel(stopped, 9_999_999, 0, "zh-CN")).toBe("已停止（用时 4.2s）");

    const failed = { startedAt: 10_000, completedAt: 10_350, elapsedMs: 350, status: "failed" as const };
    expect(formatTurnTimingLabel(failed, 9_999_999, 0, "en-US")).toBe("Failed after 350ms");
    expect(formatTurnTimingLabel(failed, 9_999_999, 0, "zh-CN")).toBe("失败（用时 350ms）");
  });

  it("parses settled and active turn timing from history kind and omits legacy entries", () => {
    expect(
      parseTurnTimingFromHistoryKind(
        "client_message_id:cm-1;prompt_meta:agent=codex,started_at=1000,completed_at=4500,outcome=completed",
      ),
    ).toEqual({
      startedAt: 1000,
      completedAt: 4500,
      elapsedMs: 3500,
      status: "completed",
    });

    expect(
      parseTurnTimingFromHistoryKind(
        "client_message_id:cm-2;prompt_meta:started_at=1000,completed_at=2200,outcome=stopped",
      ),
    ).toEqual({
      startedAt: 1000,
      completedAt: 2200,
      elapsedMs: 1200,
      status: "stopped",
    });

    // Incomplete started_at only becomes running when explicitly allowed (active tail turn).
    expect(
      parseTurnTimingFromHistoryKind("client_message_id:cm-3;prompt_meta:started_at=5000"),
    ).toBeUndefined();
    expect(
      parseTurnTimingFromHistoryKind("client_message_id:cm-3;prompt_meta:started_at=5000", { allowRunning: true }),
    ).toEqual({
      startedAt: 5000,
      status: "running",
    });

    // Legacy entries without timing fields return undefined.
    expect(
      parseTurnTimingFromHistoryKind("client_message_id:legacy;prompt_meta:agent=codex,model=gpt-5"),
    ).toBeUndefined();
  });
});
