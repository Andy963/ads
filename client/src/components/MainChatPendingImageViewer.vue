<script setup lang="ts">
import DraggableModal from "./DraggableModal.vue";

type PendingImagePreview = {
  key: string;
  src: string;
  href: string;
  width?: number;
  height?: number;
};

const props = defineProps<{
  previews: PendingImagePreview[];
}>();

const emit = defineEmits<{
  (e: "close"): void;
}>();

function viewerImageStyle(img: PendingImagePreview): Record<string, string> | undefined {
  if (!img.width || !img.height) return undefined;
  return {
    aspectRatio: `auto ${img.width} / ${img.height}`,
    width: `min(${img.width}px, var(--viewer-max-w), calc(var(--viewer-max-h) * ${img.width} / ${img.height}))`,
  };
}
</script>

<template>
  <Teleport to="body">
    <DraggableModal card-variant="fit" @close="emit('close')">
      <div class="attachmentsViewer">
        <div class="attachmentsViewerHeader" data-drag-handle>
          <div class="attachmentsViewerTitle">附件预览</div>
          <button class="attachmentsViewerClose" type="button" @click="emit('close')">
            <svg width="14" height="14" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path
                fill-rule="evenodd"
                d="M4.22 4.22a.75.75 0 0 1 1.06 0L10 8.94l4.72-4.72a.75.75 0 1 1 1.06 1.06L11.06 10l4.72 4.72a.75.75 0 1 1-1.06 1.06L10 11.06l-4.72 4.72a.75.75 0 1 1-1.06-1.06L8.94 10 4.22 5.28a.75.75 0 0 1 0-1.06Z"
                clip-rule="evenodd"
              />
            </svg>
          </button>
        </div>
        <div class="attachmentsViewerBody">
          <div class="attachmentsViewerImages">
            <template v-for="img in props.previews" :key="img.key">
              <img
                v-if="img.src"
                class="attachmentsViewerImg"
                :src="img.src"
                :width="img.width"
                :height="img.height"
                :style="viewerImageStyle(img)"
                alt=""
              />
            </template>
          </div>
        </div>
      </div>
    </DraggableModal>
  </Teleport>
</template>

<style scoped>
.attachmentsViewer {
  display: flex;
  flex-direction: column;
  width: fit-content;
  min-width: min(240px, calc(100vw - 24px));
  max-width: 100%;
  max-height: min(88vh, calc(var(--ads-visual-viewport-height, 100dvh) - 24px));
  border-radius: 20px;
  border: 1px solid var(--border);
  background: var(--surface);
  overflow: hidden;
  box-shadow: var(--shadow-lg);
}

.attachmentsViewerHeader {
  display: flex;
  align-items: center;
  gap: 10px;
  justify-content: space-between;
  padding: 12px 14px;
  border-bottom: 1px solid var(--border);
}

.attachmentsViewerTitle {
  font-size: 12px;
  color: var(--muted);
  font-weight: 700;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
}

.attachmentsViewerClose {
  width: 28px;
  height: 28px;
  border-radius: 8px;
  border: 1px solid var(--border-subtle);
  background: var(--hover-subtle);
  color: var(--muted);
  cursor: pointer;
  display: grid;
  place-items: center;
  padding: 0;
}

.attachmentsViewerClose:hover {
  color: var(--text-strong);
  background: var(--hover-press);
}

.attachmentsViewerBody {
  flex: 1 1 auto;
  min-height: 0;
  padding: 10px;
  overflow: auto;
  background: var(--surface-2);
}

.attachmentsViewerImages {
  display: flex;
  gap: 8px;
  align-items: center;
  justify-content: center;
  width: max-content;
  min-width: 100%;
}

.attachmentsViewerImg {
  --viewer-max-w: min(878px, calc(100vw - 46px));
  --viewer-max-h: min(76vh, calc(var(--ads-visual-viewport-height, 100dvh) - 96px));
  display: block;
  flex: 0 0 auto;
  width: auto;
  height: auto;
  max-width: var(--viewer-max-w);
  max-height: var(--viewer-max-h);
  object-fit: contain;
  border-radius: 8px;
  border: 1px solid var(--border-subtle);
  background: var(--surface);
}
</style>
