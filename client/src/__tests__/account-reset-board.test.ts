import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { config, flushPromises, mount } from "@vue/test-utils";
import AccountResetBoard from "../components/AccountResetBoard.vue";
import AntigravityAccountsPanel from "../components/AntigravityAccountsPanel.vue";
import type { AccountResetRecord, AgyAccountView, RuntimesSnapshot } from "../api/types";
import {
  evaluateAccountResetRecord,
  formatCountdown,
  parseDateTimeLocalInput,
  parseRelativeDurationMs,
  projectDurationToMinuteCeil,
  recordMatchesActiveAgyEmail,
  sortAccountResetItems,
  summarizeAccountResetBoard,
  toDateTimeLocalInput,
} from "../lib/accountResetBoard";

const BASE_NOW = Date.parse("2026-12-29T06:00:00.000Z");

function makeRecord(overrides: Partial<AccountResetRecord> = {}): AccountResetRecord {
  return {
    id: overrides.id ?? "rec-1",
    name: overrides.name ?? "Main AGY",
    provider: overrides.provider ?? "agy",
    accountEmail: overrides.accountEmail ?? "alice@example.com",
    note: overrides.note ?? "",
    fiveHourResetAt: overrides.fiveHourResetAt ?? null,
    fiveHourExhausted: overrides.fiveHourExhausted ?? false,
    weeklyResetAt: overrides.weeklyResetAt ?? null,
    weeklyExhausted: overrides.weeklyExhausted ?? false,
    agyQuota: overrides.agyQuota ?? null,
    lastSyncedAt: overrides.lastSyncedAt ?? null,
    createdAt: overrides.createdAt ?? BASE_NOW - 60_000,
    updatedAt: overrides.updatedAt ?? BASE_NOW - 30_000,
  };
}

