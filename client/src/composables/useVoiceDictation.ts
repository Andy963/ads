import { nextTick, onBeforeUnmount, ref, watch } from "vue";

import {
  computeVoiceWaveformRms,
  createIdleVoiceWaveformLevels,
  pushVoiceWaveformLevel,
  VoiceWaveformEnvelope,
  VOICE_WAVEFORM_BAR_COUNT,
  VOICE_WAVEFORM_IDLE_LEVEL,
  VOICE_WAVEFORM_SAMPLE_INTERVAL_MS,
  voiceWaveformBarOpacity,
} from "../lib/voiceWaveform";

export type VoiceStatusKind = "idle" | "recording" | "transcribing" | "error" | "ok";

type TranscriptionResponse = {
  ok?: boolean;
  text?: string;
  error?: string;
  message?: string;
  correction?: { status: string; warning?: string };
};

export interface UseVoiceDictationOptions {
  getApiToken?: () => string;
  isStartBlocked?: () => boolean;
  isActive?: () => boolean;
  getScope?: () => string | undefined;
  onTranscript: (text: string) => Promise<(() => void) | void> | (() => void) | void;
  onSubmitAfterTranscribe?: () => Promise<void> | void;
}

function pickRecorderMime(): string {
  if (typeof MediaRecorder === "undefined") return "";
  const candidates = ["audio/webm;codecs=opus", "audio/webm", "audio/ogg;codecs=opus", "audio/ogg", "audio/mp4"];
  for (const mime of candidates) {
    try {
      if (MediaRecorder.isTypeSupported(mime)) {
        return mime;
      }
    } catch {
      // ignore
    }
  }
  return "";
}

export function buildVoiceBarStyle(
  level: number,
  index: number,
  total: number,
  reactive: boolean,
  minHeightPx = 8,
  maxHeightPx = 56,
): Record<string, string> {
  const normalized = Math.max(0, Math.min(1, (level - VOICE_WAVEFORM_IDLE_LEVEL) / (1 - VOICE_WAVEFORM_IDLE_LEVEL)));
  const height = minHeightPx + normalized * (maxHeightPx - minHeightPx);
  const style: Record<string, string> = {
    height: `${height}px`,
    opacity: String(voiceWaveformBarOpacity(index, total)),
  };
  if (!reactive) {
    style.animationDelay = `${(index % 6) * 0.1}s`;
  }
  return style;
}

export function insertTranscriptIntoTextarea(
  text: string,
  options: {
    getValue: () => string;
    setValue: (next: string) => void;
    getElement: () => HTMLTextAreaElement | null;
  },
): (() => void) | void {
  const normalized = String(text ?? "").trim();
  if (!normalized) return;

  const el = options.getElement();
  if (!el) {
    const current = options.getValue();
    const prefix = current.trim() ? `${current}\n` : current;
    options.setValue(`${prefix}${normalized}`);
    return;
  }

  const current = options.getValue();
  const start = typeof el.selectionStart === "number" ? el.selectionStart : current.length;
  const end = typeof el.selectionEnd === "number" ? el.selectionEnd : start;
  const before = current.slice(0, start);
  const after = current.slice(end);
  const needsSpacer = before && !/[\s\n]$/.test(before);
  const insert = `${needsSpacer ? "\n" : ""}${normalized}`;
  options.setValue(before + insert + after);
  const pos = before.length + insert.length;
  return () => {
    try {
      const target = options.getElement();
      if (!target || target.disabled) return;
      target.focus();
      target.setSelectionRange(pos, pos);
    } catch {
      // ignore
    }
  };
}

