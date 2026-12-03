import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { nextTick } from "vue";

import NotesDrawer, { type ProjectNoteItem } from "../components/NotesDrawer.vue";

vi.mock("../lib/clipboard", () => ({
  copyTextToClipboard: vi.fn(async () => true),
}));

class FakeMediaRecorder {
  static latest: FakeMediaRecorder | null = null;

  static isTypeSupported(): boolean {
    return true;
  }

  public mimeType = "audio/webm";
  public ondataavailable: ((ev: { data: Blob }) => void) | null = null;
  public onstop: (() => void) | null = null;
  public onerror: (() => void) | null = null;

  constructor(_stream: MediaStream, options?: { mimeType?: string }) {
    this.mimeType = options?.mimeType || this.mimeType;
    FakeMediaRecorder.latest = this;
  }

  start(): void {
    // no-op
  }

  stop(): void {
    this.ondataavailable?.({ data: new Blob(["audio"], { type: this.mimeType }) });
    this.onstop?.();
  }
}

function createMockApi(initial: ProjectNoteItem[]) {
  let store = [...initial];
  let seq = initial.length;
  return {
    get: vi.fn(async (url: string) => {
      const params = new URLSearchParams(url.split("?")[1] ?? "");
      const projectId = (params.get("projectId") ?? "").trim();
      if (!projectId) {
        throw new Error("projectId is required");
      }
      const notes = store.filter((note) => note.projectId === projectId && !note.isArchived);
      return { notes };
    }),
    post: vi.fn(async (_url: string, body: { projectId: string; content: string }) => {
      seq += 1;
      const created: ProjectNoteItem = {
        id: `note-${seq}`,
        projectId: body.projectId,
        content: body.content,
        isArchived: false,
        createdAt: Date.now(),
        updatedAt: Date.now(),
      };
      store = [created, ...store];
      return created;
    }),
    patch: vi.fn(async (url: string, body: { content?: string }) => {
      const id = decodeURIComponent(url.split("/").pop() ?? "");
      store = store.map((note) =>
        note.id === id
          ? {
              ...note,
              content: body.content ?? note.content,
              updatedAt: Date.now(),
            }
          : note,
      );
      return store.find((note) => note.id === id)!;
    }),
    delete: vi.fn(async (url: string) => {
      const id = decodeURIComponent(url.split("/").pop() ?? "");
      store = store.filter((note) => note.id !== id);
      return { success: true };
    }),
  };
}