describe("accountResetBoard pure helpers", () => {
  it("parses valid relative duration strings and rejects malformed or out-of-range inputs", () => {
    expect(parseRelativeDurationMs("45m")).toBe(45 * 60_000);
    expect(parseRelativeDurationMs("2h30m")).toBe((2 * 60 + 30) * 60_000);
    expect(parseRelativeDurationMs("3d 4h 15m")).toBe(((3 * 24 + 4) * 60 + 15) * 60_000);
    expect(parseRelativeDurationMs("2h27m41s")).toBe((2 * 3600 + 27 * 60 + 41) * 1_000);

    expect(parseRelativeDurationMs("")).toBeNull();
    expect(parseRelativeDurationMs("0m")).toBeNull();
    expect(parseRelativeDurationMs("2h foo")).toBeNull();
    expect(parseRelativeDurationMs("-5h")).toBeNull();
    expect(parseRelativeDurationMs("40d")).toBeNull();
  });

  it("formats countdown strings cleanly across minute, hour, and day boundaries", () => {
    expect(formatCountdown(0)).toBe("now");
    expect(formatCountdown(20_000)).toBe("<1m");
    expect(formatCountdown(45 * 60_000)).toBe("45m");
    expect(formatCountdown((2 * 60 + 15) * 60_000)).toBe("2h 15m");
    expect(formatCountdown((3 * 24 + 4) * 60 * 60_000)).toBe("3d 4h");
  });

  it("round-trips local datetime-local strings without timezone drift", () => {
    const sample = new Date(2026, 11, 29, 16, 45, 0, 0).getTime();
    const formatted = toDateTimeLocalInput(sample);
    expect(formatted).toBe("2026-12-29T16:45");
    expect(parseDateTimeLocalInput(formatted)).toBe(sample);
    expect(parseDateTimeLocalInput("2026-02-31T10:00")).toBeNull();
    expect(parseDateTimeLocalInput("invalid")).toBeNull();
  });

  it("gives weekly exhaustion precedence over an elapsed 5h reset window", () => {
    const weeklyBlocked = makeRecord({
      id: "weekly-blocked",
      fiveHourResetAt: BASE_NOW - 10 * 60_000,
      fiveHourExhausted: true,
      weeklyResetAt: BASE_NOW + 3 * 24 * 60 * 60_000,
      weeklyExhausted: true,
    });
    const evaluated = evaluateAccountResetRecord(weeklyBlocked, BASE_NOW);
    expect(evaluated.overall).toBe("weekly_cooling");
    expect(evaluated.sortGroup).toBe(2);
    expect(evaluated.fiveHour.kind).toBe("reset_elapsed");
    expect(evaluated.weekly.kind).toBe("cooling");
    expect(evaluated.blockingResetAt).toBe(weeklyBlocked.weeklyResetAt);

    // Once 5h reset elapses while weekly still has remaining quota, account becomes reset_ready.
    const fiveHourRecovered = makeRecord({
      id: "5h-recovered",
      fiveHourResetAt: BASE_NOW - 60_000,
      fiveHourExhausted: true,
      weeklyResetAt: BASE_NOW + 3 * 24 * 60 * 60_000,
      weeklyExhausted: false,
    });
    const recoveredEval = evaluateAccountResetRecord(fiveHourRecovered, BASE_NOW);
    expect(recoveredEval.overall).toBe("reset_ready");
    expect(recoveredEval.sortGroup).toBe(0);
    expect(recoveredEval.blockingResetAt).toBeNull();
  });

  it("sorts ready/reset accounts first, then soonest 5h recovery, then weekly cooldown", () => {
    const items = sortAccountResetItems(
      [
        makeRecord({
          id: "weekly-late",
          name: "Weekly Late",
          weeklyResetAt: BASE_NOW + 5 * 24 * 3600_000,
          weeklyExhausted: true,
        }),
        makeRecord({
          id: "5h-later",
          name: "5h Later",
          fiveHourResetAt: BASE_NOW + 4 * 3600_000,
          fiveHourExhausted: true,
        }),
        makeRecord({
          id: "5h-sooner",
          name: "5h Sooner",
          fiveHourResetAt: BASE_NOW + 1 * 3600_000,
          fiveHourExhausted: true,
        }),
        makeRecord({
          id: "available",
          name: "Available",
        }),
        makeRecord({
          id: "reset-ready",
          name: "Reset Ready",
          fiveHourResetAt: BASE_NOW - 5 * 60_000,
          fiveHourExhausted: true,
        }),
      ],
      BASE_NOW,
    );

    expect(items.map((item) => item.record.id)).toEqual([
      "reset-ready",
      "available",
      "5h-sooner",
      "5h-later",
      "weekly-late",
    ]);

    const summary = summarizeAccountResetBoard(items, BASE_NOW);
    expect(summary.total).toBe(5);
    expect(summary.readyCount).toBe(2);
    expect(summary.coolingCount).toBe(3);
    expect(summary.nextRecoveryAt).toBe(BASE_NOW + 1 * 3600_000);
    expect(summary.nextRecoveryName).toBe("5h Sooner");
  });

  it("matches AGY emails via accountEmail or blank-email name and ignores non-agy providers", () => {
    expect(
      recordMatchesActiveAgyEmail(
        makeRecord({ provider: "agy", name: "Primary", accountEmail: "Alice@Example.com" }),
        "alice@example.com",
      ),
    ).toBe(true);
    expect(
      recordMatchesActiveAgyEmail(
        makeRecord({ provider: "agy", name: "alice@example.com", accountEmail: "" }),
        "ALICE@EXAMPLE.COM",
      ),
    ).toBe(true);
    expect(
      recordMatchesActiveAgyEmail(
        makeRecord({ provider: "codex", name: "Codex", accountEmail: "alice@example.com" }),
        "alice@example.com",
      ),
    ).toBe(false);
  });
});

