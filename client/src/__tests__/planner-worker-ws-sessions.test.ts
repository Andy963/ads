import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { mount } from "@vue/test-utils";
import { defineComponent } from "vue";

import type { ModelConfig } from "../api/types";
import { createAppController } from "../app/controller";

type GetImpl = (url: string) => Promise<unknown>;

let getImpl: GetImpl | null = null;
const wsConnections: Array<{ sessionId: string; chatSessionId: string }> = [];
const wsByChatSessionId = new Map<string, any>();

vi.mock("../api/client", () => {
  class ApiClient {
    constructor(_: { baseUrl: string }) {}

    async get<T>(url: string): Promise<T> {
      if (!getImpl) throw new Error("getImpl not set");
      return (await getImpl(url)) as T;
    }

    async post<T>(): Promise<T> {
      throw new Error("not implemented");
    }

    async patch<T>(): Promise<T> {
      throw new Error("not implemented");
    }

    async delete<T>(): Promise<T> {
      throw new Error("not implemented");
    }
  }

  return { ApiClient };
});

vi.mock("../api/ws", () => {
  class AdsWebSocket {
    onOpen?: () => void;
    onClose?: (ev: { code: number; reason?: string }) => void;
    onError?: () => void;
    onMessage?: (msg: unknown) => void;
    send = vi.fn();

    constructor(options: { sessionId: string; chatSessionId?: string }) {
      const chatSessionId = String(options.chatSessionId ?? "main");
      wsConnections.push({
        sessionId: String(options.sessionId ?? ""),
        chatSessionId,
      });
      wsByChatSessionId.set(chatSessionId, this);
    }

    connect(): void {
      queueMicrotask(() => this.onOpen?.());
    }

    close(): void {}
  }

  return {
    AdsWebSocket,
    getProjectWebSocketLane: (options: {
      sessionId: string;
      lane: "actions" | "acopilot";
      configs: Record<"actions" | "acopilot", {
        chatSessionId: string;
        resume?: { afterSeq: number; laneGeneration: number };
      }>;
    }) => {
      const config = options.configs[options.lane];
      return new AdsWebSocket({
        sessionId: options.sessionId,
        chatSessionId: config.chatSessionId,
        resume: config.resume,
      } as never);
    },
  };
});

vi.mock("../components/LoginGate.vue", () => {
  return {
    default: defineComponent({
      name: "LoginGate",
      emits: ["logged-in"],
      mounted() {
        this.$emit("logged-in", { id: "u-1", username: "admin" });
      },
      template: "<div />",
    }),
  };
});

async function settleUi(wrapper: { vm: { $nextTick: () => Promise<void> } }): Promise<void> {
  await wrapper.vm.$nextTick();
  await Promise.resolve();
  await wrapper.vm.$nextTick();
}

async function mountController() {
  let controller: ReturnType<typeof createAppController> | null = null;
  const Harness = defineComponent({
    setup() {
      controller = createAppController();
      return {};
    },
    template: "<div />",
  });

  const wrapper = mount(Harness);
  await settleUi(wrapper as any);
  if (!controller) {
    throw new Error("controller not created");
  }
  controller.loggedIn.value = true;
  controller.currentUser.value = { id: "u-1", username: "admin" } as any;
  await controller.bootstrap();
  await settleUi(wrapper as any);
  return { wrapper, controller };
}

