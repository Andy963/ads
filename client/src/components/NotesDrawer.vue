<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { Close } from "@element-plus/icons-vue";

import MarkdownContent from "./MarkdownContent.vue";
import {
  buildVoiceBarStyle,
  insertTranscriptIntoTextarea,
  useVoiceDictation,
} from "../composables/useVoiceDictation";
import { copyTextToClipboard } from "../lib/clipboard";

export type ProjectNoteItem = {
  id: string;
  authUserId?: string;
  projectId: string;
  content: string;
  isArchived: boolean;
  createdAt: number;
  updatedAt: number;
};

type NotesApiClient = {
  get: <T>(url: string) => Promise<T>;
  post: <T>(url: string, body: unknown) => Promise<T>;
  patch: <T>(url: string, body: unknown) => Promise<T>;
  delete: <T>(url: string) => Promise<T>;
};

const props = withDefaults(
  defineProps<{
    api: NotesApiClient;
    projectId: string;
    projectName?: string;
    apiToken?: string;
    active?: boolean;
  }>(),
  {
    projectName: "",
    apiToken: "",
    active: true,
  },
);

const emit = defineEmits<{
  (e: "close"): void;
  (e: "promote", note: ProjectNoteItem): void;
}>();

const notes = ref<ProjectNoteItem[]>([]);
const loading = ref(false);
const submitting = ref(false);
const error = ref<string | null>(null);
const draft = ref("");
const editingId = ref<string | null>(null);
const editDraft = ref("");
const copiedId = ref<string | null>(null);
const busyNoteIds = ref<Set<string>>(new Set());
const quickAddRef = ref<HTMLTextAreaElement | null>(null);

let unmounted = false;
let composing = false;
let loadGeneration = 0;
let submitSeq = 0;

onBeforeUnmount(() => {
  unmounted = true;
});

const normalizedProjectId = computed(() => String(props.projectId ?? "").trim());
const displayProjectName = computed(() => String(props.projectName ?? "").trim());

function noteUrl(noteId: string, projectId: string): string {
  const params = new URLSearchParams({ projectId });
  return `/api/notes/${encodeURIComponent(noteId)}?${params.toString()}`;
}

function setDraft(value: string): void {
  draft.value = value;
  const el = quickAddRef.value;
  if (el && el.value !== value) {
    el.value = value;
  }
}