describe("NotesDrawer", () => {
  const originalMediaRecorder = globalThis.MediaRecorder;
  const originalMediaDevices = navigator.mediaDevices;
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    (globalThis as { MediaRecorder?: typeof MediaRecorder }).MediaRecorder =
      FakeMediaRecorder as unknown as typeof MediaRecorder;
    Object.defineProperty(navigator, "mediaDevices", {
      configurable: true,
      value: {
        getUserMedia: vi.fn().mockResolvedValue({
          getTracks: () => [{ stop: vi.fn() }],
        }),
      },
    });
  });

  afterEach(() => {
    FakeMediaRecorder.latest = null;
    vi.unstubAllGlobals();
    globalThis.fetch = originalFetch;
    (globalThis as { MediaRecorder?: typeof MediaRecorder }).MediaRecorder = originalMediaRecorder;
    Object.defineProperty(navigator, "mediaDevices", {
      configurable: true,
      value: originalMediaDevices,
    });
  });

  it("enforces project isolation, removes search/archive, supports keyboard submit, edit, copy, promote auto-delete, and delete", async () => {
    const api = createMockApi([
      {
        id: "note-a",
        projectId: "proj-a",
        content: "Fix **timeout** watchdog",
        isArchived: false,
        createdAt: Date.now() - 60_000,
        updatedAt: Date.now() - 60_000,
      },
      {
        id: "note-b",
        projectId: "proj-b",
        content: "Other project idea",
        isArchived: false,
        createdAt: Date.now() - 120_000,
        updatedAt: Date.now() - 120_000,
      },
    ]);

    const wrapper = mount(NotesDrawer, {
      props: {
        api,
        projectId: "proj-a",
        projectName: "ads",
      },
    });
    await flushPromises();

    // Removed controls must not render
    expect(wrapper.find('[data-testid="notes-search-input"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="notes-scope-all"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="notes-include-archived"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="note-archive-btn"]').exists()).toBe(false);

    // Scoped to current project
    expect(api.get).toHaveBeenCalledWith("/api/notes?projectId=proj-a");
    expect(wrapper.get('[data-testid="notes-project-name"]').text()).toBe("ads");
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(1);
    expect(wrapper.get('[data-testid="note-card"]').text()).toContain("timeout");
    expect(wrapper.get('[data-testid="note-card"]').text()).not.toContain("Other project idea");

    // Mobile enterkeyhint and keyboard submit semantics
    const input = wrapper.get('[data-testid="notes-quick-input"]');
    expect(input.attributes("enterkeyhint")).toBe("send");

    await input.setValue("Draft line");
    await input.trigger("keydown", { key: "Enter", shiftKey: true });
    await flushPromises();
    expect(api.post).not.toHaveBeenCalled();

    await input.trigger("keydown", { key: "Enter", isComposing: true });
    await flushPromises();
    expect(api.post).not.toHaveBeenCalled();

    await input.setValue("Add quick notes shortcut");
    await input.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith("/api/notes", {
      projectId: "proj-a",
      content: "Add quick notes shortcut",
    });
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(2);

    // Edit note
    await wrapper.findAll('[data-testid="note-body"]')[0]!.trigger("click");
    await wrapper.get('[data-testid="note-edit-textarea"]').setValue("Add quick notes shortcut v2");
    await wrapper.get('[data-testid="note-save-edit-btn"]').trigger("click");
    await flushPromises();
    expect(api.patch).toHaveBeenCalledWith("/api/notes/note-3", {
      content: "Add quick notes shortcut v2",
    });

    // Copy note
    await wrapper.findAll('[data-testid="note-copy-btn"]')[0]!.trigger("click");
    await flushPromises();
    expect(wrapper.findAll('[data-testid="note-copy-btn"]')[0]!.text()).toBe("已复制");

    // Promote auto-deletes the note and emits promote
    await wrapper.findAll('[data-testid="note-promote-btn"]')[0]!.trigger("click");
    await flushPromises();
    expect(api.delete).toHaveBeenCalledWith("/api/notes/note-3");
    expect(wrapper.emitted("promote")?.[0]?.[0]).toMatchObject({
      id: "note-3",
      projectId: "proj-a",
      content: "Add quick notes shortcut v2",
    });
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(1);

    // Delete remaining note
    await wrapper.findAll('[data-testid="note-delete-btn"]')[0]!.trigger("click");
    await flushPromises();
    expect(api.delete).toHaveBeenCalledWith("/api/notes/note-a");
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(0);

    // Switching project loads only that project's notes
    await wrapper.setProps({ projectId: "proj-b", projectName: "study" });
    await flushPromises();
    expect(api.get).toHaveBeenLastCalledWith("/api/notes?projectId=proj-b");
    expect(wrapper.get('[data-testid="notes-project-name"]').text()).toBe("study");
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(1);
    expect(wrapper.get('[data-testid="note-card"]').text()).toContain("Other project idea");

    wrapper.unmount();
  });

  it("supports voice dictation insert, cancel, and stop-and-add inside the unified composer", async () => {
    vi.stubGlobal("AudioContext", undefined);
    const trackStop = vi.fn();
    Object.defineProperty(navigator, "mediaDevices", {
      configurable: true,
      value: {
        getUserMedia: vi.fn().mockResolvedValue({
          getTracks: () => [{ stop: trackStop }],
        }),
      },
    });

    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce({
        ok: true,
        status: 200,
        json: async () => ({ ok: true, text: "Voice note draft" }),
      })
      .mockResolvedValueOnce({
        ok: true,
        status: 200,
        json: async () => ({ ok: true, text: "Direct voice note" }),
      });
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    const api = createMockApi([]);
    const wrapper = mount(NotesDrawer, {
      props: {
        api,
        projectId: "proj-a",
        projectName: "ads",
        active: true,
      },
    });
    await flushPromises();

    // Start recording and cancel
    await wrapper.get('[data-testid="notes-mic-btn"]').trigger("click");
    await flushPromises();
    expect(wrapper.find(".notesComposer--recording").exists()).toBe(true);
    expect(wrapper.find('[data-testid="notes-voice-cancel-btn"]').exists()).toBe(true);
    expect(wrapper.find(".voiceEqualizerBars").exists()).toBe(true);

    await wrapper.get('[data-testid="notes-voice-cancel-btn"]').trigger("click");
    await flushPromises();
    expect(wrapper.find(".notesComposer--recording").exists()).toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
    expect(trackStop).toHaveBeenCalledTimes(1);

    // Start recording, stop to transcribe into draft
    await wrapper.get('[data-testid="notes-mic-btn"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="notes-voice-stop-btn"]').trigger("click");
    await flushPromises();
    await nextTick();

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect((wrapper.get('[data-testid="notes-quick-input"]').element as HTMLTextAreaElement).value).toBe("Voice note draft");
    expect(wrapper.get('[data-testid="notes-voice-status"]').text()).toContain("已追加语音文本");
    expect(api.post).not.toHaveBeenCalled();

    // Clear draft, start recording, and click submit button to stop-and-add directly
    await wrapper.get('[data-testid="notes-quick-input"]').setValue("");
    await wrapper.get('[data-testid="notes-mic-btn"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="notes-add-btn"]').trigger("click");
    await flushPromises();

    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(api.post).toHaveBeenCalledWith("/api/notes", {
      projectId: "proj-a",
      content: "Direct voice note",
    });
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(1);

    wrapper.unmount();
  });

  it("cancels active voice transcription when project changes or drawer becomes inactive", async () => {
    vi.stubGlobal("AudioContext", undefined);
    const pending = Promise.withResolvers<Response>();
    const fetchMock = vi.fn().mockReturnValue(pending.promise);
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    const api = createMockApi([]);
    const wrapper = mount(NotesDrawer, {
      props: {
        api,
        projectId: "proj-a",
        projectName: "ads",
        active: true,
      },
    });
    await flushPromises();

    await wrapper.get('[data-testid="notes-mic-btn"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="notes-add-btn"]').trigger("click");
    await flushPromises();

    const signal = fetchMock.mock.calls[0]?.[1]?.signal as AbortSignal;
    expect(signal.aborted).toBe(false);

    await wrapper.setProps({ projectId: "proj-b" });
    expect(signal.aborted).toBe(true);

    pending.resolve({ ok: true, json: async () => ({ ok: true, text: "stale voice text" }) } as Response);
    await flushPromises();
    expect(api.post).not.toHaveBeenCalled();
    expect((wrapper.get('[data-testid="notes-quick-input"]').element as HTMLTextAreaElement).value).toBe("");

    wrapper.unmount();
  });
});
