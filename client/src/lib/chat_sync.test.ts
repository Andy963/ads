import { describe, it, expect } from "vitest";

import {
  EXECUTE_DISCONNECT_NOTICE,
  STREAM_DISCONNECT_NOTICE,
  finalizeStreamingOnDisconnect,
  mergeHistoryFromServer,
  normalizeTurnSemanticOrder,
} from "./chat_sync";
import type { ChatItem } from "../app/controllerTypes";

const LIVE = "live-step";
const LEGACY_STREAM_DISCONNECT_NOTICE = "[connection lost before this response finished; waiting for reconnect sync]";

function msg(overrides: Partial<ChatItem>): ChatItem {
  return {
    id: overrides.id ?? `m-${Math.random().toString(16).slice(2)}`,
    role: overrides.role ?? "assistant",
    kind: overrides.kind ?? "text",
    content: overrides.content ?? "",
    fullContent: overrides.fullContent,
    command: overrides.command,
    hiddenLineCount: overrides.hiddenLineCount,
    commandsTotal: overrides.commandsTotal,
    commandsShown: overrides.commandsShown,
    commandsLimit: overrides.commandsLimit,
    ts: overrides.ts,
    streaming: overrides.streaming,
    plan: overrides.plan,
    execution: overrides.execution,
  };
}

describe("chat_sync.finalizeStreamingOnDisconnect", () => {
  it("removes empty streaming assistant bubbles and marks non-empty ones as interrupted", () => {
    const items: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Hi" }),
      msg({ id: "a1", role: "assistant", streaming: true, content: "" }),
      msg({ id: "a2", role: "assistant", streaming: true, content: "Partial" }),
      msg({ id: LIVE, role: "assistant", streaming: true, content: "Live should remain untouched" }),
    ];

    const out = finalizeStreamingOnDisconnect(items, LIVE);

    expect(out.find((x) => x.id === "a1")).toBeUndefined();
    expect(out.find((x) => x.id === "a2")).toMatchObject({
      streaming: false,
      content: `Partial\n\n${STREAM_DISCONNECT_NOTICE}`,
    });
    expect(out.find((x) => x.id === LIVE)).toBeDefined();
  });

  it("does not duplicate the disconnect marker when cleanup runs more than once", () => {
    const items: ChatItem[] = [
      msg({
        id: "a1",
        role: "assistant",
        streaming: true,
        content: `Partial\n\n${STREAM_DISCONNECT_NOTICE}`,
      }),
    ];

    const out = finalizeStreamingOnDisconnect(items, LIVE);

    expect(out[0]!.content).toBe(`Partial\n\n${STREAM_DISCONNECT_NOTICE}`);
  });

  it("marks streaming execute previews as interrupted until reconnect history arrives", () => {
    const items: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run status" }),
      msg({
        id: "exec:status",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "M file.ts",
        streaming: true,
      }),
      msg({
        id: "exec:empty",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: "",
        streaming: true,
      }),
      msg({
        id: "exec-final-1",
        role: "system",
        kind: "execute",
        command: "echo done",
        content: "done",
        streaming: false,
      }),
    ];

    const out = finalizeStreamingOnDisconnect(items, LIVE);

    expect(out.find((x) => x.id === "exec:status")).toMatchObject({
      streaming: false,
      content: `M file.ts\n${EXECUTE_DISCONNECT_NOTICE}`,
    });
    expect(out.find((x) => x.id === "exec:empty")).toMatchObject({
      streaming: false,
      content: EXECUTE_DISCONNECT_NOTICE,
    });
    expect(out.find((x) => x.id === "exec-final-1")).toMatchObject({
      streaming: false,
      content: "done",
    });
  });
});