function formatRelativeTime(ts: number): string {
  if (!Number.isFinite(ts) || ts <= 0) return "";
  const diffMs = Math.max(0, Date.now() - ts);
  const minutes = Math.floor(diffMs / 60_000);
  if (minutes < 1) return "刚刚";
  if (minutes < 60) return `${minutes} 分钟前`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} 小时前`;
  const days = Math.floor(hours / 24);
  if (days < 7) return `${days} 天前`;
  return new Date(ts).toLocaleDateString();
}

function resizeQuickAdd(): void {
  const el = quickAddRef.value;
  if (!el) return;
  el.style.height = "auto";
  const maxHeight = 180;
  const nextHeight = Math.min(el.scrollHeight, maxHeight);
  el.style.height = `${nextHeight}px`;
  el.style.overflowY = el.scrollHeight > maxHeight ? "auto" : "hidden";
}

function voiceBarStyle(level: number, index: number, total: number): Record<string, string> {
  return buildVoiceBarStyle(level, index, total, voiceWaveformReactive.value, 6, 32);
}

async function loadNotes(): Promise<void> {
  const generation = ++loadGeneration;
  const pid = normalizedProjectId.value;
  notes.value = [];
  if (!pid) {
    loading.value = false;
    error.value = null;
    return;
  }
  loading.value = true;
  error.value = null;
  try {
    const params = new URLSearchParams({ projectId: pid });
    const response = await props.api.get<{ notes?: ProjectNoteItem[] }>(`/api/notes?${params.toString()}`);
    if (unmounted || generation !== loadGeneration) return;
    notes.value = Array.isArray(response?.notes) ? response.notes : [];
  } catch (err) {
    if (unmounted || generation !== loadGeneration) return;
    notes.value = [];
    error.value = err instanceof Error ? err.message : "加载闪念失败";
  } finally {
    if (!unmounted && generation === loadGeneration) {
      loading.value = false;
    }
  }
}

const {
  recording,
  transcribing,
  voiceStatusKind,
  voiceStatusMessage,
  voiceWaveformLevels,
  voiceWaveformReactive,
  toggleRecording,
  cancelRecording,
  stopAndSubmit,
} = useVoiceDictation({
  getApiToken: () => props.apiToken,
  isStartBlocked: () => submitting.value || !normalizedProjectId.value,
  isActive: () => props.active,
  getScope: () => normalizedProjectId.value,
  onTranscript: (text) =>
    insertTranscriptIntoTextarea(text, {
      getValue: () => quickAddRef.value?.value ?? draft.value,
      setValue: setDraft,
      getElement: () => quickAddRef.value,
    }),
  onSubmitAfterTranscribe: async () => {
    await addNote();
  },
});

async function addNote(): Promise<void> {
  if (recording.value || transcribing.value) return;
  const el = quickAddRef.value;
  if (composing) el?.blur();
  const content = (el?.value ?? draft.value).trim();
  const pid = normalizedProjectId.value;
  if (!content || !pid || submitting.value) return;
  const seq = ++submitSeq;
  submitting.value = true;
  error.value = null;
  try {
    const created = await props.api.post<ProjectNoteItem>("/api/notes", {
      projectId: pid,
      content,
    });
    if (unmounted || normalizedProjectId.value !== pid) return;
    notes.value = [created, ...notes.value];
    setDraft("");
    composing = false;
    await nextTick();
    resizeQuickAdd();
  } catch (err) {
    if (!unmounted && normalizedProjectId.value === pid) {
      error.value = err instanceof Error ? err.message : "保存闪念失败";
    }
  } finally {
    if (!unmounted && seq === submitSeq) {
      submitting.value = false;
    }
  }
}

function onSubmitBtnClick(): void {
  if (recording.value) {
    stopAndSubmit();
    return;
  }
  void addNote();
}

function onQuickAddInput(): void {
  if (quickAddRef.value) {
    draft.value = quickAddRef.value.value;
  }
  resizeQuickAdd();
}

function onCompositionStart(): void {
  composing = true;
}

function onCompositionEnd(): void {
  composing = false;
  onQuickAddInput();
}

function onQuickAddKeydown(ev: KeyboardEvent): void {
  if (ev.key !== "Enter") return;
  if (composing || ev.isComposing || ev.keyCode === 229) return;
  if (ev.altKey || ev.shiftKey || ev.ctrlKey || ev.metaKey) return;
  ev.preventDefault();
  void addNote();
}

function onComposerClick(event: MouseEvent): void {
  if (recording.value || transcribing.value) return;
  const target = event.target as HTMLElement | null;
  if (target?.closest("button, a, input, textarea, [role='button']")) return;
  quickAddRef.value?.focus();
}

function beginEdit(note: ProjectNoteItem): void {
  editingId.value = note.id;
  editDraft.value = note.content;
}

function cancelEdit(): void {
  editingId.value = null;
  editDraft.value = "";
}

function setNoteBusy(id: string, busy: boolean): void {
  const next = new Set(busyNoteIds.value);
  if (busy) {
    next.add(id);
  } else {
    next.delete(id);
  }
  busyNoteIds.value = next;
}

async function saveEdit(note: ProjectNoteItem): Promise<void> {
  const pid = normalizedProjectId.value;
  if (!pid || note.projectId !== pid || busyNoteIds.value.has(note.id)) return;
  const nextContent = editDraft.value.trim();
  if (!nextContent) {
    error.value = "闪念内容不能为空";
    return;
  }
  error.value = null;
  setNoteBusy(note.id, true);
  try {
    const updated = await props.api.patch<ProjectNoteItem>(noteUrl(note.id, pid), {
      content: nextContent,
    });
    if (unmounted || normalizedProjectId.value !== pid) return;
    notes.value = notes.value.map((item) => (item.id === note.id ? updated : item));
    if (editingId.value === note.id) cancelEdit();
  } catch (err) {
    if (!unmounted && normalizedProjectId.value === pid) {
      error.value = err instanceof Error ? err.message : "更新闪念失败";
    }
  } finally {
    if (!unmounted && normalizedProjectId.value === pid) {
      setNoteBusy(note.id, false);
    }
  }
}

async function deleteNote(note: ProjectNoteItem): Promise<void> {
  const pid = normalizedProjectId.value;
  if (!pid || note.projectId !== pid || busyNoteIds.value.has(note.id)) return;
  error.value = null;
  setNoteBusy(note.id, true);
  try {
    await props.api.delete(noteUrl(note.id, pid));
    if (unmounted || normalizedProjectId.value !== pid) return;
    notes.value = notes.value.filter((item) => item.id !== note.id);
    if (editingId.value === note.id) cancelEdit();
  } catch (err) {
    if (!unmounted && normalizedProjectId.value === pid) {
      error.value = err instanceof Error ? err.message : "删除闪念失败";
    }
  } finally {
    if (!unmounted && normalizedProjectId.value === pid) {
      setNoteBusy(note.id, false);
    }
  }
}

async function copyNote(note: ProjectNoteItem): Promise<void> {
  const ok = await copyTextToClipboard(note.content);
  if (!ok || unmounted) return;
  copiedId.value = note.id;
  setTimeout(() => {
    if (!unmounted && copiedId.value === note.id) copiedId.value = null;
  }, 1500);
}

async function promoteNote(note: ProjectNoteItem): Promise<void> {
  const pid = normalizedProjectId.value;
  if (!pid || note.projectId !== pid || busyNoteIds.value.has(note.id)) return;
  error.value = null;
  setNoteBusy(note.id, true);
  try {
    await props.api.delete(noteUrl(note.id, pid));
    if (unmounted || normalizedProjectId.value !== pid) return;
    notes.value = notes.value.filter((item) => item.id !== note.id);
    if (editingId.value === note.id) cancelEdit();
    if (props.active) {
      emit("promote", note);
    }
  } catch (err) {
    if (!unmounted && normalizedProjectId.value === pid) {
      error.value = err instanceof Error ? err.message : "开启会话失败";
    }
  } finally {
    if (!unmounted && normalizedProjectId.value === pid) {
      setNoteBusy(note.id, false);
    }
  }
}

watch([recording, transcribing], ([isRecording, isTranscribing]) => {
  if (isRecording || isTranscribing) {
    composing = false;
  }
});

watch(normalizedProjectId, () => {
  submitSeq += 1;
  submitting.value = false;
  composing = false;
  setDraft("");
  cancelEdit();
  busyNoteIds.value = new Set();
  notes.value = [];
  error.value = null;
  void loadNotes();
  void nextTick().then(resizeQuickAdd);
});

watch(
  [draft, recording, transcribing],
  () => {
    if (!recording.value && !transcribing.value) {
      resizeQuickAdd();
    }
  },
  { flush: "post" },
);

onMounted(() => {
  void loadNotes();
  resizeQuickAdd();
});
</script>

<template>
  <section class="notesDrawer" data-testid="notes-drawer" aria-label="闪念">
    <header class="notesHeader">
      <div class="notesTitleGroup">
        <h2 class="notesTitle">闪念</h2>
        <span class="notesCount">{{ notes.length }}</span>
        <span v-if="displayProjectName" class="notesProjectTag" data-testid="notes-project-name" :title="displayProjectName">
          {{ displayProjectName }}
        </span>
      </div>
      <button
        type="button"
        class="notesCloseBtn"
        title="关闭"
        aria-label="关闭闪念"
        data-testid="notes-close-btn"
        @click="emit('close')"
      >
        <el-icon :size="16" aria-hidden="true"><Close /></el-icon>
      </button>
    </header>

    <div
      class="notesComposer"
      :class="{ 'notesComposer--recording': recording || transcribing }"
      data-testid="notes-composer"
      @click="onComposerClick"
    >
      <button
        v-if="recording || transcribing"
        type="button"
        class="notesVoiceCancelBtn"
        title="取消录音"
        aria-label="取消录音"
        data-testid="notes-voice-cancel-btn"
        @click="cancelRecording"
      >
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <line x1="18" y1="6" x2="6" y2="18" />
          <line x1="6" y1="6" x2="18" y2="18" />
        </svg>
      </button>

      <div v-if="recording || transcribing" class="notesVoiceWaveform" aria-hidden="true">
        <div
          v-if="recording"
          class="voiceEqualizerBars"
          :class="{ 'voiceEqualizerBars--reactive': voiceWaveformReactive }"
        >
          <span
            v-for="(level, i) in voiceWaveformLevels"
            :key="`notes-eq-${i}`"
            class="eqBar"
            :style="voiceBarStyle(level, i, voiceWaveformLevels.length)"
          />
        </div>
        <div v-else class="notesVoiceTranscribing">
          <span class="notesVoiceSpinner" />
          <span class="notesVoiceTranscribingText">正在转录语音…</span>
        </div>
      </div>

      <textarea
        v-show="!recording && !transcribing"
        ref="quickAddRef"
        class="notesComposerInput"
        rows="1"
        enterkeyhint="send"
        aria-label="记录闪念"
        placeholder="记录一个新想法..."
        data-testid="notes-quick-input"
        @input="onQuickAddInput"
        @change="onQuickAddInput"
        @compositionstart="onCompositionStart"
        @compositionend="onCompositionEnd"
        @keydown="onQuickAddKeydown"
      />

      <div class="notesComposerActions" :class="{ 'notesComposerActions--recording': recording || transcribing }">
        <button
          v-if="recording || transcribing"
          type="button"
          class="notesIconBtn notesVoiceStopBtn"
          :disabled="transcribing"
          title="停止录音并输入"
          aria-label="停止录音并输入"
          data-testid="notes-voice-stop-btn"
          @click="toggleRecording"
        >
          <svg width="12" height="12" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
            <rect x="4" y="4" width="12" height="12" rx="2" />
          </svg>
        </button>
        <button
          v-else
          type="button"
          class="notesIconBtn notesMicBtn"
          :disabled="submitting || transcribing || !normalizedProjectId"
          title="语音输入"
          aria-label="语音输入"
          data-testid="notes-mic-btn"
          @click="toggleRecording"
        >
          <svg width="18" height="18" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
            <path d="M10 13.5a3 3 0 0 0 3-3V6a3 3 0 0 0-6 0v4.5a3 3 0 0 0 3 3Z" />
            <path
              d="M5.5 10.5a.75.75 0 0 1 .75.75 3.75 3.75 0 1 0 7.5 0 .75.75 0 0 1 1.5 0 5.25 5.25 0 0 1-4.5 5.19V18a.75.75 0 0 1-1.5 0v-1.56a5.25 5.25 0 0 1-4.5-5.19.75.75 0 0 1 .75-.75Z"
            />
          </svg>
        </button>

        <button
          type="button"
          class="notesSubmitBtn"
          :class="{ 'notesSubmitBtn--activeVoice': recording }"
          :disabled="recording ? (submitting || !normalizedProjectId) : (submitting || !draft.trim() || !normalizedProjectId || transcribing)"
          :title="recording ? '停止并直接添加' : '添加闪念'"
          :aria-label="recording ? '停止并直接添加' : '添加闪念'"
          data-testid="notes-add-btn"
          @click="onSubmitBtnClick"
        >
          <svg width="17" height="17" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
            <path
              fill-rule="evenodd"
              d="M10 3a.75.75 0 0 1 .53.22l4.5 4.5a.75.75 0 1 1-1.06 1.06l-3.22-3.22V16a.75.75 0 0 1-1.5 0V5.56L6.03 8.78A.75.75 0 1 1 4.97 7.72l4.5-4.5A.75.75 0 0 1 10 3Z"
              clip-rule="evenodd"
            />
          </svg>
        </button>
      </div>
    </div>

    <div
      v-if="(voiceStatusKind === 'ok' || voiceStatusKind === 'error') && voiceStatusMessage"
      class="notesVoiceStatus"
      :class="voiceStatusKind"
      role="status"
      aria-live="polite"
      data-testid="notes-voice-status"
    >
      {{ voiceStatusMessage }}
    </div>

    <div v-if="error" class="notesError" role="alert" data-testid="notes-error">{{ error }}</div>

    <div class="notesList" data-testid="notes-list">
      <div v-if="loading && !notes.length" class="notesEmpty">正在加载闪念...</div>
      <div v-else-if="!notes.length" class="notesEmpty" data-testid="notes-empty">
        还没有闪念，想到什么随时记下来。
      </div>
      <article
        v-for="note in notes"
        :key="note.id"
        class="noteCard"
        :data-note-id="note.id"
        data-testid="note-card"
      >
        <div class="noteMeta">
          <span class="noteTimestamp">{{ formatRelativeTime(note.updatedAt || note.createdAt) }}</span>
        </div>

        <div v-if="editingId === note.id" class="noteEditWrap">
          <textarea
            v-model="editDraft"
            class="noteEditTextarea"
            rows="3"
            data-testid="note-edit-textarea"
            @keydown.esc.stop="cancelEdit"
          />
          <div class="noteEditActions">
            <button
              type="button"
              class="noteActionBtn noteActionBtn--primary"
              :disabled="busyNoteIds.has(note.id)"
              data-testid="note-save-edit-btn"
              @click="saveEdit(note)"
            >
              保存
            </button>
            <button
              type="button"
              class="noteActionBtn"
              :disabled="busyNoteIds.has(note.id)"
              data-testid="note-cancel-edit-btn"
              @click="cancelEdit"
            >
              取消
            </button>
          </div>
        </div>
        <div
          v-else
          class="noteBody"
          role="button"
          tabindex="0"
          title="点击编辑"
          data-testid="note-body"
          @click="beginEdit(note)"
          @keydown.enter.prevent="beginEdit(note)"
        >
          <MarkdownContent :content="note.content" />
        </div>

        <div class="noteActions">
          <button
            type="button"
            class="noteActionBtn noteActionBtn--promote"
            :disabled="busyNoteIds.has(note.id)"
            data-testid="note-promote-btn"
            @click="promoteNote(note)"
          >
            开启会话
          </button>
          <button
            type="button"
            class="noteActionBtn"
            data-testid="note-copy-btn"
            @click="copyNote(note)"
          >
            {{ copiedId === note.id ? "已复制" : "复制" }}
          </button>
          <button
            type="button"
            class="noteActionBtn noteActionBtn--danger"
            :disabled="busyNoteIds.has(note.id)"
            data-testid="note-delete-btn"
            @click="deleteNote(note)"
          >
            删除
          </button>
        </div>
      </article>
    </div>
  </section>
</template>

<style scoped>
.notesDrawer {
  display: flex;
  flex-direction: column;
  gap: 12px;
  height: min(76vh, 680px);
  padding: 16px;
  background: var(--surface);
  color: var(--text);
  box-sizing: border-box;
}
.notesHeader {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  flex-shrink: 0;
}
.notesTitleGroup {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}
.notesTitle {
  margin: 0;
  font-size: 17px;
  font-weight: 700;
  flex-shrink: 0;
}
.notesCount {
  font-size: 12px;
  padding: 1px 8px;
  border-radius: 999px;
  background: var(--selection-bg);
  color: var(--accent);
  font-weight: 600;
  flex-shrink: 0;
}
.notesProjectTag {
  font-size: 12px;
  padding: 2px 8px;
  border-radius: 999px;
  background: var(--hover-bg, rgba(148, 163, 184, 0.14));
  color: var(--muted);
  max-width: 160px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.notesCloseBtn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 32px;
  height: 32px;
  flex-shrink: 0;
  border: 1px solid var(--border);
  border-radius: 10px;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
  transition: color 0.15s ease, background-color 0.15s ease;
}
.notesCloseBtn:hover {
  color: var(--text);
  background: var(--hover-bg, rgba(15, 23, 42, 0.05));
}

.notesComposer {
  display: flex;
  flex-direction: column;
  align-items: stretch;
  gap: 6px;
  flex-shrink: 0;
  padding: 10px 10px 8px 14px;
  border: 1px solid var(--border);
  border-radius: 16px;
  background: var(--bg);
  cursor: text;
  transition: border-color 0.15s ease, box-shadow 0.15s ease, background-color 0.2s ease;
}
.notesComposer:focus-within {
  border-color: var(--accent);
  box-shadow: 0 0 0 2px var(--focus-ring);
}
.notesComposer--recording {
  display: grid;
  grid-template-columns: auto minmax(0, 1fr) auto;
  align-items: center;
  min-height: 52px;
  padding: 6px 8px;
  background: var(--surface-2, #f1f5f9);
  cursor: default;
}
.notesComposerInput {
  display: block;
  width: 100%;
  min-width: 0;
  min-height: 36px;
  margin: 0;
  padding: 2px 4px 2px 0;
  border: none;
  outline: none;
  resize: none;
  overflow-y: hidden;
  background: transparent;
  color: var(--text);
  font: inherit;
  font-size: 14.5px;
  line-height: 1.5;
  box-sizing: border-box;
}
.notesComposerInput::placeholder {
  color: var(--muted-2, #94a3b8);
}
.notesComposerActions {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 6px;
  flex-shrink: 0;
}
.notesComposerActions--recording {
  display: inline-flex;
  justify-content: flex-start;
  gap: 10px;
}

.notesIconBtn,
.notesVoiceCancelBtn,
.notesSubmitBtn {
  width: 34px;
  height: 34px;
  border-radius: 50%;
  border: none;
  display: grid;
  place-items: center;
  cursor: pointer;
  flex-shrink: 0;
  touch-action: manipulation;
  transition: color 0.15s ease, background-color 0.15s ease, transform 0.1s ease;
}
.notesIconBtn:focus-visible,
.notesVoiceCancelBtn:focus-visible,
.notesSubmitBtn:focus-visible {
  outline: none;
  box-shadow: inset 0 0 0 2px var(--accent);
}
.notesMicBtn {
  background: transparent;
  color: var(--muted, #64748b);
}
.notesMicBtn:hover:not(:disabled) {
  color: var(--text);
  background: var(--hover-bg, rgba(15, 23, 42, 0.06));
}
.notesMicBtn:disabled {
  opacity: 0.35;
  cursor: not-allowed;
}
.notesVoiceCancelBtn,
.notesVoiceStopBtn {
  background: var(--surface-3, rgba(148, 163, 184, 0.25));
  color: var(--text, #0f172a);
}
.notesVoiceCancelBtn:hover:not(:disabled),
.notesVoiceStopBtn:hover:not(:disabled) {
  background: var(--surface-3-hover);
}
.notesVoiceCancelBtn:active:not(:disabled),
.notesVoiceStopBtn:active:not(:disabled) {
  transform: scale(0.95);
}
.notesVoiceStopBtn:disabled {
  opacity: 0.4;
  cursor: not-allowed;
}
.notesSubmitBtn {
  background: var(--accent);
  color: #ffffff;
}
.notesSubmitBtn:hover:not(:disabled) {
  background: var(--accent-2, var(--accent));
}
.notesSubmitBtn:active:not(:disabled) {
  transform: scale(0.94);
}
.notesSubmitBtn:disabled {
  background: var(--hover-bg, rgba(148, 163, 184, 0.2));
  color: var(--muted-2, #94a3b8);
  cursor: not-allowed;
}
.notesSubmitBtn--activeVoice {
  background: var(--accent);
  color: #ffffff;
  box-shadow: 0 1px 4px var(--focus-ring);
}

.notesVoiceWaveform {
  display: flex;
  align-items: center;
  justify-content: center;
  height: 38px;
  min-width: 0;
  overflow: hidden;
  padding: 0 4px;
  user-select: none;
}
.voiceEqualizerBars {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 3px;
  height: 100%;
  max-width: 100%;
  overflow: hidden;
}
.eqBar {
  width: 4px;
  min-height: 6px;
  height: 6px;
  border-radius: 999px;
  background: var(--text, #334155);
  flex-shrink: 0;
  animation: notesEqWave 0.9s ease-in-out infinite alternate;
  transition: height 130ms ease-out, opacity 200ms linear;
}
.voiceEqualizerBars--reactive .eqBar {
  animation: none;
  will-change: height, opacity;
}
@keyframes notesEqWave {
  0% {
    height: 6px;
  }
  100% {
    height: 28px;
  }
}
.notesVoiceTranscribing {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  color: var(--accent);
  font-size: 13px;
  font-weight: 600;
}
.notesVoiceSpinner {
  width: 14px;
  height: 14px;
  border-radius: 999px;
  border: 2px solid rgba(37, 99, 235, 0.22);
  border-top-color: currentColor;
  animation: notesVoiceSpin 0.75s linear infinite;
}
@keyframes notesVoiceSpin {
  to {
    transform: rotate(360deg);
  }
}
.notesVoiceTranscribingText {
  animation: notesVoicePulse 1.5s ease-in-out infinite;
}
@keyframes notesVoicePulse {
  0%, 100% {
    opacity: 0.65;
  }
  50% {
    opacity: 1;
  }
}

.notesVoiceStatus {
  padding: 6px 10px;
  border-radius: 10px;
  font-size: 12px;
  line-height: 1.4;
}
.notesVoiceStatus.ok {
  border: 1px solid var(--success-border-soft);
  background: var(--success-bg-soft);
  color: var(--success-text);
}
.notesVoiceStatus.error {
  border: 1px solid var(--danger-border-soft);
  background: var(--danger-bg-soft);
  color: var(--danger-text);
}

.notesError {
  padding: 8px 10px;
  border-radius: 8px;
  background: var(--danger-bg-muted);
  color: var(--danger-2);
  font-size: 12.5px;
}
.notesList {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 10px;
  padding-right: 2px;
}
.notesEmpty {
  padding: 28px 12px;
  text-align: center;
  font-size: 13px;
  color: var(--muted);
}
.noteCard {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 12px;
  border-radius: 12px;
  border: 1px solid var(--border);
  background: var(--bg);
}
.noteMeta {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 6px;
  font-size: 11.5px;
  color: var(--muted);
}
.noteTimestamp {
  line-height: 1.2;
}
.noteBody {
  font-size: 13.5px;
  line-height: 1.5;
  cursor: text;
  word-break: break-word;
}
.noteEditWrap {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.noteEditTextarea {
  width: 100%;
  box-sizing: border-box;
  padding: 8px 10px;
  border: 1px solid var(--accent);
  border-radius: 8px;
  background: var(--surface);
  color: var(--text);
  font: inherit;
  font-size: 13.5px;
}
.noteEditActions,
.noteActions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}
.noteActionBtn {
  padding: 4px 10px;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--surface);
  color: var(--text);
  font-size: 12px;
  cursor: pointer;
}
.noteActionBtn:disabled {
  opacity: 0.45;
  cursor: not-allowed;
}
.noteActionBtn--promote,
.noteActionBtn--primary {
  border-color: transparent;
  background: var(--accent);
  color: #fff;
  font-weight: 600;
}
.noteActionBtn--danger {
  color: var(--danger-2);
}

@media (max-width: 768px) {
  .notesDrawer {
    padding: 14px 14px calc(14px + env(safe-area-inset-bottom, 0px));
  }
  .notesComposerInput {
    font-size: 16px;
  }
  .noteEditTextarea {
    font-size: 16px;
  }
}
</style>
