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

function parseNotePath(url: string): { id: string; projectId: string } {
  const [path, query = ""] = url.split("?");
  const params = new URLSearchParams(query);
  return {
    id: decodeURIComponent(path.split("/").pop() ?? ""),
    projectId: (params.get("projectId") ?? "").trim(),
  };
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
      const { id, projectId } = parseNotePath(url);
      if (!projectId) throw new Error("projectId is required");
      const existing = store.find((note) => note.id === id && note.projectId === projectId);
      if (!existing) throw new Error("Note not found");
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
      const { id, projectId } = parseNotePath(url);
      if (!projectId) throw new Error("projectId is required");
      const exists = store.some((note) => note.id === id && note.projectId === projectId);
      if (!exists) throw new Error("Note not found");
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

  it("enforces project isolation, removes search/archive, supports keyboard/IME submit, edit, copy, promote auto-delete, and delete", async () => {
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

    // Mobile enterkeyhint and keyboard/IME submit semantics
    const input = wrapper.get('[data-testid="notes-quick-input"]');
    expect(input.attributes("enterkeyhint")).toBe("send");

    await input.setValue("Draft line");
    await input.trigger("keydown", { key: "Enter", shiftKey: true });
    await flushPromises();
    expect(api.post).not.toHaveBeenCalled();

    await input.trigger("keydown", { key: "Enter", isComposing: true });
    await input.trigger("keydown", { key: "Enter", keyCode: 229 });
    await flushPromises();
    expect(api.post).not.toHaveBeenCalled();

    // During IME composition, Enter is ignored while submit button stays enabled and sends DOM value
    await input.trigger("compositionstart");
    await input.setValue("中文闪念");
    await input.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(api.post).not.toHaveBeenCalled();
    expect(wrapper.get('[data-testid="notes-add-btn"]').attributes("disabled")).toBeUndefined();
    await wrapper.get('[data-testid="notes-add-btn"]').trigger("click");
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith("/api/notes", {
      projectId: "proj-a",
      content: "中文闪念",
    });

    // After composition ends (or submit resets composing), plain Enter submits normally
    await input.trigger("compositionend");
    await input.setValue("Add quick notes shortcut");
    await input.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(api.post).toHaveBeenCalledWith("/api/notes", {
      projectId: "proj-a",
      content: "Add quick notes shortcut",
    });
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(3);

    // Edit note passes projectId
    await wrapper.findAll('[data-testid="note-body"]')[0]!.trigger("click");
    await wrapper.get('[data-testid="note-edit-textarea"]').setValue("Add quick notes shortcut v2");
    await wrapper.get('[data-testid="note-save-edit-btn"]').trigger("click");
    await flushPromises();
    expect(api.patch).toHaveBeenCalledWith("/api/notes/note-4?projectId=proj-a", {
      content: "Add quick notes shortcut v2",
    });

    // Copy note
    await wrapper.findAll('[data-testid="note-copy-btn"]')[0]!.trigger("click");
    await flushPromises();
    expect(wrapper.findAll('[data-testid="note-copy-btn"]')[0]!.text()).toBe("已复制");

    // Promote auto-deletes the note with projectId and emits promote
    await wrapper.findAll('[data-testid="note-promote-btn"]')[0]!.trigger("click");
    await flushPromises();
    expect(api.delete).toHaveBeenCalledWith("/api/notes/note-4?projectId=proj-a");
    expect(wrapper.emitted("promote")?.[0]?.[0]).toMatchObject({
      id: "note-4",
      projectId: "proj-a",
      content: "Add quick notes shortcut v2",
    });
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(2);

    // Delete note passes projectId
    await wrapper.findAll('[data-testid="note-delete-btn"]')[0]!.trigger("click");
    await flushPromises();
    expect(api.delete).toHaveBeenCalledWith("/api/notes/note-3?projectId=proj-a");
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(1);

    // Switching project loads only that project's notes
    await wrapper.setProps({ projectId: "proj-b", projectName: "study" });
    await flushPromises();
    expect(api.get).toHaveBeenLastCalledWith("/api/notes?projectId=proj-b");
    expect(wrapper.get('[data-testid="notes-project-name"]').text()).toBe("study");
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(1);
    expect(wrapper.get('[data-testid="note-card"]').text()).toContain("Other project idea");

    wrapper.unmount();
  });

  it("clears previous project notes and draft immediately on switch, and prevents stale promote emissions or failed delete promotion", async () => {
    const pendingProjectB = Promise.withResolvers<{ notes: ProjectNoteItem[] }>();
    const pendingDelete = Promise.withResolvers<{ success: boolean }>();
    const api = {
      get: vi.fn((url: string) => {
        if (url.includes("projectId=proj-a")) {
          return Promise.resolve({
            notes: [
              {
                id: "note-a",
                projectId: "proj-a",
                content: "Project A secret",
                isArchived: false,
                createdAt: Date.now(),
                updatedAt: Date.now(),
              },
            ],
          });
        }
        return pendingProjectB.promise;
      }),
      post: vi.fn(),
      patch: vi.fn(),
      delete: vi
        .fn()
        .mockRejectedValueOnce(new Error("delete failed"))
        .mockReturnValueOnce(pendingDelete.promise),
    };

    const wrapper = mount(NotesDrawer, {
      props: {
        api,
        projectId: "proj-a",
        projectName: "ads",
        active: true,
      },
    });
    await flushPromises();
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(1);

    // Failed delete on promote keeps card and does not emit promote
    await wrapper.get('[data-testid="note-promote-btn"]').trigger("click");
    await flushPromises();
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(1);
    expect(wrapper.emitted("promote")).toBeUndefined();
    expect(wrapper.get('[data-testid="notes-error"]').text()).toContain("delete failed");

    // Start draft and in-flight promote, then switch project before delete resolves
    await wrapper.get('[data-testid="notes-quick-input"]').setValue("unsent proj-a draft");
    await wrapper.get('[data-testid="note-promote-btn"]').trigger("click");
    await wrapper.setProps({ projectId: "proj-b", projectName: "study" });
    await nextTick();

    // Old project notes and draft must clear immediately while proj-b load is still pending
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(0);
    expect((wrapper.get('[data-testid="notes-quick-input"]').element as HTMLTextAreaElement).value).toBe("");

    // Resolving the stale proj-a promote DELETE must not emit promote on proj-b
    pendingDelete.resolve({ success: true });
    await flushPromises();
    expect(wrapper.emitted("promote")).toBeUndefined();

    // Failing proj-b load keeps list empty (no proj-a fallback)
    pendingProjectB.reject(new Error("load failed"));
    await flushPromises();
    expect(wrapper.findAll('[data-testid="note-card"]')).toHaveLength(0);
    expect(wrapper.get('[data-testid="notes-error"]').text()).toContain("load failed");

    wrapper.unmount();
  });

  it("locks concurrent edit saves and preserves editing of a different note", async () => {
    const pendingPatch = Promise.withResolvers<ProjectNoteItem>();
    const note1: ProjectNoteItem = {
      id: "note-1",
      projectId: "proj-a",
      content: "First",
      isArchived: false,
      createdAt: Date.now() - 10_000,
      updatedAt: Date.now() - 10_000,
    };
    const note2: ProjectNoteItem = {
      id: "note-2",
      projectId: "proj-a",
      content: "Second",
      isArchived: false,
      createdAt: Date.now() - 20_000,
      updatedAt: Date.now() - 20_000,
    };
    const api = {
      get: vi.fn().mockResolvedValue({ notes: [note1, note2] }),
      post: vi.fn(),
      patch: vi.fn().mockReturnValue(pendingPatch.promise),
      delete: vi.fn(),
    };

    const wrapper = mount(NotesDrawer, {
      props: { api, projectId: "proj-a", projectName: "ads" },
    });
    await flushPromises();

    await wrapper.findAll('[data-testid="note-body"]')[0]!.trigger("click");
    await wrapper.get('[data-testid="note-edit-textarea"]').setValue("First updated");
    await wrapper.get('[data-testid="note-save-edit-btn"]').trigger("click");
    await nextTick();

    // Save button and card actions are disabled while PATCH is in-flight
    expect(wrapper.get('[data-testid="note-save-edit-btn"]').attributes("disabled")).toBeDefined();
    expect(wrapper.findAll('[data-testid="note-promote-btn"]')[0]!.attributes("disabled")).toBeDefined();

    // Switch to editing note-2 while note-1 PATCH is still pending
    await wrapper.findAll('[data-testid="note-body"]')[0]!.trigger("click");
    await wrapper.get('[data-testid="note-edit-textarea"]').setValue("Second draft");

    pendingPatch.resolve({ ...note1, content: "First updated" });
    await flushPromises();

    // Completing note-1 save must not cancel editing of note-2
    expect((wrapper.get('[data-testid="note-edit-textarea"]').element as HTMLTextAreaElement).value).toBe("Second draft");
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
      attachTo: document.body,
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

    // Start recording, stop to transcribe into draft and restore focus on visible textarea
    await wrapper.get('[data-testid="notes-mic-btn"]').trigger("click");
    await flushPromises();
    await wrapper.get('[data-testid="notes-voice-stop-btn"]').trigger("click");
    await flushPromises();
    await nextTick();

    const textareaEl = wrapper.get('[data-testid="notes-quick-input"]').element as HTMLTextAreaElement;
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(textareaEl.value).toBe("Voice note draft");
    expect(document.activeElement).toBe(textareaEl);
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

  it("cancels active voice transcription on project change, deactivation, and unmount", async () => {
    vi.stubGlobal("AudioContext", undefined);

    for (const action of ["projectSwitch", "deactivate", "unmount"] as const) {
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

      if (action === "projectSwitch") {
        await wrapper.setProps({ projectId: "proj-b" });
      } else if (action === "deactivate") {
        await wrapper.setProps({ active: false });
      } else {
        wrapper.unmount();
      }
      expect(signal.aborted).toBe(true);

      pending.resolve({ ok: true, json: async () => ({ ok: true, text: "stale voice text" }) } as Response);
      await flushPromises();
      expect(api.post).not.toHaveBeenCalled();
      if (action !== "unmount") {
        expect((wrapper.get('[data-testid="notes-quick-input"]').element as HTMLTextAreaElement).value).toBe("");
        wrapper.unmount();
      }
    }
  });

  it("uses full-width composer input, focuses textarea when clicking empty composer space, and caps autosize at 180px", async () => {
    vi.stubGlobal("AudioContext", undefined);
    const api = createMockApi([]);
    const wrapper = mount(NotesDrawer, {
      attachTo: document.body,
      props: {
        api,
        projectId: "proj-a",
        projectName: "ads",
        active: true,
      },
    });
    await flushPromises();

    const composer = wrapper.get('[data-testid="notes-composer"]');
    const actions = wrapper.get(".notesComposerActions");
    const textarea = wrapper.get('[data-testid="notes-quick-input"]');
    const textareaEl = textarea.element as HTMLTextAreaElement;

    expect(composer.classes()).not.toContain("notesComposer--recording");
    expect(document.activeElement).not.toBe(textareaEl);

    // Clicking composer container padding or empty space in bottom actions row focuses textarea.
    await composer.trigger("click");
    expect(document.activeElement).toBe(textareaEl);

    textareaEl.blur();
    expect(document.activeElement).not.toBe(textareaEl);

    await actions.trigger("click");
    expect(document.activeElement).toBe(textareaEl);

    // Autosize grows cleanly up to 180px before enabling scroll.
    Object.defineProperty(textareaEl, "scrollHeight", {
      configurable: true,
      get: () => 240,
    });
    await textarea.setValue("Line 1\nLine 2\nLine 3\nLine 4\nLine 5\nLine 6\nLine 7");
    await nextTick();
    expect(textareaEl.style.height).toBe("180px");
    expect(textareaEl.style.overflowY).toBe("auto");

    // In recording mode, clicking the composer shell must not focus the hidden textarea.
    textareaEl.blur();
    await wrapper.get('[data-testid="notes-mic-btn"]').trigger("click");
    await flushPromises();
    expect(composer.classes()).toContain("notesComposer--recording");
    await composer.trigger("click");
    expect(document.activeElement).not.toBe(textareaEl);

    await wrapper.get('[data-testid="notes-voice-cancel-btn"]').trigger("click");
    await flushPromises();
    wrapper.unmount();
  });
});