describe("chat_sync.mergeHistoryFromServer", () => {
  it.each(["text", "thought"] as const)("replaces an empty %s placeholder with the completed server reply", (kind) => {
    const user = msg({ id: "user-1", role: "user", content: "Question" });
    const local = [user, msg({ id: "waiting-1", kind, content: "", streaming: true })];
    const server = [user, msg({ id: "server-reply", kind, content: "Answer" })];

    const merged = mergeHistoryFromServer(local, server, LIVE);
    expect(merged).toHaveLength(2);
    expect(merged[1]).toMatchObject({ id: "waiting-1", content: "Answer", streaming: false });
    expect(mergeHistoryFromServer(merged, server, LIVE)).toEqual(merged);
  });

  it("reconciles an older turn without dropping a newer pending placeholder", () => {
    const user = msg({ id: "user-1", role: "user", content: "First" });
    const pendingUser = msg({ id: "user-2", role: "user", content: "Second" });
    const pending = msg({ id: "waiting-2", streaming: true });
    const local = [user, msg({ id: "waiting-1", streaming: true }), pendingUser, pending];
    const server = [user, msg({ id: "answer-1", content: "Done" }), pendingUser];

    const merged = mergeHistoryFromServer(local, server, LIVE);
    expect(merged.map((item) => item.id)).toEqual(["user-1", "waiting-1", "user-2", "waiting-2"]);
    expect(merged[1]).toMatchObject({ content: "Done", streaming: false });
    expect(merged[3]).toBe(pending);
    expect(mergeHistoryFromServer(local, server.slice(0, 2), LIVE)).toEqual(merged);
  });

  it("removes stale empty slots before an overlapping answer or a failure", () => {
    const user = msg({ id: "user-1", role: "user", content: "Question" });
    const reply = msg({ id: "answer-1", content: "Done" });
    const placeholder = msg({ id: "waiting-1", streaming: true });
    expect(mergeHistoryFromServer([user, placeholder, reply], [user, reply], LIVE)).toEqual([user, reply]);

    const failure = msg({ id: "failure-1", role: "system", kind: "error", content: "Unavailable" });
    expect(mergeHistoryFromServer([user, placeholder], [user, failure], LIVE)).toEqual([user, failure]);
  });

  it("preserves a waiting placeholder when preflight history has no completed counterpart", () => {
    const user = msg({ id: "user-1", role: "user", content: "Question" });
    const pending = msg({ id: "waiting-1", streaming: true });
    expect(mergeHistoryFromServer([user, pending], [user], LIVE)).toEqual([user, pending]);
    expect(mergeHistoryFromServer([user, pending], [], LIVE)).toEqual([user, pending]);
  });

  it("keeps only the newest snapshot for a duplicated logical plan", () => {
    const plan = (id: string, status: "in_progress" | "completed", itemStatus: "pending" | "completed") =>
      msg({
        id,
        role: "system",
        kind: "plan",
        content: itemStatus === "completed" ? "[x] Step" : "[ ] Step",
        plan: { planId: "logical-plan", status, items: [{ text: "Step", status: itemStatus }] },
      });
    const server = [
      msg({ id: "u1", role: "user", content: "Work" }),
      plan("plan:first", "in_progress", "pending"),
      plan("plan:second", "completed", "completed"),
    ];

    const out = mergeHistoryFromServer([], server, LIVE);

    expect(out.filter((item) => item.kind === "plan")).toHaveLength(1);
    expect(out.find((item) => item.kind === "plan")?.plan?.status).toBe("completed");
  });

  it("prefers a persisted plan snapshot over a stale local snapshot", () => {
    const local = [
      msg({ id: "u1", role: "user", content: "Work" }),
      msg({
        id: "plan:live", role: "system", kind: "plan", content: "[ ] Step",
        plan: { planId: "logical-plan", status: "in_progress", items: [{ text: "Step", status: "pending" }] },
      }),
    ];
    const server = [
      msg({ id: "h-u-0", role: "user", content: "Work" }),
      msg({
        id: "plan:persisted", role: "system", kind: "plan", content: "[x] Step",
        plan: { planId: "logical-plan", status: "completed", items: [{ text: "Step", status: "completed" }] },
      }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    const plans = out.filter((item) => item.kind === "plan");
    expect(plans).toHaveLength(1);
    expect(plans[0]?.plan?.status).toBe("completed");
  });

  it("appends only the server tail after the newest overlap", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Hi" }),
      msg({ id: "a1", role: "assistant", content: "Hello" }),
      msg({ id: "u2", role: "user", content: "Next" }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "Hi" }),
      msg({ id: "s2", role: "assistant", content: "Hello" }),
      msg({ id: "s3", role: "user", content: "Next" }),
      msg({ id: "s4", role: "assistant", content: "Ack" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out).toHaveLength(4);
    expect(out.map((m) => m.content)).toEqual(["Hi", "Hello", "Next", "Ack"]);
  });

  it("appends a sibling preflight user message to an existing transcript", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Existing question" }),
      msg({ id: "a1", role: "assistant", content: "Existing answer" }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "Existing question" }),
      msg({ id: "s2", role: "assistant", content: "Existing answer" }),
      msg({ id: "s3", role: "user", content: "Sibling prompt" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out.map((m) => m.content)).toEqual(["Existing question", "Existing answer", "Sibling prompt"]);
  });

  it("keeps persisted execute history when hydrating an empty local transcript", () => {
    const local: ChatItem[] = [msg({ id: "local-system", role: "system", content: "Connected" })];
    const server: ChatItem[] = [
      msg({ id: "h-u-0", role: "user", content: "Check status" }),
      msg({
        id: "h-x-1",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "M client/src/lib/chat_sync.ts",
      }),
      msg({ id: "h-a-2", role: "assistant", content: "There is one modified file." }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out).toHaveLength(3);
    expect(out[1]).toMatchObject({
      id: "h-x-1",
      role: "system",
      kind: "execute",
      command: "git status --short",
      content: "M client/src/lib/chat_sync.ts",
    });
  });

  it("appends persisted execute history after the newest overlap", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Check status" }),
      msg({ id: "a1", role: "assistant", content: "Running it now." }),
    ];
    const server: ChatItem[] = [
      msg({ id: "h-u-0", role: "user", content: "Check status" }),
      msg({ id: "h-a-1", role: "assistant", content: "Running it now." }),
      msg({
        id: "h-x-2",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "M client/src/lib/chat_sync.ts",
      }),
      msg({ id: "h-a-3", role: "assistant", content: "There is one modified file." }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out.map((m) => [m.kind, m.content])).toEqual([
      ["text", "Check status"],
      ["text", "Running it now."],
      ["execute", "M client/src/lib/chat_sync.ts"],
      ["text", "There is one modified file."],
    ]);
    expect(out[2]).toMatchObject({ id: "h-x-2", command: "git status --short" });
  });

  it("does not match execute overlap across different commands with identical output", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run commands" }),
      msg({
        id: "local-exec",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: "ok",
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "h-u-0", role: "user", content: "Run commands" }),
      msg({
        id: "h-x-1",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "ok",
      }),
      msg({ id: "h-a-2", role: "assistant", content: "Done." }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out.map((m) => [m.kind, m.command ?? "", m.content])).toEqual([
      ["text", "", "Run commands"],
      ["execute", "npm test", "ok"],
      ["execute", "git status --short", "ok"],
      ["text", "", "Done."],
    ]);
  });

  it("hydrates overlapping execute metadata before appending the server tail", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run tests" }),
      msg({
        id: "local-exec",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: "line 1\nline 2\nline 3",
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "h-u-0", role: "user", content: "Run tests" }),
      msg({
        id: "h-x-1",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: "line 1\nline 2\nline 3",
        fullContent: "line 1\nline 2\nline 3\nline 4\nline 5",
        hiddenLineCount: 2,
      }),
      msg({ id: "h-a-2", role: "assistant", content: "Tests failed." }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out).toHaveLength(3);
    expect(out[1]).toMatchObject({
      id: "local-exec",
      kind: "execute",
      command: "npm test",
      content: "line 1\nline 2\nline 3",
      fullContent: "line 1\nline 2\nline 3\nline 4\nline 5",
      hiddenLineCount: 2,
    });
    expect(out[2]).toMatchObject({ content: "Tests failed." });
  });

  it("clears execute disconnect markers when the completed server history overlaps", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run tests" }),
      msg({
        id: "local-exec",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: `line 1\nline 2\nline 3\n${EXECUTE_DISCONNECT_NOTICE}`,
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "h-u-0", role: "user", content: "Run tests" }),
      msg({
        id: "h-x-1",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: "line 1\nline 2\nline 3",
        fullContent: "line 1\nline 2\nline 3\nline 4",
        hiddenLineCount: 1,
      }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out).toHaveLength(2);
    expect(out[1]).toMatchObject({
      id: "local-exec",
      kind: "execute",
      command: "npm test",
      content: "line 1\nline 2\nline 3",
      fullContent: "line 1\nline 2\nline 3\nline 4",
      hiddenLineCount: 1,
    });
  });

  it("drops transient execute previews while preserving persisted execute blocks", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Check status" }),
      msg({
        id: "exec:git-status",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "partial output",
        streaming: true,
      }),
      msg({ id: "a1", role: "assistant", content: "Running it now." }),
    ];
    const server: ChatItem[] = [
      msg({ id: "h-u-0", role: "user", content: "Check status" }),
      msg({
        id: "exec:stale-preview",
        role: "system",
        kind: "execute",
        command: "stale",
        content: "stale",
        streaming: true,
      }),
      msg({ id: "h-a-1", role: "assistant", content: "Running it now." }),
      msg({
        id: "h-x-2",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "M client/src/lib/chat_sync.ts",
      }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out.map((m) => m.id)).toEqual(["u1", "a1", "h-x-2"]);
    expect(out.map((m) => m.content)).toEqual(["Check status", "Running it now.", "M client/src/lib/chat_sync.ts"]);
  });

  it("drops streaming execute previews even when their ids are not exec-prefixed", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Check status" }),
      msg({
        id: "preview-with-custom-id",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "partial local output",
        streaming: true,
      }),
      msg({ id: "a1", role: "assistant", content: "Running it now." }),
    ];
    const server: ChatItem[] = [
      msg({ id: "h-u-0", role: "user", content: "Check status" }),
      msg({
        id: "server-preview-with-custom-id",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "partial server output",
        streaming: true,
      }),
      msg({ id: "h-a-1", role: "assistant", content: "Running it now." }),
      msg({
        id: "h-x-2",
        role: "system",
        kind: "execute",
        command: "git status --short",
        content: "M client/src/lib/chat_sync.ts",
      }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out.map((m) => m.id)).toEqual(["u1", "a1", "h-x-2"]);
    expect(out.map((m) => m.content)).toEqual(["Check status", "Running it now.", "M client/src/lib/chat_sync.ts"]);
  });

  it("replaces a truncated last assistant message instead of duplicating it", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Hi" }),
      msg({ id: "a1", role: "assistant", kind: "text", content: "Part", streaming: false }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "Hi" }),
      msg({ id: "s2", role: "assistant", kind: "text", content: "Partial response" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out).toHaveLength(2);
    expect(out[1]!.id).toBe("a1");
    expect(out[1]!.content).toBe("Partial response");
  });

  it("replaces a disconnect-marked assistant message when server history has the completed response", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Hi" }),
      msg({
        id: "a1",
        role: "assistant",
        kind: "text",
        content: `Part\n\n${STREAM_DISCONNECT_NOTICE}`,
        streaming: false,
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "Hi" }),
      msg({ id: "s2", role: "assistant", kind: "text", content: "Partial response" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out).toHaveLength(2);
    expect(out[1]!.id).toBe("a1");
    expect(out[1]!.content).toBe("Partial response");
  });

  it("drops a disconnect-marked local tail when server history stops at the matching user message", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Hi" }),
      msg({
        id: "a1",
        role: "assistant",
        kind: "text",
        content: `Part\n\n${STREAM_DISCONNECT_NOTICE}`,
        streaming: false,
      }),
    ];
    const server: ChatItem[] = [msg({ id: "s1", role: "user", content: "Hi" })];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out.map((m) => m.id)).toEqual(["u1"]);
  });

  it("drops an interrupted assistant fragment when resumed history continues with command activity", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run tests" }),
      msg({
        id: "a1",
        role: "assistant",
        kind: "text",
        content: `I will run the tests.\n\n${STREAM_DISCONNECT_NOTICE}`,
        streaming: false,
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "h-u-0", role: "user", content: "Run tests" }),
      msg({
        id: "h-x-1",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: "Tests are running",
      }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out.map((m) => m.id)).toEqual(["u1", "h-x-1"]);
    expect(out.map((m) => m.content)).toEqual(["Run tests", "Tests are running"]);
  });

  it("replaces a truncated execute tail when server history has the completed command output", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run tests" }),
      msg({
        id: "exec-final-1",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: `line 1\n${EXECUTE_DISCONNECT_NOTICE}`,
        streaming: false,
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "Run tests" }),
      msg({
        id: "h-x-2",
        role: "system",
        kind: "execute",
        command: "npm test",
        content: "line 1\nline 2\n[exit code 1]",
      }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out).toHaveLength(2);
    expect(out[1]).toMatchObject({
      id: "exec-final-1",
      role: "system",
      kind: "execute",
      command: "npm test",
      content: "line 1\nline 2\n[exit code 1]",
    });
  });

  it("replaces an empty disconnected execute tail when server history has command output", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run pwd" }),
      msg({
        id: "exec-final-1",
        role: "system",
        kind: "execute",
        command: "pwd",
        content: EXECUTE_DISCONNECT_NOTICE,
        streaming: false,
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "Run pwd" }),
      msg({
        id: "h-x-2",
        role: "system",
        kind: "execute",
        command: "pwd",
        content: "/home/andy/ads",
      }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out).toHaveLength(2);
    expect(out[1]).toMatchObject({
      id: "exec-final-1",
      role: "system",
      kind: "execute",
      command: "pwd",
      content: "/home/andy/ads",
    });
  });

  it("still replaces assistant messages that have the legacy disconnect marker", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Hi" }),
      msg({
        id: "a1",
        role: "assistant",
        kind: "text",
        content: `Part\n\n${LEGACY_STREAM_DISCONNECT_NOTICE}`,
        streaming: false,
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "Hi" }),
      msg({ id: "s2", role: "assistant", kind: "text", content: "Partial response" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);

    expect(out).toHaveLength(2);
    expect(out[1]!.content).toBe("Partial response");
  });

  it("does not clobber an existing local transcript when there is no overlap", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Local only" }),
      msg({ id: "a1", role: "assistant", content: "Local reply" }),
    ];
    const server: ChatItem[] = [msg({ id: "s1", role: "system", content: "Server only" })];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out).toEqual(local);
  });

  it("backfills missing intermediate user and assistant messages between anchors (Issue #143)", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "first" }),
      msg({ id: "a1", role: "assistant", content: "old answer" }),
      msg({ id: "a2", role: "assistant", content: "latest answer" }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "first" }),
      msg({ id: "s2", role: "assistant", content: "old answer" }),
      msg({ id: "s3", role: "user", content: "missing prompt" }),
      msg({ id: "s4", role: "assistant", content: "latest answer" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out.map((m) => [m.role, m.content])).toEqual([
      ["user", "first"],
      ["assistant", "old answer"],
      ["user", "missing prompt"],
      ["assistant", "latest answer"],
    ]);
  });

  it("backfills missing intermediate user prompt when assistant responses repeat (Issue #143 Finding 3)", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "first" }),
      msg({ id: "a1", role: "assistant", content: "same answer" }),
      msg({ id: "a2", role: "assistant", content: "same answer" }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "first" }),
      msg({ id: "s2", role: "assistant", content: "same answer" }),
      msg({ id: "s3", role: "user", content: "missing prompt" }),
      msg({ id: "s4", role: "assistant", content: "same answer" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out.map((m) => [m.role, m.content])).toEqual([
      ["user", "first"],
      ["assistant", "same answer"],
      ["user", "missing prompt"],
      ["assistant", "same answer"],
    ]);
  });
  it("backfills multiple missing intermediate user prompts across repeated assistants (Issue #143 Finding 2)", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "first" }),
      msg({ id: "a1", role: "assistant", content: "same" }),
      msg({ id: "a2", role: "assistant", content: "same" }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "first" }),
      msg({ id: "s2", role: "assistant", content: "same" }),
      msg({ id: "s3", role: "user", content: "missing1" }),
      msg({ id: "s4", role: "assistant", content: "same" }),
      msg({ id: "s5", role: "user", content: "missing2" }),
      msg({ id: "s6", role: "assistant", content: "same" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out.map((m) => [m.role, m.content])).toEqual([
      ["user", "first"],
      ["assistant", "same"],
      ["user", "missing1"],
      ["assistant", "same"],
      ["user", "missing2"],
      ["assistant", "same"],
    ]);
  });

  it("preserves intermediate server prompts and responses when comparable messages repeat (Issue #143)", () => {
    const local: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Hi" }),
      msg({ id: "a1", role: "assistant", content: "Ack" }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s1", role: "user", content: "Hi" }),
      msg({ id: "s2", role: "assistant", content: "Ack" }),
      msg({ id: "s3", role: "user", content: "Intermediate" }),
      msg({ id: "s4", role: "assistant", content: "Ack" }),
      msg({ id: "s5", role: "assistant", content: "Tail" }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out.map((m) => m.content)).toEqual(["Hi", "Ack", "Intermediate", "Ack", "Tail"]);
  });

  it("preserves server terminal assistant answer and user message when there is no exact LCS alignment", () => {
    const local: ChatItem[] = [
      msg({ id: "u-pending", role: "user", content: "Pending user prompt", ts: 2000 }),
      msg({
        id: "a-stream",
        role: "assistant",
        content: `Partial stream text...\n\n${STREAM_DISCONNECT_NOTICE}`,
        ts: 2050,
      }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s-u-1", role: "user", content: "Earlier server prompt", ts: 1000 }),
      msg({ id: "s-a-1", role: "assistant", content: "Server terminal assistant response", ts: 1500 }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    const contents = out.map((m) => m.content);
    expect(contents).toContain("Server terminal assistant response");
    expect(contents).toContain("Pending user prompt");
  });

  it("preserves a solitary failed user turn from the server when it has no terminal assistant (Issue #221)", () => {
    const local: ChatItem[] = [
      msg({ id: "u-local", role: "user", content: "Unrelated local prompt", ts: 3000 }),
      msg({ id: "a-local", role: "assistant", content: "Unrelated local answer", ts: 3050 }),
    ];
    const server: ChatItem[] = [
      msg({ id: "s-u-failed", role: "user", content: "Failed server prompt", ts: 1000 }),
      msg({ id: "turn-failure:s-u-failed", role: "system", kind: "error", content: "[server_overloaded] 服务过载", ts: 1010 }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out.map((m) => [m.role, m.kind, m.content])).toEqual([
      ["user", "text", "Failed server prompt"],
      ["system", "error", "[server_overloaded] 服务过载"],
      ["user", "text", "Unrelated local prompt"],
      ["assistant", "text", "Unrelated local answer"],
    ]);
  });

  it("does not duplicate failed-turn items that the local transcript already has (Issue #221)", () => {
    const local: ChatItem[] = [
      msg({ id: "u-failed", role: "user", content: "Failed prompt", ts: 3000 }),
      msg({ id: "turn-failure:u-failed", role: "system", kind: "error", content: "[rate_limit] 请求过多", ts: 3010 }),
    ];
    const server: ChatItem[] = [
      msg({ id: "u-failed", role: "user", content: "Failed prompt", ts: 3000 }),
      msg({ id: "turn-failure:u-failed", role: "system", kind: "error", content: "[rate_limit] 请求过多", ts: 3010 }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out).toHaveLength(2);
    expect(out.map((m) => m.kind)).toEqual(["text", "error"]);
  });

  it("preserves action-step identity when live and replayed cards share the same text", () => {
    const user = msg({ id: "u-action", role: "user", content: "Run the task" });
    const local = [
      user,
      msg({ id: "job-547:action-step:job-547:tool-review-1", role: "system", content: "[Developer tool] review_action" }),
      msg({ id: "job-547:action-step:job-547:tool-review-2", role: "system", content: "[Developer tool] review_action" }),
    ];
    const server = [
      user,
      msg({ id: "action-step:job-547:tool-review-1", role: "system", content: "[Developer tool] review_action" }),
      msg({ id: "action-step:job-547:tool-review-2", role: "system", content: "[Developer tool] review_action" }),
    ];

    const merged = mergeHistoryFromServer(local, server, LIVE);

    expect(merged.filter((item) => item.content === "[Developer tool] review_action")).toHaveLength(2);
    expect(merged.map((item) => item.id)).toEqual([
      "u-action",
      "job-547:action-step:job-547:tool-review-1",
      "job-547:action-step:job-547:tool-review-2",
    ]);
  });

  it("keeps a trailing failed user turn when earlier history still aligns (Issue #221)", () => {
    const local: ChatItem[] = [
      msg({ id: "u-1", role: "user", content: "first", ts: 1000 }),
      msg({ id: "a-1", role: "assistant", content: "first answer", ts: 1050 }),
    ];
    const server: ChatItem[] = [
      msg({ id: "u-1", role: "user", content: "first", ts: 1000 }),
      msg({ id: "s-a-1", role: "assistant", content: "first answer", ts: 1050 }),
      msg({ id: "s-u-failed", role: "user", content: "failed follow-up", ts: 2000 }),
      msg({ id: "turn-failure:s-u-failed", role: "system", kind: "error", content: "[timeout] 请求超时", ts: 2010 }),
    ];

    const out = mergeHistoryFromServer(local, server, LIVE);
    expect(out.map((m) => [m.role, m.kind, m.content])).toEqual([
      ["user", "text", "first"],
      ["assistant", "text", "first answer"],
      ["user", "text", "failed follow-up"],
      ["system", "error", "[timeout] 请求超时"],
    ]);
  });
});

describe("chat_sync.normalizeTurnSemanticOrder", () => {
  it("orders cards within a turn: user -> plan -> thought/live -> execute -> patch -> assistant", () => {
    const raw: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run task" }),
      msg({ id: "e1", role: "system", kind: "execute", content: "ls output" }),
      msg({ id: "e2", role: "system", kind: "execute", content: "git status output" }),
      msg({ id: "p1", role: "system", kind: "plan", content: "Step 1" }),
      msg({ id: "t1", role: "assistant", kind: "thought", content: "Reason about the task" }),
      msg({ id: "a1", role: "assistant", kind: "text", content: "Done" }),
    ];

    const out = normalizeTurnSemanticOrder(raw);
    expect(out.map((m) => m.id)).toEqual(["u1", "p1", "t1", "e1", "e2", "a1"]);
  });

  it("keeps accumulating reasoning steps above command execution and preserves their relative order", () => {
    const raw: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run task" }),
      msg({ id: "e1", role: "system", kind: "execute", content: "exec" }),
      msg({ id: "t1", role: "assistant", kind: "thought", content: "First thought" }),
      msg({ id: "live-step", role: "assistant", kind: "text", content: "Current thought", streaming: true }),
      msg({ id: "p1", role: "system", kind: "patch", content: "diff" }),
      msg({ id: "a1", role: "assistant", kind: "text", content: "Done" }),
    ];

    const out = normalizeTurnSemanticOrder(raw);
    expect(out.map((m) => m.id)).toEqual(["u1", "t1", "live-step", "e1", "p1", "a1"]);
  });

  it("preserves stable relative order among multiple execute blocks", () => {
    const raw: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Execute commands" }),
      msg({ id: "e1", role: "system", kind: "execute", content: "command 1" }),
      msg({ id: "e2", role: "system", kind: "execute", content: "command 2" }),
      msg({ id: "e3", role: "system", kind: "execute", content: "command 3" }),
      msg({ id: "p1", role: "system", kind: "plan", content: "Plan" }),
    ];

    const out = normalizeTurnSemanticOrder(raw);
    expect(out.map((m) => m.id)).toEqual(["u1", "p1", "e1", "e2", "e3"]);
  });

  it("isolates multiple turns cleanly without bleeding across user boundaries", () => {
    const raw: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Turn 1" }),
      msg({ id: "e1", role: "system", kind: "execute", content: "exec 1" }),
      msg({ id: "p1", role: "system", kind: "plan", content: "plan 1" }),
      msg({ id: "u2", role: "user", content: "Turn 2" }),
      msg({ id: "e2", role: "system", kind: "execute", content: "exec 2" }),
      msg({ id: "p2", role: "system", kind: "plan", content: "plan 2" }),
    ];

    const out = normalizeTurnSemanticOrder(raw);
    expect(out.map((m) => m.id)).toEqual(["u1", "p1", "e1", "u2", "p2", "e2"]);
  });

  it("keeps live activity between the plan and execute cards", () => {
    const raw: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run task" }),
      msg({ id: "e1", role: "system", kind: "execute", content: "exec" }),
      msg({ id: "live-step", role: "assistant", kind: "text", content: "working", streaming: true }),
      msg({ id: "p1", role: "system", kind: "plan", content: "Plan" }),
    ];

    const out = normalizeTurnSemanticOrder(raw);
    expect(out.map((m) => m.id)).toEqual(["u1", "p1", "live-step", "e1"]);
  });

  it("keeps only the newest fixed live card when replay includes duplicates", () => {
    const raw: ChatItem[] = [
      msg({ id: "u1", role: "user", content: "Run task" }),
      msg({ id: "live-step", role: "assistant", kind: "text", content: "old", streaming: true }),
      msg({ id: "e1", role: "system", kind: "execute", content: "exec" }),
      msg({ id: "live-step", role: "assistant", kind: "text", content: "new", streaming: true }),
    ];

    const out = normalizeTurnSemanticOrder(raw);
    expect(out.map((m) => m.id)).toEqual(["u1", "live-step", "e1"]);
    expect(out.find((m) => m.id === "live-step")?.content).toBe("new");
  });

  it("replaces stale local execution metadata with authoritative server execution on cross-runtime retry", () => {
    const local: ChatItem[] = [
      msg({
        id: "u-retry",
        role: "user",
        content: "deploy please",
        execution: {
          agentId: "native",
          model: "model-native-1",
          modelReasoningEffort: "high",
          effectiveAgentId: "native",
          effectiveModel: "gemini-4-neon",
        },
      }),
    ];
    const server: ChatItem[] = [
      msg({
        id: "u-retry",
        role: "user",
        content: "deploy please",
        execution: {
          agentId: "agy",
          modelReasoningEffort: "xhigh",
        },
      }),
    ];
    const merged = mergeHistoryFromServer(local, server);
    expect(merged[0]?.execution).toEqual({
      agentId: "agy",
      modelReasoningEffort: "xhigh",
    });
    expect(merged[0]?.execution?.model).toBeUndefined();
    expect(merged[0]?.execution?.effectiveModel).toBeUndefined();
  });
});
