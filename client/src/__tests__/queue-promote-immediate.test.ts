import { afterEach, describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";

import MainChatComposerPanel from "../components/MainChatComposerPanel.vue";
import { createChatActions } from "../app/chat";
import { createProjectRuntime } from "../app/projectRuntime";
import type { AppContext } from "../app/controller";

describe("queue promote and immediate send (Issue #855 Scheme A)", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    document.body.innerHTML = "";
  });

  it("shows stop button when busy with empty draft, swaps to queue send button when typing, and supports Ctrl/Cmd+Enter immediate send", async () => {
    const wrapper = mount(MainChatComposerPanel, {
      props: {
        queuedPrompts: [
          { id: "q-1", text: "first queued", imagesCount: 0, deliveryStatus: "queued" },
          { id: "q-2", text: "second queued", imagesCount: 0, deliveryStatus: "queued" },
          { id: "q-3", text: "failed queued", imagesCount: 0, deliveryStatus: "failed", queueError: "boom" },
        ],
        pendingImages: [],
        connected: true,
        busy: true,
      },
      attachTo: document.body,
    });
    await wrapper.vm.$nextTick();

    // Busy + empty draft -> stop button visible, send button hidden.
    expect(wrapper.find(".stopIcon").exists()).toBe(true);
    expect(wrapper.find('[data-testid="composer-send-btn"]').exists()).toBe(false);

    // Queued items show immediate-promote button; failed items hide it.
    expect(wrapper.find('[data-testid="queue-promote-q-1"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="queue-promote-q-2"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="queue-promote-q-3"]').exists()).toBe(false);

    await wrapper.get('[data-testid="queue-promote-q-2"]').trigger("click");
    expect(wrapper.emitted("promoteQueued")).toEqual([["q-2"]]);

    // Typing while busy reveals the send button in queue mode.
    const textarea = wrapper.get("textarea.composer-input");
    await textarea.setValue("follow-up task");
    await wrapper.vm.$nextTick();
    expect(wrapper.find(".stopIcon").exists()).toBe(false);
    const sendBtn = wrapper.get('[data-testid="composer-send-btn"]');
    expect(sendBtn.attributes("data-queue-mode")).toBe("queue");

    // Clicking send emits normal queued send and restores stop button once cleared.
    await sendBtn.trigger("click");
    await wrapper.vm.$nextTick();
    expect(wrapper.emitted("send")).toEqual([["follow-up task"]]);
    expect(wrapper.find(".stopIcon").exists()).toBe(true);

    // Ctrl+Enter while busy emits sendImmediate.
    await textarea.setValue("urgent fix");
    await wrapper.vm.$nextTick();
    await textarea.trigger("keydown", { key: "Enter", ctrlKey: true });
    await wrapper.vm.$nextTick();
    expect(wrapper.emitted("sendImmediate")).toEqual([["urgent fix"]]);
    expect(wrapper.find(".stopIcon").exists()).toBe(true);

    wrapper.unmount();
  });

  it("promotes a server-tracked queued prompt to the front and sends promote_prompt over WS", async () => {
    const rt = createProjectRuntime({ maxLiveActivitySteps: 5 });
    rt.connected.value = true;
    rt.busy.value = true;
    rt.turnInFlight = true;
    const promotePrompt = vi.fn(() => true);
    const sendPrompt = vi.fn(() => true);
    rt.ws = {
      promotePrompt,
      sendPrompt,
      cancelPrompt: vi.fn(() => true),
      interrupt: vi.fn(() => true),
    } as never;

    rt.queuedPrompts.value = [
      {
        id: "q-1",
        clientMessageId: "cm-1",
        text: "first",
        images: [],
        createdAt: 1,
        deliveryStatus: "queued",
        serverQueueTracked: true,
      },
      {
        id: "q-2",
        clientMessageId: "cm-2",
        text: "second",
        images: [],
        createdAt: 2,
        deliveryStatus: "queued",
        serverQueueTracked: true,
      },
    ];

    let seq = 0;
    const ctx = {
      runtimeOrActive: () => rt,
      randomId: (p: string) => `${p}-${++seq}`,
      randomUuid: () => `uuid-${++seq}`,
      api: { post: vi.fn() },
    } as unknown as AppContext;
    const chat = createChatActions(ctx);

    chat.promoteQueuedPrompt("q-2", rt);
    expect(rt.queuedPrompts.value.map((q) => q.clientMessageId)).toEqual(["cm-2", "cm-1"]);
    expect(promotePrompt).toHaveBeenCalledWith("cm-2");

    // Enqueueing with interruptCurrent sends mode: "interrupt" in the prompt payload.
    chat.enqueuePrompt("drop everything", [], rt, { interruptCurrent: true });
    await Promise.resolve();
    await Promise.resolve();
    expect(sendPrompt).toHaveBeenCalledTimes(1);
    const [payload] = sendPrompt.mock.calls[0]!;
    expect(payload).toMatchObject({
      text: "drop everything",
      mode: "interrupt",
    });
  });
});