export function useVoiceDictation(options: UseVoiceDictationOptions) {
  const recording = ref(false);
  const transcribing = ref(false);
  const voiceStatusKind = ref<VoiceStatusKind>("idle");
  const voiceStatusMessage = ref("");
  const voiceWaveformLevels = ref(createIdleVoiceWaveformLevels());
  const voiceWaveformReactive = ref(false);

  let voiceGeneration = 0;
  let microphonePending = false;
  let transcriptionController: AbortController | null = null;
  let submitAfterTranscribe = false;
  let voiceToastTimer: ReturnType<typeof setTimeout> | null = null;

  let recorder: MediaRecorder | null = null;
  let recorderStream: MediaStream | null = null;
  let recorderMime = "";
  let recorderChunks: Blob[] = [];
  let voiceAudioContext: AudioContext | null = null;
  let voiceAnalyser: AnalyserNode | null = null;
  let voiceSource: MediaStreamAudioSourceNode | null = null;
  let voiceAnalysisFrame: number | null = null;

  const stopVoiceAnalysis = (): void => {
    if (voiceAnalysisFrame !== null && typeof window !== "undefined" && typeof window.cancelAnimationFrame === "function") {
      try {
        window.cancelAnimationFrame(voiceAnalysisFrame);
      } catch {
        // ignore
      }
    }
    voiceAnalysisFrame = null;
    voiceWaveformReactive.value = false;
    voiceWaveformLevels.value = createIdleVoiceWaveformLevels();

    try {
      voiceSource?.disconnect();
    } catch {
      // ignore
    }
    try {
      voiceAnalyser?.disconnect();
    } catch {
      // ignore
    }
    voiceSource = null;
    voiceAnalyser = null;

    const context = voiceAudioContext;
    voiceAudioContext = null;
    if (context) {
      try {
        void context.close().catch(() => undefined);
      } catch {
        // ignore
      }
    }
  };

  const startVoiceAnalysis = (stream: MediaStream): void => {
    stopVoiceAnalysis();
    if (typeof window === "undefined" || typeof window.AudioContext !== "function" || typeof window.requestAnimationFrame !== "function") {
      return;
    }

    try {
      const context = new window.AudioContext();
      const analyser = context.createAnalyser();
      analyser.fftSize = 256;
      analyser.smoothingTimeConstant = 0.65;
      const source = context.createMediaStreamSource(stream);
      source.connect(analyser);

      voiceAudioContext = context;
      voiceAnalyser = analyser;
      voiceSource = source;
      voiceWaveformReactive.value = true;
      const samples = new Uint8Array(analyser.fftSize);
      const envelope = new VoiceWaveformEnvelope();
      let history = createIdleVoiceWaveformLevels(VOICE_WAVEFORM_BAR_COUNT);
      let lastSampleAt = Number.NEGATIVE_INFINITY;

      const sampleFrame = (timestamp: number): void => {
        if (voiceAudioContext !== context || voiceAnalyser !== analyser) return;
        if (timestamp - lastSampleAt >= VOICE_WAVEFORM_SAMPLE_INTERVAL_MS) {
          lastSampleAt = timestamp;
          analyser.getByteTimeDomainData(samples);
          const level = envelope.push(computeVoiceWaveformRms(samples));
          history = pushVoiceWaveformLevel(history, level, VOICE_WAVEFORM_BAR_COUNT);
          voiceWaveformLevels.value = history;
        }
        voiceAnalysisFrame = window.requestAnimationFrame(sampleFrame);
      };

      void context.resume().catch(() => undefined);
      voiceAnalysisFrame = window.requestAnimationFrame(sampleFrame);
    } catch {
      stopVoiceAnalysis();
    }
  };

  const clearVoiceToast = (): void => {
    if (voiceToastTimer) {
      clearTimeout(voiceToastTimer);
      voiceToastTimer = null;
    }
  };

  const setVoiceStatus = (kind: VoiceStatusKind, message: string, autoClearMs?: number): void => {
    clearVoiceToast();
    voiceStatusKind.value = kind;
    voiceStatusMessage.value = message;
    if (kind === "idle" || !message) {
      voiceStatusKind.value = "idle";
      voiceStatusMessage.value = "";
      return;
    }
    if (autoClearMs && autoClearMs > 0) {
      voiceToastTimer = setTimeout(() => {
        if (voiceStatusKind.value === kind && voiceStatusMessage.value === message) {
          voiceStatusKind.value = "idle";
          voiceStatusMessage.value = "";
        }
        voiceToastTimer = null;
      }, autoClearMs);
    }
  };

  const cleanupRecorder = (): void => {
    stopVoiceAnalysis();
    if (recorderStream) {
      for (const track of recorderStream.getTracks()) {
        try {
          track.stop();
        } catch {
          // ignore
        }
      }
    }
    recorderStream = null;
    recorder = null;
    recorderChunks = [];
    recorderMime = "";
  };

  const transcribeAudio = async (blob: Blob, generation: number): Promise<void> => {
    if (generation !== voiceGeneration) return;
    transcriptionController?.abort();
    const controller = new AbortController();
    transcriptionController = controller;
    const current = () => generation === voiceGeneration && !controller.signal.aborted;
    transcribing.value = true;
    setVoiceStatus("idle", "");
    try {
      const headers: Record<string, string> = {};
      const token = String(options.getApiToken?.() ?? "").trim();
      if (token) {
        headers.Authorization = `Bearer ${token}`;
      }
      headers["Content-Type"] = blob.type || "application/octet-stream";

      const res = await fetch("/api/audio/transcriptions", { method: "POST", headers, body: blob, signal: controller.signal });
      const payload = (await res.json().catch(() => null)) as TranscriptionResponse | null;
      if (!current()) return;
      if (!res.ok) {
        const message = String(payload?.error ?? payload?.message ?? `HTTP ${res.status}`).trim();
        throw new Error(message || `HTTP ${res.status}`);
      }

      const text = String(payload?.text ?? "").trim();
      if (!text) {
        setVoiceStatus("error", "未识别到文本", 3500);
        submitAfterTranscribe = false;
        return;
      }
      const restoreFocus = await options.onTranscript(text);
      if (!current()) return;
      transcribing.value = false;
      if (submitAfterTranscribe) {
        submitAfterTranscribe = false;
        await nextTick();
        if (current()) await options.onSubmitAfterTranscribe?.();
        if (current() && payload?.correction?.status === "failed") {
          setVoiceStatus("ok", "纠错失败，已保留原始转写。", 5000);
        }
      } else {
        setVoiceStatus(
          "ok",
          payload?.correction?.status === "failed" ? "已追加语音文本；纠错失败，已保留原文。" : "已追加语音文本",
          payload?.correction?.status === "failed" ? 5000 : 1200,
        );
        if (typeof restoreFocus === "function") {
          await nextTick();
          if (current()) restoreFocus();
        }
      }
    } catch (error) {
      if (!current()) return;
      submitAfterTranscribe = false;
      const raw = error instanceof Error ? error.message : String(error);
      const lowered = raw.trim().toLowerCase();
      const message =
        lowered.includes("fetch failed") || lowered.includes("failed to fetch") ? "语音识别上游连接失败（检查网络/KEY）" : raw;
      setVoiceStatus("error", message || "语音识别失败", 4000);
    } finally {
      if (transcriptionController === controller) {
        transcriptionController = null;
        transcribing.value = false;
      }
    }
  };

  const cancelRecording = (): void => {
    voiceGeneration += 1;
    microphonePending = false;
    transcriptionController?.abort();
    transcriptionController = null;
    submitAfterTranscribe = false;
    recording.value = false;
    transcribing.value = false;
    stopVoiceAnalysis();
    try {
      recorder?.stop();
    } catch {
      // ignore error during stop
    }
    cleanupRecorder();
    recorderChunks = [];
    setVoiceStatus("idle", "");
  };

  const startRecording = async (): Promise<void> => {
    const micSupported =
      typeof navigator !== "undefined" && !!navigator.mediaDevices?.getUserMedia && typeof MediaRecorder !== "undefined";
    if (!micSupported) {
      setVoiceStatus("error", "当前浏览器不支持录音", 3500);
      return;
    }
    if (options.isStartBlocked?.() || options.isActive?.() === false || transcribing.value || recording.value || microphonePending) {
      return;
    }
    const generation = ++voiceGeneration;
    microphonePending = true;
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      if (generation !== voiceGeneration || options.isStartBlocked?.() || options.isActive?.() === false) {
        for (const track of stream.getTracks()) track.stop();
        return;
      }
      cleanupRecorder();
      submitAfterTranscribe = false;
      recorderStream = stream;
      recorderChunks = [];
      recorderMime = pickRecorderMime();
      recorder = new MediaRecorder(stream, recorderMime ? { mimeType: recorderMime } : undefined);

      recorder.ondataavailable = (ev) => {
        if (generation !== voiceGeneration) return;
        if (ev.data && ev.data.size > 0) {
          recorderChunks.push(ev.data);
        }
      };
      recorder.onerror = () => {
        if (generation !== voiceGeneration) return;
        cancelRecording();
        setVoiceStatus("error", "录音失败", 3500);
      };
      recorder.onstop = () => {
        if (generation !== voiceGeneration) return;
        const type = recorderMime || recorder?.mimeType || recorderChunks[0]?.type || "audio/webm";
        const blob = new Blob(recorderChunks, { type });
        cleanupRecorder();
        void transcribeAudio(blob, generation);
      };

      recorder.start();
      recording.value = true;
      startVoiceAnalysis(stream);
      setVoiceStatus("idle", "");
    } catch (error) {
      if (generation !== voiceGeneration) return;
      recording.value = false;
      cleanupRecorder();
      const message = error instanceof Error ? error.message : String(error);
      setVoiceStatus("error", `无法访问麦克风：${message}`, 4500);
    } finally {
      if (generation === voiceGeneration) microphonePending = false;
    }
  };

  const stopRecording = (): void => {
    if (!recording.value) return;
    recording.value = false;
    transcribing.value = true;
    setVoiceStatus("idle", "");
    stopVoiceAnalysis();
    try {
      recorder?.stop();
    } catch {
      cleanupRecorder();
      transcribing.value = false;
      setVoiceStatus("error", "停止录音失败", 3500);
    }
  };

  const toggleRecording = async (): Promise<void> => {
    if (recording.value) {
      stopRecording();
      return;
    }
    await startRecording();
  };

  const stopAndSubmit = (): void => {
    if (!recording.value && !transcribing.value) return;
    submitAfterTranscribe = true;
    if (recording.value) {
      stopRecording();
    }
  };

  watch(() => options.getScope?.(), () => cancelRecording(), { flush: "sync" });
  watch(() => options.isActive?.(), (active) => {
    if (active === false) cancelRecording();
  }, { flush: "sync" });

  onBeforeUnmount(() => {
    cancelRecording();
    clearVoiceToast();
  });

  return {
    recording,
    transcribing,
    voiceStatusKind,
    voiceStatusMessage,
    voiceWaveformLevels,
    voiceWaveformReactive,
    startRecording,
    stopRecording,
    toggleRecording,
    cancelRecording,
    stopAndSubmit,
  };
}