describe("AccountResetBoard component and Runtimes integration", () => {
  beforeEach(() => {
    config.global.stubs.teleport = true;
    vi.useFakeTimers();
    vi.setSystemTime(BASE_NOW);
  });

  afterEach(() => {
    delete config.global.stubs.teleport;
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("creates via relative duration, runs quick actions, edits, deletes, and never exposes account-switch controls", async () => {
    let store: AccountResetRecord[] = [];
    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/account-resets") {
          return { records: structuredClone(store) };
        }
        return [];
      }),
      post: vi.fn(async (url: string, body: Record<string, unknown>) => {
        if (url === "/api/account-resets") {
          const created = makeRecord({
            id: `rec-${store.length + 1}`,
            name: String(body.name ?? ""),
            provider: String(body.provider ?? "agy"),
            accountEmail: String(body.accountEmail ?? "").toLowerCase(),
            note: String(body.note ?? ""),
            fiveHourResetAt: (body.fiveHourResetAt as number | null) ?? null,
            fiveHourExhausted: Boolean(body.fiveHourExhausted),
            weeklyResetAt: (body.weeklyResetAt as number | null) ?? null,
            weeklyExhausted: Boolean(body.weeklyExhausted),
            createdAt: Date.now(),
            updatedAt: Date.now(),
          });
          store = [created, ...store];
          return structuredClone(created);
        }
        return {};
      }),
      patch: vi.fn(async (url: string, body: Record<string, unknown>) => {
        const id = url.split("/").pop() ?? "";
        const target = store.find((item) => item.id === id)!;
        const updated: AccountResetRecord = {
          ...target,
          ...(body.name !== undefined ? { name: String(body.name) } : {}),
          ...(body.note !== undefined ? { note: String(body.note) } : {}),
          ...(body.fiveHourResetAt !== undefined
            ? { fiveHourResetAt: body.fiveHourResetAt as number | null }
            : {}),
          ...(body.fiveHourExhausted !== undefined
            ? { fiveHourExhausted: Boolean(body.fiveHourExhausted) }
            : {}),
          ...(body.weeklyResetAt !== undefined
            ? { weeklyResetAt: body.weeklyResetAt as number | null }
            : {}),
          ...(body.weeklyExhausted !== undefined
            ? { weeklyExhausted: Boolean(body.weeklyExhausted) }
            : {}),
          updatedAt: Date.now(),
        };
        store = store.map((item) => (item.id === id ? updated : item));
        return structuredClone(updated);
      }),
      delete: vi.fn(async (url: string) => {
        const id = url.split("/").pop() ?? "";
        store = store.filter((item) => item.id !== id);
        return { success: true };
      }),
    };

    const wrapper = mount(AccountResetBoard, {
      props: { api: api as any, activeAgyEmail: "alice@example.com" },
    });
    await flushPromises();

    // Empty state offers one-click prefill for the current signed-in AGY email.
    expect(wrapper.get('[data-testid="account-reset-empty"]').exists()).toBe(true);
    await wrapper.get('[data-testid="account-reset-track-current-agy"]').trigger("click");
    await flushPromises();

    expect((wrapper.get('[data-testid="account-reset-field-name"]').element as HTMLInputElement).value).toBe(
      "alice@example.com",
    );
    await wrapper.get('[data-testid="account-reset-field-note"]').setValue("Main Pro");
    await wrapper.get('[data-testid="account-reset-field-5h-duration"]').setValue("2h30m");
    await wrapper.get('[data-testid="account-reset-editor-save"]').trigger("click");
    await flushPromises();

    expect(api.post).toHaveBeenCalledWith(
      "/api/account-resets",
      expect.objectContaining({
        name: "alice@example.com",
        provider: "agy",
        accountEmail: "alice@example.com",
        note: "Main Pro",
        fiveHourExhausted: true,
      }),
    );

    const card = wrapper.get('[data-testid="account-reset-card-rec-1"]');
    expect(card.get('[data-testid="account-reset-current-rec-1"]').text()).toContain("Current");
    expect(card.get('[data-testid="account-reset-status-rec-1"]').text()).toContain("5h · 2h 30m");
    expect(card.text().toLowerCase()).not.toContain("switch account");

    // Quick Weekly +7d upgrades the card to weekly_cooling.
    await card.get('[data-testid="account-reset-quick-weekly-rec-1"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="account-reset-status-rec-1"]').text()).toContain("Weekly · 7d");

    // Quick Mark ready clears both cooldowns.
    await wrapper.get('[data-testid="account-reset-quick-ready-rec-1"]').trigger("click");
    await flushPromises();
    expect(wrapper.get('[data-testid="account-reset-status-rec-1"]').text()).toBe("Ready");

    // Edit & Delete from the SettingsSheet.
    await wrapper.get('[data-testid="account-reset-edit-rec-1"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="account-reset-editor-delete"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="account-reset-card-rec-1"]').exists()).toBe(false);
    expect(wrapper.get('[data-testid="account-reset-empty"]').exists()).toBe(true);
  });

  it("reloads the reset board automatically after Antigravity Query usage completes", async () => {
    const snapshot: RuntimesSnapshot = {
      activeAgentId: "agy",
      agents: [
        { id: "native", name: "Native", kind: "native", ready: true },
        {
          id: "agy",
          name: "Antigravity",
          kind: "agy",
          ready: true,
          accountEmail: "alice@example.com",
        },
      ],
    };
    const account: AgyAccountView = {
      id: "default",
      agentId: "agy",
      label: "alice@example.com",
      authMethod: "oauth-personal",
      ready: true,
      status: "ready",
      accountEmail: "alice@example.com",
      tier: "Pro",
      modelCount: 2,
      loginPending: false,
      usageQuota: null,
    };
    let boardRecords: AccountResetRecord[] = [
      makeRecord({
        id: "agy-alice",
        name: "Primary",
        provider: "agy",
        accountEmail: "alice@example.com",
      }),
    ];

    const api = {
      get: vi.fn(async (url: string) => {
        if (url === "/api/runtimes") return structuredClone(snapshot);
        if (url === "/api/runtimes/agy/accounts") return [structuredClone(account)];
        if (url === "/api/account-resets") return { records: structuredClone(boardRecords) };
        return [];
      }),
      post: vi.fn(async (url: string) => {
        if (url === "/api/runtimes/agy/accounts/default/usage") {
          const freshQuota = {
            queriedAt: BASE_NOW,
            groups: [
              {
                name: "Gemini Models",
                buckets: [
                  {
                    id: "g-5h",
                    name: "Five Hour Limit Remaining",
                    window: "5h" as const,
                    remainingFraction: 0.0,
                    remainingPercent: 0,
                    resetTime: new Date(BASE_NOW + 2 * 3600_000).toISOString(),
                  },
                  {
                    id: "g-weekly",
                    name: "Weekly Limit Remaining",
                    window: "weekly" as const,
                    remainingFraction: 0.8,
                    remainingPercent: 80,
                    resetTime: new Date(BASE_NOW + 4 * 24 * 3600_000).toISOString(),
                  },
                ],
              },
            ],
          };
          account.usageQuota = freshQuota;
          boardRecords = [
            {
              ...boardRecords[0]!,
              fiveHourResetAt: BASE_NOW + 2 * 3600_000,
              fiveHourExhausted: true,
              weeklyResetAt: BASE_NOW + 4 * 24 * 3600_000,
              weeklyExhausted: false,
              agyQuota: freshQuota,
              lastSyncedAt: BASE_NOW,
            },
          ];
          return structuredClone(account);
        }
        return {};
      }),
      patch: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({ success: true })),
    };

    const wrapper = mount(AntigravityAccountsPanel, { props: { api: api as any } });
    await flushPromises();

    expect(wrapper.get('[data-testid="account-reset-status-agy-alice"]').text()).toBe("Ready");

    // Open account actions sheet and click Query usage -> board reloads with synced 5h cooldown & AGY groups.
    await wrapper.get('[data-testid="agy-account-actions-default"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="agy-usage-query-default"]').trigger("click");
    await flushPromises();

    expect(wrapper.get('[data-testid="account-reset-status-agy-alice"]').text()).toContain("5h · 2h");
    expect(wrapper.get('[data-testid="account-reset-agy-groups-agy-alice"]').text()).toContain(
      "Gemini Models",
    );
  });

  it("omits untouched reset fields on note-only UI edit to preserve synced AGY quota and exact timestamps", async () => {
    const exactFiveHour = BASE_NOW + 2 * 3600_000 + 35_000;
    const syncedQuota = {
      queriedAt: BASE_NOW - 10_000,
      groups: [
        {
          name: "Gemini Models",
          buckets: [
            {
              id: "g-5h",
              name: "Five Hour",
              window: "5h" as const,
              remainingFraction: 0.0,
              remainingPercent: 0,
              resetTime: new Date(exactFiveHour).toISOString(),
            },
          ],
        },
      ],
    };
    const initial = makeRecord({
      id: "rec-synced",
      name: "Primary",
      provider: "agy",
      accountEmail: "alice@example.com",
      note: "Old note",
      fiveHourResetAt: exactFiveHour,
      fiveHourExhausted: true,
      agyQuota: syncedQuota,
      lastSyncedAt: BASE_NOW - 10_000,
    });

    const patchPayloads: Record<string, unknown>[] = [];
    const api = {
      get: vi.fn(async () => ({ records: [structuredClone(initial)] })),
      post: vi.fn(async () => ({})),
      patch: vi.fn(async (_url: string, body: Record<string, unknown>) => {
        patchPayloads.push(structuredClone(body));
        return {
          ...structuredClone(initial),
          note: String(body.note ?? initial.note),
          updatedAt: Date.now(),
        };
      }),
      delete: vi.fn(async () => ({ success: true })),
    };

    const wrapper = mount(AccountResetBoard, {
      props: { api: api as any, activeAgyEmail: "alice@example.com" },
    });
    await flushPromises();

    await wrapper.get('[data-testid="account-reset-edit-rec-synced"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="account-reset-field-note"]').setValue("Updated note");
    await wrapper.get('[data-testid="account-reset-editor-save"]').trigger("click");
    await flushPromises();

    expect(patchPayloads).toHaveLength(1);
    expect(patchPayloads[0]).toEqual({
      name: "Primary",
      provider: "agy",
      accountEmail: "alice@example.com",
      note: "Updated note",
    });
    expect(patchPayloads[0]).not.toHaveProperty("fiveHourResetAt");
    expect(patchPayloads[0]).not.toHaveProperty("fiveHourExhausted");
    expect(patchPayloads[0]).not.toHaveProperty("weeklyResetAt");
    expect(patchPayloads[0]).not.toHaveProperty("weeklyExhausted");
    expect(wrapper.get('[data-testid="account-reset-agy-groups-rec-synced"]').text()).toContain(
      "Gemini Models",
    );
  });

  it("rounds sub-minute relative durations upward to the next minute so they remain cooling", async () => {
    const nowWithSeconds = Date.parse("2026-12-29T06:00:10.000Z");
    vi.setSystemTime(nowWithSeconds);
    expect(projectDurationToMinuteCeil(nowWithSeconds, 30_000)).toBe(
      Date.parse("2026-12-29T06:01:00.000Z"),
    );

    let createdRecord: AccountResetRecord | null = null;
    const api = {
      get: vi.fn(async () => ({ records: [] })),
      post: vi.fn(async (_url: string, body: Record<string, unknown>) => {
        createdRecord = makeRecord({
          id: "rec-submin",
          name: String(body.name ?? ""),
          provider: String(body.provider ?? "agy"),
          fiveHourResetAt: body.fiveHourResetAt as number | null,
          fiveHourExhausted: Boolean(body.fiveHourExhausted),
        });
        return structuredClone(createdRecord);
      }),
      patch: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({ success: true })),
    };

    const wrapper = mount(AccountResetBoard, { props: { api: api as any } });
    await flushPromises();
    await wrapper.get('[data-testid="account-reset-add"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="account-reset-field-name"]').setValue("Quick Test");
    await wrapper.get('[data-testid="account-reset-field-5h-duration"]').setValue("30s");
    await wrapper.get('[data-testid="account-reset-editor-save"]').trigger("click");
    await flushPromises();

    expect(createdRecord).not.toBeNull();
    expect(createdRecord!.fiveHourResetAt!).toBeGreaterThan(nowWithSeconds);
    expect(wrapper.get('[data-testid="account-reset-status-rec-submin"]').text()).toBe("5h · <1m");
  });

  it("ignores stale out-of-order loadRecords responses and preserves custom provider options", async () => {
    let resolveInitialGet!: (value: { records: AccountResetRecord[] }) => void;
    const initialGetPromise = new Promise<{ records: AccountResetRecord[] }>((resolve) => {
      resolveInitialGet = resolve;
    });

    const customProviderRec = makeRecord({
      id: "rec-custom",
      name: "Cursor Pro",
      provider: "cursor",
      accountEmail: "",
    });

    const api = {
      get: vi.fn(() => initialGetPromise),
      post: vi.fn(async () => structuredClone(customProviderRec)),
      patch: vi.fn(async () => ({})),
      delete: vi.fn(async () => ({ success: true })),
    };

    const wrapper = mount(AccountResetBoard, { props: { api: api as any } });

    // Create a record before the initial GET resolves.
    await wrapper.get('[data-testid="account-reset-add"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="account-reset-field-name"]').setValue("Cursor Pro");
    await wrapper.get('[data-testid="account-reset-editor-save"]').trigger("click");
    await flushPromises();
    expect(wrapper.find('[data-testid="account-reset-card-rec-custom"]').exists()).toBe(true);

    // Late resolution of the older initial GET must not clobber the created record.
    resolveInitialGet({ records: [] });
    await flushPromises();
    expect(wrapper.find('[data-testid="account-reset-card-rec-custom"]').exists()).toBe(true);

    // Editing a non-preset provider renders its fallback option in the select.
    await wrapper.get('[data-testid="account-reset-edit-rec-custom"]').trigger("click");
    await flushPromises();
    const selectEl = wrapper.get('[data-testid="account-reset-field-provider"]')
      .element as HTMLSelectElement;
    expect(selectEl.value).toBe("cursor");
    expect(Array.from(selectEl.options).map((opt) => opt.value)).toContain("cursor");
  });
});