describe("Lane websocket sessions", () => {
  beforeEach(() => {
    localStorage.clear();
    wsConnections.length = 0;
    wsByChatSessionId.clear();

    getImpl = async (url: string) => {
      if (url === "/api/models") return [] satisfies ModelConfig[];
      if (url.startsWith("/api/paths/validate")) return { ok: false };
      return {};
    };
  });

  afterEach(() => {
    getImpl = null;
    localStorage.clear();
  });

  it("opens only the single acopilot chat session for the default project", async () => {
    const { wrapper } = await mountController();

    const chats = wsConnections
      .filter((c) => c.sessionId === "default")
      .map((c) => c.chatSessionId)
      .sort();

    expect(chats).toEqual(["acopilot"]);
    wrapper.unmount();
  });

  it("keeps reconnect and only swaps lane history after resume snapshots arrive", async () => {
    const { wrapper, controller } = await mountController();

    const acopilotRt = controller.getAcopilotRuntime("default");
    const advisorWs = wsByChatSessionId.get("acopilot");

    expect(advisorWs).toBeTruthy();

    acopilotRt.messages.value = [{ id: "p-1", role: "assistant", kind: "text", content: "advisor history" }];
    acopilotRt.busy.value = true;
    await settleUi(wrapper as any);

    advisorWs.onClose?.({ code: 1006, reason: "" });
    await settleUi(wrapper as any);

    expect(acopilotRt.connected.value).toBe(false);
    expect(acopilotRt.busy.value).toBe(true);

    advisorWs.onOpen?.();
    await settleUi(wrapper as any);
    advisorWs.onMessage?.({ type: "welcome", inFlight: false });
    await settleUi(wrapper as any);

    expect(acopilotRt.connected.value).toBe(true);

    acopilotRt.messages.value = [];
    advisorWs.onMessage?.({
      type: "history",
      items: [{ role: "ai", text: "advisor restored only", kind: "text", ts: Date.now() }],
    });
    await settleUi(wrapper as any);

    expect(acopilotRt.messages.value.map((entry: any) => entry.content)).toContain("advisor restored only");

    await controller.resumeAcopilotThread();
    expect(advisorWs.send).toHaveBeenCalledWith("task_resume");
    expect(acopilotRt.messages.value.map((entry: any) => entry.content)).toEqual(["advisor restored only"]);

    advisorWs.onMessage?.({
      type: "history",
      items: [{ role: "ai", text: "advisor resumed only", kind: "text", ts: Date.now() }],
    });
    await settleUi(wrapper as any);

    expect(acopilotRt.messages.value.map((entry: any) => entry.content)).toEqual(["advisor resumed only"]);
    wrapper.unmount();
  });

  it("keeps existing chat visible when advisor resume fails", async () => {
    const { wrapper, controller } = await mountController();

    const acopilotRt = controller.getAcopilotRuntime("default");
    const advisorWs = wsByChatSessionId.get("acopilot");

    expect(advisorWs).toBeTruthy();

    acopilotRt.messages.value = [{ id: "p-1", role: "assistant", kind: "text", content: "advisor history" }];
    await settleUi(wrapper as any);

    await controller.resumeAcopilotThread();
    expect(acopilotRt.messages.value.map((entry: any) => entry.content)).toEqual(["advisor history"]);

    advisorWs.onMessage?.({ type: "error", message: "advisor resume failed" });
    await settleUi(wrapper as any);

    expect(acopilotRt.messages.value.map((entry: any) => entry.content)).toEqual(["advisor history"]);
    expect(acopilotRt.laneStatus.value).toEqual({ kind: "error", message: "advisor resume failed" });
    wrapper.unmount();
  });

  it("suppresses resume attempts while lane input is locked", async () => {
    const { wrapper, controller } = await mountController();

    const acopilotRt = controller.getAcopilotRuntime("default");
    const advisorWs = wsByChatSessionId.get("acopilot");

    acopilotRt.inputLocked.value = true;

    await controller.resumeAcopilotThread();
    await settleUi(wrapper as any);

    expect(advisorWs.send).not.toHaveBeenCalledWith("task_resume");
    wrapper.unmount();
  });

  it("unlocks the target lane when a resume request is not accepted by the websocket", async () => {
    const { wrapper, controller } = await mountController();

    const acopilotRt = controller.getAcopilotRuntime("default");
    const advisorWs = wsByChatSessionId.get("acopilot");
    advisorWs.send.mockReturnValueOnce(false);

    await controller.resumeAcopilotThread();
    await settleUi(wrapper as any);

    expect(acopilotRt.inputLocked.value).toBe(false);
    expect(acopilotRt.resumeReplacePending).toBe(false);
    expect(acopilotRt.laneStatus.value).toEqual({
      kind: "error",
      message: "恢复上下文失败：WebSocket 尚未连接，请稍后重试",
    });
    wrapper.unmount();
  });
});
